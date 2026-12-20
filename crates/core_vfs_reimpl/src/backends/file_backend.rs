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

//! Backend trait and open-handle types for regular file inodes.
//!
//! Status: contract; change it only through Bogdan.

use std::any::Any;
use std::time::SystemTime;

use crate::error::VfsError;
use crate::error::VfsResult;
use crate::filesystem::BackingFile;
use crate::fs_context::FsContext;
use crate::types::BackendAttr;
use crate::types::FileHandle;
use crate::types::OpenFlags;

/// Handle returned by [`FileBackend::open`] identifying how subsequent I/O
/// operations access an opened file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileDescriptor {
    /// For files without a backing file on the underlying filesystem.
    /// Callers must invoke [`FileBackend::read`] and [`FileBackend::write`],
    /// except that a read served by [`FileBackend::read_fetched`] skips
    /// `read`.
    Stateless,

    /// For files backed by the underlying filesystem.
    ///
    /// Transitional wrapper carrying a platform-native file handle value so
    /// the transport layer can access or pass through the backing descriptor
    /// directly without going through [`FileBackend::read`] /
    /// [`FileBackend::write`].
    NativeHandle(FileHandle),
}

/// Result returned by [`FileBackend::open`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenResult {
    /// Descriptor representing the opened file instance.
    pub fd: FileDescriptor,
    /// Whether the kernel may cache this file's contents.
    pub can_cache: bool,
}

/// A fetch that a read needs and that vfs_core runs without the store lock
/// (see `locking`, "I/O under the lock"): made by [`FileBackend::read_fetch`]
/// under the lock, run without it, and its result handed to
/// [`FileBackend::read_fetched`] under the lock again.
pub struct ReadFetch(Box<FetchFn>);

type FetchFn = dyn FnOnce(&FsContext<'_>) -> Box<dyn Any>;

impl ReadFetch {
    pub fn new(fetch: impl FnOnce(&FsContext<'_>) -> Box<dyn Any> + 'static) -> Self {
        Self(Box::new(fetch))
    }

    /// Runs the fetch; the caller holds no store lock.
    pub fn run(self, context: &FsContext<'_>) -> Box<dyn Any> {
        (self.0)(context)
    }
}

/// Backend trait representing a single file in the virtual filesystem.
pub trait FileBackend: Send {
    /// Reads bytes starting at `offset` into `buffer`, returning the byte count
    /// read.
    fn read(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize>;

    /// A fetch that a read of up to `len` bytes at `offset` needs and that
    /// may run without the store lock, so that other requests go on while it
    /// waits; `None` does the whole read in [`Self::read`] under the lock.
    /// The fetch must read only what its own inputs name (for jjfsd, content
    /// by file id): the file may change before its result comes back.
    /// Default: `None`.
    fn read_fetch(
        &mut self,
        _context: &FsContext<'_>,
        _offset: i64,
        _len: usize,
    ) -> Option<ReadFetch> {
        None
    }

    /// Serves a read at `offset` into `buffer` (the length given to
    /// [`Self::read_fetch`]) from the result of this file's fetch, after
    /// checking under the lock that the file is still what the fetch read.
    /// `None`: it is not, and nothing was kept; a fetch error is dropped too,
    /// as it may concern content the file no longer has. vfs_core then calls
    /// [`Self::read`]. vfs_core asks for a fetch only before the first byte
    /// of a reply, so nothing copied earlier mixes with the new content.
    /// Default: `None`.
    fn read_fetched(
        &mut self,
        _context: &FsContext<'_>,
        _fetched: Box<dyn Any>,
        _offset: i64,
        _buffer: &mut [u8],
    ) -> VfsResult<Option<usize>> {
        Ok(None)
    }

    /// Writes `data` starting at `offset`, returning the byte count written.
    fn write(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32>;

    /// Returns the current backend-owned attributes for this file.
    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr>;

    /// Applies attribute updates and returns the resulting attributes.
    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr>;

    /// Opens the file with `flags` and returns its [`OpenResult`].
    fn open(&mut self, _context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpenResult> {
        Ok(OpenResult {
            fd: FileDescriptor::Stateless,
            can_cache: true,
        })
    }

    /// A local file that may back an open of this file with `flags` (FUSE
    /// passthrough), called by [`Filesystem::backing_file`] after a
    /// successful [`Self::open`] or create. The contract is [`BackingFile`]'s.
    /// Default: none, the standard path.
    ///
    /// [`Filesystem::backing_file`]: crate::filesystem::Filesystem::backing_file
    fn backing_file(&mut self, _context: &FsContext<'_>, _flags: OpenFlags) -> Option<BackingFile> {
        None
    }

    /// An offer of [`Self::backing_file`] was not used (the kernel refused
    /// the file; the open is served by `read` and `write`). Called once per
    /// such offer. Default: nothing.
    fn backing_file_unused(&mut self, _context: &FsContext<'_>) {}

    /// Releases a previously opened [`FileDescriptor`].
    ///
    /// Note: transports such as FUSE invoke `release` asynchronously, meaning
    /// callers will not observe returned errors directly; propagating errors is
    /// still recommended to aid debugging.
    fn release(
        &mut self,
        _context: &FsContext<'_>,
        _file_descriptor: FileDescriptor,
    ) -> VfsResult<()> {
        Ok(())
    }

    /// Puts the bytes written so far on stable storage (`fsync`).
    /// `datasync` asks only for the content and the size (`fdatasync`), not
    /// the other attributes. Runs under the store lock (see `locking`). The
    /// default does nothing: right for a backend with nothing of its own to
    /// persist (content held elsewhere, or in-memory test nodes).
    fn fsync(
        &mut self,
        _context: &FsContext<'_>,
        _fh: FileDescriptor,
        _datasync: bool,
    ) -> VfsResult<()> {
        Ok(())
    }

    /// Manipulates allocated disk space for the range `[offset, offset +
    /// length)`.
    fn fallocate(
        &mut self,
        _context: &FsContext<'_>,
        _fh: FileDescriptor,
        _offset: u64,
        _length: u64,
        _mode: i32,
    ) -> VfsResult<()> {
        Err(VfsError::unimplemented("Not supported"))
    }

    /// Computes or retrieves the content digest string for this file.
    fn get_digest(&mut self, _context: &FsContext<'_>) -> VfsResult<String> {
        Err(VfsError::unimplemented("Not supported"))
    }

    /// Snapshots a file located in the scratch directory to local CAS.
    /// Default implementation is a no-op for backends that do not use local
    /// scratch storage.
    fn snapshot_local_file(&mut self) -> VfsResult<()> {
        Ok(())
    }

    /// Returns the backend's saved state, encoded by the backend itself, if
    /// supported. The bytes are opaque to the filesystem.
    fn to_persisted_backend(&self) -> Option<Vec<u8>> {
        None
    }

    /// Returns `(mode, atime_ns, mtime_ns, ctime_ns)` for persistence if
    /// available.
    fn get_persisted_metadata(&self) -> Option<(u32, u64, u64, u64)> {
        None
    }

    /// The file lost its last name for good (an unlink, or a rename over it,
    /// that will not be rolled back) and no handle is open, so its content
    /// can never be read again. Called once, by vfs_core, at the removal or
    /// at the last release after it. The default does nothing.
    fn gone(&mut self, _context: &FsContext<'_>) {}

    /// A rename gave the file another name or parent (also when it replaces
    /// a file, and for both entries of an exchange). Called by vfs_core after
    /// the move succeeded, not for a move it rolls back. The default does
    /// nothing.
    fn moved(&mut self, _context: &FsContext<'_>) {}

    /// Returns true if this file has unpersisted/dirty modifications that need
    /// to be snapshotted to local CAS when closed.
    fn is_dirty(&self) -> bool {
        false
    }

    /// The concrete backend, so a product can reach its own backend types
    /// behind `dyn` (for example jjfsd's snapshot walk). Default: not
    /// exposed. README silent; chosen by us.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }

    /// Mutable form of `as_any`.
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }
}
