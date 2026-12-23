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

//! A jj-daemon that speaks another major version of the protocol.
//!
//! From the protocol ("Versions"): "A peer with a different major version is
//! refused". At the start jjfsd exits with an error and mounts nothing. On a
//! reconnect the refusal counts as `FAILED_PRECONDITION`, and a jjfsd that
//! holds unretired writes keeps its mount with them. That exit status is 1 is
//! from jjfsd's README.

use std::fs;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Exit;
use crate::subject::Subject;

#[test]
fn other_version() {
    harness::run_reading("other_version", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let refused = Subject::refused_start(implementation, &tree, |fake| {
            *fake.hello_major.lock().unwrap() = 2;
        });
        check_eq!(refused, Exit::Code(1), "the exit at a start");

        if !harness::takes_changes("another version while a write is held") {
            return;
        }
        let mut subject = Subject::start(implementation, &tree);
        fs::write(subject.join("a.txt"), "unretired").unwrap();
        *subject.fake().hello_major.lock().unwrap() = 2;
        let hellos = subject.fake().hello_calls.load(Ordering::SeqCst);
        check!(
            subject.stays_detached(Duration::from_secs(5)),
            "jjfsd attached to a jj-daemon of another major version"
        );
        check!(
            subject.fake().hello_calls.load(Ordering::SeqCst) > hellos,
            "jjfsd did not try to attach again, so it refused nothing"
        );
        check!(subject.is_running(), "jjfsd left with an unretired write");
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"unretired".to_vec()),
            "the unretired write on the mount"
        );
        subject.leaves_unretired_changes("the write, which no snapshot could report");
    });
}
