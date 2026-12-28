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
//! Deadlines: a slow jj-daemon makes an operation fail or wait as jjfsd's
//! call deadline says, never hang.
//!
//! Contract, for every implementation: a tree read slower than the call
//! deadline fails the listing with `EIO`, a file read that is answered and
//! then sends no data fails with `EIO`, a tree read that is slow but inside the
//! deadline works, another file still reads, and no call outlasts `BOUND`.
//!
//! Legacy characterization, checked for legacy only: it waits for a slow
//! answer (at least 2 s), fails at its 10 s deadline and idle deadline (at
//! least 9 s, a little less for scheduling), and retries a failed tree read
//! after a 1 s pause.

use std::time::Duration;
use std::time::Instant;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Subject;

/// Far above the 10 s deadline: a call that does not end by then hangs.
const BOUND: Duration = Duration::from_secs(40);
/// Legacy characterization: longer than its 1 s pause between retries.
const RETRY_PAUSE: Duration = Duration::from_millis(1300);

#[test]
fn deadlines() {
    harness::run_reading("deadlines", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let subject = Subject::start(implementation, &tree);

        // Slow, inside the deadline: it waits and works.
        *subject.fake().read_tree_delay.lock().unwrap() = Duration::from_secs(2);
        let path = subject.join("src");
        let started = Instant::now();
        let names = observe::within(BOUND, "a slow tree read", move || observe::listing(&path))
            .expect("a tree read inside the deadline works");
        check_eq!(
            names,
            ["deep", "lib.rs", "local.env", "main.rs"],
            "the listing after a slow tree read"
        );
        // Lower bound: legacy characterization (it waits for the slow answer
        // instead of failing early); the upper bound is the contract.
        if implementation == Implementation::Legacy {
            check!(
                started.elapsed() >= Duration::from_secs(2),
                "the listing did not wait for the slow answer"
            );
        }

        // Slower than the deadline: EIO, bounded.
        *subject.fake().read_tree_delay.lock().unwrap() = Duration::from_secs(120);
        let path = subject.join("src/deep");
        let started = Instant::now();
        let failed = observe::within(BOUND, "a tree read past the deadline", move || {
            observe::errno(observe::listing(&path))
        });
        check_eq!(failed, Some(libc::EIO), "listing past the deadline");
        // Lower bound: legacy characterization of its 10 s call deadline (a
        // little less, for scheduling). The upper bound (`BOUND`) is the
        // contract: never hang.
        if implementation == Implementation::Legacy {
            check!(
                started.elapsed() >= Duration::from_secs(9),
                "failed before the deadline: {:?}",
                started.elapsed()
            );
        }

        *subject.fake().read_tree_delay.lock().unwrap() = Duration::ZERO;
        // Transient: legacy characterization (it retries after a 1 s pause
        // and then works once jj-daemon is fast). Another implementation may
        // retry sooner or later, so the pause is not a contract.
        if implementation == Implementation::Legacy {
            std::thread::sleep(RETRY_PAUSE);
            check_eq!(
                observe::listing(&subject.join("src/deep")).ok(),
                Some(vec!["x".to_owned()]),
                "the listing after jj-daemon is fast again"
            );
        }

        // A file read that is answered, and stalls before its first byte.
        *subject.fake().read_stall_after.lock().unwrap() = Some(0);
        let path = subject.join("src/lib.rs");
        let started = Instant::now();
        let failed = observe::within(BOUND, "a stalled file read", move || {
            observe::errno(std::fs::read(&path))
        });
        check_eq!(failed, Some(libc::EIO), "a stalled file read");
        // Lower bound: legacy characterization of its idle deadline.
        if implementation == Implementation::Legacy {
            check!(
                started.elapsed() >= Duration::from_secs(9),
                "failed before the deadline: {:?}",
                started.elapsed()
            );
        }
        *subject.fake().read_stall_after.lock().unwrap() = None;
        check_eq!(
            std::fs::read(subject.join("src/main.rs")).ok(),
            Some(b"main".to_vec()),
            "another file after the stall"
        );
    });
}
