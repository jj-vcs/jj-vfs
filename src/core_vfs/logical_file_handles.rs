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

//! Sharded mapping from VFS logical file handles to backend descriptors.

use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use foldhash::HashMap;
use foldhash::HashMapExt;

use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::types::FileHandle;

const NUM_SHARDS: usize = 64;

// Align each shard to 128 bytes (two cache lines) to avoid false sharing and
// adjacent-line hardware prefetcher contention across concurrent worker
// threads.
#[repr(align(128))]
struct HandleShard {
    map: Mutex<HashMap<FileHandle, FileDescriptor>>,
}

impl HandleShard {
    fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }
}

#[inline]
fn shard_index(fh: FileHandle) -> usize {
    let raw = fh.as_u64();
    ((raw ^ (raw >> 12)) as usize) & (NUM_SHARDS - 1)
}

/// Sharded table mapping VFS-issued logical [`FileHandle`]s to backend
/// [`FileDescriptor`]s.
///
/// Logical file handle IDs are generated and returned at the VFS boundary,
/// while physical file descriptors are returned by opening backing files.
/// Decoupling the two lets multiple concurrent logical opens share a single
/// underlying physical descriptor (for example, under FUSE passthrough) without
/// exhausting OS file descriptor limits, while also giving stateless backends
/// unique logical handle IDs.
pub struct LogicalFileHandles {
    next_logical_file_handle_id: AtomicU64,
    shards: Box<[HandleShard; NUM_SHARDS]>,
}

impl LogicalFileHandles {
    /// Creates an empty sharded handle table starting logical IDs at `1`.
    pub fn new() -> Self {
        let shards: Vec<HandleShard> = (0..NUM_SHARDS).map(|_| HandleShard::new()).collect();
        let shards: Box<[HandleShard; NUM_SHARDS]> = shards
            .into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!());
        Self {
            next_logical_file_handle_id: AtomicU64::new(1),
            shards,
        }
    }

    /// Allocates the next monotonic logical [`FileHandle`].
    pub fn next_logical_file_handle_id(&self) -> FileHandle {
        FileHandle::new(
            self.next_logical_file_handle_id
                .fetch_add(1, Ordering::Relaxed),
        )
    }

    /// Looks up the [`FileDescriptor`] associated with `logical_fh`, if any.
    pub fn get_physical_fd_from_logical_fh(
        &self,
        logical_fh: FileHandle,
    ) -> Option<FileDescriptor> {
        self.shards[shard_index(logical_fh)]
            .map
            .lock()
            .unwrap()
            .get(&logical_fh)
            .cloned()
    }

    /// Associates `logical_fh` with `physical_fd`.
    pub fn add_mapping_from_logical_fh_to_physical_fd(
        &self,
        logical_fh: FileHandle,
        physical_fd: FileDescriptor,
    ) {
        self.shards[shard_index(logical_fh)]
            .map
            .lock()
            .unwrap()
            .insert(logical_fh, physical_fd);
    }

    /// Removes and returns the [`FileDescriptor`] associated with `logical_fh`.
    pub fn remove_mapping_for_logical_fh(&self, logical_fh: FileHandle) -> Option<FileDescriptor> {
        self.shards[shard_index(logical_fh)]
            .map
            .lock()
            .unwrap()
            .remove(&logical_fh)
    }
}

impl Default for LogicalFileHandles {
    fn default() -> Self {
        Self::new()
    }
}
