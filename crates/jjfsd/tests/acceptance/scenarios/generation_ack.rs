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

//! Generation-aware acknowledgement: acknowledging a snapshot retires the
//! changes up to its generation and keeps newer ones, a file written again
//! after the snapshot stays dirty with its newer bytes, and acknowledging an
//! older generation than the latest retires only what it covers.

use std::collections::BTreeMap;
use std::fs;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn generation_ack() {
    harness::run("generation_ack", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        fs::write(subject.join("a.txt"), "a1").unwrap();
        let first = subject.snapshot_full().unwrap();
        check_eq!(first.changes.len(), 1, "the first snapshot");

        // Newer than the first snapshot: another file, and a.txt again.
        fs::write(subject.join("b.txt"), "b1").unwrap();
        fs::write(subject.join("a.txt"), "a2").unwrap();
        let second = subject.snapshot_full().unwrap();
        check!(
            second.generation > first.generation,
            "later writes, later generation"
        );
        fs::write(subject.join("c.txt"), "c1").unwrap();

        // Acknowledge the FIRST snapshot only: its tree has a.txt = a1.
        let committed_first = tree.clone().file("a.txt", "a1");
        subject
            .accept(&first, &committed_first)
            .expect("accept the old generation");
        let after_old = subject.snapshot_full().unwrap();
        check_eq!(
            after_old.changes,
            BTreeMap::from([
                ("a.txt".to_owned(), Change::file("a2")),
                ("b.txt".to_owned(), Change::file("b1")),
                ("c.txt".to_owned(), Change::file("c1")),
            ]),
            "the old acknowledgement left every newer change dirty"
        );

        // Acknowledge the second snapshot: c.txt, written after it, stays.
        let committed_second = tree.clone().file("a.txt", "a2").file("b.txt", "b1");
        subject
            .accept(&second, &committed_second)
            .expect("accept the second");
        let after_second = subject.snapshot_full().unwrap();
        check_eq!(
            after_second.changes,
            BTreeMap::from([("c.txt".to_owned(), Change::file("c1"))]),
            "only the write after the acknowledged snapshot is left"
        );
        check_eq!(
            after_second.base_root,
            subject.root_id(&committed_second),
            "the base root is the acknowledged tree"
        );
        for (name, bytes) in [("a.txt", "a2"), ("b.txt", "b1"), ("c.txt", "c1")] {
            check_eq!(
                fs::read(subject.join(name)).ok(),
                Some(bytes.as_bytes().to_vec()),
                "{name} on the mount"
            );
        }
        subject.leaves_unretired_changes("c.txt, written after the last acknowledged snapshot");
    });
}
