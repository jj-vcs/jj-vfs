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
//!   shows, so calling one again is safe.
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
use std::future::Future;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use core_vfs::core_vfs::backends::OpendirResult;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::OpenOutcome;
use core_vfs::core_vfs::vfs_core::VfsCore;
use tokio_util::sync::CancellationToken;

use super::Missing;
use super::NotLocal;
use super::directory::DIRECTORY_HANDLE;
use super::directory::DirectoryState;
use super::file::ContentFetch;
use super::file::FileState;
use super::file::Piece;
use super::file::ReadPlan;
use super::guard::Guard;
use super::guard::WorkspaceGuard;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::order::Held as HeldLock;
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
    runtime: tokio::runtime::Handle,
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
    /// jj-daemon has to be asked first.
    Pending(Pending<T>),
}

/// The rest of an operation that has to wait for jj-daemon. Dropping it gives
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
    /// besides, that comes after it.
    Listing,
    /// The content of a file up to 512 KiB, which can take minutes.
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

/// A workspace that is served through one core.
pub struct Workspace {
    guard: WorkspaceGuard,
    core: GuardedCore,
    states: Arc<InodeStates>,
    pub(super) source: ObjectSource,
    /// The inode of each open file handle.
    handles: Mutex<HashMap<FileHandle, InodeId>>,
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
    Listing(InodeId, Arc<DirectoryState>),
}

/// What an operation has fetched and the core has not served yet.
type Held = Vec<Arc<Piece>>;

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
            source,
            handles: Mutex::default(),
        })
    }

    pub fn lookup(
        self: &Arc<Self>,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
    ) -> Reply<LookupResult> {
        let (op, name) = (*op, OsString::from(name));
        self.serve(move |workspace| {
            let found = workspace.shared(|core| core.lookup(&op, parent, &name))?;
            if let LookupResult::Found(entry) = &found {
                workspace.states.record_time(entry.attr.ino)?;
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

    pub fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<OpenOutcome> {
        self.shared(|core| {
            let opened = core.open(op, ino, flags)?;
            self.handles().insert(opened.fh, ino);
            Ok(opened)
        })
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
                if !workspace.is_open(ino, fh) {
                    return Err(VfsError::from_errno(libc::EBADF));
                }
                core.read(&op, ino, fh, offset, size)
            })
        })
    }

    /// The handle is gone here before the core releases it. So for each handle
    /// in the table the file counts an open.
    pub fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.shared(|core| {
            {
                let mut handles = self.handles();
                if handles.get(&fh) != Some(&ino) {
                    return Err(VfsError::from_errno(libc::EBADF));
                }
                handles.remove(&fh);
            }
            core.release(op, ino, fh)
        })
    }

    /// Reads the tree of the directory, so that `readdir` finds it here.
    pub fn opendir(
        self: &Arc<Self>,
        op: &OpContext,
        ino: InodeId,
        flags: OpenFlags,
    ) -> Reply<OpendirResult> {
        let op = *op;
        self.serve(move |workspace| workspace.shared(|core| core.opendir(&op, ino, flags)))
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

    pub fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        check_directory_handle(fh)?;
        self.shared(|core| core.releasedir(op, ino, fh))
    }

    /// Fails: what an earlier jjfsd left may not be on the disk yet, and
    /// nothing here puts it there.
    pub fn fsync(&self, _op: &OpContext, _ino: InodeId) -> VfsResult<()> {
        Err(super::read_only())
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
    fn list(self: &Arc<Self>, op: &OpContext, path: &str) -> VfsResult<()> {
        let mut ino = InodeId::ROOT;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            match self.lookup(op, ino, OsStr::new(name)).wait()? {
                LookupResult::Found(entry) => ino = entry.attr.ino,
                LookupResult::NotFound { .. } => return Ok(()),
            }
        }
        let opened = self.opendir(op, ino, OpenFlags::new(libc::O_RDONLY));
        let handle = opened.wait()?.directory_handle;
        self.releasedir(op, ino, handle)
    }

    /// Calls the core together with others. `call` may not come back here.
    fn shared<T>(&self, call: impl FnOnce(&VfsCore) -> T) -> T {
        let guard = self.guard.shared();
        call(self.core.under(&guard))
    }

    /// Every change under the lock is one map operation, so a poisoned lock
    /// guards a whole map.
    fn handles(&self) -> MutexGuard<'_, HashMap<FileHandle, InodeId>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_open(&self, ino: InodeId, fh: FileHandle) -> bool {
        self.handles().get(&fh) == Some(&ino)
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
        match self.step(&call, &mut Held::new()) {
            Step::Done(result) => Reply::Ready(result),
            Step::Fetch(fetch) => {
                let workspace = Arc::clone(self);
                let cancelled = CancellationToken::new();
                let request = cancelled.clone();
                Reply::Pending(Pending {
                    kind: kind(&fetch),
                    cancelled,
                    run: Box::new(move || workspace.finish(&call, handle, fetch, &request)),
                })
            }
        }
    }

    fn finish<T>(
        &self,
        call: &impl Fn(&Self) -> VfsResult<T>,
        handle: Option<(InodeId, FileHandle)>,
        mut fetch: Fetch,
        cancelled: &CancellationToken,
    ) -> VfsResult<T> {
        let source = self.source.for_request(cancelled);
        let mut held = Held::new();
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
                Fetch::Content(state, plan) => held = state.fetch_content(plan, &source, wanted)?,
            }
            match self.step(call, &mut held) {
                Step::Done(result) => return result,
                Step::Fetch(next) => fetch = next,
            }
        }
        Err(gave_up())
    }

    /// Calls the core, again if what was missing is here by now. Waits for
    /// nothing but locks.
    fn step<T>(&self, call: &impl Fn(&Self) -> VfsResult<T>, held: &mut Held) -> Step<T> {
        for _ in 0..TRIES {
            let error = match call(self) {
                Ok(done) => return Step::Done(Ok(done)),
                Err(error) => error,
            };
            let Some(NotLocal { ino, missing }) = NotLocal::of(&error) else {
                return Step::Done(Err(error));
            };
            return match (missing, self.states.node(ino)) {
                (Missing::Size, Some(Node::File(state))) => Step::Fetch(Fetch::Size(state)),
                (Missing::Target, Some(Node::Symlink(state))) => Step::Fetch(Fetch::Target(state)),
                (Missing::Listing, Some(Node::Directory(state))) => match state.needs_listing() {
                    Ok(true) => Step::Fetch(Fetch::Listing(ino, state)),
                    Ok(false) => continue,
                    Err(error) => Step::Done(Err(error)),
                },
                (Missing::Content { offset, len }, Some(Node::File(state))) => {
                    match state.plan_read(offset, len) {
                        Ok(ReadPlan::Local(pieces)) => {
                            *held = pieces;
                            continue;
                        }
                        Ok(ReadPlan::Size) => Step::Fetch(Fetch::Size(state)),
                        Ok(ReadPlan::Content(plan)) => Step::Fetch(Fetch::Content(state, plan)),
                        Err(error) => Step::Done(Err(error)),
                    }
                }
                // The node left the store meanwhile.
                _ => Step::Done(Err(error)),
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
        Fetch::Listing(..) => PendingKind::Listing,
        _ => PendingKind::Short,
    }
}

/// What a read may wait for that starts with `fetch`.
fn content_kind(fetch: &Fetch) -> PendingKind {
    match fetch {
        Fetch::Content(_, plan) if !plan.is_large() => PendingKind::SmallContent,
        _ => PendingKind::LargeContent,
    }
}

fn cancelled() -> VfsError {
    VfsError::cancelled("nobody waits for the answer any more").with_errno(libc::EIO)
}

fn gave_up() -> VfsError {
    VfsError::eio(format!("something is still missing after {TRIES} tries"))
}
