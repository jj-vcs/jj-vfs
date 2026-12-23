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

//! `renameat2` with `RENAME_NOREPLACE` and `RENAME_EXCHANGE`.
//!
//! From the manual page rename(2): with `NOREPLACE` an existing target is
//! `EEXIST` and nothing changes; `EXCHANGE` swaps the two names, which may be
//! of different kinds, and both must exist (`ENOENT`); both flags together are
//! `EINVAL`. What a snapshot says of an exchange follows from the protocol:
//! its entries make of the base what the mount shows.
//!
//! The kernel looks both names up first and answers `EEXIST` and `ENOENT`
//! itself when it finds what they need, so those checks are of the mount as a
//! program sees it: they do not show that jjfsd reads `NOREPLACE`.

use std::fs;
use std::io;

use rustix::fs::CWD;
use rustix::fs::RenameFlags;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Subject;

#[test]
fn rename_flags() {
    harness::run("rename_flags", harness::MOUNT, |implementation| {
        let tree = Tree::new()
            .file("a", "A")
            .executable("b", "B")
            .file("dir/x", "x")
            .file("dir/sub/y", "y")
            .symlink("link", "a");
        let mut subject = Subject::start(implementation, &tree);
        let root = subject.path().to_owned();
        let rename = |from: &str, to: &str, flags| {
            observe::errno(
                rustix::fs::renameat_with(CWD, root.join(from), CWD, root.join(to), flags)
                    .map_err(io::Error::from),
            )
        };
        let (noreplace, exchange) = (RenameFlags::NOREPLACE, RenameFlags::EXCHANGE);

        let before = observe::walk(&root).unwrap();
        for to in ["b", "dir", "link", "a"] {
            check_eq!(
                rename("a", to, noreplace),
                Some(libc::EEXIST),
                "NOREPLACE onto {to}"
            );
        }
        check_eq!(
            rename("dir", "b", noreplace),
            Some(libc::EEXIST),
            "NOREPLACE of a directory onto a file"
        );
        check_eq!(
            rename("a", "gone", exchange),
            Some(libc::ENOENT),
            "EXCHANGE with a missing name"
        );
        check_eq!(
            rename("gone", "a", exchange),
            Some(libc::ENOENT),
            "EXCHANGE of a missing name"
        );
        check_eq!(
            rename("a", "b", noreplace | exchange),
            Some(libc::EINVAL),
            "both flags"
        );
        check_eq!(
            rename("dir", "dir/sub", exchange),
            Some(libc::EINVAL),
            "EXCHANGE of a directory with one below it"
        );
        check_eq!(
            observe::walk(&root).unwrap(),
            before,
            "the mount after the refusals"
        );
        check_eq!(
            subject.snapshot().expect("a snapshot").len(),
            0,
            "changes after the refusals"
        );

        // An open file goes with its name.
        let ids = ["a", "b"].map(|name| observe::identity(&root.join(name)).unwrap());
        check_eq!(rename("a", "b", exchange), None, "EXCHANGE of two files");
        check_eq!(
            ["b", "a"].map(|name| observe::identity(&root.join(name)).unwrap()),
            ids,
            "the files behind the names"
        );
        // Of two kinds, in two directories; then a plain use of NOREPLACE.
        check_eq!(
            rename("dir/x", "link", exchange),
            None,
            "EXCHANGE of a file and a symlink"
        );
        check_eq!(
            rename("a", "dir", exchange),
            None,
            "EXCHANGE of a file and a directory"
        );
        check_eq!(rename("link", "new", noreplace), None, "NOREPLACE");

        let seen = observe::walk(&root).unwrap();
        let expected = [
            ("a", Node::dir(0o755)),
            ("a/sub", Node::dir(0o755)),
            ("a/sub/y", Node::file(0o644, "y")),
            ("a/x", Node::symlink("a")),
            ("b", Node::file(0o644, "A")),
            ("dir", Node::file(0o755, "B")),
            ("new", Node::file(0o644, "x")),
        ];
        check_eq!(
            seen,
            expected
                .map(|(path, node)| (path.to_owned(), node))
                .into_iter()
                .collect(),
            "the mount after the renames"
        );
        let snapshot = subject.snapshot_full().expect("a snapshot");
        check_eq!(
            subject.applied(&snapshot),
            Tree::new()
                .file("a/sub/y", "y")
                .symlink("a/x", "a")
                .file("b", "A")
                .executable("dir", "B")
                .file("new", "x"),
            "the tree that the snapshot makes of its base"
        );
        subject.leaves_unretired_changes("the renames, which no checkout accepted");
        fs::metadata(&root).unwrap();
    });
}
