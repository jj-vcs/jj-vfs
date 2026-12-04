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

use crate::backends::FileDescriptor;
use crate::types::FileHandle;

/// The table of open logical handles. Thread-safe; takes its own small lock,
/// never while waiting on I/O.
pub struct LogicalFileHandles {
    _todo: (),
}

impl LogicalFileHandles {
    /// An empty table whose first handle is 1.
    pub fn new() -> Self {
        Self { _todo: () }
    }

    /// Registers `fd` and returns a fresh handle for the kernel.
    pub fn insert(&self, fd: FileDescriptor) -> FileHandle {
        let _ = fd;
        todo!("A3: LogicalFileHandles")
    }

    /// The descriptor behind `fh`, if it is open.
    pub fn get(&self, fh: FileHandle) -> Option<FileDescriptor> {
        let _ = fh;
        todo!("A3: LogicalFileHandles")
    }

    /// Forgets `fh` and returns its descriptor.
    pub fn remove(&self, fh: FileHandle) -> Option<FileDescriptor> {
        let _ = fh;
        todo!("A3: LogicalFileHandles")
    }
}

impl Default for LogicalFileHandles {
    fn default() -> Self {
        Self::new()
    }
}
