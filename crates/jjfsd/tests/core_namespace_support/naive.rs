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

//! Backends that let the core edit names with no transaction around it: the
//! in-memory directory of the core, whose edits and attribute updates can be
//! made to fail. They show what the unchanged dispatcher does on such errors.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::DirectoryBackend;
use core_vfs::core_vfs::backends::FileBackend;
use core_vfs::core_vfs::backends::FileDescriptor;
use core_vfs::core_vfs::backends::InMemoryDirectoryBackend;
use core_vfs::core_vfs::backends::OpenResult;
use core_vfs::core_vfs::backends::OpendirResult;
use core_vfs::core_vfs::backends::ReaddirCallback;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::fs_observer::FsObserver;
use core_vfs::core_vfs::fs_observer::FsObservers;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::inode_store::InodeStore;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::test_fs_context::TestFsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::VfsCore;

use super::errno;

pub type FindHook = Box<dyn FnOnce() + Send>;

/// Failures shared by the directories of one [`Naive`].
#[derive(Default)]
pub struct Faults {
    /// `add_child` fails with `EIO` once this many more have succeeded.
    pub adds_left: Mutex<Option<usize>>,
    pub setattr: AtomicBool,
    /// How many times `add_child` failed.
    pub failed_adds: AtomicUsize,
    /// Runs once, after the next `find_name_by_inode` found its name.
    pub after_find: Mutex<Option<FindHook>>,
    /// What the next `mknod` puts behind its new inode.
    pub next_file: Mutex<Option<Box<dyn FileBackend>>>,
}

struct NaiveDir {
    inner: InMemoryDirectoryBackend,
    faults: Arc<Faults>,
}

impl DirectoryBackend for NaiveDir {
    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool> {
        self.inner.is_empty(context)
    }

    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>> {
        self.inner.lookup(context, name)
    }

    fn find_name_by_inode(
        &mut self,
        context: &FsContext<'_>,
        child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        let found = self.inner.find_name_by_inode(context, child);
        let hook = self.faults.after_find.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        found
    }

    fn opendir(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.inner.opendir(context, flags)
    }

    fn releasedir(&mut self, context: &FsContext<'_>, handle: FileHandle) -> VfsResult<()> {
        self.inner.releasedir(context, handle)
    }

    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        handle: FileHandle,
        parent: InodeId,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.inner.readdir(context, handle, parent, offset, reply)
    }

    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: OsString,
        child: InodeId,
        kind: FileType,
    ) -> VfsResult<()> {
        match self.faults.adds_left.lock().unwrap().as_mut() {
            Some(0) => {
                self.faults.failed_adds.fetch_add(1, Ordering::SeqCst);
                return Err(errno(libc::EIO));
            }
            Some(left) => *left -= 1,
            None => {}
        }
        self.inner.add_child(context, name, child, kind)
    }

    fn remove_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<Option<InodeId>> {
        self.inner.remove_child(context, name)
    }

    fn mknod(&mut self, context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId> {
        let ino = self.inner.mknod(context, name, mode)?;
        if let Some(file) = self.faults.next_file.lock().unwrap().take() {
            let inode = context.inode_store.get_inode(ino).unwrap();
            inode.lock().unwrap().inode_kind = InodeKind::File {
                backend: file,
                open_count: 0,
            };
        }
        Ok(ino)
    }

    fn mkdir(&mut self, context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId> {
        self.inner.mkdir(context, name, mode)
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.inner.getattr(context)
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
        if self.faults.setattr.load(Ordering::SeqCst) {
            return Err(errno(libc::EIO));
        }
        self.inner.setattr(context, size, atime, mtime, ctime, perm)
    }

    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<InodeId> {
        self.inner.symlink(context, name, target)
    }
}

/// What a [`ProbeFile`] was asked, and which call of it fails.
#[derive(Default)]
pub struct Probe {
    pub calls: Mutex<Vec<String>>,
    pub fail: Mutex<Option<&'static str>>,
    /// Runs in each `read`, where a backend would fetch.
    pub in_read: Mutex<Option<FindHook>>,
}

impl Probe {
    fn call(&self, name: &'static str) -> VfsResult<()> {
        self.calls.lock().unwrap().push(name.to_owned());
        if *self.fail.lock().unwrap() == Some(name) {
            return Err(errno(libc::ENOSPC));
        }
        Ok(())
    }

    pub fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

/// A file that notes its calls. Its bytes are its name.
pub struct ProbeFile(pub &'static str, pub Arc<Probe>);

impl FileBackend for ProbeFile {
    fn open(&mut self, _: &FsContext<'_>, _: OpenFlags) -> VfsResult<OpenResult> {
        self.1.call("open")?;
        Ok(OpenResult {
            fd: FileDescriptor::Stateless,
            can_cache: false,
        })
    }

    fn release(&mut self, _: &FsContext<'_>, _: FileDescriptor) -> VfsResult<()> {
        self.1.call("release")
    }

    fn read(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        self.1.call("read")?;
        let hook = self.1.in_read.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        buffer[..self.0.len()].copy_from_slice(self.0.as_bytes());
        Ok(self.0.len())
    }

    fn write(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        self.1.call("write")?;
        Ok(data.len() as u32)
    }

    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.1.call("getattr")?;
        let now = SystemTime::now();
        Ok(BackendAttr {
            size: 0,
            blksize: 4096,
            atime: now,
            mtime: now,
            ctime: now,
            perm: 0o644,
            kind: FileType::RegularFile,
        })
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        self.1.call("setattr")?;
        self.getattr(context)
    }
}

/// The unchanged dispatcher over a root with the directories `a`, `b` and `c`.
pub struct Naive {
    pub core: VfsCore,
    pub ctx: TestFsContext,
    pub faults: Arc<Faults>,
}

impl Naive {
    pub const A: InodeId = InodeId::new(100);
    pub const B: InodeId = InodeId::new(200);
    pub const C: InodeId = InodeId::new(300);

    pub fn new(observers: Vec<Arc<dyn FsObserver>>) -> Self {
        let ctx = TestFsContext::new();
        let faults = Arc::new(Faults::default());
        let naive = Self {
            core: VfsCore::new(
                ctx.runtime().clone(),
                ctx.clock().clone(),
                ctx.inode_store().clone(),
                ctx.extensions().clone(),
                Arc::new(FsObservers::new(observers)),
            ),
            ctx,
            faults,
        };
        naive.dir(InodeId::ROOT, None);
        for (ino, name) in [(Self::A, "a"), (Self::B, "b"), (Self::C, "c")] {
            naive.dir(ino, Some((InodeId::ROOT, name)));
        }
        naive
    }

    pub fn op(&self) -> OpContext {
        self.ctx.op_context()
    }

    pub fn store(&self) -> &InodeStore {
        self.ctx.inode_store()
    }

    pub fn dir(&self, ino: InodeId, at: Option<(InodeId, &str)>) {
        let kind = InodeKind::Directory {
            backend: Box::new(NaiveDir {
                inner: InMemoryDirectoryBackend::new(ino, 0o755, SystemTime::now()),
                faults: self.faults.clone(),
            }),
        };
        let parents = at.iter().map(|(parent, _)| *parent).collect();
        self.store().store_inode(Inode::new(
            &self.op().user,
            ino,
            parents,
            kind,
            FileType::Directory,
        ));
        if let Some((parent, name)) = at {
            self.add_name(parent, name, ino, FileType::Directory)
                .unwrap();
        }
    }

    pub fn file(&self, parent: InodeId, name: &str) -> InodeId {
        self.core
            .mknod(
                &self.op(),
                parent,
                name.as_ref(),
                FileType::RegularFile.to_mode(0o644),
            )
            .unwrap()
            .attr
            .ino
    }

    /// Calls the backend itself, as a consumer that undoes an edit would.
    pub fn add_name(
        &self,
        parent: InodeId,
        name: &str,
        child: InodeId,
        kind: FileType,
    ) -> VfsResult<()> {
        let context = self.ctx.context();
        let parent = self.store().get_inode(parent).unwrap();
        let mut parent = parent.lock().unwrap();
        parent
            .try_as_dir_mut()?
            .add_child(&context, name.into(), child, kind)
    }

    pub fn find(&self, parent: InodeId, name: &str) -> Option<InodeId> {
        let context = self.ctx.context();
        let parent = self.store().get_inode(parent).unwrap();
        let mut parent = parent.lock().unwrap();
        parent
            .try_as_dir_mut()
            .unwrap()
            .lookup(&context, name.as_ref())
            .unwrap()
    }

    pub fn parents(&self, ino: InodeId) -> Vec<InodeId> {
        let inode = self.store().get_inode(ino).unwrap();
        inode.lock().unwrap().parents.clone()
    }
}
