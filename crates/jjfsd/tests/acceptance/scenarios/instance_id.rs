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

//! The instance id of an attach, by which jj-daemon tells whether jjfsd still
//! holds the writes it reported.
//!
//! From the protocol (`ControlAttach.instance_id`): 32 lowercase hex digits,
//! the same in every attach of one jjfsd, also when jj-daemon restarted. After
//! a restart of jjfsd it is another one if the unretired writes are gone; a
//! jjfsd that brought them back may keep it with them. The one on core_vfs
//! does not. Nothing else here depends on the implementation.

use std::fs;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Subject;

#[test]
fn instance_id() {
    harness::run_reading("instance_id", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);
        let first = subject.instance_id().to_owned();
        check!(
            first.len() == 32
                && first
                    .bytes()
                    .all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f')),
            "not 32 lowercase hex digits: {first:?}"
        );

        // The write is still held after jj-daemon came back, and the id says
        // so. A jjfsd that only reads holds none, and keeps its id all the
        // same.
        let writes = harness::takes_changes("a write held across restarts");
        if writes {
            fs::write(subject.join("a.txt"), "unretired").unwrap();
        }
        subject.stop_daemon();
        subject.restart_daemon();
        check_eq!(
            subject.instance_id(),
            first,
            "the id after jj-daemon restarted"
        );
        check_eq!(
            subject.snapshot().expect("a snapshot").len(),
            usize::from(writes),
            "the write is still held"
        );

        // A restart of jjfsd: the id may stay only if the write did.
        let _ = subject.restart(&tree);
        let held = !subject.snapshot().expect("a snapshot").is_empty();
        let second = subject.instance_id().to_owned();
        // On core_vfs a start takes a new id although it serves the write
        // again: the count of the generations starts again too, and the id says
        // which count a number belongs to.
        let keeps_id = held && implementation != Implementation::CoreVfs;
        check_eq!(
            second == first,
            keeps_id,
            "the id after a restart ({second}, before it {first}), with the write still held: \
             {held}"
        );
        if held {
            subject.leaves_unretired_changes("the write that jjfsd brought back");
        }

        // With nothing to hold, two processes are never taken for one.
        let clean = Subject::start(implementation, &tree);
        check!(
            clean.instance_id() != first && clean.instance_id() != second,
            "another jjfsd attached with a used id: {}",
            clean.instance_id()
        );
    });
}
