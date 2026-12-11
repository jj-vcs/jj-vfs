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

//! Per-operation caller context and opaque operation-origin tokens.

use std::fmt;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::core_vfs::user_context::UserContext;

/// Opaque identity of the subsystem that initiated a VFS operation.
///
/// Instead of hardcoding a transport-specific enum (which would leak mount or
/// RPC concepts into `jj-vfs` and prevent distinguishing multiple mount
/// instances) or fixed integer constants (which risk collisions across
/// independent crates), each subsystem mints a process-unique token via
/// [`OpOrigin::next`] at startup and shares it with any paired observers:
///
/// - **Mount cache invalidation:** Startup mints `mount_origin =
///   OpOrigin::next()` and hands it to both the mount adapter (e.g., FUSE or
///   FSKit, which tags every kernel request with `OpContext::with_origin(user,
///   mount_origin)`) and its cache-invalidation observer. The observer skips
///   notifications where `origin == mount_origin` (the kernel already initiated
///   those mutations) and invalidates kernel caches for every other origin
///   (RPCs, background syncs, [`Self::ANONYMOUS`]).
/// - **Echo suppression:** Startup mints `recovery_origin = OpOrigin::next()`
///   (or `sync_origin`) and shares it with both the mutating component and its
///   observer (e.g., a journal or sync observer) so the observer ignores
///   notifications caused by its own mutations.
///
/// ```ignore
/// let mount_origin = OpOrigin::next();
/// let adapter = MountAdapter::new(core.clone(), mount_origin); // tags ops with `mount_origin`
/// let invalidator = CacheInvalidator::new(mount_origin);       // skips `origin == mount_origin`
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct OpOrigin(u64);

impl OpOrigin {
    /// Default origin for callers that do not need origin-based filtering.
    pub const ANONYMOUS: Self = Self(0);

    /// Mints a fresh, process-unique origin token.
    pub fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        assert!(id != 0, "OpOrigin counter exhausted");
        Self(id)
    }
}

impl fmt::Display for OpOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::ANONYMOUS {
            f.write_str("anonymous")
        } else {
            write!(f, "origin({})", self.0)
        }
    }
}

/// Per-operation caller metadata passed into `VfsCore` operations.
///
/// Bundles the POSIX caller identity ([`UserContext`]) with the opaque
/// [`OpOrigin`] of the subsystem that issued the request. Constructed via
/// [`OpContext::new`] or [`OpContext::with_origin`] so additional per-operation
/// metadata can be added in the future without breaking call sites.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpContext {
    /// POSIX user/group credentials and optional caller process ID.
    pub user: UserContext,
    /// Opaque identity of the subsystem initiating this operation.
    pub origin: OpOrigin,
}

impl OpContext {
    /// Creates an [`OpContext`] for `user` with [`OpOrigin::ANONYMOUS`].
    pub const fn new(user: UserContext) -> Self {
        Self {
            user,
            origin: OpOrigin::ANONYMOUS,
        }
    }

    /// Creates an [`OpContext`] for `user` tagged with `origin`.
    pub const fn with_origin(user: UserContext, origin: OpOrigin) -> Self {
        Self { user, origin }
    }
}
