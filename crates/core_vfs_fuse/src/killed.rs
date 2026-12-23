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

//! Which programs were killed while they wait for an answer.
//!
//! The kernel lets a killed program go only once it has the answer that it
//! waits for itself. Until then its thread stands there with a `SIGKILL` that
//! is pending, and a signal that ends a program by default is one, too, by
//! then, unless it asks for a core dump. So a program that got a `SIGQUIT` or a
//! `SIGABRT` waits for its answer to the end. A signal that is pending
//! otherwise ends nothing: the program may handle it, or a debugger may take it
//! away.

use std::fs;

/// Whether the thread `id` has a `SIGKILL` that is pending. `id` is that of a
/// FUSE request, which names the thread and not its process.
///
/// Whoever cannot be asked counts as alive: 0 is a program in another pid
/// namespace or the kernel, and a thread that is gone waits for nothing, but
/// others may wait for what it asked for. No other thread gets the number while
/// this one waits.
pub(crate) fn is_killed(id: u32) -> bool {
    id != 0
        && fs::read_to_string(format!("/proc/{id}/status"))
            .is_ok_and(|status| has_pending_kill(&status))
}

/// `SigPnd` are the signals of the thread alone. A signal that kills the whole
/// process is with each of its threads.
fn has_pending_kill(status: &str) -> bool {
    const KILL: u64 = 1 << (libc::SIGKILL - 1);
    status
        .lines()
        .find_map(|line| line.strip_prefix("SigPnd:"))
        .and_then(|signals| u64::from_str_radix(signals.trim(), 16).ok())
        .is_some_and(|signals| signals & KILL != 0)
}

#[cfg(test)]
#[path = "tests/killed_test.rs"]
mod killed_test;
