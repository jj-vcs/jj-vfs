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

//! Backend trait and directory-iteration types for directory inodes.

use std::any::Any;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::time::SystemTime;

use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;

/// Result of opening a directory handle for iteration (`readdir`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OpendirResult {
    /// Opaque handle passed to subsequent `readdir` and `releasedir` calls.
    pub directory_handle: FileHandle,
    /// Whether the kernel or caller may cache directory entries for this open
    /// handle.
    pub can_cache: bool,
}

/// Callback function invoked for each directory entry during `readdir`.
///
/// Arguments are `(inode_id, next_offset, file_type, entry_name)`.
/// Returns `true` if the entry could not be added (for example, the caller's
/// buffer is full) and traversal should stop immediately; returns `false` if
/// the entry was accepted and traversal should continue.
pub type ReaddirCallback<'a> = &'a mut (dyn FnMut(InodeId, u64, FileType, &OsStr) -> bool + Send);

/// Backend trait representing a single directory in the virtual filesystem.
///
/// Supertrait [`Any`] enables trait upcasting (`backend as &dyn Any`) so
/// consumer-specific observers or adapters can downcast to concrete backend
/// types without adding product-specific methods to this trait.
pub trait DirectoryBackend: Any + Send {
    /// Returns `true` if the directory contains no child entries (excluding
    /// `.` and `..`).
    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool>;

    /// Looks up a child entry by `name`, returning its [`InodeId`] if present.
    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>>;

    /// Finds the filename associated with a child inode ID in this directory.
    fn find_name_by_inode(
        &mut self,
        context: &FsContext<'_>,
        child: InodeId,
    ) -> VfsResult<Option<OsString>>;

    /// Opens the directory for reading and returns its [`OpendirResult`].
    fn opendir(&mut self, context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpendirResult>;

    /// Releases a previously opened directory handle.
    fn releasedir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
    ) -> VfsResult<()>;

    /// Streams directory entries starting at `offset` into `reply`.
    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        parent_ino: InodeId,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()>;

    /// Returns the number of child entries in this directory (excluding `.`
    /// and `..`).
    fn get_children_count(&mut self, _context: &FsContext<'_>) -> VfsResult<u64> {
        Ok(0)
    }

    /// Computes or retrieves the SHA256 hash of directory entries.
    fn get_digest(&mut self, _context: &FsContext<'_>) -> VfsResult<String> {
        Ok(String::new())
    }

    /// Returns the value of extended attribute `name`, or `ENODATA` if the
    /// attribute is not present.
    fn getxattr(&mut self, _context: &FsContext<'_>, _name: &OsStr) -> VfsResult<Vec<u8>> {
        Err(VfsError::from_errno(libc::ENODATA))
    }

    /// Adds a child entry with `name`, `inode_id`, and `file_type` to the
    /// directory.
    ///
    /// The caller is responsible for updating the child's parent links.
    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: OsString,
        inode_id: InodeId,
        file_type: FileType,
    ) -> VfsResult<()>;

    /// Removes the child entry with `name` from the directory, returning the
    /// removed entry's [`InodeId`] if it existed.
    ///
    /// The caller is responsible for updating the child's parent links.
    fn remove_child(&mut self, context: &FsContext<'_>, name: &OsStr)
    -> VfsResult<Option<InodeId>>;

    /// Creates a new file node named `name` with POSIX `mode` and returns its
    /// [`InodeId`].
    fn mknod(&mut self, context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId>;

    /// Creates a new subdirectory named `name` with POSIX `mode` and returns
    /// its [`InodeId`].
    fn mkdir(&mut self, context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId>;

    /// Returns the current backend-owned attributes for this directory.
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

    /// Creates a symbolic link named `link_name` pointing to `target` and
    /// returns its [`InodeId`].
    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        link_name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<InodeId>;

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
}
