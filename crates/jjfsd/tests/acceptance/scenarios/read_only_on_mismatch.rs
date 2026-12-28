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

//! Read-only on a jj-lib version mismatch: when jjfsd re-attaches and
//! jj-daemon names another jj-lib version, a mount holding unsaved changes
//! keeps them and stops taking writes (EROFS for every kind of change) while
//! reads and the unsaved write stay available.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Subject;

#[test]
fn read_only_on_mismatch() {
    harness::run("read_only_on_mismatch", harness::MOUNT, |implementation| {
        let mut subject = Subject::start(implementation, &workspace_tree());
        fs::write(subject.join("keep.txt"), "not snapshotted\n").unwrap();

        subject.break_stream_with_version_mismatch("0.0.1");

        let root = subject.path().to_owned();
        let erofs = Some(libc::EROFS);
        check_eq!(
            observe::errno(fs::write(subject.join("new.txt"), "x")),
            erofs,
            "create"
        );
        check_eq!(
            observe::errno(fs::write(subject.join("keep.txt"), "more")),
            erofs,
            "overwrite"
        );
        // Opening for write is allowed; the write itself is refused.
        let mut open = fs::OpenOptions::new()
            .append(true)
            .open(subject.join("keep.txt"))
            .expect("opening for append is not refused");
        check_eq!(
            observe::errno(open.write_all(b"more")),
            erofs,
            "append through an open handle"
        );
        check_eq!(observe::errno(open.set_len(0)), erofs, "truncate");
        check_eq!(
            observe::errno(fs::set_permissions(
                subject.join("a.txt"),
                fs::Permissions::from_mode(0o755)
            )),
            erofs,
            "chmod"
        );
        check_eq!(
            observe::errno(fs::create_dir(subject.join("d"))),
            erofs,
            "mkdir"
        );
        check_eq!(
            observe::errno(symlink("a.txt", subject.join("l"))),
            erofs,
            "symlink"
        );
        check_eq!(
            observe::errno(fs::hard_link(subject.join("a.txt"), subject.join("hard"))),
            erofs,
            "link"
        );
        check_eq!(
            observe::errno(fs::rename(subject.join("a.txt"), subject.join("b.txt"))),
            erofs,
            "rename"
        );
        check_eq!(
            observe::errno(fs::remove_file(subject.join("a.txt"))),
            erofs,
            "unlink"
        );
        check_eq!(
            observe::errno(fs::remove_dir(subject.join("src/deep"))),
            erofs,
            "rmdir"
        );

        // Reads work, and the unsaved write is still there.
        check_eq!(
            fs::read(subject.join("keep.txt")).ok(),
            Some(b"not snapshotted\n".to_vec()),
            "the unsaved write is readable"
        );
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"alpha".to_vec()),
            "a tracked file"
        );
        check_eq!(
            observe::listing(&root).unwrap(),
            [".gitignore", ".jj", "a.txt", "keep.txt", "link", "src"],
            "nothing the refused changes aimed at happened"
        );
        subject.leaves_unretired_changes("the writes from before the mismatch");
    });
}
