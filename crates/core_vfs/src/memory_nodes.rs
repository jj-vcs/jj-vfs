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
use std::time::SystemTime;

use crate::backends::DirectoryBackend;
use crate::backends::FileBackend;
use crate::backends::FileDescriptor;
use crate::backends::SymlinkBackend;
use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::types::BackendAttr;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::virtual_dir::ChildFactory;

/// Bytes held in memory; stateless reads and writes.
pub struct MemoryFile {
    attr: BackendAttr,
    data: Vec<u8>,
}

impl MemoryFile {
    /// A file with `data` as content; `attr.size` is taken from `data`.
    pub fn new(attr: BackendAttr, data: Vec<u8>) -> Self {
        Self { attr, data }
    }
}

impl FileBackend for MemoryFile {
    fn read(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let _ = (context, fh, offset, buffer, &self.data);
        todo!("A2: MemoryFile")
    }

    fn write(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let _ = (context, fh, offset, data);
        todo!("A2: MemoryFile")
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let _ = (context, &self.attr);
        todo!("A2: MemoryFile")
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
        todo!("A2: MemoryFile")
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
}

impl MemorySymlink {
    pub fn new(target: OsString) -> Self {
        Self { target }
    }
}

impl SymlinkBackend for MemorySymlink {
    fn readlink(&self) -> VfsResult<OsString> {
        let _ = &self.target;
        todo!("A2: MemorySymlink")
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let _ = context;
        todo!("A2: MemorySymlink")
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
        let _ = (context, size, atime, mtime, ctime, perm);
        todo!("A2: MemorySymlink")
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

impl ChildFactory for MemoryChildFactory {
    fn new_file(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        let _ = (context, ino, name, kind, perm, rdev);
        todo!("A2: MemoryChildFactory")
    }

    fn new_directory(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        let _ = (context, ino, name, perm);
        todo!("A2: MemoryChildFactory")
    }

    fn new_symlink(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        let _ = (context, ino, name, target);
        todo!("A2: MemoryChildFactory")
    }
}
