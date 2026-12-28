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

//! Answers that have to wait for something, and the threads they wait on.
//!
//! * **Four kinds** ([`Wait`]), each with threads and a queue of its own. The
//!   contents of a large file may take hours on a slow link, and the entries of
//!   a large directory long, too. Neither a small file nor a `stat` that has to
//!   wait must queue behind them.
//! * **Bound:** at most `limit` answers of a kind wait at a time, each on a
//!   thread of its own.
//! * **Threads** start when an answer finds none free, and stay until the
//!   connection ends. So as many are left as ever waited at the same time. An
//!   idle one takes no CPU time, and about 35 KiB of memory with its kernel
//!   stack (measured with 640 of them, 2 MiB of address space each).
//! * **Beyond it** answers queue, in order. The queue has no limit of its own.
//!   Refusing one would fail a program that did nothing wrong, and the kernel
//!   bounds it: a thread that waits for its answer asks for nothing else, and
//!   there are at most `max_background` reads ahead.
//! * **Session workers never wait here.** They only put an answer into the
//!   queue, so requests that can be answered at once go on.
//! * **At the end** of the connection, what has not started is dropped, and
//!   with it its reply. What runs is cancelled, by itself (see
//!   [`Pending::cancelled_by`]) or by the file system (see
//!   [`ReadOperations::connection_ended`]), and is waited for. An unmount alone
//!   ends nothing: programs that still use the mount get their answers.
//!
//! [`ReadOperations::connection_ended`]: crate::ReadOperations::connection_ended

use std::collections::HashMap;
use std::collections::VecDeque;
use std::io;
use std::num::NonZeroUsize;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;

use core_vfs::core_vfs::error::VfsResult;

use crate::invalidate::Serving;

/// What an answer waits for, and so with which others it shares its threads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    /// Something small: a size, a link target.
    Short,
    /// The entries of a directory. A name that is looked up may have to wait
    /// for all of them, too, and many programs for those of one directory.
    Listing,
    /// The bytes of a file that is known to be small enough to come soon. Where
    /// that ends is up to the file system.
    SmallContent,
    /// The bytes of any other file, also if its size is not known yet.
    LargeContent,
}

/// How many answers of each kind may wait at a time. More of them queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WaitLimits {
    pub short: NonZeroUsize,
    pub listing: NonZeroUsize,
    pub small_content: NonZeroUsize,
    pub large_content: NonZeroUsize,
}

/// The answer of an operation: the result, or a wait for it.
#[must_use]
pub enum Answer<T> {
    Ready(VfsResult<T>),
    Pending(Pending<T>),
}

impl<T> Answer<T> {
    /// An answer that `run` waits for (see [`Pending`]).
    pub fn pending(wait: Wait, run: impl FnOnce() -> VfsResult<T> + Send + 'static) -> Self {
        Self::Pending(Pending {
            wait,
            run: Box::new(run),
            cancel: None,
        })
    }

    /// The result, waited for on this thread.
    pub fn wait(self) -> VfsResult<T> {
        match self {
            Self::Ready(result) => result,
            Self::Pending(pending) => pending.run(),
        }
    }
}

/// The rest of an operation that has to wait.
///
/// * **It must end by its own deadline.** Nothing else ends it while the
///   connection lives, and a program that was killed in a read may not be gone
///   before its answer: the kernel waits for it, and the session for the
///   kernel.
/// * **It must end soon after the connection does.** [`Self::cancelled_by`] or
///   [`ReadOperations::connection_ended`] is there to cancel it. The end of a
///   session waits for every answer that has started, without a limit. One may
///   start at that very moment, and must fail at once then.
/// * It may never run: an answer is dropped if the connection ends first. So it
///   must not hold anything that only running it would settle.
///
/// [`ReadOperations::connection_ended`]: crate::ReadOperations::connection_ended
#[must_use = "the operation is given up unless it runs"]
pub struct Pending<T> {
    wait: Wait,
    run: Box<dyn FnOnce() -> VfsResult<T> + Send>,
    cancel: Option<Cancel>,
}

impl<T> Pending<T> {
    /// Calls `cancel` if the connection ends while this answer runs, and only
    /// then. So a file system that outlives the connection can give up this one
    /// wait and keep the others: its own work, and what other transports ask.
    ///
    /// It is called at most once, from another thread, and possibly just before
    /// `run` begins or after it ended. It must not block.
    pub fn cancelled_by(self, cancel: impl FnOnce() + Send + 'static) -> Self {
        Self {
            cancel: Some(Box::new(cancel)),
            ..self
        }
    }

    pub(crate) fn take_cancel(&mut self) -> Option<Cancel> {
        self.cancel.take()
    }

    /// Waits and answers. Blocks, so not for async code nor under a lock.
    pub fn run(self) -> VfsResult<T> {
        (self.run)()
    }

    pub fn kind(&self) -> Wait {
        self.wait
    }
}

type Job = Box<dyn FnOnce() + Send>;

pub(crate) type Cancel = Box<dyn FnOnce() + Send>;

fn start_thread(work: Job) -> io::Result<()> {
    std::thread::Builder::new()
        .name("fuse-waiter".to_owned())
        .spawn(work)
        .map(|_| ())
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<(Job, Option<Cancel>)>,
    /// How to cancel the jobs that run, by the number of the job.
    running: HashMap<u64, Cancel>,
    /// The number of the next job that starts.
    next: u64,
    threads: usize,
    /// Threads that wait for a job.
    idle: usize,
    closed: bool,
}

struct Shared {
    limit: usize,
    /// Starts a thread.
    start: fn(Job) -> io::Result<()>,
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn work(&self) {
        // Like a session worker, a job must not wait for an invalidation: the
        // kernel may hold it back until the job has answered.
        let _serving = Serving::start();
        let mut queue = self.queue();
        loop {
            if let Some((job, cancel)) = queue.waiting.pop_front() {
                // Under the same lock, so `close` finds the job in one place or
                // the other.
                let number = queue.next;
                queue.next += 1;
                if let Some(cancel) = cancel {
                    queue.running.insert(number, cancel);
                }
                drop(queue);
                if catch_unwind(AssertUnwindSafe(job)).is_err() {
                    // Its reply was dropped, which failed the request.
                    tracing::error!("an operation panicked while it waited");
                }
                let cancel = self.queue().running.remove(&number);
                // It may own anything, so it is not dropped under the lock.
                drop(cancel);
                queue = self.queue();
            } else if queue.closed {
                queue.threads -= 1;
                return;
            } else {
                queue.idle += 1;
                queue = self.changed.wait(queue).unwrap_or_else(|e| e.into_inner());
                queue.idle -= 1;
            }
        }
    }
}

/// The threads for one kind of answer (see the module docs).
pub(crate) struct Waiters(Arc<Shared>);

impl Waiters {
    pub(crate) fn new(limit: NonZeroUsize) -> Self {
        Self::with(limit, start_thread)
    }

    fn with(limit: NonZeroUsize, start: fn(Job) -> io::Result<()>) -> Self {
        Self(Arc::new(Shared {
            limit: limit.get(),
            start,
            queue: Mutex::default(),
            changed: Condvar::new(),
        }))
    }

    /// Runs `job` on a thread of its own, as soon as one is free. Drops it if
    /// the session has ended.
    ///
    /// `cancel` is called if the session ends while `job` runs.
    pub(crate) fn submit(&self, job: impl FnOnce() + Send + 'static, cancel: Option<Cancel>) {
        {
            let mut queue = self.0.queue();
            if queue.closed {
                // Dropping `job` answers a request: not under the lock.
                drop(queue);
                return;
            }
            queue.waiting.push_back((Box::new(job), cancel));
            if queue.waiting.len() <= queue.idle || queue.threads == self.0.limit {
                self.0.changed.notify_one();
                return;
            }
            queue.threads += 1;
        }
        let shared = Arc::clone(&self.0);
        if let Err(error) = (self.0.start)(Box::new(move || shared.work())) {
            tracing::warn!(%error, "cannot start a thread for an operation that waits");
            let mut queue = self.0.queue();
            queue.threads -= 1;
            if queue.threads == 0 {
                // Nobody would ever take these.
                let given_up = std::mem::take(&mut queue.waiting);
                drop(queue);
                drop(given_up);
            }
        }
    }

    /// Drops what has not started, now and from now on, and cancels what runs.
    pub(crate) fn close(&self) {
        Self::close_all([self]);
    }

    /// [`Self::close`] for `all`. Nothing is dropped or cancelled before each
    /// of them is closed: that can end a job of another one, whose next would
    /// start.
    pub(crate) fn close_all<const N: usize>(all: [&Self; N]) {
        let closed = all.map(|waiters| {
            let mut queue = waiters.0.queue();
            queue.closed = true;
            waiters.0.changed.notify_all();
            let given_up = std::mem::take(&mut queue.waiting);
            (given_up, std::mem::take(&mut queue.running))
        });
        let running = closed.map(|(given_up, running)| {
            drop(given_up);
            running
        });
        for running in running {
            cancel_each(running.into_values());
        }
    }
}

fn cancel_each(cancels: impl IntoIterator<Item = Cancel>) {
    for cancel in cancels {
        // Each on its own: one that panics must not keep the others.
        if catch_unwind(AssertUnwindSafe(cancel)).is_err() {
            tracing::error!("the cancel of an operation panicked");
        }
    }
}

impl Drop for Waiters {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
#[path = "tests/pending_test.rs"]
mod pending_test;
