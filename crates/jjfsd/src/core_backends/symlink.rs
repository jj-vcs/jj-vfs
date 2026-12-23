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
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::SymlinkBackend;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileType;

use super::Missing;
use super::NotLocal;
use super::inode_states::Registration;
use super::read_only;
use super::workspace::ObjectSource;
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
    inner: Mutex<Inner>,
}

struct Inner {
    tree: TreeSymlink,
    /// Every time field: the clock at the first `getattr`, then fixed.
    time: Option<SystemTime>,
    /// The time that is stored for after a restart.
    recorded: Option<SystemTime>,
}

impl SymlinkState {
    /// `time` is the one that the symlink showed before a restart, if any.
    pub(super) fn new(tree: TreeSymlink, time: Option<SystemTime>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                tree,
                time,
                recorded: time,
            }),
        }
    }

    /// Asks jj-daemon for the target, unless it is known by now.
    pub(super) fn fetch_target(&self, source: &ObjectSource) -> VfsResult<()> {
        let tree = self.lock()?.tree.clone();
        if tree.target.is_some() {
            return Ok(());
        }
        let target = source.fetch(source.cas.read_symlink(
            &source.workspace,
            &tree.origin_path,
            &tree.symlink_id,
        ))?;
        let mut inner = self.lock()?;
        if inner.tree.target.is_none() {
            inner.tree.target = Some(target?);
        }
        Ok(())
    }

    /// The time that is not stored yet, if any, and the entry it is for. Call
    /// [`Self::time_recorded`] once it is.
    pub(super) fn time_to_record(&self) -> VfsResult<Option<(TreeSymlink, SystemTime)>> {
        let inner = self.lock()?;
        let Some(time) = inner.time.filter(|time| inner.recorded != Some(*time)) else {
            return Ok(None);
        };
        Ok(Some((inner.tree.clone(), time)))
    }

    /// `time` is stored now.
    pub(super) fn time_recorded(&self, time: SystemTime) -> VfsResult<()> {
        self.lock()?.recorded = Some(time);
        Ok(())
    }

    /// As for a file: a panic under the lock fails the symlink from then on.
    fn lock(&self) -> VfsResult<MutexGuard<'_, Inner>> {
        self.inner
            .lock()
            .map_err(|_poisoned| VfsError::internal("a symlink's state was left half-changed"))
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
        inner.tree.target.as_deref().ok_or_else(|| {
            NotLocal::error(
                self.registration.ino(),
                Missing::Target,
                &inner.tree.origin_path,
            )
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
        let time = *inner.time.get_or_insert_with(|| context.clock.now());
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
        _context: &FsContext<'_>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(read_only())
    }
}
