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

//! In-memory file and symlink backends and a [`ChildFactory`] that makes
//! them. Owner: package A2.
//!
//! They stand in for the README's `RegularFile` (`FileSource::Local`) and
//! `SymlinkFile`, which are not in the code drop, so that `VirtualDirectory`
//! and vfs_core can be tested over a purely in-memory tree, including the
//! mount test of package A3. jjfsd uses its own backends instead.
//! Contract note: README silent on in-memory nodes; chosen by us.

use std::any::Any;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::SystemTime;

use crate::backends::DirectoryBackend;
use crate::backends::FileBackend;
use crate::backends::FileDescriptor;
use crate::backends::SymlinkBackend;
use crate::error::VfsError;
use crate::error::VfsErrorKind;
use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::types::BackendAttr;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::virtual_dir::ChildFactory;
use crate::virtual_dir::VirtualDirectory;

/// Bytes held in memory; stateless reads and writes.
pub struct MemoryFile {
    attr: BackendAttr,
    data: Vec<u8>,
}

impl MemoryFile {
    /// A file with `data` as content; `attr.size` is taken from `data`.
    pub fn new(mut attr: BackendAttr, data: Vec<u8>) -> Self {
        attr.size = data.len() as u64;
        Self { attr, data }
    }

    fn touch(&mut self, context: &FsContext<'_>) {
        let now = context.clock.now();
        self.attr.mtime = now;
        self.attr.ctime = now;
        self.attr.size = self.data.len() as u64;
    }

    /// Grows or shrinks to `len`, zero filling.
    fn resize(&mut self, len: u64) -> VfsResult<()> {
        let len = usize::try_from(len)
            .ok()
            .filter(|len| *len <= MAX_FILE_SIZE)
            .ok_or_else(|| {
                VfsError::new(VfsErrorKind::OutOfRange, "file too large").with_errno(libc::EFBIG)
            })?;
        self.data.resize(len, 0);
        Ok(())
    }
}

/// Upper bound on an in-memory file (these nodes are for tests and demos).
const MAX_FILE_SIZE: usize = 1 << 30;

fn checked_offset(offset: i64) -> VfsResult<usize> {
    usize::try_from(offset).map_err(|_negative| VfsError::invalid_argument("negative offset"))
}

impl FileBackend for MemoryFile {
    fn read(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let offset = checked_offset(offset)?;
        let Some(available) = self.data.get(offset..) else {
            return Ok(0);
        };
        let n = available.len().min(buffer.len());
        buffer[..n].copy_from_slice(&available[..n]);
        Ok(n)
    }

    fn write(
        &mut self,
        context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let offset = checked_offset(offset)?;
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len())
            .filter(|end| *end <= MAX_FILE_SIZE)
            .ok_or_else(|| {
                VfsError::new(VfsErrorKind::OutOfRange, "file too large").with_errno(libc::EFBIG)
            })?;
        if end > self.data.len() {
            self.data.resize(end, 0);
        }
        self.data[offset..end].copy_from_slice(data);
        self.touch(context);
        Ok(u32::try_from(data.len()).unwrap_or(u32::MAX))
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.attr)
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        let now = context.clock.now();
        if let Some(size) = size {
            self.resize(size)?;
            self.attr.size = size;
            self.attr.mtime = now;
        }
        if let Some(atime) = atime {
            self.attr.atime = atime;
        }
        if let Some(mtime) = mtime {
            self.attr.mtime = mtime;
        }
        if let Some(perm) = perm {
            self.attr.perm = perm;
        }
        self.attr.ctime = ctime.unwrap_or(now);
        Ok(self.attr)
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

/// A symlink whose target is held in memory.
pub struct MemorySymlink {
    target: OsString,
    attr: BackendAttr,
}

impl MemorySymlink {
    pub fn new(target: OsString) -> Self {
        let attr = BackendAttr {
            size: target.len() as u64,
            perm: 0o777,
            kind: FileType::Symlink,
            ..BackendAttr::default_for_file()
        };
        Self { target, attr }
    }
}

impl SymlinkBackend for MemorySymlink {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok(self.target.clone())
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.attr)
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        _size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        if let Some(atime) = atime {
            self.attr.atime = atime;
        }
        if let Some(mtime) = mtime {
            self.attr.mtime = mtime;
        }
        if let Some(perm) = perm {
            self.attr.perm = perm;
        }
        self.attr.ctime = ctime.unwrap_or_else(|| context.clock.now());
        Ok(self.attr)
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

/// Makes [`MemoryFile`], [`MemorySymlink`] and empty `VirtualDirectory`
/// children (which use this factory again).
#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryChildFactory;

impl MemoryChildFactory {
    pub fn new() -> Self {
        Self
    }
}

fn new_attr(context: &FsContext<'_>, kind: FileType, perm: u16) -> BackendAttr {
    let now = context.clock.now();
    BackendAttr {
        atime: now,
        mtime: now,
        ctime: now,
        perm,
        kind,
        ..BackendAttr::default_for_file()
    }
}

impl ChildFactory for MemoryChildFactory {
    fn new_file(
        &self,
        context: &FsContext<'_>,
        _ino: INodeNo,
        _name: &OsStr,
        kind: FileType,
        perm: u16,
        _rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        if kind != FileType::RegularFile {
            return Err(VfsError::unimplemented("only regular files are supported")
                .with_errno(libc::ENOTSUP));
        }
        Ok(Box::new(MemoryFile::new(
            new_attr(context, kind, perm),
            Vec::new(),
        )))
    }

    fn new_directory(
        &self,
        context: &FsContext<'_>,
        _ino: INodeNo,
        _name: &OsStr,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        Ok(Box::new(VirtualDirectory::new(
            new_attr(context, FileType::Directory, perm),
            Arc::new(MemoryChildFactory),
        )))
    }

    fn new_symlink(
        &self,
        context: &FsContext<'_>,
        _ino: INodeNo,
        _name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        let mut link = MemorySymlink::new(target.to_owned());
        let now = context.clock.now();
        link.attr.atime = now;
        link.attr.mtime = now;
        link.attr.ctime = now;
        Ok(Box::new(link))
    }
}
