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

//! What a file system implements to be served by a [`Session`].
//!
//! [`Session`]: crate::Session

use std::ffi::OsStr;
use std::time::SystemTime;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::types::TimeOrNow;

use crate::passthrough::BackingFiles;
use crate::reply::AttrReply;
use crate::reply::CreateReply;
use crate::reply::DataReply;
use crate::reply::DirectoryPlusReply;
use crate::reply::DirectoryReply;
use crate::reply::EmptyReply;
use crate::reply::EntryReply;
use crate::reply::OpenReply;
use crate::reply::StatfsReply;
use crate::reply::WriteReply;

/// The changes of one `setattr`. `None` leaves a field as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AttrChanges {
    /// Permission bits (`mode & 0o7777`).
    pub perm: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<TimeOrNow>,
    pub mtime: Option<TimeOrNow>,
    pub ctime: Option<SystemTime>,
}

fn unsupported() -> VfsError {
    VfsError::from_errno(libc::ENOSYS)
}

/// Who sends a write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writer {
    /// A program, and waits for the answer. With the flags that its descriptor
    /// has now, so they show an `O_APPEND` set after the open.
    Program(OpenFlags),
    /// The kernel: it writes back what programs stored through a mapping. The
    /// handle can be another one of the file. If it is refused, a program hears
    /// of it only if it asks (`msync`), and the kernel keeps the data in its
    /// cache, but does not try again.
    Kernel,
}

impl Writer {
    /// Whether the data belongs at the end of the file. The kernel knows where
    /// its own pages belong.
    pub fn appends(self) -> bool {
        match self {
            Self::Program(flags) => flags.contains(libc::O_APPEND),
            Self::Kernel => false,
        }
    }
}

/// The operations of a file system, called on the session's workers.
///
/// * **Replies are owned.** Every reply can move to another thread and be sent
///   from there. The call may return first, and its worker then takes the next
///   request. Names and data are borrowed from the request buffer, so what an
///   answer needs later must be copied. A reply dropped unsent fails the
///   request with `EIO`.
/// * **References.** The kernel holds one reference for each inode handed to it
///   by [`EntryReply::entry`], [`CreateReply::created`] or a sent
///   [`DirectoryPlusReply`]. The transport counts them; an implementation gets
///   them back in one [`Self::forgotten`].
/// * **`ENOSYS` is remembered.** It is the default of most methods, and the
///   kernel does not ask again for some. For [`Self::flush`], [`Self::fsync`]
///   and [`Self::fsyncdir`] it then reports success to every caller, so these
///   have no default.
/// * **Invalidation.** Never wait for one here (see [`Invalidator`]).
///
/// [`Invalidator`]: crate::Invalidator
#[expect(unused_variables, clippy::too_many_arguments)]
pub trait Operations: Send + Sync + 'static {
    /// Called first, before anything is mounted. An error fails the mount, and
    /// nothing else is called then, so a file system that can serve only one
    /// session refuses a second one here without harm to the first.
    fn claim(&self) -> VfsResult<()> {
        Ok(())
    }

    /// Called once, before any request. An error fails the mount.
    fn init(&self) -> VfsResult<()> {
        Ok(())
    }

    /// The backing files of opens, if there are any. The kernel is asked for
    /// passthrough only then, because the mount then counts as one level of
    /// file system stacking. Must always give the same answer.
    fn backing_files(&self) -> Option<&dyn BackingFiles> {
        None
    }

    /// Whether to mount read-only: the kernel then refuses every change with
    /// `EROFS` itself, and `access` says so, which is never asked here.
    fn read_only(&self) -> bool {
        false
    }

    /// Whether [`Self::readdirplus`] is served. A mount that asks the kernel
    /// for it without that is refused: every listing would fail.
    fn serves_readdirplus(&self) -> bool {
        false
    }

    /// The connection has ended: the last program let go of the mount, or it
    /// was aborted. No request follows, and nobody waits for an answer. The
    /// open requests are waited for all the same before [`Self::destroy`], so
    /// this is the place to give up work that has not started. Called once,
    /// also after an [`Self::init`] that failed.
    ///
    /// The workers of the session have ended by then, so a call that blocks
    /// one delays this, and cannot be cancelled from here. Only work on other
    /// threads can.
    ///
    /// Not at an unmount: whoever still uses the mount then is served as
    /// before.
    fn connection_ended(&self) {}

    /// The session is over: every request was answered and no other call
    /// follows. The kernel holds no reference any more, and there is no
    /// [`Self::forgotten`] for those it had left.
    fn destroy(&self) {}

    /// The kernel gave up its last reference to `ino`. It was given
    /// `references` since the last such call.
    ///
    /// Not a permission to drop the inode: a reply in progress on another
    /// thread may be about to hand it out again.
    fn forgotten(&self, ino: InodeId, references: u64) {}

    fn lookup(&self, caller: &OpContext, parent: InodeId, name: &OsStr, reply: EntryReply);

    fn getattr(&self, caller: &OpContext, ino: InodeId, fh: Option<FileHandle>, reply: AttrReply);

    fn setattr(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: Option<FileHandle>,
        changes: AttrChanges,
        reply: AttrReply,
    ) {
        reply.error(&unsupported());
    }

    fn readlink(&self, caller: &OpContext, ino: InodeId, reply: DataReply) {
        reply.error(&unsupported());
    }

    /// `mode` holds the file type and the permissions.
    fn mknod(
        &self,
        caller: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        reply: EntryReply,
    ) {
        reply.error(&unsupported());
    }

    fn mkdir(
        &self,
        caller: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: EntryReply,
    ) {
        reply.error(&unsupported());
    }

    fn symlink(
        &self,
        caller: &OpContext,
        parent: InodeId,
        name: &OsStr,
        target: &OsStr,
        reply: EntryReply,
    ) {
        reply.error(&unsupported());
    }

    fn unlink(&self, caller: &OpContext, parent: InodeId, name: &OsStr, reply: EmptyReply) {
        reply.error(&unsupported());
    }

    fn rmdir(&self, caller: &OpContext, parent: InodeId, name: &OsStr, reply: EmptyReply) {
        reply.error(&unsupported());
    }

    fn rename(
        &self,
        caller: &OpContext,
        parent: InodeId,
        name: &OsStr,
        new_parent: InodeId,
        new_name: &OsStr,
        flags: RenameFlags,
        reply: EmptyReply,
    ) {
        reply.error(&unsupported());
    }

    fn link(
        &self,
        caller: &OpContext,
        ino: InodeId,
        new_parent: InodeId,
        new_name: &OsStr,
        reply: EntryReply,
    ) {
        reply.error(&unsupported());
    }

    fn open(&self, caller: &OpContext, ino: InodeId, flags: OpenFlags, reply: OpenReply) {
        reply.error(&unsupported());
    }

    /// `mode` holds the file type and the permissions.
    fn create(
        &self,
        caller: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: OpenFlags,
        reply: CreateReply,
    ) {
        reply.error(&unsupported());
    }

    /// A reply shorter than `size` means end of file.
    fn read(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
        reply: DataReply,
    ) {
        reply.error(&unsupported());
    }

    fn write(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        writer: Writer,
        reply: WriteReply,
    ) {
        reply.error(&unsupported());
    }

    fn fallocate(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: EmptyReply,
    ) {
        reply.error(&unsupported());
    }

    /// A descriptor was closed; others may share the handle.
    fn flush(&self, caller: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply);

    fn fsync(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        datasync: bool,
        reply: EmptyReply,
    );

    /// The last descriptor of the handle was closed. No program sees an error.
    fn release(&self, caller: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        reply.error(&unsupported());
    }

    fn opendir(&self, caller: &OpContext, ino: InodeId, flags: OpenFlags, reply: OpenReply) {
        reply.error(&unsupported());
    }

    fn readdir(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        reply: DirectoryReply,
    ) {
        reply.error(&unsupported());
    }

    /// Only called with [`KernelOptions::readdirplus`]. A file system that has
    /// it says so in [`Self::serves_readdirplus`].
    ///
    /// [`KernelOptions::readdirplus`]: crate::KernelOptions::readdirplus
    fn readdirplus(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        reply: DirectoryPlusReply,
    ) {
        reply.error(&unsupported());
    }

    fn fsyncdir(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        datasync: bool,
        reply: EmptyReply,
    );

    fn releasedir(&self, caller: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        reply.error(&unsupported());
    }

    fn statfs(&self, caller: &OpContext, ino: InodeId, reply: StatfsReply) {
        reply.error(&unsupported());
    }
}
