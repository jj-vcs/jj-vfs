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

//! Backend trait for symbolic link inodes.
//!
//! Status: contract; change it only through Bogdan.

use std::ffi::OsString;
use std::time::SystemTime;

use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::types::BackendAttr;

/// Backend trait representing a symbolic link in the virtual filesystem.
pub trait SymlinkBackend: Send {
    /// Returns the target path stored in the symbolic link.
    fn readlink(&self) -> VfsResult<OsString>;

    /// Returns the current backend-owned attributes for this symbolic link.
    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr>;

    /// Applies attribute updates and returns the resulting attributes.
    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr>;

    /// Returns the backend's saved state, encoded by the backend itself, if
    /// supported. The bytes are opaque to the filesystem.
    fn to_persisted_backend(&self) -> Option<Vec<u8>> {
        None
    }

    /// Returns `(mode, atime_ns, mtime_ns, ctime_ns)` for persistence if
    /// available.
    fn get_persisted_metadata(&self) -> Option<(u32, u64, u64, u64)> {
        None
    }

    /// The concrete backend, so a product can reach its own backend types
    /// behind `dyn` (for example jjfsd's snapshot walk). Default: not
    /// exposed. README silent; chosen by us.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// Mutable form of `as_any`.
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }
}
