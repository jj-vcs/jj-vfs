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

//! The read-only `.jj` directory at the mount root, for `core_vfs`.
//!
//! [`crate::marker_tree`] says what is in it. Its few nodes are made with the
//! root and need nothing of jj-daemon's. They are no tree nodes, so
//! [`InodeStates`] keeps their numbers and gives no state for them. Every
//! change fails with `EPERM`.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::DirectoryBackend;
use core_vfs::core_vfs::backends::FileBackend;
use core_vfs::core_vfs::backends::FileDescriptor;
use core_vfs::core_vfs::backends::InMemoryDirectory;
use core_vfs::core_vfs::backends::OpenResult;
use core_vfs::core_vfs::backends::OpendirResult;
use core_vfs::core_vfs::backends::ReaddirCallback;
use core_vfs::core_vfs::backends::SymlinkBackend;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenAccessMode;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::user_context::UserContext;

use super::directory::DIRECTORY_HANDLE;
use super::inode_states::InodeStates;
use super::inode_states::Registration;
use crate::marker_tree::MarkerConfig;
use crate::marker_tree::MarkerNode;
use crate::marker_tree::marker_tree;

#[cfg(test)]
mod tests;

/// Makes the inodes of the marker below `parent`. The first one is the `.jj`
/// directory. None is in the store yet, and dropping them leaves nothing.
pub(super) fn marker_inodes(
    states: &Arc<InodeStates>,
    parent: InodeId,
    config: &MarkerConfig,
    owner: &UserContext,
) -> VfsResult<Vec<Inode>> {
    let mut inodes = Vec::new();
    let node = MarkerNode::Directory(marker_tree(config));
    add_node(states, parent, node, owner, &mut inodes)?;
    // Each directory comes after what is in it.
    inodes.reverse();
    Ok(inodes)
}

fn add_node(
    states: &Arc<InodeStates>,
    parent: InodeId,
    node: MarkerNode,
    owner: &UserContext,
    inodes: &mut Vec<Inode>,
) -> VfsResult<(InodeId, FileType)> {
    let own = Own {
        registration: states.reserve(parent)?,
        time: None,
    };
    let ino = own.registration.ino();
    let (kind, file_type) = match node {
        MarkerNode::Directory(nodes) => {
            let mut entries = InMemoryDirectory::new(ino, 0o555, SystemTime::UNIX_EPOCH);
            for (name, node) in nodes {
                let (child, file_type) = add_node(states, ino, node, owner, inodes)?;
                entries.add_child(name.into(), child, file_type)?;
            }
            let backend = Box::new(MarkerDirectory { entries, own });
            (InodeKind::Directory { backend }, FileType::Directory)
        }
        MarkerNode::File(content) => {
            let kind = InodeKind::File {
                backend: Box::new(MarkerFile { content, own }),
                open_count: 0,
            };
            (kind, FileType::RegularFile)
        }
        MarkerNode::Symlink(target) => {
            let backend = Box::new(MarkerSymlink { target, own });
            (InodeKind::Symlink { backend }, FileType::Symlink)
        }
    };
    inodes.push(Inode::new(owner, ino, vec![parent], kind, file_type));
    Ok((ino, file_type))
}

/// What every node of the marker has.
struct Own {
    /// Keeps the number for as long as the node lives.
    registration: Registration,
    /// Every time field: the clock at the first `getattr`, then fixed.
    time: Option<SystemTime>,
}

impl Own {
    fn attr(
        &mut self,
        context: &FsContext<'_>,
        size: usize,
        perm: u16,
        kind: FileType,
    ) -> BackendAttr {
        let time = *self.time.get_or_insert_with(|| context.clock.now());
        BackendAttr {
            size: size as u64,
            blksize: 4096,
            atime: time,
            mtime: time,
            ctime: time,
            perm,
            kind,
        }
    }
}

fn refused() -> VfsError {
    VfsError::permission_denied(".jj is read-only").with_errno(libc::EPERM)
}

struct MarkerDirectory {
    entries: InMemoryDirectory,
    own: Own,
}

impl DirectoryBackend for MarkerDirectory {
    fn is_empty(&mut self, _context: &FsContext<'_>) -> VfsResult<bool> {
        Ok(self.entries.is_empty())
    }

    fn lookup(&mut self, _context: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>> {
        Ok(self.entries.lookup(name))
    }

    fn find_name_by_inode(
        &mut self,
        _context: &FsContext<'_>,
        child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        Ok(self.entries.find_name_by_inode(child))
    }

    fn opendir(&mut self, _context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpendirResult> {
        Ok(OpendirResult {
            directory_handle: DIRECTORY_HANDLE,
            can_cache: false,
        })
    }

    fn releasedir(&mut self, _context: &FsContext<'_>, _handle: FileHandle) -> VfsResult<()> {
        Ok(())
    }

    fn readdir(
        &mut self,
        _context: &FsContext<'_>,
        _handle: FileHandle,
        parent_ino: InodeId,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.entries.readdir(parent_ino, offset, reply)
    }

    fn get_children_count(&mut self, _context: &FsContext<'_>) -> VfsResult<u64> {
        Ok(self.entries.len() as u64)
    }

    fn add_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: OsString,
        _inode_id: InodeId,
        _file_type: FileType,
    ) -> VfsResult<()> {
        Err(refused())
    }

    fn remove_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
    ) -> VfsResult<Option<InodeId>> {
        Err(refused())
    }

    fn mknod(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        Err(refused())
    }

    fn mkdir(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        Err(refused())
    }

    fn symlink(
        &mut self,
        _context: &FsContext<'_>,
        _link_name: &OsStr,
        _target: &OsStr,
    ) -> VfsResult<InodeId> {
        Err(refused())
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.own.attr(context, 0, 0o555, FileType::Directory))
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(refused())
    }
}

struct MarkerFile {
    content: Vec<u8>,
    own: Own,
}

impl FileBackend for MarkerFile {
    fn read(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let offset = usize::try_from(offset)
            .map_err(|_negative| VfsError::invalid_argument("negative read offset"))?;
        let rest = self.content.get(offset..).unwrap_or_default();
        let n = rest.len().min(buffer.len());
        buffer[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }

    fn write(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _offset: i64,
        _data: &[u8],
    ) -> VfsResult<u32> {
        Err(refused())
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let size = self.content.len();
        Ok(self.own.attr(context, size, 0o444, FileType::RegularFile))
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(refused())
    }

    fn open(&mut self, _context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpenResult> {
        if flags.access_mode() != OpenAccessMode::ReadOnly || flags.contains(libc::O_TRUNC) {
            return Err(refused());
        }
        Ok(OpenResult {
            fd: FileDescriptor::Stateless,
            can_cache: false,
        })
    }
}

struct MarkerSymlink {
    target: String,
    own: Own,
}

impl SymlinkBackend for MarkerSymlink {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok(OsString::from(&self.target))
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let size = self.target.len();
        Ok(self.own.attr(context, size, 0o777, FileType::Symlink))
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(refused())
    }
}
