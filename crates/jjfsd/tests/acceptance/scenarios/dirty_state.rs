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

//! Dirty-state tracking: a written file makes jjfsd tell jj-daemon that the
//! workspace changed and shows in the next snapshot; reading does neither.

use std::fs;
use std::time::Duration;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Change;
use crate::subject::Subject;

/// How long a notice may take; also the time a missing one is waited for.
const NOTICE: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(500);

#[test]
fn dirty_state() {
    harness::run("dirty_state", harness::MOUNT, |implementation| {
        let mut subject = Subject::start(implementation, &workspace_tree());
        let baseline = subject
            .snapshot_full()
            .expect("snapshot of the fresh mount");
        // Notices of the start-up do not answer for the checks below.
        subject.take_dirty_notices();

        // A clean read is not a change.
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"alpha".to_vec()),
            "read"
        );
        check_eq!(
            fs::read(subject.join("src/main.rs")).ok(),
            Some(b"main".to_vec()),
            "read"
        );
        check!(
            !subject.wait_dirty(QUIET),
            "a clean read made jjfsd announce changes"
        );
        let clean = subject.snapshot_full().expect("snapshot of a clean mount");
        check!(
            clean.changes.is_empty(),
            "reads alone changed the workspace: {:?}",
            clean.changes
        );
        check_eq!(
            clean.generation,
            baseline.generation,
            "reads take no generation"
        );
        check_eq!(
            subject.take_dirty_notices(),
            0,
            "a notice that arrived late, during the clean snapshot"
        );

        // A write is.
        fs::write(subject.join("a.txt"), "changed").expect("write a.txt");
        check!(subject.wait_dirty(NOTICE), "a write was not announced");
        let dirty = subject.snapshot_full().expect("snapshot after a write");
        check_eq!(
            dirty.changes.keys().map(String::as_str).collect::<Vec<_>>(),
            ["a.txt"],
            "exactly the written path is dirty"
        );
        check_eq!(
            dirty.changes["a.txt"],
            Change::file("changed"),
            "the written bytes"
        );
        check!(
            dirty.generation > baseline.generation,
            "a write takes a generation: {} after {}",
            dirty.generation,
            baseline.generation
        );
        subject.leaves_unretired_changes("the last write, which no checkout accepted");
    });
}
