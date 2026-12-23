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

//! A create, an overwrite and a sync that fail inside jjfsd: it can open no
//! more files (the limit is set from outside, so any implementation can run
//! into it).
//!
//! What has to hold, from POSIX and the rule that no write is lost: a call
//! whose change was not made says so; a refused overwrite leaves the old
//! bytes, refused writes to a file that already has unretired bytes leave
//! those; nothing refused shows up later, on the mount or in a snapshot; and
//! the failure ends with its cause. Which calls need a new open file is up to
//! the implementation, so a call may also work, and then its effect is there.
//!
//! What a file holds is read past the kernel's page cache: some kernels leave
//! the bytes of a refused write there (see `read_only_mount`).
//!
//! Legacy characterization, checked for legacy only: each of the calls fails.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::harness::red;
use crate::observe;
use crate::observe::errno;
use crate::subject::Subject;

#[test]
fn failed_writes() {
    harness::run("failed_writes", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);
        let root = subject.path().to_owned();
        fs::create_dir(root.join("target")).unwrap();
        for path in ["src/unretired", "target/ignored"] {
            fs::write(root.join(path), "kept").unwrap();
        }
        let mut open = fs::OpenOptions::new()
            .append(true)
            .open(root.join("src/unretired"))
            .unwrap();
        // Read once, so that the fault is not one of reading them.
        for path in ["a.txt", "src/lib.rs"] {
            fs::read(root.join(path)).unwrap();
        }
        observe::walk(&root).unwrap();

        subject.limit_open_files(true);
        let mut refused = Vec::new();
        let mut errnos = Vec::new();
        let mut note = |what: &'static str, errno: Option<i32>| {
            if let Some(errno) = errno {
                refused.push(what);
                errnos.push(errno);
            }
            errno.is_none()
        };
        let created = note("create", errno(fs::write(root.join("src/new"), "new")));
        let created_ignored = note(
            "create ignored",
            errno(fs::write(root.join("target/new"), "new")),
        );
        let truncated = note("overwrite", errno(fs::write(root.join("a.txt"), "over")));
        let patched = note(
            "write in place",
            errno(
                fs::OpenOptions::new()
                    .write(true)
                    .open(root.join("src/lib.rs"))
                    .and_then(|file| file.write_all_at(b"L", 0)),
            ),
        );
        let appended = note("append", errno(open.write_all(b"+")));
        note("sync", errno(open.sync_all()));
        subject.limit_open_files(false);
        if implementation == Implementation::Legacy {
            check_eq!(
                refused,
                [
                    "create",
                    "create ignored",
                    "overwrite",
                    "write in place",
                    "append",
                    "sync"
                ],
                "the calls that fail (legacy)"
            );
            check_eq!(errnos, [libc::EMFILE; 6], "how they fail (legacy)");
        }

        // What each file holds now, and later too: after the calls that work
        // again, and in what jj-daemon gets.
        let kept = if appended { "kept+" } else { "kept" };
        let expected = [
            ("a.txt", if truncated { "over" } else { "alpha" }),
            ("src/lib.rs", if patched { "Lib" } else { "lib" }),
            ("src/unretired", kept),
            ("target/ignored", "kept"),
        ];
        for (path, bytes) in expected {
            check_eq!(
                observe::uncached(&root.join(path)).ok(),
                Some(bytes.as_bytes().to_vec()),
                "{path} after the fault (refused: {refused:?})"
            );
        }
        // A refused create may leave the empty file that its `open` made, as
        // on a full disk, but no bytes that were not written.
        for (path, made) in [("src/new", created), ("target/new", created_ignored)] {
            let seen = match observe::uncached(&root.join(path)) {
                Ok(bytes) => Some(bytes),
                // Only a name that is not there reads as nothing made.
                Err(error) if !made && error.raw_os_error() == Some(libc::ENOENT) => None,
                Err(error) => red(format_args!("{path} after the fault: {error}")),
            };
            let expected: &[u8] = if made { b"new" } else { b"" };
            check!(
                seen.as_deref().is_none_or(|seen| seen == expected),
                "{path} after the fault: {seen:?}, expected {expected:?}"
            );
        }

        check_eq!(errno(open.sync_all()), None, "a sync after the fault");
        check_eq!(errno(open.write_all(b"!")), None, "an append after it");
        drop(open);
        for path in ["a.txt", "src/new", "target/new"] {
            check_eq!(
                errno(fs::write(root.join(path), "again")),
                None,
                "a write of {path} after the fault"
            );
        }
        let snapshot = subject.snapshot_full().expect("a snapshot after the fault");
        let mut saved = tree
            .clone()
            .file("a.txt", "again")
            .file("src/new", "again")
            .file("src/unretired", format!("{kept}!"));
        if patched {
            saved = saved.file("src/lib.rs", "Lib");
        }
        check_eq!(
            subject.applied(&snapshot),
            saved,
            "the tree that the snapshot makes of its base"
        );
        // Synced and accepted: nothing is left, and nothing comes back.
        subject.accept(&snapshot, &saved).expect("accept");
        let left = subject.snapshot().expect("a snapshot");
        check!(left.is_empty(), "changes after the checkout: {left:?}");
    });
}
