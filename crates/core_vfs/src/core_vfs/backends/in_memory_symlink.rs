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

//! In-memory [`SymlinkBackend`] implementation.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::time::SystemTime;

use crate::core_vfs::backends::SymlinkBackend;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileType;

/// In-memory [`SymlinkBackend`] storing a target path and POSIX metadata.
pub struct InMemorySymlink {
    target: OsString,
    attributes: BackendAttr,
}

impl InMemorySymlink {
    /// Creates an [`InMemorySymlink`] pointing to `target` with default `0o777`
    /// permissions and `mtime` set to `now`.
    pub fn new(target: impl Into<OsString>, now: SystemTime) -> Self {
        // TODO: handle {a, c}time attributes properly.
        Self::with_metadata(
            target,
            0o777,
            SystemTime::UNIX_EPOCH,
            now,
            SystemTime::UNIX_EPOCH,
        )
    }

    /// Creates an [`InMemorySymlink`] with explicit permission bits and
    /// timestamps.
    ///
    /// `kind` is always [`FileType::Symlink`], `size` is derived from
    /// `target.len()`, and `perm` is masked to the lower 12 POSIX mode bits
    /// (`0o7777`).
    pub fn with_metadata(
        target: impl Into<OsString>,
        perm: u16,
        atime: SystemTime,
        mtime: SystemTime,
        ctime: SystemTime,
    ) -> Self {
        let target = target.into();
        let attributes = BackendAttr {
            size: target.len() as u64,
            blksize: 0,
            atime,
            mtime,
            ctime,
            perm: perm & 0o7777,
            kind: FileType::Symlink,
        };

        Self { target, attributes }
    }

    /// Returns the symlink's target path.
    pub fn target(&self) -> &OsStr {
        &self.target
    }

    /// Returns the symlink's backend attributes.
    pub fn attributes(&self) -> BackendAttr {
        self.attributes
    }
}

impl SymlinkBackend for InMemorySymlink {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok(self.target.clone())
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.attributes)
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        if perm.is_some() {
            return Err(
                VfsError::permission_denied("cannot set permissions on symlink")
                    .with_errno(libc::EPERM),
            );
        }

        self.attributes.atime = atime.unwrap_or(self.attributes.atime);
        self.attributes.mtime = mtime.unwrap_or(self.attributes.mtime);
        self.attributes.ctime = ctime.unwrap_or(self.attributes.ctime);

        Ok(self.attributes)
    }
}
