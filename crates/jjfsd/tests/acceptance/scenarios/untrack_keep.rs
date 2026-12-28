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

//! `jj file untrack`: a checkout that names paths to keep leaves those files
//! on disk as ignored entries (their latest bytes, newer writes included),
//! out of snapshots, while a checkout without the names deletes them. The
//! kept file is not refused by a strict checkout either.

use std::fs;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Change;
use crate::subject::DIRTY;
use crate::subject::Subject;

#[test]
fn untrack_keep() {
    harness::run("untrack_keep", harness::MOUNT, |implementation| {
        let tree = workspace_tree().file("src/kept.env", "KEPT");
        let untracked = (tree.clone())
            .without("src/local.env")
            .without("src/kept.env");
        let mut subject = Subject::start(implementation, &tree);

        // The tracked file is ignored by the rules; write it, then snapshot
        // and untrack it with the keep list; a later write must be kept too.
        // `kept.env` has none, as after `jj file untrack`, which snapshots
        // first: only the list keeps it.
        fs::write(subject.join("src/local.env"), "edited before the snapshot").unwrap();
        let snapshot = subject.snapshot_full().unwrap();
        fs::write(subject.join("src/local.env"), "written after the snapshot").unwrap();
        subject
            .untrack_keep(
                snapshot.generation,
                &untracked,
                &["src/kept.env", "src/local.env"],
            )
            .expect("untrack with keep");

        check_eq!(
            fs::read(subject.join("src/local.env")).ok(),
            Some(b"written after the snapshot".to_vec()),
            "the kept file shows its latest bytes"
        );
        check_eq!(
            fs::read(subject.join("src/kept.env")).ok(),
            Some(b"KEPT".to_vec()),
            "a kept file with no write after the snapshot"
        );
        let after = subject.snapshot_full().unwrap();
        check!(
            after.changes.is_empty(),
            "a kept file is not a change: {:?}",
            after.changes
        );
        check_eq!(after.base_root, subject.root_id(&untracked), "the new root");

        // It is an ordinary ignored file now: a strict checkout leaves it.
        let again = untracked.clone().file("a.txt", "alpha 2");
        subject.checkout_strict(&again).expect("strict checkout");
        check_eq!(
            fs::read(subject.join("src/local.env")).ok(),
            Some(b"written after the snapshot".to_vec()),
            "kept across a later checkout"
        );
        subject.restart_unchecked(&again, "that checkout, with src/local.env ignored");

        // A strict untrack is refused while a write is unsnapshotted, and
        // changes nothing.
        drop(subject);
        let mut strict = Subject::start(implementation, &tree);
        fs::write(strict.join("a.txt"), "dirty").unwrap();
        let refused = strict
            .untrack_keep_strict(&untracked, &["src/local.env"])
            .expect_err("a strict untrack over a dirty workspace");
        check_eq!(refused.code, DIRTY, "the refusal: {}", refused.message);
        check_eq!(
            fs::read(strict.join("src/local.env")).ok(),
            Some(b"SECRET".to_vec()),
            "the tracked file is untouched"
        );
        check_eq!(
            fs::read(strict.join("a.txt")).ok(),
            Some(b"dirty".to_vec()),
            "the write that caused the refusal is still there"
        );
        let still = strict.snapshot_full().expect("snapshot after the refusal");
        check_eq!(
            still.base_root,
            strict.root_id(&tree),
            "the root is unchanged by the refusal"
        );
        check_eq!(
            still.changes,
            std::collections::BTreeMap::from([("a.txt".to_owned(), Change::file("dirty"))]),
            "the workspace is still dirty with that one write"
        );

        strict.leaves_unretired_changes("the write to a.txt that the refused checkout left");
        drop(strict);

        // Without the keep list the file is deleted.
        let mut other = Subject::start(implementation, &tree);
        other
            .checkout_strict(&untracked)
            .expect("checkout without keep");
        check_eq!(
            observe::errno(observe::node(&other.join("src/local.env"))),
            Some(libc::ENOENT),
            "a checkout without a keep list deletes the untracked file"
        );
    });
}
