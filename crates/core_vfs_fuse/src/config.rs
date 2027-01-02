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

//! How a session mounts and what it asks of the kernel.

use std::num::NonZeroU16;
use std::num::NonZeroUsize;
use std::time::Duration;

/// How to mount and serve a file system.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionConfig {
    /// The source shown in the mount table.
    pub fs_name: String,
    /// Threads that read requests and call [`Operations`]. A call occupies its
    /// worker until it returns, not until the request is answered. More than
    /// one is supported on Linux.
    ///
    /// [`Operations`]: crate::Operations
    pub workers: NonZeroUsize,
    pub cache: CacheTtls,
    pub kernel: KernelOptions,
    /// How long [`Session::mount`] waits for the mount helper, the kernel's
    /// `FUSE_INIT` and the file system's `init`. After that it fails with
    /// [`io::ErrorKind::TimedOut`], and jjfsd exits. 10 s by default.
    ///
    /// [`Session::mount`]: crate::Session::mount
    /// [`io::ErrorKind::TimedOut`]: std::io::ErrorKind::TimedOut
    pub mount_wait: Duration,
}

impl SessionConfig {
    /// No kernel caching of entries and attributes, and no kernel options.
    pub fn new(fs_name: impl Into<String>, workers: NonZeroUsize) -> Self {
        Self {
            fs_name: fs_name.into(),
            workers,
            cache: CacheTtls::default(),
            kernel: KernelOptions::default(),
            mount_wait: Duration::from_secs(10),
        }
    }

    /// For a file system whose answers may take long, such as [`ReadOnly`]: the
    /// kernel must not hold back other requests behind those that wait. No
    /// kernel caching.
    ///
    /// * It sends only so many reads ahead at a time (16 unless told
    ///   otherwise), for all files together. This asks for many more.
    /// * It sends one `lookup` or `readdir` of a directory at a time, unless
    ///   told that they may run in parallel. A change is never parallel: a
    ///   `mkdir` waits for the lookups of its directory that are in progress,
    ///   and holds back every later one until it is answered itself. This is so
    ///   on a read-only mount, too: the kernel refuses it only after that wait.
    ///
    /// [`ReadOnly`]: crate::ReadOnly
    pub fn with_long_waits(fs_name: impl Into<String>, workers: NonZeroUsize) -> Self {
        Self {
            kernel: KernelOptions {
                parallel_dirops: true,
                max_background: NonZeroU16::new(512),
                ..KernelOptions::default()
            },
            ..Self::new(fs_name, workers)
        }
    }

    /// [`Self::with_long_waits`] for a file system that says what changed other
    /// than through the mount, such as [`ReadWrite::invalidated`]. The kernel
    /// keeps names and attributes for an hour, and symlink targets. An absent
    /// name it keeps for a second, which bounds what a missed one costs.
    ///
    /// [`ReadWrite::invalidated`]: crate::ReadWrite::invalidated
    pub fn invalidated(fs_name: impl Into<String>, workers: NonZeroUsize) -> Self {
        let config = Self::with_long_waits(fs_name, workers);
        Self {
            cache: CacheTtls {
                entry: Duration::from_secs(60 * 60),
                attr: Duration::from_secs(60 * 60),
                negative: Duration::from_secs(1),
            },
            kernel: KernelOptions {
                cache_symlinks: true,
                ..config.kernel
            },
            ..config
        }
    }

    /// [`Self::with_long_waits`] for a file system that never changes while it
    /// is mounted, such as [`ReadOnly::unchanging`]. The kernel keeps names,
    /// absent ones too, attributes and symlink targets until it needs the
    /// memory.
    ///
    /// [`ReadOnly::unchanging`]: crate::ReadOnly::unchanging
    pub fn unchanging(fs_name: impl Into<String>, workers: NonZeroUsize) -> Self {
        let config = Self::with_long_waits(fs_name, workers);
        Self {
            cache: CacheTtls {
                entry: UNCHANGING,
                attr: UNCHANGING,
                negative: UNCHANGING,
            },
            kernel: KernelOptions {
                cache_symlinks: true,
                ..config.kernel
            },
            ..config
        }
    }
}

/// Longer than a mount lives. A year, since the protocol has no "forever".
const UNCHANGING: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// How long the kernel may answer from its caches. Zero, the default, makes it
/// ask every time. Anything longer is safe only if every change the kernel did
/// not make itself is invalidated (see [`Invalidator`]).
///
/// [`Invalidator`]: crate::Invalidator
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheTtls {
    pub entry: Duration,
    pub attr: Duration,
    /// For a name that does not exist. Zero replies `ENOENT` instead of a
    /// negative entry.
    pub negative: Duration,
}

impl CacheTtls {
    /// The one timeout for an entry together with its attributes, where fuser
    /// takes no separate ones (`readdirplus` and `create`). The shorter, so
    /// that neither outlives its own timeout.
    pub fn listed_entry(&self) -> Duration {
        self.entry.min(self.attr)
    }
}

/// Kernel features to ask for. A kernel that refuses one costs speed, never
/// correctness, so a refusal is logged and the session goes on without it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KernelOptions {
    /// Run `lookup` and `readdir` of one directory at the same time
    /// (`FUSE_PARALLEL_DIROPS`).
    pub parallel_dirops: bool,
    /// Ask for entries with attributes when a listing is likely to be followed
    /// by a stat of each entry (`FUSE_DO_READDIRPLUS`, adaptive).
    pub readdirplus: bool,
    /// Cache symlink targets (`FUSE_CACHE_SYMLINKS`).
    pub cache_symlinks: bool,
    /// Acknowledge writes from the page cache (`FUSE_WRITEBACK_CACHE`). The
    /// kernel drops acknowledged writes if the daemon crashes. Left off if
    /// there are backing files, whose writes survive that.
    pub writeback_cache: bool,
    /// Fail reads of an aborted connection with `ECONNABORTED` instead of
    /// `ENODEV` (`FUSE_ABORT_ERROR`). The session ends cleanly either way:
    /// an abort through `/sys/fs/fuse/connections` is not an error of the
    /// session, with this or without.
    pub abort_error: bool,
    /// Background requests the kernel sends before it blocks callers; its
    /// congestion threshold becomes three quarters of it. `None` keeps the
    /// kernel's default.
    pub max_background: Option<NonZeroU16>,
}

#[cfg(test)]
#[path = "tests/config_test.rs"]
mod config_test;
