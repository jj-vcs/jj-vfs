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

//! The bridge from `fuser` to [`Filesystem`] (README, "FuserAdapter").
//! Owner: package A3. The only module of core_vfs that depends on `fuser`.
//!
//! * Builds a [`UserContext`] from each `fuser::Request`, calls the filesystem,
//!   and turns a `VfsError` into its errno, logging unexpected ones.
//! * Replies with the entry, attribute and negative-entry timeouts of
//!   [`AdapterConfig`] (provisional: 10 s, 10 s and 1 s).
//! * Mounts with `default_permissions` and without `allow_other` (C-D).
//! * Implements [`InvalidationNotifier`] over `fuser::Notifier` and installs it
//!   with `Filesystem::set_notifier` once the session runs.
//! * For the demo it never invalidates inside a FUSE callback: the README's
//!   `notify_inval_inode` after mutating operations needs
//!   `enable_readdir_caching`, which is off (`opendir` returns `can_cache =
//!   false`). Invalidations come only from jjfsd's checkout, off FUSE threads.
//! * Serves requests on [`AdapterConfig::n_threads`] threads, 1 for the demo.
//!   Contract note: provisional; with one store-wide lock, more threads would
//!   only queue on it.
//!
//! [`Filesystem`]: crate::filesystem::Filesystem
//! [`UserContext`]: crate::user_context::UserContext
//! [`InvalidationNotifier`]: crate::filesystem::InvalidationNotifier

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::error::VfsResult;
use crate::filesystem::Filesystem;

/// Kernel cache timeouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdapterConfig {
    pub entry_ttl: Duration,
    pub attr_ttl: Duration,
    pub negative_ttl: Duration,
    /// FUSE request threads.
    pub n_threads: usize,
}

impl Default for AdapterConfig {
    /// The provisional values from the plan: 10 s, 10 s, 1 s.
    fn default() -> Self {
        Self {
            entry_ttl: Duration::from_secs(10),
            attr_ttl: Duration::from_secs(10),
            negative_ttl: Duration::from_secs(1),
            n_threads: 1,
        }
    }
}

/// Serves a [`Filesystem`] to the kernel.
pub struct FuserAdapter {
    fs: Arc<dyn Filesystem>,
    config: AdapterConfig,
}

/// A running mount. Dropping it unmounts.
pub struct MountSession {
    session: fuser::BackgroundSession,
}

impl MountSession {
    /// Waits until the filesystem is unmounted from outside (for example
    /// with `fusermount -u`). Mirrors `fuser::BackgroundSession::join`.
    pub fn join(self) -> VfsResult<()> {
        let _ = self.session;
        todo!("A3: MountSession::join")
    }

    /// Unmounts and waits for the request threads to finish. Mirrors
    /// `fuser::BackgroundSession::umount_and_join`.
    pub fn unmount(self) -> VfsResult<()> {
        let _ = self.session;
        todo!("A3: MountSession::unmount")
    }
}

impl FuserAdapter {
    pub fn new(fs: Arc<dyn Filesystem>, config: AdapterConfig) -> Self {
        Self { fs, config }
    }

    /// Mounts on `mountpoint` and serves requests on background threads.
    pub fn mount(self, mountpoint: &Path) -> VfsResult<MountSession> {
        let _ = (mountpoint, &self.fs, &self.config);
        todo!("A3: FuserAdapter::mount")
    }
}
