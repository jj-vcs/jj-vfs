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
//! A failed snapshot upload: jjfsd answers the request with an error
//! (`Internal`), keeps the workspace dirty, and a retry once the store
//! works reports the same changes.
//!
//! Recorded from legacy: the refusal carries the code `Internal` (2); the
//! failed attempt retires nothing; the retry reports every change again,
//! with the bytes as they are then.

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Change;
use crate::subject::INTERNAL;
use crate::subject::Subject;

#[test]
fn storage_errors() {
    harness::run("storage_errors", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        fs::write(subject.join("a.txt"), "changed").unwrap();
        fs::write(subject.join("new.txt"), "new").unwrap();

        // What the writes announced does not answer for the re-announcement.
        check!(
            subject.wait_dirty(Duration::from_secs(5)),
            "the writes were not announced"
        );
        subject.take_dirty_notices();
        subject.fail_uploads(true);
        let refused = subject
            .snapshot()
            .expect_err("a snapshot with a failing store");
        check_eq!(
            refused.code,
            INTERNAL,
            "the code of a failed upload: {}",
            refused.message
        );

        // The changes the failed snapshot saw are announced again, so that
        // jj-daemon retries.
        check!(
            subject.wait_dirty(Duration::from_secs(5)),
            "the changes were not announced again after the failed snapshot"
        );

        // Still dirty: a strict checkout is refused, and the files read as
        // written.
        let strict = subject
            .checkout_strict(&tree)
            .expect_err("checkout while dirty");
        check_eq!(
            strict.code,
            crate::subject::DIRTY,
            "checkout after a failed snapshot"
        );
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"changed".to_vec()),
            "a.txt"
        );

        // Retry once the store works.
        subject.fail_uploads(false);
        let snapshot = subject.snapshot_full().expect("the retry");
        check_eq!(
            snapshot.changes,
            BTreeMap::from([
                ("a.txt".to_owned(), Change::file("changed")),
                ("new.txt".to_owned(), Change::file("new")),
            ]),
            "the retry reports every change"
        );
        check!(snapshot.generation > 0, "a generation");
        check_eq!(
            snapshot.base_root,
            subject.root_id(&tree),
            "the refused checkout left the root alone"
        );
        check_eq!(
            subject.applied(&snapshot),
            tree.clone().file("a.txt", "changed").file("new.txt", "new"),
            "the refused checkout left the tree and the writes alone"
        );

        // A write after a failed attempt is in the retry too.
        fs::write(subject.join("later.txt"), "later").unwrap();
        subject.fail_uploads(true);
        subject.snapshot().expect_err("a failing store again");
        fs::write(subject.join("later.txt"), "later still").unwrap();
        subject.fail_uploads(false);
        let retry = subject.snapshot().expect("the second retry");
        check_eq!(
            retry.get("later.txt"),
            Some(&Change::file("later still")),
            "the retry carries the newest bytes"
        );
        check_eq!(retry.len(), 3, "the retry's changes: {retry:?}");
        subject.leaves_unretired_changes(
            "the changes of the retried snapshot, which no checkout accepted",
        );
    });
}
