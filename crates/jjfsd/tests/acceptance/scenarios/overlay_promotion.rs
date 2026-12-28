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

//! Overlay promotion and demotion. An ignored file lives in the overlay:
//! when the rules stop matching it, the next snapshot reports it (promotion
//! to a tracked change). A dirty file that no snapshot has reported moves
//! into the overlay when a rule starts to match it (demotion), bytes kept; one
//! that a snapshot already reported stays a change.

use std::collections::BTreeMap;
use std::fs;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn overlay_promotion() {
    harness::run("overlay_promotion", harness::MOUNT, |implementation| {
        let tree = workspace_tree().file(".gitignore", "*.tmp\n");
        let mut subject = Subject::start(implementation, &tree);

        // Promotion: scratch.tmp is ignored by `*.tmp`, so it is in the
        // overlay and no snapshot reports it.
        fs::write(subject.join("scratch.tmp"), "hidden").unwrap();
        let hidden = subject.snapshot_full().unwrap();
        check!(
            hidden.changes.is_empty(),
            "an ignored file in a snapshot: {:?}",
            hidden.changes
        );
        // The rules change: `*.tmp` no longer matches, so the file shows.
        fs::write(subject.join(".gitignore"), "*.other\n").unwrap();
        let promoted = subject.snapshot_full().unwrap();
        check_eq!(
            promoted.changes,
            BTreeMap::from([
                (".gitignore".to_owned(), Change::file("*.other\n")),
                ("scratch.tmp".to_owned(), Change::file("hidden")),
            ]),
            "the file the rules stopped ignoring is now a change"
        );

        // Demotion of a dirty file no snapshot has reported: a rule that
        // starts to match moves it into the overlay.
        fs::write(subject.join("early.log"), "dirty before the rule").unwrap();
        fs::write(subject.join(".gitignore"), "*.log\n").unwrap();
        let demoted = subject.snapshot_full().unwrap();
        check!(
            !demoted.changes.contains_key("early.log"),
            "an unreported dirty file that a rule matches is still reported: {:?}",
            demoted.changes
        );
        check_eq!(
            fs::read(subject.join("early.log")).ok(),
            Some(b"dirty before the rule".to_vec()),
            "its bytes are kept"
        );

        // A file that a snapshot reported stays a change when a rule starts
        // to match it.
        fs::write(subject.join("late.tmp"), "reported").unwrap();
        let reported = subject.snapshot_full().unwrap();
        check_eq!(
            reported.changes.get("late.tmp"),
            Some(&Change::file("reported")),
            "reported while not ignored"
        );
        fs::write(subject.join(".gitignore"), "*.log\n*.tmp\n").unwrap();
        let after_rule = subject.snapshot_full().unwrap();
        check_eq!(
            after_rule.changes.get("late.tmp"),
            Some(&Change::file("reported")),
            "a reported file stays dirty under a new rule"
        );
        subject.leaves_unretired_changes(
            "late.tmp and the new rule: a snapshot reported them, no checkout accepted them",
        );
    });
}
