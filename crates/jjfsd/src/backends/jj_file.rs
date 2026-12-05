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

//! A regular file of the workspace tree. Owner: package A5, then A6.
//!
//! * Records its file id, executable bit, size (from the tree entry, or
//!   `CasClient::stat_file` on the first `getattr`, so `stat` reads no content)
//!   and its origin path, which every read passes to jj-daemon.
//! * Clean: fetches the whole content once, on the first `read`, into memory or
//!   a staging file, and serves every later read from there, not one `ReadFile`
//!   per `read`. Contract note: provisional, part of the I/O-under-the-lock
//!   decision.
//! * Package A6: on the first write, truncate or chmod, the content moves to a
//!   staging file, which then serves every read and write.

use std::any::Any;
use std::path::PathBuf;
use std::time::SystemTime;

use core_vfs::backends::FileBackend;
use core_vfs::backends::FileDescriptor;
use core_vfs::error::VfsResult;
use core_vfs::fs_context::FsContext;
use core_vfs::types::BackendAttr;

use crate::cas::FileId;

/// Where a file's content is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JjFileState {
    /// Unchanged since the tree it came from.
    Clean {
        file_id: FileId,
        origin_path: String,
    },
    /// Changed locally; the content is in a staging file. `generation` is the
    /// workspace counter of the last mutation.
    Dirty { staging: PathBuf, generation: u64 },
}

/// A regular file of the workspace.
pub struct JjFile {
    state: JjFileState,
    executable: bool,
    /// Known size, if any (from the tree entry or `stat_file`).
    size: Option<u64>,
}

impl JjFile {
    /// A file from a tree entry.
    pub fn clean(
        file_id: FileId,
        origin_path: String,
        executable: bool,
        size: Option<u64>,
    ) -> Self {
        Self {
            state: JjFileState::Clean {
                file_id,
                origin_path,
            },
            executable,
            size,
        }
    }

    /// A file whose content is in `staging`, changed at `generation` (the
    /// workspace `gen` counter).
    pub fn dirty(staging: PathBuf, generation: u64, executable: bool) -> Self {
        Self {
            state: JjFileState::Dirty {
                staging,
                generation,
            },
            executable,
            size: None,
        }
    }

    pub fn state(&self) -> &JjFileState {
        &self.state
    }

    pub fn executable(&self) -> bool {
        self.executable
    }

    pub fn is_dirty(&self) -> bool {
        matches!(self.state, JjFileState::Dirty { .. })
    }

    /// The `gen` counter value of the last mutation; `None` while clean. Named
    /// `generation` because `gen` is a reserved word in Rust 2024.
    pub fn generation(&self) -> Option<u64> {
        match self.state {
            JjFileState::Dirty { generation, .. } => Some(generation),
            JjFileState::Clean { .. } => None,
        }
    }

    /// The path in the committed tree; `None` once dirty.
    pub fn origin_path(&self) -> Option<&str> {
        match &self.state {
            JjFileState::Clean { origin_path, .. } => Some(origin_path),
            JjFileState::Dirty { .. } => None,
        }
    }
}

impl FileBackend for JjFile {
    fn read(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let _ = (context, fh, offset, buffer, self.size);
        todo!("A5: JjFile::read")
    }

    fn write(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let _ = (context, fh, offset, data);
        todo!("A6: JjFile::write")
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let _ = context;
        todo!("A5: JjFile::getattr")
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        let _ = (context, fh, size, atime, mtime, ctime, perm);
        todo!("A6: JjFile::setattr")
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}
