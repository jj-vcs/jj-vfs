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

//! A graceful stop: with a non-zero `--shutdown-wait`, SIGTERM makes jjfsd
//! tell jj-daemon that a write is unsnapshotted (a dirty notice with
//! `stopping`) and keep serving until jj-daemon's snapshot and checkout have
//! retired it, or until the wait ends.
//!
//! The fake plays jj-daemon's part of that handshake while jjfsd waits: it
//! first waits for the notice that carries `stopping` (jjfsd must not exit,
//! and must not be answered, before that), then snapshots, then checks out
//! the snapshot's tree. Recorded from legacy:
//!
//! * A tracked write that jj-daemon snapshots and accepts during the stop
//!   survives: jjfsd exits with status 0, nothing is left behind, and after a
//!   restart on the accepted tree the write is served. This half runs with a
//!   long `--shutdown-wait` (it does not rely on the wait to end, only on the
//!   protocol's messages arriving in time); the half below runs with a short
//!   one, since it waits it out.
//! * A tracked write that jj-daemon never snapshots makes jjfsd give up when
//!   the wait ends and exit with status 3 (changes left behind). It is not
//!   served after the restart. The exact edit must still be recoverable from
//!   its staging file before missing replay counts as a known defect. The wait
//!   is the configured `--shutdown-wait`: jjfsd does not give up before it ends
//!   (strict lower bound) and does so in bounded time (generous upper bound,
//!   since a loaded machine slows it).

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;
use std::time::Instant;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Change;
use crate::subject::Exit;
use crate::subject::StartOptions;
use crate::subject::Subject;

/// jjfsd's `--shutdown-wait` in the half that gives up, in seconds: short,
/// since the scenario waits it out.
const SHUTDOWN_WAIT: u32 = 2;

/// jjfsd's `--shutdown-wait` in the handshake half, in seconds. The half ends
/// by the protocol (snapshot, checkout), so the wait only bounds the delay the
/// scenario tolerates between SIGTERM and the snapshot request: with the short
/// wait of the half below, a loaded machine (more than 2 s in between) made
/// jjfsd give up and fail the scenario for the wrong reason. `Subject` allows a
/// stop its configured wait on top of its own timeout.
const HANDSHAKE_WAIT: u32 = 15;

/// How long the fake waits for the notice that carries `stopping`: generous,
/// for a loaded machine.
const NOTICE_WITHIN: Duration = Duration::from_secs(60);

/// The shortest a wait that nobody answers may last: the configured wait less
/// a margin for the clock's granularity and the time between the signal and
/// the start of the wait.
const WAIT_AT_LEAST: Duration = Duration::from_millis(1800);

/// The longest it may take: the wait is not extended with nothing in flight,
/// so this is far above it, only to catch a stop that hangs.
const WAIT_AT_MOST: Duration = Duration::from_secs(30);

#[test]
fn graceful_stop() {
    harness::run("graceful_stop", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let options = StartOptions {
            shutdown_wait: HANDSHAKE_WAIT,
            ..StartOptions::default()
        };
        let mut subject = Subject::start_with(implementation, &tree, &options);

        // jj-daemon snapshots and accepts during the stop.
        fs::write(subject.join("a.txt"), "saved by the stop").unwrap();
        subject.begin_stop();
        check!(
            subject.wait_stopping(NOTICE_WITHIN),
            "jjfsd did not announce the unsnapshotted write with `stopping` after SIGTERM"
        );
        check!(
            subject.is_running(),
            "jjfsd exited before jj-daemon answered the stopping notice"
        );
        let snapshot = subject
            .snapshot_full()
            .expect("snapshot while jjfsd is stopping");
        check_eq!(
            snapshot.changes,
            BTreeMap::from([("a.txt".to_owned(), Change::file("saved by the stop"))]),
            "the snapshot taken during the stop"
        );
        let committed = tree.clone().file("a.txt", "saved by the stop");
        subject
            .accept(&snapshot, &committed)
            .expect("checkout during the stop");
        let exit = subject.finish_stop();
        check_eq!(
            exit,
            Exit::Code(0),
            "jjfsd exits clean once jj-daemon took every write"
        );
        // From here the wait is the short one: the next half waits it out.
        let giving_up = StartOptions {
            shutdown_wait: SHUTDOWN_WAIT,
            ..StartOptions::default()
        };
        subject.start_again_with(&committed, &giving_up);
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"saved by the stop".to_vec()),
            "the write jj-daemon accepted, after the restart"
        );
        // `lost_entries` reads legacy's state layout: only legacy is asked.
        if implementation == Implementation::Legacy {
            check!(
                subject.lost_entries().is_empty(),
                "nothing was left behind: {:?}",
                subject.lost_entries()
            );
        }

        // jj-daemon never snapshots: jjfsd waits, gives up, exits with 3.
        fs::write(subject.join("src/main.rs"), "unsaved").unwrap();
        let stopped_at = Instant::now();
        subject.begin_stop();
        check!(
            subject.wait_stopping(NOTICE_WITHIN),
            "jjfsd did not announce the unsnapshotted write with `stopping` after SIGTERM"
        );
        let exit = subject.finish_stop();
        let waited = stopped_at.elapsed();
        check!(
            waited >= WAIT_AT_LEAST,
            "jjfsd gave up after {waited:?}, before the configured --shutdown-wait of \
             {SHUTDOWN_WAIT}s"
        );
        check!(
            waited <= WAIT_AT_MOST,
            "jjfsd took {waited:?} to give up on a --shutdown-wait of {SHUTDOWN_WAIT}s"
        );
        check_eq!(
            exit,
            Exit::Code(3),
            "jjfsd exits with the changes-left status when nothing snapshotted the write"
        );
        subject.start_again(&committed);
        let served = subject.check_restarted_edit("src/main.rs", "main", "unsaved");
        // What is served again is still a change that no checkout has retired,
        // so the next stop leaves it behind, too.
        if implementation == Implementation::CoreVfs {
            subject.leaves_unretired_changes("the write that jjfsd serves again");
        }
        harness::expect_red_for(
            &[Implementation::Legacy],
            "legacy drops a tracked write nobody snapshotted during the wait (visibly, in lost-*)",
            "write not kept",
            || {
                check!(
                    served,
                    "write not kept: src/main.rs is not served after the stop"
                );
            },
        );
    });
}
