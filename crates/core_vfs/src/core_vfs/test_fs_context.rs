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

//! Owning test fixture for constructing [`FsContext`] values.

use std::sync::Arc;
use std::sync::OnceLock;

use crate::core_vfs::clock::Clock;
use crate::core_vfs::clock::RealClock;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode_id_allocator::InodeIdAllocator;
use crate::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::op_context::OpContext;
use crate::core_vfs::op_context::OpOrigin;
use crate::core_vfs::user_context::UserContext;

fn default_test_runtime_handle() -> tokio::runtime::Handle {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        return handle;
    }
    static HANDLE: OnceLock<tokio::runtime::Handle> = OnceLock::new();
    HANDLE
        .get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("jj-vfs-test-rt".to_string())
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .build()
                        .expect("failed to build test tokio runtime");
                    rt.block_on(async {
                        let _ = tx.send(tokio::runtime::Handle::current());
                        std::future::pending::<()>().await;
                    });
                })
                .expect("failed to spawn test tokio runtime thread");
            rx.recv().expect("test tokio runtime thread exited early")
        })
        .clone()
}

/// Owning test fixture for constructing [`FsContext`] values without closure
/// nesting or per-test boilerplate.
///
/// Defaults to `UserContext::new(1000, 1000)`, [`OpOrigin::ANONYMOUS`], a fresh
/// [`InodeStore`] backed by [`SequentialInodeIdAllocator`], [`RealClock`],
/// empty [`Extensions`], and either the active Tokio runtime handle (when
/// constructed inside an async runtime) or a shared background `current_thread`
/// runtime. Callers needing Tokio I/O or time drivers outside an async test
/// should pass a configured handle via [`Self::with_runtime`].
pub struct TestFsContext {
    user_context: UserContext,
    origin: OpOrigin,
    inode_store: Arc<InodeStore>,
    clock: Arc<dyn Clock>,
    extensions: Arc<Extensions>,
    rt: tokio::runtime::Handle,
}

impl Default for TestFsContext {
    fn default() -> Self {
        Self::new()
    }
}

impl TestFsContext {
    /// Creates a [`TestFsContext`] with default test dependencies.
    pub fn new() -> Self {
        Self {
            user_context: UserContext::new(1000, 1000),
            origin: OpOrigin::ANONYMOUS,
            inode_store: Arc::new(InodeStore::new(SequentialInodeIdAllocator::new())),
            clock: Arc::new(RealClock),
            extensions: Arc::new(Extensions::empty()),
            rt: default_test_runtime_handle(),
        }
    }

    /// Overrides the default [`UserContext`].
    pub fn with_user(mut self, user_context: UserContext) -> Self {
        self.user_context = user_context;
        self
    }

    /// Overrides the default [`OpOrigin`].
    pub fn with_origin(mut self, origin: OpOrigin) -> Self {
        self.origin = origin;
        self
    }

    /// Replaces the backing [`InodeStore`] with `inode_store`.
    pub fn with_inode_store(mut self, inode_store: Arc<InodeStore>) -> Self {
        self.inode_store = inode_store;
        self
    }

    /// Replaces the backing [`InodeStore`] with a fresh store using
    /// `allocator`.
    pub fn with_allocator(mut self, allocator: impl InodeIdAllocator + 'static) -> Self {
        self.inode_store = Arc::new(InodeStore::new(allocator));
        self
    }

    /// Replaces the [`Clock`] exposed via [`Self::context`].
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Replaces the [`Extensions`] container exposed via [`Self::context`].
    pub fn with_extensions(mut self, extensions: Extensions) -> Self {
        self.extensions = Arc::new(extensions);
        self
    }

    /// Overrides the Tokio runtime handle exposed via [`Self::context`].
    pub fn with_runtime(mut self, rt: tokio::runtime::Handle) -> Self {
        self.rt = rt;
        self
    }

    /// Returns a reference to the backing [`InodeStore`].
    pub fn inode_store(&self) -> &Arc<InodeStore> {
        &self.inode_store
    }

    /// Returns a reference to the configured [`Clock`].
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    /// Returns a reference to the configured [`Extensions`].
    pub fn extensions(&self) -> &Arc<Extensions> {
        &self.extensions
    }

    /// Returns the Tokio runtime handle used by [`FsContext::block_on`].
    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.rt
    }

    /// Returns an [`OpContext`] with this fixture's configured
    /// [`UserContext`] and [`OpOrigin`].
    pub fn op_context(&self) -> OpContext {
        OpContext::with_origin(self.user_context, self.origin)
    }

    /// Builds an [`FsContext`] borrowing this fixture's dependencies with its
    /// configured [`UserContext`].
    pub fn context(&self) -> FsContext<'_> {
        self.context_for(self.user_context)
    }

    /// Builds an [`FsContext`] borrowing this fixture's dependencies for
    /// `user_context`.
    pub fn context_for(&self, user_context: UserContext) -> FsContext<'_> {
        FsContext {
            user_context,
            origin: self.origin,
            inode_store: self.inode_store.as_ref(),
            clock: self.clock.as_ref(),
            extensions: self.extensions.as_ref(),
            rt: &self.rt,
        }
    }
}
