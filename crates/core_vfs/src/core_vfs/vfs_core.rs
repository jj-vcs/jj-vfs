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

//! Transport-agnostic core virtual filesystem state.

use std::sync::Arc;

use crate::core_vfs::backends::ReaddirCallback;
use crate::core_vfs::clock::Clock;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::op_context::OpContext;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::user_context::UserContext;

/// Transport-agnostic core virtual filesystem state.
///
/// Owns or shares the runtime, clock, in-memory [`InodeStore`], and immutable
/// [`Extensions`] needed to execute filesystem operations over inode backends.
/// Transport policy (such as FUSE cache TTLs or passthrough) and
/// consumer-specific state live in wrappers composed around `VfsCore`.
pub struct VfsCore {
    runtime: tokio::runtime::Handle,
    clock: Arc<dyn Clock>,
    inode_store: Arc<InodeStore>,
    extensions: Arc<Extensions>,
}

impl VfsCore {
    /// Creates a new [`VfsCore`] from its shared dependencies.
    pub fn new(
        runtime: tokio::runtime::Handle,
        clock: Arc<dyn Clock>,
        inode_store: Arc<InodeStore>,
        extensions: Arc<Extensions>,
    ) -> Self {
        Self {
            runtime,
            clock,
            inode_store,
            extensions,
        }
    }

    /// Builds a per-operation [`FsContext`] for `user_context`.
    pub fn create_context(&self, user_context: UserContext) -> FsContext<'_> {
        FsContext {
            user_context,
            inode_store: self.inode_store.as_ref(),
            clock: self.clock.as_ref(),
            extensions: self.extensions.as_ref(),
            rt: &self.runtime,
        }
    }

    /// Streams directory entries for `ino` starting at `offset` into `reply`.
    ///
    /// `op` carries the caller's [`UserContext`] and
    /// [`crate::core_vfs::op_context::OpOrigin`] for future observer
    /// coordination (such as echo suppression or cache invalidation filtering).
    ///
    /// Returns `NotFound` (`ENOENT`) if `ino` does not exist, or `ENOTDIR` if
    /// `ino` is not a directory.
    pub fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode_arc.lock().unwrap();
        let parent_ino = inode.parents.first().copied().unwrap_or(InodeId::INVALID);
        let backend = inode.try_as_dir_mut()?;
        let context = self.create_context(op.user);
        backend.readdir(&context, fh, parent_ino, offset, reply)
    }
}
