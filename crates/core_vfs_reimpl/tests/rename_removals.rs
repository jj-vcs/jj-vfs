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

//! A rename tells the directory that the entry it takes away gets a name
//! again (`remove_child_to_move`), and wrappers pass that on.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::SystemTime;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::LookupResult;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::backends::OpendirResult;
use core_vfs_reimpl::backends::ReaddirCallback;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::extensions::Extensions;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::hydrating_directory_backend::HydrateFuture;
use core_vfs_reimpl::hydrating_directory_backend::HydratingDirectoryBackend;
use core_vfs_reimpl::memory_nodes::MemoryChildFactory;
use core_vfs_reimpl::memory_nodes::MemoryFile;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

/// A directory that records which kind of removal it was asked for.
struct Recording {
    inner: VirtualDirectory,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

impl DirectoryBackend for Recording {
    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool> {
        self.inner.is_empty(context)
    }
    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        self.inner.lookup(context, name)
    }
    fn find_name_by_inode(&mut self, context: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString> {
        self.inner.find_name_by_inode(context, ino)
    }
    fn get_children_count(&mut self, context: &FsContext<'_>) -> VfsResult<u64> {
        self.inner.get_children_count(context)
    }
    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        self.inner.add_child(context, name, ino, kind)
    }
    fn remove_child(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        self.calls.lock().unwrap().push("remove_child");
        self.inner.remove_child(context, name)
    }
    fn remove_child_to_move(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<INodeNo> {
        self.calls.lock().unwrap().push("remove_child_to_move");
        self.inner.remove_child(context, name)
    }
    fn remove_child_to_replace(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        _by: INodeNo,
        _kind: FileType,
    ) -> VfsResult<INodeNo> {
        self.calls.lock().unwrap().push("remove_child_to_replace");
        self.inner.remove_child(context, name)
    }
    fn opendir(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.inner.opendir(context, flags)
    }
    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.inner
            .readdir(context, directory_handle, offset, callback)
    }
    fn mknod(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        self.inner.mknod(context, name, ino, kind, perm, rdev)
    }
    fn mkdir(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        self.inner.mkdir(context, name, ino, perm)
    }
    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        self.inner.symlink(context, name, ino, target)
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
        self.inner.setattr(context, size, atime, mtime, ctime, perm)
    }
}

fn dir_attr() -> BackendAttr {
    BackendAttr {
        kind: FileType::Directory,
        perm: 0o755,
        ..BackendAttr::default_for_file()
    }
}

type Calls = Arc<Mutex<Vec<&'static str>>>;
type HydrateFn = for<'a> fn(&'a FsContext<'a>, Calls) -> HydrateFuture<'a, Recording>;

fn hydrate<'a>(_context: &'a FsContext<'a>, calls: Calls) -> HydrateFuture<'a, Recording> {
    Box::pin(async move {
        let mut inner = VirtualDirectory::new(dir_attr(), Arc::new(MemoryChildFactory::new()));
        inner.insert_new_child(
            OsString::from("a"),
            INodeNo::new(10),
            FileType::RegularFile,
            NewChild::File(Box::new(MemoryFile::new(
                BackendAttr::default_for_file(),
                Vec::new(),
            ))),
        )?;
        Ok(Recording { inner, calls })
    })
}

#[test]
fn a_hydrating_directory_passes_on_which_removal_it_was_asked_for() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let extensions = Extensions::empty();
    let context = FsContext {
        user_context: UserContext::new(1000, 1000),
        clock: &RealClock,
        extensions: &extensions,
        rt: runtime.handle(),
    };
    let calls: Calls = Arc::default();
    let mut directory =
        HydratingDirectoryBackend::new(calls.clone(), dir_attr(), hydrate as HydrateFn);
    let ino = directory
        .remove_child_to_move(&context, OsStr::new("a"))
        .unwrap();
    directory
        .add_child(&context, OsStr::new("a"), ino, FileType::RegularFile)
        .unwrap();
    directory.remove_child(&context, OsStr::new("a")).unwrap();
    directory
        .add_child(&context, OsStr::new("a"), ino, FileType::RegularFile)
        .unwrap();
    directory
        .remove_child_to_replace(&context, OsStr::new("a"), ino, FileType::RegularFile)
        .unwrap();
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "remove_child_to_move",
            "remove_child",
            "remove_child_to_replace"
        ]
    );
}
