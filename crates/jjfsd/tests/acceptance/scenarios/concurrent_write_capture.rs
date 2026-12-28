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

//! A write while a snapshot is being captured: the snapshot holds the bytes
//! the walk read, the write takes a later generation and is announced
//! again, and acknowledging the snapshot keeps the write for the next one.
//!
//! The fake holds the upload reply until the second write completes.

use std::fs;
use std::time::Duration;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Change;
use crate::subject::Subject;

/// How long a step that ends the wait by succeeding may take: generous, since
/// a loaded machine slows it down, and a failure is reported only after it.
const WITHIN: Duration = Duration::from_secs(60);

#[test]
fn concurrent_write_capture() {
    harness::run(
        "concurrent_write_capture",
        harness::MOUNT,
        |implementation| {
            let tree = workspace_tree();
            let mut subject = Subject::start(implementation, &tree);

            fs::write(subject.join("a.txt"), "before").unwrap();
            check!(
                subject.wait_dirty(WITHIN),
                "the first write was not announced"
            );
            // Notices of the first write must not satisfy the check on the
            // write during the capture below.
            subject.take_dirty_notices();

            let upload = subject.fake().write_reply.arm();
            let pending = subject.begin_snapshot();
            let release = upload
                .recv_timeout(WITHIN)
                .expect("the fake received the complete upload");

            // A writer serialized behind the snapshot must fail this check
            // instead of completing after the upload reply is released.
            let path = subject.join("a.txt");
            let (done, result) = std::sync::mpsc::channel();
            let writer = std::thread::spawn(move || {
                let _ = done.send(fs::write(path, "AFTER!"));
            });
            let written = result.recv_timeout(WITHIN);
            let held = !release.is_closed();
            drop(release);
            check!(
                held && written.is_ok(),
                "write must finish while the upload reply is held: held={held}, write={written:?}"
            );
            written.unwrap().expect("a write during the capture");
            writer.join().unwrap();
            let snapshot = subject.finish_snapshot(pending).expect("snapshot");

            check_eq!(
                snapshot.changes.get("a.txt"),
                Some(&Change::file("before")),
                "the snapshot holds what the walk read"
            );
            check_eq!(snapshot.changes.len(), 1, "and nothing else");
            check!(
                subject.wait_dirty(WITHIN),
                "the write during the capture was not announced again"
            );
            check_eq!(
                fs::read(subject.join("a.txt")).ok(),
                Some(b"AFTER!".to_vec()),
                "the mount shows the later write"
            );

            // Acknowledging the snapshot retires what it saw, not the write.
            let committed = tree.clone().file("a.txt", "before");
            subject.accept(&snapshot, &committed).expect("accept");
            check_eq!(
                fs::read(subject.join("a.txt")).ok(),
                Some(b"AFTER!".to_vec()),
                "the write survives the acknowledgement"
            );
            let next = subject.snapshot_full().expect("next snapshot");
            check_eq!(
                next.base_root,
                subject.root_id(&committed),
                "the new base root"
            );
            check_eq!(
                next.changes,
                std::collections::BTreeMap::from([("a.txt".to_owned(), Change::file("AFTER!"))]),
                "the next snapshot carries the write"
            );
            subject.leaves_unretired_changes(
                "the write after the capture, which no checkout accepted",
            );
        },
    );
}
