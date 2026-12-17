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

//! A switch that makes the mount read-only, with no window around it.
//!
//! * **Why.** When jj-daemon runs another jj-lib, jjfsd cannot be snapshotted.
//!   It must then never acknowledge a write it may lose: with unsaved changes
//!   the mount stays but takes no new ones, and a clean mount that is about to
//!   exit takes none between the check that it is clean and the unmount.
//! * **No window.** [`GatedFilesystem`] holds [`WriteGate::enter`]'s guard for
//!   the whole of every operation that changes the tree or a file. The guard is
//!   the read side of a lock, [`WriteGate::set_read_only`] the write side, so
//!   the switch waits for the operations in flight, which are then recorded as
//!   changes and seen by a check that follows it, and every operation that
//!   starts after it fails. A write that reaches jjfsd is therefore either
//!   rejected, or acknowledged and counted; it is never acknowledged and missed
//!   (stores into a shared mapping do not reach it: see "Not covered").
//! * **What fails.** `setattr` (also times and permissions), `mknod`, `mkdir`,
//!   `symlink`, `link`, `unlink`, `rmdir`, `rename`, `create`, `write`,
//!   `append` and `fallocate`, with `EROFS`. Everything else, reads and
//!   directory listings included, goes through. `open` for writing succeeds: it
//!   changes nothing, and its first write fails.
//! * **Blocking.** [`WriteGate::set_read_only`] waits for the operations in
//!   flight, which may be waiting on jj-daemon for content, so call it from a
//!   blocking thread, never from a runtime thread.
//! * **Not covered.** Stores into a `mmap(MAP_SHARED)` mapping: the kernel
//!   accepts them into its page cache without calling jjfsd, so the gate never
//!   sees them. Once the mount is read-only, the kernel's later writeback of
//!   those pages fails with `EROFS` and the bytes are dropped; only a process
//!   that calls `msync` or `fsync` sees the error. So "acknowledged and
//!   counted" holds for the calls that reach jjfsd, not for such stores.
//!   Checkouts and snapshots are jj-daemon's, not the application's: they go
//!   through `ControlHandler`, not this wrapper.
//! * **Passthrough.** The calls of FUSE passthrough are forwarded, so a
//!   writable mount serves ignored (overlay) files through it as usual. While
//!   the mount is read-only no new backing file is offered: the open is served
//!   by jjfsd, and a write through it fails with `EROFS`. An offer is made
//!   under the same guard as a change, so one in flight when the switch comes
//!   completes first and counts as handed over, and any later one is refused. A
//!   file handed over before the switch stays writable by the kernel, which
//!   bypasses jjfsd, until it is closed. A new open of such a file joins the
//!   existing hand-over and can write too, for as long as any handle of the
//!   file stays open. This gap is deliberate: passthrough applies only to
//!   ignored, overlay files, which a snapshot never takes, while the gate
//!   protects unsaved writes to tracked files. `readdirplus` only reads, and is
//!   forwarded always.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::RwLockReadGuard;

use core_vfs_reimpl::backends::ReaddirCallback;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::BackingFile;
use core_vfs_reimpl::filesystem::FileAttr;
use core_vfs_reimpl::filesystem::Filesystem;
use core_vfs_reimpl::filesystem::InvalidationNotifier;
use core_vfs_reimpl::filesystem::Opened;
use core_vfs_reimpl::filesystem::ReaddirPlusCallback;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use core_vfs_reimpl::filesystem::StatFs;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::types::RenameFlags;
use core_vfs_reimpl::user_context::UserContext;

/// The error of a change attempted while the mount is read-only.
pub fn read_only_error() -> VfsError {
    VfsError::permission_denied(
        "this workspace is read-only until jj-daemon and jjfsd run the same jj-lib",
    )
    .with_errno(libc::EROFS)
}

/// Whether the mount takes changes. Clones of the `Arc` share one switch.
#[derive(Debug, Default)]
pub struct WriteGate {
    read_only: RwLock<bool>,
}

impl WriteGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Starts a change: fails with `EROFS` while read-only, otherwise returns
    /// a guard to hold until the change is done.
    pub fn enter(&self) -> VfsResult<WriteGuard<'_>> {
        let guard = self
            .read_only
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *guard {
            return Err(read_only_error());
        }
        Ok(WriteGuard { _guard: guard })
    }

    /// Starts the offer of a backing file: `None` while read-only, otherwise a
    /// guard to hold until the offer is made, so that [`Self::set_read_only`]
    /// waits for it and an offer is either complete before the switch or
    /// refused.
    pub fn enter_offer(&self) -> Option<WriteGuard<'_>> {
        self.enter().ok()
    }

    /// Switches read-only mode on or off. Returns once every change that
    /// started before has finished; none starts while it waits. Blocking: see
    /// the module documentation.
    pub fn set_read_only(&self, read_only: bool) {
        *self
            .read_only
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = read_only;
    }

    pub fn is_read_only(&self) -> bool {
        *self
            .read_only
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A change in progress: [`WriteGate::set_read_only`] waits for it.
pub struct WriteGuard<'a> {
    _guard: RwLockReadGuard<'a, bool>,
}

/// A [`Filesystem`] that fails every change with `EROFS` while its
/// [`WriteGate`] is read-only, and otherwise passes everything on.
pub struct GatedFilesystem {
    inner: Arc<dyn Filesystem>,
    gate: Arc<WriteGate>,
}

impl GatedFilesystem {
    pub fn new(inner: Arc<dyn Filesystem>, gate: Arc<WriteGate>) -> Self {
        Self { inner, gate }
    }
}

impl Filesystem for GatedFilesystem {
    fn init(&self) -> VfsResult<()> {
        self.inner.init()
    }

    fn lookup(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<FileAttr> {
        self.inner.lookup(user, parent, name)
    }

    fn forget(&self, ino: INodeNo, nlookup: u64) {
        self.inner.forget(ino, nlookup);
    }

    fn getattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: Option<FileHandle>,
    ) -> VfsResult<FileAttr> {
        self.inner.getattr(user, ino, fh)
    }

    fn statfs(&self, user: UserContext, ino: INodeNo) -> VfsResult<StatFs> {
        self.inner.statfs(user, ino)
    }

    fn setattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: Option<FileHandle>,
        changes: SetAttrRequest,
    ) -> VfsResult<FileAttr> {
        let _change = self.gate.enter()?;
        self.inner.setattr(user, ino, fh, changes)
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
        let _change = self.gate.enter()?;
        self.inner.mknod(user, parent, name, mode, umask, rdev)
    }

    fn mkdir(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
    ) -> VfsResult<FileAttr> {
        let _change = self.gate.enter()?;
        self.inner.mkdir(user, parent, name, mode, umask)
    }

    fn symlink(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<FileAttr> {
        let _change = self.gate.enter()?;
        self.inner.symlink(user, parent, name, target)
    }

    fn unlink(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        let _change = self.gate.enter()?;
        self.inner.unlink(user, parent, name)
    }

    fn rmdir(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        let _change = self.gate.enter()?;
        self.inner.rmdir(user, parent, name)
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
        let _change = self.gate.enter()?;
        self.inner
            .rename(user, parent, name, new_parent, new_name, flags)
    }

    fn link(
        &self,
        user: UserContext,
        ino: INodeNo,
        new_parent: INodeNo,
        new_name: &OsStr,
    ) -> VfsResult<FileAttr> {
        let _change = self.gate.enter()?;
        self.inner.link(user, ino, new_parent, new_name)
    }

    fn open(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened> {
        self.inner.open(user, ino, flags)
    }

    fn supports_passthrough(&self) -> bool {
        self.inner.supports_passthrough()
    }

    /// Refused (`None`, so the open is served by jjfsd) while read-only. The
    /// inner filesystem is then never asked, so nothing is registered and
    /// there is nothing to report unused.
    fn backing_file(
        &self,
        user: UserContext,
        ino: INodeNo,
        flags: OpenFlags,
    ) -> Option<BackingFile> {
        let _offer = self.gate.enter_offer()?;
        self.inner.backing_file(user, ino, flags)
    }

    fn backing_file_unused(&self, user: UserContext, ino: INodeNo) {
        self.inner.backing_file_unused(user, ino);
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
        let _change = self.gate.enter()?;
        self.inner.create(user, parent, name, mode, umask, flags)
    }

    fn read(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> VfsResult<Vec<u8>> {
        self.inner.read(user, ino, fh, offset, size)
    }

    fn write(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let _change = self.gate.enter()?;
        self.inner.write(user, ino, fh, offset, data)
    }

    fn append(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let _change = self.gate.enter()?;
        self.inner.append(user, ino, fh, offset, data)
    }

    fn flush(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()> {
        self.inner.flush(user, ino, fh)
    }

    fn release(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()> {
        self.inner.release(user, ino, fh)
    }

    fn fsync(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
    ) -> VfsResult<()> {
        self.inner.fsync(user, ino, fh, datasync)
    }

    fn opendir(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened> {
        self.inner.opendir(user, ino, flags)
    }

    fn readdir(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.inner.readdir(user, ino, fh, offset, callback)
    }

    fn readdirplus(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        callback: &mut ReaddirPlusCallback<'_>,
    ) -> VfsResult<()> {
        self.inner.readdirplus(user, ino, fh, offset, callback)
    }

    fn releasedir(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()> {
        self.inner.releasedir(user, ino, fh)
    }

    fn readlink(&self, user: UserContext, ino: INodeNo) -> VfsResult<OsString> {
        self.inner.readlink(user, ino)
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
        let _change = self.gate.enter()?;
        self.inner.fallocate(user, ino, fh, offset, length, mode)
    }

    fn fsyncdir(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
    ) -> VfsResult<()> {
        self.inner.fsyncdir(user, ino, fh, datasync)
    }

    fn set_notifier(&self, notifier: Arc<dyn InvalidationNotifier>) {
        self.inner.set_notifier(notifier);
    }

    fn notifier(&self) -> Option<Arc<dyn InvalidationNotifier>> {
        self.inner.notifier()
    }

    fn notify_inval_entry(&self, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        self.inner.notify_inval_entry(parent, name)
    }

    fn notify_inval_inode(&self, ino: INodeNo) -> VfsResult<()> {
        self.inner.notify_inval_inode(ino)
    }

    fn rt(&self) -> &tokio::runtime::Handle {
        self.inner.rt()
    }

    fn create_context(&self, user: UserContext) -> FsContext<'_> {
        self.inner.create_context(user)
    }
}
