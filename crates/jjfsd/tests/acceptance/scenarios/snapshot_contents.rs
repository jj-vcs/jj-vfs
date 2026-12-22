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

//! Snapshot contents: a snapshot reports exactly the changed paths, with the
//! bytes written, the executable bit, symlinks and deletions, and nothing
//! for what was only read; taking it twice gives the same answer.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check_eq;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn snapshot_contents() {
    harness::run("snapshot_contents", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        fs::write(subject.join("a.txt"), "new alpha").unwrap();
        fs::create_dir(subject.join("docs")).unwrap();
        fs::write(subject.join("docs/readme.md"), "# docs\n").unwrap();
        fs::write(subject.join("src/new.rs"), b"fn new() {}\n").unwrap();
        fs::set_permissions(
            subject.join("src/lib.rs"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::remove_file(subject.join("src/deep/x")).unwrap();
        symlink("docs", subject.join("docs-link")).unwrap();
        // Read only: not a change.
        let _ = fs::read(subject.join("src/main.rs")).unwrap();

        // Recorded from the legacy implementation.
        let expected = std::collections::BTreeMap::from([
            ("a.txt".to_owned(), Change::file("new alpha")),
            ("docs-link".to_owned(), Change::symlink("docs")),
            ("docs/readme.md".to_owned(), Change::file("# docs\n")),
            ("src/deep/x".to_owned(), Change::Deleted),
            ("src/lib.rs".to_owned(), Change::executable("lib")),
            ("src/new.rs".to_owned(), Change::file("fn new() {}\n")),
        ]);
        let first = subject.snapshot_full().expect("first snapshot");
        check_eq!(first.changes, expected, "the snapshot's changes");
        check_eq!(
            first.base_root,
            subject.root_id(&tree),
            "the snapshot's base is the tree the mount serves"
        );
        // The protocol leaves the order of sibling entries open, so the
        // second snapshot is compared by what it says, not by wire order.
        let second = subject.snapshot_full().expect("second snapshot");
        check_eq!(
            (second.generation, &second.base_root, &second.changes),
            (first.generation, &first.base_root, &first.changes),
            "a snapshot clears nothing: the same generation, base and changes"
        );
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"new alpha".to_vec()),
            "the mount still shows the write"
        );
        subject.leaves_unretired_changes("the changes of the snapshot, which no checkout accepted");
    });
}
