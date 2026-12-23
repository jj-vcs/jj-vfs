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

//! A symlink of the workspace tree, for `core_vfs`.
//!
//! As for a file (see [`super::file`]): [`SymlinkState`] is what jjfsd knows,
//! `SymlinkBinding` answers the core from it and never waits. A target that
//! the tree entry does not say is fetched before `getattr`, which shows its
//! length, and before `readlink`.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::SymlinkBackend;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileType;

use super::Missing;
use super::NotLocal;
use super::directory::Times;
use super::inode_states::Registration;
use super::order::NodeGuard;
use super::order::NodeState;
use super::read_only;
use super::workspace::RequestSource;
use crate::cas::SymlinkId;

/// A symlink as its tree entry describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeSymlink {
    pub symlink_id: SymlinkId,
    /// Its path in the committed tree, which jj-daemon is asked with.
    pub origin_path: String,
    /// `None` when the tree entry does not say it.
    pub target: Option<String>,
}

/// The state of one symlink inode.
pub struct SymlinkState {
    inner: NodeState<Inner>,
}

/// What a symlink is.
enum Body {
    /// As in the tree.
    Tree(TreeSymlink),
    /// Made here or by an earlier jjfsd, with this target.
    Local(String),
}

struct Inner {
    body: Body,
    /// The clock at the first `getattr`, until a change sets them.
    times: Option<Times>,
    /// The time that is stored for after a restart.
    recorded: Option<SystemTime>,
    /// It has lost its name.
    unlinked: bool,
}

impl SymlinkState {
    /// `time` is the one that the symlink showed before a restart, if any.
    pub(super) fn new(tree: TreeSymlink, time: Option<SystemTime>) -> Self {
        Self::with(Body::Tree(tree), time)
    }

    /// A symlink that no tree has. It shows the clock, as one that was just
    /// made.
    pub(super) fn local(target: String) -> Self {
        Self::with(Body::Local(target), None)
    }

    fn with(body: Body, time: Option<SystemTime>) -> Self {
        Self {
            inner: NodeState::new(
                "symlink",
                Inner {
                    body,
                    times: time.map(Times::all),
                    recorded: time,
                    unlinked: false,
                },
            ),
        }
    }

    /// Asks jj-daemon for the target, unless it is known by now.
    pub(super) fn fetch_target(&self, source: &RequestSource<'_>) -> VfsResult<()> {
        let tree = match &self.lock()?.body {
            Body::Tree(tree) => tree.clone(),
            Body::Local(_) => return Ok(()),
        };
        if tree.target.is_some() {
            return Ok(());
        }
        let target = source.wait(source.cas.read_symlink(
            &source.workspace,
            &tree.origin_path,
            &tree.symlink_id,
        ))?;
        let mut inner = self.lock()?;
        if let Body::Tree(tree) = &mut inner.body
            && tree.target.is_none()
        {
            tree.target = Some(target?);
        }
        Ok(())
    }

    /// Its name is gone, so no time may be stored for it any more.
    pub(super) fn unlink(&self) -> VfsResult<()> {
        self.lock()?.unlinked = true;
        Ok(())
    }

    pub(super) fn is_unlinked(&self) -> VfsResult<bool> {
        Ok(self.lock()?.unlinked)
    }

    /// The entry that the symlink can be made from again, or `None`; as for a
    /// file.
    pub(super) fn made_again_from(&self) -> VfsResult<Option<TreeSymlink>> {
        let inner = self.lock()?;
        let Inner {
            body,
            times,
            recorded,
            unlinked,
        } = &*inner;
        let same = !unlinked && *times == recorded.map(Times::all);
        Ok(match body {
            Body::Tree(tree) => same.then(|| tree.clone()),
            Body::Local(_) => None,
        })
    }

    /// The time that is not stored yet, if any, and the entry it is for. Call
    /// [`Self::time_recorded`] once it is.
    pub(super) fn time_to_record(&self) -> VfsResult<Option<(TreeSymlink, SystemTime)>> {
        let inner = self.lock()?;
        let time = inner.times.map(|times| times.mtime);
        let Some(time) = time.filter(|time| inner.recorded != Some(*time)) else {
            return Ok(None);
        };
        Ok(match &inner.body {
            Body::Tree(tree) if !inner.unlinked => Some((tree.clone(), time)),
            Body::Tree(_) | Body::Local(_) => None,
        })
    }

    /// `time` is stored now. Returns whether it still may be. Otherwise it must
    /// go again.
    pub(super) fn time_recorded(&self, time: SystemTime) -> VfsResult<bool> {
        let mut inner = self.lock()?;
        inner.recorded = Some(time);
        Ok(!inner.unlinked)
    }

    fn lock(&self) -> VfsResult<NodeGuard<'_, Inner>> {
        self.inner.lock()
    }
}

/// The backend of a symlink inode.
pub(super) struct SymlinkBinding {
    state: Arc<SymlinkState>,
    /// Ends the inode's entry in `InodeStates` when the core drops the inode.
    registration: Registration,
}

impl SymlinkBinding {
    pub(super) fn new(state: Arc<SymlinkState>, registration: Registration) -> Self {
        Self {
            state,
            registration,
        }
    }

    fn target<'a>(&self, inner: &'a Inner) -> VfsResult<&'a str> {
        let tree = match &inner.body {
            Body::Local(target) => return Ok(target),
            Body::Tree(tree) => tree,
        };
        tree.target.as_deref().ok_or_else(|| {
            NotLocal::error(self.registration.ino(), Missing::Target, &tree.origin_path)
        })
    }
}

impl SymlinkBackend for SymlinkBinding {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok(self.target(&*self.state.lock()?)?.into())
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let mut inner = self.state.lock()?;
        let size = self.target(&inner)?.len() as u64;
        let now = || Times::all(context.clock.now());
        let times = *inner.times.get_or_insert_with(now);
        Ok(BackendAttr {
            size,
            blksize: 4096,
            atime: times.atime,
            mtime: times.mtime,
            ctime: times.ctime,
            perm: 0o777,
            kind: FileType::Symlink,
        })
    }

    /// Sets the times, for as long as this jjfsd serves the symlink. It has no
    /// mode of its own, and jj records neither.
    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        _size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        let states = self.registration.states();
        if states.is_none_or(|states| states.overlay().is_none()) {
            return Err(read_only());
        }
        {
            let mut inner = self.state.lock()?;
            let now = context.clock.now();
            let times = inner.times.get_or_insert_with(|| Times::all(now));
            times.atime = atime.unwrap_or(times.atime);
            times.mtime = mtime.unwrap_or(times.mtime);
            times.ctime = ctime.unwrap_or(now);
        }
        self.getattr(context)
    }
}
