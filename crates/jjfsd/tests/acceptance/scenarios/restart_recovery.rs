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

//! Restart and recovery: after jjfsd is stopped and started again on the
//! same state, ignored files that were written are served again with their
//! bytes, and the workspace attaches clean. What a restart does to tracked
//! changes that no snapshot took is recorded below as a note, not asserted:
//! the contract only promises the overlay (ignored files).
//!
//! Note (observed in legacy, not an expectation): a closed write to a
//! tracked path that no snapshot took is not served after a restart (the file
//! shows the tree's bytes again and the snapshot is empty). jjfsd is started
//! with `--shutdown-wait 0`, so no snapshot runs at the stop. The attach
//! protocol allows this (a restart draws a new instance id), so nothing here
//! depends on it.

use std::fs;
use std::fs::OpenOptions;
use std::io::Write as _;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Subject;

#[test]
fn restart_recovery() {
    harness::run("restart_recovery", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        fs::create_dir_all(subject.join("target/debug")).unwrap();
        let mut synced = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(subject.join("target/debug/app.o"))
            .unwrap();
        synced.write_all(b"object code").unwrap();
        synced.sync_all().unwrap();
        drop(synced);
        fs::write(subject.join("src/extra.env"), "TOKEN=1").unwrap();

        subject.restart(&tree);

        check_eq!(
            fs::read(subject.join("target/debug/app.o")).ok(),
            Some(b"object code".to_vec()),
            "a written and fsynced ignored file after a restart"
        );
        check_eq!(
            fs::read(subject.join("src/extra.env")).ok(),
            Some(b"TOKEN=1".to_vec()),
            "a closed ignored file after a restart"
        );
        check_eq!(
            observe::listing(&subject.join("target")).unwrap(),
            ["debug"],
            "the ignored directory after a restart"
        );
        let after = subject.snapshot_full().expect("snapshot after a restart");
        check!(
            after.changes.is_empty(),
            "ignored files in a snapshot: {:?}",
            after.changes
        );

        // And it can restart again, and be written.
        subject.restart(&tree);
        fs::write(subject.join("target/top.o"), "top").unwrap();
        check_eq!(
            fs::read(subject.join("target/debug/app.o")).ok(),
            Some(b"object code".to_vec()),
            "after two restarts"
        );
    });
}
