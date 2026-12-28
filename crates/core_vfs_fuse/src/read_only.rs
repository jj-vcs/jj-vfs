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

//! Serves a file system for reading only.
//!
//! * **Every change is refused** with `EROFS` before the file system hears of
//!   it, an open for writing included. The mount is read-only, too, so the
//!   kernel refuses most of them itself and `access` agrees.
//! * **The kernel caches nothing** by default ([`ReadOnly::new`]), whatever the
//!   file system or the session's timeouts allow: no entries, attributes,
//!   absent names, or pages across opens. So a change needs no invalidation to
//!   be seen by the next open.
//! * **Or it keeps every answer** ([`ReadOnly::unchanging`]), for a file system
//!   that shows the same as long as it is mounted. Nothing is ever invalidated
//!   then. An error is no answer: it is never kept, neither as an absent name
//!   nor as bytes, and the next program asks again.
//! * **Waits** take no session worker (see `pending`). Mount with
//!   [`SessionConfig::with_long_waits`], or the kernel holds requests back.
//! * **Every handle is released once**, also if the program was killed or the
//!   connection ended before the kernel heard of it (see `handles`).
//! * `flush`, `fsync` and `fsyncdir` succeed on purpose: nothing can be written
//!   through this mount, so there is nothing to sync.
//!
//! [`SessionConfig::with_long_waits`]: crate::SessionConfig::with_long_waits

use std::ffi::OsStr;
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::VfsCore;

use crate::error::without_enosys;
use crate::handles::Handles;
use crate::handles::Opened;
use crate::killed::is_killed;
use crate::operations::AttrChanges;
use crate::operations::Operations;
use crate::operations::Writer;
use crate::pending::Answer;
use crate::pending::Wait;
use crate::pending::WaitLimits;
use crate::pending::Waiters;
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

/// The most entries [`VfsCore`] lists at a time. A caller with room for more
/// asks again.
const LISTED: usize = 256;

/// One entry of a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub ino: InodeId,
    /// The offset that continues the listing after this entry.
    pub next_offset: u64,
    pub kind: FileType,
    pub name: OsString,
}

/// What a file system needs to be read. No transport's types appear here; the
/// trait gets a crate of its own once there is a second transport.
///
/// * **Calls must not block** on anything slower than a short lock: they run on
///   the threads that serve all requests. What has to wait goes into
///   [`Answer::Pending`], which must end by its own deadline (see [`Pending`]).
/// * **Callers:** every call has the credentials of the program and the origin
///   of the mount.
/// * **Releases:** each handle is released once for each time it was opened.
///   What the kernel did not release follows after [`Self::connection_ended`],
///   when no answer runs any more.
/// * **Handles** belong to one inode, and a caller must pass the two together
///   as it got them, as a mount does. An implementation may rely on that, as
///   the one for [`VfsCore`] does. One that checks refuses a wrong pair with
///   `EBADF`.
///
/// [`Pending`]: crate::Pending
pub trait ReadOperations: Send + Sync + 'static {
    fn lookup(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<LookupResult>;

    fn getattr(&self, op: &OpContext, ino: InodeId) -> Answer<AttrResult>;

    fn readlink(&self, op: &OpContext, ino: InodeId) -> Answer<OsString>;

    /// Opens a file. `flags` ask for reading only.
    fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<FileHandle>;

    /// The bytes from `offset` on, `size` of them, and fewer only at the end of
    /// the file.
    fn read(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> Answer<Vec<u8>>;

    fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()>;

    /// Opens a directory. If it has to wait, only running the answer may make
    /// the handle: one that never ran is not released.
    fn opendir(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle>;

    /// The entries after `offset`, which is 0 or the
    /// [`DirectoryEntry::next_offset`] of an earlier one. None means the end.
    /// It need not be all of them, and those that the caller cannot use now are
    /// asked for again.
    fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
    ) -> Answer<Vec<DirectoryEntry>>;

    fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()>;

    /// The connection has ended, so nobody can receive an answer any more. Must
    /// cancel every [`Pending`] that still runs, except those that say how to
    /// cancel them (see [`Pending::cancelled_by`]) and are cancelled already:
    /// the session waits for all of them after this. One that starts later must
    /// fail at once. Called once for each session, however it ends, and not at
    /// an unmount, after which programs that still use the mount are served.
    ///
    /// The threads that serve requests have ended by then. So this cannot
    /// cancel a call that blocks one of them.
    fn connection_ended(&self) {}

    /// See [`Operations::forgotten`].
    fn forgotten(&self, _ino: InodeId, _references: u64) {}

    /// Whether something may change the bytes and times of the file `ino` that
    /// neither comes here nor tells an [`Invalidator`]. The kernel keeps
    /// nothing of such a file then. Asked for each answer that has attributes,
    /// and for each open. When it begins to be so, the kernel must be told to
    /// forget the attributes.
    ///
    /// A file that was lent (see [`WriteOperations::lend`]) for reading and
    /// writing is one: a program can have mapped it and can store something
    /// long after its last handle is gone.
    ///
    /// [`Invalidator`]: crate::Invalidator
    /// [`WriteOperations::lend`]: crate::WriteOperations::lend
    fn changes_unseen(&self, _ino: InodeId) -> bool {
        false
    }
}

/// Always ready, so its backends must not wait.
///
/// The core finds a handle by its number alone and does not check the inode.
/// This passes the pair on as it came: a caller that mixes them up reaches the
/// wrong file, or closes its handle. A daemon whose callers may do that has to
/// check in its own [`ReadOperations`].
impl ReadOperations for VfsCore {
    fn lookup(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<LookupResult> {
        Answer::Ready(self.lookup(op, parent, name))
    }

    fn getattr(&self, op: &OpContext, ino: InodeId) -> Answer<AttrResult> {
        Answer::Ready(self.getattr(op, ino))
    }

    fn readlink(&self, op: &OpContext, ino: InodeId) -> Answer<OsString> {
        Answer::Ready(self.readlink(op, ino))
    }

    fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<FileHandle> {
        self.open(op, ino, flags).map(|opened| opened.fh)
    }

    fn read(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> Answer<Vec<u8>> {
        Answer::Ready(self.read(op, ino, fh, offset, size))
    }

    fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.release(op, ino, fh)
    }

    fn opendir(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        let opened = self.opendir(op, ino, flags);
        Answer::Ready(opened.map(|opened| opened.directory_handle))
    }

    fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
    ) -> Answer<Vec<DirectoryEntry>> {
        let mut entries = Vec::new();
        let listed = self.readdir(op, ino, fh, offset, &mut |ino, next_offset, kind, name| {
            if entries.len() == LISTED {
                return true;
            }
            entries.push(DirectoryEntry {
                ino,
                next_offset,
                kind,
                name: name.to_owned(),
            });
            false
        });
        Answer::Ready(listed.map(|()| entries))
    }

    fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.releasedir(op, ino, fh)
    }
}

/// [`Operations`] over [`ReadOperations`] (see the module docs).
///
/// For one session: its end releases every handle and stops the threads that
/// wait. A second mount fails with `EBUSY`, also one after a mount that failed
/// or ended. Make a new one for it.
pub struct ReadOnly<F> {
    /// An answer that waits has it, too.
    fs: Arc<F>,
    claimed: AtomicBool,
    /// Whether the kernel may keep what it got.
    keep: bool,
    handles: Arc<Handles>,
    short: Waiters,
    listing: Waiters,
    small_content: Waiters,
    large_content: Waiters,
}

impl<F: ReadOperations> ReadOnly<F> {
    /// The kernel asks every time.
    pub fn new(fs: F, limits: WaitLimits) -> Self {
        Self {
            fs: Arc::new(fs),
            claimed: AtomicBool::new(false),
            keep: false,
            handles: Arc::default(),
            short: Waiters::new(limits.short),
            listing: Waiters::new(limits.listing),
            small_content: Waiters::new(limits.small_content),
            large_content: Waiters::new(limits.large_content),
        }
    }

    /// The same for a file system that never changes while it is mounted: no
    /// name, no attribute, no byte. The kernel keeps what it got, for the
    /// timeouts of the session (see [`SessionConfig::unchanging`]) and pages
    /// for as long as it has room. The `can_cache` of an answer does not count,
    /// since it is about changes.
    ///
    /// Use both: with the timeouts of another configuration the kernel still
    /// asks for each name.
    ///
    /// [`SessionConfig::unchanging`]: crate::SessionConfig::unchanging
    pub fn unchanging(fs: F, limits: WaitLimits) -> Self {
        Self {
            keep: true,
            ..Self::new(fs, limits)
        }
    }

    /// Ends the waits of killed programs. The kernel lets such a program go
    /// only with its answer, and the end of the session waits for the program.
    /// So a daemon that is to end calls this from time to time after the
    /// unmount: once a second is often enough.
    ///
    /// * **Programs that live** are served as before, also those that are
    ///   stopped or under a debugger. One that the kernel lets wait for the
    ///   answer to a killed one, for a page or a name, asks itself then.
    /// * **Only what changes nothing** ends: a lookup, attributes, the target
    ///   of a symlink, a directory, bytes of a file. It must say how to cancel
    ///   it (see [`Pending::cancelled_by`]) or not have started. A change goes
    ///   on, and so does the open of a file, which may be one.
    /// * **Nothing stays behind** of an answer that was ended, neither a
    ///   reference to an inode nor a handle.
    /// * **On Linux.** Elsewhere, and for a program in another pid namespace,
    ///   nobody can tell, and nothing ends.
    ///
    /// Reads a small file of `/proc` for each program that waits.
    ///
    /// [`Pending::cancelled_by`]: crate::Pending::cancelled_by
    pub fn end_waits_of_killed_programs(&self) {
        for waiters in [
            &self.short,
            &self.listing,
            &self.small_content,
            &self.large_content,
        ] {
            waiters.end_waits(is_killed);
        }
    }

    /// What the kernel may keep.
    pub(crate) fn keep(&self) -> Keep<F> {
        Keep {
            fs: Arc::clone(&self.fs),
            keep: self.keep,
        }
    }

    pub(crate) fn fs(&self) -> &F {
        &self.fs
    }

    pub(crate) fn handles(&self) -> Arc<Handles> {
        Arc::clone(&self.handles)
    }

    pub(crate) fn opening(
        &self,
        caller: &OpContext,
        directory: bool,
        ino: InodeId,
        reply: OpenReply,
    ) -> Opening<F> {
        Opening {
            reply,
            keep: self.keep(),
            handles: Arc::clone(&self.handles),
            caller: *caller,
            directory,
            ino,
        }
    }

    /// Sends `answer`, from another thread if it has to wait.
    pub(crate) fn send<T: 'static, R: Send + 'static>(
        &self,
        answer: Answer<T>,
        reply: R,
        send: impl FnOnce(R, VfsResult<T>) + Send + 'static,
    ) {
        self.send_to(None, answer, reply, send);
    }

    /// The same for an answer that changes nothing, so its wait can end with
    /// the program that asked (see [`Self::end_waits_of_killed_programs`]).
    fn send_to<T: 'static, R: Send + 'static>(
        &self,
        asker: Option<u32>,
        answer: Answer<T>,
        reply: R,
        send: impl FnOnce(R, VfsResult<T>) + Send + 'static,
    ) {
        match answer {
            Answer::Ready(result) => send(reply, result),
            Answer::Pending(mut pending) => {
                let waiters = match pending.kind() {
                    Wait::Short => &self.short,
                    Wait::Listing => &self.listing,
                    Wait::SmallContent => &self.small_content,
                    Wait::LargeContent => &self.large_content,
                };
                let cancel = pending.take_cancel();
                waiters.submit_for(asker, move || send(reply, pending.run()), cancel);
            }
        }
    }
}

pub(crate) fn read_only() -> VfsError {
    VfsError::from_errno(libc::EROFS)
}

pub(crate) fn changes(flags: OpenFlags) -> bool {
    let flags = flags.bits();
    flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0
}

/// Totals for a file system that does not know its sizes. It reports 4 TiB, all
/// free, so that programs which look for room before they write do not refuse.
pub(crate) fn plenty_of_room() -> Statfs {
    const BLOCKS: u64 = 1 << 30;
    const FILES: u64 = 1 << 32;
    Statfs {
        blocks: BLOCKS,
        bfree: BLOCKS,
        bavail: BLOCKS,
        files: FILES,
        ffree: FILES,
        bsize: 4096,
        namelen: 255,
        frsize: 4096,
    }
}

pub(crate) fn send_empty(reply: EmptyReply, result: VfsResult<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(error) => reply.error(&error),
    }
}

/// What the kernel may keep of an answer.
pub(crate) struct Keep<F> {
    fs: Arc<F>,
    keep: bool,
}

impl<F: ReadOperations> Keep<F> {
    pub(crate) fn names(&self) -> bool {
        self.keep
    }

    /// The attributes and the pages of `ino`. To be asked once the answer is
    /// there: what begins later tells the kernel itself.
    pub(crate) fn content(&self, ino: InodeId) -> bool {
        self.keep && !self.fs.changes_unseen(ino)
    }

    pub(crate) fn entry(&self, entry: EntryResult) -> EntryResult {
        EntryResult {
            attr: entry.attr,
            can_cache_attr: self.content(entry.attr.ino),
            can_cache_name: self.names(),
        }
    }

    pub(crate) fn attr(&self, found: AttrResult) -> AttrResult {
        AttrResult {
            attr: found.attr,
            can_cache: self.content(found.attr.ino),
        }
    }
}

/// An open that has no answer yet.
pub(crate) struct Opening<F> {
    reply: OpenReply,
    /// Whether the kernel may keep the pages of a file after its last close.
    keep: Keep<F>,
    handles: Arc<Handles>,
    caller: OpContext,
    directory: bool,
    ino: InodeId,
}

impl<F: ReadOperations> Opening<F> {
    pub(crate) fn send(self, result: VfsResult<FileHandle>) {
        match without_enosys(result, libc::EIO) {
            Ok(fh) => {
                let opened = Opened {
                    directory: self.directory,
                    ino: self.ino,
                    fh,
                };
                self.handles.add(opened, self.caller);
                let keep = !self.directory && self.keep.content(self.ino);
                self.reply.opened(fh, keep);
            }
            Err(error) => self.reply.error(&error),
        }
    }
}

impl<F: ReadOperations> Operations for ReadOnly<F> {
    fn claim(&self) -> VfsResult<()> {
        if self.claimed.swap(true, Ordering::Relaxed) {
            return Err(VfsError::from_errno(libc::EBUSY));
        }
        Ok(())
    }

    fn read_only(&self) -> bool {
        true
    }

    fn connection_ended(&self) {
        // Closed first, or what is queued would start as soon as the running
        // answers are cancelled.
        Waiters::close_all([
            &self.short,
            &self.listing,
            &self.small_content,
            &self.large_content,
        ]);
        self.fs.connection_ended();
    }

    fn destroy(&self) {
        for (opened, caller) in self.handles.take() {
            let Opened { directory, ino, fh } = opened;
            // Each on its own: one that panics must not keep the others.
            let released = catch_unwind(AssertUnwindSafe(|| {
                if directory {
                    self.fs.releasedir(&caller, ino, fh)
                } else {
                    self.fs.release(&caller, ino, fh)
                }
            }));
            match released {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(?opened, %error, "cannot release a handle at the end");
                }
                Err(_) => tracing::error!(?opened, "a release at the end panicked"),
            }
        }
    }

    fn forgotten(&self, ino: InodeId, references: u64) {
        self.fs.forgotten(ino, references);
    }

    fn lookup(&self, caller: &OpContext, parent: InodeId, name: &OsStr, reply: EntryReply) {
        let answer = self.fs.lookup(caller, parent, name);
        let keep = self.keep();
        self.send_to(
            caller.user.pid,
            answer,
            reply,
            move |reply, result| match result {
                Ok(LookupResult::Found(entry)) => reply.entry(&keep.entry(entry)),
                Ok(LookupResult::NotFound { .. }) => reply.not_found(keep.names()),
                Err(error) => reply.error(&error),
            },
        );
    }

    fn getattr(&self, caller: &OpContext, ino: InodeId, _fh: Option<FileHandle>, reply: AttrReply) {
        let answer = self.fs.getattr(caller, ino);
        let keep = self.keep();
        self.send_to(
            caller.user.pid,
            answer,
            reply,
            move |reply, result| match result {
                Ok(found) => reply.attr(&keep.attr(found)),
                Err(error) => reply.error(&error),
            },
        );
    }

    fn readlink(&self, caller: &OpContext, ino: InodeId, reply: DataReply) {
        let answer = self.fs.readlink(caller, ino);
        self.send_to(
            caller.user.pid,
            answer,
            reply,
            |reply, result| match result {
                Ok(target) => reply.data(target.as_bytes()),
                Err(error) => reply.error(&error),
            },
        );
    }

    fn open(&self, caller: &OpContext, ino: InodeId, flags: OpenFlags, reply: OpenReply) {
        if changes(flags) {
            return reply.error(&read_only());
        }
        let opening = self.opening(caller, false, ino, reply);
        opening.send(self.fs.open(caller, ino, flags));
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
        let answer = self.fs.read(caller, ino, fh, offset, size);
        self.send_to(
            caller.user.pid,
            answer,
            reply,
            |reply, result| match result {
                Ok(data) => reply.data(&data),
                Err(error) => reply.error(&error),
            },
        );
    }

    fn release(&self, caller: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        self.handles.remove(Opened {
            directory: false,
            ino,
            fh,
        });
        send_empty(reply, self.fs.release(caller, ino, fh));
    }

    fn opendir(&self, caller: &OpContext, ino: InodeId, flags: OpenFlags, reply: OpenReply) {
        let opening = self.opening(caller, true, ino, reply);
        let answer = self.fs.opendir(caller, ino, flags);
        self.send_to(caller.user.pid, answer, opening, Opening::send);
    }

    fn readdir(
        &self,
        caller: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        reply: DirectoryReply,
    ) {
        let answer = self.fs.readdir(caller, ino, fh, offset);
        self.send_to(
            caller.user.pid,
            answer,
            reply,
            |mut reply, result| match result {
                Ok(entries) => {
                    for entry in entries {
                        if reply.add(entry.ino, entry.next_offset, entry.kind, &entry.name) {
                            break;
                        }
                    }
                    reply.ok();
                }
                Err(error) => reply.error(&error),
            },
        );
    }

    fn releasedir(&self, caller: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        self.handles.remove(Opened {
            directory: true,
            ino,
            fh,
        });
        send_empty(reply, self.fs.releasedir(caller, ino, fh));
    }

    fn flush(&self, _caller: &OpContext, _ino: InodeId, _fh: FileHandle, reply: EmptyReply) {
        reply.ok();
    }

    fn fsync(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _datasync: bool,
        reply: EmptyReply,
    ) {
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _datasync: bool,
        reply: EmptyReply,
    ) {
        reply.ok();
    }

    fn statfs(&self, _caller: &OpContext, _ino: InodeId, reply: StatfsReply) {
        reply.statfs(&plenty_of_room());
    }

    fn setattr(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: Option<FileHandle>,
        _changes: AttrChanges,
        reply: AttrReply,
    ) {
        reply.error(&read_only());
    }

    fn mknod(
        &self,
        _caller: &OpContext,
        _parent: InodeId,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _rdev: u32,
        reply: EntryReply,
    ) {
        reply.error(&read_only());
    }

    fn mkdir(
        &self,
        _caller: &OpContext,
        _parent: InodeId,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: EntryReply,
    ) {
        reply.error(&read_only());
    }

    fn symlink(
        &self,
        _caller: &OpContext,
        _parent: InodeId,
        _name: &OsStr,
        _target: &OsStr,
        reply: EntryReply,
    ) {
        reply.error(&read_only());
    }

    fn unlink(&self, _caller: &OpContext, _parent: InodeId, _name: &OsStr, reply: EmptyReply) {
        reply.error(&read_only());
    }

    fn rmdir(&self, _caller: &OpContext, _parent: InodeId, _name: &OsStr, reply: EmptyReply) {
        reply.error(&read_only());
    }

    fn rename(
        &self,
        _caller: &OpContext,
        _parent: InodeId,
        _name: &OsStr,
        _new_parent: InodeId,
        _new_name: &OsStr,
        _flags: RenameFlags,
        reply: EmptyReply,
    ) {
        reply.error(&read_only());
    }

    fn link(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _new_parent: InodeId,
        _new_name: &OsStr,
        reply: EntryReply,
    ) {
        reply.error(&read_only());
    }

    fn create(
        &self,
        _caller: &OpContext,
        _parent: InodeId,
        _name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: OpenFlags,
        reply: CreateReply,
    ) {
        reply.error(&read_only());
    }

    fn write(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _offset: u64,
        _data: &[u8],
        _writer: Writer,
        reply: WriteReply,
    ) {
        reply.error(&read_only());
    }

    fn fallocate(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _offset: u64,
        _length: u64,
        _mode: i32,
        reply: EmptyReply,
    ) {
        reply.error(&read_only());
    }
}

#[cfg(test)]
#[path = "tests/read_only_test.rs"]
mod read_only_test;
