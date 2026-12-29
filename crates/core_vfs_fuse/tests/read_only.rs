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

//! The read-only adapter on a mount, over a `VfsCore` in memory.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;
#[path = "common/tree.rs"]
mod tree;

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read as _;
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs_fuse::AttrChanges;
use core_vfs_fuse::AttrReply;
use core_vfs_fuse::CreateReply;
use core_vfs_fuse::DataReply;
use core_vfs_fuse::EmptyReply;
use core_vfs_fuse::EntryReply;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::OpenReply;
use core_vfs_fuse::Operations;
use core_vfs_fuse::ReadOnly;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::TransportError;
use core_vfs_fuse::WaitLimits;

use crate::common::LONG;
use crate::common::MountPoint;
use crate::common::PATIENCE;
use crate::common::abort;
use crate::common::abort_connection;
use crate::common::can_mount;
use crate::common::eventually;
use crate::common::fusermount;
use crate::common::mount_entry;
use crate::common::read_direct;
use crate::tree::HeldFs;
use crate::tree::Tree;

const ROOT: InodeId = InodeId::ROOT;

fn number(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).unwrap()
}

fn limits(n: usize) -> WaitLimits {
    WaitLimits {
        short: number(n),
        listing: number(n),
        small_content: number(n),
        large_content: number(n),
    }
}

/// One worker, so a request that occupied it would stop all others, and cache
/// timeouts that the adapter must not use.
fn config() -> SessionConfig {
    SessionConfig {
        cache: LONG,
        ..SessionConfig::with_long_waits("read-only", number(1))
    }
}

struct Mounted {
    // Before the mount point: it unmounts when dropped.
    session: Session,
    fs: HeldFs,
    invalidator: Invalidator,
    at: MountPoint,
}

/// Mounts what `fill` puts into the root. At most `waiting` answers of each
/// kind wait.
fn mount(waiting: usize, fill: impl FnOnce(&Tree)) -> Mounted {
    let at = MountPoint::new();
    let tree = Tree::new(at.owner);
    fill(&tree);
    let fs = HeldFs::new(tree);
    let invalidator = Invalidator::new();
    let operations = Arc::new(ReadOnly::new(fs.clone(), limits(waiting)));
    let session = Session::mount(operations, &at.path, &config(), &invalidator).unwrap();
    Mounted {
        session,
        fs,
        invalidator,
        at,
    }
}

impl Mounted {
    /// Holds the reads of `name` from now on.
    fn hold(&self, name: &str) {
        let ino = InodeId::new(fs::metadata(self.at.path.join(name)).unwrap().ino());
        self.fs.update(|state| {
            state.held.insert(ino);
        });
    }

    fn read_in_background(&self, name: &str) -> thread::JoinHandle<io::Result<Vec<u8>>> {
        let path = self.at.path.join(name);
        thread::spawn(move || read_direct(&path))
    }
}

fn errno<T: std::fmt::Debug>(result: io::Result<T>) -> i32 {
    result.unwrap_err().raw_os_error().unwrap()
}

/// What `access` says, which only a program can ask without unsafe code.
fn may(flag: &str, path: &Path) -> bool {
    Command::new("sh")
        .args(["-c", "test \"$1\" \"$2\"", "sh", flag])
        .arg(path)
        .status()
        .unwrap()
        .success()
}

#[test]
fn a_tree_can_be_read() {
    if !can_mount() {
        return;
    }
    // More entries than the core lists at a time.
    let names: BTreeSet<_> = (0..700).map(|n| format!("file-{n:03}")).collect();
    let long: Vec<u8> = (0..300_000_u32).map(|n| (n % 251) as u8).collect();
    let m = mount(4, |tree| {
        let sub = tree.directory(ROOT, "sub");
        for name in &names {
            tree.file(sub, name, name.as_bytes());
        }
        tree.file(ROOT, "long", &long);
        tree.symlink(ROOT, "link", "sub/file-007");
    });
    let root = &m.at.path;
    let listed = fs::read_dir(root.join("sub")).unwrap();
    let listed: Vec<_> = listed
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(listed.len(), names.len());
    assert_eq!(listed.into_iter().collect::<BTreeSet<_>>(), names);
    assert_eq!(fs::read(root.join("long")).unwrap(), long);
    assert_eq!(read_direct(&root.join("long")).unwrap(), long);
    assert_eq!(fs::metadata(root.join("long")).unwrap().len(), 300_000);
    assert_eq!(
        fs::read_link(root.join("link")).unwrap(),
        Path::new("sub/file-007")
    );
    assert_eq!(fs::read(root.join("link")).unwrap(), b"file-007");
    assert_eq!(errno(fs::read(root.join("none"))), libc::ENOENT);
    // Nothing to sync is not an error.
    File::open(root.join("long")).unwrap().sync_all().unwrap();
    File::open(root).unwrap().sync_all().unwrap();
    m.session.unmount().unwrap();
}

/// Tries every change below `root`, which has a file `f`, a directory `d` and
/// an empty one, `empty`.
fn assert_changes_refused(root: &Path) {
    let file = root.join("f");
    let new = root.join("new");
    let read = || File::open(&file).unwrap();
    let open = |options: &mut OpenOptions| options.open(&file).map(drop);
    let truncating = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_TRUNC)
        .clone();
    let attempts = [
        ("open to write", open(OpenOptions::new().write(true))),
        ("open to append", open(OpenOptions::new().append(true))),
        ("open to truncate", open(&mut truncating.clone())),
        ("create", File::create(&new).map(drop)),
        ("mknod", UnixListener::bind(&new).map(drop)),
        ("mkdir", fs::create_dir(&new)),
        ("symlink", std::os::unix::fs::symlink("f", &new)),
        ("link", fs::hard_link(&file, &new)),
        ("rename", fs::rename(&file, &new)),
        ("unlink", fs::remove_file(&file)),
        ("rmdir", fs::remove_dir(root.join("empty"))),
        (
            "chmod",
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)),
        ),
        ("utimes", read().set_modified(SystemTime::UNIX_EPOCH)),
    ];
    for (what, result) in attempts {
        assert_eq!(errno(result), libc::EROFS, "{what}");
    }
}

fn changeable(tree: &Tree) {
    tree.file(ROOT, "f", b"as it was");
    tree.directory(ROOT, "empty");
}

fn assert_unchanged(root: &Path) {
    let names: BTreeSet<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["empty", "f"].map(Into::into).into());
    assert_eq!(fs::read(root.join("f")).unwrap(), b"as it was");
    let mode = fs::metadata(root.join("f")).unwrap().mode();
    assert_eq!(mode & 0o777, 0o644);
}

#[test]
fn the_kernel_refuses_every_change_and_access_agrees() {
    if !can_mount() {
        return;
    }
    let m = mount(1, changeable);
    assert_changes_refused(&m.at.path);
    assert_unchanged(&m.at.path);
    for name in ["", "f", "empty"] {
        let path = m.at.path.join(name);
        assert!(may("-r", &path), "{name}");
        assert!(!may("-w", &path), "{name}");
    }
    m.session.unmount().unwrap();
}

/// The adapter on a mount that is not read-only, so that changes reach it.
struct Writable(ReadOnly<HeldFs>);

impl Operations for Writable {
    fn connection_ended(&self) {
        self.0.connection_ended();
    }
    fn lookup(&self, op: &OpContext, parent: InodeId, name: &OsStr, reply: EntryReply) {
        self.0.lookup(op, parent, name, reply);
    }
    fn getattr(&self, op: &OpContext, ino: InodeId, fh: Option<FileHandle>, reply: AttrReply) {
        self.0.getattr(op, ino, fh, reply);
    }
    fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags, reply: OpenReply) {
        self.0.open(op, ino, flags, reply);
    }
    fn read(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
        reply: DataReply,
    ) {
        self.0.read(op, ino, fh, offset, size, reply);
    }
    fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        self.0.release(op, ino, fh, reply);
    }
    fn opendir(&self, op: &OpContext, ino: InodeId, flags: OpenFlags, reply: OpenReply) {
        self.0.opendir(op, ino, flags, reply);
    }
    fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        reply: core_vfs_fuse::DirectoryReply,
    ) {
        self.0.readdir(op, ino, fh, offset, reply);
    }
    fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        self.0.releasedir(op, ino, fh, reply);
    }
    fn flush(&self, op: &OpContext, ino: InodeId, fh: FileHandle, reply: EmptyReply) {
        self.0.flush(op, ino, fh, reply);
    }
    fn fsync(&self, op: &OpContext, ino: InodeId, fh: FileHandle, data: bool, reply: EmptyReply) {
        self.0.fsync(op, ino, fh, data, reply);
    }
    fn fsyncdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        data: bool,
        reply: EmptyReply,
    ) {
        self.0.fsyncdir(op, ino, fh, data, reply);
    }
    fn setattr(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: Option<FileHandle>,
        changes: AttrChanges,
        reply: AttrReply,
    ) {
        self.0.setattr(op, ino, fh, changes, reply);
    }
    fn mknod(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        reply: EntryReply,
    ) {
        self.0.mknod(op, parent, name, mode, umask, rdev, reply);
    }
    fn mkdir(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: EntryReply,
    ) {
        self.0.mkdir(op, parent, name, mode, umask, reply);
    }
    fn symlink(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        target: &OsStr,
        reply: EntryReply,
    ) {
        self.0.symlink(op, parent, name, target, reply);
    }
    fn unlink(&self, op: &OpContext, parent: InodeId, name: &OsStr, reply: EmptyReply) {
        self.0.unlink(op, parent, name, reply);
    }
    fn rmdir(&self, op: &OpContext, parent: InodeId, name: &OsStr, reply: EmptyReply) {
        self.0.rmdir(op, parent, name, reply);
    }
    fn rename(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        new_parent: InodeId,
        new_name: &OsStr,
        flags: RenameFlags,
        reply: EmptyReply,
    ) {
        self.0
            .rename(op, parent, name, new_parent, new_name, flags, reply);
    }
    fn link(
        &self,
        op: &OpContext,
        ino: InodeId,
        new_parent: InodeId,
        new_name: &OsStr,
        reply: EntryReply,
    ) {
        self.0.link(op, ino, new_parent, new_name, reply);
    }
    fn create(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: OpenFlags,
        reply: CreateReply,
    ) {
        self.0.create(op, parent, name, mode, umask, flags, reply);
    }
}

#[test]
fn the_adapter_refuses_every_change_by_itself() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let tree = Tree::new(at.owner);
    changeable(&tree);
    let operations = Arc::new(Writable(ReadOnly::new(HeldFs::new(tree), limits(1))));
    let session = Session::mount(operations, &at.path, &config(), &Invalidator::new()).unwrap();
    // The kernel would let the changes pass.
    assert!(may("-w", &at.path.join("f")));
    assert_changes_refused(&at.path);
    assert_unchanged(&at.path);
    session.unmount().unwrap();
}

/// More answers wait than may at a time, and there is one worker.
#[test]
fn reads_that_wait_hold_up_nothing_else() {
    if !can_mount() {
        return;
    }
    let m = mount(2, |tree| {
        for name in ["held", "other"] {
            tree.file(ROOT, name, name.as_bytes());
        }
        tree.directory(ROOT, "sub");
    });
    m.hold("held");
    let readers = [(); 5].map(|()| m.read_in_background("held"));
    m.fs.wait("the reads", |state| {
        state.offered == 5 && state.started == 2
    });
    let root = &m.at.path;
    assert_eq!(read_direct(&root.join("other")).unwrap(), b"other");
    assert_eq!(fs::metadata(root.join("held")).unwrap().len(), 4);
    assert_eq!(fs::read_dir(root).unwrap().count(), 3);
    assert_eq!(errno(fs::read(root.join("none"))), libc::ENOENT);
    assert_eq!(m.fs.state().started, 2);
    m.fs.release_all();
    for reader in readers {
        assert_eq!(reader.join().unwrap().unwrap(), b"held");
    }
    m.session.unmount().unwrap();
}

/// Reads through the page cache are background requests, and the kernel sends
/// 16 at a time by default.
#[test]
fn many_cached_reads_that_wait_do_not_hold_up_another_file() {
    if !can_mount() {
        return;
    }
    // Large enough to be read ahead, which is what the kernel limits.
    let content = vec![b'x'; 256 * 1024];
    let held: Vec<_> = (0..20).map(|n| format!("held-{n}")).collect();
    let m = mount(2, |tree| {
        for name in held.iter().map(String::as_str).chain(["other"]) {
            tree.file(ROOT, name, &content);
        }
    });
    let mut readers = Vec::new();
    for name in &held {
        m.hold(name);
        let path = m.at.path.join(name);
        readers.push(thread::spawn(move || fs::read(path)));
    }
    m.fs.wait("the reads", |state| state.offered >= held.len());
    assert_eq!(fs::read(m.at.path.join("other")).unwrap(), content);
    m.fs.release_all();
    for reader in readers {
        assert_eq!(reader.join().unwrap().unwrap(), content);
    }
    m.session.unmount().unwrap();
}

/// By default the kernel sends the lookups of a directory one by one.
#[test]
fn a_lookup_that_waits_does_not_hold_up_its_directory() {
    if !can_mount() {
        return;
    }
    let m = mount(1, |tree| {
        for name in ["held", "other"] {
            tree.file(ROOT, name, name.as_bytes());
        }
    });
    m.fs.update(|state| {
        state.held_names.insert("held".into());
    });
    let waits = m.read_in_background("held");
    m.fs.wait("the lookup", |state| state.started == 1);
    assert_eq!(read_direct(&m.at.path.join("other")).unwrap(), b"other");
    assert_eq!(fs::read_dir(&m.at.path).unwrap().count(), 2);
    m.fs.release_all();
    assert_eq!(waits.join().unwrap().unwrap(), b"held");
    m.session.unmount().unwrap();
}

#[test]
fn the_error_of_a_read_that_waited_reaches_the_program() {
    if !can_mount() {
        return;
    }
    let m = mount(1, |tree| {
        tree.file(ROOT, "held", b"held");
    });
    m.hold("held");
    m.fs.update(|state| state.failure = Some(libc::EHOSTUNREACH));
    let reader = m.read_in_background("held");
    m.fs.wait("the read", |state| state.started == 1);
    m.fs.release_all();
    assert_eq!(errno(reader.join().unwrap()), libc::EHOSTUNREACH);
    m.session.unmount().unwrap();
}

/// A program that still uses the mount gets every answer, those included that
/// had not started when the mount left the tree.
#[test]
fn an_unmount_leaves_the_reads_that_have_not_started_in_the_queue() {
    if !can_mount() {
        return;
    }
    let m = mount(1, |tree| {
        tree.file(ROOT, "held", b"held");
    });
    m.hold("held");
    let first = m.read_in_background("held");
    m.fs.wait("the first read", |state| state.started == 1);
    let queued = [(); 3].map(|()| m.read_in_background("held"));
    m.fs.wait("the other reads", |state| state.offered == 4);
    let session = m.session;
    let unmount = thread::spawn(move || session.unmount());
    eventually("the unmount", || mount_entry(&m.at.path).is_none());
    thread::sleep(Duration::from_millis(100));
    assert!(!unmount.is_finished());
    let ends = || {
        let state = m.fs.state();
        (state.given_up, state.ended)
    };
    assert_eq!(ends(), (0, 0));
    m.fs.release_all();
    for reader in queued.into_iter().chain([first]) {
        assert_eq!(reader.join().unwrap().unwrap(), b"held");
    }
    unmount.join().unwrap().unwrap();
    assert_eq!(ends(), (0, 1));
}

/// Contents may take hours, and every thread for them is taken.
#[test]
fn large_contents_that_wait_do_not_hold_up_a_small_file() {
    if !can_mount() {
        return;
    }
    let m = mount(2, |tree| {
        for name in ["large", "small"] {
            tree.file(ROOT, name, name.as_bytes());
        }
    });
    let ino = |name| InodeId::new(fs::metadata(m.at.path.join(name)).unwrap().ino());
    let (large, small) = (ino("large"), ino("small"));
    m.fs.update(|state| {
        state.large.insert(large);
        state.held.extend([large, small]);
    });
    let readers = [(); 5].map(|()| m.read_in_background("large"));
    m.fs.wait("the large reads", |state| {
        state.offered == 5 && state.started == 2
    });
    // This one waits, too, and three others came before it.
    let reader = m.read_in_background("small");
    m.fs.wait("the small read", |state| state.started == 3);
    m.fs.update(|state| {
        state.held.remove(&small);
    });
    assert_eq!(reader.join().unwrap().unwrap(), b"small");
    assert!(readers.iter().all(|reader| !reader.is_finished()));
    m.fs.release_all();
    for reader in readers {
        assert_eq!(reader.join().unwrap().unwrap(), b"large");
    }
    m.session.unmount().unwrap();
}

#[test]
fn contents_that_wait_do_not_hold_up_a_short_answer() {
    if !can_mount() {
        return;
    }
    for large in [false, true] {
        let m = mount(2, |tree| {
            for name in ["large", "other"] {
                tree.file(ROOT, name, name.as_bytes());
            }
        });
        let other = InodeId::new(fs::metadata(m.at.path.join("other")).unwrap().ino());
        if large {
            let file = InodeId::new(fs::metadata(m.at.path.join("large")).unwrap().ino());
            m.fs.update(|state| {
                state.large.insert(file);
            });
        }
        m.hold("large");
        let readers = [(); 5].map(|()| m.read_in_background("large"));
        m.fs.wait("the reads", |state| {
            state.offered == 5 && state.started == 2
        });
        // Both kinds of answers wait now, and this one is behind three others.
        m.fs.update(|state| {
            state.held_attributes.insert(other);
            state.held_names.insert("other".into());
        });
        let path = m.at.path.join("other");
        let size = thread::spawn(move || fs::metadata(path).unwrap().len());
        m.fs.wait("the lookup", |state| state.started == 3);
        m.fs.update(|state| {
            state.held_attributes.clear();
            state.held_names.clear();
        });
        assert_eq!(size.join().unwrap(), 5);
        assert_eq!(m.fs.state().given_up, 0);
        assert!(readers.iter().all(|reader| !reader.is_finished()));
        m.fs.release_all();
        for reader in readers {
            assert_eq!(reader.join().unwrap().unwrap(), b"large");
        }
        m.session.unmount().unwrap();
    }
}

/// Every thread for listings waits, and more of them queue.
#[test]
fn listings_that_wait_do_not_hold_up_a_short_answer() {
    if !can_mount() {
        return;
    }
    let m = mount(2, |tree| {
        tree.directory(ROOT, "slow");
        tree.file(ROOT, "other", b"other");
    });
    let ino = |name| InodeId::new(fs::metadata(m.at.path.join(name)).unwrap().ino());
    let (slow, other) = (ino("slow"), ino("other"));
    m.fs.update(|state| {
        state.held_directories.insert(slow);
    });
    let path = m.at.path.join("slow");
    let listings = [(); 5].map(|()| {
        let path = path.clone();
        thread::spawn(move || fs::read_dir(path).unwrap().count())
    });
    m.fs.wait("the listings", |state| {
        state.offered == 5 && state.started == 2
    });
    // This one waits, too, but among those of its own kind.
    m.fs.update(|state| {
        state.held_attributes.insert(other);
    });
    let path = m.at.path.join("other");
    let size = thread::spawn(move || fs::metadata(path).unwrap().len());
    m.fs.wait("the attributes", |state| state.started == 3);
    m.fs.update(|state| state.held_attributes.clear());
    assert_eq!(size.join().unwrap(), 5);
    assert!(listings.iter().all(|listing| !listing.is_finished()));
    m.fs.release_all();
    for listing in listings {
        assert_eq!(listing.join().unwrap(), 0);
    }
    m.session.unmount().unwrap();
}

/// However a session ends, the file system hears of it once.
#[test]
fn the_end_of_the_connection_is_announced_once() {
    if !can_mount() {
        return;
    }
    type End = fn(Session, &Path);
    let ends: [(&str, End); 4] = [
        ("unmount", |session, _| session.unmount().unwrap()),
        ("outside", |session, path| {
            fusermount("-uz", path);
            session.join().unwrap();
        }),
        ("abort", |session, path| {
            abort_connection(path);
            session.unmount().unwrap();
        }),
        ("drop", |session, _| drop(session)),
    ];
    for (name, end) in ends {
        let m = mount(1, |tree| {
            tree.file(ROOT, "f", b"text");
        });
        assert_eq!(read_direct(&m.at.path.join("f")).unwrap(), b"text");
        assert_eq!(m.fs.state().ended, 0, "{name}");
        end(m.session, &m.at.path);
        assert_eq!(m.fs.state().ended, 1, "{name}");
    }
}

/// Without that, the stop would take as long as the answer.
#[test]
fn an_answer_that_runs_is_cancelled_when_the_connection_has_ended() {
    if !can_mount() {
        return;
    }
    let m = mount(1, |tree| {
        tree.file(ROOT, "held", b"held");
    });
    m.hold("held");
    let reader = m.read_in_background("held");
    m.fs.wait("the read", |state| state.started == 1);
    abort_connection(&m.at.path);
    let start = Instant::now();
    m.session.unmount().unwrap();
    assert!(start.elapsed() < PATIENCE / 2, "{:?}", start.elapsed());
    reader.join().unwrap().unwrap_err();
}

/// Nobody calls `unmount` then: the session ends from the kernel's side.
#[test]
fn an_aborted_connection_gives_up_the_reads_that_have_not_started() {
    if !can_mount() {
        return;
    }
    let m = mount(1, |tree| {
        tree.file(ROOT, "held", b"held");
    });
    m.hold("held");
    let readers = [(); 4].map(|()| m.read_in_background("held"));
    m.fs.wait("the reads", |state| {
        state.offered == 4 && state.started == 1
    });
    abort_connection(&m.at.path);
    m.fs.wait("the end of the queue", |state| state.given_up == 3);
    for reader in readers {
        reader.join().unwrap().unwrap_err();
    }
    m.fs.release_all();
    m.session.unmount().unwrap();
    assert_eq!(mount_entry(&m.at.path), None);
    assert_eq!(m.fs.state().started, 1);
}

/// The core allows caching everything, and the session has long timeouts.
#[test]
fn the_kernel_keeps_nothing() {
    if !can_mount() {
        return;
    }
    let m = mount(1, |tree| {
        tree.file(ROOT, "f", b"before");
    });
    let path = m.at.path.join("f");
    let ino = InodeId::new(fs::metadata(&path).unwrap().ino());
    let asked = |op: &str, what: &dyn Fn()| {
        what();
        let before = m.fs.calls(op);
        what();
        assert!(m.fs.calls(op) > before, "{op} was not asked again");
    };
    asked("lookup", &|| {
        assert!(fs::metadata(&path).unwrap().is_file())
    });
    asked("lookup", &|| {
        assert_eq!(errno(fs::metadata(m.at.path.join("none"))), libc::ENOENT);
    });
    let open = File::open(&path).unwrap();
    asked("getattr", &|| assert!(open.metadata().unwrap().is_file()));
    drop(open);
    // Neither the size nor any time tells the kernel of this change.
    assert_eq!(fs::read(&path).unwrap(), b"before");
    m.fs.tree().write(ino, b"after!");
    assert_eq!(fs::read(&path).unwrap(), b"after!");
    m.session.unmount().unwrap();
}

#[test]
fn every_call_has_the_caller_and_the_origin() {
    if !can_mount() {
        return;
    }
    let m = mount(1, |tree| {
        tree.file(ROOT, "f", b"text");
        tree.symlink(ROOT, "link", "f");
    });
    let root = &m.at.path;
    assert_eq!(read_direct(&root.join("link")).unwrap(), b"text");
    fs::metadata(root.join("f")).unwrap();
    assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    let owner = m.at.owner;
    // The kernel tells the thread, not the process.
    let thread = fs::read_link("/proc/thread-self").unwrap();
    let thread = thread
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let origin = m.invalidator.origin();
    m.session.unmount().unwrap();
    let state = m.fs.state();
    for op in [
        "lookup", "getattr", "readlink", "open", "read", "opendir", "readdir",
    ] {
        let calls: Vec<_> = state.calls.iter().filter(|(name, _)| *name == op).collect();
        // Not all of them: any program of this user may look at the mount, for
        // example one that goes through all mounts.
        let ours = calls
            .iter()
            .any(|(_, caller)| caller.user.pid == Some(thread));
        assert!(ours, "{op}: none from this thread: {calls:?}");
        for (_, caller) in calls {
            assert_eq!((caller.user.uid, caller.user.gid), owner, "{op}");
            assert!(caller.user.pid.is_some_and(|pid| pid != 0), "{op}");
        }
    }
    for op in ["release", "releasedir"] {
        assert!(state.calls.iter().any(|(name, _)| *name == op), "{op}");
    }
    // The kernel sends no caller with a release.
    assert!(state.calls.iter().all(|(_, op)| op.origin == origin));
}

impl Mounted {
    fn ino(&self, name: &str) -> InodeId {
        InodeId::new(fs::metadata(self.at.path.join(name)).unwrap().ino())
    }

    /// Holds the opens of the directory `name` from now on.
    fn hold_directory(&self, name: &str) {
        let ino = self.ino(name);
        self.fs.update(|state| {
            state.held_directories.insert(ino);
        });
    }

    fn list_in_background(&self, name: &str) -> thread::JoinHandle<io::Result<usize>> {
        let path = self.at.path.join(name);
        thread::spawn(move || Ok(fs::read_dir(path)?.count()))
    }
}

/// `opened` handles were opened, and each was released once.
fn assert_all_released(fs: &HeldFs, opened: usize) {
    let state = fs.state();
    assert_eq!(state.opened, opened);
    assert_eq!(state.open, []);
    assert_eq!(state.wrong_releases, 0);
}

fn two_directories(tree: &Tree) {
    for name in ["held", "other"] {
        let directory = tree.directory(ROOT, name);
        tree.file(directory, "f", b"text");
    }
}

#[test]
fn a_directory_that_opens_slowly_holds_up_nothing_else() {
    if !can_mount() {
        return;
    }
    let m = mount(1, two_directories);
    m.hold_directory("held");
    let listing = m.list_in_background("held");
    m.fs.wait("the open", |state| state.started == 1);
    // The only thread for answers that wait is taken, and so would be the only
    // worker.
    let other = m.list_in_background("other");
    eventually("the other directory", || other.is_finished());
    assert_eq!(other.join().unwrap().unwrap(), 1);
    let held = m.at.path.join("held/f");
    assert_eq!(read_direct(&held).unwrap(), b"text");
    assert!(!listing.is_finished());
    m.fs.release_all();
    assert_eq!(listing.join().unwrap().unwrap(), 1);
    m.session.unmount().unwrap();
    assert_all_released(&m.fs, 3);
}

#[test]
fn the_error_of_an_opendir_that_waited_reaches_the_program() {
    if !can_mount() {
        return;
    }
    let m = mount(1, two_directories);
    m.hold_directory("held");
    m.fs.update(|state| state.failure = Some(libc::EHOSTUNREACH));
    let path = m.at.path.join("held");
    // Only the open, and no listing.
    let open = thread::spawn(move || File::open(path).map(drop));
    m.fs.wait("the open", |state| state.started == 1);
    m.fs.release_all();
    assert_eq!(errno(open.join().unwrap()), libc::EHOSTUNREACH);
    assert_eq!(m.fs.calls("readdir"), 0);
    m.session.unmount().unwrap();
    assert_eq!(m.fs.calls("releasedir"), 0);
    assert_all_released(&m.fs, 0);
}

/// The kernel waits for the answer of an open even if the program was killed,
/// and then releases the handle itself.
#[test]
fn a_program_killed_while_a_directory_opens_leaves_no_handle() {
    if !can_mount() {
        return;
    }
    let m = mount(1, two_directories);
    m.hold_directory("held");
    let mut program = Command::new("ls")
        .arg(m.at.path.join("held"))
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    m.fs.wait("the open", |state| state.started == 1);
    program.kill().unwrap();
    thread::sleep(Duration::from_millis(300));
    assert!(program.try_wait().unwrap().is_none(), "it did not wait");
    m.fs.release_all();
    program.wait().unwrap();
    // Not only at the end of the session, which may be days away.
    m.fs.wait("the release", |state| {
        state.opened == 1 && state.open.is_empty()
    });
    m.session.unmount().unwrap();
    assert_all_released(&m.fs, 1);
}

/// Ends the connection while a directory opens, another open is behind it in
/// the queue, and a program has a file and a directory open.
#[test]
fn a_connection_that_ends_leaves_no_handle() {
    if !can_mount() {
        return;
    }
    let m = mount(1, |tree| {
        two_directories(tree);
        tree.file(ROOT, "f", b"text");
    });
    m.hold_directory("held");
    let file = File::open(m.at.path.join("f")).unwrap();
    let directory = File::open(m.at.path.join("other")).unwrap();
    let opens = [(); 2].map(|()| m.list_in_background("held"));
    m.fs.wait("the opens", |state| {
        state.offered == 2 && state.started == 1
    });
    // The handle is made after the end, when nobody can learn of it.
    m.fs.update(|state| state.cancels_nothing = true);
    abort_connection(&m.at.path);
    m.session.unmount().unwrap();
    for open in opens {
        open.join().unwrap().unwrap_err();
    }
    assert_eq!(m.fs.state().given_up, 1);
    assert_all_released(&m.fs, 3);
    drop((file, directory));
}

/// The same for a file, whose open never waits but can be slow.
#[test]
fn a_file_opened_after_the_connection_was_aborted_is_released() {
    if !can_mount() {
        return;
    }
    let m = mount(1, |tree| {
        tree.file(ROOT, "f", b"text");
    });
    let ino = m.ino("f");
    // The only worker is busy later.
    let device = fs::metadata(&m.at.path).unwrap().dev();
    m.fs.update(|state| {
        state.held_opens.insert(ino);
    });
    let path = m.at.path.join("f");
    let open = thread::spawn(move || File::open(path).map(drop));
    eventually("the open", || m.fs.calls("open") == 1);
    abort(device);
    open.join().unwrap().unwrap_err();
    m.fs.release_all();
    m.session.unmount().unwrap();
    assert_all_released(&m.fs, 1);
}

/// Its queues and handles belong to one session, whose end would take those of
/// the other along.
#[test]
fn a_second_mount_of_the_same_adapter_is_refused_and_does_not_harm_the_first() {
    if !can_mount() {
        return;
    }
    let (at, other) = (MountPoint::new(), MountPoint::new());
    let tree = Tree::new(at.owner);
    let held = tree.file(ROOT, "held", b"slow");
    let fs = HeldFs::new(tree);
    let operations = Arc::new(ReadOnly::new(fs.clone(), limits(1)));
    let mount = |at: &MountPoint| {
        let operations = Arc::clone(&operations);
        Session::mount(operations, &at.path, &config(), &Invalidator::new())
    };
    let first = mount(&at).unwrap();
    let mut open = File::open(at.path.join("held")).unwrap();
    let refused = |result: Result<Session, TransportError>| {
        let error = result.map(drop).unwrap_err();
        assert!(matches!(error, TransportError::Mount(_)), "{error}");
        assert_eq!(error.into_io().raw_os_error(), Some(libc::EBUSY));
        assert_eq!(mount_entry(&other.path), None);
    };
    refused(mount(&other));

    // The handle is still there, and an answer that waits still comes.
    assert_eq!(fs.state().ended, 0);
    fs.update(|state| {
        state.held.insert(held);
    });
    let reader = thread::spawn(move || {
        let mut content = String::new();
        open.read_to_string(&mut content).map(|_| content)
    });
    fs.wait("the read", |state| state.started == 1);
    fs.release_all();
    assert_eq!(reader.join().unwrap().unwrap(), "slow");
    first.unmount().unwrap();
    assert_eq!(fs.state().wrong_releases, 0);

    refused(mount(&other));
}

/// [`ReadOnly`] serves no `readdirplus`, and a kernel that is told to use it
/// would fail every listing. So the mount itself is refused, with `EINVAL`.
#[test]
fn a_read_only_session_with_readdirplus_does_not_mount() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let tree = Tree::new(at.owner);
    tree.file(ROOT, "f", b"text");
    let operations = Arc::new(ReadOnly::new(HeldFs::new(tree), limits(1)));
    let with = |readdirplus| SessionConfig {
        kernel: core_vfs_fuse::KernelOptions {
            readdirplus,
            ..config().kernel
        },
        ..config()
    };
    let refused = Session::mount(
        operations.clone(),
        &at.path,
        &with(true),
        &Invalidator::new(),
    );
    let error = refused.map(drop).unwrap_err().into_io();
    assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
    // The refused mount left the file system free for one that works.
    let session = Session::mount(operations, &at.path, &with(false), &Invalidator::new()).unwrap();
    let listed = fs::read_dir(&at.path).unwrap();
    let names: Vec<_> = listed.map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(names, ["f"]);
    session.unmount().unwrap();
}
