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

//! The way into a workspace for every transport.
//!
//! * **Finished or pending.** An operation answers with a [`Reply`]. It is
//!   [`Reply::Ready`] when everything it needs is here. Otherwise it is a
//!   [`Pending`], which the transport runs where a wait does no harm.
//! * **Under the guard.** Every call of the core holds the workspace's guard
//!   (see [`super::guard`]), so what takes several steps can shut out all
//!   others. Nothing else gets at the core. A request holds it for one call,
//!   and never while it waits for jj-daemon or writes a time.
//! * **How an operation runs.** It calls the core. A backend that lacks
//!   something fails at once and says what (see [`super`]). That is fetched
//!   with no lock held and kept in the state of the node, if the node still has
//!   the content it was fetched for. Then the operation calls the core again,
//!   at most [`TRIES`] times.
//! * **Nothing is left behind.** A [`Pending`] that is dropped has fetched and
//!   changed nothing. The operations that can be pending change nothing that
//!   shows, or fail before they change anything if something is missing. So
//!   calling one again is safe.
//! * **Changes** of a file hold the guard with others: the lock of its inode
//!   orders them. What the first one keeps of the content is fetched like a
//!   read, but whole (see [`super::change`]).
//! * **Handles** of files belong to one inode. The core looks at the number of
//!   a handle alone, so a pair that does not belong together is refused here,
//!   with `EBADF`. All directories have one constant handle, and a request with
//!   it needs no `opendir` before.
//! * **Times.** What `lookup` and `getattr` show is stored before they answer,
//!   outside every lock here, so that a restart shows it again (see
//!   [`crate::clean_times`]).
//! * **Waits.** Only one request at a time fetches the content of a file, or
//!   the tree of a directory. The others wait and then use what it brought, or
//!   fail as it did. Besides, only a few contents are downloaded at a time, and
//!   the next ones wait for their turn (see [`super::turns`]). Large files and
//!   small ones have turns of their own. So a stuck large file delays no size,
//!   target, tree or small file. But see [`PendingKind`] for content that is
//!   replaced.
//! * **When jj-daemon stands still,** a failed call ends the operation, so it
//!   tries again only after an answer. A size, a target or a tree fails after
//!   one call deadline (10 s). A read fails after two, one for its turn and one
//!   for its download, however many others wait. A few reads of huge files need
//!   a third, and a file of unknown size one more, for the size. This counts
//!   from the start of the pending answer. A transport with fewer threads than
//!   waiting programs starts the last ones later.
//! * **When jj-daemon is slow,** a read waits for the downloads before it. Each
//!   ends by its [`crate::cas_grpc::fetch_deadline`]. So the file number `n` in
//!   the queue of its kind has its turn after at most `n / 8 + 1` of those. A
//!   huge file waits for `n / 6 + 1` other huge ones before it joins the queue
//!   of the large ones. Reads of one file come one after the other, and without
//!   a descriptor each window is a download of its own.
//! * **Three things end a wait early.** [`Pending::canceller`] ends one answer:
//!   the session that asked is over. A replacement of the content ends its
//!   fetches, and the operation goes on with the new content.
//!   [`Workspace::cancel_pending`] ends all, at the end of the process. A
//!   cancelled fetch leaves no failure standing and keeps nothing, and the next
//!   request that waited for it fetches again.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::future::Future;
use std::io;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::OpendirResult;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenAccessMode;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::types::TimeOrNow;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::OpenOutcome;
use core_vfs::core_vfs::vfs_core::VfsCore;
use core_vfs_reimpl::types::INodeNo;
use tokio_util::sync::CancellationToken;

use super::Missing;
use super::NotLocal;
use super::S_IFREG;
use super::answers::Answers;
use super::change::ChangeFetch;
use super::change::Prepared;
use super::directory::DIRECTORY_HANDLE;
use super::directory::DirectoryState;
use super::file::AT_THE_END;
use super::file::Came;
use super::file::ChangePlan;
use super::file::ContentFetch;
use super::file::FileState;
use super::file::Piece;
use super::file::ReadPlan;
use super::file::take_written_to;
use super::guard::Guard;
use super::guard::WorkspaceGuard;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::names::NAME_MAX;
use super::order::Held as HeldLock;
use super::retire::Search;
use super::retire::Uses;
use super::snapshot::LostTrees;
use super::symlink::SymlinkState;
use super::turns::ContentTurns;
use crate::cas::CasClient;
use crate::cas::WorkspaceRef;
use crate::content::HoldSlots;

#[cfg(test)]
mod tests;

/// How often an operation fetches before it gives up. It needs one fetch for
/// each thing that is missing, and one more each time the content is replaced
/// under it.
const TRIES: usize = 4;

/// How many large files (see [`PendingKind`]) are downloaded at a time, for a
/// descriptor or for ranges. The downloads share the link, and each has to end
/// by its [`crate::cas_grpc::fetch_deadline`]. Eight files of 1 MiB do on a
/// link of 64 KiB/s, eight of any size on one of 512 KiB/s.
pub(super) const LARGE_READS: usize = 8;

/// A file with more bytes than this is huge.
pub(super) const HUGE_MIN_BYTES: u64 = 16 << 20;

/// How many of the large files may be huge. A huge one can take minutes or
/// hours, and the others need turns meanwhile.
pub(super) const HUGE_READS: usize = 6;

/// The same for the smaller files: eight of 512 KiB do on a link of a little
/// more than 32 KiB/s. They have turns of their own, so that no large file
/// holds them up.
pub(super) const SMALL_READS: usize = 8;

/// Where the objects of the workspace come from.
pub struct ObjectSource {
    pub(super) cas: Arc<dyn CasClient>,
    pub(super) workspace: WorkspaceRef,
    /// For the descriptors of large files.
    pub(super) slots: Arc<HoldSlots>,
    pub(super) runtime: tokio::runtime::Handle,
    /// A read takes one before it downloads anything.
    pub(super) turns: ContentTurns,
    /// Fires once nobody can receive an answer any more.
    cancelled: CancellationToken,
}

/// The [`ObjectSource`] for one request.
pub(super) struct RequestSource<'a> {
    source: &'a ObjectSource,
    /// Fires once nobody waits for this answer any more.
    cancelled: &'a CancellationToken,
}

impl Deref for RequestSource<'_> {
    type Target = ObjectSource;

    fn deref(&self) -> &ObjectSource {
        self.source
    }
}

impl ObjectSource {
    pub fn new(
        cas: Arc<dyn CasClient>,
        workspace: WorkspaceRef,
        slots: Arc<HoldSlots>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            cas,
            workspace,
            slots,
            runtime,
            turns: ContentTurns::new(),
            cancelled: CancellationToken::new(),
        }
    }

    /// For the fetches of one request, which `cancelled` ends.
    pub(super) fn for_request<'a>(&'a self, cancelled: &'a CancellationToken) -> RequestSource<'a> {
        RequestSource {
            source: self,
            cancelled,
        }
    }
}

impl RequestSource<'_> {
    /// Waits for `fetch`, called with no lock held. Every call to jj-daemon has
    /// its deadline in the [`CasClient`]. There is no limit here: each fetch
    /// blocks the thread of its caller, and what it brings is small. Content
    /// takes a turn besides.
    ///
    /// `None` once `replaced` fires: the node has other content now. The caller
    /// looks again.
    ///
    /// A cancel, too, drops the fetch where it waits. So a fetch changes no
    /// state itself: its caller does, with what it returns. The error says that
    /// it was cancelled, and nothing else, so the caller must pass it on, also
    /// if another request has brought meanwhile what this one was for.
    pub(super) fn fetch<T>(
        &self,
        replaced: &CancellationToken,
        fetch: impl Future<Output = T>,
    ) -> VfsResult<Option<T>> {
        self.wait(replaced.run_until_cancelled(fetch))
    }

    /// The same for what no replacement ends.
    pub(super) fn wait<T>(&self, wait: impl Future<Output = T>) -> VfsResult<T> {
        HeldLock::check_none();
        self.runtime.block_on(async {
            tokio::select! {
                biased;
                () = self.source.cancelled.cancelled() => Err(cancelled()),
                () = self.cancelled.cancelled() => Err(cancelled()),
                done = wait => Ok(done),
            }
        })
    }

    fn check(&self) -> VfsResult<()> {
        if self.source.cancelled.is_cancelled() || self.cancelled.is_cancelled() {
            return Err(cancelled());
        }
        Ok(())
    }

    /// Waits until no other request holds `fetching`, called with no lock held.
    /// Who holds it fetches; dropping the guard lets the next one go on, after
    /// a panic or a cancel too. No token of the content is needed: a
    /// replacement ends the fetch that this waits for.
    pub(super) fn alone<'a>(
        &self,
        fetching: &'a tokio::sync::Mutex<()>,
    ) -> VfsResult<tokio::sync::MutexGuard<'a, ()>> {
        self.wait(fetching.lock())
    }
}

/// The answer of an operation.
#[must_use]
pub enum Reply<T> {
    Ready(VfsResult<T>),
    /// jj-daemon has to be asked first, or the disk.
    Pending(Pending<T>),
}

/// The rest of an operation that has to wait for jj-daemon, or for the disk in
/// an fsync, which a cancel only ends before it starts. Dropping it gives
/// the operation up.
#[must_use = "the operation is given up unless it runs"]
pub struct Pending<T> {
    kind: PendingKind,
    run: Box<dyn FnOnce() -> VfsResult<T> + Send>,
    /// Fires once nobody waits for it any more.
    cancelled: CancellationToken,
}

/// What a [`Pending`] may wait for, all the way to its answer, as long as the
/// content of the file stays. If other content replaces it while the answer
/// runs, it waits for that too, whatever its size: an answer for a small file
/// can then take as long as one for a large file.
///
/// A transport needs threads of its own for each kind. With shared ones, stuck
/// reads of large files would keep them all, and nothing else would go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingKind {
    /// A size or a symlink target: one call, with one call deadline (10 s).
    Short,
    /// The tree of a directory, for a listing or a name in it. It takes a call
    /// for each page, and an hour at the most. If a size or a target is missing
    /// besides, that comes after it. So do the rule files and trees that say
    /// whether a new name is ignored.
    Listing,
    /// The content of a file up to 512 KiB, which can take minutes. An fsync
    /// counts as one, too.
    SmallContent,
    /// The content of a larger file, which can take hours. Also of a file whose
    /// size is not known yet; a lookup or a `getattr` finds it out.
    LargeContent,
}

impl<T> Reply<T> {
    /// The answer, after as long as it takes (see [`Pending::run`]).
    pub(super) fn wait(self) -> VfsResult<T> {
        match self {
            Self::Ready(result) => result,
            Self::Pending(pending) => pending.run(),
        }
    }
}

impl<T> Pending<T> {
    pub fn kind(&self) -> PendingKind {
        self.kind
    }

    /// Ends this answer, and no other, with the kind `Cancelled`: where it
    /// waits, or at once if it runs later.
    pub fn canceller(&self) -> impl FnOnce() + Send + 'static {
        let cancelled = self.cancelled.clone();
        move || cancelled.cancel()
    }

    /// Fetches what is missing and answers. Blocks for as long as jj-daemon
    /// takes, or until a cancel, so it must not run in async code nor under a
    /// lock.
    pub fn run(self) -> VfsResult<T> {
        (self.run)()
    }
}

/// One entry of a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub ino: InodeId,
    /// A `readdir` from here goes on with the next entry.
    pub offset: u64,
    pub kind: FileType,
    pub name: OsString,
}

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

/// Where in the file one write ended, or began if it was refused; `None` if it
/// was refused before that. An append may be elsewhere than the kernel thinks.
#[derive(Clone, Default)]
pub struct WrittenTo(Arc<Mutex<Option<u64>>>);

impl WrittenTo {
    pub fn get(&self) -> Option<u64> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set(&self, place: Option<u64>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = place;
    }
}

/// A workspace that is served through one core.
pub struct Workspace {
    pub(super) guard: WorkspaceGuard,
    core: GuardedCore,
    pub(super) states: Arc<InodeStates>,
    pub(super) uses: Arc<Uses>,
    pub(super) source: ObjectSource,
    /// Whether programs may change nothing: see [`Self::set_read_only`]. Read
    /// with the guard, and written with it held alone.
    is_read_only: AtomicBool,
    /// The same, for [`Self::refuse_changes_for_good`].
    is_stopped: AtomicBool,
    /// The inode of each open file handle.
    handles: Mutex<HashMap<FileHandle, InodeId>>,
    /// Those of them that read and write. Only through such a one can a program
    /// change a mapping of the file, and it stays open for as long as that.
    mappable: Mutex<HashMap<FileHandle, InodeId>>,
    /// The files that a checkout watches, and whether a write to them failed.
    pub(super) watched: Mutex<HashMap<InodeId, bool>>,
    /// What the last look at the directories with something left has found.
    pub(super) known_lost: Mutex<LostTrees>,
    /// Between a backend that lacks something and the look for its node.
    #[cfg(test)]
    pub(super) seam: super::test_support::Seam,
    /// How long each turn of [`super::retire`] held the guard.
    #[cfg(test)]
    pub(super) turns: Mutex<Vec<std::time::Duration>>,
}

/// Held during a change. If that panics, it was the last one.
struct EndsChanges<'a>(&'a InodeStates);

impl Drop for EndsChanges<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.end_changes();
        }
    }
}

/// The core, for those who hold the guard.
struct GuardedCore(VfsCore);

impl GuardedCore {
    fn under(&self, _guard: &impl Guard) -> &VfsCore {
        &self.0
    }
}

/// Something to fetch, and the state that keeps it.
enum Fetch {
    Size(Arc<FileState>),
    Target(Arc<SymlinkState>),
    Content(Arc<FileState>, ContentFetch),
    Change(Arc<FileState>, ChangeFetch),
    Listing(InodeId, Arc<DirectoryState>),
    Answers(
        InodeId,
        Arc<DirectoryState>,
        OsString,
        (bool, Option<INodeNo>, Option<INodeNo>),
    ),
}

/// What an operation has fetched and the core has not used yet.
#[derive(Default)]
struct Held {
    _pieces: Vec<Arc<Piece>>,
    _prepared: Option<Arc<Prepared>>,
    answers: Option<Arc<Answers>>,
}

impl Held {
    fn pieces(pieces: Vec<Arc<Piece>>) -> Self {
        Self {
            _pieces: pieces,
            ..Default::default()
        }
    }

    /// The answers stay: the first change of a file can need both.
    fn prepared(self, prepared: Option<Arc<Prepared>>) -> Self {
        Self {
            _prepared: prepared,
            answers: self.answers,
            ..Default::default()
        }
    }

    fn answers(answers: Arc<Answers>) -> Self {
        Self {
            answers: Some(answers),
            ..Default::default()
        }
    }
}

enum Step<T> {
    Done(VfsResult<T>),
    Fetch(Fetch),
}

impl Workspace {
    /// `states` must be of the inode store of `core`.
    pub fn new(core: VfsCore, states: Arc<InodeStates>, source: ObjectSource) -> Arc<Self> {
        Arc::new(Self {
            guard: WorkspaceGuard::default(),
            core: GuardedCore(core),
            states,
            is_read_only: AtomicBool::new(false),
            is_stopped: AtomicBool::new(false),
            uses: Arc::default(),
            source,
            handles: Mutex::default(),
            mappable: Mutex::default(),
            watched: Mutex::default(),
            known_lost: Mutex::default(),
            #[cfg(test)]
            seam: Default::default(),
            #[cfg(test)]
            turns: Mutex::default(),
        })
    }

    /// Every answer with an entry gives one reference to its inode, which stays
    /// in memory until all are taken back with [`Self::forgotten`].
    pub fn lookup(
        self: &Arc<Self>,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
    ) -> Reply<LookupResult> {
        if name.len() > NAME_MAX {
            return Reply::Ready(Err(VfsError::from_errno(libc::ENAMETOOLONG)));
        }
        let (op, name) = (*op, OsString::from(name));
        let search = Search::new(self);
        self.serve(move |workspace| {
            let found = workspace.shared(|core| {
                let found = core.lookup(&op, parent, &name);
                search.note(parent, &found);
                found
            })?;
            if let LookupResult::Found(entry) = &found {
                let recorded = workspace.states.record_time(entry.attr.ino);
                recorded.inspect_err(|_| search.withdraw(entry.attr.ino))?;
            }
            Ok(found)
        })
    }

    pub fn getattr(self: &Arc<Self>, op: &OpContext, ino: InodeId) -> Reply<AttrResult> {
        let op = *op;
        self.serve(move |workspace| {
            let attr = workspace.shared(|core| core.getattr(&op, ino))?;
            workspace.states.record_time(ino)?;
            Ok(attr)
        })
    }

    pub fn readlink(self: &Arc<Self>, op: &OpContext, ino: InodeId) -> Reply<OsString> {
        let op = *op;
        self.serve(move |workspace| workspace.shared(|core| core.readlink(&op, ino)))
    }

    /// With `O_TRUNC` it makes the file empty first, which needs no jj-daemon.
    ///
    /// While the workspace is read-only, a file that the kernel has (see
    /// [`Self::lend`]) opens for reading alone: the kernel would serve the new
    /// handle, too, so its writes could not be refused here. Any other file
    /// opens for writing, and each write is refused.
    pub fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<OpenOutcome> {
        if flags.contains(libc::O_TRUNC) {
            let empty = Some(0);
            self.change(|core| {
                core.setattr(op, ino, None, None, None, empty, None, None, None, None)
            })?;
        }
        self.shared(|core| {
            if flags.access_mode() != OpenAccessMode::ReadOnly
                && let Some(file) = self.states.file(ino)
                && file.is_lent()?
            {
                self.check_writable()?;
            }
            self.open_in(core, op, ino, flags)
        })
    }

    /// Opens a file that is as `flags` want it already.
    fn open_in(
        &self,
        core: &VfsCore,
        op: &OpContext,
        ino: InodeId,
        flags: OpenFlags,
    ) -> VfsResult<OpenOutcome> {
        let done = libc::O_TRUNC | libc::O_CREAT | libc::O_EXCL;
        let opened = core.open(op, ino, OpenFlags::new(flags.bits() & !done))?;
        if flags.bits() & libc::O_ACCMODE == libc::O_RDWR {
            self.mappable().insert(opened.fh, ino);
        }
        self.handles().insert(opened.fh, ino);
        Ok(opened)
    }

    /// Makes the empty file `name` in `parent` and opens it with `flags`. If
    /// the name is there already, it opens that file, or fails with `EEXIST`
    /// for `O_EXCL`. The kernel asks for this only if it found no such name.
    pub fn create(
        self: &Arc<Self>,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        flags: OpenFlags,
    ) -> Reply<(EntryResult, FileHandle)> {
        let (op, name) = (*op, OsString::from(name));
        let search = Search::new(self);
        self.serve(move |workspace| {
            let made = workspace.change(|core| {
                let entry = core.mknod(&op, parent, &name, S_IFREG | mode & 0o7777)?;
                // A new file is empty, so nothing of it can be missing.
                match workspace.open_in(core, &op, entry.attr.ino, flags) {
                    Ok(opened) => {
                        search.give(&entry);
                        Ok((entry, opened.fh))
                    }
                    Err(error) => {
                        core.unlink(&op, parent, &name)?;
                        Err(error)
                    }
                }
            });
            match made {
                Err(error)
                    if error.kind() == VfsErrorKind::AlreadyExists
                        && !flags.contains(libc::O_EXCL) => {}
                made => return made,
            }
            let found = workspace.shared(|core| {
                let found = core.lookup(&op, parent, &name);
                search.note(parent, &found);
                found
            })?;
            let LookupResult::Found(entry) = found else {
                return Err(VfsError::from_errno(libc::ENOENT));
            };
            // The answer shows it, so a restart must show the same. If it can't
            // be stored, the inode keeps it. Before the open, whose handle an
            // error would leave behind.
            let recorded = workspace.states.record_time(entry.attr.ino);
            let opened = recorded.and_then(|()| workspace.open(&op, entry.attr.ino, flags));
            let opened = opened.inspect_err(|_| search.withdraw(entry.attr.ino))?;
            Ok((entry, opened.fh))
        })
    }

    /// Makes the empty file `name` in `parent`. `ENOTSUP` for other kinds.
    pub fn mknod(
        self: &Arc<Self>,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
    ) -> Reply<EntryResult> {
        let (op, name) = (*op, OsString::from(name));
        self.make(move |core| core.mknod(&op, parent, &name, mode))
    }

    /// Makes the symlink `name` in `parent`. `EINVAL` if `target` is not UTF-8.
    pub fn symlink(
        self: &Arc<Self>,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        target: &OsStr,
    ) -> Reply<EntryResult> {
        let (op, name, target) = (*op, OsString::from(name), OsString::from(target));
        self.make(move |core| core.symlink(&op, parent, &name, &target))
    }

    /// Makes the empty directory `name` in `parent`.
    pub fn mkdir(
        self: &Arc<Self>,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
    ) -> Reply<EntryResult> {
        let (op, name) = (*op, OsString::from(name));
        self.make(move |core| core.mkdir(&op, parent, &name, mode))
    }

    /// Answers with the new entry of `call`, which gives one reference to it.
    fn make(
        self: &Arc<Self>,
        call: impl Fn(&VfsCore) -> VfsResult<EntryResult> + Send + 'static,
    ) -> Reply<EntryResult> {
        let search = Search::new(self);
        self.serve(move |workspace| {
            let made = workspace.change(|core| call(core).inspect(|entry| search.give(entry)))?;
            // The answer shows its time, and the kernel need not ask for it
            // again. A new directory comes back only with something in it, and
            // that gives it another time.
            if made.attr.kind == FileType::Symlink
                && let Err(error) = workspace.states.record_time(made.attr.ino)
            {
                tracing::warn!("a new symlink may show another time after a restart: {error}");
            }
            Ok(made)
        })
    }

    /// Removes the directory `name` from `parent`: `ENOTEMPTY` if anything is
    /// in it, for which its tree is read.
    pub fn rmdir(self: &Arc<Self>, op: &OpContext, parent: InodeId, name: &OsStr) -> Reply<()> {
        let (op, name) = (*op, OsString::from(name));
        self.serve(move |workspace| workspace.change(|core| core.rmdir(&op, parent, &name)))
    }

    /// Removes the file or symlink `name` from `parent`. If it is open, it
    /// lives on without a name.
    pub fn unlink(self: &Arc<Self>, op: &OpContext, parent: InodeId, name: &OsStr) -> Reply<()> {
        let (op, name) = (*op, OsString::from(name));
        self.serve(move |workspace| workspace.change(|core| core.unlink(&op, parent, &name)))
    }

    /// Renames `name` in `parent` to `new_name` in `new_parent`, over what is
    /// there, or exchanges the two.
    pub fn rename(
        self: &Arc<Self>,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        new_parent: InodeId,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> Reply<()> {
        let (op, name, new_name) = (*op, OsString::from(name), OsString::from(new_name));
        self.serve(move |workspace| {
            workspace.change_alone(|core| {
                let (from, to) = ((parent, &*name), (new_parent, &*new_name));
                let _scope = workspace.states.begin_rename(from, to, flags)?;
                core.rename(&op, parent, &name, new_parent, &new_name, flags)
            })
        })
    }

    /// Gives `ino` the further name `new_name` in `new_parent`.
    pub fn link(
        self: &Arc<Self>,
        op: &OpContext,
        ino: InodeId,
        new_parent: InodeId,
        new_name: &OsStr,
    ) -> Reply<EntryResult> {
        let (op, name) = (*op, OsString::from(new_name));
        self.make(move |core| core.link(&op, ino, new_parent, &name))
    }

    /// All the bytes from `offset` on, up to `size` of them: fewer only at the
    /// end of the file.
    pub fn read(
        self: &Arc<Self>,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> Reply<Vec<u8>> {
        let op = *op;
        self.serve_as(content_kind, Some((ino, fh)), move |workspace| {
            workspace.shared(|core| {
                workspace.check_open(ino, fh)?;
                core.read(&op, ino, fh, offset, size)
            })
        })
    }

    /// Writes all of `data`, or fails. Bytes before a failure may be there
    /// then, as with any file. With `O_APPEND` among the `flags` it writes at
    /// the end that the file has when its turn comes, whatever `offset` is. So
    /// no two appends overwrite each other.
    pub fn write(
        self: &Arc<Self>,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        flags: OpenFlags,
    ) -> Reply<u32> {
        let file = (ino, fh);
        self.write_and_note(op, file, offset, data, flags, &WrittenTo::default())
    }

    /// The same, and `place` says then where in the file it was.
    pub fn write_and_note(
        self: &Arc<Self>,
        op: &OpContext,
        (ino, fh): (InodeId, FileHandle),
        offset: u64,
        data: &[u8],
        flags: OpenFlags,
        place: &WrittenTo,
    ) -> Reply<u32> {
        let offset = match offset {
            _ if flags.contains(libc::O_APPEND) => AT_THE_END,
            AT_THE_END.. => return Reply::Ready(Err(VfsError::from_errno(libc::EFBIG))),
            offset => offset,
        };
        let (op, place) = (*op, place.clone());
        let write = move |workspace: &Self, data: &[u8]| {
            // What a write that panicked has left.
            take_written_to();
            let written = workspace.change(|core| {
                workspace.check_open(ino, fh)?;
                core.write(&op, ino, fh, offset, data)
            });
            place.set(take_written_to());
            written
        };
        // Copies the data only if it has to wait.
        let mut came = None;
        let first = |workspace: &Self| write(workspace, data);
        match self.step(&first, &mut Held::default(), &mut came) {
            Step::Done(result) => {
                self.note_write(ino, &result);
                Reply::Ready(result)
            }
            Step::Fetch(fetch) => {
                let data = data.to_vec();
                let call = move |workspace: &Self| write(workspace, &data);
                let reply = self.pending(content_kind, Some((ino, fh)), (fetch, came), call);
                let Reply::Pending(mut pending) = reply else {
                    return reply;
                };
                let (workspace, run) = (Arc::clone(self), pending.run);
                pending.run = Box::new(move || {
                    let result = run();
                    workspace.note_write(ino, &result);
                    result
                });
                Reply::Pending(pending)
            }
        }
    }

    /// The inode of `name` in `parent`, if that is here.
    pub fn inode_of(&self, parent: InodeId, name: &OsStr) -> Option<InodeId> {
        let Some(Node::Directory(state)) = self.states.node(parent) else {
            return None;
        };
        let found = state.find(parent, name).ok()??;
        Some(found.0)
    }

    /// Makes all changes or none, and answers with what the file shows then.
    pub fn setattr(
        self: &Arc<Self>,
        op: &OpContext,
        ino: InodeId,
        fh: Option<FileHandle>,
        changes: AttrChanges,
    ) -> Reply<AttrResult> {
        let op = *op;
        let AttrChanges {
            perm,
            uid,
            gid,
            size,
            atime,
            mtime,
            ctime,
        } = changes;
        let handle = fh.map(|fh| (ino, fh));
        self.serve_as(content_kind, handle, move |workspace| {
            let attr = workspace.change(|core| {
                if let Some(fh) = fh {
                    workspace.check_open(ino, fh)?;
                }
                let node = perm.and_then(|perm| Some((workspace.states.node(ino)?, perm)));
                let _handed = match &node {
                    Some((Node::File(file), perm)) => Some(file.hand_mode(*perm)?),
                    Some((Node::Directory(directory), perm)) => Some(directory.hand_mode(*perm)?),
                    Some((Node::Symlink(_), _)) | None => None,
                };
                let mode = perm.map(u32::from);
                core.setattr(&op, ino, mode, uid, gid, size, atime, mtime, ctime, fh)
            })?;
            workspace.states.record_time(ino)?;
            Ok(attr)
        })
    }

    /// Fails with `EOPNOTSUPP` for every mode, as the default jjfsd does.
    /// Programs write the bytes themselves then.
    pub fn fallocate(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> VfsResult<()> {
        self.change(|core| {
            self.check_open(ino, fh)?;
            core.fallocate(op, ino, fh, offset, length, mode)
        })
    }

    /// The handle is gone here before the core releases it. So for each handle
    /// in the table the file counts an open.
    pub fn release(
        self: &Arc<Self>,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
    ) -> VfsResult<()> {
        let released = self.shared(|core| {
            {
                let mut handles = self.handles();
                if handles.get(&fh) != Some(&ino) {
                    return Err(VfsError::from_errno(libc::EBADF));
                }
                handles.remove(&fh);
            }
            self.mappable().remove(&fh);
            core.release(op, ino, fh)
        });
        self.file_closed(ino);
        released
    }

    /// The data file of the ignored file `ino`, for an open or create that has
    /// just been answered: the kernel may read and write it until the last
    /// handle of the file is released. `None` if jjfsd is to serve that handle.
    /// See [`crate::local_file`].
    ///
    /// No file is given for the first time while the workspace is read-only.
    /// What was given before stays with the kernel, which can go on writing to
    /// it for the handles there are: only ignored files are, and no snapshot
    /// has those. A new handle joins them, if [`Self::open`] allowed it.
    ///
    /// `flags` are those of the handle.
    pub fn lend(&self, ino: InodeId, flags: OpenFlags) -> Option<File> {
        let maps = flags.access_mode() == OpenAccessMode::ReadWrite;
        self.shared(|_core| {
            let (overlay, file) = (self.states.overlay()?, self.states.file(ino)?);
            if !file.is_lent().ok()? {
                self.check_writable().ok()?;
            }
            file.lend(overlay, maps)
        })
    }

    /// Whether a program may change the file `ino` without a request, and so
    /// without anybody hearing of it, also after its last handle is released:
    /// the file was [lent](Self::lend) to one that could map it. Takes no
    /// guard.
    pub fn changes_unseen(&self, ino: InodeId) -> bool {
        self.states
            .file(ino)
            .is_some_and(|file| file.changes_unseen())
    }

    /// The kernel did not take what [`Self::lend`] gave. Takes no guard, so it
    /// waits for no other request.
    pub fn loan_unused(&self, ino: InodeId) {
        if let (Some(file), Some(overlay)) = (self.states.file(ino), self.states.overlay()) {
            file.loan_unused(overlay);
        }
    }

    /// Reads the tree of the directory, so that `readdir` finds it here.
    pub fn opendir(
        self: &Arc<Self>,
        op: &OpContext,
        ino: InodeId,
        flags: OpenFlags,
    ) -> Reply<OpendirResult> {
        let op = *op;
        self.serve(move |workspace| {
            workspace.shared(|core| {
                let opened = core.opendir(&op, ino, flags)?;
                workspace.uses.open_directory(ino);
                Ok(opened)
            })
        })
    }

    /// The entries after `offset`, at most `limit` of them; none at the end.
    /// Makes no inodes.
    pub fn readdir(
        self: &Arc<Self>,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        limit: usize,
    ) -> Reply<Vec<DirectoryEntry>> {
        let op = *op;
        self.serve(move |workspace| {
            check_directory_handle(fh)?;
            let mut entries = Vec::new();
            let mut take = |ino, offset, kind, name: &OsStr| {
                if entries.len() < limit {
                    entries.push(DirectoryEntry {
                        ino,
                        offset,
                        kind,
                        name: name.to_owned(),
                    });
                }
                entries.len() >= limit
            };
            workspace.shared(|core| core.readdir(&op, ino, fh, offset, &mut take))?;
            Ok(entries)
        })
    }

    pub fn releasedir(
        self: &Arc<Self>,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
    ) -> VfsResult<()> {
        check_directory_handle(fh)?;
        let released = self.shared(|core| core.releasedir(op, ino, fh));
        self.directory_closed(ino);
        released
    }

    /// Success means that every write answered before survives a power cut, and
    /// so does the record that says which file the bytes are of. With
    /// `datasync` the times may be older.
    pub fn fsync(
        self: &Arc<Self>,
        _op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        datasync: bool,
    ) -> Reply<()> {
        let taken = self.shared(|_core| {
            self.check_open(ino, fh)?;
            match self.states.file(ino) {
                Some(file) => file.start_sync(),
                None => Ok(None),
            }
        });
        match taken {
            Ok(Some(file)) => self.flush(Some(file), datasync),
            Ok(None) => Reply::Ready(Ok(())),
            Err(error) => Reply::Ready(Err(error)),
        }
    }

    /// The same for the names in a directory, which are all in one index.
    pub fn fsyncdir(self: &Arc<Self>, _op: &OpContext, fh: FileHandle) -> Reply<()> {
        match check_directory_handle(fh) {
            Ok(()) => self.flush(None, false),
            Err(error) => Reply::Ready(Err(error)),
        }
    }

    /// Flushes `file`, then what every record needs. A disk can take long, so
    /// nothing is held meanwhile, and other requests go on.
    fn flush(self: &Arc<Self>, file: Option<File>, datasync: bool) -> Reply<()> {
        let Some(overlay) = self.states.overlay().cloned() else {
            return Reply::Ready(Ok(()));
        };
        let workspace = Arc::clone(self);
        let cancelled = CancellationToken::new();
        let request = cancelled.clone();
        let flush = move || {
            workspace.source.for_request(&request).check()?;
            HeldLock::check_none();
            overlay.test_point("sync:taken");
            let bytes = match &file {
                Some(file) if datasync => file.sync_data(),
                Some(file) => file.sync_all(),
                None => Ok(()),
            };
            let synced = bytes.and_then(|()| overlay.sync_overlay_files());
            synced.map_err(|error| match error.kind() {
                // Somebody took the directory away, not the file of the caller.
                io::ErrorKind::NotFound => VfsError::eio(format!("cannot sync: {error}")),
                _ => error.into(),
            })
        };
        Reply::Pending(Pending {
            kind: PendingKind::SmallContent,
            cancelled,
            run: Box::new(flush),
        })
    }

    /// Lists the directories of the ignored files that have several names, so
    /// that each shows all of them in its link count from the first look on.
    /// To be called before the workspace is served. Waits for jj-daemon, but
    /// ends when that does not answer. A name that is still missing then comes
    /// with the listing of its directory.
    pub fn restore_links(self: &Arc<Self>) {
        let (Some(overlay), Some(owner)) = (self.states.overlay(), self.states.owner()) else {
            return;
        };
        let op = OpContext::new(owner);
        for path in overlay.take_link_dirs() {
            let Err(error) = self.list(&op, &path) else {
                continue;
            };
            tracing::warn!(
                "cannot read the directory {path:?} yet, so files in it can show fewer hard links \
                 than they have: {error}"
            );
            if matches!(
                error.kind(),
                VfsErrorKind::Unavailable | VfsErrorKind::DeadlineExceeded
            ) {
                return;
            }
        }
    }

    /// Lists the directory `path`, if there is one.
    pub(super) fn list(self: &Arc<Self>, op: &OpContext, path: &str) -> VfsResult<()> {
        let mut found = Vec::new();
        let listed = self.list_below(op, path, &mut found);
        for ino in found {
            self.forgotten(ino, 1);
        }
        listed
    }

    /// The same. Adds what it has a reference to then to `found`.
    fn list_below(
        self: &Arc<Self>,
        op: &OpContext,
        path: &str,
        found: &mut Vec<InodeId>,
    ) -> VfsResult<()> {
        let mut ino = InodeId::ROOT;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            match self.lookup(op, ino, OsStr::new(name)).wait()? {
                LookupResult::Found(entry) => ino = entry.attr.ino,
                LookupResult::NotFound { .. } => return Ok(()),
            }
            found.push(ino);
        }
        let opened = self.opendir(op, ino, OpenFlags::new(libc::O_RDONLY));
        let handle = opened.wait()?.directory_handle;
        self.releasedir(op, ino, handle)
    }

    /// Calls the core for a change. `EROFS` once one has panicked: nobody knows
    /// what it left half done, and a snapshot could commit that. Reads go on,
    /// so that what is here can be saved, and a restart finds every write that
    /// was answered.
    fn change<T>(&self, call: impl FnOnce(&VfsCore) -> VfsResult<T>) -> VfsResult<T> {
        self.shared(|core| {
            self.check_writable()?;
            let _watch = EndsChanges(&self.states);
            call(core)
        })
    }

    /// The same while nobody else calls the core.
    fn change_alone<T>(&self, call: impl FnOnce(&VfsCore) -> VfsResult<T>) -> VfsResult<T> {
        let guard = self.guard.exclusive();
        self.check_writable()?;
        let _watch = EndsChanges(&self.states);
        call(self.core.under(&guard))
    }

    fn check_writable(&self) -> VfsResult<()> {
        let refused = [&self.is_read_only, &self.is_stopped];
        if refused.iter().any(|refused| refused.load(Ordering::SeqCst))
            || self.states.changes_ended()
        {
            return Err(super::read_only());
        }
        Ok(())
    }

    /// Refuses every change of a program with `EROFS`, or takes them again: not
    /// after a panic, which ended them for good. Blocks until the changes that
    /// have begun are done, so whoever looks after it finds each one that was
    /// answered. One that still waits for jj-daemon is refused when it goes on.
    ///
    /// What a program stores through a mapping gets no answer. The kernel hears
    /// of the refusal when it writes that back, and only an `msync` or `fsync`
    /// passes it on.
    pub fn set_read_only(&self, read_only: bool) {
        let _alone = self.guard.exclusive();
        self.is_read_only.store(read_only, Ordering::SeqCst);
    }

    /// The same, but nothing lifts it: a jj-daemon that attaches during a stop
    /// must not let changes in that the last count has missed.
    pub fn refuse_changes_for_good(&self) {
        let _alone = self.guard.exclusive();
        self.is_stopped.store(true, Ordering::SeqCst);
    }

    /// Calls the core together with others. `call` may not come back here.
    fn shared<T>(&self, call: impl FnOnce(&VfsCore) -> T) -> T {
        let guard = self.guard.shared();
        call(self.core.under(&guard))
    }

    /// Every change under the lock is one map operation, so a poisoned lock
    /// guards a whole map.
    pub(super) fn handles(&self) -> MutexGuard<'_, HashMap<FileHandle, InodeId>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// See [`Self::handles`].
    pub(super) fn mappable(&self) -> MutexGuard<'_, HashMap<FileHandle, InodeId>> {
        self.mappable.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a program may change the file `ino` through a mapping whose
    /// pages the kernel writes back to jjfsd. When the last handle that allows
    /// it is released, it has written back all that was stored. For a lent file
    /// see [`Self::changes_unseen`].
    pub fn may_be_mapped(&self, ino: InodeId) -> bool {
        self.mappable().values().any(|mapped| *mapped == ino)
    }

    /// Before the answer, so that who waits for the kernel to write back finds
    /// it.
    fn note_write<T>(&self, ino: InodeId, result: &VfsResult<T>) {
        if result.is_err()
            && let Some(failed) = self.watched().get_mut(&ino)
        {
            *failed = true;
        }
    }

    /// See [`Self::handles`].
    pub(super) fn watched(&self) -> MutexGuard<'_, HashMap<InodeId, bool>> {
        self.watched.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_open(&self, ino: InodeId, fh: FileHandle) -> bool {
        self.handles().get(&fh) == Some(&ino)
    }

    fn check_open(&self, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        if self.is_open(ino, fh) {
            Ok(())
        } else {
            Err(VfsError::from_errno(libc::EBADF))
        }
    }

    /// Ends every pending answer that runs with the kind `Cancelled`, wherever
    /// it waits, and every one that is run later at once. Nothing takes it
    /// back.
    ///
    /// For the end of the process. The end of one session is no reason:
    /// [`Pending::canceller`] ends what that asked for, and jjfsd's own work
    /// goes on.
    pub fn cancel_pending(&self) {
        self.source.cancelled.cancel();
    }

    /// Answers with what `call` returns, once nothing is missing for it.
    fn serve<T: 'static>(
        self: &Arc<Self>,
        call: impl Fn(&Self) -> VfsResult<T> + Send + 'static,
    ) -> Reply<T> {
        self.serve_as(entry_kind, None, call)
    }

    /// The same. `kind` tells from the first fetch what the answer may wait
    /// for. A `call` with the open file `handle` fetches no content once that
    /// is closed.
    fn serve_as<T: 'static>(
        self: &Arc<Self>,
        kind: fn(&Fetch) -> PendingKind,
        handle: Option<(InodeId, FileHandle)>,
        call: impl Fn(&Self) -> VfsResult<T> + Send + 'static,
    ) -> Reply<T> {
        let mut came = None;
        match self.step(&call, &mut Held::default(), &mut came) {
            Step::Done(result) => Reply::Ready(result),
            Step::Fetch(fetch) => self.pending(kind, handle, (fetch, came), call),
        }
    }

    /// The rest of `call`, which lacks what `fetch` brings.
    fn pending<T: 'static>(
        self: &Arc<Self>,
        kind: fn(&Fetch) -> PendingKind,
        handle: Option<(InodeId, FileHandle)>,
        (fetch, came): (Fetch, Option<(InodeId, Came)>),
        call: impl Fn(&Self) -> VfsResult<T> + Send + 'static,
    ) -> Reply<T> {
        let workspace = Arc::clone(self);
        let cancelled = CancellationToken::new();
        let request = cancelled.clone();
        Reply::Pending(Pending {
            kind: kind(&fetch),
            cancelled,
            run: Box::new(move || workspace.finish(&call, handle, (fetch, came), &request)),
        })
    }

    fn finish<T>(
        &self,
        call: &impl Fn(&Self) -> VfsResult<T>,
        handle: Option<(InodeId, FileHandle)>,
        (mut fetch, mut came): (Fetch, Option<(InodeId, Came)>),
        cancelled: &CancellationToken,
    ) -> VfsResult<T> {
        let source = self.source.for_request(cancelled);
        let mut held = Held::default();
        let wanted = || handle.is_none_or(|(ino, fh)| self.is_open(ino, fh));
        for _ in 0..TRIES {
            // Here too: what was missing may have come from another operation.
            source.check()?;
            match fetch {
                Fetch::Size(state) => state.fetch_size(&source)?,
                Fetch::Target(state) => state.fetch_target(&source)?,
                Fetch::Listing(ino, state) => {
                    state.load(ino, &self.states, &source, &self.guard)?;
                }
                Fetch::Content(state, plan) => {
                    held = Held::pieces(state.fetch_content(plan, &source, wanted)?);
                }
                Fetch::Answers(ino, state, name, entries) => {
                    let overlay = self.states.overlay().ok_or_else(super::read_only)?;
                    let known = held.answers.as_deref().cloned().unwrap_or_default();
                    let new = (ino, name.as_os_str(), entries);
                    let answers = state.fetch_answers(new, known, overlay, &source)?;
                    held = Held::answers(self.states.offer(answers));
                }
                Fetch::Change(state, plan) => {
                    // The backend asks for it only if there is one.
                    let overlay = self.states.overlay().ok_or_else(super::read_only)?;
                    let prepared = state.fetch_change(plan, &source, overlay, wanted)?;
                    held = held.prepared(prepared);
                }
            }
            match self.step(call, &mut held, &mut came) {
                Step::Done(result) => return result,
                Step::Fetch(next) => fetch = next,
            }
        }
        Err(gave_up())
    }

    /// Calls the core, again if what was missing is here by now. Waits for
    /// nothing but locks. `came` keeps for all steps of a change when it came
    /// to its file.
    fn step<T>(
        &self,
        call: &impl Fn(&Self) -> VfsResult<T>,
        held: &mut Held,
        came: &mut Option<(InodeId, Came)>,
    ) -> Step<T> {
        for _ in 0..TRIES {
            let error = match call(self) {
                Ok(done) => return Step::Done(Ok(done)),
                Err(error) => error,
            };
            let Some(NotLocal { ino, missing }) = NotLocal::of(&error) else {
                return Step::Done(Err(error));
            };
            #[cfg(test)]
            self.seam.pass(ino);
            return match (missing, self.states.node(ino)) {
                (Missing::Size, Some(Node::File(state))) => Step::Fetch(Fetch::Size(state)),
                (Missing::Target, Some(Node::Symlink(state))) => Step::Fetch(Fetch::Target(state)),
                (Missing::Listing, Some(Node::Directory(state))) => match state.needs_listing() {
                    Ok(true) => Step::Fetch(Fetch::Listing(ino, state)),
                    Ok(false) => continue,
                    Err(error) => Step::Done(Err(error)),
                },
                (
                    Missing::Answers {
                        name,
                        is_dir,
                        moved,
                        replaced,
                    },
                    Some(Node::Directory(state)),
                ) => {
                    let entries = (is_dir, moved, replaced);
                    Step::Fetch(Fetch::Answers(ino, state, name, entries))
                }
                (Missing::Content { offset, len }, Some(Node::File(state))) => {
                    match state.plan_read(offset, len) {
                        Ok(ReadPlan::Local(pieces)) => {
                            *held = Held::pieces(pieces);
                            continue;
                        }
                        Ok(ReadPlan::Size) => Step::Fetch(Fetch::Size(state)),
                        Ok(ReadPlan::Content(plan)) => Step::Fetch(Fetch::Content(state, plan)),
                        Err(error) => Step::Done(Err(error)),
                    }
                }
                (Missing::Kept { keep }, Some(Node::File(state))) => {
                    let since = match *came {
                        Some((file, since)) if file == ino => Ok(since),
                        _ => state.now(),
                    };
                    let plan = since.and_then(|since| {
                        *came = Some((ino, since));
                        state.plan_change(keep, since)
                    });
                    match plan {
                        Ok(ChangePlan::Ready(prepared)) => {
                            *held = std::mem::take(held).prepared(prepared);
                            continue;
                        }
                        Ok(ChangePlan::Size) => Step::Fetch(Fetch::Size(state)),
                        Ok(ChangePlan::Content(plan)) => Step::Fetch(Fetch::Change(state, plan)),
                        Err(error) => Step::Done(Err(error)),
                    }
                }
                // The node left the store meanwhile. The core says what that
                // means: a name gets a new inode, a number has none any more.
                (_, None) => continue,
                (_, Some(_)) => Step::Done(Err(error)),
            };
        }
        Step::Done(Err(gave_up()))
    }
}

/// The core refuses an inode that is no directory.
fn check_directory_handle(fh: FileHandle) -> VfsResult<()> {
    if fh == DIRECTORY_HANDLE {
        Ok(())
    } else {
        Err(VfsError::from_errno(libc::EBADF))
    }
}

/// What an operation other than a read may wait for that starts with `fetch`.
fn entry_kind(fetch: &Fetch) -> PendingKind {
    match fetch {
        Fetch::Listing(..) | Fetch::Answers(..) => PendingKind::Listing,
        _ => PendingKind::Short,
    }
}

/// What a read, or a change of a file, may wait for that starts with `fetch`.
fn content_kind(fetch: &Fetch) -> PendingKind {
    match fetch {
        Fetch::Content(_, plan) if !plan.is_large() => PendingKind::SmallContent,
        Fetch::Change(_, plan) if !plan.is_large() => PendingKind::SmallContent,
        _ => PendingKind::LargeContent,
    }
}

fn cancelled() -> VfsError {
    VfsError::cancelled("nobody waits for the answer any more").with_errno(libc::EIO)
}

fn gave_up() -> VfsError {
    VfsError::eio(format!("something is still missing after {TRIES} tries"))
}
