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

//! Concrete in-memory [`DirectoryBackend`] composing [`InMemoryDirectory`] with
//! [`InMemoryFile`] and [`InMemorySymlink`] children.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::time::SystemTime;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::InMemoryDirectory;
use crate::core_vfs::backends::InMemoryFile;
use crate::core_vfs::backends::InMemorySymlink;
use crate::core_vfs::backends::OpendirResult;
use crate::core_vfs::backends::ReaddirCallback;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;

/// Concrete in-memory [`DirectoryBackend`] backed by [`InMemoryDirectory`].
///
/// Creates [`InMemoryFile`] children on `mknod` (regular files only), nested
/// [`InMemoryDirectoryBackend`] children on `mkdir`, and [`InMemorySymlink`]
/// children on `symlink`.
///
/// Directory handles returned by [`DirectoryBackend::opendir`] are stateless
/// (`FileHandle::new(0)`), relying on [`InMemoryDirectory`]'s monotonic
/// `readdir` sequence offsets.
pub struct InMemoryDirectoryBackend {
    inner: InMemoryDirectory,
}

impl InMemoryDirectoryBackend {
    /// Creates an empty [`InMemoryDirectoryBackend`] with `atime`, `mtime`, and
    /// `ctime` set to `now` and `perm` masked to the lower 12 POSIX mode bits
    /// (`0o7777`).
    pub fn new(inode_id: InodeId, mode: u32, now: SystemTime) -> Self {
        Self {
            inner: InMemoryDirectory::new(inode_id, mode, now),
        }
    }

    /// Creates an empty [`InMemoryDirectoryBackend`] with explicit permission
    /// bits (masked to `0o7777`) and timestamps (`kind` is always
    /// [`FileType::Directory`]).
    pub fn with_metadata(
        inode_id: InodeId,
        perm: u16,
        atime: SystemTime,
        mtime: SystemTime,
        ctime: SystemTime,
    ) -> Self {
        Self {
            inner: InMemoryDirectory::with_metadata(inode_id, perm, atime, mtime, ctime),
        }
    }

    /// Returns this directory's [`InodeId`].
    pub fn inode_id(&self) -> InodeId {
        self.inner.inode_id()
    }

    /// Returns this directory's current [`BackendAttr`].
    pub fn attributes(&self) -> BackendAttr {
        self.inner.attributes()
    }
}

impl From<InMemoryDirectory> for InMemoryDirectoryBackend {
    fn from(inner: InMemoryDirectory) -> Self {
        Self { inner }
    }
}

impl DirectoryBackend for InMemoryDirectoryBackend {
    fn is_empty(&mut self, _context: &FsContext<'_>) -> VfsResult<bool> {
        Ok(self.inner.is_empty())
    }

    fn lookup(&mut self, _context: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>> {
        Ok(self.inner.lookup(name))
    }

    fn find_name_by_inode(
        &mut self,
        _context: &FsContext<'_>,
        child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        Ok(self.inner.find_name_by_inode(child))
    }

    fn opendir(&mut self, _context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpendirResult> {
        Ok(OpendirResult {
            directory_handle: FileHandle::new(0),
            can_cache: true,
        })
    }

    fn releasedir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
    ) -> VfsResult<()> {
        Ok(())
    }

    fn readdir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
        parent_ino: InodeId,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.inner.readdir(parent_ino, offset, reply)
    }

    fn get_children_count(&mut self, _context: &FsContext<'_>) -> VfsResult<u64> {
        Ok(self.inner.len() as u64)
    }

    fn add_child(
        &mut self,
        _context: &FsContext<'_>,
        name: OsString,
        inode_id: InodeId,
        file_type: FileType,
    ) -> VfsResult<()> {
        self.inner.add_child(name, inode_id, file_type)
    }

    fn remove_child(
        &mut self,
        _context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<Option<InodeId>> {
        Ok(self.inner.remove_child(name))
    }

    fn mknod(&mut self, context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId> {
        if FileType::try_from_mode(mode) != Some(FileType::RegularFile) {
            return Err(VfsError::invalid_argument(format!(
                "unsupported file mode: {mode:#o}"
            )));
        }
        let now = context.clock.now();
        self.inner
            .create_child(context, name, FileType::RegularFile, |_ino| {
                Ok(InodeKind::File {
                    backend: Box::new(InMemoryFile::new(mode, now)),
                    open_count: 0,
                })
            })
    }

    fn mkdir(&mut self, context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId> {
        let now = context.clock.now();
        self.inner
            .create_child(context, name, FileType::Directory, |ino| {
                Ok(InodeKind::Directory {
                    backend: Box::new(Self::new(ino, mode, now)),
                })
            })
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.inner.attributes())
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Ok(self.inner.setattr(size, atime, mtime, ctime, perm))
    }

    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        link_name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<InodeId> {
        let now = context.clock.now();
        self.inner
            .create_child(context, link_name, FileType::Symlink, |_ino| {
                Ok(InodeKind::Symlink {
                    backend: Box::new(InMemorySymlink::new(target, now)),
                })
            })
    }
}
