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
//!   changed nothing. The operations here change no node in the core, so
//!   calling one again is safe.
//! * **Waits.** A fetch waits for its own call to jj-daemon and for no other
//!   fetch, so a stuck one delays nobody else. A failed call ends the
//!   operation. With a jj-daemon that stands still, an operation here ends
//!   after one call deadline (10 s).

use std::ffi::OsStr;
use std::ffi::OsString;
use std::future::Future;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::VfsCore;

use super::Missing;
use super::NotLocal;
use super::file::FileState;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::symlink::SymlinkState;
use crate::cas::CasClient;
use crate::cas::WorkspaceRef;

#[cfg(test)]
mod tests;

/// How often an operation fetches before it gives up. It needs one fetch for
/// each thing that is missing, and one more each time the content is replaced
/// under it.
const TRIES: usize = 4;

/// Where the objects of the workspace come from.
pub struct ObjectSource {
    pub(super) cas: Arc<dyn CasClient>,
    pub(super) workspace: WorkspaceRef,
    runtime: tokio::runtime::Handle,
}

impl ObjectSource {
    pub fn new(
        cas: Arc<dyn CasClient>,
        workspace: WorkspaceRef,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        Self {
            cas,
            workspace,
            runtime,
        }
    }

    /// Waits for `fetch`, called with no lock held. Every call to jj-daemon has
    /// its deadline in the [`CasClient`]. There is no limit here: each fetch
    /// blocks the thread of its caller, and what it brings is small.
    pub(super) fn fetch<T>(&self, fetch: impl Future<Output = T>) -> T {
        self.runtime.block_on(fetch)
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
    source: ObjectSource,
}

/// Something to fetch, and the state that keeps it.
enum Fetch {
    Size(Arc<FileState>),
    Target(Arc<SymlinkState>),
}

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
        })
    }

    pub fn lookup(
        self: &Arc<Self>,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
    ) -> Reply<LookupResult> {
        let (op, name) = (*op, OsString::from(name));
        self.serve(move |workspace| workspace.core.lookup(&op, parent, &name))
    }

    pub fn getattr(self: &Arc<Self>, op: &OpContext, ino: InodeId) -> Reply<AttrResult> {
        let op = *op;
        self.serve(move |workspace| workspace.core.getattr(&op, ino))
    }

    pub fn readlink(self: &Arc<Self>, op: &OpContext, ino: InodeId) -> Reply<OsString> {
        let op = *op;
        self.serve(move |workspace| workspace.core.readlink(&op, ino))
    }

    /// Answers with what `call` returns, once nothing is missing for it.
    fn serve<T: 'static>(
        self: &Arc<Self>,
        call: impl Fn(&Self) -> VfsResult<T> + Send + 'static,
    ) -> Reply<T> {
        match self.step(&call) {
            Step::Done(result) => Reply::Ready(result),
            Step::Fetch(fetch) => {
                let workspace = Arc::clone(self);
                Reply::Pending(Pending(Box::new(move || workspace.finish(&call, fetch))))
            }
        }
    }

    fn finish<T>(&self, call: &impl Fn(&Self) -> VfsResult<T>, mut fetch: Fetch) -> VfsResult<T> {
        for _ in 0..TRIES {
            match &fetch {
                Fetch::Size(state) => state.fetch_size(&self.source)?,
                Fetch::Target(state) => state.fetch_target(&self.source)?,
            }
            match self.step(call) {
                Step::Done(result) => return result,
                Step::Fetch(next) => fetch = next,
            }
        }
        Err(VfsError::eio(format!(
            "something is still missing after {TRIES} tries"
        )))
    }

    /// Calls the core once. Waits for nothing but locks.
    fn step<T>(&self, call: &impl Fn(&Self) -> VfsResult<T>) -> Step<T> {
        let error = match call(self) {
            Ok(done) => return Step::Done(Ok(done)),
            Err(error) => error,
        };
        let Some(NotLocal { ino, missing }) = NotLocal::of(&error) else {
            return Step::Done(Err(error));
        };
        match (missing, self.states.node(ino)) {
            (Missing::Size, Some(Node::File(state))) => Step::Fetch(Fetch::Size(state)),
            (Missing::Target, Some(Node::Symlink(state))) => Step::Fetch(Fetch::Target(state)),
            // The node left the store meanwhile, or cannot be fetched.
            _ => Step::Done(Err(error)),
        }
    }
}
