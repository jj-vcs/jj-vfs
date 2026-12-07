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

//! The VFS-level POSIX node (README, "Inode").
//!
//! An [`Inode`] wraps one backend and adds what the README puts in the inode
//! layer: the inode number, the parent links that give `nlink`, `uid` and
//! `gid`, and open-file bookkeeping. Status: contract; change it only through
//! Bogdan. Package A1 fills in only `Inode::add_remove_parent`, the lookup
//! counts and `tests/inode_store.rs`.
//!
//! * `parents` has one element per directory entry naming this inode, including
//!   duplicates (README). vfs_core keeps it consistent with the directories'
//!   entries through [`Inode::add_remove_parent`].
//! * `nlink` is `parents.len()` for files and symlinks (README,
//!   `backend_attr_to_attr`) and 1 for every directory (see there).
//! * Inodes are never evicted: `forget` only decrements `lookup_count` (a no-op
//!   for the demo), so a kernel-cached inode number never dangles.
//! * Persistence (`restore`, `to_persisted`) is optional in the README and left
//!   out.

use crate::backends::DirectoryBackend;
use crate::backends::FileBackend;
use crate::backends::NewChild;
use crate::backends::SymlinkBackend;
use crate::filesystem::FileAttr;
use crate::types::BackendAttr;
use crate::types::INodeNo;
use crate::user_context::UserContext;

/// FUSE passthrough state of an open file (README, "PassthroughData").
///
/// Contract note: passthrough is off for the demo, so this type has no
/// values and `passthrough_data` is always `None`. The README's fields
/// (`fuser::BackingId`, `fuser::FileHandle`) return with passthrough.
#[derive(Debug)]
pub enum PassthroughData {}

/// The node payload (README, "Polymorphic payload").
pub enum InodeKind {
    Directory {
        backend: Box<dyn DirectoryBackend>,
    },
    File {
        backend: Box<dyn FileBackend>,
        /// Number of open handles; `release` of the last one calls the
        /// backend's `release` (README).
        open_count: u32,
        passthrough_data: Option<PassthroughData>,
    },
    Symlink {
        backend: Box<dyn SymlinkBackend>,
    },
}

impl From<NewChild> for InodeKind {
    fn from(child: NewChild) -> Self {
        match child {
            NewChild::Directory(backend) => InodeKind::Directory { backend },
            NewChild::File(backend) => InodeKind::File {
                backend,
                open_count: 0,
                passthrough_data: None,
            },
            NewChild::Symlink(backend) => InodeKind::Symlink { backend },
        }
    }
}

/// A node in the inode store.
pub struct Inode {
    pub id: INodeNo,
    /// One element per directory entry naming this inode. Empty for the root
    /// and for an unlinked inode that is still open.
    pub parents: Vec<INodeNo>,
    pub uid: u32,
    pub gid: u32,
    /// Lookups the kernel has not yet forgotten. README silent; chosen by us
    /// so that eviction can be added after the demo without changing
    /// callers.
    pub lookup_count: u64,
    pub kind: InodeKind,
}

impl Inode {
    /// A new inode owned by `user`, with `parent` as its only parent link
    /// (`None` for the root).
    pub fn new(id: INodeNo, parent: Option<INodeNo>, user: &UserContext, kind: InodeKind) -> Self {
        Self {
            id,
            parents: parent.into_iter().collect(),
            uid: user.uid,
            gid: user.gid,
            lookup_count: 0,
            kind,
        }
    }

    /// Adds and removes one parent link each, in one step (README:
    /// `add_remove_parent` "updates `parents` atomically during `link`,
    /// `unlink`, and `rename`"). Removing removes one occurrence; removing a
    /// parent that is not linked is an internal error.
    pub fn add_remove_parent(
        &mut self,
        add: Option<INodeNo>,
        remove: Option<INodeNo>,
    ) -> crate::error::VfsResult<()> {
        let _ = (add, remove);
        todo!("A1: inode parent links")
    }

    /// Builds the kernel-facing attributes from the backend's: `ino` from
    /// `id`, `uid` and `gid` from the inode, `blocks` from the size in
    /// 512-byte units (README, `backend_attr_to_attr`).
    ///
    /// `nlink`: `parents.len()` for files and symlinks (README), so an
    /// unlinked file that is still open reports 0. Every directory, the root
    /// included, reports 1, the convention for "subdirectory count unknown"
    /// that btrfs uses and `find` understands.
    /// Contract note: provisional, until Bogdan confirms. The README's
    /// `parents.len()` would give a directory 1 as well, but POSIX tools
    /// expect 2 plus the number of subdirectories otherwise.
    pub fn backend_attr_to_attr(&self, attr: &BackendAttr) -> FileAttr {
        let nlink = match self.kind {
            InodeKind::Directory { .. } => 1,
            _ => u32::try_from(self.parents.len()).unwrap_or(u32::MAX),
        };
        FileAttr {
            ino: self.id,
            size: attr.size,
            blocks: attr.size.div_ceil(512),
            atime: attr.atime,
            mtime: attr.mtime,
            ctime: attr.ctime,
            kind: attr.kind,
            perm: attr.perm,
            nlink,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: attr.blksize,
        }
    }
}
