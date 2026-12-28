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

//! Files that a file system behind [`ReadWrite`] lends to the kernel, on a
//! mount. `tests/passthrough.rs` has what the kernel does with them.
//!
//! The kernel takes one only from a daemon with `CAP_SYS_ADMIN` in the initial
//! user namespace. The ignored tests need that; run them as root with
//! `--ignored`.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use common::LONG;
use common::MountPoint;
use common::can_mount;
use common::eventually;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs_fuse::Answer;
use core_vfs_fuse::AttrChanges;
use core_vfs_fuse::Created;
use core_vfs_fuse::DirectoryEntry;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::Operations as _;
use core_vfs_fuse::ReadOperations;
use core_vfs_fuse::ReadWrite;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::WaitLimits;
use core_vfs_fuse::WriteOperations;
use core_vfs_fuse::Writer;

#[derive(Default)]
struct State {
    files: BTreeMap<OsString, InodeId>,
    open: Vec<(InodeId, FileHandle)>,
    handles: u64,
    /// The file with this name is lent instead.
    lends_other: Option<&'static str>,
    /// What [`ReadOperations::changes_unseen`] says of every file.
    unseen: bool,
    calls: Vec<&'static str>,
    forgotten: Vec<(InodeId, u64)>,
}

/// Files in a flat directory, which are stored in `store`.
#[derive(Clone)]
struct Store {
    owner: (u32, u32),
    store: PathBuf,
    lends: bool,
    state: Arc<Mutex<State>>,
}

impl Store {
    fn new(owner: (u32, u32), store: PathBuf, lends: bool) -> Self {
        fs::create_dir(&store).unwrap();
        let new = Self {
            owner,
            store,
            lends,
            state: Arc::default(),
        };
        for (name, ino) in [("a", 2), ("b", 3)] {
            fs::write(new.store.join(name), "own bytes").unwrap();
            new.state().files.insert(name.into(), InodeId::new(ino));
        }
        new
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn call(&self, call: &'static str) -> MutexGuard<'_, State> {
        let mut state = self.state();
        state.calls.push(call);
        state
    }

    fn count(&self, call: &str) -> usize {
        self.state().calls.iter().filter(|it| **it == call).count()
    }

    fn path(&self, ino: InodeId) -> VfsResult<PathBuf> {
        let state = self.state();
        let found = state.files.iter().find(|(_, file)| **file == ino);
        let (name, _) = found.ok_or_else(VfsError::not_found)?;
        Ok(self.store.join(name))
    }

    fn file(&self, ino: InodeId) -> VfsResult<File> {
        let path = self.path(ino)?;
        Ok(OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap())
    }

    fn attr(&self, ino: InodeId) -> VfsResult<AttrResult> {
        let root = ino == InodeId::ROOT;
        let path = if root {
            self.store.clone()
        } else {
            self.path(ino)?
        };
        let found = fs::metadata(path).unwrap();
        let attr = FileAttr {
            ino,
            size: found.size(),
            mtime: found.modified().unwrap(),
            kind: match root {
                true => FileType::Directory,
                false => FileType::RegularFile,
            },
            perm: 0o700,
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            blksize: 4096,
            ..FileAttr::zero()
        };
        Ok(AttrResult {
            attr,
            can_cache: false,
        })
    }

    fn entry(&self, ino: InodeId) -> VfsResult<EntryResult> {
        Ok(EntryResult {
            attr: self.attr(ino)?.attr,
            can_cache_attr: false,
            can_cache_name: false,
        })
    }

    fn opened(&self, ino: InodeId) -> FileHandle {
        let mut state = self.state();
        state.handles += 1;
        let fh = FileHandle::new(state.handles);
        state.open.push((ino, fh));
        fh
    }
}

impl ReadOperations for Store {
    fn lookup(&self, _: &OpContext, _: InodeId, name: &OsStr) -> Answer<LookupResult> {
        let found = self.call("lookup").files.get(name).copied();
        Answer::Ready(match found {
            Some(ino) => self.entry(ino).map(LookupResult::Found),
            None => Ok(LookupResult::NotFound { can_cache: false }),
        })
    }

    fn getattr(&self, _: &OpContext, ino: InodeId) -> Answer<AttrResult> {
        drop(self.call("getattr"));
        Answer::Ready(self.attr(ino))
    }

    fn readlink(&self, _: &OpContext, _: InodeId) -> Answer<OsString> {
        unreachable!("there are no links")
    }

    fn open(&self, _: &OpContext, ino: InodeId, _: OpenFlags) -> VfsResult<FileHandle> {
        Ok(self.opened(ino))
    }

    fn read(
        &self,
        _: &OpContext,
        ino: InodeId,
        _: FileHandle,
        offset: u64,
        size: u32,
    ) -> Answer<Vec<u8>> {
        drop(self.call("read"));
        Answer::Ready(self.file(ino).map(|file| {
            let mut data = vec![0; size as usize];
            let read = file.read_at(&mut data, offset).unwrap();
            data.truncate(read);
            data
        }))
    }

    fn release(&self, _: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        let mut state = self.call("release");
        let open = state.open.iter().position(|open| *open == (ino, fh));
        let open = open.ok_or_else(|| VfsError::from_errno(libc::EBADF))?;
        state.open.remove(open);
        Ok(())
    }

    fn opendir(&self, _: &OpContext, _: InodeId, _: OpenFlags) -> Answer<FileHandle> {
        unreachable!("nobody lists it")
    }

    fn readdir(
        &self,
        _: &OpContext,
        _: InodeId,
        _: FileHandle,
        _: u64,
    ) -> Answer<Vec<DirectoryEntry>> {
        unreachable!("nobody lists it")
    }

    fn releasedir(&self, _: &OpContext, _: InodeId, _: FileHandle) -> VfsResult<()> {
        unreachable!("nobody lists it")
    }

    fn forgotten(&self, ino: InodeId, references: u64) {
        self.state().forgotten.push((ino, references));
    }

    fn changes_unseen(&self, _: InodeId) -> bool {
        self.state().unseen
    }
}

impl WriteOperations for Store {
    fn open_with(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        Answer::Ready(self.open(op, ino, flags))
    }

    fn create(
        &self,
        _: &OpContext,
        _: InodeId,
        name: &OsStr,
        _: u32,
        _: u32,
        _: OpenFlags,
    ) -> Answer<Created> {
        fs::write(self.store.join(name), "").unwrap();
        let ino = {
            let mut state = self.call("create");
            let ino = InodeId::new(100 + state.files.len() as u64);
            state.files.insert(name.to_owned(), ino);
            ino
        };
        let fh = self.opened(ino);
        Answer::Ready(self.entry(ino).map(|entry| Created { entry, fh }))
    }

    fn write(
        &self,
        _: &OpContext,
        ino: InodeId,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: Writer,
    ) -> Answer<u32> {
        drop(self.call("write"));
        Answer::Ready(self.file(ino).map(|file| {
            file.write_all_at(data, offset).unwrap();
            data.len() as u32
        }))
    }

    fn setattr(
        &self,
        _: &OpContext,
        ino: InodeId,
        _: Option<FileHandle>,
        changes: AttrChanges,
    ) -> Answer<AttrResult> {
        if let Some(size) = changes.size {
            self.file(ino).unwrap().set_len(size).unwrap();
        }
        Answer::Ready(self.attr(ino))
    }

    fn flush(&self, _: &OpContext, _: InodeId, _: FileHandle) -> Answer<()> {
        Answer::Ready(Ok(()))
    }

    fn fsync(&self, _: &OpContext, _: InodeId, _: FileHandle, _: bool) -> Answer<()> {
        Answer::Ready(Ok(()))
    }

    fn fsyncdir(&self, _: &OpContext, _: InodeId, _: FileHandle, _: bool) -> Answer<()> {
        Answer::Ready(Ok(()))
    }

    fn lends_files(&self) -> bool {
        self.lends
    }

    fn lend(&self, _: &OpContext, ino: InodeId, _: OpenFlags) -> Option<File> {
        let other = self.call("lend").lends_other;
        match other {
            Some(other) => Some(File::open(self.store.join(other)).unwrap()),
            None => self.file(ino).ok(),
        }
    }

    fn loan_unused(&self, _: &OpContext, _: InodeId) {
        drop(self.call("loan_unused"));
    }
}

const LIMITS: WaitLimits = WaitLimits {
    short: NonZeroUsize::MIN,
    listing: NonZeroUsize::MIN,
    small_content: NonZeroUsize::MIN,
    large_content: NonZeroUsize::MIN,
};

struct Fixture {
    at: MountPoint,
    fs: Store,
    session: Session,
}

impl Fixture {
    /// A mount whose kernel keeps what it may for longer than a test. `None`
    /// if there can be none here.
    fn new(lends: bool) -> Option<Self> {
        if !can_mount() {
            return None;
        }
        let at = MountPoint::new();
        let fs = Store::new(at.owner, at.path.with_file_name("store"), lends);
        let mut config = SessionConfig::invalidated("lending", NonZeroUsize::new(2).unwrap());
        config.cache = LONG;
        let operations = Arc::new(ReadWrite::invalidated(fs.clone(), LIMITS));
        let invalidator = Invalidator::new();
        let session = Session::mount(operations, &at.path, &config, &invalidator).unwrap();
        Some(Self { at, fs, session })
    }

    /// One whose kernel takes what is lent.
    fn privileged() -> Self {
        let f = Self::new(true).expect("cannot test here");
        assert!(f.session.passthrough_active(), "the kernel has none");
        f
    }

    fn open(&self, name: &str) -> std::io::Result<File> {
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        options.open(self.at.path.join(name))
    }

    fn size(&self, name: &str) -> u64 {
        fs::metadata(self.at.path.join(name)).unwrap().size()
    }

    fn all_released(&self) {
        eventually("the releases", || self.fs.state().open.is_empty());
    }
}

#[test]
fn a_file_system_that_lends_nothing_is_not_asked() {
    let Some(f) = Fixture::new(false) else {
        return;
    };
    assert!(!f.session.passthrough_active());
    f.open("a").unwrap().write_all(b"new").unwrap();
    fs::write(f.at.path.join("new"), "created").unwrap();
    assert_eq!((f.fs.count("lend"), f.fs.count("write")), (0, 2));
    f.session.unmount().unwrap();
}

#[test]
fn a_file_that_the_kernel_refuses_is_served_here() {
    let Some(f) = Fixture::new(true) else {
        return;
    };
    if !f.session.passthrough_active() {
        eprintln!("this kernel offers no FUSE passthrough; nothing to check");
        return;
    }
    let mut first = f.open("a").unwrap();
    if f.fs.count("loan_unused") == 0 {
        eprintln!("this process may lend files; nothing was refused");
        return;
    }
    first.write_all(b"new").unwrap();
    drop(first);
    assert_eq!(fs::read(f.at.path.join("a")).unwrap(), b"new bytes");
    assert_eq!((f.fs.count("lend"), f.fs.count("loan_unused")), (1, 1));
    f.all_released();
    f.session.unmount().unwrap();
}

/// What stores something through a mapping that outlived its handle tells
/// nobody. A change of the stored file stands for that.
#[test]
fn the_kernel_keeps_nothing_of_a_file_that_changes_unseen() {
    let Some(f) = Fixture::new(false) else {
        return;
    };
    for unseen in [false, true] {
        f.fs.state().unseen = unseen;
        let name = if unseen { "b" } else { "a" };
        let read = || fs::read(f.at.path.join(name)).unwrap();
        assert_eq!(read(), b"own bytes");
        // The read has changed the access time, so the kernel asks once more.
        assert_eq!(f.size(name), 9);
        fs::write(f.fs.store.join(name), "OWN BYTES, and more").unwrap();
        let seen = (f.size(name), read());
        if unseen {
            assert_eq!(seen, (19, b"OWN BYTES, and more".to_vec()));
        } else {
            // Or this test shows nothing.
            assert_eq!(seen, (9, b"own bytes".to_vec()));
        }
        // Also what a change is answered with.
        f.open(name).unwrap().set_len(3).unwrap();
        fs::write(f.fs.store.join(name), "longer").unwrap();
        assert_eq!(f.size(name), if unseen { 6 } else { 3 });
    }
    f.session.unmount().unwrap();
}

/// A new file is lent only with the answer that has its attributes.
#[test]
fn the_kernel_keeps_no_attributes_of_a_new_file_that_can_be_mapped() {
    let Some(f) = Fixture::new(true) else {
        return;
    };
    for maps in [true, false] {
        let name = format!("new {maps}");
        let mut options = OpenOptions::new();
        let options = options.create_new(true).write(true).read(maps);
        let open = options.open(f.at.path.join(&name)).unwrap();
        fs::write(f.fs.store.join(&name), "stored").unwrap();
        assert_eq!(f.size(&name), if maps { 6 } else { 0 });
        drop(open);
    }
    f.session.unmount().unwrap();
}

/// The kernel knows nothing of such an open, so nobody else would give this
/// back.
#[test]
fn a_refused_open_gives_back_what_was_made_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new((0, 0), dir.path().join("store"), true);
    let adapter = ReadWrite::invalidated(store.clone(), LIMITS);
    let op = OpContext::new(UserContext::new(0, 0));
    let backing = adapter.backing_files().unwrap();
    let ino = InodeId::new(2);
    for (created, forgotten) in [(false, vec![]), (true, vec![(ino, 1)])] {
        let fh = store.opened(ino);
        backing.refused(&op, ino, fh, created);
        assert_eq!(store.state().open, []);
        assert_eq!(store.state().forgotten, forgotten);
    }
    adapter.destroy();
    assert_eq!(store.count("release"), 2);
}

#[test]
#[ignore = "needs CAP_SYS_ADMIN"]
fn root_the_kernel_reads_and_writes_what_is_lent() {
    let f = Fixture::privileged();
    let mut file = f.open("a").unwrap();
    file.write_all(b"new").unwrap();
    assert_eq!(fs::read(f.at.path.join("a")).unwrap(), b"new bytes");
    fs::write(f.at.path.join("made"), "created").unwrap();
    assert_eq!(fs::read(f.at.path.join("made")).unwrap(), b"created");
    assert!(f.session.passthrough_active(), "the kernel refused it");
    assert_eq!((f.fs.count("read"), f.fs.count("write")), (0, 0));
    assert_eq!(f.fs.count("loan_unused"), 0);
    drop(file);
    f.all_released();
    f.session.unmount().unwrap();
}

#[test]
#[ignore = "needs CAP_SYS_ADMIN"]
fn root_an_open_that_would_get_another_file_leaves_no_handle() {
    let f = Fixture::privileged();
    let file = f.open("a").unwrap();
    f.fs.state().lends_other = Some("b");
    let error = f.open("a").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
    eventually("its release", || f.fs.state().open.len() == 1);
    drop(file);
    f.all_released();
    f.session.unmount().unwrap();
}
