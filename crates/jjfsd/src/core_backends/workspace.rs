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
//! * **How an operation runs.** It calls the core. A backend that lacks
//!   something fails at once and says what (see [`super`]). That is fetched
//!   with no lock held and kept in the state of the node, if the node still has
//!   the content it was fetched for. Then the operation calls the core again,
//!   at most [`TRIES`] times.
//! * **Nothing is left behind.** A [`Pending`] that is dropped has fetched and
//!   changed nothing. The operations that can be pending change no node in the
//!   core, so calling one again is safe.
//! * **Handles** belong to one inode. The core looks at the number of a handle
//!   alone, so a pair that does not belong together is refused here, with
//!   `EBADF`.
//! * **Times.** What `lookup` and `getattr` show is stored before they answer,
//!   outside every lock here, so that a restart shows it again (see
//!   [`crate::clean_times`]).
//! * **Waits.** Only one read at a time fetches the content of a file. The
//!   others wait and then use what it brought, or fail as it did. Besides, only
//!   a few contents are downloaded at a time, and the next ones wait for their
//!   turn (see [`super::turns`]). Large files and small ones have turns of
//!   their own. So a stuck large file delays no size, target or small file.
//! * **When jj-daemon stands still,** a failed call ends the operation, so it
//!   tries again only after an answer. A size or a target fails after one call
//!   deadline (10 s). A read fails after two, one for its turn and one for its
//!   download, however many others wait. A few reads of huge files need a
//!   third, and a file of unknown size one more, for the size. This counts from
//!   the start of the pending answer. A transport with fewer threads than
//!   waiting programs starts the last ones later.
//! * **When jj-daemon is slow,** a read waits for the downloads before it. Each
//!   ends by its [`crate::cas_grpc::fetch_deadline`]. So the file number `n` in
//!   the queue of its kind has its turn after at most `n / 8 + 1` of those. A
//!   huge file waits for `n / 6 + 1` other huge ones before it joins the queue
//!   of the large ones. Reads of one file come one after the other, and without
//!   a descriptor each window is a download of its own.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::OpenOutcome;
use core_vfs::core_vfs::vfs_core::VfsCore;

use super::Missing;
use super::NotLocal;
use super::file::ContentFetch;
use super::file::FileState;
use super::file::Piece;
use super::file::ReadPlan;
use super::inode_states::InodeStates;
use super::inode_states::Node;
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

/// How many large files, of more than 512 KiB, are downloaded at a time, for a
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
        }
    }

    /// Waits for `fetch`, called with no lock held. Every call to jj-daemon has
    /// its deadline in the [`CasClient`]. There is no limit here: each fetch
    /// blocks the thread of its caller, and what it brings is small. Content
    /// takes a turn besides.
    pub(super) fn fetch<T>(&self, fetch: impl Future<Output = T>) -> T {
        self.runtime.block_on(fetch)
    }

    /// Waits until no other request holds `fetching`, called with no lock held.
    /// Who holds it fetches; dropping the guard lets the next one go on, after
    /// a panic too.
    pub(super) fn alone<'a>(
        &self,
        fetching: &'a tokio::sync::Mutex<()>,
    ) -> tokio::sync::MutexGuard<'a, ()> {
        self.fetch(fetching.lock())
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
pub struct Pending<T>(Box<dyn FnOnce() -> VfsResult<T> + Send>);

impl<T> Pending<T> {
    /// Fetches what is missing and answers. Blocks for as long as jj-daemon
    /// takes, so it must not run in async code nor under a lock.
    pub fn run(self) -> VfsResult<T> {
        (self.0)()
    }
}

/// A workspace that is served through one core.
pub struct Workspace {
    core: VfsCore,
    states: Arc<InodeStates>,
    pub(super) source: ObjectSource,
    /// The inode of each open file handle.
    handles: Mutex<HashMap<FileHandle, InodeId>>,
}

/// Something to fetch, and the state that keeps it.
enum Fetch {
    Size(Arc<FileState>),
    Target(Arc<SymlinkState>),
    Content(Arc<FileState>, ContentFetch),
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
            core,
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
            let found = workspace.core.lookup(&op, parent, &name)?;
            if let LookupResult::Found(entry) = &found {
                workspace.states.record_time(entry.attr.ino)?;
            }
            Ok(found)
        })
    }

    pub fn getattr(self: &Arc<Self>, op: &OpContext, ino: InodeId) -> Reply<AttrResult> {
        let op = *op;
        self.serve(move |workspace| {
            let attr = workspace.core.getattr(&op, ino)?;
            workspace.states.record_time(ino)?;
            Ok(attr)
        })
    }

    pub fn readlink(self: &Arc<Self>, op: &OpContext, ino: InodeId) -> Reply<OsString> {
        let op = *op;
        self.serve(move |workspace| workspace.core.readlink(&op, ino))
    }

    pub fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<OpenOutcome> {
        let opened = self.core.open(op, ino, flags)?;
        self.handles().insert(opened.fh, ino);
        Ok(opened)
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
        self.serve_open(Some((ino, fh)), move |workspace| {
            if !workspace.is_open(ino, fh) {
                return Err(VfsError::from_errno(libc::EBADF));
            }
            workspace.core.read(&op, ino, fh, offset, size)
        })
    }

    /// The handle is gone here before the core releases it. So for each handle
    /// in the table the file counts an open.
    pub fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        {
            let mut handles = self.handles();
            if handles.get(&fh) != Some(&ino) {
                return Err(VfsError::from_errno(libc::EBADF));
            }
            handles.remove(&fh);
        }
        self.core.release(op, ino, fh)
    }

    /// Every change under the lock is one map operation, so a poisoned lock
    /// guards a whole map.
    fn handles(&self) -> MutexGuard<'_, HashMap<FileHandle, InodeId>> {
        self.handles.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_open(&self, ino: InodeId, fh: FileHandle) -> bool {
        self.handles().get(&fh) == Some(&ino)
    }

    /// Answers with what `call` returns, once nothing is missing for it.
    fn serve<T: 'static>(
        self: &Arc<Self>,
        call: impl Fn(&Self) -> VfsResult<T> + Send + 'static,
    ) -> Reply<T> {
        self.serve_open(None, call)
    }

    /// The same for a `call` with the open file `handle`, which fetches no
    /// content once that is closed.
    fn serve_open<T: 'static>(
        self: &Arc<Self>,
        handle: Option<(InodeId, FileHandle)>,
        call: impl Fn(&Self) -> VfsResult<T> + Send + 'static,
    ) -> Reply<T> {
        match self.step(&call, &mut Held::new()) {
            Step::Done(result) => Reply::Ready(result),
            Step::Fetch(fetch) => {
                let workspace = Arc::clone(self);
                Reply::Pending(Pending(Box::new(move || {
                    workspace.finish(&call, handle, fetch)
                })))
            }
        }
    }

    fn finish<T>(
        &self,
        call: &impl Fn(&Self) -> VfsResult<T>,
        handle: Option<(InodeId, FileHandle)>,
        mut fetch: Fetch,
    ) -> VfsResult<T> {
        let mut held = Held::new();
        let wanted = || handle.is_none_or(|(ino, fh)| self.is_open(ino, fh));
        for _ in 0..TRIES {
            match fetch {
                Fetch::Size(state) => state.fetch_size(&self.source)?,
                Fetch::Target(state) => state.fetch_target(&self.source)?,
                Fetch::Content(state, plan) => {
                    held = state.fetch_content(plan, &self.source, wanted)?
                }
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

fn gave_up() -> VfsError {
    VfsError::eio(format!("something is still missing after {TRIES} tries"))
}
