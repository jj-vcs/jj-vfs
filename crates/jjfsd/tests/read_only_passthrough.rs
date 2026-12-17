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

//! Passthrough behind the read-only gate. While the mount takes changes the
//! gate forwards passthrough like any other call. While it is read-only a new
//! open is not offered a backing file, so it is served by jjfsd and its writes
//! fail with `EROFS`; a file offered before the switch stays the kernel's until
//! it is closed (passthrough applies only to overlay files, which are never
//! snapshotted: see the module documentation of `jjfsd::read_only`).

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::ffi::OsStr;
use std::ffi::OsString;
use std::os::unix::fs::FileExt as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;

use core_vfs_reimpl::backends::ReaddirCallback;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::BackingFile;
use core_vfs_reimpl::filesystem::FileAttr;
use core_vfs_reimpl::filesystem::Filesystem;
use core_vfs_reimpl::filesystem::InvalidationNotifier;
use core_vfs_reimpl::filesystem::Opened;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use core_vfs_reimpl::filesystem::StatFs;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::types::RenameFlags;
use core_vfs_reimpl::user_context::UserContext;
use jjfsd::control::ControlHandler as _;
use jjfsd::read_only::GatedFilesystem;
use jjfsd::read_only::WriteGate;
use write_support::owner;
use write_support_dirs::Mount;

/// A mount whose root `.gitignore` ignores `*.o`, committed, and a gated view
/// of it that shares `gate`.
fn gated_mount(gate: &Arc<WriteGate>) -> (Mount, GatedFilesystem) {
    let mut m = Mount::fixture();
    m.write(".gitignore", b"*.o\n");
    let outcome = m.handler().snapshot().unwrap();
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![write_support_dirs::file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        write_support_dirs::file("lib.rs", cas.insert_file(b"lib")),
        write_support_dirs::file("main.rs", cas.insert_file(b"main")),
        write_support_dirs::tree("deep", deep),
    ]);
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::file("a.txt", cas.insert_file(b"alpha")),
        write_support_dirs::tree("src", src),
        write_support_dirs::symlink("link", cas.insert_symlink("a.txt")),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let root = cas.insert_tree(entries);
    m.handler()
        .checkout(&root, Some(outcome.snapshot_gen))
        .unwrap();
    m.env.drain_signals();
    let gated = GatedFilesystem::new(m.fs.clone(), gate.clone());
    (m, gated)
}

fn rdwr() -> OpenFlags {
    OpenFlags::new(libc::O_RDWR)
}

#[test]
fn a_writable_gated_mount_offers_an_ignored_file_for_passthrough() {
    let gate = WriteGate::new();
    let (m, gated) = gated_mount(&gate);
    m.write("a.o", b"built");
    assert!(
        gated.supports_passthrough(),
        "the gate must forward the request for passthrough"
    );
    let ino = m.ino("a.o");
    let opened = gated.open(owner(), ino, rdwr()).unwrap();
    let backing = gated
        .backing_file(owner(), ino, rdwr())
        .expect("an ignored file is offered through the gate");
    let mut seen = [0; 16];
    let n = backing.file.read_at(&mut seen, 0).unwrap();
    assert_eq!(&seen[..n], b"built");
    gated.release(owner(), ino, opened.fh).unwrap();
}

#[test]
fn while_read_only_a_new_open_of_an_ignored_file_is_not_offered_and_its_write_gets_erofs() {
    let gate = WriteGate::new();
    let (m, gated) = gated_mount(&gate);
    m.write("a.o", b"built");
    gate.set_read_only(true);
    let ino = m.ino("a.o");
    let opened = gated.open(owner(), ino, rdwr()).unwrap();
    assert!(
        gated.backing_file(owner(), ino, rdwr()).is_none(),
        "no new passthrough while read-only"
    );
    let error = gated
        .write(owner(), ino, opened.fh, 0, b"more")
        .expect_err("the write goes through jjfsd and is refused");
    assert_eq!(error.errno(), libc::EROFS);
    gated.release(owner(), ino, opened.fh).unwrap();
    assert_eq!(m.read("a.o"), b"built");
}

#[test]
fn a_file_offered_before_the_switch_stays_registered_and_writable_until_closed() {
    let gate = WriteGate::new();
    let (m, gated) = gated_mount(&gate);
    m.write("a.o", b"built");
    let ino = m.ino("a.o");
    let opened = gated.open(owner(), ino, rdwr()).unwrap();
    let backing = gated.backing_file(owner(), ino, rdwr()).unwrap();

    gate.set_read_only(true);
    backing.file.write_all_at(b"BUILT", 0).unwrap();
    // Registered: jjfsd shows the backing file's bytes, not a stale copy, and
    // a second open while held is not offered (the kernel would refuse mixing).
    assert_eq!(m.read("a.o"), b"BUILT");
    assert!(gated.backing_file(owner(), ino, rdwr()).is_none());
    gated.release(owner(), ino, opened.fh).unwrap();
    assert_eq!(m.read("a.o"), b"BUILT", "the write is kept after close");
}

/// An inner filesystem that stops inside `backing_file` until told to go on.
struct Probe {
    inner: Arc<dyn Filesystem>,
    inside: mpsc::Sender<()>,
    go_on: Mutex<mpsc::Receiver<()>>,
}

impl Filesystem for Probe {
    fn init(&self) -> VfsResult<()> {
        self.inner.init()
    }
    fn lookup(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<FileAttr> {
        self.inner.lookup(user, parent, name)
    }
    fn getattr(&self, u: UserContext, i: INodeNo, fh: Option<FileHandle>) -> VfsResult<FileAttr> {
        self.inner.getattr(u, i, fh)
    }
    fn statfs(&self, user: UserContext, ino: INodeNo) -> VfsResult<StatFs> {
        self.inner.statfs(user, ino)
    }
    fn setattr(
        &self,
        u: UserContext,
        i: INodeNo,
        fh: Option<FileHandle>,
        c: SetAttrRequest,
    ) -> VfsResult<FileAttr> {
        self.inner.setattr(u, i, fh, c)
    }
    fn mknod(
        &self,
        u: UserContext,
        p: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
    ) -> VfsResult<FileAttr> {
        self.inner.mknod(u, p, n, mode, umask, rdev)
    }
    fn mkdir(
        &self,
        u: UserContext,
        p: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
    ) -> VfsResult<FileAttr> {
        self.inner.mkdir(u, p, n, mode, umask)
    }
    fn symlink(&self, u: UserContext, p: INodeNo, n: &OsStr, t: &OsStr) -> VfsResult<FileAttr> {
        self.inner.symlink(u, p, n, t)
    }
    fn unlink(&self, u: UserContext, p: INodeNo, n: &OsStr) -> VfsResult<()> {
        self.inner.unlink(u, p, n)
    }
    fn rmdir(&self, u: UserContext, p: INodeNo, n: &OsStr) -> VfsResult<()> {
        self.inner.rmdir(u, p, n)
    }
    fn rename(
        &self,
        u: UserContext,
        p: INodeNo,
        n: &OsStr,
        np: INodeNo,
        nn: &OsStr,
        f: RenameFlags,
    ) -> VfsResult<()> {
        self.inner.rename(u, p, n, np, nn, f)
    }
    fn open(&self, u: UserContext, i: INodeNo, f: OpenFlags) -> VfsResult<Opened> {
        self.inner.open(u, i, f)
    }
    fn supports_passthrough(&self) -> bool {
        self.inner.supports_passthrough()
    }
    fn backing_file(&self, u: UserContext, i: INodeNo, f: OpenFlags) -> Option<BackingFile> {
        let backing = self.inner.backing_file(u, i, f);
        self.inside.send(()).unwrap();
        self.go_on.lock().unwrap().recv().unwrap();
        backing
    }
    fn backing_file_unused(&self, u: UserContext, i: INodeNo) {
        self.inner.backing_file_unused(u, i);
    }
    fn create(
        &self,
        u: UserContext,
        p: INodeNo,
        n: &OsStr,
        mode: u32,
        umask: u32,
        f: OpenFlags,
    ) -> VfsResult<(FileAttr, Opened)> {
        self.inner.create(u, p, n, mode, umask, f)
    }
    fn read(
        &self,
        u: UserContext,
        i: INodeNo,
        fh: FileHandle,
        o: u64,
        s: u32,
    ) -> VfsResult<Vec<u8>> {
        self.inner.read(u, i, fh, o, s)
    }
    fn write(
        &self,
        u: UserContext,
        i: INodeNo,
        fh: FileHandle,
        o: u64,
        d: &[u8],
    ) -> VfsResult<u32> {
        self.inner.write(u, i, fh, o, d)
    }
    fn release(&self, u: UserContext, i: INodeNo, fh: FileHandle) -> VfsResult<()> {
        self.inner.release(u, i, fh)
    }
    fn opendir(&self, u: UserContext, i: INodeNo, f: OpenFlags) -> VfsResult<Opened> {
        self.inner.opendir(u, i, f)
    }
    fn readdir(
        &self,
        u: UserContext,
        i: INodeNo,
        fh: FileHandle,
        o: u64,
        c: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.inner.readdir(u, i, fh, o, c)
    }
    fn releasedir(&self, u: UserContext, i: INodeNo, fh: FileHandle) -> VfsResult<()> {
        self.inner.releasedir(u, i, fh)
    }
    fn readlink(&self, u: UserContext, i: INodeNo) -> VfsResult<OsString> {
        self.inner.readlink(u, i)
    }
    fn fallocate(
        &self,
        u: UserContext,
        i: INodeNo,
        fh: FileHandle,
        o: u64,
        l: u64,
        m: i32,
    ) -> VfsResult<()> {
        self.inner.fallocate(u, i, fh, o, l, m)
    }
    fn fsyncdir(&self, u: UserContext, i: INodeNo, fh: FileHandle, d: bool) -> VfsResult<()> {
        self.inner.fsyncdir(u, i, fh, d)
    }
    fn set_notifier(&self, n: Arc<dyn InvalidationNotifier>) {
        self.inner.set_notifier(n);
    }
    fn notifier(&self) -> Option<Arc<dyn InvalidationNotifier>> {
        self.inner.notifier()
    }
    fn notify_inval_entry(&self, p: INodeNo, n: &OsStr) -> VfsResult<()> {
        self.inner.notify_inval_entry(p, n)
    }
    fn notify_inval_inode(&self, i: INodeNo) -> VfsResult<()> {
        self.inner.notify_inval_inode(i)
    }
    fn rt(&self) -> &tokio::runtime::Handle {
        self.inner.rt()
    }
    fn create_context(&self, u: UserContext) -> FsContext<'_> {
        self.inner.create_context(u)
    }
}

#[test]
fn an_offer_in_flight_when_the_mount_goes_read_only_completes_first_and_counts_as_handed_over() {
    let gate = WriteGate::new();
    let (m, _) = gated_mount(&gate);
    m.write("a.o", b"built");
    let ino = m.ino("a.o");
    let (inside_tx, inside_rx) = mpsc::channel();
    let (go_on_tx, go_on_rx) = mpsc::channel();
    let gated = Arc::new(GatedFilesystem::new(
        Arc::new(Probe {
            inner: m.fs.clone(),
            inside: inside_tx,
            go_on: Mutex::new(go_on_rx),
        }),
        gate.clone(),
    ));
    let opened = gated.open(owner(), ino, rdwr()).unwrap();
    let offer = std::thread::spawn({
        let gated = gated.clone();
        move || gated.backing_file(owner(), ino, rdwr())
    });
    // The offer is now inside the inner filesystem, holding the gate.
    inside_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the offer reaches the inner filesystem");
    let switch = std::thread::spawn({
        let gate = gate.clone();
        move || gate.set_read_only(true)
    });
    // Letting the offer finish is what lets the switch return, so the offer
    // completed before the switch and counts as handed over.
    go_on_tx.send(()).unwrap();
    let backing = offer
        .join()
        .unwrap()
        .expect("the in-flight offer completes");
    switch.join().unwrap();
    assert!(gate.is_read_only());
    backing.file.write_all_at(b"BUILT", 0).unwrap();
    gated.release(owner(), ino, opened.fh).unwrap();
    assert_eq!(m.read("a.o"), b"BUILT");

    // An offer that starts after the switch is refused without reaching the
    // inner filesystem (which would block the test: nobody lets it go on).
    let opened = gated.open(owner(), ino, rdwr()).unwrap();
    assert!(gated.backing_file(owner(), ino, rdwr()).is_none());
    gated.release(owner(), ino, opened.fh).unwrap();
}
