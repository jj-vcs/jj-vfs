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

//! What a checkout does to a file.

use std::path::PathBuf;
use std::sync::Arc;

use core_vfs::core_vfs::clock::Clock;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs_reimpl::types::INodeNo;

use super::FileState;
use super::Inner;
use super::TreeFile;
use crate::core_backends::change::Prepared;
use crate::overlay::Overlay;

impl Inner {
    /// Whether a request fetches content or the size, or waits for one that
    /// does.
    pub(super) fn is_awaited(&self) -> bool {
        self.fetching
            .as_ref()
            .is_some_and(|fetching| Arc::strong_count(fetching) > 1)
    }
}

impl FileState {
    /// Makes this the file `tree`. Its own bytes, if any, are deleted. Returns
    /// whether a request was waiting for other content: it goes on with this
    /// one. `all` has the content of `tree`, if somebody has fetched it: a
    /// change finds it for as long as that is held.
    pub(in super::super) fn retire(
        &self,
        tree: TreeFile,
        all: Option<&Arc<Prepared>>,
    ) -> VfsResult<bool> {
        let mut inner = self.lock()?;
        let awaited = inner.is_awaited();
        let old = inner.tree();
        let same = old.is_some_and(|old| old.file_id == tree.file_id);
        if inner.has_moved_since(&tree) {
            // It was for the old path.
            inner.failed = None;
        }
        let TreeFile {
            file_id,
            origin_path,
            executable,
            size,
        } = tree;
        inner.file.retire(file_id, origin_path, executable, size);
        if !same {
            inner.content_replaced();
            if let Some(all) = all {
                all.becomes(inner.version);
                inner.prepared = Arc::downgrade(all);
            }
        }
        Ok(awaited && !same)
    }

    /// See [`crate::local_file::LocalFile::become_overlay`].
    pub(in super::super) fn become_overlay(
        &self,
        clock: &dyn Clock,
        overlay: &Overlay,
        data: PathBuf,
        ino: INodeNo,
    ) -> VfsResult<u16> {
        let mut inner = self.lock()?;
        let perm = inner.file.become_overlay(clock, overlay, data, ino);
        inner.content_replaced();
        Ok(perm)
    }

    /// Ends the requests that wait for content of the tree, with `EIO`, which
    /// stands for a moment. Returns the path of the file; `None` if nobody
    /// waits.
    pub(in super::super) fn end_waits(&self) -> VfsResult<Option<String>> {
        let mut inner = self.lock()?;
        let Some(tree) = inner.tree().filter(|_| inner.is_awaited()) else {
            return Ok(None);
        };
        let (version, prepared) = (inner.version, inner.prepared.upgrade());
        inner.content_replaced();
        // It is the same content, so what is here of it for a change stays.
        if let Some(prepared) = prepared.filter(|prepared| prepared.is_of(version)) {
            prepared.becomes(inner.version);
        }
        let error = VfsError::eio("a checkout ended the read of this file");
        // For whoever came before now, changes too.
        let now = inner.begin_fetch();
        inner.fail_waits(now, error);
        Ok(Some(tree.origin_path))
    }
}
