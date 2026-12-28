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

//! Ignored-file classification: a new file that the `.gitignore` rules or
//! the excludes files of jj-daemon's settings ignore is served like any
//! other, takes no generation, is never announced or snapshotted, and is
//! kept across checkouts; a file the rules do not ignore is dirty.

use std::fs;
use std::time::Duration;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Change;
use crate::subject::StartOptions;
use crate::subject::Subject;

#[test]
fn ignored_files() {
    harness::run("ignored_files", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let options = StartOptions {
            excludes: vec![("global excludes".to_owned(), "*.log\n".to_owned())],
            ..StartOptions::default()
        };
        let mut subject = Subject::start_with(implementation, &tree, &options);
        let baseline = subject
            .snapshot_full()
            .expect("snapshot of the fresh mount");
        subject.take_dirty_notices();

        // Ignored by the committed .gitignore (`target/`, `*.env`) and by the
        // settings' excludes (`*.log`).
        fs::create_dir_all(subject.join("target/debug")).unwrap();
        fs::write(subject.join("target/debug/app.o"), "object code").unwrap();
        fs::write(subject.join("target/top.o"), "top").unwrap();
        fs::write(subject.join("src/extra.env"), "TOKEN=1").unwrap();
        fs::write(subject.join("build.log"), "log line").unwrap();
        check!(
            !subject.wait_dirty(Duration::from_millis(500)),
            "ignored files made jjfsd announce changes"
        );
        let quiet = subject.snapshot_full().unwrap();
        check!(
            quiet.changes.is_empty(),
            "ignored files in a snapshot: {:?}",
            quiet.changes
        );
        check_eq!(
            quiet.generation,
            baseline.generation,
            "ignored files take no generation"
        );
        check_eq!(
            subject.take_dirty_notices(),
            0,
            "a notice that arrived late, during the snapshot of ignored files"
        );

        // A visible file next to them is dirty, and only it.
        fs::write(subject.join("notes.txt"), "visible").unwrap();
        check!(
            subject.wait_dirty(Duration::from_secs(5)),
            "a visible new file was not announced"
        );
        let snapshot = subject.snapshot_full().unwrap();
        check!(
            snapshot.generation > baseline.generation,
            "a visible file takes a generation: {} after {}",
            snapshot.generation,
            baseline.generation
        );
        check_eq!(
            snapshot.changes,
            std::collections::BTreeMap::from([("notes.txt".to_owned(), Change::file("visible"))]),
            "only the visible file is reported"
        );

        // Kept across a checkout after the snapshot, and across a strict one.
        let committed = tree.clone().file("notes.txt", "visible");
        subject.accept(&snapshot, &committed).expect("accept");
        let other = committed.clone().file("a.txt", "other alpha");
        subject
            .checkout_strict(&other)
            .expect("strict checkout with only ignored files");
        for (path, bytes) in [
            ("target/debug/app.o", "object code"),
            ("target/top.o", "top"),
            ("src/extra.env", "TOKEN=1"),
            ("build.log", "log line"),
        ] {
            check_eq!(
                fs::read(subject.join(path)).ok(),
                Some(bytes.as_bytes().to_vec()),
                "{path} after the checkouts"
            );
        }
        check_eq!(
            observe::listing(&subject.join("target")).unwrap(),
            ["debug", "top.o"],
            "the ignored directory's listing"
        );
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"other alpha".to_vec()),
            "the new tree shows"
        );
        let after = subject.snapshot_full().unwrap();
        check!(
            after.changes.is_empty(),
            "after the checkouts: {:?}",
            after.changes
        );
    });
}
