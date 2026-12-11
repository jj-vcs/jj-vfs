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

//! Content-addressed storage (CAS) client trait.

use std::ffi::OsStr;
use std::ffi::OsString;

use async_trait::async_trait;

use crate::core_vfs::cas::BlobId;
use crate::core_vfs::cas::SymlinkId;
use crate::core_vfs::error::VfsResult;

/// Content-addressable storage backend interface for `jj-vfs`.
///
/// Object identities (such as [`BlobId`] and [`SymlinkId`]) are opaque byte
/// tokens owned by the backend implementation; callers never inspect their
/// internal layout.
#[allow(clippy::double_must_use)] // async_trait re-marks each method #[must_use]
#[async_trait]
pub trait CasClient: Send + Sync {
    /// Reads up to `buffer.len()` bytes of the blob identified by `id` starting
    /// at byte `offset`, returning the number of bytes read (`0` at or past
    /// EOF, or when `buffer` is empty).
    async fn read_blob(&self, id: &BlobId, offset: u64, buffer: &mut [u8]) -> VfsResult<usize>;

    /// Resolves the target of the symbolic link identified by `id`.
    async fn read_symlink(&self, id: &SymlinkId) -> VfsResult<OsString>;

    /// Records the symlink `target` and returns its [`SymlinkId`].
    ///
    /// Once this returns, the returned ID is immediately resolvable via
    /// [`CasClient::read_symlink`]. Storage and encoding are backend-defined
    /// (for example, a backend may persist a content-addressed object or encode
    /// the target directly in the ID), so callers must persist the returned
    /// [`SymlinkId`] (for example, in a tree or journal) to retain the symlink
    /// across restarts.
    async fn write_symlink(&self, target: &OsStr) -> VfsResult<SymlinkId>;

    /// Guarantees that every write completed before `fsync` was called survives
    /// power loss on local storage.
    ///
    /// This only ensures local durability; backends are not required to upload
    /// objects to remote storage.
    async fn fsync(&self) -> VfsResult<()>;
}
