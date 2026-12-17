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

//! Per-operation context passed to inode backends.

use crate::core_vfs::clock::Clock;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::op_context::OpOrigin;
use crate::core_vfs::user_context::UserContext;

/// What an inode backend gets for one filesystem operation: who is calling,
/// which subsystem initiated the operation, the in-memory inode store, the
/// clock, the product's extensions, and the runtime to block on for async work.
pub struct FsContext<'a> {
    pub user_context: UserContext,
    pub origin: OpOrigin,
    pub inode_store: &'a InodeStore,
    pub clock: &'a dyn Clock,
    pub extensions: &'a Extensions,
    pub rt: &'a tokio::runtime::Handle,
}

impl FsContext<'_> {
    /// Runs `fut` to completion on the context's runtime. Must not be called
    /// from async code.
    pub fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        self.rt.block_on(fut)
    }
}
