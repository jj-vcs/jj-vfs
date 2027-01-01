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

//! Shared in-memory [`VfsCore`] test harness (`TestVfs` and `VfsPaths`).

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::core_vfs::backends::InMemoryDirectoryBackend;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_observer::FsObserver;
use crate::core_vfs::fs_observer::FsObservers;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::op_context::OpContext;
use crate::core_vfs::test_fs_context::TestFsContext;
use crate::core_vfs::tests::support::vfs_stubs::ManualClock;
use crate::core_vfs::tests::support::vfs_stubs::ObservedEvent;
use crate::core_vfs::tests::support::vfs_stubs::RecordingObserver;
use crate::core_vfs::types::FileAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::types::RenameFlags;
use crate::core_vfs::vfs_core::LookupResult;
use crate::core_vfs::vfs_core::VfsCore;

const START_EPOCH_SECS: u64 = 1_700_000_000;

/// Directory entry returned by [`TestVfs::readdir_page`] as `(ino,
/// next_offset, kind, name)`.
pub type ReaddirEntry = (InodeId, u64, FileType, OsString);

/// Self-contained in-memory [`VfsCore`] harness built on [`TestFsContext`] for
/// verifying multi-operation POSIX invariants.
///
/// Methods directly on [`TestVfs`] are inode-based wrappers around individual
/// [`VfsCore`] calls (no hidden path lookups or handle opens). For multi-step
/// path-based helpers rooted at `/`, use [`TestVfs::paths`].
pub struct TestVfs {
    fs_ctx: TestFsContext,
    clock: Arc<ManualClock>,
    events: Arc<Mutex<Vec<ObservedEvent>>>,
    core: VfsCore,
    default_op: OpContext,
}

impl TestVfs {
    pub fn new() -> Self {
        Self::with_observers(false, Vec::new())
    }

    /// Creates a [`TestVfs`] whose recording observer requests path resolution
    /// on observed operations.
    pub fn with_paths() -> Self {
        Self::with_observers(true, Vec::new())
    }

    /// Creates a [`TestVfs`] that notifies `observers` in order, followed by
    /// the built-in recording observer behind [`TestVfs::take_events`] (which
    /// requests paths if `request_paths`).
    pub fn with_observers(request_paths: bool, observers: Vec<Arc<dyn FsObserver>>) -> Self {
        let start = UNIX_EPOCH + Duration::from_secs(START_EPOCH_SECS);
        let clock = Arc::new(ManualClock::new(start));
        let fs_ctx = TestFsContext::new().with_clock(Arc::clone(&clock) as _);
        let default_op = fs_ctx.op_context();

        fs_ctx.inode_store().store_inode(Inode::new(
            &default_op.user,
            InodeId::ROOT,
            vec![],
            InodeKind::Directory {
                backend: Box::new(InMemoryDirectoryBackend::new(InodeId::ROOT, 0o755, start)),
            },
            FileType::Directory,
        ));

        let (recording_observer, events) = RecordingObserver::new(request_paths);
        let observers = Arc::new(FsObservers::new(
            observers
                .into_iter()
                .chain([Arc::new(recording_observer) as Arc<dyn FsObserver>])
                .collect(),
        ));
        let core = VfsCore::new(
            fs_ctx.runtime().clone(),
            Arc::clone(fs_ctx.clock()),
            Arc::clone(fs_ctx.inode_store()),
            Arc::clone(fs_ctx.extensions()),
            observers,
        );

        Self {
            fs_ctx,
            clock,
            events,
            core,
            default_op,
        }
    }

    /// Returns a mount-rooted (`/...`) path-based view over this VFS.
    pub fn paths(&self) -> VfsPaths<'_> {
        VfsPaths { vfs: self }
    }

    /// Returns the underlying [`VfsCore`] for calls whose error result is
    /// under test (helpers on [`TestVfs`] panic on error).
    pub fn core(&self) -> &VfsCore {
        &self.core
    }

    /// Returns the default [`OpContext`] to pass to [`TestVfs::core`] calls.
    pub fn op(&self) -> &OpContext {
        &self.default_op
    }

    /// Advances the filesystem clock (fixed until advanced) by `secs` and
    /// returns the new time.
    pub fn advance_clock(&self, secs: u64) -> SystemTime {
        self.clock.advance(Duration::from_secs(secs))
    }

    pub fn take_events(&self) -> Vec<ObservedEvent> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }

    pub fn clear_events(&self) {
        self.events.lock().unwrap().clear();
    }

    /// Returns the current `open_count` of a live (linked or still-open) file
    /// inode. Do not call after releasing the last handle of an unlinked inode.
    pub fn open_count(&self, ino: InodeId) -> u32 {
        let arc = self.fs_ctx.inode_store().get_inode(ino).unwrap();
        let inode = arc.lock().unwrap();
        match &inode.inode_kind {
            InodeKind::File { open_count, .. } => *open_count,
            _ => panic!("expected file inode {ino}"),
        }
    }

    pub fn mkdir(&self, parent: InodeId, name: impl AsRef<OsStr>) -> InodeId {
        self.core
            .mkdir(&self.default_op, parent, name.as_ref(), 0o755)
            .expect("mkdir must succeed")
            .attr
            .ino
    }

    pub fn rmdir(&self, parent: InodeId, name: impl AsRef<OsStr>) {
        self.core
            .rmdir(&self.default_op, parent, name.as_ref())
            .expect("rmdir must succeed");
    }

    pub fn opendir(&self, ino: InodeId) -> FileHandle {
        self.core
            .opendir(&self.default_op, ino, OpenFlags::new(libc::O_RDONLY))
            .expect("opendir must succeed")
            .directory_handle
    }

    /// Returns up to `limit` entries (including `.` and `..`) of directory
    /// `ino` starting after readdir `offset`, as `(ino, next_offset, kind,
    /// name)` tuples.
    pub fn readdir_page(
        &self,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        limit: usize,
    ) -> Vec<ReaddirEntry> {
        let mut entries = Vec::new();
        self.core
            .readdir(
                &self.default_op,
                ino,
                fh,
                offset,
                &mut |child, next_offset, kind, name| {
                    if entries.len() >= limit {
                        return true;
                    }
                    entries.push((child, next_offset, kind, name.to_os_string()));
                    false
                },
            )
            .expect("readdir must succeed");
        entries
    }

    pub fn releasedir(&self, ino: InodeId, fh: FileHandle) {
        self.core
            .releasedir(&self.default_op, ino, fh)
            .expect("releasedir must succeed");
    }

    pub fn mknod(&self, parent: InodeId, name: impl AsRef<OsStr>) -> InodeId {
        self.core
            .mknod(&self.default_op, parent, name.as_ref(), 0o644)
            .expect("mknod must succeed")
            .attr
            .ino
    }

    pub fn lookup(&self, parent: InodeId, name: impl AsRef<OsStr>) -> LookupResult {
        self.core
            .lookup(&self.default_op, parent, name.as_ref())
            .expect("lookup must succeed")
    }

    pub fn getattr(&self, ino: InodeId) -> FileAttr {
        self.core
            .getattr(&self.default_op, ino)
            .expect("getattr must succeed")
            .attr
    }

    pub fn open(&self, ino: InodeId, flags: i32) -> FileHandle {
        self.core
            .open(&self.default_op, ino, OpenFlags::new(flags))
            .expect("open must succeed")
            .fh
    }

    pub fn open_rw(&self, ino: InodeId) -> FileHandle {
        self.open(ino, libc::O_RDWR)
    }

    pub fn read_all(&self, ino: InodeId, fh: FileHandle) -> Vec<u8> {
        let mut out = Vec::new();
        let mut offset = 0u64;
        loop {
            let chunk = self
                .core
                .read(&self.default_op, ino, fh, offset, 4096)
                .expect("read must succeed");
            if chunk.is_empty() {
                break;
            }
            offset += chunk.len() as u64;
            out.extend_from_slice(&chunk);
        }
        out
    }

    pub fn write(&self, ino: InodeId, fh: FileHandle, offset: u64, data: impl AsRef<[u8]>) {
        let bytes = data.as_ref();
        let written = self
            .core
            .write(&self.default_op, ino, fh, offset, bytes)
            .expect("write must succeed");
        assert_eq!(written as usize, bytes.len());
    }

    pub fn release(&self, ino: InodeId, fh: FileHandle) {
        self.core
            .release(&self.default_op, ino, fh)
            .expect("release must succeed");
    }

    pub fn unlink(&self, parent: InodeId, name: impl AsRef<OsStr>) {
        self.core
            .unlink(&self.default_op, parent, name.as_ref())
            .expect("unlink must succeed");
    }

    pub fn link(&self, ino: InodeId, new_parent: InodeId, new_name: impl AsRef<OsStr>) {
        self.core
            .link(&self.default_op, ino, new_parent, new_name.as_ref())
            .expect("link must succeed");
    }

    pub fn symlink(
        &self,
        parent: InodeId,
        name: impl AsRef<OsStr>,
        target: impl AsRef<OsStr>,
    ) -> InodeId {
        self.core
            .symlink(&self.default_op, parent, name.as_ref(), target.as_ref())
            .expect("symlink must succeed")
            .attr
            .ino
    }

    pub fn readlink(&self, ino: InodeId) -> OsString {
        self.core
            .readlink(&self.default_op, ino)
            .expect("readlink must succeed")
    }

    pub fn rename(
        &self,
        from_parent: InodeId,
        from_name: impl AsRef<OsStr>,
        to_parent: InodeId,
        to_name: impl AsRef<OsStr>,
    ) {
        self.try_rename(
            from_parent,
            from_name,
            to_parent,
            to_name,
            RenameFlags::empty(),
        )
        .expect("rename must succeed");
    }

    pub fn try_rename(
        &self,
        from_parent: InodeId,
        from_name: impl AsRef<OsStr>,
        to_parent: InodeId,
        to_name: impl AsRef<OsStr>,
        flags: RenameFlags,
    ) -> VfsResult<()> {
        self.core.rename(
            &self.default_op,
            from_parent,
            from_name.as_ref(),
            to_parent,
            to_name.as_ref(),
            flags,
        )
    }

    pub fn readdir_names(&self, dir_ino: InodeId) -> Vec<OsString> {
        let mut names = Vec::new();
        self.core
            .readdir(
                &self.default_op,
                dir_ino,
                FileHandle::new(0),
                0,
                &mut |_, _, _, name| {
                    if name != OsStr::new(".") && name != OsStr::new("..") {
                        names.push(name.to_os_string());
                    }
                    false
                },
            )
            .expect("readdir must succeed");
        names.sort();
        names
    }
}

/// Mount-rooted (`/...`) path-based helpers over a [`TestVfs`].
///
/// Unlike methods on [`TestVfs`], helpers here may perform multiple underlying
/// [`VfsCore`] operations (such as walking or creating parent directories and
/// opening/releasing handles).
#[derive(Clone, Copy)]
pub struct VfsPaths<'a> {
    vfs: &'a TestVfs,
}

impl VfsPaths<'_> {
    /// Resolves an absolute mount-rooted path (must start with `/`) from
    /// [`InodeId::ROOT`], panicking if any component is missing.
    pub fn ino(&self, path: &str) -> InodeId {
        let mut current = InodeId::ROOT;
        for component in split_abs_path(path) {
            match self.vfs.lookup(current, component) {
                LookupResult::Found(entry) => current = entry.attr.ino,
                LookupResult::NotFound { .. } => {
                    panic!("path '{path}' missing component '{component}'")
                }
            }
        }
        current
    }

    /// Creates missing parent directories and writes `content` to an absolute
    /// mount-rooted `path` (must start with `/`), truncating if the file
    /// already exists, and returns the file's [`InodeId`] with its handle
    /// closed.
    pub fn write_file(&self, path: &str, content: impl AsRef<[u8]>) -> InodeId {
        assert!(
            !path.ends_with('/'),
            "write_file path must not end with '/': '{path}'"
        );
        let components = split_abs_path(path);
        let (&file_name, parent_parts) = components
            .split_last()
            .expect("write_file path must name a file under '/'");

        let mut parent = InodeId::ROOT;
        for dir_name in parent_parts {
            parent = match self.vfs.lookup(parent, dir_name) {
                LookupResult::Found(entry) => entry.attr.ino,
                LookupResult::NotFound { .. } => self.vfs.mkdir(parent, dir_name),
            };
        }

        let bytes = content.as_ref();
        match self.vfs.lookup(parent, file_name) {
            LookupResult::Found(entry) => {
                let ino = entry.attr.ino;
                let fh = self.vfs.open(ino, libc::O_WRONLY | libc::O_TRUNC);
                if !bytes.is_empty() {
                    self.vfs.write(ino, fh, 0, bytes);
                }
                self.vfs.release(ino, fh);
                ino
            }
            LookupResult::NotFound { .. } => {
                let ino = self.vfs.mknod(parent, file_name);
                if !bytes.is_empty() {
                    let fh = self.vfs.open(ino, libc::O_WRONLY);
                    self.vfs.write(ino, fh, 0, bytes);
                    self.vfs.release(ino, fh);
                }
                ino
            }
        }
    }

    /// Opens an absolute mount-rooted `path` (must start with `/`) read-only,
    /// reads all bytes, and releases the handle.
    pub fn read_file(&self, path: &str) -> Vec<u8> {
        assert!(
            !path.ends_with('/'),
            "read_file path must not end with '/': '{path}'"
        );
        let ino = self.ino(path);
        let fh = self.vfs.open(ino, libc::O_RDONLY);
        let data = self.vfs.read_all(ino, fh);
        self.vfs.release(ino, fh);
        data
    }
}

fn split_abs_path(path: &str) -> Vec<&str> {
    assert!(
        path.starts_with('/'),
        "VFS path must be absolute (start with '/'): '{path}'"
    );
    let components: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    assert!(
        !components.iter().any(|&c| c == "." || c == ".."),
        "VFS path must not contain '.' or '..': '{path}'"
    );
    components
}
