// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Sharded in-memory inode store.

use std::sync::Arc;
use std::sync::RwLock;

use foldhash::HashMap;
use foldhash::HashMapExt;
use parking_lot::Mutex;

use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode_id_allocator::InodeIdAllocator;
use crate::core_vfs::types::InodeId;

const NUM_SHARDS: usize = 256;

// Align each shard to 128 bytes (two cache lines) to avoid false sharing and
// adjacent-line hardware prefetcher contention across concurrent worker
// threads.
#[repr(align(128))]
struct InodeShard {
    map: RwLock<HashMap<InodeId, Arc<Mutex<Inode>>>>,
}

impl InodeShard {
    fn new() -> Self {
        Self {
            map: RwLock::new(HashMap::new()),
        }
    }
}

#[inline]
fn shard_index(ino: InodeId) -> usize {
    let raw = ino.as_u64();
    ((raw ^ (raw >> 16) ^ (raw >> 44)) as usize) & (NUM_SHARDS - 1)
}

/// A sharded store for in-memory [`Inode`]s.
///
/// Note that Rust helps enforce many concurrency rules, but it is not
/// all-powerful, so callers must obey the following locking discipline:
///
/// Concurrency rules:
/// - Keep the outer shard map lock brief to avoid blocking concurrent
///   filesystem operations. Never run I/O under this lock.
/// - Individual inode locks can be held as long as needed for in-memory state
///   updates, but drop inode locks before synchronous FUSE kernel invalidation
///   (`notify_inval_entry`, `notify_inval_inode`) and before blocking journal
///   I/O (such as `sync`) to avoid deadlocking against kernel callbacks or
///   stalling concurrent operations.
/// - If acquiring multiple inode locks, lock them in order of their inode
///   numbers to prevent deadlocks.
/// - Never acquire an inode lock while holding a shard map lock (this causes
///   deadlocks).
/// - You may acquire a shard map lock while already holding an inode lock.
/// - Outside `InodeStore` internals, prefer higher-level filesystem APIs (such
///   as `lookup`) over manual `Arc<Mutex<Inode>>` locking when possible.
pub struct InodeStore {
    shards: Box<[InodeShard; NUM_SHARDS]>,
    allocator: Box<dyn InodeIdAllocator>,
}

impl InodeStore {
    /// Creates an [`InodeStore`] using `allocator` to mint [`InodeId`]s and
    /// check partition boundaries.
    pub fn new(allocator: impl InodeIdAllocator + 'static) -> Self {
        let shards: Vec<InodeShard> = (0..NUM_SHARDS).map(|_| InodeShard::new()).collect();
        let shards: Box<[InodeShard; NUM_SHARDS]> = shards
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        Self {
            shards,
            allocator: Box::new(allocator),
        }
    }

    /// Allocates a new inode ID for a child created under `parent`.
    pub fn next_inode_id(&self, parent: InodeId) -> InodeId {
        self.allocator.next_inode_id(parent)
    }

    /// Returns `true` if `a` and `b` belong to the same link/rename partition.
    pub fn same_partition(&self, a: InodeId, b: InodeId) -> bool {
        self.allocator.same_partition(a, b)
    }

    /// Inserts `inode` into the store under `inode.id`.
    pub fn store_inode(&self, inode: Inode) {
        let inode_id = inode.id;
        self.shards[shard_index(inode_id)]
            .map
            .write()
            .unwrap()
            .insert(inode_id, Arc::new(Mutex::new(inode)));
    }

    /// Looks up the [`Inode`] handle for `ino`, if present.
    pub fn get_inode(&self, ino: InodeId) -> Option<Arc<Mutex<Inode>>> {
        self.shards[shard_index(ino)]
            .map
            .read()
            .unwrap()
            .get(&ino)
            .cloned()
    }

    /// Removes `ino` from the store, returning its handle if present.
    ///
    /// Warning: removing an inode after it has been exposed to kernel caches
    /// is dangerous — only use this to roll back an unexposed inode (for
    /// example, when initialization fails before attaching or journaling).
    pub fn remove_inode(&self, ino: InodeId) -> Option<Arc<Mutex<Inode>>> {
        self.shards[shard_index(ino)]
            .map
            .write()
            .unwrap()
            .remove(&ino)
    }
}
