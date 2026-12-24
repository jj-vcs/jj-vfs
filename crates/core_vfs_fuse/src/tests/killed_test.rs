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

//! What the kernel says of a thread.

use super::has_pending_kill;
use super::is_killed;

#[test]
fn only_a_pending_sigkill_of_the_thread_counts() {
    let status = |thread: &str, process: &str| {
        format!("Name:\tdd\nState:\tD (disk sleep)\nSigPnd:\t{thread}\nShdPnd:\t{process}\n")
    };
    let none = "0000000000000000";
    // What `dd` had after a kill in a direct read.
    let kill = "0000000000000100";
    assert!(has_pending_kill(&status(kill, kill)));
    assert!(has_pending_kill(&status("0000000000044100", none)));
    assert!(!has_pending_kill(&status(none, none)));
    // SIGTERM and SIGSTOP, for a program that handles the one or is stopped.
    assert!(!has_pending_kill(&status(
        "0000000000044000",
        "0000000000044000"
    )));
    assert!(!has_pending_kill(""));
    assert!(!has_pending_kill("SigPnd:\tnonsense\n"));
}

#[test]
fn who_cannot_be_asked_is_alive() {
    // The kernel gives no thread a number like this.
    for id in [0, u32::MAX, std::process::id()] {
        assert!(!is_killed(id), "{id}");
    }
}
