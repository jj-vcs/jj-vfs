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

//! The registry of all inodes (README, "InodeStore").
//! Status: contract; change it only through Bogdan.
//!
//! # Locking baseline
//!
//! The README keeps a map `RwLock` plus one `Mutex` per inode. For the demo
//! the store holds **one store-wide mutex** over all inodes instead (C-C).
//! Callers never take it directly: they go through the functions in
//! [`crate::locking`], which keep the README's names and topology types and
//! hand out a [`LockedInodes`] view. Per-inode locks can replace the single
//! mutex after the demo without changing those callers.
//!
//! * Inode numbers come from an atomic counter ([`InodeAllocator`]) that needs
//!   no lock, so a hydrator can number new children while vfs_core holds the
//!   store lock.
//! * The store knows the mount owner ([`InodeStore::owner`]). Children that a
//!   backend creates on its own (hydration) belong to the owner, not to whoever
//!   looks them up first.
//! * Inodes are never removed, except by [`LockedInodes::remove_inode`] to roll
//!   back a creation that failed before the kernel saw the inode (README:
//!   "exposed inodes may still be cached by the kernel").
//!
//! [`LockedInodes`]: crate::locking::LockedInodes
//! [`LockedInodes::remove_inode`]: crate::locking::LockedInodes::remove_inode

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::error::VfsError;
use crate::error::VfsResult;
use crate::inode::Inode;
use crate::types::INodeNo;
use crate::types::WorkspaceId;
use crate::types::decode_inode;
use crate::types::encode_inode;
use crate::user_context::UserContext;

/// Hands out inode numbers. Cloning shares the counter. vfs_core registers
/// one in [`FsContext::extensions`] so that directory backends can number
/// children they create on their own.
///
/// README: `next_inode_id: AtomicU64` initialised to `INodeNo::ROOT + 1`;
/// one counter for the local part, the workspace taken from the parent.
///
/// [`FsContext::extensions`]: crate::fs_context::FsContext::extensions
#[derive(Clone, Debug)]
pub struct InodeAllocator {
    next_local: Arc<AtomicU64>,
}

impl InodeAllocator {
    /// A counter whose first number is the one after [`INodeNo::ROOT`].
    pub fn new() -> Self {
        Self {
            next_local: Arc::new(AtomicU64::new(INodeNo::ROOT.as_u64() + 1)),
        }
    }

    /// The next inode number in `workspace`.
    pub fn next_for_workspace(&self, workspace: Option<WorkspaceId>) -> INodeNo {
        encode_inode(workspace, self.next_local.fetch_add(1, Ordering::Relaxed))
    }

    /// The next inode number in the same workspace as `parent` (README:
    /// `next_inode_id(parent)`).
    pub fn next_for_parent(&self, parent: INodeNo) -> INodeNo {
        self.next_for_workspace(decode_inode(parent).0)
    }

    /// Moves the counter forward so the next local number is at least
    /// `next_local` (README: `set_next_inode_id`, via `fetch_max`). Never
    /// moves it back.
    pub fn set_next_local(&self, next_local: u64) {
        self.next_local.fetch_max(next_local, Ordering::Relaxed);
    }
}

impl Default for InodeAllocator {
    fn default() -> Self {
        Self::new()
    }
}

/// The inodes behind the store-wide lock. Only [`crate::locking`] reaches
/// into it.
pub(crate) struct StoreState {
    pub(crate) inodes: HashMap<INodeNo, Inode>,
}

/// All inodes of one mount, behind one mutex.
pub struct InodeStore {
    state: Mutex<StoreState>,
    allocator: InodeAllocator,
    owner: UserContext,
}

impl InodeStore {
    /// A store holding only `root`, for a mount owned by `owner`.
    ///
    /// # Panics
    ///
    /// If `root.id` is not [`INodeNo::ROOT`].
    pub fn new(root: Inode, owner: UserContext) -> Self {
        assert_eq!(
            root.id,
            INodeNo::ROOT,
            "the root inode must be INodeNo::ROOT"
        );
        Self {
            state: Mutex::new(StoreState {
                inodes: HashMap::from([(root.id, root)]),
            }),
            allocator: InodeAllocator::new(),
            owner,
        }
    }

    /// The user who owns the mount, and every inode a backend creates on its
    /// own.
    pub fn owner(&self) -> UserContext {
        self.owner
    }

    /// The shared inode number allocator.
    pub fn allocator(&self) -> &InodeAllocator {
        &self.allocator
    }

    /// README: `next_inode_id(parent)`.
    pub fn next_inode_id(&self, parent: INodeNo) -> INodeNo {
        self.allocator.next_for_parent(parent)
    }

    /// README: `next_inode_id_for_workspace`.
    pub fn next_inode_id_for_workspace(&self, workspace: Option<WorkspaceId>) -> INodeNo {
        self.allocator.next_for_workspace(workspace)
    }

    /// README: `set_next_inode_id`.
    pub fn set_next_inode_id(&self, next_local: u64) {
        self.allocator.set_next_local(next_local);
    }

    /// Takes the store-wide lock. Fails with `Internal` if a thread panicked
    /// while holding it. Only [`crate::locking`] calls this.
    pub(crate) fn lock_state(&self) -> VfsResult<MutexGuard<'_, StoreState>> {
        self.state.lock().map_err(|poisoned| {
            VfsError::internal(format!("inode store lock poisoned: {poisoned}"))
        })
    }
}
