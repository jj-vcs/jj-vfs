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

//! The directory node trait (README, "DirectoryBackend"). Status: contract;
//! change it only through Bogdan.
//!
//! A directory backend owns its entries (name to [`INodeNo`]) and its
//! [`BackendAttr`]. It does not own the child inodes: those live in the
//! inode store, and `add_child` and `remove_child` never touch a child's
//! `parents` list; vfs_core keeps parent links consistent (README).
//!
//! * **New children.** README silent; chosen by us: `mknod`, `mkdir`, `symlink`
//!   and `register_file` take the inode number that vfs_core allocated, add the
//!   entry `name -> ino` themselves (failing with `AlreadyExists` if the name
//!   is taken), and hand the new child's backend back to vfs_core, which stores
//!   it as an inode. A backend that creates children on its own, such as a
//!   hydrated directory, hands each child's backend over the first time
//!   `lookup` returns it ([`LookupResult`]).
//! * **Inode numbers for such children** come from the inode allocator that
//!   vfs_core registers in [`FsContext::extensions`].
//! * Every method is synchronous and called with the inode store locked (see
//!   `locking`). Backends may block on I/O through [`FsContext::block_on`].

use std::ffi::OsStr;
use std::ffi::OsString;
use std::time::SystemTime;

use crate::backends::FileBackend;
use crate::backends::SymlinkBackend;
use crate::error::VfsError;
use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::types::BackendAttr;
use crate::types::FileHandle;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::types::OpenFlags;

/// Called by [`DirectoryBackend::readdir`] once per entry with
/// `(ino, offset, kind, name)` (README). `offset` is the offset of the *next*
/// entry, which the kernel passes back to resume. Backends never emit `.`
/// or `..`, and the offsets they emit are at least 3 (see
/// [`DirectoryBackend::readdir`]). Returns `true` when the
/// reply buffer is full: the backend must stop and not count that entry as
/// returned. README silent on the return value; chosen by us to match
/// `fuser::ReplyDirectory::add`.
pub type ReaddirCallback<'a> = dyn FnMut(INodeNo, u64, FileType, &OsStr) -> bool + 'a;

/// Result of [`DirectoryBackend::opendir`] (README), shared with `core_vfs`.
/// `directory_handle` is the backend's own: vfs_core maps it to the handle the
/// kernel sees, so a stateless backend may return any value. `can_cache` is
/// `FOPEN_CACHE_DIR`.
pub use core_vfs::core_vfs::backends::OpendirResult;

/// The backend of a child node handed from a directory to vfs_core.
pub enum NewChild {
    Directory(Box<dyn DirectoryBackend>),
    File(Box<dyn FileBackend>),
    Symlink(Box<dyn SymlinkBackend>),
}

/// Result of [`DirectoryBackend::lookup`].
pub struct LookupResult {
    /// The child's inode number.
    pub ino: INodeNo,
    /// The child's backend, the first time this directory returns a child it
    /// created itself (for example while hydrating). vfs_core then inserts
    /// the inode with this directory as its only parent. `None` when the
    /// inode is already in the store.
    pub new_child: Option<NewChild>,
}

/// How eagerly a registered CAS file is pulled (README, `register_file`:
/// "pull urgency"). README silent on the values; chosen by us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullUrgency {
    /// Fetch on first read.
    Lazy,
    /// Start fetching now.
    Eager,
}

/// A CAS-backed file to pre-register (README, `register_file`: "digest,
/// size, and pull urgency").
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredFile {
    pub digest: String,
    pub size: u64,
    pub pull_urgency: PullUrgency,
}

/// The wait for the disk of an `fsyncdir`.
pub type DirectorySync = Box<dyn FnOnce() -> VfsResult<()> + Send>;

/// Operations on one directory node (README, "DirectoryBackend").
pub trait DirectoryBackend: Send {
    /// Returns whether the directory has no entries besides `.` and `..`.
    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool>;

    /// Looks up one entry. Fails with [`VfsError::not_found`] when absent.
    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult>;

    /// Returns the name under which `ino` is an entry, or `NotFound`.
    fn find_name_by_inode(&mut self, context: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString>;

    /// Number of entries, excluding `.` and `..` (README).
    fn get_children_count(&mut self, context: &FsContext<'_>) -> VfsResult<u64>;

    /// Adds the entry `name -> ino` for an inode that already exists (rename,
    /// link). Fails with `AlreadyExists` if `name` is taken. Does not update
    /// the child's `parents` (README).
    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()>;

    /// Removes the entry `name` and returns its inode number, or fails with
    /// `NotFound`. Does not update the child's `parents` (README).
    fn remove_child(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo>;

    /// Like [`Self::remove_child`], for an entry that a rename moves: the same
    /// rename gives the inode a name again with [`Self::add_child`] (also when
    /// it rolls back). `remove_child` alone means the entry is gone. The
    /// default does what `remove_child` does.
    fn remove_child_to_move(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<INodeNo> {
        self.remove_child(context, name)
    }

    /// Like [`Self::remove_child`], for the target of a `rename` over it: the
    /// same rename goes on to give `name` to the existing inode `by` (of
    /// `kind`), or, when it rolls back, to this entry again. A backend that
    /// keeps entries on disk can so replace one in one step rather than
    /// remove it first. The default does what `remove_child` does.
    fn remove_child_to_replace(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        _by: INodeNo,
        _kind: FileType,
    ) -> VfsResult<INodeNo> {
        self.remove_child(context, name)
    }

    /// Like [`Self::add_child`], for the rollback of a rename that failed
    /// after [`Self::remove_child_to_move`] took the entry out: it gives the
    /// inode its name back. A backend that keeps lines on disk for a move
    /// must not refuse it for lack of room. The default does what
    /// `add_child` does.
    fn restore_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        self.add_child(context, name, ino, kind)
    }

    /// Adds the entry `name -> ino` as a further name (a hard link) of
    /// `ino`, an existing file or symlink (`kind`), for `link`. Fails with
    /// `AlreadyExists` if `name` is taken; vfs_core adds the child's parent
    /// link after it succeeds (README) and never asks for a directory. The
    /// default refuses with `EPERM`, as for a filesystem without hard links.
    fn link_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
        _ino: INodeNo,
        _kind: FileType,
    ) -> VfsResult<()> {
        Err(crate::filesystem::link_not_permitted())
    }

    /// Whether `rename` may give the existing inode `ino` (of `kind`) the
    /// name `name` here. vfs_core asks the destination directory (each one,
    /// for an exchange) before the rename removes anything, so a refusal
    /// changes nothing. The default allows every move.
    fn check_move_in(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
        _ino: INodeNo,
        _kind: FileType,
    ) -> VfsResult<()> {
        Ok(())
    }

    /// Opens a listing stream.
    fn opendir(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult>;

    /// Lists entries after `offset`, calling `callback` for each until it
    /// returns `true` or the entries run out. Offsets stay valid across
    /// concurrent inserts and removals.
    ///
    /// Offsets: vfs_core emits `.` and `..` itself, with offsets 1 and 2,
    /// and calls the backend only for offsets of at least 2. The backend
    /// never emits `.` or `..`; `offset` 2 (or less) means "from the first
    /// entry", and every offset it passes to `callback` is at least 3.
    /// README silent; chosen by us.
    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()>;

    /// Closes a listing stream. Default: nothing to release.
    fn releasedir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
    ) -> VfsResult<()> {
        Ok(())
    }

    /// Returns what makes the directory's changes durable (`fsyncdir`), `None`
    /// if there is nothing to do. It runs with no lock held: a disk can take
    /// long, and the directory stays in use meanwhile. The handle is the one
    /// `opendir` returned.
    fn fsyncdir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
        _datasync: bool,
    ) -> VfsResult<Option<DirectorySync>> {
        Ok(None)
    }

    /// Creates a regular file (or another non-directory node of `kind`) and
    /// its entry.
    fn mknod(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>>;

    /// Creates a subdirectory and its entry.
    fn mkdir(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>>;

    /// Creates a symlink to `target` and its entry.
    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>>;

    /// Pre-registers a CAS-backed file and its entry. Default: unsupported
    /// (README: "defaulting to `ENOTSUP`").
    fn register_file(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
        _ino: INodeNo,
        _file: RegisteredFile,
    ) -> VfsResult<Box<dyn FileBackend>> {
        Err(VfsError::unimplemented("Not supported"))
    }

    /// Returns the directory's own attributes.
    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr>;

    /// Changes the directory's own attributes. `size` is accepted for the
    /// same shape as the other backends and is normally `None`.
    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr>;

    /// SHA-256 of the entries (README). Default: unsupported.
    fn get_digest(&mut self, _context: &FsContext<'_>) -> VfsResult<String> {
        Err(VfsError::unimplemented("Not supported"))
    }

    /// Opaque persisted form of this backend. Persistence is optional
    /// (README); default: not persisted.
    fn to_persisted_backend(&self) -> Option<Vec<u8>> {
        None
    }

    /// `(mode, atime_ns, mtime_ns, ctime_ns)` to persist, as in the other
    /// backends. Default: none.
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
