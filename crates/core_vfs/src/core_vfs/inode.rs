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

//! In-memory inode representation and backend dispatch.

use std::ffi::OsStr;
use std::time::SystemTime;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::FileBackend;
use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::backends::SymlinkBackend;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileAttr;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::user_context::UserContext;

/// An in-memory virtual filesystem inode wrapping its typed backend and
/// ownership/link metadata.
pub struct Inode {
    /// Unique identifier for this inode.
    pub id: InodeId,
    /// Parent directory inode IDs referencing this inode.
    ///
    /// Note 1: if a file is linked several times in the same directory, that
    /// directory's inode ID will appear multiple times in `parents`.
    ///
    /// Note 2: `nlink` is derived from `parents.len()`.
    pub parents: Vec<InodeId>,
    /// Backend variant for this inode.
    ///
    /// Note: `inode_kind` is distinct from `kind` in [`FileAttr`]. At the VFS
    /// layer there are directories, files, and symlinks; file backends may
    /// further represent regular files, sockets, and other file types.
    pub inode_kind: InodeKind,
    /// POSIX file type of this inode.
    pub file_type: FileType,
    // TODO: track kernel lookup counts here once inodes can be evicted.
    /// Owner user ID.
    pub uid: u32,
    /// Owner group ID.
    pub gid: u32,
}

/// Typed backend storage for an [`Inode`].
pub enum InodeKind {
    /// Directory backed by a [`DirectoryBackend`].
    Directory {
        /// Directory backend implementation.
        backend: Box<dyn DirectoryBackend>,
    },
    /// File backed by a [`FileBackend`].
    File {
        /// File backend implementation.
        backend: Box<dyn FileBackend>,
        /// Number of currently open handles referencing this file.
        open_count: u32,
    },
    /// Symbolic link backed by a [`SymlinkBackend`].
    Symlink {
        /// Symlink backend implementation.
        backend: Box<dyn SymlinkBackend>,
    },
}

impl InodeKind {
    /// Returns a shared reference to the [`DirectoryBackend`] if this is a
    /// directory.
    pub fn as_directory(&self) -> Option<&dyn DirectoryBackend> {
        match self {
            InodeKind::Directory { backend } => Some(backend.as_ref()),
            _ => None,
        }
    }

    /// Returns a mutable reference to the [`DirectoryBackend`] if this is a
    /// directory.
    pub fn as_directory_mut(&mut self) -> Option<&mut dyn DirectoryBackend> {
        match self {
            InodeKind::Directory { backend } => Some(backend.as_mut()),
            _ => None,
        }
    }
}

impl Inode {
    /// Creates a new [`Inode`] owned by `user_ctx`.
    pub fn new(
        user_ctx: &UserContext,
        id: InodeId,
        parents: Vec<InodeId>,
        inode_kind: InodeKind,
        file_type: FileType,
    ) -> Self {
        Inode {
            id,
            parents,
            inode_kind,
            file_type,
            uid: user_ctx.uid,
            gid: user_ctx.gid,
        }
    }

    /// Returns `true` if this inode holds a [`DirectoryBackend`].
    pub fn is_dir(&self) -> bool {
        matches!(self.inode_kind, InodeKind::Directory { .. })
    }

    /// Attempts to return a mutable reference to the directory backend.
    /// Returns an `ENOTDIR` error if the inode is not a directory.
    pub fn try_as_dir_mut(&mut self) -> VfsResult<&mut dyn DirectoryBackend> {
        self.inode_kind
            .as_directory_mut()
            .ok_or_else(|| VfsError::from_errno(libc::ENOTDIR))
    }

    fn backend_attr_to_attr(&self, backend_attr: BackendAttr) -> FileAttr {
        // It is common to use "allocated size" here, not "size".
        // It is not clear if this is a problem though. So keeping
        // things simple for now.
        let blocks = backend_attr.size.div_ceil(512);

        FileAttr {
            ino: self.id,
            kind: backend_attr.kind,
            nlink: self.parents.len() as u32,
            uid: self.uid,
            gid: self.gid,
            size: backend_attr.size,
            blocks,
            atime: backend_attr.atime,
            mtime: backend_attr.mtime,
            ctime: backend_attr.ctime,
            crtime: SystemTime::UNIX_EPOCH,
            blksize: backend_attr.blksize,
            perm: backend_attr.perm,
            flags: 0,
            rdev: 0,
        }
    }

    /// Queries the underlying backend and returns the full [`FileAttr`] for
    /// this inode.
    pub fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<FileAttr> {
        let backend_attr = match &mut self.inode_kind {
            InodeKind::Directory { backend } => backend.getattr(context)?,
            InodeKind::File { backend, .. } => backend.getattr(context)?,
            InodeKind::Symlink { backend } => backend.getattr(context)?,
        };
        Ok(self.backend_attr_to_attr(backend_attr))
    }

    /// Updates ownership and backend-managed attributes, returning the
    /// resulting [`FileAttr`].
    #[allow(clippy::too_many_arguments)]
    pub fn setattr(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<FileAttr> {
        let backend_attr = match &mut self.inode_kind {
            InodeKind::Directory { backend } => {
                backend.setattr(context, size, atime, mtime, ctime, perm)?
            }
            InodeKind::File { backend, .. } => {
                backend.setattr(context, fh, size, atime, mtime, ctime, perm)?
            }
            InodeKind::Symlink { backend } => {
                backend.setattr(context, size, atime, mtime, ctime, perm)?
            }
        };

        if let Some(uid) = uid {
            self.uid = uid;
        }
        if let Some(gid) = gid {
            self.gid = gid;
        }

        Ok(self.backend_attr_to_attr(backend_attr))
    }

    /// Computes or retrieves the digest string from the underlying backend.
    /// Returns `ENODATA` for symlinks.
    pub fn get_digest(&mut self, context: &FsContext<'_>) -> VfsResult<String> {
        match &mut self.inode_kind {
            InodeKind::Directory { backend } => backend.get_digest(context),
            InodeKind::File { backend, .. } => backend.get_digest(context),
            _ => Err(VfsError::from_errno(libc::ENODATA)),
        }
    }

    /// Returns the value of extended attribute `name` from the underlying
    /// backend, or `ENODATA` if the attribute is not present.
    pub fn getxattr(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<Vec<u8>> {
        match &mut self.inode_kind {
            InodeKind::Directory { backend } => backend.getxattr(context, name),
            InodeKind::File { backend, .. } => backend.getxattr(context, name),
            InodeKind::Symlink { backend } => backend.getxattr(context, name),
        }
    }

    /// Adds `parent_to_add` and/or removes one occurrence of `parent_to_remove`
    /// from [`Inode::parents`]. No-op if both arguments are equal.
    pub fn add_remove_parent(
        &mut self,
        parent_to_add: Option<InodeId>,
        parent_to_remove: Option<InodeId>,
    ) {
        if parent_to_add == parent_to_remove {
            return;
        }

        if let Some(parent) = parent_to_add {
            self.parents.push(parent);
        }

        if let Some(parent) = parent_to_remove
            && let Some(pos) = self.parents.iter().position(|&p| p == parent)
        {
            self.parents.remove(pos);
        }
    }
}
