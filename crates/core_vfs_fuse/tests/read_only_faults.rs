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

//! The read-only adapter on a mount when the file system panics, and when an
//! answer has to wait after the unmount.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;
#[path = "common/tree.rs"]
mod tree;

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::num::NonZeroUsize;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::VfsCore;
use core_vfs_fuse::Answer;
use core_vfs_fuse::DirectoryEntry;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::ReadOnly;
use core_vfs_fuse::ReadOperations;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::Wait;
use core_vfs_fuse::WaitLimits;

use crate::common::MountPoint;
use crate::common::can_mount;
use crate::common::eventually;
use crate::common::mount_entry;
use crate::tree::HeldFs;
use crate::tree::Tree;

const WORKERS: usize = 2;

fn number(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

fn limits() -> WaitLimits {
    WaitLimits {
        short: number(2),
        listing: number(2),
        small_content: number(2),
        large_content: number(2),
    }
}

fn config() -> SessionConfig {
    SessionConfig::with_long_waits("faults", number(WORKERS))
}

/// A core whose reads wait, and panic with the inode locked.
struct Panics(Arc<VfsCore>);

impl ReadOperations for Panics {
    fn lookup(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<LookupResult> {
        ReadOperations::lookup(&*self.0, op, parent, name)
    }
    fn getattr(&self, op: &OpContext, ino: InodeId) -> Answer<AttrResult> {
        ReadOperations::getattr(&*self.0, op, ino)
    }
    fn readlink(&self, op: &OpContext, ino: InodeId) -> Answer<OsString> {
        ReadOperations::readlink(&*self.0, op, ino)
    }
    fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<FileHandle> {
        ReadOperations::open(&*self.0, op, ino, flags)
    }
    fn read(&self, op: &OpContext, ino: InodeId, _: FileHandle, _: u64, _: u32) -> Answer<Vec<u8>> {
        let (core, op) = (self.0.clone(), *op);
        Answer::pending(Wait::LargeContent, move || {
            let context = core.create_context(&op);
            let inode = context.inode_store.get_inode(ino).unwrap();
            let _locked = inode.lock().unwrap();
            panic!("expected by the test");
        })
    }
    fn release(&self, _: &OpContext, _: InodeId, _: FileHandle) -> VfsResult<()> {
        Ok(())
    }
    fn opendir(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        ReadOperations::opendir(&*self.0, op, ino, flags)
    }
    fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
    ) -> Answer<Vec<DirectoryEntry>> {
        ReadOperations::readdir(&*self.0, op, ino, fh, offset)
    }
    fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        ReadOperations::releasedir(&*self.0, op, ino, fh)
    }
}

/// One file whose backend panicked. The core then panics on every call for
/// that inode, on the session's workers, and each of them is lost for good.
#[test]
fn a_file_that_panicked_does_not_end_the_mount() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let tree = Tree::new(at.owner);
    for name in ["bad", "good"] {
        tree.file(InodeId::ROOT, name, b"text");
    }
    let operations = Arc::new(ReadOnly::new(Panics(Arc::new(tree.core)), limits()));
    let session = Session::mount(operations, &at.path, &config(), &Invalidator::new()).unwrap();
    // On a thread, because a request that no worker takes never ends.
    let ask = |what: fn(std::path::PathBuf) -> std::io::Result<u64>, name: &str| {
        let (path, (done, answer)) = (at.path.join(name), mpsc::channel());
        thread::spawn(move || done.send(what(path).map_err(|e| e.raw_os_error())));
        answer.recv_timeout(Duration::from_secs(5))
    };
    let size = |path| fs::metadata(path).map(|metadata| metadata.len());
    let eio = Ok(Err(Some(libc::EIO)));
    assert_eq!(ask(|path| fs::read(path).map(|_| 0), "bad"), eio);
    for _ in 0..=WORKERS {
        assert_eq!(ask(size, "bad"), eio);
    }
    assert!(mount_entry(&at.path).is_some(), "the mount is gone");
    assert_eq!(ask(size, "good"), Ok(Ok(4)));
    session.unmount().unwrap();
}

/// "Then serves the processes that still use it until the last one lets go."
#[test]
fn an_open_file_can_be_read_after_the_unmount_when_an_answer_has_to_wait() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let tree = Tree::new(at.owner);
    tree.file(InodeId::ROOT, "f", b"text");
    let fs = HeldFs::new(tree);
    let operations = Arc::new(ReadOnly::new(fs.clone(), limits()));
    let session = Session::mount(operations, &at.path, &config(), &Invalidator::new()).unwrap();
    let file = fs::File::open(at.path.join("f")).unwrap();
    let ino = InodeId::new(file.metadata().unwrap().ino());
    let unmount = thread::spawn(move || session.unmount());
    eventually("the unmount", || mount_entry(&at.path).is_none());
    thread::sleep(Duration::from_millis(100));

    fs.update(|state| {
        state.held.insert(ino);
    });
    let release = {
        let fs = fs.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            fs.release_all();
        })
    };
    let mut buffer = [0; 4];
    let read = file.read_at(&mut buffer, 0).map_err(|e| e.raw_os_error());
    release.join().unwrap();
    drop(file);
    unmount.join().unwrap().unwrap();
    assert_eq!(read, Ok(4));
}

/// Kills a program in a read whose answer waits, when the mount has left the
/// tree. Returns whether the connection ends before the answer.
fn connection_ends_before_the_answer(direct: bool) -> bool {
    let at = MountPoint::new();
    let tree = Tree::new(at.owner);
    // Enough to be read ahead, which the kernel does in the background.
    tree.file(InodeId::ROOT, "f", &vec![b'x'; 256 * 1024]);
    let fs = HeldFs::new(tree);
    let operations = Arc::new(ReadOnly::new(fs.clone(), limits()));
    let session = Session::mount(operations, &at.path, &config(), &Invalidator::new()).unwrap();
    let path = at.path.join("f");
    let ino = InodeId::new(fs::metadata(&path).unwrap().ino());
    fs.update(|state| {
        state.held.insert(ino);
    });
    let mut program = Command::new("dd")
        .arg(format!("if={}", path.display()))
        .args(["of=/dev/null", "bs=128K"])
        .args(direct.then_some("iflag=direct"))
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    fs.wait("the read", |state| state.started > 0);
    let unmount = thread::spawn(move || session.unmount());
    eventually("the unmount", || mount_entry(&at.path).is_none());
    program.kill().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while fs.state().ended == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    let ended = fs.state().ended == 1;
    if ended {
        // It closed its files, which comes shortly before it can be reaped.
        program.wait().unwrap();
    } else {
        assert!(program.try_wait().unwrap().is_none(), "the program is gone");
    }
    fs.release_all();
    unmount.join().unwrap().unwrap();
    program.wait().unwrap();
    assert_eq!(fs.state().ended, 1);
    ended
}

/// The kernel lets a killed program go at once if it waits for a page that is
/// being read, but not if it waits for the answer itself. The session then has
/// to wait, too, which is why a pending answer needs a deadline of its own.
#[test]
fn a_program_killed_in_a_direct_read_holds_the_session_until_the_answer() {
    if !can_mount() {
        return;
    }
    assert!(connection_ends_before_the_answer(false), "a cached read");
    assert!(!connection_ends_before_the_answer(true), "a direct read");
}
