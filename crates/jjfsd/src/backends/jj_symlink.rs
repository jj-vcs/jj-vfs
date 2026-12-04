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

use core_vfs::backends::SymlinkBackend;
use core_vfs::error::VfsError;
use core_vfs::error::VfsResult;
use core_vfs::fs_context::FsContext;
use core_vfs::types::BackendAttr;
use core_vfs::types::FileType;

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
        }
    }

    pub fn local(target: String, generation: u64) -> Self {
        Self {
            state: JjSymlinkState::Local { target, generation },
            time: None,
        }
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
        let time = *self.time.get_or_insert_with(|| context.clock.now());
        Ok(BackendAttr {
            size,
            blksize: 4096,
            atime: time,
            mtime: time,
            ctime: time,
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
        // here dirties it; the times only show in this call's answer.
        let _ = (size, perm);
        let mut attr = self.getattr(context)?;
        attr.atime = atime.unwrap_or(attr.atime);
        attr.mtime = mtime.unwrap_or(attr.mtime);
        attr.ctime = ctime.unwrap_or(attr.ctime);
        Ok(attr)
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}
