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
//! A closed tracked write must survive a crash: after the restart the edit
//! is served again, with a snapshot that agrees. An ignored file is the
//! control.
//!
//! The recovery must also be exact: when an implementation does not serve
//! the edit, the tree is the original one and the exact edit must be
//! recoverable (legacy: its staging file under `lost-*`, see
//! `Subject::check_restarted_edit`); anything less fails the scenario.
//!
//! Known defect of legacy: it does not replay the write, it sets it aside
//! under `lost-*`; that one check is wrapped in `expect_red_for`, like the
//! same outcome in `restart_recovery`, `graceful_stop` and
//! `interrupted_operations`.

use std::fs;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Subject;

#[test]
fn crash_after_write() {
    harness::run("crash_after_write", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        fs::write(subject.join("target.env"), "control").unwrap();
        fs::write(subject.join("a.txt"), "acknowledged").unwrap();
        subject.crash(&tree);

        check_eq!(
            fs::read(subject.join("target.env")).ok(),
            Some(b"control".to_vec()),
            "control: an ignored file survives a crash"
        );

        let served = subject.check_restarted_edit("a.txt", "alpha", "acknowledged");
        harness::expect_red_for(
            &[Implementation::Legacy],
            "legacy does not replay a tracked write after a crash (it sets it aside in lost-*)",
            "write not kept",
            || {
                check!(
                    served,
                    "write not kept: a.txt was set aside instead of replayed"
                );
            },
        );
        if served {
            subject.leaves_unretired_changes("the replayed write, which no checkout accepted");
        }
    });
}
