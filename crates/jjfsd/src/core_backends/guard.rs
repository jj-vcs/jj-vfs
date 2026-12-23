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

//! The lock of a workspace, which every call of the core holds.
//!
//! * **Shared** for a request that sees or changes one inode. **Exclusive** for
//!   what takes several steps that nobody may see half done: a change of names,
//!   a snapshot, a checkout.
//! * **A writer goes first.** Who comes for a shared guard while somebody waits
//!   for the exclusive one queues behind that. So requests that never pause
//!   can't keep a checkout waiting.
//! * **Nobody waits forever.** Who was passed over goes before the next writer,
//!   so a stream of name changes lets every lookup in between two of them.
//!   `std::sync::RwLock` promises neither.
//! * **Never twice on one thread,** shared or not: a writer that queues in
//!   between would wait for the first and hold up the second. Debug builds
//!   check it (see [`super::order`]).
//! * **Never while waiting for jj-daemon,** or everybody waits with it.
//! * **A panic** under a guard releases it. What the panic left behind is not
//!   the guard's to know.

use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use super::order::Held;
use super::order::Rank;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct WorkspaceGuard {
    queue: Mutex<Queue>,
    /// Shared guards may be free.
    shared: Condvar,
    /// The exclusive guard may be free.
    exclusive: Condvar,
}

#[derive(Default)]
struct Queue {
    readers: usize,
    writing: bool,
    waiting_readers: usize,
    waiting_writers: usize,
    /// How many exclusive guards have ended.
    ended: u64,
    /// Those of the waiting readers that go before the next writer.
    passed_over: usize,
}

/// Whoever has this may call the core.
pub(super) trait Guard {}

/// Others may have one, too.
pub(super) struct Shared<'a> {
    guard: &'a WorkspaceGuard,
    _held: Held,
}

/// Nobody else has a guard.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "no request changes anything yet")
)]
pub(super) struct Exclusive<'a> {
    guard: &'a WorkspaceGuard,
    _held: Held,
}

impl Guard for Shared<'_> {}
impl Guard for Exclusive<'_> {}

impl WorkspaceGuard {
    pub(super) fn shared(&self) -> Shared<'_> {
        let held = Held::take(Rank::Workspace);
        let mut queue = self.queue();
        if queue.writing || queue.waiting_writers > 0 {
            let came = queue.ended;
            queue.waiting_readers += 1;
            queue = self
                .shared
                .wait_while(queue, |queue| {
                    queue.writing || (queue.waiting_writers > 0 && queue.ended == came)
                })
                .unwrap_or_else(PoisonError::into_inner);
            queue.waiting_readers -= 1;
            if queue.ended != came {
                queue.passed_over = queue.passed_over.saturating_sub(1);
            }
        }
        queue.readers += 1;
        Shared {
            guard: self,
            _held: held,
        }
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "no request changes anything yet")
    )]
    pub(super) fn exclusive(&self) -> Exclusive<'_> {
        let held = Held::take(Rank::Workspace);
        let mut queue = self.queue();
        queue.waiting_writers += 1;
        queue = self
            .exclusive
            .wait_while(queue, |queue| {
                queue.writing || queue.readers > 0 || queue.passed_over > 0
            })
            .unwrap_or_else(PoisonError::into_inner);
        queue.waiting_writers -= 1;
        queue.writing = true;
        Exclusive {
            guard: self,
            _held: held,
        }
    }

    /// How many wait, for a shared guard and for the exclusive one.
    #[cfg(test)]
    pub(super) fn waiting(&self) -> (usize, usize) {
        let queue = self.queue();
        (queue.waiting_readers, queue.waiting_writers)
    }

    /// Nothing under this lock can panic, so a poisoned one guards whole
    /// numbers.
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Shared<'_> {
    fn drop(&mut self) {
        let mut queue = self.guard.queue();
        queue.readers -= 1;
        if queue.readers == 0 && queue.waiting_writers > 0 {
            self.guard.exclusive.notify_one();
        }
    }
}

impl Drop for Exclusive<'_> {
    fn drop(&mut self) {
        let mut queue = self.guard.queue();
        queue.writing = false;
        queue.ended = queue.ended.wrapping_add(1);
        queue.passed_over = queue.waiting_readers;
        if queue.waiting_readers > 0 {
            self.guard.shared.notify_all();
        } else {
            self.guard.exclusive.notify_one();
        }
    }
}
