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

use crate::cas::CasClient;
use crate::cas::SymlinkId;
use crate::cas::WorkspaceRef;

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
        Self {
            state: JjSymlinkState::Local { target, generation },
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

    /// Makes this symlink a local one with no generation: an overlay entry.
    /// Needs the target loaded ([`Self::load_target`]).
    pub fn become_overlay(&mut self) {
        if let Some(target) = self.target().map(str::to_owned) {
            self.state = JjSymlinkState::Local {
                target,
                generation: crate::classify::OVERLAY_GENERATION,
            };
        }
    }

    /// Gives a symlink that stopped being an overlay entry the real
    /// generation `generation`. Does nothing for any other symlink.
    pub fn heal_generation(&mut self, generation: u64) {
        if let JjSymlinkState::Local {
            generation: own, ..
        } = &mut self.state
            && *own == crate::classify::OVERLAY_GENERATION
        {
            *own = generation;
        }
    }

    /// Makes this local symlink an overlay entry (an ignored one): it takes
    /// no generation any more. Returns its target; `None` for a symlink from
    /// the tree, which stays as it is.
    pub fn demote_to_overlay(&mut self) -> Option<String> {
        let JjSymlinkState::Local { target, generation } = &mut self.state else {
            return None;
        };
        *generation = crate::classify::OVERLAY_GENERATION;
        Some(target.clone())
    }

    /// The target of a clean symlink, read now if the tree did not inline it;
    /// `None` when it cannot be read.
    pub fn clean_target(&mut self, context: &FsContext<'_>) -> Option<String> {
        SymlinkBackend::getattr(self, context).ok()?;
        self.target().map(str::to_owned)
    }

    /// Makes this clean symlink an overlay entry: its target, read now if
    /// the tree did not inline it, is what the overlay keeps, and the
    /// committed tree keeps its own copy. Returns the target; `None` for a
    /// symlink that is not clean or whose target cannot be read.
    pub fn demote_clean_to_overlay(&mut self, context: &FsContext<'_>) -> Option<String> {
        if !matches!(self.state, JjSymlinkState::Clean { .. }) {
            return None;
        }
        SymlinkBackend::getattr(self, context).ok()?;
        let JjSymlinkState::Clean { target, .. } = &self.state else {
            return None;
        };
        let target = target.clone()?;
        self.state = JjSymlinkState::Local {
            target: target.clone(),
            generation: crate::classify::OVERLAY_GENERATION,
        };
        Some(target)
    }

    pub fn state(&self) -> &JjSymlinkState {
        &self.state
    }

    pub fn is_dirty(&self) -> bool {
        matches!(self.state, JjSymlinkState::Local { .. })
    }

    /// The `gen` counter value of its creation; `None` while clean.
    pub fn generation(&self) -> Option<u64> {
        match self.state {
            JjSymlinkState::Local { generation, .. } => Some(generation),
            JjSymlinkState::Clean { .. } => None,
        }
    }

    /// The target, if known without a call.
    pub fn target(&self) -> Option<&str> {
        match &self.state {
            JjSymlinkState::Clean { target, .. } => target.as_deref(),
            JjSymlinkState::Local { target, .. } => Some(target),
        }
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
            let cas = context.extensions.require::<Arc<dyn CasClient>>()?;
            let workspace = context.extensions.require::<WorkspaceRef>()?;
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
            times.put_symlink(path, id, mtime);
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
