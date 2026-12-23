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

//! A regular file of the workspace tree, for `core_vfs`.
//!
//! * [`FileState`] is what jjfsd knows of the file. There is one per inode,
//!   however many names and handles the inode has. The inode's backend owns it;
//!   everyone else borrows it through [`InodeStates::file`], without the inode
//!   lock.
//! * `FileBinding` is the backend: it answers the core from the state and never
//!   waits for jj-daemon (see [`super`]). It holds no content yet, so a read
//!   before the end of the file always fails, never with a short read: the
//!   kernel takes that for the end of the file.
//! * Read-only: every change fails with `EROFS`.
//!
//! [`InodeStates::file`]: super::InodeStates::file

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::FileBackend;
use core_vfs::core_vfs::backends::FileDescriptor;
use core_vfs::core_vfs::backends::OpenResult;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::OpenAccessMode;
use core_vfs::core_vfs::types::OpenFlags;

use super::Missing;
use super::NotLocal;
use super::inode_states::Registration;
use super::read_only;
use super::workspace::ObjectSource;
use crate::cas::FileId;

/// A file as its tree entry describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeFile {
    pub file_id: FileId,
    /// Its path in the committed tree, which every read passes to jj-daemon.
    pub origin_path: String,
    pub executable: bool,
    /// `None` when the tree entry does not say it.
    pub size: Option<u64>,
}

/// The state of one file inode.
pub struct FileState {
    inner: Mutex<Inner>,
}

struct Inner {
    tree: TreeFile,
    /// Counts the replacements of `tree`. What was fetched for one version is
    /// never used for another.
    version: u64,
    /// Every time field: the clock at the first `getattr`, then fixed.
    time: Option<SystemTime>,
}

impl FileState {
    pub(super) fn new(tree: TreeFile) -> Self {
        Self {
            inner: Mutex::new(Inner {
                tree,
                version: 0,
                time: None,
            }),
        }
    }

    /// The tree entry the content comes from.
    pub fn tree_file(&self) -> VfsResult<TreeFile> {
        Ok(self.lock()?.tree.clone())
    }

    /// Asks jj-daemon for the size, unless it is known by now. An answer for
    /// content that was replaced meanwhile is dropped, a failure too: the
    /// caller asks the core again and finds what is missing then.
    pub(super) fn fetch_size(&self, source: &ObjectSource) -> VfsResult<()> {
        let (tree, version) = {
            let inner = self.lock()?;
            if inner.tree.size.is_some() {
                return Ok(());
            }
            (inner.tree.clone(), inner.version)
        };
        let size = source.fetch(source.cas.stat_file(
            &source.workspace,
            &tree.origin_path,
            &tree.file_id,
        ));
        let mut inner = self.lock()?;
        if inner.version == version && inner.tree.size.is_none() {
            inner.tree.size = Some(size?);
        }
        Ok(())
    }

    /// Gives the file other content, as a checkout will.
    #[cfg(test)]
    pub(super) fn replace(&self, tree: TreeFile) {
        let mut inner = self.lock().unwrap();
        inner.tree = tree;
        inner.version += 1;
    }

    /// A panic under the lock may have left half a change, so the file fails
    /// from then on.
    fn lock(&self) -> VfsResult<MutexGuard<'_, Inner>> {
        self.inner
            .lock()
            .map_err(|_poisoned| VfsError::internal("a file's state was left half-changed"))
    }
}

/// The backend of a file inode.
pub(super) struct FileBinding {
    state: Arc<FileState>,
    /// Ends the inode's entry in `InodeStates` when the core drops the inode.
    registration: Registration,
}

impl FileBinding {
    pub(super) fn new(state: Arc<FileState>, registration: Registration) -> Self {
        Self {
            state,
            registration,
        }
    }

    fn lacks(&self, missing: Missing, tree: &TreeFile) -> VfsError {
        NotLocal::error(self.registration.ino(), missing, &tree.origin_path)
    }
}

impl FileBackend for FileBinding {
    fn read(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let offset = u64::try_from(offset)
            .map_err(|_negative| VfsError::invalid_argument("negative read offset"))?;
        let inner = self.state.lock()?;
        if buffer.is_empty() || inner.tree.size.is_some_and(|size| offset >= size) {
            return Ok(0);
        }
        Err(self.lacks(Missing::Content, &inner.tree))
    }

    fn write(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _offset: i64,
        _data: &[u8],
    ) -> VfsResult<u32> {
        Err(read_only())
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let mut inner = self.state.lock()?;
        let Some(size) = inner.tree.size else {
            return Err(self.lacks(Missing::Size, &inner.tree));
        };
        let time = *inner.time.get_or_insert_with(|| context.clock.now());
        Ok(BackendAttr {
            size,
            blksize: 4096,
            atime: time,
            mtime: time,
            ctime: time,
            perm: if inner.tree.executable { 0o755 } else { 0o644 },
            kind: FileType::RegularFile,
        })
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(read_only())
    }

    fn open(&mut self, _context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpenResult> {
        if flags.access_mode() != OpenAccessMode::ReadOnly || flags.contains(libc::O_TRUNC) {
            return Err(read_only());
        }
        Ok(OpenResult {
            fd: FileDescriptor::Stateless,
            // Nothing invalidates the kernel's pages yet.
            can_cache: false,
        })
    }
}
