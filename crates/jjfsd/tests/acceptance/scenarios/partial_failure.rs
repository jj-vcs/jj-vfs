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
//! A checkout that cannot complete leaves the namespace as it was: no
//! half-applied state is visible, and a retry once the store has the tree
//! applies all of it.
//!
//! Recorded from legacy: an acknowledging checkout needs the new tree of a
//! directory jjfsd has read and changed; when the store lacks it, the
//! checkout is refused with `Internal`, and the old tree and the local
//! change are exactly as before. (A tree no change touches is read lazily,
//! so a checkout to a lost root alone succeeds; that is not asserted.) A
//! rename of a directory whose tree the store lost needs no content and
//! succeeds.

use std::collections::BTreeMap;
use std::fs;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Change;
use crate::subject::INTERNAL;
use crate::subject::Subject;

#[test]
fn partial_failure() {
    harness::run("partial_failure", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        // Hydrate src, change it, snapshot.
        check_eq!(
            observe::listing(&subject.join("src")).unwrap(),
            ["deep", "lib.rs", "local.env", "main.rs"],
            "src before"
        );
        fs::write(subject.join("src/local.txt"), "local").unwrap();
        let snapshot = subject.snapshot_full().unwrap();
        let before = observe::walk(subject.path()).unwrap();

        // The acknowledging checkout needs a tree the store does not have.
        let other = tree
            .clone()
            .file("src/local.txt", "local")
            .file("src/lib.rs", "other lib");
        let refused = subject
            .accept_losing(&snapshot, &other, &[other.subtree("src")])
            .expect_err("a checkout whose tree cannot be read");
        check_eq!(refused.code, INTERNAL, "the refusal: {}", refused.message);
        check_eq!(
            observe::walk(subject.path()).unwrap(),
            before,
            "the namespace after the refused checkout: the old tree and the local file"
        );

        // jj-daemon sees the refusal as no change of state: the base root is
        // the old tree, and the local change is still reported, so the write
        // is not lost. The mount alone cannot show that.
        let after = subject
            .snapshot_full()
            .expect("snapshot after the refused checkout");
        check_eq!(
            after.base_root,
            subject.root_id(&tree),
            "the base root after the refused checkout: still the old tree"
        );
        check_eq!(
            after.changes,
            BTreeMap::from([("src/local.txt".to_owned(), Change::file("local"))]),
            "the changes after the refused checkout: exactly the pending local change"
        );

        // Retried when the store has the tree: all of it applies.
        subject
            .accept(&snapshot, &other)
            .expect("the retried checkout");
        check_eq!(
            fs::read(subject.join("src/lib.rs")).ok(),
            Some(b"other lib".to_vec()),
            "the new tree after the retry"
        );
        check_eq!(
            fs::read(subject.join("src/local.txt")).ok(),
            Some(b"local".to_vec()),
            "the local file after the retry"
        );
        let changes = subject.snapshot().unwrap();
        check!(changes.is_empty(), "nothing left to snapshot: {changes:?}");

        // A rename of a directory jjfsd never read, whose tree the store
        // lost: the rename needs no content, so it works as one step, and
        // the snapshot reports it without reading the tree. The directory
        // under its new name fails like any directory with no tree.
        drop(subject);
        let mut subject = Subject::start(implementation, &tree);
        let deep = subject.root_id(&tree.subtree("src/deep"));
        let hidden = subject.hide_tree(&tree.subtree("src/deep"));
        fs::rename(subject.join("src/deep"), subject.join("src/moved"))
            .expect("rename of a directory never read");
        check_eq!(
            observe::listing(&subject.join("src")).unwrap(),
            ["lib.rs", "local.env", "main.rs", "moved"],
            "src after the rename"
        );
        check_eq!(
            observe::errno(observe::listing(&subject.join("src/moved"))),
            Some(libc::EIO),
            "the renamed directory, whose tree is lost"
        );
        let renamed = subject.snapshot_full().unwrap();
        check_eq!(
            renamed.changes,
            BTreeMap::from([
                ("src/deep".to_owned(), Change::Deleted),
                ("src/moved".to_owned(), Change::tree(deep)),
            ]),
            "the snapshot of the rename: the moved directory is the original subtree"
        );
        subject.reveal(hidden);
        check_eq!(
            subject.applied(&renamed),
            tree.clone().without("src/deep").file("src/moved/x", "x"),
            "the tree the snapshot makes of its base"
        );
        subject.leaves_unretired_changes("the rename, which no checkout accepted");
    });
}
