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

//! Kernel file handles mapped to backend descriptors (README,
//! "LogicalFileHandles"). Owner: package A3.
//!
//! The handle number the kernel sees is allocated here from a counter that
//! starts at 1 (0 is never used), and maps to the backend's
//! `FileDescriptor`. With passthrough off, every open gets its own entry
//! (usually `FileDescriptor::Stateless`). Directory handles use a second
//! table of the same type (README: `next_directory_handle_id`), mapping to
//! the backend's own directory handle.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::backends::FileDescriptor;
use crate::types::FileHandle;

/// The table of open logical handles. Thread-safe; takes its own small lock,
/// never while waiting on I/O.
pub struct LogicalFileHandles {
    next_logical_file_handle_id: AtomicU64,
    active_logical_file_handles: Mutex<HashMap<FileHandle, FileDescriptor>>,
}

impl LogicalFileHandles {
    /// An empty table whose first handle is 1.
    pub fn new() -> Self {
        Self {
            next_logical_file_handle_id: AtomicU64::new(1),
            active_logical_file_handles: Mutex::new(HashMap::new()),
        }
    }

    /// The map, even if a thread panicked while holding the lock: every
    /// update is a single map operation, so the map is never half changed.
    fn handles(&self) -> MutexGuard<'_, HashMap<FileHandle, FileDescriptor>> {
        self.active_logical_file_handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registers `fd` and returns a fresh handle for the kernel.
    pub fn insert(&self, fd: FileDescriptor) -> FileHandle {
        let fh = FileHandle::new(
            self.next_logical_file_handle_id
                .fetch_add(1, Ordering::Relaxed),
        );
        self.handles().insert(fh, fd);
        fh
    }

    /// The descriptor behind `fh`, if it is open.
    pub fn get(&self, fh: FileHandle) -> Option<FileDescriptor> {
        self.handles().get(&fh).cloned()
    }

    /// Forgets `fh` and returns its descriptor.
    pub fn remove(&self, fh: FileHandle) -> Option<FileDescriptor> {
        self.handles().remove(&fh)
    }
}

impl Default for LogicalFileHandles {
    fn default() -> Self {
        Self::new()
    }
}
