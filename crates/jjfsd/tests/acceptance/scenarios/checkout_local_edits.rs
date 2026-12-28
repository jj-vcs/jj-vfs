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

//! Checkout over newer local edits. A strict checkout (the kind a jj command
//! makes, retiring nothing) is refused with DIRTY while a change is
//! unsnapshotted, and changes nothing: the edit stays and the tree stays. A
//! checkout after a snapshot keeps edits newer than it. A strict checkout of
//! a clean workspace shows the new tree.

use std::fs;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Change;
use crate::subject::DIRTY;
use crate::subject::Subject;

#[test]
fn checkout_local_edits() {
    harness::run("checkout_local_edits", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let other = tree
            .clone()
            .file("a.txt", "other alpha")
            .file("src/main.rs", "other main")
            .without("src/deep");
        let mut subject = Subject::start(implementation, &tree);

        // Dirty: refused, and nothing changes.
        fs::write(subject.join("a.txt"), "local edit").unwrap();
        let refused = subject
            .checkout_strict(&other)
            .expect_err("a checkout over a local edit");
        check_eq!(
            refused.code,
            DIRTY,
            "the refusal's code: {}",
            refused.message
        );
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"local edit".to_vec()),
            "the local edit is kept"
        );
        check_eq!(
            fs::read(subject.join("src/main.rs")).ok(),
            Some(b"main".to_vec()),
            "the old tree is still served"
        );
        let snapshot = subject.snapshot_full().unwrap();
        check_eq!(
            snapshot.base_root,
            subject.root_id(&tree),
            "the root did not move"
        );
        check_eq!(
            snapshot.changes.get("a.txt"),
            Some(&Change::file("local edit")),
            "the edit is still to be snapshotted"
        );

        // After a snapshot, a checkout keeps what is newer than it.
        fs::write(subject.join("a.txt"), "newer edit").unwrap();
        subject
            .accept(&snapshot, &other)
            .expect("checkout after a snapshot");
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"newer edit".to_vec()),
            "the edit made after the snapshot stays on top of the new tree"
        );
        check_eq!(
            fs::read(subject.join("src/main.rs")).ok(),
            Some(b"other main".to_vec()),
            "the rest of the new tree shows"
        );
        check_eq!(
            observe::errno(observe::node(&subject.join("src/deep"))),
            Some(libc::ENOENT),
            "a directory the new tree dropped is gone"
        );
        let next = subject.snapshot_full().unwrap();
        check_eq!(
            next.changes.keys().map(String::as_str).collect::<Vec<_>>(),
            ["a.txt"],
            "only the newer edit is left"
        );

        // Clean again: a strict checkout works and shows the other tree.
        let committed = other.clone().file("a.txt", "newer edit");
        let accepted = subject.accept(&next, &committed);
        check!(accepted.is_ok(), "accept: {accepted:?}");
        let clean = subject.snapshot_full().unwrap();
        check!(clean.changes.is_empty(), "clean: {:?}", clean.changes);
        subject
            .checkout_strict(&other)
            .expect("a strict checkout of a clean workspace");
        check_eq!(
            observe::node(&subject.join("a.txt")).ok(),
            Some(Node::file(0o644, "other alpha")),
            "the new tree after a strict checkout"
        );
        let after = subject.snapshot_full().unwrap();
        check!(
            after.changes.is_empty(),
            "nothing to snapshot: {:?}",
            after.changes
        );
    });
}
