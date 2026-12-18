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

//! In-memory directory entry table and POSIX metadata building block.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::ops::Bound;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use crate::core_vfs::backends::ReaddirCallback;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;

// Monotonic sequence IDs (starting at 3, after `.` = 1 and `..` = 2) serve as
// stateless readdir offsets invariant across insertions and deletions.
static NEXT_SEQ_ID: AtomicU64 = AtomicU64::new(3);

struct DirEntry {
    name: OsString,
    inode_id: InodeId,
    file_type: FileType,
}

/// In-memory directory state (entry map and POSIX metadata) for concrete
/// [`DirectoryBackend`](crate::core_vfs::backends::DirectoryBackend) implementations to
/// wrap.
///
/// Intentionally does not implement `DirectoryBackend`: each concrete directory
/// defines its own `mknod`, `mkdir`, and `symlink` child-creation policy and
/// can delegate duplicate checking, inode allocation, and insertion to
/// [`Self::create_child`]. For a ready-to-use in-memory [`DirectoryBackend`]
/// creating [`InMemoryFile`](crate::core_vfs::backends::InMemoryFile) and
/// [`InMemorySymlink`](crate::core_vfs::backends::InMemorySymlink) children, see
/// [`InMemoryDirectoryBackend`](crate::core_vfs::backends::InMemoryDirectoryBackend).
///
/// Child entries receive strictly increasing stateless `readdir` offsets
/// (`> 2`, after `.` at `1` and `..` at `2`) that remain stable across
/// insertions and deletions, allowing wrappers to use a stateless directory
/// handle.
pub struct InMemoryDirectory {
    inode_id: InodeId,
    attributes: BackendAttr,
    // Maps active filename -> (permanent sequence ID, inode ID) so lookup runs
    // in a single O(log N) traversal.
    name_to_seq: BTreeMap<OsString, (u64, InodeId)>,
    // Maps sequence ID (stateless readdir offset) -> DirEntry.
    entries: BTreeMap<u64, DirEntry>,
}

impl InMemoryDirectory {
    /// Creates an empty [`InMemoryDirectory`] with `atime`, `mtime`, and
    /// `ctime` set to `now` and `perm` masked to the lower 12 POSIX mode bits
    /// (`0o7777`).
    pub fn new(inode_id: InodeId, mode: u32, now: SystemTime) -> Self {
        Self::with_metadata(inode_id, (mode & 0o7777) as u16, now, now, now)
    }

    /// Creates an empty [`InMemoryDirectory`] with explicit permission bits
    /// (masked to `0o7777`) and timestamps (`kind` is always
    /// [`FileType::Directory`]).
    pub fn with_metadata(
        inode_id: InodeId,
        perm: u16,
        atime: SystemTime,
        mtime: SystemTime,
        ctime: SystemTime,
    ) -> Self {
        let attributes = BackendAttr {
            size: 0,
            blksize: 4096,
            atime,
            mtime,
            ctime,
            perm: perm & 0o7777,
            kind: FileType::Directory,
        };
        Self {
            inode_id,
            attributes,
            name_to_seq: BTreeMap::new(),
            entries: BTreeMap::new(),
        }
    }

    /// Returns this directory's [`InodeId`].
    pub fn inode_id(&self) -> InodeId {
        self.inode_id
    }

    /// Returns this directory's current [`BackendAttr`].
    pub fn attributes(&self) -> BackendAttr {
        self.attributes
    }

    /// Returns `true` if the directory has no child entries (excluding `.` and
    /// `..`).
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the number of child entries (excluding `.` and `..`).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if an entry named `name` exists in this directory.
    pub fn contains(&self, name: &OsStr) -> bool {
        self.name_to_seq.contains_key(name)
    }

    /// Looks up the [`InodeId`] of child `name`, if present.
    pub fn lookup(&self, name: &OsStr) -> Option<InodeId> {
        self.name_to_seq.get(name).map(|&(_, ino)| ino)
    }

    /// Finds the filename associated with `child` via an `O(N)` scan, returning
    /// the lexicographically first match if `child` is hard-linked more than
    /// once in this directory.
    pub fn find_name_by_inode(&self, child: InodeId) -> Option<OsString> {
        self.name_to_seq
            .iter()
            .find_map(|(name, &(_, ino))| (ino == child).then(|| name.clone()))
    }

    /// Iterates over active child entry names in deterministic sorted order.
    pub fn entry_names(&self) -> impl Iterator<Item = &OsStr> {
        self.name_to_seq.keys().map(OsString::as_os_str)
    }

    /// Streams `.` (offset `1`), `..` (offset `2`), and child entries with
    /// offsets strictly greater than `offset` into `reply`, stopping early if
    /// `reply` returns `true`.
    pub fn readdir(
        &self,
        parent_ino: InodeId,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        if offset == 0 && reply(self.inode_id, 1, FileType::Directory, OsStr::new(".")) {
            return Ok(());
        }

        if offset <= 1 && reply(parent_ino, 2, FileType::Directory, OsStr::new("..")) {
            return Ok(());
        }

        for (&seq_id, entry) in self
            .entries
            .range((Bound::Excluded(offset), Bound::Unbounded))
        {
            if reply(entry.inode_id, seq_id, entry.file_type, &entry.name) {
                break;
            }
        }

        Ok(())
    }

    /// Inserts child `(name, inode_id, file_type)`, returning
    /// [`VfsErrorKind::AlreadyExists`](crate::core_vfs::error::VfsErrorKind::AlreadyExists)
    /// if `name` already exists. The caller manages the child inode's parent
    /// links.
    pub fn add_child(
        &mut self,
        name: OsString,
        inode_id: InodeId,
        file_type: FileType,
    ) -> VfsResult<()> {
        match self.name_to_seq.entry(name) {
            Entry::Occupied(e) => Err(VfsError::already_exists(format!(
                "Entry '{}' already exists",
                e.key().to_string_lossy()
            ))),
            Entry::Vacant(e) => {
                let seq_id = NEXT_SEQ_ID.fetch_add(1, Ordering::Relaxed);
                let entry_name = e.key().clone();
                e.insert((seq_id, inode_id));
                self.entries.insert(
                    seq_id,
                    DirEntry {
                        name: entry_name,
                        inode_id,
                        file_type,
                    },
                );
                Ok(())
            }
        }
    }

    /// Removes child `name`, returning its [`InodeId`] if it existed.
    pub fn remove_child(&mut self, name: &OsStr) -> Option<InodeId> {
        let (seq_id, inode_id) = self.name_to_seq.remove(name)?;
        self.entries.remove(&seq_id);
        Some(inode_id)
    }

    /// Updates any `Some` fields on this directory's attributes (masking `perm`
    /// to `0o7777`) and returns the resulting [`BackendAttr`].
    pub fn setattr(
        &mut self,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> BackendAttr {
        if let Some(s) = size {
            self.attributes.size = s;
        }
        if let Some(atime) = atime {
            self.attributes.atime = atime;
        }
        if let Some(mtime) = mtime {
            self.attributes.mtime = mtime;
        }
        if let Some(ctime) = ctime {
            self.attributes.ctime = ctime;
        }
        if let Some(perm) = perm {
            self.attributes.perm = perm & 0o7777;
        }
        self.attributes
    }

    /// Allocates a child [`InodeId`], builds its [`InodeKind`] via `make_kind`,
    /// links `name` in this directory, and stores the new [`Inode`] (owned by
    /// `context.user_context` with `self.inode_id()` as parent) in
    /// `context.inode_store`.
    ///
    /// Returns [`VfsErrorKind::AlreadyExists`](crate::core_vfs::error::VfsErrorKind::AlreadyExists)
    /// without invoking `make_kind` if `name` already exists. If `make_kind`
    /// fails, neither this directory nor `context.inode_store` is modified.
    pub fn create_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        file_type: FileType,
        make_kind: impl FnOnce(InodeId) -> VfsResult<InodeKind>,
    ) -> VfsResult<InodeId> {
        if self.name_to_seq.contains_key(name) {
            return Err(VfsError::already_exists(format!(
                "Entry '{}' already exists",
                name.to_string_lossy()
            )));
        }

        let new_inode_id = context.inode_store.next_inode_id(self.inode_id);
        let kind = make_kind(new_inode_id)?;
        let new_inode = Inode::new(
            &context.user_context,
            new_inode_id,
            vec![self.inode_id],
            kind,
            file_type,
        );
        self.add_child(name.to_os_string(), new_inode_id, file_type)?;
        context.inode_store.store_inode(new_inode);
        Ok(new_inode_id)
    }
}
