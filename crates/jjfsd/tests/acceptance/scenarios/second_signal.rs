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

//! A second SIGTERM while jjfsd waits for a snapshot of its last writes: it
//! stops at once, says that changes are left (status 3), and leaves no mount.
//!
//! From jjfsd's README (`--shutdown-wait`: "a second signal unmounts at
//! once"); the protocol says nothing about it.

use std::fs;
use std::time::Duration;
use std::time::Instant;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Exit;
use crate::subject::StartOptions;
use crate::subject::Subject;

/// The wait that the second signal has to cut short. Nothing else ends it.
const SHUTDOWN_WAIT: u32 = 300;

/// How long a stop "at once" may take on a loaded machine.
const AT_ONCE: Duration = Duration::from_secs(60);

#[test]
fn second_signal() {
    harness::run("second_signal", harness::MOUNT, |implementation| {
        let options = StartOptions {
            shutdown_wait: SHUTDOWN_WAIT,
            ..StartOptions::default()
        };
        let mut subject = Subject::start_with(implementation, &workspace_tree(), &options);
        fs::write(subject.join("a.txt"), "unretired").unwrap();
        subject.begin_stop();
        check!(
            subject.wait_stopping(Duration::from_secs(60)),
            "no notice with `stopping` after the first SIGTERM"
        );
        // It waits, and serves meanwhile.
        std::thread::sleep(Duration::from_secs(1));
        check!(subject.is_running(), "jjfsd did not wait for a snapshot");
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"unretired".to_vec()),
            "the mount while jjfsd waits"
        );

        let second = Instant::now();
        subject.begin_stop();
        let exit = subject.finish_stop();
        let took = second.elapsed();
        check!(took < AT_ONCE, "the second SIGTERM took {took:?}");
        check_eq!(exit, Exit::Code(3), "the exit status with a write left");
    });
}
