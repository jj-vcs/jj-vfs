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

//! An in-memory, mutable directory (README, "VirtualDirectory"). Owner:
//! package A2.
//!
//! * Entries live in memory, name to inode number and file type.
//! * `readdir` is stateless: an entry's offset is stable for the life of the
//!   directory, so inserts and removals during a listing neither repeat nor
//!   skip the other entries. Offsets start at 3 (see `DirectoryBackend::
//!   readdir`). README: `StatelessDirEntries`; the stateful variant is left
//!   out.
//! * New children: `mknod`, `mkdir` and `symlink` ask a [`ChildFactory`] for
//!   the child's backend. Contract note: the README's `VirtualDirectory`
//!   creates core's own `RegularFile` and `SymlinkFile`, which are not in the
//!   code drop; the factory lets jjfsd supply its writable files and lets tests
//!   use [`crate::memory_nodes`].
//! * Children created by a hydrator are added with
//!   [`VirtualDirectory::insert_new_child`] and handed to vfs_core on their
//!   first `lookup` (see [`LookupResult`]).
//!
//! [`LookupResult`]: crate::backends::LookupResult

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::SystemTime;

use crate::backends::DirectoryBackend;
use crate::backends::FileBackend;
use crate::backends::LookupResult;
use crate::backends::NewChild;
use crate::backends::OpendirResult;
use crate::backends::ReaddirCallback;
use crate::backends::SymlinkBackend;
use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::types::BackendAttr;
use crate::types::FileHandle;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::types::OpenFlags;

/// Creates the backends of new children for a [`VirtualDirectory`]. README
/// silent; chosen by us (see the module docs).
pub trait ChildFactory: Send + Sync {
    /// A new, empty regular file (or other non-directory node of `kind`)
    /// that will be the entry `name` with inode number `ino`.
    fn new_file(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>>;

    /// A new, empty directory that will be the entry `name` with inode
    /// number `ino`.
    fn new_directory(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>>;

    /// A new symlink to `target` that will be the entry `name` with inode
    /// number `ino`.
    fn new_symlink(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>>;
}

/// An in-memory directory.
pub struct VirtualDirectory {
    attr: BackendAttr,
    factory: Arc<dyn ChildFactory>,
}

impl VirtualDirectory {
    /// An empty directory with the given attributes.
    pub fn new(attr: BackendAttr, factory: Arc<dyn ChildFactory>) -> Self {
        Self { attr, factory }
    }

    /// Every entry as `(name, ino, kind)`, sorted by name, including children
    /// not yet handed over to vfs_core. For a product's own walks under
    /// `lock_all` (jjfsd's snapshot and checkout merge), which have no
    /// directory handle. Never calls a backend.
    pub fn entries(&self) -> Vec<(OsString, INodeNo, FileType)> {
        todo!("A2: VirtualDirectory::entries")
    }

    /// Adds an entry whose inode vfs_core has not seen yet; `lookup` hands
    /// `child` over once. Fails with `AlreadyExists` if `name` is taken.
    pub fn insert_new_child(
        &mut self,
        name: OsString,
        ino: INodeNo,
        kind: FileType,
        child: NewChild,
    ) -> VfsResult<()> {
        let _ = (name, ino, kind, child, &self.attr, &self.factory);
        todo!("A2: VirtualDirectory")
    }
}

impl DirectoryBackend for VirtualDirectory {
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool> {
        let _ = context;
        todo!("A2: VirtualDirectory")
    }

    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        let _ = (context, name);
        todo!("A2: VirtualDirectory")
    }

    fn find_name_by_inode(&mut self, context: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString> {
        let _ = (context, ino);
        todo!("A2: VirtualDirectory")
    }

    fn get_children_count(&mut self, context: &FsContext<'_>) -> VfsResult<u64> {
        let _ = context;
        todo!("A2: VirtualDirectory")
    }

    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        let _ = (context, name, ino, kind);
        todo!("A2: VirtualDirectory")
    }

    fn remove_child(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        let _ = (context, name);
        todo!("A2: VirtualDirectory")
    }

    fn opendir(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        let _ = (context, flags);
        todo!("A2: VirtualDirectory")
    }

    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        let _ = (context, directory_handle, offset, callback);
        todo!("A2: VirtualDirectory")
    }

    fn mknod(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        let _ = (context, name, ino, kind, perm, rdev);
        todo!("A2: VirtualDirectory")
    }

    fn mkdir(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        let _ = (context, name, ino, perm);
        todo!("A2: VirtualDirectory")
    }

    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        let _ = (context, name, ino, target);
        todo!("A2: VirtualDirectory")
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let _ = context;
        todo!("A2: VirtualDirectory")
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        let _ = (context, size, atime, mtime, ctime, perm);
        todo!("A2: VirtualDirectory")
    }
}
