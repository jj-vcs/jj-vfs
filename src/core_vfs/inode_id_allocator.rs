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

//! Generic inode ID allocation and partition boundary checks.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::core_vfs::types::InodeId;

/// Allocates [`InodeId`]s and optionally defines partition (`EXDEV`)
/// boundaries within a single filesystem mount.
pub trait InodeIdAllocator: Send + Sync {
    /// Allocates a new inode ID for a child created under `parent`.
    ///
    /// Flat filesystems ignore `parent` and return the next monotonic ID;
    /// partitioned mounts (for example, multi-subvolume or multi-workspace
    /// mounts) may preserve partition bits from `parent`.
    fn next_inode_id(&self, parent: InodeId) -> InodeId;

    /// Returns `true` if `a` and `b` belong to the same link/rename partition
    /// (that is, `link` and `rename` between them should not fail with
    /// `EXDEV`).
    ///
    /// Defaults to `true` for flat single-partition mounts.
    fn same_partition(&self, _a: InodeId, _b: InodeId) -> bool {
        true
    }
}

impl<T: InodeIdAllocator + ?Sized> InodeIdAllocator for Arc<T> {
    fn next_inode_id(&self, parent: InodeId) -> InodeId {
        (**self).next_inode_id(parent)
    }

    fn same_partition(&self, a: InodeId, b: InodeId) -> bool {
        (**self).same_partition(a, b)
    }
}

/// Flat, single-partition [`InodeIdAllocator`] that hands out sequential
/// [`InodeId`]s starting after [`InodeId::ROOT`] (or at a caller-chosen start).
pub struct SequentialInodeIdAllocator {
    next_id: AtomicU64,
}

impl Default for SequentialInodeIdAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl SequentialInodeIdAllocator {
    /// Creates an allocator starting right after [`InodeId::ROOT`] (`2`).
    pub const fn new() -> Self {
        Self::starting_at(InodeId::ROOT.as_u64() + 1)
    }

    /// Creates an allocator whose first returned ID is `start`.
    ///
    /// Panics if `start <= InodeId::ROOT.as_u64()`, since [`InodeId::INVALID`]
    /// (`0`) and [`InodeId::ROOT`] (`1`) are reserved.
    pub const fn starting_at(start: u64) -> Self {
        assert!(
            start > InodeId::ROOT.as_u64(),
            "SequentialInodeIdAllocator start must be > InodeId::ROOT"
        );
        Self {
            next_id: AtomicU64::new(start),
        }
    }
}

impl InodeIdAllocator for SequentialInodeIdAllocator {
    fn next_inode_id(&self, _parent: InodeId) -> InodeId {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        assert!(id != 0, "SequentialInodeIdAllocator counter exhausted");
        InodeId::new(id)
    }
}
