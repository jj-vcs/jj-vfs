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
//! * Clean: fetches the whole content once, on the first `read`, into memory,
//!   and serves every later read from there, not one `ReadFile` per `read`. The
//!   last `release` drops it again. Contract note: provisional, part of the
//!   I/O-under-the-lock decision.
//! * On the first write, truncate or change of the executable bit, the content
//!   moves to a staging file, which then serves every read and write (see
//!   `write`).

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs::backends::FileBackend;
use core_vfs::backends::FileDescriptor;
use core_vfs::error::VfsError;
use core_vfs::error::VfsResult;
use core_vfs::fs_context::FsContext;
use core_vfs::types::BackendAttr;
use core_vfs::types::FileType;

use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::WorkspaceRef;

mod write;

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
    /// The whole content of a clean file, fetched by the first `read`.
    content: Option<Vec<u8>>,
    /// Synthetic timestamp for every time field: the clock at the first
    /// `getattr`, then fixed.
    time: Option<SystemTime>,
    /// Local changes to attributes, and the upload pin (package A6).
    local: write::LocalAttrs,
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
            content: None,
            time: None,
            local: write::LocalAttrs::default(),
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
            content: None,
            time: None,
            local: write::LocalAttrs::default(),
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

/// The `CasClient` and the served workspace, from the context's extensions.
fn cas_and_workspace<'a>(
    context: &'a FsContext<'_>,
) -> VfsResult<(&'a Arc<dyn CasClient>, &'a WorkspaceRef)> {
    Ok((
        context.extensions.require::<Arc<dyn CasClient>>()?,
        context.extensions.require::<WorkspaceRef>()?,
    ))
}

impl JjFile {
    /// The content of a clean file; the first call fetches all of it with one
    /// `ReadFile`, later calls reuse it. A failed fetch is not remembered.
    fn clean_content(&mut self, context: &FsContext<'_>) -> VfsResult<&[u8]> {
        if self.content.is_none() {
            let JjFileState::Clean {
                file_id,
                origin_path,
            } = &self.state
            else {
                return Err(VfsError::internal("content of a dirty file"));
            };
            let (cas, workspace) = cas_and_workspace(context)?;
            let content =
                context.block_on(cas.read_file(workspace, origin_path, file_id, 0, None))?;
            self.size = Some(content.len() as u64);
            self.content = Some(content);
        }
        Ok(self.content.as_deref().unwrap_or_default())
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
        let _ = fh;
        let offset = usize::try_from(offset)
            .map_err(|_| VfsError::invalid_argument("negative read offset"))?;
        let JjFileState::Clean { .. } = &self.state else {
            return self.read_dirty(offset, buffer);
        };
        let content = self.clean_content(context)?;
        let Some(rest) = content.get(offset..) else {
            return Ok(0);
        };
        let n = rest.len().min(buffer.len());
        buffer[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }

    fn write(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let _ = fh;
        self.write_local(context, offset, data)
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return self.dirty_attr(context);
        };
        let size = match (self.size, &self.content) {
            (Some(size), _) => size,
            (None, Some(content)) => content.len() as u64,
            (None, None) => {
                let (cas, workspace) = cas_and_workspace(context)?;
                let size = context.block_on(cas.stat_file(workspace, origin_path, file_id))?;
                self.size = Some(size);
                size
            }
        };
        let time = *self.time.get_or_insert_with(|| context.clock.now());
        Ok(self.local.apply(BackendAttr {
            size,
            blksize: 4096,
            atime: time,
            mtime: time,
            ctime: time,
            perm: if self.executable { 0o755 } else { 0o644 },
            kind: FileType::RegularFile,
        }))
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
        let _ = fh;
        self.setattr_local(context, size, atime, mtime, ctime, perm)
    }

    /// vfs_core calls this when the last handle closes. A clean file drops
    /// the content its first read cached, so a tree-wide `grep` does not keep
    /// every file in memory; the next open fetches it again.
    fn release(
        &mut self,
        _context: &FsContext<'_>,
        _file_descriptor: FileDescriptor,
    ) -> VfsResult<()> {
        if !self.is_dirty() {
            self.content = None;
        }
        Ok(())
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}
