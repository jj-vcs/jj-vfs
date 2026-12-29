// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The read-only state of a jj-lib version mismatch, for the calls that
//! `read_only_on_mismatch` leaves out, and how it ends.
//!
//! From the protocol (`VfsControl.Control`): "every change fails with EROFS";
//! a mount with unsaved writes "stays mounted read-only, keeps them readable
//! and attaches again every 30 s, and good Settings lift the read-only state".
//! So another attach with the wrong version changes nothing, and one with the
//! right version makes the mount writable with the writes still in it.
//!
//! KNOWN DEFECT (legacy, `expect_red_for`): a write that is refused shows in
//! every later read of the file, also in place of an unsaved write that the
//! protocol says stays readable. jjfsd still has the right bytes, and
//! snapshots them; it is the kernel's page cache that keeps the others, and
//! jjfsd does not drop them. Some kernels drop them themselves (Linux 7.1
//! does, 7.3 does not), so the scenario asks this one (`kernel`). Where it
//! keeps them the check has to fail, and is reported as FIXED when it does not;
//! elsewhere it is marked only where they show.
//!
//! An extended attribute is no change this file system can hold at all: where
//! a writable mount refuses the call, the read-only one may refuse it alike.

use std::fs;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use rustix::fs::AtFlags;
use rustix::fs::CWD;
use rustix::fs::FallocateFlags;
use rustix::fs::FileType;
use rustix::fs::Mode;
use rustix::fs::RenameFlags;
use rustix::fs::Timespec;
use rustix::fs::Timestamps;
use rustix::fs::XattrFlags;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::kernel;
use crate::observe;
use crate::subject::Change;
use crate::subject::Subject;

fn errno(result: rustix::io::Result<()>) -> Option<i32> {
    observe::errno(result.map_err(io::Error::from))
}

fn setxattr(path: &Path) -> Option<i32> {
    errno(rustix::fs::setxattr(
        path,
        "user.acceptance",
        b"x",
        XattrFlags::empty(),
    ))
}

#[test]
fn read_only_mount() {
    harness::run("read_only_mount", harness::MOUNT, |implementation| {
        let mut subject = Subject::start(implementation, &workspace_tree());
        let a = subject.join("a.txt");
        fs::write(&a, "unretired").unwrap();
        let writable_setxattr = setxattr(&a);
        let open = fs::OpenOptions::new().write(true).open(&a).unwrap();
        let lib = subject.join("src/lib.rs");
        let tracked = fs::OpenOptions::new().write(true).open(&lib).unwrap();

        subject.break_stream_with_version_mismatch("0.0.1");
        let describe = || {
            let file = fs::metadata(&a).unwrap();
            (file.mode(), file.mtime(), file.mtime_nsec(), file.len())
        };
        let before = (describe(), observe::walk(subject.path()).unwrap());
        for attach in ["the mismatch", "another attach that names it"] {
            if attach != "the mismatch" {
                subject.next_attach();
            }
            let epoch = Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            let times = Timestamps {
                last_access: epoch,
                last_modification: epoch,
            };
            let owner = fs::metadata(&a).unwrap();
            let (new, other) = (subject.join("new"), subject.join("src/lib.rs"));
            let make = |kind| errno(rustix::fs::mknodat(CWD, &new, kind, Mode::RUSR, 0));
            let refusals = [
                (
                    "utimensat",
                    errno(rustix::fs::utimensat(CWD, &a, &times, AtFlags::empty())),
                ),
                (
                    "chown",
                    observe::errno(std::os::unix::fs::chown(
                        &a,
                        Some(owner.uid()),
                        Some(owner.gid()),
                    )),
                ),
                (
                    "chmod",
                    observe::errno(fs::set_permissions(&a, fs::Permissions::from_mode(0o755))),
                ),
                (
                    "fallocate",
                    errno(rustix::fs::fallocate(
                        &open,
                        FallocateFlags::empty(),
                        0,
                        4096,
                    )),
                ),
                ("mknod of a file", make(FileType::RegularFile)),
                ("mknod of a FIFO", make(FileType::Fifo)),
                (
                    "an exchange",
                    errno(rustix::fs::renameat_with(
                        CWD,
                        &a,
                        CWD,
                        &other,
                        RenameFlags::EXCHANGE,
                    )),
                ),
            ];
            for (call, seen) in refusals {
                check_eq!(seen, Some(libc::EROFS), "{call} after {attach}");
            }
            let seen = setxattr(&a);
            check!(
                seen == Some(libc::EROFS) || (seen.is_some() && seen == writable_setxattr),
                "setxattr after {attach}: {seen:?}, on the writable mount {writable_setxattr:?}"
            );
            check_eq!(
                (describe(), observe::walk(subject.path()).unwrap()),
                before,
                "the mode, times, size and tree after the refusals ({attach})"
            );
        }

        // Writes, through files opened before, over bytes the kernel has
        // cached.
        let mut shown = Vec::new();
        for (name, path, file, kept) in [
            ("a.txt", &a, &open, "unretired"),
            ("src/lib.rs", &lib, &tracked, "lib"),
        ] {
            fs::read(path).unwrap();
            check_eq!(
                observe::errno(file.write_all_at(b"#", 0)),
                Some(libc::EROFS),
                "a write to {path:?}"
            );
            check_eq!(
                observe::uncached(path).ok(),
                Some(kept.as_bytes().to_vec()),
                "what jjfsd has of {path:?} after a refused write"
            );
            // jjfsd tells the kernel to drop the refused bytes after it has
            // answered, so a read right after the refusal can still see them.
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut seen = fs::read(path).ok();
            while seen.as_deref() != Some(kept.as_bytes()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
                seen = fs::read(path).ok();
            }
            if seen == Some(format!("#{}", &kept[1..]).into_bytes()) {
                shown.push(name);
            } else {
                check_eq!(seen, Some(kept.into()), "{name} after a refused write");
            }
        }
        let readable = || check!(shown.is_empty(), "refused bytes are shown in {shown:?}");
        if shown.is_empty() && !kernel::keeps_refused_bytes() {
            readable();
        } else {
            harness::expect_red_for(
                &[Implementation::Legacy],
                "legacy leaves the bytes of a refused write in the kernel's page cache",
                "refused bytes are shown in [\"a.txt\", \"src/lib.rs\"]",
                readable,
            );
        }

        subject.match_versions_again();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while observe::errno(fs::write(subject.join("new"), "n")) == Some(libc::EROFS) {
            check!(
                std::time::Instant::now() < deadline,
                "good settings did not make the mount writable"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let snapshot = subject.snapshot().expect("a snapshot");
        check_eq!(
            snapshot,
            [
                ("a.txt".to_owned(), Change::file("unretired")),
                ("new".to_owned(), Change::file("n")),
            ]
            .into(),
            "the write from before the mismatch, and the one after it"
        );
        subject.leaves_unretired_changes("the writes from before the mismatch and after it");
    });
}
