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

//! What the kernel is told to forget.

use std::ffi::OsStr;
use std::time::Duration;

use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_fuse::Invalidator;
use jjfsd::core_backends::KernelCaches;

/// The caches of the mount of this [`Invalidator`].
pub struct Kernel(pub Invalidator);

/// What a request has the kernel forget, too.
pub trait KernelPages: KernelCaches {
    /// `len` bytes of `ino` from `offset` on, and its attributes.
    fn data(&self, ino: InodeId, offset: u64, len: u64);
}

impl KernelPages for Kernel {
    fn data(&self, ino: InodeId, offset: u64, len: u64) {
        self.0.data(ino, offset, len);
    }
}

impl KernelCaches for Kernel {
    fn entry(&self, parent: InodeId, name: &OsStr) {
        self.0.entry(parent, name);
    }

    fn lookups(&self, parent: InodeId) {
        self.0.lookups(parent);
    }

    fn attributes(&self, ino: InodeId) {
        self.0.attributes(ino);
    }

    fn inode(&self, ino: InodeId) {
        self.0.inode(ino);
    }

    fn flush(&self, limit: Duration) -> VfsResult<()> {
        self.0.flush(limit)
    }

    fn refused(&self) -> Option<InodeId> {
        self.0.refused()
    }
}
