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

//! The concrete [`Filesystem`] (README, "vfs_core"). Owner: package A3.
//!
//! `VfsCore` owns the [`InodeStore`] and the handle tables and dispatches
//! every call to the store and the node backends:
//!
//! * rename by [`LockedRenameTopology`] through `lock_for_rename`, with
//!   `RENAME_NOREPLACE` and `RENAME_EXCHANGE`; unlink and rmdir through
//!   `lock_for_remove_entry`; `link` fails with `EPERM`;
//! * parent links (`Inode::add_remove_parent`) kept consistent with the
//!   directories' entries, which the backends do not do themselves;
//! * errnos that `VfsErrorKind` maps lossily (`ENOTDIR`, `EISDIR`, `ENOTEMPTY`)
//!   built with `VfsError::with_errno`;
//! * kernel invalidations sent only after the store lock is released.
//!
//! It registers its [`InodeAllocator`] in the [`Extensions`] it hands to
//! backends, so hydrators can number the children they create.
//!
//! [`Filesystem`]: crate::filesystem::Filesystem
//! [`LockedRenameTopology`]: crate::locking::LockedRenameTopology
//! [`InodeAllocator`]: crate::inode_store::InodeAllocator
//! [`Extensions`]: crate::extensions::Extensions

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;

use crate::backends::DirectoryBackend;
use crate::backends::ReaddirCallback;
use crate::clock::Clock;
use crate::error::VfsResult;
use crate::extensions::ExtensionsBuilder;
use crate::filesystem::FileAttr;
use crate::filesystem::Filesystem;
use crate::filesystem::InvalidationNotifier;
use crate::filesystem::Opened;
use crate::filesystem::SetAttrRequest;
use crate::filesystem::StatFs;
use crate::fs_context::FsContext;
use crate::inode_store::InodeStore;
use crate::types::FileHandle;
use crate::types::INodeNo;
use crate::types::OpenFlags;
use crate::types::RenameFlags;
use crate::user_context::UserContext;

/// The filesystem over one inode store.
pub struct VfsCore {
    store: InodeStore,
}

impl VfsCore {
    /// A filesystem whose root directory is `root`, owned by `owner`.
    /// `extensions` carries the product's injections (for jjfsd, its
    /// `CasClient`); `VfsCore` adds its inode allocator before building it.
    /// `rt` must be a multi-thread runtime (see `FsContext::block_on`).
    pub fn new(
        root: Box<dyn DirectoryBackend>,
        owner: UserContext,
        extensions: ExtensionsBuilder,
        clock: Arc<dyn Clock>,
        rt: tokio::runtime::Handle,
    ) -> Self {
        let _ = (root, owner, extensions, clock, rt);
        todo!("A3: VfsCore")
    }

    /// The inode store, for jjfsd's snapshot walk and checkout.
    pub fn store(&self) -> &InodeStore {
        &self.store
    }
}

macro_rules! a3 {
    ($($arg:expr),*) => {{
        let _ = ($($arg),*);
        todo!("A3: VfsCore")
    }};
}

impl Filesystem for VfsCore {
    fn init(&self) -> VfsResult<()> {
        a3!()
    }

    fn lookup(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<FileAttr> {
        a3!(user, parent, name)
    }

    fn getattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: Option<FileHandle>,
    ) -> VfsResult<FileAttr> {
        a3!(user, ino, fh)
    }

    fn statfs(&self, user: UserContext, ino: INodeNo) -> VfsResult<StatFs> {
        a3!(user, ino)
    }

    fn setattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: Option<FileHandle>,
        changes: SetAttrRequest,
    ) -> VfsResult<FileAttr> {
        a3!(user, ino, fh, changes)
    }

    fn mknod(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
    ) -> VfsResult<FileAttr> {
        a3!(user, parent, name, mode, umask, rdev)
    }

    fn mkdir(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
    ) -> VfsResult<FileAttr> {
        a3!(user, parent, name, mode, umask)
    }

    fn symlink(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<FileAttr> {
        a3!(user, parent, name, target)
    }

    fn unlink(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        a3!(user, parent, name)
    }

    fn rmdir(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        a3!(user, parent, name)
    }

    fn rename(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> VfsResult<()> {
        a3!(user, parent, name, new_parent, new_name, flags)
    }

    fn open(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened> {
        a3!(user, ino, flags)
    }

    fn create(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: OpenFlags,
    ) -> VfsResult<(FileAttr, Opened)> {
        a3!(user, parent, name, mode, umask, flags)
    }

    fn read(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> VfsResult<Vec<u8>> {
        a3!(user, ino, fh, offset, size)
    }

    fn write(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32> {
        a3!(user, ino, fh, offset, data)
    }

    fn release(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()> {
        a3!(user, ino, fh)
    }

    fn opendir(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened> {
        a3!(user, ino, flags)
    }

    fn readdir(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        a3!(user, ino, fh, offset, callback)
    }

    fn releasedir(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()> {
        a3!(user, ino, fh)
    }

    fn readlink(&self, user: UserContext, ino: INodeNo) -> VfsResult<OsString> {
        a3!(user, ino)
    }

    fn fallocate(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> VfsResult<()> {
        a3!(user, ino, fh, offset, length, mode)
    }

    fn set_notifier(&self, notifier: Arc<dyn InvalidationNotifier>) {
        a3!(notifier)
    }

    fn notifier(&self) -> Option<Arc<dyn InvalidationNotifier>> {
        a3!()
    }

    fn notify_inval_entry(&self, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        a3!(parent, name)
    }

    fn notify_inval_inode(&self, ino: INodeNo) -> VfsResult<()> {
        a3!(ino)
    }

    fn rt(&self) -> &tokio::runtime::Handle {
        a3!()
    }

    fn create_context(&self, user: UserContext) -> FsContext<'_> {
        a3!(user)
    }
}
