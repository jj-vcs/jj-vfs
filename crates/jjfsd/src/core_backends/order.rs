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

//! The order in which one thread may take the locks here.
//!
//! * **The order:** [`Rank`], top to bottom. A thread takes only locks below
//!   the ones it holds, so no two threads can wait for each other. It holds at
//!   most one of each rank.
//! * **Checked in debug builds,** and so by every test: a lock out of order
//!   panics before it is waited for, whether another thread is in the way or
//!   not. In a release build a [`Held`] is empty and costs nothing.
//! * **Not covered:** the core's inode locks, which come after the workspace
//!   guard and before the state of a node, by ascending number. The core takes
//!   them itself. Nor what is taken for one map access and calls nothing: the
//!   shard locks of the store, the tables here, and the queue of the workspace
//!   guard. Nor the turn to store the time of a node
//!   ([`NodeState::turn_to_store`]): it comes in the place of [`Rank::Kept`],
//!   never with that, and only the state of the same node is locked under it.
//! * **Shared with the default `jjfsd`:** the overlay, the classifier, the
//!   index of the overlay and the rule cell of a `.gitignore`, in this order
//!   and after everything here. That code nests them: the classifier writes the
//!   index under its own lock, so that both say the same.

#[cfg(debug_assertions)]
use std::cell::RefCell;
use std::marker::PhantomData;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;

#[cfg(test)]
mod tests;

/// The locks, in the order in which they are taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Rank {
    /// See [`super::guard`].
    Workspace,
    /// The turn of one file, held across a call of the core and so over the
    /// lock of its inode (see [`super::file::FileState::hand_mode`]).
    Turn,
    /// What is kept of new entries (see [`super::inode_states::Kept`]). The
    /// core may hold inode locks, so nobody waits for one under it.
    Kept,
    /// The state of one node.
    Node,
}

#[cfg(debug_assertions)]
thread_local! {
    /// What this thread holds.
    static HELD: RefCell<Vec<Rank>> = const { RefCell::new(Vec::new()) };
}

/// Notes that this thread holds a lock. It must stay on its thread.
#[derive(Debug)]
pub(super) struct Held {
    #[cfg(debug_assertions)]
    rank: Rank,
    _of_this_thread: PhantomData<*const ()>,
}

impl Held {
    /// To call before the lock is taken: a wrong order may never return from
    /// it.
    #[cfg_attr(not(debug_assertions), expect(unused_variables))]
    pub(super) fn take(rank: Rank) -> Self {
        #[cfg(debug_assertions)]
        HELD.with_borrow_mut(|held| {
            assert!(
                held.iter().all(|other| *other < rank),
                "takes the lock {rank:?} while it holds {held:?}"
            );
            held.push(rank);
        });
        Self {
            #[cfg(debug_assertions)]
            rank,
            _of_this_thread: PhantomData,
        }
    }

    /// To call before a lock without a rank that comes in the place of `rank`.
    #[cfg_attr(not(debug_assertions), expect(unused_variables))]
    fn check_before(rank: Rank) {
        #[cfg(debug_assertions)]
        HELD.with_borrow(|held| {
            assert!(
                held.iter().all(|other| *other < rank),
                "takes a turn at {rank:?} while it holds {held:?}"
            );
        });
    }

    /// To call before a wait for jj-daemon, which no lock may be held over.
    pub(super) fn check_none() {
        #[cfg(debug_assertions)]
        HELD.with_borrow(|held| {
            assert!(held.is_empty(), "waits while it holds {held:?}");
        });
    }
}

#[cfg(debug_assertions)]
impl Drop for Held {
    fn drop(&mut self) {
        HELD.with_borrow_mut(|held| held.retain(|other| *other != self.rank));
    }
}

/// The state of one node, under its lock.
pub(super) struct NodeState<T> {
    inner: Mutex<T>,
    /// See [`Self::turn_to_store`]. It guards nothing in memory.
    storing: Mutex<()>,
    /// What it is of, for the error.
    of: &'static str,
}

pub(super) struct NodeGuard<'a, T> {
    inner: MutexGuard<'a, T>,
    _held: Held,
}

impl<T> NodeState<T> {
    pub(super) fn new(of: &'static str, inner: T) -> Self {
        Self {
            inner: Mutex::new(inner),
            storing: Mutex::default(),
            of,
        }
    }

    /// The right to store the time of this node. Who has it reads the time and
    /// stores it before anybody else does, so no older time comes after a newer
    /// one. It is held over an append to one file.
    pub(super) fn turn_to_store(&self) -> MutexGuard<'_, ()> {
        Held::check_before(Rank::Kept);
        // After a panic the time counts as not stored.
        self.storing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A panic under the lock may have left half a change, so the node fails
    /// from then on.
    pub(super) fn lock(&self) -> VfsResult<NodeGuard<'_, T>> {
        let held = Held::take(Rank::Node);
        let inner = self.inner.lock().map_err(|_poisoned| {
            VfsError::internal(format!("the state of a {} was left half-changed", self.of))
        })?;
        Ok(NodeGuard { inner, _held: held })
    }
}

impl<'a, T> NodeGuard<'a, T> {
    /// The lock, for one part of what it guards.
    pub(super) fn part<U>(
        self,
        part: fn(&T) -> &U,
        part_mut: fn(&mut T) -> &mut U,
    ) -> Part<'a, T, U> {
        Part {
            guard: self,
            part,
            part_mut,
        }
    }
}

/// See [`NodeGuard::part`].
pub(super) struct Part<'a, T, U> {
    guard: NodeGuard<'a, T>,
    part: fn(&T) -> &U,
    part_mut: fn(&mut T) -> &mut U,
}

impl<T, U> Deref for Part<'_, T, U> {
    type Target = U;

    fn deref(&self) -> &U {
        (self.part)(&self.guard)
    }
}

impl<T, U> DerefMut for Part<'_, T, U> {
    fn deref_mut(&mut self) -> &mut U {
        (self.part_mut)(&mut self.guard)
    }
}

impl<T> Deref for NodeGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.inner
    }
}

impl<T> DerefMut for NodeGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.inner
    }
}
