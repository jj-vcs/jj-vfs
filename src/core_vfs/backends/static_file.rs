// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Read-only in-memory [`FileBackend`] implementation.

use std::time::SystemTime;

use crate::core_vfs::backends::FileBackend;
use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::types::BackendAttr;

/// Read-only [`FileBackend`] backed by an in-memory byte buffer.
// TODO: add a copy-on-write variant that spills to disk on write.
pub struct StaticFile {
    content: Vec<u8>,
    attributes: BackendAttr,
}

impl StaticFile {
    /// Creates a read-only (`0o444`) [`StaticFile`] serving `content`.
    pub fn new(content: Vec<u8>) -> Self {
        let mut attributes = BackendAttr::default_for_file();
        attributes.perm = 0o444;
        attributes.size = content.len() as u64;
        Self {
            content,
            attributes,
        }
    }
}

impl FileBackend for StaticFile {
    fn read(
        &mut self,
        _context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        if let Some(FileDescriptor::NativeHandle(_)) = fh {
            return Err(VfsError::from_errno(libc::EINVAL));
        }
        let Ok(offset) = usize::try_from(offset) else {
            return Err(VfsError::from_errno(libc::EINVAL));
        };
        if offset >= self.content.len() {
            return Ok(0);
        }
        let len = buffer.len().min(self.content.len() - offset);
        buffer[..len].copy_from_slice(&self.content[offset..offset + len]);
        Ok(len)
    }

    fn write(
        &mut self,
        _context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        _offset: i64,
        _data: &[u8],
    ) -> VfsResult<u32> {
        if let Some(FileDescriptor::NativeHandle(_)) = fh {
            return Err(VfsError::from_errno(libc::EINVAL));
        }
        Err(VfsError::from_errno(libc::EPERM))
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.attributes)
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        if let Some(FileDescriptor::NativeHandle(_)) = fh {
            return Err(VfsError::from_errno(libc::EINVAL));
        }
        Err(VfsError::from_errno(libc::EPERM))
    }
}
