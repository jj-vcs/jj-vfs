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

//! Mutable in-memory [`FileBackend`] implementation.

use std::time::SystemTime;

use crate::core_vfs::backends::FileBackend;
use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::backends::OpenResult;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::OpenAccessMode;
use crate::core_vfs::types::OpenFlags;

/// Mutable, stateless [`FileBackend`] backed by an in-memory byte buffer.
///
/// Suitable for pure in-memory filesystems, virtual files, and transport-free
/// VFS tests without OS file descriptors. All descriptors returned by
/// [`FileBackend::open`] are [`FileDescriptor::Stateless`]; passing a
/// [`FileDescriptor::NativeHandle`] fails with `EINVAL`.
pub struct InMemoryFile {
    content: Vec<u8>,
    attributes: BackendAttr,
}

impl InMemoryFile {
    /// Creates an empty [`InMemoryFile`] with `atime`, `mtime`, and `ctime`
    /// set to `now` and `perm` masked to the lower 12 POSIX mode bits
    /// (`0o7777`).
    pub fn new(mode: u32, now: SystemTime) -> Self {
        Self::with_content(Vec::new(), mode, now)
    }

    /// Creates an [`InMemoryFile`] initialized with `content`, `atime`/`mtime`/
    /// `ctime` set to `now`, and `perm` masked to `0o7777`.
    pub fn with_content(content: Vec<u8>, mode: u32, now: SystemTime) -> Self {
        Self::with_metadata(content, (mode & 0o7777) as u16, now, now, now)
    }

    /// Creates an [`InMemoryFile`] with explicit `content`, permission bits
    /// (masked to `0o7777`), and timestamps (`kind` is always
    /// [`FileType::RegularFile`]).
    pub fn with_metadata(
        content: Vec<u8>,
        perm: u16,
        atime: SystemTime,
        mtime: SystemTime,
        ctime: SystemTime,
    ) -> Self {
        let attributes = BackendAttr {
            size: content.len() as u64,
            blksize: 4096,
            atime,
            mtime,
            ctime,
            perm: perm & 0o7777,
            kind: FileType::RegularFile,
        };
        Self {
            content,
            attributes,
        }
    }

    /// Returns the file's current bytes.
    pub fn content(&self) -> &[u8] {
        &self.content
    }

    /// Returns the file's current [`BackendAttr`].
    pub fn attributes(&self) -> BackendAttr {
        self.attributes
    }

    fn resize_content(&mut self, new_len: usize) -> VfsResult<()> {
        if let Some(additional) = new_len.checked_sub(self.content.len()) {
            self.content
                .try_reserve(additional)
                .map_err(|err| VfsError::from_errno(libc::ENOSPC).with_source(err))?;
        }
        self.content.resize(new_len, 0);
        Ok(())
    }
}

fn reject_native_handle(fh: Option<FileDescriptor>) -> VfsResult<()> {
    if let Some(FileDescriptor::NativeHandle(_)) = fh {
        return Err(VfsError::from_errno(libc::EINVAL));
    }
    Ok(())
}

fn validate_len(len: u64) -> VfsResult<usize> {
    let Ok(len_isize) = isize::try_from(len) else {
        return Err(VfsError::from_errno(libc::EINVAL));
    };
    let Ok(len_usize) = usize::try_from(len_isize) else {
        return Err(VfsError::from_errno(libc::EINVAL));
    };
    Ok(len_usize)
}

impl FileBackend for InMemoryFile {
    fn open(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpenResult> {
        let is_writable = matches!(
            flags.access_mode(),
            OpenAccessMode::WriteOnly | OpenAccessMode::ReadWrite
        );
        if flags.contains(libc::O_TRUNC) && is_writable {
            self.content.clear();
            self.attributes.size = 0;
            let now = context.clock.now();
            self.attributes.mtime = now;
            self.attributes.ctime = now;
        }
        Ok(OpenResult {
            fd: FileDescriptor::Stateless,
            can_cache: true,
        })
    }

    fn release(
        &mut self,
        _context: &FsContext<'_>,
        file_descriptor: FileDescriptor,
    ) -> VfsResult<()> {
        reject_native_handle(Some(file_descriptor))
    }

    fn read(
        &mut self,
        _context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        reject_native_handle(fh)?;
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
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        reject_native_handle(fh)?;
        let Ok(offset) = usize::try_from(offset) else {
            return Err(VfsError::from_errno(libc::EINVAL));
        };
        let Ok(written) = u32::try_from(data.len()) else {
            return Err(VfsError::from_errno(libc::EINVAL));
        };
        if data.is_empty() {
            return Ok(0);
        }
        let Some(end) = offset.checked_add(data.len()) else {
            return Err(VfsError::from_errno(libc::EINVAL));
        };
        if isize::try_from(end).is_err() {
            return Err(VfsError::from_errno(libc::EINVAL));
        }
        if end > self.content.len() {
            self.resize_content(end)?;
        }
        self.content[offset..end].copy_from_slice(data);
        self.attributes.size = self.content.len() as u64;
        let now = context.clock.now();
        self.attributes.mtime = now;
        self.attributes.ctime = now;
        Ok(written)
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.attributes)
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
        reject_native_handle(fh)?;
        let validated_size = match size {
            Some(new_size) => Some((new_size, validate_len(new_size)?)),
            None => None,
        };

        // Resize before mutating metadata so allocation failures leave state
        // untouched.
        if let Some((new_size, new_len)) = validated_size {
            self.resize_content(new_len)?;
            self.attributes.size = new_size;
        }

        let now = context.clock.now();
        let mut changed = validated_size.is_some();

        if let Some(new_perm) = perm {
            self.attributes.perm = new_perm & 0o7777;
            changed = true;
        }
        if let Some(new_atime) = atime {
            self.attributes.atime = new_atime;
            changed = true;
        }
        if let Some(new_mtime) = mtime {
            self.attributes.mtime = new_mtime;
            changed = true;
        } else if validated_size.is_some() {
            // POSIX truncate updates mtime even when size is unchanged, unless
            // an explicit mtime was supplied in the same setattr call.
            self.attributes.mtime = now;
        }

        if let Some(new_ctime) = ctime {
            self.attributes.ctime = new_ctime;
        } else if changed {
            self.attributes.ctime = now;
        }

        Ok(self.attributes)
    }

    fn fallocate(
        &mut self,
        context: &FsContext<'_>,
        fh: FileDescriptor,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> VfsResult<()> {
        reject_native_handle(Some(fh))?;
        if mode != 0 {
            return Err(VfsError::unimplemented("unsupported fallocate mode"));
        }
        if length == 0 || i64::try_from(offset).is_err() || i64::try_from(length).is_err() {
            return Err(VfsError::from_errno(libc::EINVAL));
        }
        let Some(end_u64) = offset.checked_add(length) else {
            return Err(VfsError::from_errno(libc::EINVAL));
        };
        let end = validate_len(end_u64)?;

        let now = context.clock.now();
        if end > self.content.len() {
            self.resize_content(end)?;
            self.attributes.size = self.content.len() as u64;
            self.attributes.mtime = now;
        }
        self.attributes.ctime = now;
        Ok(())
    }
}
