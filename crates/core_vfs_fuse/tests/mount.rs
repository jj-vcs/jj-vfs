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

//! Mounts a small file system that knows nothing of jj: a root directory with
//! one file. Needs `/dev/fuse` and `fusermount3`; skips with a message without
//! them, unless `JJ_VFS_REQUIRE_E2E=1`.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::MountPoint;
use common::abort;
use common::abort_connection;
use common::can_mount;
use common::fusermount;
use common::mount_entry;
use common::read_direct;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs_fuse::AttrReply;
use core_vfs_fuse::DataReply;
use core_vfs_fuse::DirectoryReply;
use core_vfs_fuse::EmptyReply;
use core_vfs_fuse::EntryReply;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::KernelOptions;
use core_vfs_fuse::OpenReply;
use core_vfs_fuse::Operations;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::TransportError;

const CONTENT: &[u8] = b"hello\n";
const FILE: InodeId = InodeId::new(2);

/// What a test sees of the file system after it was given to the session.
#[derive(Default)]
struct Seen {
    destroyed: AtomicBool,
    readers: Mutex<usize>,
    reader_came: Condvar,
}

/// Serves `hello` in the root.
struct Hello {
    owner: (u32, u32),
    seen: Arc<Seen>,
    /// `init` fails with this errno.
    refuse_init: Option<i32>,
    /// A read is answered only once this many are in progress.
    readers_wanted: usize,
}

impl Hello {
    fn attr(&self, ino: InodeId) -> FileAttr {
        let root = ino == InodeId::ROOT;
        FileAttr {
            ino,
            size: if root { 0 } else { CONTENT.len() as u64 },
            kind: if root {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if root { 0o755 } else { 0o644 },
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            blksize: 4096,
            ..FileAttr::zero()
        }
    }
}

impl Operations for Hello {
    fn init(&self) -> VfsResult<()> {
        self.refuse_init
            .map_or(Ok(()), |errno| Err(VfsError::from_errno(errno)))
    }

    fn destroy(&self) {
        // Long enough to notice an end that did not wait for this.
        std::thread::sleep(Duration::from_millis(100));
        self.seen.destroyed.store(true, Ordering::SeqCst);
    }

    fn lookup(&self, _caller: &OpContext, parent: InodeId, name: &OsStr, reply: EntryReply) {
        if parent == InodeId::ROOT && name == "hello" {
            reply.entry(&EntryResult {
                attr: self.attr(FILE),
                can_cache_attr: true,
                can_cache_name: true,
            });
        } else {
            reply.not_found(false);
        }
    }

    fn getattr(
        &self,
        _caller: &OpContext,
        ino: InodeId,
        _fh: Option<FileHandle>,
        reply: AttrReply,
    ) {
        reply.attr(&AttrResult {
            attr: self.attr(ino),
            can_cache: true,
        });
    }

    fn open(&self, _caller: &OpContext, _ino: InodeId, _flags: OpenFlags, reply: OpenReply) {
        reply.opened(FileHandle::new(0), false);
    }

    fn read(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        offset: u64,
        _size: u32,
        reply: DataReply,
    ) {
        let mut readers = self.seen.readers.lock().unwrap();
        *readers += 1;
        self.seen.reader_came.notify_all();
        let (readers, timeout) = self
            .seen
            .reader_came
            .wait_timeout_while(readers, Duration::from_secs(10), |readers| {
                *readers < self.readers_wanted
            })
            .unwrap();
        drop(readers);
        if timeout.timed_out() {
            reply.error(&VfsError::from_errno(libc::ETIMEDOUT));
        } else {
            reply.data(CONTENT.get(offset as usize..).unwrap_or_default());
        }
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

    fn opendir(&self, _caller: &OpContext, _ino: InodeId, _flags: OpenFlags, reply: OpenReply) {
        reply.opened(FileHandle::new(0), false);
    }

    /// Empty: the mount point is, too, once it is free.
    fn readdir(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _offset: u64,
        reply: DirectoryReply,
    ) {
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

fn config(workers: usize) -> SessionConfig {
    SessionConfig {
        kernel: KernelOptions {
            // An aborted connection then fails reads with ECONNABORTED. A
            // kernel without the flag reports ENODEV, also a clean end.
            abort_error: true,
            ..KernelOptions::default()
        },
        ..common::config(workers)
    }
}

/// An empty directory to mount on.
struct Fixture {
    mnt: PathBuf,
    seen: Arc<Seen>,
    at: MountPoint,
}

impl Fixture {
    fn new() -> Self {
        let at = MountPoint::new();
        Self {
            mnt: at.path.clone(),
            seen: Arc::default(),
            at,
        }
    }

    fn hello(&self) -> Hello {
        Hello {
            owner: self.at.owner,
            seen: Arc::clone(&self.seen),
            refuse_init: None,
            readers_wanted: 1,
        }
    }

    fn mount(&self, hello: Hello, workers: usize) -> Result<Session, TransportError> {
        let invalidator = Invalidator::new();
        Session::mount(Arc::new(hello), &self.mnt, &config(workers), &invalidator)
    }

    /// Whether the session gave up the file system and its mount.
    fn assert_ended(&self) {
        assert_eq!(mount_entry(&self.mnt), None);
        assert!(self.seen.destroyed.load(Ordering::SeqCst));
        assert_eq!(Arc::strong_count(&self.seen), 1, "the file system lives on");
        assert_eq!(fs::read_dir(&self.mnt).unwrap().count(), 0);
    }
}

#[test]
fn a_mount_serves_a_file_until_it_is_unmounted() {
    if !can_mount() {
        return;
    }
    let f = Fixture::new();
    let session = f.mount(f.hello(), 1).unwrap();
    let entry = mount_entry(&f.mnt).unwrap();
    assert!(entry.contains(" - fuse hello "), "{entry}");
    assert_eq!(fs::read(f.mnt.join("hello")).unwrap(), CONTENT);
    let absent = fs::read(f.mnt.join("absent")).unwrap_err();
    assert_eq!(absent.kind(), io::ErrorKind::NotFound);
    session.unmount().unwrap();
    f.assert_ended();
}

#[test]
fn dropping_a_session_unmounts() {
    if !can_mount() {
        return;
    }
    let f = Fixture::new();
    drop(f.mount(f.hello(), 2).unwrap());
    f.assert_ended();
}

/// A forgotten session must not hang its owner on a process that keeps a file
/// open, and that process goes on being served.
#[test]
fn dropping_a_session_in_use_returns_and_goes_on_serving() {
    if !can_mount() {
        return;
    }
    let f = Fixture::new();
    let session = f.mount(f.hello(), 2).unwrap();
    let mut held = fs::File::open(f.mnt.join("hello")).unwrap();
    let (done, dropped) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        drop(session);
        done.send(()).unwrap();
    });
    dropped.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(mount_entry(&f.mnt), None);
    let mut content = Vec::new();
    held.read_to_end(&mut content).unwrap();
    assert_eq!(content, CONTENT);
}

#[test]
fn join_returns_after_an_unmount_from_outside() {
    if !can_mount() {
        return;
    }
    let f = Fixture::new();
    let session = f.mount(f.hello(), 2).unwrap();
    fusermount("-u", &f.mnt);
    session.join().unwrap();
    f.assert_ended();
}

/// With `FUSE_ABORT_ERROR` an aborted connection fails every read of
/// `/dev/fuse` with `ECONNABORTED`, so this needs no race to see that errno.
#[test]
fn a_session_whose_connection_is_aborted_ends_cleanly() {
    if !can_mount() {
        return;
    }
    let f = Fixture::new();
    let session = f.mount(f.hello(), 2).unwrap();
    abort_connection(&f.mnt);
    let result = session.join();
    result.unwrap();
    assert_eq!(mount_entry(&f.mnt), None);
    f.assert_ended();
}

/// Without `FUSE_ABORT_ERROR` a sysfs abort fails the reads of `/dev/fuse` with
/// `ENODEV`, which ends the session cleanly too, also while requests are in
/// flight on several workers.
#[test]
fn a_session_aborted_without_abort_error_ends_cleanly() {
    if !can_mount() {
        return;
    }
    let f = Fixture::new();
    const WORKERS: usize = 4;
    let mut config = config(WORKERS);
    config.kernel.abort_error = false;
    let hello = Hello {
        // The last one is this test, after the abort.
        readers_wanted: WORKERS + 1,
        ..f.hello()
    };
    let session = Session::mount(Arc::new(hello), &f.mnt, &config, &Invalidator::new()).unwrap();
    // Asked for now: later no worker is free to answer.
    let device = fs::metadata(&f.mnt).unwrap().dev();
    let readers: Vec<_> = (0..8)
        .map(|_| {
            let hello = f.mnt.join("hello");
            std::thread::spawn(move || while read_direct(&hello).is_ok() {})
        })
        .collect();
    let held = f.seen.readers.lock().unwrap();
    let soon = Duration::from_secs(5);
    let (held, timeout) = f
        .seen
        .reader_came
        .wait_timeout_while(held, soon, |held| *held < WORKERS)
        .unwrap();
    assert!(!timeout.timed_out(), "only {held} workers hold a read");
    drop(held);
    abort(device);
    *f.seen.readers.lock().unwrap() += 1;
    f.seen.reader_came.notify_all();
    session.join().unwrap();
    for reader in readers {
        reader.join().unwrap();
    }
    f.assert_ended();
}

#[test]
fn every_worker_serves_requests_at_the_same_time() {
    if !can_mount() {
        return;
    }
    const WORKERS: usize = 4;
    let f = Fixture::new();
    let hello = Hello {
        readers_wanted: WORKERS,
        ..f.hello()
    };
    let session = f.mount(hello, WORKERS).unwrap();
    let readers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let path = f.mnt.join("hello");
            std::thread::spawn(move || read_direct(&path).map_err(|error| error.raw_os_error()))
        })
        .collect();
    let results: Vec<_> = readers.into_iter().map(|r| r.join().unwrap()).collect();
    session.unmount().unwrap();
    assert_eq!(results, vec![Ok(CONTENT.to_vec()); WORKERS]);
}

#[test]
fn a_missing_mount_point_fails_the_mount() {
    let mut f = Fixture::new();
    f.mnt.push("absent");
    let error = f.mount(f.hello(), 1).unwrap_err();
    assert!(
        matches!(&error, TransportError::Mount(e) if e.kind() == io::ErrorKind::NotFound),
        "{error}"
    );
    assert_eq!(Arc::strong_count(&f.seen), 1, "the file system lives on");
}

#[test]
fn a_failed_init_leaves_nothing_mounted_and_the_mount_point_usable() {
    if !can_mount() {
        return;
    }
    let f = Fixture::new();
    let refusing = Hello {
        refuse_init: Some(libc::EACCES),
        ..f.hello()
    };
    let error = f.mount(refusing, 2).unwrap_err();
    assert!(
        matches!(&error, TransportError::Mount(e) if e.raw_os_error() == Some(libc::EACCES)),
        "{error}"
    );
    f.assert_ended();

    let session = f.mount(f.hello(), 2).unwrap();
    assert_eq!(fs::read(f.mnt.join("hello")).unwrap(), CONTENT);
    session.unmount().unwrap();
}
