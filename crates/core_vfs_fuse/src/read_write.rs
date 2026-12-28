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

//! Serves a file system for reading and writing.
//!
//! * **Reads** are those of [`ReadOnly`], with its waits and handles.
//! * **The kernel caches nothing** by default ([`ReadWrite::new`]) that the
//!   next open shows. A descriptor that stays open keeps the pages it has read,
//!   so a change that the kernel did not make needs an invalidation of the
//!   inode to be seen there. **Or it keeps every answer**
//!   ([`ReadWrite::invalidated`]), but never an error, and the file system says
//!   what else changed.
//! * **What is not implemented is refused** with `EROFS`, one operation at a
//!   time, and never half done. The mount itself is writable, so `access` does
//!   not tell.
//! * **No change is lost in silence.** [`WriteOperations::flush`],
//!   [`WriteOperations::fsync`] and [`WriteOperations::fsyncdir`] have no
//!   default: a success from here would promise what the file system never
//!   heard of.
//! * **An `ENOSYS` for an `open`, a sync or a change never reaches the
//!   kernel**, which would not send that operation again. The program gets
//!   `EIO` for an `open` or a sync, and `EOPNOTSUPP` for a change. One for any
//!   other request is passed on.
//! * **A change without an answer is open.** If the connection ends first, the
//!   program gets an error, whether the change was made or not. One that had
//!   not started is never made.
//! * **Order** is up to the file system: requests run on several threads, and
//!   nothing here holds one back for another. The kernel sends most changes of
//!   one file one after the other, but not all: pages of a shared mapping are
//!   written whenever it likes, and so is an `fsync` sent.
//! * **Handles** are released once each, those of `create` too (see `handles`).
//! * **Files can be lent to the kernel** ([`WriteOperations::lend`]), which
//!   then reads and writes them itself. This gives back what the file system
//!   has made for an open that fails after it.

use std::ffi::OsStr;
use std::fs::File;

use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenAccessMode;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;

use crate::error::without_enosys;
use crate::handles::Opened;
use crate::operations::AttrChanges;
use crate::operations::Operations;
use crate::operations::Writer;
use crate::passthrough::BackingFiles;
use crate::pending::Answer;
use crate::pending::WaitLimits;
use crate::read_only::ReadOnly;
use crate::read_only::ReadOperations;
use crate::read_only::changes;
use crate::read_only::plenty_of_room;
use crate::read_only::read_only;
use crate::read_only::send_empty;
use crate::reply::AttrReply;
use crate::reply::CreateReply;
use crate::reply::DataReply;
use crate::reply::DirectoryReply;
use crate::reply::EmptyReply;
use crate::reply::EntryReply;
use crate::reply::OpenReply;
use crate::reply::Statfs;
use crate::reply::StatfsReply;
use crate::reply::WriteReply;

/// A file that was made and opened in one step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Created {
    pub entry: EntryResult,
    pub fh: FileHandle,
}

/// What a file system needs to be written, on top of [`ReadOperations`], whose
/// rules hold here, too. No transport's types appear here either.
///
/// * **The default of a change is a refusal** with `EROFS`, so a file system
///   can learn one after the other.
/// * **`mode`** holds the file type and the permissions, setuid, setgid and
///   sticky included. The kernel has taken the bits of `umask` off it already,
///   and taking them off again changes nothing.
/// * **Data and names are borrowed.** An answer that waits needs a copy.
/// * **Handles** that an answer makes are made by running it: one that never
///   ran is not released.
/// * **The end of the connection** drops an answer that has not started, and
///   cancels one that runs (see [`Pending::cancelled_by`]). It says nothing
///   about the changes that were answered. To keep them is up to the file
///   system, which may go on after it: with its own work, which no cancel here
///   touches, and for other transports.
///
/// [`Pending::cancelled_by`]: crate::Pending::cancelled_by
#[expect(unused_variables)]
pub trait WriteOperations: ReadOperations {
    /// Every open of a file. The default leaves one that only reads to
    /// [`ReadOperations::open`].
    fn open_with(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        if changes(flags) {
            return refused();
        }
        Answer::Ready(self.open(op, ino, flags))
    }

    /// Makes the file `name` and opens it with `flags`. Either both happen or
    /// nothing does.
    fn create(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: OpenFlags,
    ) -> Answer<Created> {
        refused()
    }

    /// Answers with the number of bytes that were taken. For a program with
    /// `O_APPEND` the kernel guesses `offset` from the size it knows, so the
    /// end is for the file system to find.
    fn write(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        writer: Writer,
    ) -> Answer<u32> {
        refused()
    }

    /// Makes all `changes` or none.
    fn setattr(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: Option<FileHandle>,
        changes: AttrChanges,
    ) -> Answer<AttrResult> {
        refused()
    }

    fn fallocate(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> Answer<()> {
        refused()
    }

    fn mknod(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
    ) -> Answer<EntryResult> {
        refused()
    }

    fn mkdir(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
    ) -> Answer<EntryResult> {
        refused()
    }

    fn symlink(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        target: &OsStr,
    ) -> Answer<EntryResult> {
        refused()
    }

    fn unlink(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<()> {
        refused()
    }

    fn rmdir(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<()> {
        refused()
    }

    fn rename(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        new_parent: InodeId,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> Answer<()> {
        refused()
    }

    fn link(
        &self,
        op: &OpContext,
        ino: InodeId,
        new_parent: InodeId,
        new_name: &OsStr,
    ) -> Answer<EntryResult> {
        refused()
    }

    /// A descriptor was closed; others may share the handle. An error is what
    /// `close` returns, the last chance to tell of a write that failed: nobody
    /// sees one of [`ReadOperations::release`].
    fn flush(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> Answer<()>;

    /// Success means that every write answered before survives a power cut.
    fn fsync(&self, op: &OpContext, ino: InodeId, fh: FileHandle, datasync: bool) -> Answer<()>;

    /// The same for the names in a directory.
    fn fsyncdir(&self, op: &OpContext, ino: InodeId, fh: FileHandle, datasync: bool) -> Answer<()>;

    /// Whether [`Self::lend`] ever lends a file. Asked at the mount: only then
    /// the kernel is asked for passthrough, for which it counts the mount as
    /// one level of stacked file systems, and there is no writeback cache.
    fn lends_files(&self) -> bool {
        false
    }

    /// A file that has the bytes of `ino`, for an open or create that was just
    /// answered. Reads and writes of that handle do not come here then. The
    /// rules are those of [`BackingFiles`], but for a refused open: that is
    /// released, and forgotten if it made the file, as if the kernel had done
    /// it. With `None`, too, the handle uses the file that other handles of
    /// `ino` use: see [`BackingFiles::offer`].
    ///
    /// [`BackingFiles`]: crate::BackingFiles
    fn lend(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Option<File> {
        None
    }

    /// See [`BackingFiles::unused`]: it must not wait for an open.
    ///
    /// [`BackingFiles::unused`]: crate::BackingFiles::unused
    fn loan_unused(&self, op: &OpContext, ino: InodeId) {}

    /// The default knows no sizes, and reports plenty of room.
    fn statfs(&self, op: &OpContext, ino: InodeId) -> Answer<Statfs> {
        Answer::Ready(Ok(plenty_of_room()))
    }
}

fn refused<T>() -> Answer<T> {
    Answer::Ready(Err(read_only()))
}

/// [`Operations`] over [`WriteOperations`] (see the module docs).
///
/// For one session, like [`ReadOnly`]: a second mount fails with `EBUSY`.
pub struct ReadWrite<F> {
    reads: ReadOnly<F>,
}

impl<F: WriteOperations> ReadWrite<F> {
    /// The kernel asks every time.
    pub fn new(fs: F, limits: WaitLimits) -> Self {
        Self {
            reads: ReadOnly::new(fs, limits),
        }
    }

    /// See [`ReadOnly::end_waits_of_killed_programs`]. A change of a
    /// killed program goes on, also while it waits.
    pub fn end_waits_of_killed_programs(&self) {
        self.reads.end_waits_of_killed_programs();
    }

    /// The same for a file system that tells an [`Invalidator`] of each change
    /// that the kernel did not ask for. The kernel keeps what it got, for the
    /// timeouts of the session (see [`SessionConfig::invalidated`]) and pages
    /// for as long as it has room. The `can_cache` of an answer does not count.
    ///
    /// [`Invalidator`]: crate::Invalidator
    /// [`SessionConfig::invalidated`]: crate::SessionConfig::invalidated
    pub fn invalidated(fs: F, limits: WaitLimits) -> Self {
        Self {
            reads: ReadOnly::unchanging(fs, limits),
        }
    }

    fn fs(&self) -> &F {
        self.reads.fs()
    }

    fn send_entry(&self, answer: Answer<EntryResult>, reply: EntryReply) {
        let keep = self.reads.keep();
        self.send(answer, reply, move |reply, result| match result {
            Ok(made) => reply.entry(&keep.entry(made)),
            Err(error) => reply.error(&error),
        });
    }

    /// Sends `answer`, but no `ENOSYS`, which the kernel would remember (see
    /// [`without_enosys`]). For `create` it would go on with a `mknod`, and
    /// `link` would fail from then on.
    fn send<T: 'static, R: Send + 'static>(
        &self,
        answer: Answer<T>,
        reply: R,
        send: impl FnOnce(R, VfsResult<T>) + Send + 'static,
    ) {
        self.reads.send(answer, reply, |reply, result| {
            send(reply, without_enosys(result, libc::EOPNOTSUPP));
        });
    }

    /// The same where an `ENOSYS` would even be a success for the program.
    fn send_synced(&self, answer: Answer<()>, reply: EmptyReply) {
        self.reads.send(answer, reply, |reply, result| {
            send_empty(reply, without_enosys(result, libc::EIO));
        });
    }

    fn send_done(&self, answer: Answer<()>, reply: EmptyReply) {
        self.send(answer, reply, send_empty);
    }
}

impl<F: WriteOperations> BackingFiles for ReadWrite<F> {
    fn offer(&self, caller: &OpContext, ino: InodeId, flags: OpenFlags) -> Option<File> {
        self.fs().lend(caller, ino, flags)
    }

    fn unused(&self, caller: &OpContext, ino: InodeId) {
        self.fs().loan_unused(caller, ino);
    }

    fn refused(&self, caller: &OpContext, ino: InodeId, fh: FileHandle, created: bool) {
        self.reads.handles().remove(Opened {
            directory: false,
            ino,
            fh,
        });
        if let Err(error) = self.fs().release(caller, ino, fh) {
            tracing::warn!(%ino, %error, "cannot release the handle of a refused open");
        }
        if created {
            self.fs().forgotten(ino, 1);
        }
    }
}

impl<F: WriteOperations> Operations for ReadWrite<F> {
    fn claim(&self) -> VfsResult<()> {
        self.reads.claim()
    }

    fn backing_files(&self) -> Option<&dyn BackingFiles> {
        self.fs().lends_files().then_some(self)
    }

    fn connection_ended(&self) {
        self.reads.connection_ended();
    }

    fn destroy(&self) {
        self.reads.destroy();
    }

    fn forgotten(&self, ino: InodeId, references: u64) {
        self.reads.forgotten(ino, references);
    }

    fn lookup(&self, caller: &OpContext, parent: InodeId, name: &OsStr, reply: EntryReply) {
        self.reads.lookup(caller, parent, name, reply);
    }

    fn getattr(&self, caller: &OpContext, ino: InodeId, fh: Option<FileHandle>, reply: AttrReply) {
        self.reads.getattr(caller, ino, fh, reply);
    }

    fn readlink(&self, caller: &OpContext, ino: InodeId, reply: DataReply) {
        self.reads.readlink(caller, ino, reply);
    }

    fn open(&self, caller: &OpContext, ino: InodeId, flags: OpenFlags, reply: OpenReply) {
        let opening = self.reads.opening(caller, false, ino, reply);
        let answer = self.fs().open_with(caller, ino, flags);
        self.reads
            .send(answer, opening, |opening, result| opening.send(result));
    }

    fn read(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
        reply: DataReply,
    ) {
        self.reads.read(caller, ino, fh, offset, size, reply);
    }

    fn release(&self, caller: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        self.reads.release(caller, ino, fh, reply);
    }

    fn opendir(&self, caller: &OpContext, ino: InodeId, flags: OpenFlags, reply: OpenReply) {
        self.reads.opendir(caller, ino, flags, reply);
    }

    fn readdir(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        reply: DirectoryReply,
    ) {
        self.reads.readdir(caller, ino, fh, offset, reply);
    }

    fn releasedir(&self, caller: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        self.reads.releasedir(caller, ino, fh, reply);
    }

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
        let answer = self.fs().create(caller, parent, name, mode, umask, flags);
        let (handles, caller) = (self.reads.handles(), *caller);
        let keep = self.reads.keep();
        // The file is lent with the answer, and what a program may map then has
        // attributes that nothing keeps up to date.
        let may_map = self.fs().lends_files() && flags.access_mode() == OpenAccessMode::ReadWrite;
        self.send(answer, reply, move |reply, result| match result {
            Ok(Created { entry, fh }) => {
                let opened = Opened {
                    directory: false,
                    ino: entry.attr.ino,
                    fh,
                };
                handles.add(opened, caller);
                let mut entry = keep.entry(entry);
                let keep_pages = entry.can_cache_attr;
                entry.can_cache_attr &= !may_map;
                reply.created(&entry, fh, keep_pages);
            }
            Err(error) => reply.error(&error),
        });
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
        let answer = self.fs().write(caller, ino, fh, offset, data, writer);
        self.send(answer, reply, |reply, result| match result {
            Ok(written) => reply.written(written),
            Err(error) => reply.error(&error),
        });
    }

    fn setattr(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: Option<FileHandle>,
        changes: AttrChanges,
        reply: AttrReply,
    ) {
        let answer = self.fs().setattr(caller, ino, fh, changes);
        let keep = self.reads.keep();
        self.send(answer, reply, move |reply, result| match result {
            Ok(changed) => reply.attr(&keep.attr(changed)),
            Err(error) => reply.error(&error),
        });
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
        let answer = self.fs().fallocate(caller, ino, fh, offset, length, mode);
        self.send_done(answer, reply);
    }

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
        let answer = self.fs().mknod(caller, parent, name, mode, umask, rdev);
        self.send_entry(answer, reply);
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
        self.send_entry(self.fs().mkdir(caller, parent, name, mode, umask), reply);
    }

    fn symlink(
        &self,
        caller: &OpContext,
        parent: InodeId,
        name: &OsStr,
        target: &OsStr,
        reply: EntryReply,
    ) {
        self.send_entry(self.fs().symlink(caller, parent, name, target), reply);
    }

    fn unlink(&self, caller: &OpContext, parent: InodeId, name: &OsStr, reply: EmptyReply) {
        self.send_done(self.fs().unlink(caller, parent, name), reply);
    }

    fn rmdir(&self, caller: &OpContext, parent: InodeId, name: &OsStr, reply: EmptyReply) {
        self.send_done(self.fs().rmdir(caller, parent, name), reply);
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
        let answer = self
            .fs()
            .rename(caller, parent, name, new_parent, new_name, flags);
        self.send_done(answer, reply);
    }

    fn link(
        &self,
        caller: &OpContext,
        ino: InodeId,
        new_parent: InodeId,
        new_name: &OsStr,
        reply: EntryReply,
    ) {
        self.send_entry(self.fs().link(caller, ino, new_parent, new_name), reply);
    }

    fn flush(&self, caller: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        self.send_synced(self.fs().flush(caller, ino, fh), reply);
    }

    fn fsync(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        datasync: bool,
        reply: EmptyReply,
    ) {
        self.send_synced(self.fs().fsync(caller, ino, fh, datasync), reply);
    }

    fn fsyncdir(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        datasync: bool,
        reply: EmptyReply,
    ) {
        self.send_synced(self.fs().fsyncdir(caller, ino, fh, datasync), reply);
    }

    fn statfs(&self, caller: &OpContext, ino: InodeId, reply: StatfsReply) {
        let answer = self.fs().statfs(caller, ino);
        self.send(answer, reply, |reply, result| match result {
            Ok(totals) => reply.statfs(&totals),
            Err(error) => reply.error(&error),
        });
    }
}
