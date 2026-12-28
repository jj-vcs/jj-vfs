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
//! bytes, and the workspace attaches clean. A closed write to a tracked path
//! that no snapshot took must be replayed.
//!
//! KNOWN DEFECT (legacy, `expect_red_for`): jjfsd exits with status 3,
//! serves the original tree and reports an empty snapshot. The exact edit
//! must still be recoverable from its staging file under `lost-*`.

use std::fs;
use std::fs::OpenOptions;
use std::io::Write as _;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Exit;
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
        // A closed write to a tracked path, which no snapshot takes.
        fs::write(subject.join("a.txt"), "unsaved").unwrap();

        let exit = subject.restart(&tree);
        check!(
            matches!(exit, Exit::Code(0 | 3)),
            "jjfsd stops on its own, not killed: {exit:?}"
        );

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
        let served = subject.check_restarted_edit("a.txt", "alpha", "unsaved");
        if !served {
            check_eq!(exit, Exit::Code(3), "jjfsd must report changes left behind");
        }
        harness::expect_red_for(
            &[Implementation::Legacy],
            "legacy drops a closed tracked write at a stop with no wait (visibly, in lost-*)",
            "write not kept",
            || {
                check!(
                    served,
                    "write not kept: a.txt was set aside instead of replayed"
                );
            },
        );

        // And it can restart again, and be written.
        let left = if served {
            // A snapshot has reported the replayed write; no checkout retired
            // it.
            subject.leaves_unretired_changes(
                "the replayed write: a snapshot reported it, no checkout accepted it",
            );
            Exit::Code(3)
        } else {
            Exit::Code(0)
        };
        check_eq!(subject.restart(&tree), left, "the second stop");
        fs::write(subject.join("target/top.o"), "top").unwrap();
        check_eq!(
            fs::read(subject.join("target/debug/app.o")).ok(),
            Some(b"object code".to_vec()),
            "after two restarts"
        );
        if !served {
            subject.restart_unchecked(&tree, "the second restart, with ignored files");
        }
    });
}
