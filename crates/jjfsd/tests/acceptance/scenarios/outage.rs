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
//! Outage: while jj-daemon is unreachable, what jjfsd already read keeps
//! being served, what it has not read fails with `EIO` at once, writes keep
//! working, and when jj-daemon is back everything works again and the
//! writes made meanwhile reach the next snapshot.

use std::fs;
use std::time::Duration;
use std::time::Instant;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Change;
use crate::subject::Subject;

const BOUND: Duration = Duration::from_secs(30);

#[test]
fn outage() {
    harness::run_reading("outage", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        // Read before the outage: the root listing, one file, one directory.
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"alpha".to_vec()),
            "a.txt"
        );
        check_eq!(
            observe::listing(&subject.join("src")).unwrap(),
            ["deep", "lib.rs", "local.env", "main.rs"],
            "src before the outage"
        );
        check_eq!(
            fs::read(subject.join("src/lib.rs")).ok(),
            Some(b"lib".to_vec()),
            "lib.rs"
        );

        subject.stop_daemon();

        // Already read: served from jjfsd's cache. Each answer, its content or
        // its errno, is taken within the bound before any is judged.
        let [a_txt, lib, src] = ["a.txt", "src/lib.rs", "src"].map(|name| {
            let path = subject.join(name);
            observe::within(BOUND, "a read file during the outage", move || {
                let answer = if path.is_dir() {
                    observe::listing(&path)
                } else {
                    fs::read(&path).map(|bytes| vec![String::from_utf8_lossy(&bytes).into_owned()])
                };
                answer.map_err(|error| observe::errno::<()>(Err(error)))
            })
        });
        check_eq!(
            src,
            Ok(["deep", "lib.rs", "local.env", "main.rs"]
                .map(str::to_owned)
                .to_vec()),
            "a read directory during the outage"
        );
        // The one that only reads keeps listings, but no file content yet: it
        // answers each of the two files with EIO. Any other answer, for either,
        // is not that.
        harness::expect_red_for(
            &[Implementation::CoreVfsReadOnly],
            "the jjfsd that only reads keeps no file content it has read yet",
            "no read file is served during the outage",
            || {
                check!(
                    [&a_txt, &lib]
                        .iter()
                        .any(|answer| **answer != Err(Some(libc::EIO))),
                    "no read file is served during the outage"
                );
                check_eq!(
                    a_txt,
                    Ok(vec!["alpha".to_owned()]),
                    "a read file during the outage"
                );
                check_eq!(
                    lib,
                    Ok(vec!["lib".to_owned()]),
                    "a read file in a read directory"
                );
            },
        );
        // Not read: EIO, and not a hang.
        let started = Instant::now();
        let path = subject.join("src/deep");
        let dir = observe::within(BOUND, "an unread directory", move || {
            observe::errno(observe::listing(&path))
        });
        check_eq!(
            dir,
            Some(libc::EIO),
            "an unread directory during the outage"
        );
        let path = subject.join("src/main.rs");
        let file = observe::within(BOUND, "an unread file", move || {
            observe::errno(fs::read(&path))
        });
        check_eq!(file, Some(libc::EIO), "an unread file during the outage");
        check!(
            started.elapsed() < Duration::from_secs(15),
            "EIO was not prompt"
        );

        if harness::takes_changes("writes during the outage") {
            // Writes keep working.
            fs::write(subject.join("offline.txt"), "written offline").unwrap();
            check_eq!(
                fs::read(subject.join("offline.txt")).ok(),
                Some(b"written offline".to_vec()),
                "a file written during the outage"
            );
        }
        subject.restart_daemon();

        // Recovery: jjfsd retries after a pause; wait without assuming how
        // long.
        let deadline = Instant::now() + BOUND;
        let recovered = loop {
            let listing = observe::listing(&subject.join("src/deep"));
            if listing.is_ok() || Instant::now() > deadline {
                break listing;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        check_eq!(
            recovered.ok(),
            Some(vec!["x".to_owned()]),
            "an unread directory after jj-daemon is back"
        );
        check_eq!(
            fs::read(subject.join("src/main.rs")).ok(),
            Some(b"main".to_vec()),
            "an unread file after jj-daemon is back"
        );
        if !harness::takes_changes("a snapshot after the outage") {
            return;
        }
        let changes = subject.snapshot().expect("snapshot after the outage");
        check_eq!(
            changes.get("offline.txt"),
            Some(&Change::file("written offline")),
            "the write made during the outage"
        );
        check_eq!(changes.len(), 1, "nothing else changed: {changes:?}");
        subject.leaves_unretired_changes(
            "the write made during the outage, which no checkout accepted",
        );
    });
}
