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

//! Renaming a directory that nobody has read does not read it: the rename
//! costs the same for a directory of any size.
//!
//! The snapshot's form is from the protocol ("A directory rename is `Deleted`
//! at the old path plus `Tree` (or the changed entries) at the new path").
//! That no `ReadTree` is sent for what is below is recorded from legacy; the
//! protocol only allows it, by letting a `Tree` entry stand for the whole
//! subtree. Reads after the rename name the origin path ("Origin paths").

use std::collections::BTreeMap;
use std::fs;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Change;
use crate::subject::Subject;

fn tree_reads(subject: &Subject) -> Vec<String> {
    (subject.fake().seen().iter())
        .filter_map(|call| call.strip_prefix("read_tree repo/ws "))
        .map(str::to_owned)
        .collect()
}

#[test]
fn unread_rename() {
    harness::run("unread_rename", harness::MOUNT, |implementation| {
        let tree = Tree::new()
            .file("big/one/deep/x", "x")
            .file("big/two/y", "y")
            .file("home/z", "z");
        let mut subject = Subject::start(implementation, &tree);
        // The two parents of the rename may be read, the directory may not.
        observe::listing(subject.path()).unwrap();
        observe::listing(&subject.join("home")).unwrap();

        fs::rename(subject.join("big"), subject.join("home/moved")).unwrap();
        check_eq!(
            observe::errno(fs::symlink_metadata(subject.join("big"))),
            Some(libc::ENOENT),
            "the old name"
        );
        check!(
            fs::symlink_metadata(subject.join("home/moved"))
                .unwrap()
                .is_dir(),
            "the new name"
        );
        let snapshot = subject.snapshot_full().expect("a snapshot");
        check_eq!(
            snapshot.changes,
            BTreeMap::from([
                ("big".to_owned(), Change::Deleted),
                (
                    "home/moved".to_owned(),
                    Change::tree(subject.root_id(&tree.subtree("big")))
                ),
            ]),
            "the snapshot of the rename"
        );
        let below: Vec<String> = (tree_reads(&subject).into_iter())
            .filter(|path| path.starts_with("big") || path.starts_with("home/moved"))
            .collect();
        check!(
            below.is_empty(),
            "the rename or the snapshot read the directory: {below:?}"
        );

        // It is all there, read now and once, by its origin.
        check_eq!(
            fs::read(subject.join("home/moved/one/deep/x")).ok(),
            Some(b"x".to_vec()),
            "a file below the renamed directory"
        );
        let mut below: Vec<String> = (tree_reads(&subject).into_iter())
            .filter(|path| path.starts_with("big") || path.starts_with("home/moved"))
            .collect();
        below.sort();
        check_eq!(
            below,
            ["big", "big/one", "big/one/deep"],
            "the reads on the way to a file below it"
        );
        subject.leaves_unretired_changes("the rename, which no checkout accepted");
    });
}
