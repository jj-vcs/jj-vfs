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
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::MutexGuard;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::SymlinkBackend;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;

use super::Missing;
use super::NotLocal;
use super::directory::Times;
use super::inode_states::Registration;
use super::order::NodeGuard;
use super::order::NodeState;
use super::read_only;
use super::workspace::RequestSource;
use crate::cas::SymlinkId;
use crate::nodes::JjSymlinkState;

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

struct Inner {
    /// Clean for as long as it is the tree's.
    symlink: JjSymlinkState,
    /// The clock at the first `getattr`, until a change sets them.
    times: Option<Times>,
    /// The time that is stored for after a restart.
    recorded: Option<SystemTime>,
    /// It has lost its name.
    unlinked: bool,
    /// The directory it is in and its name there, for one that no tree has.
    place: Option<Place>,
}

pub(super) type Place = (InodeId, String);

impl Inner {
    /// The entry of the tree that this is; `None` for one that no tree has.
    fn tree(&self) -> Option<TreeSymlink> {
        match &self.symlink {
            JjSymlinkState::Clean {
                symlink_id,
                origin_path,
                target,
            } => Some(TreeSymlink {
                symlink_id: symlink_id.clone(),
                origin_path: origin_path.clone(),
                target: target.clone(),
            }),
            JjSymlinkState::Local { .. } => None,
        }
    }

    /// The place, the target and the time of one that no tree has, once
    /// somebody saw it, and while it has a name.
    fn new_shown(&self) -> Option<(&Place, &str, SystemTime)> {
        let target = match &self.symlink {
            JjSymlinkState::Clean { target, .. } => target.as_deref(),
            JjSymlinkState::Local { target, .. } => Some(target.as_str()),
        };
        let time = self.times.filter(|_| !self.unlinked)?.mtime;
        Some((self.place.as_ref()?, target?, time))
    }
}

impl SymlinkState {
    /// `time` is the one that the symlink showed before a restart, if any.
    pub(super) fn new(tree: TreeSymlink, time: Option<SystemTime>) -> Self {
        let TreeSymlink {
            symlink_id,
            origin_path,
            target,
        } = tree;
        let symlink = JjSymlinkState::Clean {
            symlink_id,
            origin_path,
            target,
        };
        Self::with(symlink, time, None)
    }

    /// A symlink that no tree has, made by the change `generation`. It shows
    /// the clock, as one that was just made.
    pub(super) fn local(target: String, generation: u64, place: Place) -> Self {
        Self::new_at(place, JjSymlinkState::Local { target, generation }, None)
    }

    /// One that no tree has at `place`. `time` as in [`Self::new`].
    pub(super) fn new_at(place: Place, symlink: JjSymlinkState, time: Option<SystemTime>) -> Self {
        Self::with(symlink, time, Some(place))
    }

    fn with(symlink: JjSymlinkState, time: Option<SystemTime>, place: Option<Place>) -> Self {
        Self {
            inner: NodeState::new(
                "symlink",
                Inner {
                    symlink,
                    times: time.map(Times::all),
                    recorded: time,
                    unlinked: false,
                    place,
                },
            ),
        }
    }

    /// Asks jj-daemon for the target, unless it is known by now.
    pub(super) fn fetch_target(&self, source: &RequestSource<'_>) -> VfsResult<()> {
        let Some(tree) = self.lock()?.tree() else {
            return Ok(());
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
        if let JjSymlinkState::Clean { target: known, .. } = &mut inner.symlink
            && known.is_none()
        {
            *known = Some(target?);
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
            symlink: _,
            times,
            recorded,
            unlinked,
            // Who asks looks whether the directory has it from the tree.
            place: _,
        } = &*inner;
        let same = !unlinked && *times == recorded.map(Times::all);
        Ok(inner.tree().filter(|_| same))
    }

    pub(super) fn locked(&self) -> VfsResult<impl DerefMut<Target = JjSymlinkState>> {
        Ok(self
            .lock()?
            .part(|inner| &inner.symlink, |inner| &mut inner.symlink))
    }

    /// See [`NodeState::turn_to_store`].
    pub(super) fn turn_to_store(&self) -> MutexGuard<'_, ()> {
        self.inner.turn_to_store()
    }

    /// The time that is not stored yet, if any, and the entry it is for; as for
    /// a file. Call [`Self::time_recorded`] once it is.
    pub(super) fn time_to_record(&self) -> VfsResult<Option<(TreeSymlink, SystemTime)>> {
        let mut inner = self.lock()?;
        let time = inner.times.map(|times| times.mtime);
        let Some(time) = time.filter(|time| inner.recorded != Some(*time)) else {
            return Ok(None);
        };
        let tree = inner.tree();
        let tree = tree.filter(|_| !inner.unlinked && inner.place.is_none());
        if tree.is_some() {
            inner.recorded = None;
        }
        Ok(tree.map(|tree| (tree, time)))
    }

    /// `time` is stored now. Returns whether it still may be. Otherwise it must
    /// go again.
    pub(super) fn time_recorded(&self, time: SystemTime) -> VfsResult<bool> {
        let mut inner = self.lock()?;
        inner.recorded = Some(time);
        Ok(!inner.unlinked)
    }

    /// A rename gave it the name `name` in `dir`, and takes what is stored of
    /// it along. A restart brings one of a tree back where it was.
    pub(super) fn set_place(&self, dir: InodeId, name: &str) -> VfsResult<()> {
        if let Some(place) = &mut self.lock()?.place {
            *place = (dir, name.to_owned());
        }
        Ok(())
    }

    /// As [`Self::time_to_record`], for one that no tree has, with its place
    /// and its target.
    pub(super) fn new_to_record(&self) -> VfsResult<Option<(Place, String, SystemTime)>> {
        let mut inner = self.lock()?;
        let new = inner.new_shown();
        let new = new.filter(|(.., time)| inner.recorded != Some(*time));
        let new = new.map(|(place, target, time)| (place.clone(), target.to_owned(), time));
        if new.is_some() {
            inner.recorded = None;
        }
        Ok(new)
    }

    /// The target and the time that it shows, whether that is stored or not,
    /// for one that no tree has.
    pub(super) fn new_shown(&self) -> VfsResult<Option<(String, SystemTime)>> {
        let inner = self.lock()?;
        let new = inner.new_shown();
        Ok(new.map(|(_, target, time)| (target.to_owned(), time)))
    }

    /// `time` is stored now for `place`. Returns whether it still may be.
    pub(super) fn new_recorded(&self, place: &Place, time: SystemTime) -> VfsResult<bool> {
        let mut inner = self.lock()?;
        let same = inner.place.as_ref() == Some(place)
            && inner.times.is_some_and(|times| times.mtime == time)
            && !inner.unlinked;
        if same {
            inner.recorded = Some(time);
        }
        Ok(same)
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
        match &inner.symlink {
            JjSymlinkState::Clean {
                target: None,
                origin_path,
                ..
            } => Err(NotLocal::error(
                self.registration.ino(),
                Missing::Target,
                origin_path,
            )),
            JjSymlinkState::Clean {
                target: Some(target),
                ..
            }
            | JjSymlinkState::Local { target, .. } => Ok(target),
        }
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
