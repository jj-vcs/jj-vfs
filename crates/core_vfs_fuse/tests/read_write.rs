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

//! The writable adapter on a mount: what reaches the file system, what is
//! refused without it, and how a change ends that panics or is cut off.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;
#[path = "common/tree.rs"]
mod tree;

use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::Permissions;
use std::io;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::VfsCore;
use core_vfs_fuse::Answer;
use core_vfs_fuse::AttrChanges;
use core_vfs_fuse::Created;
use core_vfs_fuse::DirectoryEntry;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::Pending;
use core_vfs_fuse::ReadOperations;
use core_vfs_fuse::ReadWrite;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::Statfs;
use core_vfs_fuse::Wait;
use core_vfs_fuse::WaitLimits;
use core_vfs_fuse::WriteOperations;
use core_vfs_fuse::Writer;

use crate::common::LONG;
use crate::common::MountPoint;
use crate::common::PATIENCE;
use crate::common::abort_connection;
use crate::common::can_mount;
use crate::tree::HeldFs;
use crate::tree::Tree;

const ROOT: InodeId = InodeId::ROOT;

/// What a test does to the changes, and what came of them.
#[derive(Default)]
struct Watch {
    /// Each change as it arrived.
    seen: Vec<String>,
    /// The processes that opened a file.
    openers: HashSet<Option<u32>>,
    /// The operation that panics, at once or while its answer waits.
    panics: Option<(&'static str, bool)>,
    /// The answer of this operation is made and waits while this is set.
    late: Option<&'static str>,
    /// Writes wait while this is set, until they are cancelled.
    hold: bool,
    /// The same for creates.
    holds_creates: bool,
    waiting: usize,
    /// Cancels of held changes that came before the change went ahead.
    cancelled: usize,
    /// The operation that fails, and its errno.
    fails: Option<(&'static str, i32)>,
    /// The errno of every `fsync`.
    sync_fails: Option<i32>,
    forgotten: HashMap<InodeId, u64>,
}

impl Watch {
    fn holds(&self, op: &str) -> bool {
        match op {
            "write" => self.hold,
            "create" => self.holds_creates,
            _ => false,
        }
    }
}

#[derive(Clone)]
struct Changing {
    fs: HeldFs,
    watch: Arc<(Mutex<Watch>, Condvar)>,
}

impl Changing {
    fn new(tree: Tree) -> Self {
        Self {
            fs: HeldFs::new(tree),
            watch: Arc::default(),
        }
    }

    fn watch(&self) -> MutexGuard<'_, Watch> {
        // One panics on purpose, but never with the lock.
        self.watch.0.lock().unwrap()
    }

    fn update(&self, change: impl FnOnce(&mut Watch)) {
        change(&mut self.watch());
        self.watch.1.notify_all();
    }

    fn wait(&self, what: &str, reached: impl Fn(&Watch) -> bool) {
        let (_watch, timeout) = self
            .watch
            .1
            .wait_timeout_while(self.watch(), PATIENCE, |watch| !reached(watch))
            .unwrap();
        assert!(!timeout.timed_out(), "waited in vain for {what}");
    }

    /// Notes the change, and answers with what `run` does to the core.
    fn change<T: Send + 'static>(
        &self,
        op: &'static str,
        arguments: String,
        run: impl FnOnce(&VfsCore) -> VfsResult<T> + Send + 'static,
    ) -> Answer<T> {
        let panics = self.watch().panics.filter(|(name, _)| *name == op);
        self.update(|watch| watch.seen.push(format!("{op} {arguments}")));
        if panics == Some((op, false)) {
            panic!("expected by the test");
        }
        let changing = self.clone();
        if panics.is_some() {
            return Answer::pending(Wait::Short, || panic!("expected by the test"));
        }
        if let Some((_, errno)) = self.watch().fails.filter(|(name, _)| *name == op) {
            return Answer::Ready(Err(VfsError::from_errno(errno)));
        }
        if self.watch().late == Some(op) {
            let result = run(&self.fs.tree().core);
            return Answer::pending(Wait::Short, move || {
                changing.update(|watch| watch.waiting += 1);
                changing.wait("the answer to go", |watch| watch.late != Some(op));
                result
            });
        }
        if !self.watch().holds(op) {
            return Answer::Ready(run(&self.fs.tree().core));
        }
        let cancels = self.clone();
        // Set once the change goes ahead. A cancel after that stops nothing and
        // may come after the answer (see `Pending::cancelled_by`), so it isn't
        // counted. Relaxed: both sides hold the watch lock.
        let started = Arc::new(AtomicBool::new(false));
        let starts = started.clone();
        let Answer::Pending(pending) = Answer::pending(Wait::SmallContent, move || {
            changing.update(|watch| watch.waiting += 1);
            let (watch, timeout) = changing
                .watch
                .1
                .wait_timeout_while(changing.watch(), PATIENCE, |watch| {
                    watch.holds(op) && watch.cancelled == 0
                })
                .unwrap();
            assert!(!timeout.timed_out());
            if watch.cancelled > 0 {
                return Err(VfsError::from_errno(libc::ECANCELED));
            }
            starts.store(true, Ordering::Relaxed);
            drop(watch);
            run(&changing.fs.tree().core)
        }) else {
            unreachable!()
        };
        let pending: Pending<T> = pending.cancelled_by(move || {
            cancels.update(|watch| {
                if !started.load(Ordering::Relaxed) {
                    watch.cancelled += 1;
                }
            });
        });
        Answer::Pending(pending)
    }

    fn seen(&self) -> Vec<String> {
        std::mem::take(&mut self.watch().seen)
    }
}

impl ReadOperations for Changing {
    fn lookup(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<LookupResult> {
        self.fs.lookup(op, parent, name)
    }
    fn getattr(&self, op: &OpContext, ino: InodeId) -> Answer<AttrResult> {
        self.fs.getattr(op, ino)
    }
    fn readlink(&self, op: &OpContext, ino: InodeId) -> Answer<OsString> {
        self.fs.readlink(op, ino)
    }
    fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<FileHandle> {
        self.fs.open(op, ino, flags)
    }
    fn read(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> Answer<Vec<u8>> {
        self.fs.read(op, ino, fh, offset, size)
    }
    fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.fs.release(op, ino, fh)
    }
    fn opendir(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        self.fs.opendir(op, ino, flags)
    }
    fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
    ) -> Answer<Vec<DirectoryEntry>> {
        self.fs.readdir(op, ino, fh, offset)
    }
    fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.fs.releasedir(op, ino, fh)
    }
    fn forgotten(&self, ino: InodeId, references: u64) {
        self.update(|watch| *watch.forgotten.entry(ino).or_default() += references);
    }
}

impl WriteOperations for Changing {
    fn open_with(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        let mode = flags.bits() & (libc::O_ACCMODE | libc::O_APPEND);
        self.update(|watch| {
            watch.openers.insert(op.user.pid);
            watch.seen.push(format!("open {mode:#o}"));
        });
        if let Some(("open", errno)) = self.watch().fails {
            return Answer::Ready(Err(VfsError::from_errno(errno)));
        }
        Answer::Ready(self.fs.open(op, ino, flags))
    }
    fn create(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: OpenFlags,
    ) -> Answer<Created> {
        let asked = flags.bits() & (libc::O_ACCMODE | libc::O_APPEND | libc::O_EXCL);
        let arguments = format!("{name:?} {mode:#o} {umask:#o} {asked:#o}");
        self.update(|watch| {
            watch.openers.insert(op.user.pid);
        });
        let (op, name, fs) = (*op, name.to_owned(), self.fs.clone());
        self.change("create", arguments, move |core| {
            let entry = core.mknod(&op, parent, &name, mode)?;
            let fh = ReadOperations::open(&fs, &op, entry.attr.ino, flags)?;
            Ok(Created { entry, fh })
        })
    }
    fn write(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        writer: Writer,
    ) -> Answer<u32> {
        let append = writer.appends();
        let arguments = format!(
            "{offset} {:?} {append}",
            OsStr::new(std::str::from_utf8(data).unwrap())
        );
        let (op, data) = (*op, data.to_vec());
        self.change("write", arguments, move |core| {
            core.write(&op, ino, fh, offset, &data)
        })
    }
    fn setattr(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: Option<FileHandle>,
        changes: AttrChanges,
    ) -> Answer<AttrResult> {
        let AttrChanges { perm, size, .. } = changes;
        let mode = perm.map(|perm| format!("{perm:#o}"));
        let arguments = format!("{mode:?} {size:?} {}", fh.is_some());
        let op = *op;
        self.change("setattr", arguments, move |core| {
            let mode = changes.perm.map(u32::from);
            let AttrChanges {
                uid,
                gid,
                atime,
                mtime,
                ctime,
                ..
            } = changes;
            core.setattr(&op, ino, mode, uid, gid, size, atime, mtime, ctime, fh)
        })
    }
    /// The files in memory have none.
    fn fallocate(
        &self,
        _: &OpContext,
        _: InodeId,
        _: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> Answer<()> {
        self.change("fallocate", format!("{offset} {length} {mode}"), |_| Ok(()))
    }
    fn mknod(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
    ) -> Answer<EntryResult> {
        let (op, copy) = (*op, name.to_owned());
        self.change(
            "mknod",
            format!("{name:?} {mode:#o} {umask:#o} {rdev}"),
            move |core| core.mknod(&op, parent, &copy, mode),
        )
    }
    fn mkdir(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
    ) -> Answer<EntryResult> {
        let (op, copy) = (*op, name.to_owned());
        self.change(
            "mkdir",
            format!("{name:?} {:#o} {umask:#o}", mode & 0o7777),
            move |core| core.mkdir(&op, parent, &copy, mode),
        )
    }
    fn symlink(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        target: &OsStr,
    ) -> Answer<EntryResult> {
        let (op, copy, to) = (*op, name.to_owned(), target.to_owned());
        self.change("symlink", format!("{name:?} {target:?}"), move |core| {
            core.symlink(&op, parent, &copy, &to)
        })
    }
    fn unlink(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<()> {
        let (op, copy) = (*op, name.to_owned());
        self.change("unlink", format!("{name:?}"), move |core| {
            core.unlink(&op, parent, &copy)
        })
    }
    fn rmdir(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<()> {
        let (op, copy) = (*op, name.to_owned());
        self.change("rmdir", format!("{name:?}"), move |core| {
            core.rmdir(&op, parent, &copy)
        })
    }
    fn rename(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        new_parent: InodeId,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> Answer<()> {
        let arguments = format!(
            "{name:?} {new_name:?} {} {}",
            flags.bits(),
            parent == new_parent
        );
        let (op, from, to) = (*op, name.to_owned(), new_name.to_owned());
        self.change("rename", arguments, move |core| {
            core.rename(&op, parent, &from, new_parent, &to, flags)
        })
    }
    fn link(
        &self,
        op: &OpContext,
        ino: InodeId,
        new_parent: InodeId,
        new_name: &OsStr,
    ) -> Answer<EntryResult> {
        let (op, copy) = (*op, new_name.to_owned());
        self.change("link", format!("{new_name:?}"), move |core| {
            core.link(&op, ino, new_parent, &copy)
        })
    }
    /// Notes only what a program did that opened something. Whenever this
    /// process starts another, for any test, that one closes its copies of all
    /// descriptors here, and each close is a flush.
    fn flush(&self, op: &OpContext, _: InodeId, _: FileHandle) -> Answer<()> {
        if !self.watch().openers.contains(&op.user.pid) {
            return Answer::Ready(Ok(()));
        }
        self.change("flush", String::new(), |_| Ok(()))
    }
    fn fsync(&self, _: &OpContext, _: InodeId, _: FileHandle, datasync: bool) -> Answer<()> {
        let fails = self.watch().sync_fails;
        self.change("fsync", format!("{datasync}"), move |_| match fails {
            Some(errno) => Err(VfsError::from_errno(errno)),
            None => Ok(()),
        })
    }
    fn fsyncdir(&self, _: &OpContext, _: InodeId, _: FileHandle, datasync: bool) -> Answer<()> {
        self.change("fsyncdir", format!("{datasync}"), |_| Ok(()))
    }
    fn statfs(&self, _: &OpContext, _: InodeId) -> Answer<Statfs> {
        Answer::Ready(Ok(Statfs {
            blocks: 1234,
            bsize: 4096,
            frsize: 4096,
            namelen: 200,
            ..Statfs::default()
        }))
    }
}

fn limits(n: NonZeroUsize) -> WaitLimits {
    WaitLimits {
        short: n,
        listing: n,
        small_content: n,
        large_content: n,
    }
}

fn config() -> SessionConfig {
    // One worker, so that one that is lost stops everything.
    let mut config = SessionConfig::with_long_waits("read-write", NonZeroUsize::MIN);
    // The kernel may keep whatever an answer lets it keep.
    config.cache = LONG;
    config
}

fn session(fs: impl WriteOperations, at: &MountPoint, invalidator: &Invalidator) -> Session {
    let operations = Arc::new(ReadWrite::new(fs, limits(NonZeroUsize::MIN)));
    Session::mount(operations, &at.path, &config(), invalidator).unwrap()
}

fn mount(at: &MountPoint, fill: impl FnOnce(&Tree)) -> (Session, Changing, Invalidator) {
    let tree = Tree::new(at.owner);
    fill(&tree);
    let fs = Changing::new(tree);
    let invalidator = Invalidator::new();
    (session(fs.clone(), at, &invalidator), fs, invalidator)
}

fn errno<T: std::fmt::Debug>(result: io::Result<T>) -> i32 {
    result.unwrap_err().raw_os_error().unwrap()
}

/// Where `make_a_pipe` makes one.
const PIPE: &str = "READ_WRITE_TEST_PIPE";

/// Not a test of its own:
/// `every_change_arrives_with_all_that_the_program_asked_for` runs it in
/// another process. Without the variable, it does nothing.
#[test]
fn make_a_pipe() {
    let Some(path) = std::env::var_os(PIPE) else {
        return;
    };
    let mode = rustix::fs::Mode::from_raw_mode(0o666);
    let made = rustix::fs::mknodat(rustix::fs::CWD, path, rustix::fs::FileType::Fifo, mode, 0);
    // The directories in memory make only regular files. What counts is what
    // arrives there.
    assert_eq!(made, Err(rustix::io::Errno::INVAL));
}

#[test]
fn every_change_arrives_with_all_that_the_program_asked_for() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let (session, fs, _) = mount(&at, |tree| {
        tree.file(ROOT, "f", b"0123456789");
        tree.directory(ROOT, "d");
    });
    let path = |name: &str| at.path.join(name);

    // In a process of its own: the umask is one for all threads.
    // Some versions of `mkfifo` clear their umask first, so this program makes
    // the pipe.
    let script = r#"umask 027; mkdir made; "$0" --exact make_a_pipe; echo text > new"#;
    let made = Command::new("sh")
        .args(["-c", script])
        .arg(std::env::current_exe().unwrap())
        .env(PIPE, "pipe")
        .current_dir(&at.path)
        .status()
        .unwrap();
    assert!(made.success());
    let excl = libc::O_WRONLY;
    assert_eq!(
        fs.seen(),
        [
            // The kernel applies the umask, and tells it.
            r#"mkdir "made" 0o750 0o27"#.to_owned(),
            format!(r#"mknod "pipe" {:#o} 0o27 0"#, libc::S_IFIFO | 0o640),
            format!(
                r#"create "new" {:#o} 0o27 {excl:#o}"#,
                libc::S_IFREG | 0o640
            ),
            // `sh` moves the descriptor and closes the first.
            "flush ".to_owned(),
            r#"write 0 "text\n" false"#.to_owned(),
            "flush ".to_owned(),
        ]
    );
    assert_eq!(fs::read(path("new")).unwrap(), b"text\n");
    assert_eq!(fs::metadata(path("made")).unwrap().mode() & 0o777, 0o750);
    fs.seen();

    let mut file = OpenOptions::new().append(true).open(path("f")).unwrap();
    file.write_all(b"end").unwrap();
    file.sync_data().unwrap();
    file.sync_all().unwrap();
    rustix::fs::fallocate(&file, rustix::fs::FallocateFlags::KEEP_SIZE, 1, 2).unwrap();
    file.set_len(4).unwrap();
    // As another test may do at any time. Its flush is not noted.
    assert!(Command::new("true").status().unwrap().success());
    drop(file);
    fs::set_permissions(path("f"), Permissions::from_mode(0o6751)).unwrap();
    let open = libc::O_WRONLY | libc::O_APPEND;
    assert_eq!(
        fs.seen(),
        [
            format!("open {open:#o}"),
            r#"write 10 "end" true"#.to_owned(),
            "fsync true".to_owned(),
            "fsync false".to_owned(),
            "fallocate 1 2 1".to_owned(),
            "setattr None Some(4) true".to_owned(),
            "flush ".to_owned(),
            r#"setattr Some("0o6751") None false"#.to_owned(),
        ]
    );

    std::os::unix::fs::symlink("to/what", path("s")).unwrap();
    fs::hard_link(path("f"), path("d/h")).unwrap();
    let cwd = rustix::fs::CWD;
    let flags = rustix::fs::RenameFlags::NOREPLACE;
    rustix::fs::renameat_with(cwd, path("s"), cwd, path("d/t"), flags).unwrap();
    fs::remove_file(path("d/h")).unwrap();
    fs::remove_dir(path("made")).unwrap();
    File::open(path("d")).unwrap().sync_all().unwrap();
    assert_eq!(
        fs.seen(),
        [
            r#"symlink "s" "to/what""#,
            r#"link "h""#,
            r#"rename "s" "t" 1 false"#,
            r#"unlink "h""#,
            r#"rmdir "made""#,
            "fsyncdir false",
        ]
    );
    assert_eq!(
        fs::read_link(path("d/t")).unwrap().to_str(),
        Some("to/what")
    );

    let totals = rustix::fs::statvfs(&at.path).unwrap();
    assert_eq!((totals.f_blocks, totals.f_namemax), (1234, 200));
    session.unmount().unwrap();
    let state = fs.fs.state();
    assert_eq!((state.open.len(), state.wrong_releases), (0, 0));
}

/// A file system that has only learned to read.
struct Reads(HeldFs);

impl ReadOperations for Reads {
    fn lookup(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<LookupResult> {
        self.0.lookup(op, parent, name)
    }
    fn getattr(&self, op: &OpContext, ino: InodeId) -> Answer<AttrResult> {
        self.0.getattr(op, ino)
    }
    fn readlink(&self, op: &OpContext, ino: InodeId) -> Answer<OsString> {
        self.0.readlink(op, ino)
    }
    fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<FileHandle> {
        self.0.open(op, ino, flags)
    }
    fn read(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> Answer<Vec<u8>> {
        self.0.read(op, ino, fh, offset, size)
    }
    fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.0.release(op, ino, fh)
    }
    fn opendir(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        self.0.opendir(op, ino, flags)
    }
    fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
    ) -> Answer<Vec<DirectoryEntry>> {
        self.0.readdir(op, ino, fh, offset)
    }
    fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.0.releasedir(op, ino, fh)
    }
}

impl WriteOperations for Reads {
    fn flush(&self, _: &OpContext, _: InodeId, _: FileHandle) -> Answer<()> {
        Answer::Ready(Ok(()))
    }
    fn fsync(&self, _: &OpContext, _: InodeId, _: FileHandle, _: bool) -> Answer<()> {
        Answer::Ready(Ok(()))
    }
    fn fsyncdir(&self, _: &OpContext, _: InodeId, _: FileHandle, _: bool) -> Answer<()> {
        Answer::Ready(Ok(()))
    }
}

/// Asked directly: on a mount the refused open would hide some of them.
#[test]
fn a_change_that_is_not_implemented_is_refused() {
    fn refused<T>(what: &str, answer: Answer<T>) {
        let error = answer.wait().map(drop).unwrap_err();
        assert_eq!(error.errno(), libc::EROFS, "{what}");
    }
    let tree = Tree::new((1000, 1000));
    let ino = tree.file(ROOT, "f", b"text");
    let op = tree.op;
    let fs = Reads(HeldFs::new(tree));
    let (name, fh) = (OsStr::new("f"), FileHandle::new(1));
    let flags = OpenFlags::new(libc::O_RDWR);
    refused("open", fs.open_with(&op, ino, flags));
    let truncates = OpenFlags::new(libc::O_RDONLY | libc::O_TRUNC);
    refused("open to truncate", fs.open_with(&op, ino, truncates));
    refused("create", fs.create(&op, ROOT, name, 0o644, 0, flags));
    refused(
        "write",
        fs.write(&op, ino, fh, 0, b"x", Writer::Program(flags)),
    );
    refused(
        "setattr",
        fs.setattr(&op, ino, None, AttrChanges::default()),
    );
    refused("fallocate", fs.fallocate(&op, ino, fh, 0, 1, 0));
    refused("mknod", fs.mknod(&op, ROOT, name, 0o644, 0, 0));
    refused("mkdir", fs.mkdir(&op, ROOT, name, 0o755, 0));
    refused("symlink", fs.symlink(&op, ROOT, name, name));
    refused("unlink", fs.unlink(&op, ROOT, name));
    refused("rmdir", fs.rmdir(&op, ROOT, name));
    let no_flags = RenameFlags::from_bits_retain(0);
    refused("rename", fs.rename(&op, ROOT, name, ROOT, name, no_flags));
    refused("link", fs.link(&op, ino, ROOT, name));
    assert_eq!(fs.0.state().opened, 0);
}

#[test]
fn a_file_system_that_only_reads_can_be_mounted_writable() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let tree = Tree::new(at.owner);
    tree.file(ROOT, "f", b"text");
    let session = session(Reads(HeldFs::new(tree)), &at, &Invalidator::new());
    let path = at.path.join("f");
    assert_eq!(fs::read(&path).unwrap(), b"text");
    assert_eq!(errno(File::create(at.path.join("new"))), libc::EROFS);
    assert_eq!(errno(File::create(&path)), libc::EROFS);
    assert_eq!(errno(fs::remove_file(&path)), libc::EROFS);
    assert_eq!(fs::read_dir(&at.path).unwrap().count(), 1);
    assert_eq!(fs::read(&path).unwrap(), b"text");
    session.unmount().unwrap();
}

/// A second session would share the handles, and its end would release those of
/// the first.
#[test]
fn a_second_mount_of_the_same_adapter_is_refused_and_the_first_writes_on() {
    if !can_mount() {
        return;
    }
    let (at, other) = (MountPoint::new(), MountPoint::new());
    let tree = Tree::new(at.owner);
    tree.file(ROOT, "file", b"old");
    let fs = Changing::new(tree);
    let operations = Arc::new(ReadWrite::new(fs.clone(), limits(NonZeroUsize::MIN)));
    let mount = |at: &MountPoint| {
        let operations = Arc::clone(&operations);
        Session::mount(operations, &at.path, &config(), &Invalidator::new())
    };
    let first = mount(&at).unwrap();
    let path = at.path.join("file");
    let file = OpenOptions::new().write(true).open(&path).unwrap();

    let error = mount(&other).map(drop).unwrap_err();
    assert_eq!(error.into_io().raw_os_error(), Some(libc::EBUSY));

    file.write_all_at(b"new", 0).unwrap();
    drop(file);
    assert_eq!(fs::read(&path).unwrap(), b"new");
    first.unmount().unwrap();
}

#[test]
fn a_sync_that_fails_reaches_the_program() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let (session, fs, _) = mount(&at, |tree| {
        tree.file(ROOT, "f", b"text");
    });
    fs.update(|watch| watch.sync_fails = Some(libc::ENOSPC));
    let file = OpenOptions::new()
        .write(true)
        .open(at.path.join("f"))
        .unwrap();
    assert_eq!(errno(file.sync_all()), libc::ENOSPC);
    drop(file);
    session.unmount().unwrap();
}

/// The kernel takes an `ENOSYS` of `fsync` for "nothing to do": that fsync and
/// every later one report success to the program.
#[test]
fn a_sync_that_fails_with_enosys_reaches_the_program() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let (session, fs, _) = mount(&at, |tree| {
        tree.file(ROOT, "f", b"text");
    });
    let file = OpenOptions::new()
        .write(true)
        .open(at.path.join("f"))
        .unwrap();
    fs.update(|watch| watch.sync_fails = Some(libc::ENOSYS));
    let first = file.sync_all();
    fs.update(|watch| watch.sync_fails = Some(libc::ENOSPC));
    let second = file.sync_all();
    assert!(first.is_err(), "an fsync that failed with ENOSYS succeeded");
    assert_eq!(errno(second), libc::ENOSPC);
    drop(file);
    session.unmount().unwrap();
}

/// An `ENOSYS` can come from below the file system, say from a call that a
/// seccomp filter refuses. The kernel would remember it for the whole mount and
/// not send the operation again: `fsync` would then succeed for everybody, and
/// `link` fail.
#[test]
fn an_enosys_fails_one_request_and_the_next_one_arrives() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let (session, fs, _) = mount(&at, |tree| {
        tree.file(ROOT, "f", b"text");
    });
    let path = |name: &str| at.path.join(name);
    let file = OpenOptions::new().write(true).open(path("f")).unwrap();
    let run = |op: &str| -> io::Result<()> {
        match op {
            "fsync" => file.sync_all(),
            "fsyncdir" => File::open(&at.path)?.sync_all(),
            "open" => File::open(path("f")).map(drop),
            "create" => File::create_new(path("new")).map(drop),
            "link" => fs::hard_link(path("f"), path("linked")),
            "rename" => Ok(rustix::fs::renameat_with(
                rustix::fs::CWD,
                path("f"),
                rustix::fs::CWD,
                path("moved"),
                rustix::fs::RenameFlags::NOREPLACE,
            )?),
            "fallocate" => {
                let keep_size = rustix::fs::FallocateFlags::KEEP_SIZE;
                Ok(rustix::fs::fallocate(&file, keep_size, 0, 1)?)
            }
            // `close` has no result here, but the next one shows it.
            _ => file.try_clone().map(drop),
        }
    };
    let mut wrong = Vec::new();
    for (op, expected) in [
        ("fsync", Some(libc::EIO)),
        ("fsyncdir", Some(libc::EIO)),
        ("flush", None),
        ("open", Some(libc::EIO)),
        ("create", Some(libc::EOPNOTSUPP)),
        ("fallocate", Some(libc::EOPNOTSUPP)),
        ("link", Some(libc::EOPNOTSUPP)),
        ("rename", Some(libc::EOPNOTSUPP)),
    ] {
        fs.update(|watch| watch.fails = Some((op, libc::ENOSYS)));
        let failed = run(op).err().and_then(|error| error.raw_os_error());
        fs.update(|watch| watch.fails = None);
        fs.seen();
        let again = run(op).map_err(|error| error.raw_os_error());
        let arrived = fs.seen().iter().any(|seen| seen.starts_with(op));
        if (failed, again, arrived) != (expected, Ok(()), true) {
            wrong.push(format!(
                "{op}: {failed:?}, then {again:?}, arrived: {arrived}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    drop(file);
    session.unmount().unwrap();
}

/// There is one worker and one thread for each kind of wait.
#[test]
fn a_change_that_panics_fails_and_nothing_else_does() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let (session, fs, invalidator) = mount(&at, |tree| {
        tree.file(ROOT, "f", b"text");
    });
    let path = at.path.join("f");
    let new = at.path.join("new");
    // Asked for now, as nothing may answer later.
    let device = fs::metadata(&at.path).unwrap().dev();
    for waits in [false, true] {
        for op in ["write", "create", "mkdir", "unlink"] {
            fs.update(|watch| watch.panics = Some((op, waits)));
            let (answer, answered) = mpsc::channel();
            let (path, new) = (path.clone(), new.clone());
            // On its own thread: without an answer it would hang for good.
            std::thread::spawn(move || {
                let failed = match op {
                    "write" => {
                        let file = OpenOptions::new().write(true).open(&path).unwrap();
                        file.write_all_at(b"x", 0)
                    }
                    "create" => File::create(&new).map(drop),
                    "mkdir" => fs::create_dir(&new),
                    _ => fs::remove_file(&path),
                };
                let _ = answer.send(failed);
            });
            let failed = answered.recv_timeout(PATIENCE);
            let failed = failed.unwrap_or_else(|_| {
                // Or the unmount waits for that thread, and the test never
                // ends.
                common::abort(device);
                panic!("no answer: {op}, waits: {waits}")
            });
            assert_eq!(errno(failed), libc::EIO, "{op}, waits: {waits}");
        }
    }
    fs.update(|watch| watch.panics = None);
    assert_eq!(fs::read(&path).unwrap(), b"text");

    // The kernel got no entry from those that failed, so none is counted.
    fs.update(|watch| watch.forgotten.clear());
    fs::write(&new, "made").unwrap();
    let ino = InodeId::new(fs::metadata(&new).unwrap().ino());
    let lookups = fs.fs.calls("lookup");
    invalidator.entry(ROOT, OsStr::new("new"));
    invalidator.flush(PATIENCE).unwrap();
    fs.wait("the kernel to forget it", |watch| {
        watch.forgotten.contains_key(&ino)
    });
    // One from the create and one from each lookup that found it.
    let given = fs.watch().forgotten[&ino];
    assert!(given >= 1 && given <= lookups as u64, "{given}");
    session.unmount().unwrap();
    let state = fs.fs.state();
    assert_eq!((state.open.len(), state.wrong_releases), (0, 0));
}

/// `create` hands the kernel one reference, and it comes back in `forgotten`:
/// no path lookup follows the create here, so it is the only one.
#[test]
fn a_created_file_is_forgotten_with_the_reference_of_its_create() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let (session, fs, invalidator) = mount(&at, |_| {});
    let file = File::create(at.path.join("new")).unwrap();
    let ino = InodeId::new(file.metadata().unwrap().ino());
    let found = fs.fs.calls("lookup");
    invalidator.entry(ROOT, OsStr::new("new"));
    invalidator.flush(PATIENCE).unwrap();
    drop(file);
    fs.wait("the kernel to forget it", |watch| {
        watch.forgotten.contains_key(&ino)
    });
    // The lookup before the create found nothing, and none came after it.
    assert_eq!(fs.fs.calls("lookup"), found);
    assert_eq!(fs.watch().forgotten[&ino], 1);
    session.unmount().unwrap();
}

/// A change that never started is not made. One that runs is told, and only it:
/// the file system hears of no other cancel before a change goes ahead.
#[test]
fn an_aborted_connection_cancels_the_write_that_waits_and_drops_the_next() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let mut inodes = Vec::new();
    let (session, fs, _) = mount(&at, |tree| {
        inodes = ["a", "b"]
            .map(|name| tree.file(ROOT, name, b"text"))
            .to_vec();
    });
    fs.update(|watch| watch.hold = true);
    let write = |name: &str| {
        let path = at.path.join(name);
        thread::spawn(move || {
            let file = OpenOptions::new().write(true).open(path)?;
            file.write_all_at(b"lost", 0)
        })
    };
    let first = write("a");
    fs.wait("the first write", |watch| watch.waiting == 1);
    let second = write("b");
    fs.wait("the second write", |watch| {
        watch
            .seen
            .iter()
            .filter(|seen| seen.starts_with("write"))
            .count()
            == 2
    });
    // The kernel never releases this one, as nothing else tells of it.
    let created = File::create(at.path.join("new")).unwrap();
    // Nothing else waits for them.
    assert_eq!(fs::read_dir(&at.path).unwrap().count(), 3);
    let start = Instant::now();
    abort_connection(&at.path);
    session.unmount().unwrap();
    assert!(start.elapsed() < PATIENCE / 2, "{:?}", start.elapsed());
    for write in [first, second] {
        write.join().unwrap().unwrap_err();
    }
    {
        let watch = fs.watch();
        assert_eq!((watch.waiting, watch.cancelled), (1, 1));
    }
    drop(created);
    let tree = fs.fs.tree();
    for ino in inodes {
        let flags = OpenFlags::new(libc::O_RDONLY);
        let fh = tree.core.open(&tree.op, ino, flags).unwrap().fh;
        assert_eq!(tree.core.read(&tree.op, ino, fh, 0, 10).unwrap(), b"text");
    }
    let state = fs.fs.state();
    assert_eq!((state.open.len(), state.wrong_releases), (0, 0));
}

/// Nothing tells it of a change that it did not make itself.
#[test]
fn the_kernel_keeps_no_answer_to_a_change() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let (session, fs, _) = mount(&at, |tree| {
        tree.file(ROOT, "f", b"text");
    });
    let path = |name: &str| at.path.join(name);
    let asks = |op: &str, stat: &dyn Fn() -> io::Result<fs::Metadata>| {
        let before = fs.fs.calls(op);
        stat().unwrap();
        assert!(fs.fs.calls(op) > before, "{op} was not asked");
    };
    let open = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path("new"))
        .unwrap();
    asks("lookup", &|| fs::metadata(path("new")));
    asks("getattr", &|| open.metadata());
    fs::create_dir(path("made")).unwrap();
    asks("lookup", &|| fs::metadata(path("made")));
    let old = File::open(path("f")).unwrap();
    old.set_permissions(Permissions::from_mode(0o600)).unwrap();
    asks("getattr", &|| old.metadata());
    drop((open, old));
    session.unmount().unwrap();
}

/// A change the kernel did not make (a checkout, another transport): the next
/// open sees it, but a descriptor that stays open keeps the pages it read until
/// the inode is invalidated.
#[test]
fn a_change_from_elsewhere_needs_an_invalidation_for_an_open_descriptor() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let mut ino = ROOT;
    let (session, fs, invalidator) = mount(&at, |tree| ino = tree.file(ROOT, "f", b"old!"));
    let path = at.path.join("f");
    let file = File::open(&path).unwrap();
    let read = || {
        let mut bytes = [0; 4];
        file.read_exact_at(&mut bytes, 0).unwrap();
        bytes
    };
    assert_eq!(&read(), b"old!");
    // Same size, so nothing in the attributes tells the kernel.
    fs.fs.tree().write(ino, b"new!");
    assert_eq!(&read(), b"old!");
    invalidator.inode(ino);
    invalidator.flush(PATIENCE).unwrap();
    assert_eq!(&read(), b"new!");
    fs.fs.tree().write(ino, b"one!");
    // An open drops the pages of every descriptor of the file.
    assert_eq!(fs::read(&path).unwrap(), b"one!");
    assert_eq!(&read(), b"one!");
    drop(file);
    session.unmount().unwrap();
}

/// A program that still has a file open after the unmount can write to it, and
/// the session ends only after it. The write's cancel may still come after it
/// was answered (see `Pending::cancelled_by`); only a cancel before it went
/// ahead counts.
#[test]
fn a_write_after_the_unmount_is_made() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let mut ino = ROOT;
    let (session, fs, _) = mount(&at, |tree| ino = tree.file(ROOT, "f", b"text"));
    let file = OpenOptions::new()
        .write(true)
        .open(at.path.join("f"))
        .unwrap();
    let unmount = thread::spawn(move || session.unmount());
    common::eventually("the unmount", || common::mount_entry(&at.path).is_none());
    fs.update(|watch| watch.hold = true);
    let write = thread::spawn(move || file.write_all_at(b"kept", 0));
    fs.wait("the write", |watch| watch.waiting == 1);
    thread::sleep(Duration::from_millis(100));
    assert!(!unmount.is_finished());
    fs.update(|watch| watch.hold = false);
    write.join().unwrap().unwrap();
    unmount.join().unwrap().unwrap();
    assert_eq!(fs.watch().cancelled, 0);
    let tree = fs.fs.tree();
    let fh = tree
        .core
        .open(&tree.op, ino, OpenFlags::new(libc::O_RDONLY))
        .unwrap()
        .fh;
    assert_eq!(tree.core.read(&tree.op, ino, fh, 0, 10).unwrap(), b"kept");
}

/// Bytes that the kernel took from a program can be in a write. So no write
/// ends early, also if the program that waits for it was killed.
#[test]
fn a_write_of_a_killed_program_is_made() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let tree = Tree::new(at.owner);
    let ino = tree.file(ROOT, "f", b"text");
    let fs = Changing::new(tree);
    let operations = Arc::new(ReadWrite::new(fs.clone(), limits(NonZeroUsize::MIN)));
    let mounted = operations.clone();
    let session = Session::mount(mounted, &at.path, &config(), &Invalidator::new()).unwrap();
    fs.update(|watch| watch.hold = true);
    let mut program = Command::new("dd")
        .arg(format!("of={}", at.path.join("f").display()))
        .args(["if=/dev/zero", "bs=4", "count=1", "conv=notrunc"])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    fs.wait("the write", |watch| watch.waiting == 1);
    program.kill().unwrap();
    operations.end_waits_of_killed_programs();
    thread::sleep(Duration::from_millis(300));
    let ended = program.try_wait().unwrap();
    let cancelled = fs.watch().cancelled;
    fs.update(|watch| watch.hold = false);
    program.wait().unwrap();
    session.unmount().unwrap();
    assert_eq!((ended, cancelled), (None, 0));
    let tree = fs.fs.tree();
    let flags = OpenFlags::new(libc::O_RDONLY);
    let fh = tree.core.open(&tree.op, ino, flags).unwrap().fh;
    assert_eq!(tree.core.read(&tree.op, ino, fh, 0, 10).unwrap(), [0; 4]);
}

/// A name that was asked for is there, and its handle is closed.
#[test]
fn a_create_of_a_killed_program_is_made() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Changing::new(Tree::new(at.owner));
    let operations = Arc::new(ReadWrite::new(fs.clone(), limits(NonZeroUsize::MIN)));
    let mounted = operations.clone();
    let session = Session::mount(mounted, &at.path, &config(), &Invalidator::new()).unwrap();
    fs.update(|watch| watch.holds_creates = true);
    let mut program = Command::new("dd")
        .arg(format!("of={}", at.path.join("new").display()))
        .args(["if=/dev/null"])
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    fs.wait("the create", |watch| watch.waiting == 1);
    program.kill().unwrap();
    for _ in 0..10 {
        operations.end_waits_of_killed_programs();
        thread::sleep(Duration::from_millis(30));
    }
    let ended = program.try_wait().unwrap();
    let cancelled = fs.watch().cancelled;
    fs.update(|watch| watch.holds_creates = false);
    program.wait().unwrap();
    session.unmount().unwrap();
    assert_eq!((ended, cancelled), (None, 0));
    let tree = fs.fs.tree();
    let found = tree.core.lookup(&tree.op, ROOT, OsStr::new("new")).unwrap();
    assert!(matches!(found, LookupResult::Found(_)));
    let state = fs.fs.state();
    let handles = (state.open.len(), state.wrong_releases);
    drop(state);
    assert_eq!(handles, (0, 0));
}

/// Like [`mount`], but the kernel keeps what it gets, for longer than a test.
fn mount_kept(at: &MountPoint, fill: impl FnOnce(&Tree)) -> (Session, Changing, Invalidator) {
    let tree = Tree::new(at.owner);
    fill(&tree);
    let fs = Changing::new(tree);
    let invalidator = Invalidator::new();
    let two = NonZeroUsize::new(2).unwrap();
    let operations = Arc::new(ReadWrite::invalidated(fs.clone(), limits(two)));
    let mut config = SessionConfig::invalidated("read-write", two);
    config.cache = LONG;
    let session = Session::mount(operations, &at.path, &config, &invalidator).unwrap();
    (session, fs, invalidator)
}

/// The answers to its own changes included.
#[test]
fn the_kernel_does_not_ask_again_for_what_it_got() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let (session, fs, _) = mount_kept(&at, |tree| {
        tree.file(ROOT, "f", b"text");
        tree.symlink(ROOT, "link", "f");
    });
    let path = |name: &str| at.path.join(name);
    fs::write(path("new"), b"new text").unwrap();
    fs::create_dir(path("made")).unwrap();
    fs::rename(path("new"), path("made/moved")).unwrap();
    fs::set_permissions(path("f"), Permissions::from_mode(0o600)).unwrap();
    let look = || {
        assert_eq!(fs::read(path("f")).unwrap(), b"text");
        assert_eq!(fs::metadata(path("f")).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_link(path("link")).unwrap(), Path::new("f"));
        assert_eq!(fs::read(path("made/moved")).unwrap(), b"new text");
        assert_eq!(fs::metadata(path("made/moved")).unwrap().len(), 8);
        assert!(fs::metadata(&at.path).unwrap().is_dir());
        assert_eq!(errno(fs::metadata(path("none"))), libc::ENOENT);
    };
    look();
    let asked = || ["lookup", "getattr", "read", "readlink"].map(|op| fs.fs.calls(op));
    let before = asked();
    look();
    assert_eq!(asked(), before);
    session.unmount().unwrap();
}

#[test]
fn the_kernel_keeps_no_failure() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let mut ino = ROOT;
    let (session, fs, _) = mount_kept(&at, |tree| ino = tree.file(ROOT, "f", b"text"));
    let path = at.path.join("f");
    fs.fs.update(|state| {
        state.broken.insert(ino);
    });
    for _ in 0..2 {
        fs::read(&path).unwrap_err();
    }
    fs.fs.update(|state| state.broken.clear());
    assert_eq!(fs::read(&path).unwrap(), b"text");
    session.unmount().unwrap();
}

/// The file `d/f` grows from 4 to 8 bytes while `ask` waits for its answer,
/// which is from before. `known` says whether the kernel knows the file.
fn after_an_old_answer(
    ask: impl FnOnce(&Path) + Send + 'static,
    known: bool,
    hold: impl FnOnce(&Changing, InodeId),
) {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let (mut dir, mut ino) = (ROOT, ROOT);
    let (session, fs, invalidator) = mount_kept(&at, |tree| {
        dir = tree.directory(ROOT, "d");
        ino = tree.file(dir, "f", b"text");
    });
    let path = at.path.join("d/f");
    fs::metadata(at.path.join("d")).unwrap();
    if known {
        assert_eq!(fs::read(&path).unwrap(), b"text");
        invalidator.attributes(ino);
        invalidator.flush(PATIENCE).unwrap();
    }
    fs.fs.update(|state| state.answered_before = true);
    hold(&fs, ino);
    let asked = path.clone();
    let asking = thread::spawn(move || ask(&asked));
    let deadline = Instant::now() + PATIENCE;
    while fs.fs.state().started + fs.watch().waiting == 0 {
        assert!(Instant::now() < deadline, "nobody asks");
        thread::sleep(Duration::from_millis(5));
    }
    fs.fs.tree().write(ino, b"new text");
    invalidator.lookups(dir);
    invalidator.inode(ino);
    // It may have to wait for the answer, or not.
    let told = invalidator.flush(Duration::from_millis(300));
    fs.fs.release_all();
    fs.update(|watch| watch.late = None);
    asking.join().unwrap();
    if told.is_err() {
        invalidator.flush(PATIENCE).unwrap();
    }
    assert_eq!(fs::metadata(&path).unwrap().len(), 8);
    assert_eq!(fs::read(&path).unwrap(), b"new text");
    session.unmount().unwrap();
}

fn stat(path: &Path) {
    fs::metadata(path).unwrap();
}

/// The kernel has no inode yet that it could be told of.
#[test]
fn an_old_answer_to_a_first_lookup_is_not_kept() {
    after_an_old_answer(stat, false, |fs, _| {
        fs.fs.update(|state| {
            state.held_names.insert("f".into());
        });
    });
}

#[test]
fn old_attributes_are_not_kept() {
    after_an_old_answer(stat, true, |fs, ino| {
        fs.fs.update(|state| {
            state.held_attributes.insert(ino);
        });
    });
}

#[test]
fn an_old_answer_to_a_change_of_attributes_is_not_kept() {
    let chmod = |path: &Path| {
        fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
    };
    after_an_old_answer(chmod, true, |fs, _| {
        fs.update(|watch| watch.late = Some("setattr"));
    });
}

/// The kernel makes this change itself, so nobody tells it.
#[test]
fn old_attributes_of_a_directory_are_not_kept_after_a_new_name() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let mut dir = ROOT;
    let (session, fs, invalidator) = mount_kept(&at, |tree| dir = tree.directory(ROOT, "d"));
    let path = at.path.join("d");
    let times = |shown: &fs::Metadata| (shown.modified().unwrap(), shown.nlink());
    let before = times(&fs::metadata(&path).unwrap());
    invalidator.attributes(dir);
    invalidator.flush(PATIENCE).unwrap();
    fs.fs.update(|state| {
        state.answered_before = true;
        state.held_attributes.insert(dir);
    });
    let asked = path.clone();
    let asking = thread::spawn(move || fs::metadata(asked).unwrap());
    fs.fs.wait("the answer", |state| state.started > 0);
    // Only that one waits.
    fs.fs.update(|state| state.held_attributes.clear());
    fs::create_dir(path.join("made")).unwrap();
    fs.fs.release_all();
    assert_eq!(times(&asking.join().unwrap()), before);
    let tree = fs.fs.tree();
    let now = tree.core.getattr(&tree.op, dir).unwrap().attr;
    let now = (now.mtime, u64::from(now.nlink));
    assert_ne!(now, before);
    assert_eq!(times(&fs::metadata(&path).unwrap()), now);
    session.unmount().unwrap();
}

/// As for a mount that only reads: a listing would fail with `ENOSYS`.
#[test]
fn a_session_for_writing_with_readdirplus_does_not_mount() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Changing::new(Tree::new(at.owner));
    let config = SessionConfig {
        kernel: core_vfs_fuse::KernelOptions {
            readdirplus: true,
            ..config().kernel
        },
        ..config()
    };
    let operations = Arc::new(ReadWrite::new(fs, limits(NonZeroUsize::MIN)));
    let mounted = Session::mount(operations, &at.path, &config, &Invalidator::new());
    let error = mounted.map(drop).unwrap_err().into_io();
    assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
}
