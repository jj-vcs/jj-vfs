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

//! A symlink of the workspace tree. Owner: package A5, then A6.
//!
//! The target comes from the tree entry or `CasClient::read_symlink`, called
//! with the symlink's origin path.

use std::any::Any;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;

use crate::cas::SymlinkId;

/// Where a symlink comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JjSymlinkState {
    /// From a tree entry; `target` is `None` until read.
    Clean {
        symlink_id: SymlinkId,
        origin_path: String,
        target: Option<String>,
    },
    /// Created locally at `generation` (the workspace `gen` counter).
    Local { target: String, generation: u64 },
}

impl JjSymlinkState {
    /// Makes this symlink a local one with no generation: an overlay entry.
    /// Does nothing while its target is not loaded.
    pub fn become_overlay(&mut self) {
        if let Some(target) = self.target().map(str::to_owned) {
            *self = Self::Local {
                target,
                generation: crate::classify::OVERLAY_GENERATION,
            };
        }
    }

    /// Gives a symlink that stopped being an overlay entry the real
    /// generation `generation`. Does nothing for any other symlink.
    pub fn heal_generation(&mut self, generation: u64) {
        if let Self::Local {
            generation: own, ..
        } = self
            && *own == crate::classify::OVERLAY_GENERATION
        {
            *own = generation;
        }
    }

    pub fn is_dirty(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    /// The `gen` counter value of its creation; `None` while clean.
    pub fn generation(&self) -> Option<u64> {
        match self {
            Self::Local { generation, .. } => Some(*generation),
            Self::Clean { .. } => None,
        }
    }

    /// The target, if known without a call.
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::Clean { target, .. } => target.as_deref(),
            Self::Local { target, .. } => Some(target),
        }
    }
}

/// A symlink of the workspace.
pub struct JjSymlink {
    state: JjSymlinkState,
    /// Synthetic timestamp for every time field: the clock at the first
    /// `getattr`, then fixed.
    time: Option<SystemTime>,
    /// Times set with `setattr` (atime, mtime, ctime). jj records none of
    /// them, but the kernel may show them for the whole attribute timeout,
    /// so `getattr` must keep answering them.
    set_times: [Option<SystemTime>; 3],
    /// The mtime last stored in `clean_times` for a clean symlink.
    recorded: Option<SystemTime>,
}

impl JjSymlink {
    pub fn clean(symlink_id: SymlinkId, origin_path: String, target: Option<String>) -> Self {
        Self {
            state: JjSymlinkState::Clean {
                symlink_id,
                origin_path,
                target,
            },
            time: None,
            set_times: [None; 3],
            recorded: None,
        }
    }

    pub fn local(target: String, generation: u64) -> Self {
        Self::with(JjSymlinkState::Local { target, generation })
    }

    pub(super) fn with(state: JjSymlinkState) -> Self {
        Self {
            state,
            time: None,
            set_times: [None; 3],
            recorded: None,
        }
    }

    /// The target, read from jj-daemon if the tree did not inline it, for
    /// [`Self::become_overlay`].
    pub fn load_target(&mut self, context: &FsContext<'_>) -> VfsResult<String> {
        self.getattr(context)?;
        self.target()
            .map(str::to_owned)
            .ok_or_else(|| VfsError::internal("symlink target not loaded"))
    }

    pub fn state(&self) -> &JjSymlinkState {
        &self.state
    }

    pub(super) fn state_mut(&mut self) -> &mut JjSymlinkState {
        &mut self.state
    }

    /// See [`JjSymlinkState::become_overlay`].
    pub fn become_overlay(&mut self) {
        self.state.become_overlay();
    }

    /// See [`JjSymlinkState::is_dirty`].
    pub fn is_dirty(&self) -> bool {
        self.state.is_dirty()
    }

    /// See [`JjSymlinkState::generation`].
    pub fn generation(&self) -> Option<u64> {
        self.state.generation()
    }

    /// See [`JjSymlinkState::target`].
    pub fn target(&self) -> Option<&str> {
        self.state.target()
    }

    /// The path in the committed tree; `None` for a local symlink.
    pub fn origin_path(&self) -> Option<&str> {
        match &self.state {
            JjSymlinkState::Clean { origin_path, .. } => Some(origin_path),
            JjSymlinkState::Local { .. } => None,
        }
    }
}

impl SymlinkBackend for JjSymlink {
    fn readlink(&self) -> VfsResult<OsString> {
        // `readlink` has no context, so a target that the tree did not inline
        // is fetched by `getattr`, which the kernel's lookup always runs first.
        self.target()
            .map(OsString::from)
            .ok_or_else(|| VfsError::internal("symlink target not loaded; getattr comes first"))
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        if let JjSymlinkState::Clean {
            symlink_id,
            origin_path,
            target: target @ None,
        } = &mut self.state
        {
            let (cas, workspace) = crate::overlay::jj_daemon(context)?;
            *target =
                Some(context.block_on(cas.read_symlink(workspace, origin_path, symlink_id))?);
        }
        let size = self.target().map_or(0, |target| target.len() as u64);
        // A clean symlink shows the time it showed before a restart, while
        // its path still has the same symlink id (see `clean_times`).
        let times = context
            .extensions
            .get::<Arc<crate::overlay::Overlay>>()
            .map(|overlay| overlay.clean_times());
        let clean = match &self.state {
            JjSymlinkState::Clean {
                symlink_id,
                origin_path,
                ..
            } => times.map(|times| (times, origin_path.as_str(), symlink_id)),
            JjSymlinkState::Local { .. } => None,
        };
        let time = match (self.time, clean) {
            (Some(time), _) => time,
            (None, Some((times, path, id))) => {
                let remembered = times.get_symlink(path, id);
                self.recorded = remembered;
                remembered.unwrap_or_else(|| context.clock.now())
            }
            (None, None) => context.clock.now(),
        };
        self.time = Some(time);
        let [atime, mtime, ctime] = self.set_times;
        let mtime = mtime.unwrap_or(time);
        // What a restart must show again: the mtime, once per change.
        if let Some((times, path, id)) = clean
            && self.recorded != Some(mtime)
        {
            times.put_symlink_again(path, id, self.recorded, mtime);
            self.recorded = Some(mtime);
        }
        Ok(BackendAttr {
            size,
            blksize: 4096,
            atime: atime.unwrap_or(time),
            mtime,
            ctime: ctime.unwrap_or(time),
            perm: 0o777,
            kind: FileType::Symlink,
        })
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        // jj records neither times nor permissions of a symlink, so nothing
        // here dirties it; the times are kept in memory only.
        let _ = (size, perm);
        let [old_atime, old_mtime, old_ctime] = self.set_times;
        let changed = atime.is_some() || mtime.is_some();
        self.set_times = [
            atime.or(old_atime),
            mtime.or(old_mtime),
            ctime
                .or_else(|| changed.then(|| context.clock.now()))
                .or(old_ctime),
        ];
        self.getattr(context)
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}
