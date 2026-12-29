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

//! Backing files on a real mount. Needs `/dev/fuse` and `fusermount3` like
//! `tests/mount.rs`.
//!
//! The kernel registers a backing file only for a daemon with `CAP_SYS_ADMIN`
//! in the initial user namespace. The ignored tests need that; run them as
//! root with `--ignored`. The others see the fallback.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;

use common::LONG;
use common::MountPoint;
use common::PATIENCE;
use common::User;
use common::can_mount;
use common::config;
use common::eio;
use common::eventually;
use common::mount_entry;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs_fuse::AttrChanges;
use core_vfs_fuse::AttrReply;
use core_vfs_fuse::BackingFiles;
use core_vfs_fuse::CreateReply;
use core_vfs_fuse::DataReply;
use core_vfs_fuse::EmptyReply;
use core_vfs_fuse::EntryReply;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::KernelOptions;
use core_vfs_fuse::OpenReply;
use core_vfs_fuse::Operations;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::WriteReply;
use core_vfs_fuse::Writer;

/// What to offer for an open.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Offer {
    Nothing,
    /// The file that `Operations` serves, too.
    Own,
    /// A file with other bytes.
    Other,
    /// The file system fails while it offers.
    Panic,
}

/// What to do with the reply of an open.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Send,
    Drop,
    Hold,
}

struct State {
    files: BTreeMap<String, InodeId>,
    offer: Offer,
    answer: Answer,
    held: Vec<(OpenReply, FileHandle)>,
    next_handle: u64,
    release_panics: bool,
    /// Calls by name, `refused` with its handle.
    calls: Vec<String>,
}

/// Files in a flat directory, stored in `store`.
struct Backed {
    owner: (u32, u32),
    store: PathBuf,
    provides: bool,
    state: Mutex<State>,
}

impl Backed {
    fn new(at: &MountPoint, provides: bool) -> Self {
        let store = at.path.with_file_name("store");
        fs::create_dir(&store).unwrap();
        fs::write(store.join("a"), "own bytes").unwrap();
        fs::write(store.join("other"), "other").unwrap();
        Self {
            owner: at.owner,
            store,
            provides,
            state: Mutex::new(State {
                files: BTreeMap::from([("a".to_owned(), InodeId::new(2))]),
                offer: Offer::Own,
                answer: Answer::Send,
                held: Vec::new(),
                next_handle: 1,
                release_panics: false,
                calls: Vec::new(),
            }),
        }
    }

    fn mount(self: &Arc<Self>, at: &MountPoint) -> Session {
        self.mount_with(at, KernelOptions::default())
    }

    fn mount_with(self: &Arc<Self>, at: &MountPoint, kernel: KernelOptions) -> Session {
        let config = SessionConfig {
            cache: LONG,
            kernel,
            ..config(2)
        };
        Session::mount(self.clone(), &at.path, &config, &Invalidator::new()).unwrap()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn call(&self, call: &str) -> MutexGuard<'_, State> {
        let mut state = self.state();
        state.calls.push(call.to_owned());
        state
    }

    fn count(&self, call: &str) -> usize {
        let state = self.state();
        state.calls.iter().filter(|made| *made == call).count()
    }

    fn file(&self, ino: InodeId) -> File {
        let state = self.state();
        let (name, _) = state.files.iter().find(|(_, file)| **file == ino).unwrap();
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.store.join(name))
            .unwrap()
    }

    fn attr(&self, ino: InodeId) -> FileAttr {
        let root = ino == InodeId::ROOT;
        FileAttr {
            ino,
            size: if root {
                0
            } else {
                self.file(ino).metadata().unwrap().size()
            },
            kind: if root {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: 0o700,
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            blksize: 4096,
            ..FileAttr::zero()
        }
    }

    fn entry(&self, ino: InodeId) -> EntryResult {
        EntryResult {
            attr: self.attr(ino),
            can_cache_attr: true,
            can_cache_name: true,
        }
    }

    fn reply_attr(&self, ino: InodeId, reply: AttrReply) {
        reply.attr(&AttrResult {
            attr: self.attr(ino),
            can_cache: true,
        });
    }
}

fn new_handle(state: &mut State) -> FileHandle {
    state.next_handle += 1;
    FileHandle::new(state.next_handle)
}

impl BackingFiles for Backed {
    fn offer(&self, _caller: &OpContext, ino: InodeId, _flags: OpenFlags) -> Option<File> {
        let offer = self.call("offer").offer;
        match offer {
            Offer::Nothing => None,
            Offer::Own => Some(self.file(ino)),
            Offer::Other => Some(File::open(self.store.join("other")).unwrap()),
            Offer::Panic => panic!("expected by the test"),
        }
    }

    fn unused(&self, _caller: &OpContext, _ino: InodeId) {
        drop(self.call("unused"));
    }

    fn refused(&self, _caller: &OpContext, _ino: InodeId, fh: FileHandle, created: bool) {
        drop(self.call(&format!("refused {} {created}", fh.as_u64())));
    }
}

impl Operations for Backed {
    fn init(&self) -> VfsResult<()> {
        Ok(())
    }

    fn backing_files(&self) -> Option<&dyn BackingFiles> {
        self.provides.then_some(self)
    }

    fn lookup(&self, _caller: &OpContext, _parent: InodeId, name: &OsStr, reply: EntryReply) {
        let ino = self.state().files.get(name.to_str().unwrap()).copied();
        match ino {
            Some(ino) => reply.entry(&self.entry(ino)),
            None => reply.not_found(false),
        }
    }

    fn getattr(
        &self,
        _caller: &OpContext,
        ino: InodeId,
        _fh: Option<FileHandle>,
        reply: AttrReply,
    ) {
        self.reply_attr(ino, reply);
    }

    fn setattr(
        &self,
        _caller: &OpContext,
        ino: InodeId,
        _fh: Option<FileHandle>,
        changes: AttrChanges,
        reply: AttrReply,
    ) {
        if let Some(size) = changes.size {
            self.file(ino).set_len(size).unwrap();
        }
        self.reply_attr(ino, reply);
    }

    fn create(
        &self,
        _caller: &OpContext,
        _parent: InodeId,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: OpenFlags,
        reply: CreateReply,
    ) {
        fs::write(self.store.join(name), "").unwrap();
        let (ino, fh) = {
            let mut state = self.call("create");
            let ino = InodeId::new(100 + state.files.len() as u64);
            state.files.insert(name.to_str().unwrap().to_owned(), ino);
            (ino, new_handle(&mut state))
        };
        reply.created(&self.entry(ino), fh, true);
    }

    fn open(&self, _caller: &OpContext, _ino: InodeId, _flags: OpenFlags, reply: OpenReply) {
        let mut state = self.call("open");
        let fh = new_handle(&mut state);
        match state.answer {
            Answer::Send => {
                drop(state);
                reply.opened(fh, true);
            }
            Answer::Drop => {}
            Answer::Hold => state.held.push((reply, fh)),
        }
    }

    fn read(
        &self,
        _caller: &OpContext,
        ino: InodeId,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        reply: DataReply,
    ) {
        drop(self.call("read"));
        let mut data = vec![0; size as usize];
        match self.file(ino).read_at(&mut data, offset) {
            Ok(read) => reply.data(&data[..read]),
            Err(_) => reply.error(&eio()),
        }
    }

    fn write(
        &self,
        _caller: &OpContext,
        ino: InodeId,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _writer: Writer,
        reply: WriteReply,
    ) {
        drop(self.call("write"));
        self.file(ino).write_all_at(data, offset).unwrap();
        reply.written(data.len() as u32);
    }

    fn flush(&self, _caller: &OpContext, _ino: InodeId, _fh: FileHandle, reply: EmptyReply) {
        reply.ok();
    }

    fn fsync(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _datasync: bool,
        reply: EmptyReply,
    ) {
        reply.ok();
    }

    fn release(&self, _caller: &OpContext, _ino: InodeId, _fh: FileHandle, reply: EmptyReply) {
        let panics = self.call("release").release_panics;
        assert!(!panics, "expected by the test");
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _datasync: bool,
        reply: EmptyReply,
    ) {
        reply.ok();
    }
}

struct Fixture {
    at: MountPoint,
    fs: Arc<Backed>,
    session: Session,
}

impl Fixture {
    /// `None` when the test must be skipped.
    fn new(provides: bool) -> Option<Self> {
        if !can_mount() {
            return None;
        }
        let at = MountPoint::new();
        let fs = Arc::new(Backed::new(&at, provides));
        let session = fs.mount(&at);
        Some(Self { at, fs, session })
    }

    fn with_files() -> Option<Self> {
        let f = Self::new(true)?;
        if f.session.passthrough_active() {
            return Some(f);
        }
        eprintln!("this kernel offers no FUSE passthrough; nothing to check");
        f.session.unmount().unwrap();
        None
    }

    fn open(&self, name: &str) -> std::io::Result<File> {
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.at.path.join(name))
    }

    fn released(&self, handles: usize) {
        eventually("a release", || self.fs.count("release") == handles);
    }

    /// Starts a process that opens `a`, and kills it while it waits.
    fn kill_an_opener(&self) {
        self.fs.state().answer = Answer::Hold;
        let mut opener = Command::new("cat")
            .arg(self.at.path.join("a"))
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        eventually("the open", || self.fs.state().held.len() == 1);
        opener.kill().unwrap();
        let (reply, fh) = self.fs.state().held.pop().unwrap();
        self.fs.state().answer = Answer::Send;
        reply.opened(fh, true);
        opener.wait().unwrap();
        self.released(1);
    }
}

#[test]
fn a_file_system_without_backing_files_gets_no_passthrough() {
    let Some(f) = Fixture::new(false) else {
        return;
    };
    assert!(!f.session.passthrough_active());
    assert_eq!(fs::read(f.at.path.join("a")).unwrap(), b"own bytes");
    assert_eq!(f.fs.count("offer"), 0);
    f.session.unmount().unwrap();
}

#[test]
fn a_denied_registration_serves_the_open_normally_and_is_not_tried_again() {
    let Some(f) = Fixture::with_files() else {
        return;
    };
    let mut first = f.open("a").unwrap();
    if f.fs.count("unused") == 0 {
        eprintln!("this process may register backing files; nothing was denied");
        return;
    }
    assert!(!f.session.passthrough_active());
    let mut content = String::new();
    first.read_to_string(&mut content).unwrap();
    assert_eq!(content, "own bytes");
    first.write_all(b"!").unwrap();
    drop(first);
    f.released(1);
    fs::write(f.at.path.join("new"), "created").unwrap();
    assert_eq!(fs::read(f.fs.store.join("a")).unwrap(), b"own bytes!");
    assert_eq!(fs::read(f.fs.store.join("new")).unwrap(), b"created");
    assert_eq!((f.fs.count("offer"), f.fs.count("unused")), (1, 1));
    f.session.unmount().unwrap();
}

/// With the writeback cache, a write is acknowledged before the file system
/// has it. Writes to a backing file survive a crash, and those must, too.
#[test]
fn there_is_no_writeback_cache_next_to_passthrough() {
    if !can_mount() {
        return;
    }
    for provides in [true, false] {
        let at = MountPoint::new();
        let fs = Arc::new(Backed::new(&at, provides));
        fs.state().offer = Offer::Nothing;
        let kernel = KernelOptions {
            writeback_cache: true,
            ..KernelOptions::default()
        };
        let session = fs.mount_with(&at, kernel);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(at.path.join("a"))
            .unwrap();
        file.write_all(b"new").unwrap();
        assert_eq!(fs.count("write"), usize::from(provides), "{provides}");
        drop(file);
        session.unmount().unwrap();
        assert_eq!(fs::read(fs.store.join("a")).unwrap(), b"new bytes");
    }
}

/// A handle that the kernel never got must not count as open: the inode would
/// stay on the normal path for good.
#[test]
fn an_open_that_was_not_answered_leaves_nothing_behind() {
    let Some(f) = Fixture::with_files() else {
        return;
    };
    f.fs.state().offer = Offer::Nothing;
    f.fs.state().answer = Answer::Drop;
    let error = f.open("a").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    assert_eq!(f.fs.count("offer"), 0);
    f.fs.state().answer = Answer::Send;
    drop(f.open("a").unwrap());
    assert_eq!(f.fs.count("offer"), 1);
    f.session.unmount().unwrap();
}

/// The kernel takes the answer in place of the dead process and releases the
/// handle, after which the inode may use a backing file again.
#[test]
fn the_handle_of_a_killed_opener_is_released() {
    let Some(f) = Fixture::with_files() else {
        return;
    };
    f.fs.state().offer = Offer::Nothing;
    f.kill_an_opener();
    assert_eq!(f.fs.count("offer"), 1);
    drop(f.open("a").unwrap());
    assert_eq!(f.fs.count("offer"), 2);
    f.session.unmount().unwrap();
}

#[test]
#[ignore = "needs CAP_SYS_ADMIN"]
fn root_handles_share_a_backing_file_until_the_last_release() {
    let f = Fixture::with_files().expect("cannot test here");
    let mut first = f.open("a").unwrap();
    assert!(
        f.session.passthrough_active(),
        "the kernel refused the file"
    );
    let mut second = f.open("a").unwrap();
    first.write_all(b"written by the kernel").unwrap();
    let mut content = String::new();
    second.read_to_string(&mut content).unwrap();
    assert_eq!(content, "written by the kernel");
    drop(first);
    f.released(1);
    // Still on the file: a third handle joins, and reads what is there.
    let third = f.open("a").unwrap();
    third.write_all_at(b"W", 0).unwrap();
    drop((second, third));
    f.released(3);
    assert_eq!((f.fs.count("read"), f.fs.count("write")), (0, 0));
    assert_eq!(f.fs.count("unused"), 0);
    // The kernel caches attributes for an hour, and never saw the size change.
    let path = f.at.path.join("a");
    eventually("the new size", || fs::metadata(&path).unwrap().len() == 21);

    // The last release ended the registration, so another file is fine now.
    f.fs.state().offer = Offer::Other;
    let mut content = String::new();
    f.open("a").unwrap().read_to_string(&mut content).unwrap();
    assert_eq!(content, "other");
    f.session.unmount().unwrap();
}

/// The kernel refreshes attributes after a `write` it passed on, but not after
/// a store to a mapping. A change of the backing file itself stands for that.
#[test]
#[ignore = "needs CAP_SYS_ADMIN"]
fn root_the_last_release_drops_cached_attributes() {
    let f = Fixture::with_files().expect("cannot test here");
    let path = f.at.path.join("a");
    let open = File::open(&path).unwrap();
    assert!(
        f.session.passthrough_active(),
        "the kernel refused the file"
    );
    let size = || fs::metadata(&path).unwrap().len();
    assert_eq!(size(), 9);
    fs::write(f.fs.store.join("a"), "more than the own bytes").unwrap();
    assert_eq!(size(), 9, "nothing was cached, so this test shows nothing");
    drop(open);
    eventually("the new size", || size() == 23);
    f.session.unmount().unwrap();
}

/// The kernel has the stale attributes, whatever became of the release.
#[test]
#[ignore = "needs CAP_SYS_ADMIN"]
fn root_a_release_that_panics_drops_cached_attributes_too() {
    let f = Fixture::with_files().expect("cannot test here");
    let path = f.at.path.join("a");
    let open = File::open(&path).unwrap();
    assert!(
        f.session.passthrough_active(),
        "the kernel refused the file"
    );
    let size = || fs::metadata(&path).unwrap().len();
    assert_eq!(size(), 9);
    fs::write(f.fs.store.join("a"), "more than the own bytes").unwrap();
    assert_eq!(size(), 9, "nothing was cached, so this test shows nothing");
    f.fs.state().release_panics = true;
    drop(open);
    eventually("the new size", || size() == 23);
    f.session.unmount().unwrap();
}

#[test]
#[ignore = "needs CAP_SYS_ADMIN"]
fn root_another_file_for_an_open_inode_is_refused() {
    let f = Fixture::with_files().expect("cannot test here");
    let mut first = f.open("a").unwrap();
    assert!(
        f.session.passthrough_active(),
        "the kernel refused the file"
    );
    f.fs.state().offer = Offer::Other;
    let error = f.open("a").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EBUSY));
    // Handles count from 2.
    eventually("the refusal", || f.fs.count("refused 3 false") == 1);
    let mut content = String::new();
    first.read_to_string(&mut content).unwrap();
    assert_eq!(content, "own bytes");
    drop(first);
    f.released(1);
    f.session.unmount().unwrap();
}

#[test]
#[ignore = "needs CAP_SYS_ADMIN"]
fn root_a_created_file_is_written_through_its_backing_file() {
    let f = Fixture::with_files().expect("cannot test here");
    fs::write(f.at.path.join("new"), "created").unwrap();
    assert!(
        f.session.passthrough_active(),
        "the kernel refused the file"
    );
    assert_eq!(fs::read(f.fs.store.join("new")).unwrap(), b"created");
    assert_eq!((f.fs.count("create"), f.fs.count("write")), (1, 0));
    f.session.unmount().unwrap();
}

#[test]
#[ignore = "needs CAP_SYS_ADMIN"]
fn root_the_backing_file_of_a_killed_opener_is_released() {
    let f = Fixture::with_files().expect("cannot test here");
    f.kill_an_opener();
    assert!(
        f.session.passthrough_active(),
        "the kernel refused the file"
    );
    // A registration left behind would fail this with `EBUSY`.
    f.fs.state().offer = Offer::Other;
    assert_eq!(fs::read(f.at.path.join("a")).unwrap()[..5], *b"other");
    f.session.unmount().unwrap();
}

/// Stops while one process has a file open and another its working directory
/// in the mount. It leaves the tree at once, and the session ends after both.
/// `active` is whether the file is on passthrough.
fn stop_while_in_use(active: bool) {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(Backed::new(&at, active));
    let session = fs.mount(&at);
    let reader = User::of(&at.path.join("a"));
    let inside = User::inside(&at.path);
    assert_eq!(session.passthrough_active(), active);
    let (done, stopped) = mpsc::channel();
    thread::spawn(move || done.send(session.unmount().map_err(|error| error.to_string())));
    eventually("the unmount", || mount_entry(&at.path).is_none());
    let early = Err(RecvTimeoutError::Timeout);
    assert_eq!(stopped.recv_timeout(Duration::from_millis(200)), early);
    drop(reader);
    assert_eq!(stopped.recv_timeout(Duration::from_millis(200)), early);
    drop(inside);
    assert_eq!(stopped.recv_timeout(PATIENCE), Ok(Ok(())));
}

#[test]
fn a_stop_waits_for_the_last_user_of_the_mount() {
    stop_while_in_use(false);
}

#[test]
#[ignore = "needs CAP_SYS_ADMIN"]
fn a_stop_waits_for_the_last_user_of_a_file_on_passthrough() {
    stop_while_in_use(true);
}

/// The file system answered the open before the offer failed, so the kernel
/// gets an error and never releases that handle: only `refused` gives it back,
/// and it says whether the open made the file.
#[test]
fn an_offer_that_panics_gives_back_the_handle() {
    let Some(f) = Fixture::with_files() else {
        return;
    };
    f.fs.state().offer = Offer::Panic;
    let error = f.open("a").unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    // Handles count from 2.
    assert_eq!(f.fs.count("refused 2 false"), 1);
    let error = File::create_new(f.at.path.join("new")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    assert_eq!(f.fs.count("refused 3 true"), 1);
    // Nothing was left behind: the next open is offered a file again.
    f.fs.state().offer = Offer::Own;
    drop(f.open("a").unwrap());
    assert_eq!(f.fs.count("offer"), 3);
    f.session.unmount().unwrap();
}
