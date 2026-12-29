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

//! Dropping what the kernel cached about entries and inodes.
//!
//! * An invalidation can wait in the kernel for a request in progress on the
//!   same directory or file. Sent from the callback that serves that request,
//!   it waits for itself. So requests only record, and a thread of its own
//!   sends.
//! * What a request records is sent once the request is answered, also if
//!   something had recorded the same before. Until then the sender waits here,
//!   not in the kernel. It can still wait there for another request.
//! * In the kernel no signal reaches the sender, not even the end of the
//!   process. If that ends with a request unanswered for which the sender
//!   waits, neither ever goes on. So a process that leaves a mount in use calls
//!   [`Leaving::end`](crate::Leaving::end) first.
//! * Recording takes no lock but the queue's own and never waits for the
//!   kernel, so it is allowed under inode locks.
//! * The queue holds each pending invalidation once, or once more after a new
//!   wait for lookups, so a blocked sender costs memory for what changed, not
//!   for how often. The first in the queue, once it waits for answers, is
//!   closed: a later request queues its own, or requests that overlap without
//!   end could keep the first from ever being sent.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::collections::hash_map::Entry as MapEntry;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpOrigin;
use core_vfs::core_vfs::types::InodeId;

use crate::convert::fuser_inode;

thread_local! {
    static SERVING: Cell<bool> = const { Cell::new(false) };
    /// What the current request has recorded: the queues and the numbers there.
    static RECORDED: RefCell<Vec<(Arc<Shared>, u64)>> = const { RefCell::new(Vec::new()) };
}

/// Marks the current thread as one that serves a request.
pub(crate) struct Serving(());

impl Serving {
    pub(crate) fn start() -> Self {
        SERVING.set(true);
        Self(())
    }

    /// The request has its answer, or never gets one. The thread may serve
    /// another one now.
    pub(crate) fn answered(&self) {
        for (shared, number) in RECORDED.take() {
            shared.queue().let_go(number);
            shared.changed.notify_all();
        }
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.answered();
        SERVING.set(false);
    }
}

fn refuse_while_serving() -> VfsResult<()> {
    if SERVING.get() {
        return Err(VfsError::failed_precondition(
            "a request cannot wait for a kernel cache invalidation",
        )
        .with_errno(libc::EDEADLK));
    }
    Ok(())
}

/// The kernel's caches of one mount, invalidated on the calling thread.
///
/// Each call can wait for a request in progress, so hold no lock a request
/// needs. On a thread that serves a request, calls fail with `EDEADLK`.
#[derive(Clone, Debug)]
pub struct KernelCache(fuser::Notifier);

impl KernelCache {
    pub(crate) fn new(notifier: fuser::Notifier) -> Self {
        Self(notifier)
    }

    /// Drops the entry `name` of `parent`, also a negative one.
    pub fn invalidate_entry(&self, parent: InodeId, name: &OsStr) -> VfsResult<()> {
        refuse_while_serving()?;
        Ok(self.0.inval_entry(fuser_inode(parent), name)?)
    }

    /// Drops the attributes of `ino` and its cached data from `offset` on, for
    /// `len` bytes, or to the end if `len` is not positive. A negative
    /// `offset` keeps the data.
    pub fn invalidate_inode(&self, ino: InodeId, offset: i64, len: i64) -> VfsResult<()> {
        refuse_while_serving()?;
        Ok(self.0.inval_inode(fuser_inode(ino), offset, len)?)
    }
}

/// No entry can have this name. To drop an entry the kernel takes the lock of
/// the directory, which a lookup holds until it has used its answer. Only then
/// it finds that there is no such entry.
const NO_NAME: &str = "/";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Invalidation {
    Entry(InodeId, OsString),
    /// Nothing to forget: a wait for the lookups in this directory.
    Lookups(InodeId),
    Attributes(InodeId),
    /// Attributes, and so many bytes of data from an offset on.
    Data(InodeId, i64, i64),
    /// Attributes and data. For a directory, its cached listing.
    Inode(InodeId),
}

/// Where the sender delivers to. A trait so that tests need no mount.
pub(crate) trait Target: Send + 'static {
    fn entry(&self, parent: InodeId, name: &OsStr) -> VfsResult<()>;
    fn inode(&self, ino: InodeId, offset: i64, len: i64) -> VfsResult<()>;
}

impl Target for KernelCache {
    fn entry(&self, parent: InodeId, name: &OsStr) -> VfsResult<()> {
        self.invalidate_entry(parent, name)
    }

    fn inode(&self, ino: InodeId, offset: i64, len: i64) -> VfsResult<()> {
        self.invalidate_inode(ino, offset, len)
    }
}

#[derive(Default)]
struct Queue {
    /// Whether a mount is there. Without one the kernel caches nothing, so
    /// nothing is recorded.
    attached: bool,
    /// Counts the mounts, so that the sender of an earlier one ends even if it
    /// was still in the kernel when the next one came.
    mounts: u64,
    pending: VecDeque<Invalidation>,
    /// The numbers of those in `pending` that a request without an answer has
    /// recorded, and how often such requests did.
    held: HashMap<u64, usize>,
    /// How many senders are in the kernel: also those of earlier mounts.
    sending: usize,
    /// Nothing more is sent to this mount.
    ended: bool,
    /// What is in `pending` and not closed, each with the number of its last
    /// delivery.
    known: HashMap<Invalidation, u64>,
    /// The number of the last [`Invalidation::Lookups`].
    lookups: u64,
    /// Invalidations ever queued and ever delivered. The sender works in
    /// order, so the first `delivered` ones are done.
    queued: u64,
    delivered: u64,
    /// The number of the last delivery that was refused, and why. Earlier ones
    /// need no memory: whoever has not heard of them has not heard of this one.
    refused: Option<(u64, InodeId, VfsError)>,
}

impl Queue {
    /// One record of `number` has its answer. Nothing to do if the mount of
    /// that request is gone.
    fn let_go(&mut self, number: u64) {
        if let MapEntry::Occupied(mut records) = self.held.entry(number) {
            *records.get_mut() -= 1;
            if *records.get() == 0 {
                records.remove();
            }
        }
    }

    /// Takes the next one to deliver. `None` if there is none, or if it waits
    /// for an answer. It is closed in any case: what is recorded from now on
    /// needs another one.
    fn take_next(&mut self) -> Option<Invalidation> {
        let number = self.delivered + 1;
        let next = self.pending.front()?;
        if self.known.get(next) == Some(&number) {
            self.known.remove(next);
        }
        if self.held.contains_key(&number) {
            return None;
        }
        self.pending.pop_front()
    }
}

struct Shared {
    origin: OpOrigin,
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Shared {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// If this thread serves a request, `number` waits for its answer.
    fn hold(self: &Arc<Self>, queue: &mut Queue, number: u64) {
        if SERVING.get() {
            *queue.held.entry(number).or_default() += 1;
            RECORDED.with_borrow_mut(|all| all.push((Arc::clone(self), number)));
        }
    }
}

/// Records what the kernel must forget, and has it sent from another thread.
///
/// Made before the mount, so that whoever changes files other than through the
/// mount can have it. The kernel already knows the changes that came through
/// the mount, whose requests carry [`Self::origin`].
///
/// **One value is one caller.** Each hears of every refusal at its next
/// [`Self::flush`], also if another one flushed first. So give each caller a
/// clone, once, and do not share one between callers. A clone has heard of what
/// the original had.
pub struct Invalidator {
    shared: Arc<Shared>,
    /// The caller has heard of refusals up to this delivery.
    told: AtomicU64,
}

impl Clone for Invalidator {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            told: AtomicU64::new(self.told.load(Ordering::SeqCst)),
        }
    }
}

impl Default for Invalidator {
    fn default() -> Self {
        Self::new()
    }
}

impl Invalidator {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                origin: OpOrigin::next(),
                queue: Mutex::default(),
                changed: Condvar::new(),
            }),
            told: AtomicU64::new(0),
        }
    }

    /// The origin of the requests of the mount.
    pub fn origin(&self) -> OpOrigin {
        self.shared.origin
    }

    /// Records that `name` in `parent` appeared, vanished or changed inode.
    pub fn entry(&self, parent: InodeId, name: &OsStr) {
        self.record(Invalidation::Entry(parent, name.to_owned()));
    }

    /// Has the kernel finish the lookups in `parent` that run now, before it
    /// hears of anything recorded after this.
    ///
    /// For an inode that was changed in place. Record this first, and then
    /// [`Self::inode`] or [`Self::attributes`]: the answer to a first lookup may
    /// be older than the change and still on its way. The kernel has no inode
    /// yet then, so the second alone would do nothing, and the kernel would
    /// keep the old attributes.
    pub fn lookups(&self, parent: InodeId) {
        self.record(Invalidation::Lookups(parent));
    }

    /// Records that attributes of `ino` changed, and its data did not.
    pub fn attributes(&self, ino: InodeId) {
        self.record(Invalidation::Attributes(ino));
    }

    /// Records that attributes and data of `ino` changed, or for a directory
    /// its entries.
    pub fn inode(&self, ino: InodeId) {
        self.record(Invalidation::Inode(ino));
    }

    /// The same for `len` bytes of the data from `offset` on, and the rest of
    /// their pages. The kernel first writes back what programs have stored in
    /// what it forgets through a mapping. So this leaves alone what they have
    /// stored elsewhere in the file.
    pub fn data(&self, ino: InodeId, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        match (i64::try_from(offset), i64::try_from(len)) {
            (Ok(from), Ok(len)) if from.checked_add(len).is_some() => {
                self.record(Invalidation::Data(ino, from, len));
            }
            _ => self.inode(ino),
        }
    }

    /// Waits until the kernel took everything recorded before this call.
    ///
    /// Fails if the kernel refused one since the last flush of this caller, or
    /// with `ETIMEDOUT`; the kernel may then go on answering from stale caches.
    /// One for what the kernel does not have (`ENOENT`) is done, not refused.
    /// Who recorded the refused one is not known, so it fails a flush of every
    /// caller. One that comes while this returns can fail the next flush, too.
    ///
    /// Hold no lock a request needs. On a thread that serves a request it fails
    /// with `EDEADLK` at once.
    pub fn flush(&self, timeout: Duration) -> VfsResult<()> {
        refuse_while_serving()?;
        let deadline = Instant::now() + timeout;
        // Read before the wait: flushes of one caller at the same time all hear
        // of a refusal.
        let told = self.told.load(Ordering::SeqCst);
        let mut queue = self.queue();
        let target = queue.queued;
        while queue.attached && !queue.ended && queue.delivered < target {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            queue = self
                .shared
                .changed
                .wait_timeout(queue, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let reached = queue.delivered.min(target);
        let refused = queue.refused.clone();
        drop(queue);
        self.told.fetch_max(reached, Ordering::SeqCst);
        if let Some((number, _, error)) = refused
            && number > told
        {
            return Err(error);
        }
        if reached < target {
            return Err(VfsError::deadline_exceeded(
                "the kernel did not take every cache invalidation in time",
            ));
        }
        Ok(())
    }

    /// The inode of the last invalidation that the kernel refused; for a name
    /// its directory.
    pub fn refused(&self) -> Option<InodeId> {
        self.queue().refused.as_ref().map(|(_, ino, _)| *ino)
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.shared.queue()
    }

    /// Sends nothing more, and waits until the last one is out of the kernel.
    /// Returns whether it is within `limit`. A flush fails from now on, unless
    /// all that it waits for was sent.
    pub(crate) fn end(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut queue = self.queue();
        queue.ended = true;
        self.shared.changed.notify_all();
        while queue.sending > 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            queue = self
                .shared
                .changed
                .wait_timeout(queue, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }

    fn record(&self, invalidation: Invalidation) {
        let mut queue = self.queue();
        if !queue.attached {
            return;
        }
        // Not enough if it comes before a wait for lookups.
        let is_wait = matches!(invalidation, Invalidation::Lookups(_));
        let known = queue.known.get(&invalidation).copied();
        if let Some(number) = known.filter(|number| is_wait || *number >= queue.lookups) {
            self.shared.hold(&mut queue, number);
            return;
        }
        queue.queued += 1;
        let number = queue.queued;
        if is_wait {
            queue.lookups = number;
        }
        self.shared.hold(&mut queue, number);
        queue.known.insert(invalidation.clone(), number);
        queue.pending.push_back(invalidation);
        self.shared.changed.notify_all();
    }

    /// Starts sending to `target`, until [`Self::detach`]. Fails if there is a
    /// mount already: its kernel caches would no longer be invalidated.
    pub(crate) fn attach(&self, target: impl Target) -> std::io::Result<()> {
        let mount = {
            let mut queue = self.queue();
            if queue.attached {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::ResourceBusy,
                    "the invalidator serves another mount",
                ));
            }
            queue.attached = true;
            queue.mounts += 1;
            queue.mounts
        };
        let this = self.clone();
        let spawned = std::thread::Builder::new()
            .name("fuse-invalidate".to_owned())
            .spawn(move || this.send_to(&target, mount));
        if spawned.is_err() {
            self.detach();
        }
        spawned.map(|_| ())
    }

    /// The mount is gone, and with it what the kernel cached.
    pub(crate) fn detach(&self) {
        let mut queue = self.queue();
        *queue = Queue {
            queued: queue.queued,
            delivered: queue.queued,
            mounts: queue.mounts,
            sending: queue.sending,
            ..Queue::default()
        };
        self.shared.changed.notify_all();
    }

    fn send_to(&self, target: &impl Target, mount: u64) {
        let ended = |queue: &Queue| !queue.attached || queue.ended || queue.mounts != mount;
        let mut queue = self.queue();
        loop {
            if ended(&queue) {
                return;
            }
            let Some(next) = queue.take_next() else {
                queue = self
                    .shared
                    .changed
                    .wait(queue)
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            };
            queue.sending += 1;
            drop(queue);
            let result = match &next {
                Invalidation::Entry(parent, name) => target.entry(*parent, name),
                Invalidation::Lookups(parent) => target.entry(*parent, OsStr::new(NO_NAME)),
                Invalidation::Attributes(ino) => target.inode(*ino, -1, 0),
                Invalidation::Data(ino, offset, len) => target.inode(*ino, *offset, *len),
                Invalidation::Inode(ino) => target.inode(*ino, 0, -1),
            };
            queue = self.queue();
            queue.sending -= 1;
            self.shared.changed.notify_all();
            if !queue.attached || queue.mounts != mount {
                return;
            }
            queue.delivered += 1;
            match result {
                Ok(()) => {}
                // Usual for a file that was unlinked and closed meanwhile.
                Err(error) if error.errno() == libc::ENOENT => {
                    tracing::debug!(?next, "the kernel has nothing cached to drop");
                }
                Err(error) => {
                    tracing::warn!(?next, %error, "the kernel refused a cache invalidation");
                    let (Invalidation::Entry(ino, _)
                    | Invalidation::Lookups(ino)
                    | Invalidation::Attributes(ino)
                    | Invalidation::Data(ino, ..)
                    | Invalidation::Inode(ino)) = next;
                    queue.refused = Some((queue.delivered, ino, error));
                }
            }
            self.shared.changed.notify_all();
        }
    }
}

#[cfg(test)]
#[path = "tests/invalidate_test.rs"]
mod tests;
