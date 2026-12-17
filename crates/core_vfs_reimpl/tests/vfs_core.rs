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

//! Tests of `VfsCore` through the `Filesystem` trait, without a mount.
//! Owner: package A3.
//!
//! The tree is a `VirtualDirectory` root whose children come from
//! `MemoryChildFactory`, so every test runs in memory.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::FileDescriptor;
use core_vfs_reimpl::backends::LookupResult;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::backends::OpendirResult;
use core_vfs_reimpl::backends::ReaddirCallback;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::extensions::ExtensionsBuilder;
use core_vfs_reimpl::filesystem::FileAttr;
use core_vfs_reimpl::filesystem::Filesystem;
use core_vfs_reimpl::filesystem::InvalidationNotifier;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::inode_store::InodeAllocator;
use core_vfs_reimpl::locking::lock_inode;
use core_vfs_reimpl::memory_nodes::MemoryChildFactory;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::types::RenameFlags;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::vfs_core::VfsCore;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

const ROOT: INodeNo = INodeNo::ROOT;
const S_IFREG: u32 = 0o100000;

struct Fixture {
    fs: VfsCore,
    // Kept alive for the backends' `block_on`.
    _rt: tokio::runtime::Runtime,
}

fn user() -> UserContext {
    UserContext::with_pid(1000, 1000, 42)
}

fn dir_attr() -> BackendAttr {
    BackendAttr {
        kind: FileType::Directory,
        perm: 0o755,
        ..BackendAttr::default_for_file()
    }
}

fn memory_root() -> VirtualDirectory {
    VirtualDirectory::new(dir_attr(), Arc::new(MemoryChildFactory::new()))
}

fn fixture() -> Fixture {
    fixture_with_root(Box::new(memory_root()))
}

fn fixture_with_root(root: Box<dyn DirectoryBackend>) -> Fixture {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let fs = VfsCore::new(
        root,
        user(),
        ExtensionsBuilder::new(),
        Arc::new(RealClock),
        rt.handle().clone(),
    );
    fs.init().unwrap();
    Fixture { fs, _rt: rt }
}

fn name(s: &str) -> &OsStr {
    OsStr::new(s)
}

fn errno<T: std::fmt::Debug>(result: VfsResult<T>) -> i32 {
    result.expect_err("expected an error").errno()
}

impl Fixture {
    fn mkdir(&self, parent: INodeNo, n: &str) -> FileAttr {
        self.fs
            .mkdir(user(), parent, name(n), 0o755, 0o022)
            .unwrap()
    }

    fn write_file(&self, parent: INodeNo, n: &str, data: &[u8]) -> INodeNo {
        let (attr, opened) = self
            .fs
            .create(
                user(),
                parent,
                name(n),
                S_IFREG | 0o644,
                0o022,
                OpenFlags::new(libc::O_RDWR),
            )
            .unwrap();
        let written = self.fs.write(user(), attr.ino, opened.fh, 0, data).unwrap();
        assert_eq!(written as usize, data.len());
        self.fs.release(user(), attr.ino, opened.fh).unwrap();
        attr.ino
    }

    fn read_all(&self, ino: INodeNo) -> Vec<u8> {
        let opened = self
            .fs
            .open(user(), ino, OpenFlags::new(libc::O_RDONLY))
            .unwrap();
        let data = self.fs.read(user(), ino, opened.fh, 0, 1 << 20).unwrap();
        self.fs.release(user(), ino, opened.fh).unwrap();
        data
    }

    fn lookup(&self, parent: INodeNo, n: &str) -> VfsResult<FileAttr> {
        self.fs.lookup(user(), parent, name(n))
    }

    /// Every entry of `dir` as `(name, ino, kind)`, `.` and `..` included.
    fn list(&self, dir: INodeNo) -> Vec<(OsString, INodeNo, FileType, u64)> {
        let opened = self
            .fs
            .opendir(user(), dir, OpenFlags::new(libc::O_RDONLY))
            .unwrap();
        let mut entries = Vec::new();
        let mut offset = 0;
        loop {
            let mut batch = Vec::new();
            self.fs
                .readdir(user(), dir, opened.fh, offset, &mut |ino, off, kind, n| {
                    batch.push((n.to_os_string(), ino, kind, off));
                    false
                })
                .unwrap();
            let Some(last) = batch.last() else { break };
            offset = last.3;
            entries.extend(batch);
        }
        self.fs.releasedir(user(), dir, opened.fh).unwrap();
        entries
    }

    fn rename(
        &self,
        parent: INodeNo,
        n: &str,
        new_parent: INodeNo,
        new_name: &str,
        flags: RenameFlags,
    ) -> VfsResult<()> {
        self.fs
            .rename(user(), parent, name(n), new_parent, name(new_name), flags)
    }

    fn parents(&self, ino: INodeNo) -> Vec<INodeNo> {
        let locked = lock_inode(self.fs.store(), ino).unwrap();
        locked.get(ino).unwrap().parents.clone()
    }

    fn lookup_count(&self, ino: INodeNo) -> u64 {
        let locked = lock_inode(self.fs.store(), ino).unwrap();
        locked.get(ino).unwrap().lookup_count
    }
}

const NONE: RenameFlags = RenameFlags::new(0);

// ---------------------------------------------------------------------------
// Lookup, getattr, create, read, write
// ---------------------------------------------------------------------------

#[test]
fn root_getattr_is_a_directory_owned_by_the_owner() {
    let f = fixture();
    let attr = f.fs.getattr(user(), ROOT, None).unwrap();
    assert_eq!(attr.ino, ROOT);
    assert_eq!(attr.kind, FileType::Directory);
    assert_eq!((attr.uid, attr.gid), (1000, 1000));
    assert_eq!(attr.nlink, 1);
}

#[test]
fn lookup_of_a_missing_name_is_enoent() {
    let f = fixture();
    assert_eq!(errno(f.lookup(ROOT, "missing")), libc::ENOENT);
}

#[test]
fn getattr_of_an_unknown_inode_is_enoent() {
    let f = fixture();
    assert_eq!(
        errno(f.fs.getattr(user(), INodeNo::new(999_999), None)),
        libc::ENOENT
    );
}

#[test]
fn create_write_read_round_trip() {
    let f = fixture();
    let ino = f.write_file(ROOT, "hello.txt", b"hello world");
    let attr = f.lookup(ROOT, "hello.txt").unwrap();
    assert_eq!(attr.ino, ino);
    assert_eq!(attr.kind, FileType::RegularFile);
    assert_eq!(attr.size, 11);
    assert_eq!(attr.perm, 0o644);
    assert_eq!(attr.nlink, 1);
    assert_eq!(f.read_all(ino), b"hello world");
}

#[test]
fn read_with_offset_and_short_read_at_eof() {
    let f = fixture();
    let ino = f.write_file(ROOT, "f", b"0123456789");
    let opened = f.fs.open(user(), ino, OpenFlags::new(0)).unwrap();
    assert_eq!(f.fs.read(user(), ino, opened.fh, 3, 4).unwrap(), b"3456");
    assert_eq!(f.fs.read(user(), ino, opened.fh, 8, 100).unwrap(), b"89");
    assert_eq!(f.fs.read(user(), ino, opened.fh, 20, 4).unwrap(), b"");
    f.fs.release(user(), ino, opened.fh).unwrap();
}

#[test]
fn create_applies_umask_and_counts_a_lookup() {
    let f = fixture();
    let (attr, opened) =
        f.fs.create(
            user(),
            ROOT,
            name("f"),
            S_IFREG | 0o666,
            0o027,
            OpenFlags::new(libc::O_WRONLY),
        )
        .unwrap();
    assert_eq!(attr.perm, 0o640);
    assert_eq!(f.lookup_count(attr.ino), 1);
    f.lookup(ROOT, "f").unwrap();
    assert_eq!(f.lookup_count(attr.ino), 2);
    f.fs.forget(attr.ino, 2);
    assert_eq!(f.lookup_count(attr.ino), 0);
    f.fs.release(user(), attr.ino, opened.fh).unwrap();
}

#[test]
fn create_of_an_existing_name_with_o_excl_is_eexist() {
    let f = fixture();
    f.write_file(ROOT, "f", b"x");
    let result = f.fs.create(
        user(),
        ROOT,
        name("f"),
        S_IFREG | 0o644,
        0,
        OpenFlags::new(libc::O_RDWR | libc::O_CREAT | libc::O_EXCL),
    );
    assert_eq!(errno(result), libc::EEXIST);
    assert_eq!(
        errno(f.fs.mkdir(user(), ROOT, name("f"), 0o755, 0)),
        libc::EEXIST
    );
}

#[test]
fn create_of_an_existing_file_without_o_excl_opens_it() {
    // POSIX: open(O_CREAT) without O_EXCL opens an existing file.
    let f = fixture();
    let ino = f.write_file(ROOT, "f", b"kept");
    let before = f.lookup_count(ino);
    let (attr, opened) =
        f.fs.create(
            user(),
            ROOT,
            name("f"),
            S_IFREG | 0o600,
            0,
            OpenFlags::new(libc::O_RDWR | libc::O_CREAT),
        )
        .unwrap();
    assert_eq!(attr.ino, ino);
    assert_eq!(attr.perm, 0o644, "the existing file keeps its mode");
    assert_eq!(f.lookup_count(ino), before + 1);
    assert_eq!(f.fs.read(user(), ino, opened.fh, 0, 100).unwrap(), b"kept");
    f.fs.release(user(), ino, opened.fh).unwrap();
}

#[test]
fn create_of_an_existing_directory_without_o_excl_is_eisdir() {
    let f = fixture();
    f.mkdir(ROOT, "d");
    let result = f.fs.create(
        user(),
        ROOT,
        name("d"),
        S_IFREG | 0o644,
        0,
        OpenFlags::new(libc::O_RDWR | libc::O_CREAT),
    );
    assert_eq!(errno(result), libc::EISDIR);
}

#[test]
fn names_longer_than_255_bytes_are_enametoolong() {
    let f = fixture();
    let long = "x".repeat(256);
    assert_eq!(
        errno(f.fs.mkdir(user(), ROOT, name(&long), 0o755, 0)),
        libc::ENAMETOOLONG
    );
    assert_eq!(errno(f.lookup(ROOT, &long)), libc::ENAMETOOLONG);
    f.write_file(ROOT, "a", b"");
    assert_eq!(
        errno(f.rename(ROOT, "a", ROOT, &long, NONE)),
        libc::ENAMETOOLONG
    );
    // 255 bytes is fine.
    f.mkdir(ROOT, &"y".repeat(255));
}

#[test]
fn every_entry_reply_counts_one_lookup() {
    let f = fixture();
    let dir = f.mkdir(ROOT, "d").ino;
    assert_eq!(f.lookup_count(dir), 1);
    let node =
        f.fs.mknod(user(), ROOT, name("n"), S_IFREG | 0o644, 0, 0)
            .unwrap()
            .ino;
    assert_eq!(f.lookup_count(node), 1);
    let link =
        f.fs.symlink(user(), ROOT, name("l"), name("t"))
            .unwrap()
            .ino;
    assert_eq!(f.lookup_count(link), 1);
    f.lookup(ROOT, "d").unwrap();
    f.lookup(ROOT, "d").unwrap();
    assert_eq!(f.lookup_count(dir), 3);
    // Failed lookups count nothing.
    assert!(f.lookup(ROOT, "missing").is_err());
    f.fs.forget(dir, 2);
    assert_eq!(f.lookup_count(dir), 1);
    // Forgetting every lookup keeps the inode: nothing is evicted.
    f.fs.forget(dir, 1);
    assert_eq!(f.lookup_count(dir), 0);
    assert!(f.fs.getattr(user(), dir, None).is_ok());
}

#[test]
fn mknod_creates_a_regular_file() {
    let f = fixture();
    let attr =
        f.fs.mknod(user(), ROOT, name("n"), S_IFREG | 0o600, 0, 0)
            .unwrap();
    assert_eq!(attr.kind, FileType::RegularFile);
    assert_eq!(attr.perm, 0o600);
    assert_eq!(f.lookup(ROOT, "n").unwrap().ino, attr.ino);
}

#[test]
fn setattr_truncates_and_changes_mode() {
    let f = fixture();
    let ino = f.write_file(ROOT, "f", b"0123456789");
    let attr =
        f.fs.setattr(
            user(),
            ino,
            None,
            SetAttrRequest {
                size: Some(4),
                perm: Some(0o755),
                ..SetAttrRequest::default()
            },
        )
        .unwrap();
    assert_eq!(attr.size, 4);
    assert_eq!(attr.perm, 0o755);
    assert_eq!(f.read_all(ino), b"0123");
}

#[test]
fn creating_inside_a_file_is_enotdir() {
    let f = fixture();
    let file = f.write_file(ROOT, "f", b"x");
    assert_eq!(errno(f.lookup(file, "x")), libc::ENOTDIR);
    assert_eq!(
        errno(f.fs.mkdir(user(), file, name("d"), 0o755, 0)),
        libc::ENOTDIR
    );
    assert_eq!(
        errno(f.fs.opendir(user(), file, OpenFlags::new(0))),
        libc::ENOTDIR
    );
}

#[test]
fn opening_a_directory_as_a_file_is_eisdir() {
    let f = fixture();
    let dir = f.mkdir(ROOT, "d");
    assert_eq!(
        errno(f.fs.open(user(), dir.ino, OpenFlags::new(0))),
        libc::EISDIR
    );
}

#[test]
fn statfs_reports_a_block_size() {
    let f = fixture();
    let statfs = f.fs.statfs(user(), ROOT).unwrap();
    assert!(statfs.bsize > 0);
    assert!(statfs.namelen >= 255);
}

#[test]
fn link_is_eperm() {
    let f = fixture();
    let ino = f.write_file(ROOT, "f", b"x");
    assert_eq!(errno(f.fs.link(user(), ino, ROOT, name("g"))), libc::EPERM);
}

// ---------------------------------------------------------------------------
// Directories and readdir
// ---------------------------------------------------------------------------

#[test]
fn mkdir_and_lookup() {
    let f = fixture();
    let d = f.mkdir(ROOT, "d");
    assert_eq!(d.kind, FileType::Directory);
    assert_eq!(d.perm, 0o755);
    let sub = f.mkdir(d.ino, "sub");
    assert_eq!(f.lookup(d.ino, "sub").unwrap().ino, sub.ino);
    assert_eq!(f.parents(sub.ino), vec![d.ino]);
}

#[test]
fn readdir_lists_dot_and_dotdot_first() {
    let f = fixture();
    let d = f.mkdir(ROOT, "d");
    let file = f.write_file(d.ino, "a", b"");
    let sub = f.mkdir(d.ino, "b");
    let entries = f.list(d.ino);
    assert_eq!(entries[0], (".".into(), d.ino, FileType::Directory, 1));
    assert_eq!(entries[1], ("..".into(), ROOT, FileType::Directory, 2));
    let mut rest: Vec<_> = entries[2..]
        .iter()
        .map(|(n, ino, kind, _)| (n.clone(), *ino, *kind))
        .collect();
    rest.sort();
    assert_eq!(
        rest,
        vec![
            ("a".into(), file, FileType::RegularFile),
            ("b".into(), sub.ino, FileType::Directory),
        ]
    );
    assert!(entries[2..].iter().all(|(.., offset)| *offset >= 3));
}

#[test]
fn readdir_of_the_root_names_itself_as_dotdot() {
    let f = fixture();
    let entries = f.list(ROOT);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1], ("..".into(), ROOT, FileType::Directory, 2));
}

#[test]
fn readdir_resumes_after_a_full_buffer() {
    let f = fixture();
    for i in 0..5 {
        f.write_file(ROOT, &format!("f{i}"), b"");
    }
    let opened = f.fs.opendir(user(), ROOT, OpenFlags::new(0)).unwrap();
    let mut seen = Vec::new();
    let mut offset = 0;
    loop {
        // Accept two entries per call; the third reports a full buffer.
        let mut batch = Vec::new();
        f.fs.readdir(user(), ROOT, opened.fh, offset, &mut |_, off, _, n| {
            if batch.len() == 2 {
                return true;
            }
            batch.push((n.to_string_lossy().into_owned(), off));
            false
        })
        .unwrap();
        let Some(last) = batch.last() else { break };
        offset = last.1;
        seen.extend(batch.into_iter().map(|(n, _)| n));
    }
    f.fs.releasedir(user(), ROOT, opened.fh).unwrap();
    seen.sort();
    assert_eq!(seen, vec![".", "..", "f0", "f1", "f2", "f3", "f4"]);
}

/// Every entry of `dir` from `readdirplus` as `(name, attr, offset)`.
fn list_plus(f: &Fixture, dir: INodeNo) -> Vec<(OsString, FileAttr, u64)> {
    let opened = f.fs.opendir(user(), dir, OpenFlags::new(0)).unwrap();
    let mut entries = Vec::new();
    let mut offset = 0;
    loop {
        let mut batch = Vec::new();
        f.fs.readdirplus(user(), dir, opened.fh, offset, &mut |attr, off, n| {
            batch.push((n.to_os_string(), *attr, off));
            false
        })
        .unwrap();
        let Some(last) = batch.last() else { break };
        offset = last.2;
        entries.extend(batch);
    }
    f.fs.releasedir(user(), dir, opened.fh).unwrap();
    entries
}

#[test]
fn readdirplus_returns_attributes_and_counts_one_lookup_per_entry() {
    let f = fixture();
    let d = f.mkdir(ROOT, "d");
    let file = f.write_file(d.ino, "a", b"abc");
    let sub = f.mkdir(d.ino, "b");
    // The creates counted one lookup each; start from what a kernel that
    // forgot everything holds.
    f.fs.forget(d.ino, 1);
    f.fs.forget(file, 1);
    f.fs.forget(sub.ino, 1);

    let entries = list_plus(&f, d.ino);
    let names: Vec<_> = entries.iter().map(|(n, ..)| n.clone()).collect();
    assert_eq!(&names[..2], [OsString::from("."), OsString::from("..")]);
    let mut rest: Vec<_> = entries[2..].iter().collect();
    rest.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(rest[0].0, "a");
    assert_eq!(rest[0].1.ino, file);
    assert_eq!(rest[0].1.size, 3);
    assert_eq!(rest[0].1.kind, FileType::RegularFile);
    assert_eq!(rest[1].0, "b");
    assert_eq!(rest[1].1.ino, sub.ino);
    assert_eq!(rest[1].1.kind, FileType::Directory);
    // The attributes are the ones getattr reports.
    assert_eq!(rest[0].1, f.fs.getattr(user(), file, None).unwrap());

    // The kernel counts a lookup for each entry it was given, except `.`
    // and `..`, which it never looks up.
    assert_eq!(f.lookup_count(file), 1);
    assert_eq!(f.lookup_count(sub.ino), 1);
    assert_eq!(f.lookup_count(d.ino), 0);
    assert_eq!(f.lookup_count(ROOT), 0);

    // A second listing hands the kernel the entries again.
    list_plus(&f, d.ino);
    assert_eq!(f.lookup_count(file), 2);
    assert_eq!(f.lookup_count(sub.ino), 2);
    f.fs.forget(file, 2);
    f.fs.forget(sub.ino, 2);
    assert_eq!(f.lookup_count(file), 0);
}

/// A `VirtualDirectory` whose listing starts with `ghosts` names that no
/// longer resolve, as if they were removed between `readdir` and `lookup`.
struct GhostDirectory {
    inner: VirtualDirectory,
    ghosts: u64,
    /// A name whose `lookup` fails with `EIO`, though it is listed.
    fail_lookup: Option<OsString>,
}

impl DirectoryBackend for GhostDirectory {
    fn is_empty(&mut self, c: &FsContext<'_>) -> VfsResult<bool> {
        self.inner.is_empty(c)
    }

    fn lookup(&mut self, c: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        if self.fail_lookup.as_deref() == Some(name) {
            return Err(VfsError::from_errno(libc::EIO));
        }
        self.inner.lookup(c, name)
    }

    fn find_name_by_inode(&mut self, c: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString> {
        self.inner.find_name_by_inode(c, ino)
    }

    fn get_children_count(&mut self, c: &FsContext<'_>) -> VfsResult<u64> {
        self.inner.get_children_count(c)
    }

    fn add_child(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        self.inner.add_child(c, name, ino, kind)
    }

    fn remove_child(&mut self, c: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        self.inner.remove_child(c, name)
    }

    fn opendir(&mut self, c: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.inner.opendir(c, flags)
    }

    fn readdir(
        &mut self,
        c: &FsContext<'_>,
        handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        // Ghost `i` has offset `3 + i`; the real entries follow, shifted.
        for i in offset.max(2) - 2..self.ghosts {
            let name = format!("ghost{i}");
            if callback(
                INodeNo::new(1 << 40 | i),
                3 + i,
                FileType::RegularFile,
                OsStr::new(&name),
            ) {
                return Ok(());
            }
        }
        let ghosts = self.ghosts;
        self.inner.readdir(
            c,
            handle,
            offset.saturating_sub(ghosts).max(2),
            &mut |ino, off, kind, name| callback(ino, off + ghosts, kind, name),
        )
    }

    fn mknod(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        self.inner.mknod(c, name, ino, kind, perm, rdev)
    }

    fn mkdir(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        self.inner.mkdir(c, name, ino, perm)
    }

    fn symlink(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        self.inner.symlink(c, name, ino, target)
    }

    fn getattr(&mut self, c: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.inner.getattr(c)
    }

    fn setattr(
        &mut self,
        c: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        self.inner.setattr(c, size, atime, mtime, ctime, perm)
    }
}

#[test]
fn readdirplus_goes_on_past_a_batch_whose_entries_all_vanished() {
    // More ghosts than one batch holds: a reply with no entries would tell
    // the kernel the directory ended, and the real entries would never show.
    let f = fixture_with_root(Box::new(GhostDirectory {
        inner: memory_root(),
        ghosts: 300,
        fail_lookup: None,
    }));
    let a = f.write_file(ROOT, "a", b"");
    let b = f.write_file(ROOT, "b", b"");
    f.fs.forget(a, 1);
    f.fs.forget(b, 1);
    let mut names: Vec<_> = list_plus(&f, ROOT)
        .into_iter()
        .map(|(n, ..)| n.to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec![".", "..", "a", "b"]);
    assert_eq!(f.lookup_count(a), 1);
    assert_eq!(f.lookup_count(b), 1);
}

#[test]
fn readdirplus_skips_an_entry_whose_lookup_fails_and_lists_the_rest() {
    let f = fixture_with_root(Box::new(GhostDirectory {
        inner: memory_root(),
        ghosts: 0,
        fail_lookup: Some(OsString::from("c")),
    }));
    let inos: Vec<_> = ["a", "b", "c", "d"]
        .iter()
        .map(|n| f.write_file(ROOT, n, b""))
        .collect();
    for ino in &inos {
        f.fs.forget(*ino, 1);
    }
    let opened = f.fs.opendir(user(), ROOT, OpenFlags::new(0)).unwrap();

    // `c` cannot be listed without attributes, so it is skipped (and
    // logged); the listing goes on with `d` and no call fails.
    let mut handed = Vec::new();
    f.fs.readdirplus(user(), ROOT, opened.fh, 0, &mut |attr, off, n| {
        handed.push((attr.ino, off, n.to_os_string()));
        false
    })
    .unwrap();
    let names: Vec<_> = handed.iter().map(|(.., n)| n.clone()).collect();
    assert_eq!(names, vec![".", "..", "a", "b", "d"]);

    // Resumed after `b`, the first entry is the failing `c`: it is skipped
    // too, instead of failing the call, and `d` follows.
    let resume = handed[3].1;
    let mut again = Vec::new();
    f.fs.readdirplus(user(), ROOT, opened.fh, resume, &mut |_, _, n| {
        again.push(n.to_os_string());
        false
    })
    .unwrap();
    assert_eq!(again, vec![OsString::from("d")]);
    f.fs.releasedir(user(), ROOT, opened.fh).unwrap();

    // Each handed-over file holds one lookup per reply that listed it (`d`
    // twice); the failed one none.
    assert_eq!(f.lookup_count(inos[0]), 1);
    assert_eq!(f.lookup_count(inos[1]), 1);
    assert_eq!(f.lookup_count(inos[2]), 0);
    assert_eq!(f.lookup_count(inos[3]), 2);
}

#[test]
fn readdirplus_counts_nothing_for_an_entry_the_kernel_buffer_refused() {
    let f = fixture();
    let inos: Vec<_> = (0..5)
        .map(|i| f.write_file(ROOT, &format!("f{i}"), b""))
        .collect();
    for ino in &inos {
        f.fs.forget(*ino, 1);
    }
    let opened = f.fs.opendir(user(), ROOT, OpenFlags::new(0)).unwrap();
    let mut accepted = Vec::new();
    let mut offset = 0;
    loop {
        let mut batch = Vec::new();
        f.fs.readdirplus(user(), ROOT, opened.fh, offset, &mut |attr, off, n| {
            // Two entries fit; the third does not.
            if batch.len() == 2 {
                return true;
            }
            batch.push((attr.ino, off, n.to_os_string()));
            false
        })
        .unwrap();
        let Some(last) = batch.last() else { break };
        offset = last.1;
        accepted.extend(batch);
    }
    f.fs.releasedir(user(), ROOT, opened.fh).unwrap();
    // Every file was handed over once, so each has exactly one lookup: a
    // refused entry must not leave a count the kernel never learns of.
    let mut handed: Vec<_> = accepted
        .iter()
        .filter(|(ino, ..)| inos.contains(ino))
        .map(|(ino, ..)| *ino)
        .collect();
    handed.sort();
    let mut expected = inos.clone();
    expected.sort();
    assert_eq!(handed, expected);
    for ino in inos {
        assert_eq!(f.lookup_count(ino), 1, "inode {ino}");
    }
}

#[test]
fn opendir_never_lets_the_kernel_cache() {
    let f = fixture();
    let opened = f.fs.opendir(user(), ROOT, OpenFlags::new(0)).unwrap();
    assert!(!opened.can_cache);
    assert_ne!(opened.fh.as_u64(), 0);
    f.fs.releasedir(user(), ROOT, opened.fh).unwrap();
}

#[test]
fn rmdir_of_a_non_empty_directory_is_enotempty() {
    let f = fixture();
    let d = f.mkdir(ROOT, "d");
    f.write_file(d.ino, "f", b"");
    assert_eq!(errno(f.fs.rmdir(user(), ROOT, name("d"))), libc::ENOTEMPTY);
    f.fs.unlink(user(), d.ino, name("f")).unwrap();
    f.fs.rmdir(user(), ROOT, name("d")).unwrap();
    assert_eq!(errno(f.lookup(ROOT, "d")), libc::ENOENT);
    assert!(f.parents(d.ino).is_empty());
}

#[test]
fn rmdir_of_a_file_is_enotdir_and_unlink_of_a_directory_is_eisdir() {
    let f = fixture();
    f.mkdir(ROOT, "d");
    f.write_file(ROOT, "f", b"");
    assert_eq!(errno(f.fs.rmdir(user(), ROOT, name("f"))), libc::ENOTDIR);
    assert_eq!(errno(f.fs.unlink(user(), ROOT, name("d"))), libc::EISDIR);
    assert_eq!(
        errno(f.fs.unlink(user(), ROOT, name("missing"))),
        libc::ENOENT
    );
}

// ---------------------------------------------------------------------------
// Symlinks
// ---------------------------------------------------------------------------

#[test]
fn symlink_and_readlink() {
    let f = fixture();
    let attr =
        f.fs.symlink(user(), ROOT, name("l"), name("target/path"))
            .unwrap();
    assert_eq!(attr.kind, FileType::Symlink);
    assert_eq!(f.lookup(ROOT, "l").unwrap().ino, attr.ino);
    assert_eq!(
        f.fs.readlink(user(), attr.ino).unwrap(),
        OsString::from("target/path")
    );
    assert_eq!(
        errno(f.fs.symlink(user(), ROOT, name("l"), name("x"))),
        libc::EEXIST
    );
}

// ---------------------------------------------------------------------------
// Unlink of an open file
// ---------------------------------------------------------------------------

#[test]
fn unlinked_open_file_stays_readable_through_its_handle() {
    let f = fixture();
    let ino = f.write_file(ROOT, "f", b"still here");
    let opened = f.fs.open(user(), ino, OpenFlags::new(0)).unwrap();
    f.fs.unlink(user(), ROOT, name("f")).unwrap();
    assert_eq!(errno(f.lookup(ROOT, "f")), libc::ENOENT);
    assert!(f.parents(ino).is_empty());
    assert_eq!(f.fs.getattr(user(), ino, None).unwrap().nlink, 0);
    assert_eq!(
        f.fs.read(user(), ino, opened.fh, 0, 100).unwrap(),
        b"still here"
    );
    f.fs.release(user(), ino, opened.fh).unwrap();
}

// ---------------------------------------------------------------------------
// Rename
// ---------------------------------------------------------------------------

#[test]
fn rename_within_a_directory() {
    let f = fixture();
    let ino = f.write_file(ROOT, "a", b"A");
    f.rename(ROOT, "a", ROOT, "b", NONE).unwrap();
    assert_eq!(errno(f.lookup(ROOT, "a")), libc::ENOENT);
    assert_eq!(f.lookup(ROOT, "b").unwrap().ino, ino);
    assert_eq!(f.parents(ino), vec![ROOT]);
}

#[test]
fn rename_onto_itself_is_a_no_op() {
    let f = fixture();
    let ino = f.write_file(ROOT, "a", b"A");
    f.rename(ROOT, "a", ROOT, "a", NONE).unwrap();
    assert_eq!(f.lookup(ROOT, "a").unwrap().ino, ino);
    assert_eq!(f.parents(ino), vec![ROOT]);
}

#[test]
fn rename_over_an_existing_file_in_the_same_directory() {
    let f = fixture();
    let a = f.write_file(ROOT, "a", b"new");
    let b = f.write_file(ROOT, "b", b"old");
    f.rename(ROOT, "a", ROOT, "b", NONE).unwrap();
    assert_eq!(errno(f.lookup(ROOT, "a")), libc::ENOENT);
    assert_eq!(f.lookup(ROOT, "b").unwrap().ino, a);
    assert_eq!(f.read_all(a), b"new");
    assert!(f.parents(b).is_empty());
    assert_eq!(f.parents(a), vec![ROOT]);
}

#[test]
fn rename_across_directories() {
    let f = fixture();
    let d1 = f.mkdir(ROOT, "d1").ino;
    let d2 = f.mkdir(ROOT, "d2").ino;
    let ino = f.write_file(d1, "f", b"x");
    f.rename(d1, "f", d2, "g", NONE).unwrap();
    assert_eq!(errno(f.lookup(d1, "f")), libc::ENOENT);
    assert_eq!(f.lookup(d2, "g").unwrap().ino, ino);
    assert_eq!(f.parents(ino), vec![d2]);
}

#[test]
fn rename_over_an_existing_file_across_directories() {
    let f = fixture();
    let d1 = f.mkdir(ROOT, "d1").ino;
    let d2 = f.mkdir(ROOT, "d2").ino;
    let src = f.write_file(d1, "f", b"src");
    let tgt = f.write_file(d2, "g", b"tgt");
    f.rename(d1, "f", d2, "g", NONE).unwrap();
    assert_eq!(f.lookup(d2, "g").unwrap().ino, src);
    assert!(f.parents(tgt).is_empty());
    assert_eq!(f.parents(src), vec![d2]);
}

#[test]
fn rename_a_directory_moves_its_subtree() {
    let f = fixture();
    let d = f.mkdir(ROOT, "d").ino;
    let inner = f.write_file(d, "inner", b"in");
    let other = f.mkdir(ROOT, "other").ino;
    f.rename(ROOT, "d", other, "moved", NONE).unwrap();
    let moved = f.lookup(other, "moved").unwrap();
    assert_eq!(moved.ino, d);
    assert_eq!(f.parents(d), vec![other]);
    assert_eq!(f.lookup(d, "inner").unwrap().ino, inner);
    let entries = f.list(d);
    assert_eq!(entries[1].1, other, "`..` follows the new parent");
}

#[test]
fn rename_a_directory_over_an_empty_directory() {
    let f = fixture();
    let a = f.mkdir(ROOT, "a").ino;
    let b = f.mkdir(ROOT, "b").ino;
    f.rename(ROOT, "a", ROOT, "b", NONE).unwrap();
    assert_eq!(f.lookup(ROOT, "b").unwrap().ino, a);
    assert!(f.parents(b).is_empty());
}

#[test]
fn rename_a_directory_over_a_non_empty_directory_is_enotempty() {
    let f = fixture();
    f.mkdir(ROOT, "a");
    let b = f.mkdir(ROOT, "b").ino;
    f.write_file(b, "f", b"");
    assert_eq!(errno(f.rename(ROOT, "a", ROOT, "b", NONE)), libc::ENOTEMPTY);
}

#[test]
fn rename_type_mismatches() {
    let f = fixture();
    f.mkdir(ROOT, "d");
    f.write_file(ROOT, "f", b"");
    assert_eq!(errno(f.rename(ROOT, "f", ROOT, "d", NONE)), libc::EISDIR);
    assert_eq!(errno(f.rename(ROOT, "d", ROOT, "f", NONE)), libc::ENOTDIR);
    // Nothing moved.
    assert_eq!(f.lookup(ROOT, "f").unwrap().kind, FileType::RegularFile);
    assert_eq!(f.lookup(ROOT, "d").unwrap().kind, FileType::Directory);
}

#[test]
fn rename_of_a_missing_source_is_enoent() {
    let f = fixture();
    assert_eq!(errno(f.rename(ROOT, "nope", ROOT, "x", NONE)), libc::ENOENT);
}

#[test]
fn rename_into_its_own_subtree_is_einval() {
    let f = fixture();
    let a = f.mkdir(ROOT, "a").ino;
    let b = f.mkdir(a, "b").ino;
    assert_eq!(errno(f.rename(ROOT, "a", a, "x", NONE)), libc::EINVAL);
    assert_eq!(errno(f.rename(ROOT, "a", b, "x", NONE)), libc::EINVAL);
}

#[test]
fn rename_to_the_parent_directory_is_enotempty() {
    // mv a/b a: the target `a` is the source's parent, which is not empty.
    let f = fixture();
    let a = f.mkdir(ROOT, "a").ino;
    let b = f.mkdir(a, "b").ino;
    assert_eq!(errno(f.rename(a, "b", ROOT, "a", NONE)), libc::ENOTEMPTY);
    assert_eq!(f.parents(b), vec![a]);
}

#[test]
fn rename_noreplace() {
    let f = fixture();
    f.write_file(ROOT, "a", b"a");
    f.write_file(ROOT, "b", b"b");
    assert_eq!(
        errno(f.rename(ROOT, "a", ROOT, "b", RenameFlags::NOREPLACE)),
        libc::EEXIST
    );
    f.rename(ROOT, "a", ROOT, "c", RenameFlags::NOREPLACE)
        .unwrap();
    assert!(f.lookup(ROOT, "c").is_ok());
}

#[test]
fn rename_exchange_in_one_directory() {
    let f = fixture();
    let a = f.write_file(ROOT, "a", b"a");
    let b = f.write_file(ROOT, "b", b"b");
    f.rename(ROOT, "a", ROOT, "b", RenameFlags::EXCHANGE)
        .unwrap();
    assert_eq!(f.lookup(ROOT, "a").unwrap().ino, b);
    assert_eq!(f.lookup(ROOT, "b").unwrap().ino, a);
    assert_eq!(f.parents(a), vec![ROOT]);
    assert_eq!(f.parents(b), vec![ROOT]);
}

#[test]
fn rename_exchange_across_directories_and_kinds() {
    let f = fixture();
    let d1 = f.mkdir(ROOT, "d1").ino;
    let d2 = f.mkdir(ROOT, "d2").ino;
    let file = f.write_file(d1, "x", b"file");
    let dir = f.mkdir(d2, "y").ino;
    f.rename(d1, "x", d2, "y", RenameFlags::EXCHANGE).unwrap();
    assert_eq!(f.lookup(d1, "x").unwrap().ino, dir);
    assert_eq!(f.lookup(d1, "x").unwrap().kind, FileType::Directory);
    assert_eq!(f.lookup(d2, "y").unwrap().ino, file);
    assert_eq!(f.parents(file), vec![d2]);
    assert_eq!(f.parents(dir), vec![d1]);
}

#[test]
fn rename_exchange_needs_both_names() {
    let f = fixture();
    f.write_file(ROOT, "a", b"a");
    assert_eq!(
        errno(f.rename(ROOT, "a", ROOT, "missing", RenameFlags::EXCHANGE)),
        libc::ENOENT
    );
}

#[test]
fn rename_exchange_with_an_ancestor_is_einval() {
    // exchange a/b with a: `a` would move into its own child.
    let f = fixture();
    let a = f.mkdir(ROOT, "a").ino;
    f.mkdir(a, "b");
    assert_eq!(
        errno(f.rename(a, "b", ROOT, "a", RenameFlags::EXCHANGE)),
        libc::EINVAL
    );
}

#[test]
fn rename_with_both_flags_is_einval() {
    let f = fixture();
    f.write_file(ROOT, "a", b"a");
    f.write_file(ROOT, "b", b"b");
    let both = RenameFlags::new(RenameFlags::NOREPLACE.bits() | RenameFlags::EXCHANGE.bits());
    assert_eq!(errno(f.rename(ROOT, "a", ROOT, "b", both)), libc::EINVAL);
}

// ---------------------------------------------------------------------------
// Extensions and notifier
// ---------------------------------------------------------------------------

#[test]
fn context_carries_the_inode_allocator() {
    let f = fixture();
    let context = f.fs.create_context(user());
    assert!(context.extensions.get::<InodeAllocator>().is_some());
    assert_eq!(context.user_context, user());
}

#[derive(Default)]
struct RecordingNotifier {
    calls: Mutex<Vec<String>>,
}

impl InvalidationNotifier for RecordingNotifier {
    fn inval_entry(&self, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("entry {} {}", parent, name.to_string_lossy()));
        Ok(())
    }

    fn inval_inode(&self, ino: INodeNo, offset: i64, len: i64) -> VfsResult<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("inode {ino} {offset} {len}"));
        Ok(())
    }
}

#[test]
fn notifications_go_to_the_installed_notifier() {
    let f = fixture();
    // Without a notifier they are no-ops.
    assert!(f.fs.notifier().is_none());
    f.fs.notify_inval_entry(ROOT, name("x")).unwrap();
    let notifier = Arc::new(RecordingNotifier::default());
    f.fs.set_notifier(notifier.clone());
    assert!(f.fs.notifier().is_some());
    f.fs.notify_inval_entry(ROOT, name("x")).unwrap();
    f.fs.notify_inval_inode(INodeNo::new(7)).unwrap();
    assert_eq!(
        *notifier.calls.lock().unwrap(),
        vec!["entry 1 x".to_owned(), "inode 7 0 -1".to_owned()]
    );
}

#[test]
fn mutations_do_not_notify() {
    // No invalidation inside FUSE callbacks: the kernel updates its own
    // caches for operations that go through it.
    let f = fixture();
    let notifier = Arc::new(RecordingNotifier::default());
    f.fs.set_notifier(notifier.clone());
    let d = f.mkdir(ROOT, "d").ino;
    f.write_file(d, "a", b"x");
    f.rename(d, "a", ROOT, "b", NONE).unwrap();
    f.fs.unlink(user(), ROOT, name("b")).unwrap();
    f.fs.rmdir(user(), ROOT, name("d")).unwrap();
    assert!(notifier.calls.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Backends with behaviour the in-memory ones lack
// ---------------------------------------------------------------------------

/// A file that returns at most `CHUNK` bytes per read, counts its
/// `release` calls and records the `datasync` of its `fsync` calls.
struct ChunkyFile {
    data: Vec<u8>,
    releases: Arc<AtomicUsize>,
    fsyncs: Arc<std::sync::Mutex<Vec<bool>>>,
}

const CHUNK: usize = 3;

impl FileBackend for ChunkyFile {
    fn read(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let start = (offset as usize).min(self.data.len());
        let n = buffer.len().min(CHUNK).min(self.data.len() - start);
        buffer[..n].copy_from_slice(&self.data[start..start + n]);
        Ok(n)
    }

    fn write(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: i64,
        _: &[u8],
    ) -> VfsResult<u32> {
        Err(VfsError::permission_denied("read-only"))
    }

    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(BackendAttr {
            size: self.data.len() as u64,
            ..BackendAttr::default_for_file()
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
        self.getattr(context)
    }

    fn release(&mut self, _: &FsContext<'_>, _: FileDescriptor) -> VfsResult<()> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn fsync(&mut self, _: &FsContext<'_>, _: FileDescriptor, datasync: bool) -> VfsResult<()> {
        self.fsyncs.lock().unwrap().push(datasync);
        Ok(())
    }
}

/// A root holding one `ChunkyFile` named "chunky".
fn chunky_fixture(data: &[u8]) -> (Fixture, Arc<AtomicUsize>) {
    let (f, releases, _) = chunky_fixture_with_fsyncs(data);
    (f, releases)
}

/// [`chunky_fixture`], and the `datasync` of each `fsync` the file got.
fn chunky_fixture_with_fsyncs(
    data: &[u8],
) -> (Fixture, Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<bool>>>) {
    let releases = Arc::new(AtomicUsize::new(0));
    let fsyncs = Arc::new(std::sync::Mutex::new(vec![]));
    let mut root = memory_root();
    root.insert_new_child(
        "chunky".into(),
        INodeNo::new(1_000_000),
        FileType::RegularFile,
        NewChild::File(Box::new(ChunkyFile {
            data: data.to_vec(),
            releases: releases.clone(),
            fsyncs: fsyncs.clone(),
        })),
    )
    .unwrap();
    (fixture_with_root(Box::new(root)), releases, fsyncs)
}

#[test]
fn read_retries_short_backend_reads_until_the_buffer_is_full() {
    let (f, _) = chunky_fixture(b"0123456789");
    let ino = f.lookup(ROOT, "chunky").unwrap().ino;
    let opened = f.fs.open(user(), ino, OpenFlags::new(0)).unwrap();
    assert_eq!(
        f.fs.read(user(), ino, opened.fh, 1, 8).unwrap(),
        b"12345678"
    );
    assert_eq!(
        f.fs.read(user(), ino, opened.fh, 0, 100).unwrap(),
        b"0123456789"
    );
    assert_eq!(f.fs.read(user(), ino, opened.fh, 10, 4).unwrap(), b"");
    f.fs.release(user(), ino, opened.fh).unwrap();
}

/// `fsync` and `fdatasync` reach the file's backend, with `datasync`, for
/// an open handle only.
#[test]
fn fsync_reaches_the_backend() {
    let (f, _, fsyncs) = chunky_fixture_with_fsyncs(b"x");
    let ino = f.lookup(ROOT, "chunky").unwrap().ino;
    let opened = f.fs.open(user(), ino, OpenFlags::new(0)).unwrap();
    f.fs.fsync(user(), ino, opened.fh, false).unwrap();
    f.fs.fsync(user(), ino, opened.fh, true).unwrap();
    assert_eq!(*fsyncs.lock().unwrap(), [false, true]);
    f.fs.release(user(), ino, opened.fh).unwrap();
    assert_eq!(
        errno(f.fs.fsync(user(), ino, opened.fh, false)),
        libc::EBADF
    );
    assert_eq!(fsyncs.lock().unwrap().len(), 2);
}

#[test]
fn backend_release_runs_once_on_the_last_close() {
    let (f, releases) = chunky_fixture(b"x");
    let ino = f.lookup(ROOT, "chunky").unwrap().ino;
    let first = f.fs.open(user(), ino, OpenFlags::new(0)).unwrap();
    let second = f.fs.open(user(), ino, OpenFlags::new(0)).unwrap();
    assert_ne!(first.fh, second.fh);
    f.fs.release(user(), ino, first.fh).unwrap();
    assert_eq!(releases.load(Ordering::SeqCst), 0);
    // The released handle is gone; the other still reads.
    assert_eq!(errno(f.fs.read(user(), ino, first.fh, 0, 1)), libc::EBADF);
    assert_eq!(f.fs.read(user(), ino, second.fh, 0, 1).unwrap(), b"x");
    f.fs.release(user(), ino, second.fh).unwrap();
    assert_eq!(releases.load(Ordering::SeqCst), 1);
}

/// A `VirtualDirectory` whose `add_child` fails while `fail_add_child` is
/// set, to check that renames put the entries back.
struct FailingDirectory {
    inner: VirtualDirectory,
    fail_add_child: Arc<AtomicBool>,
}

impl DirectoryBackend for FailingDirectory {
    fn is_empty(&mut self, c: &FsContext<'_>) -> VfsResult<bool> {
        self.inner.is_empty(c)
    }

    fn lookup(&mut self, c: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        self.inner.lookup(c, name)
    }

    fn find_name_by_inode(&mut self, c: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString> {
        self.inner.find_name_by_inode(c, ino)
    }

    fn get_children_count(&mut self, c: &FsContext<'_>) -> VfsResult<u64> {
        self.inner.get_children_count(c)
    }

    fn add_child(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        if self.fail_add_child.swap(false, Ordering::SeqCst) {
            return Err(VfsError::eio("injected add_child failure"));
        }
        self.inner.add_child(c, name, ino, kind)
    }

    fn remove_child(&mut self, c: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        self.inner.remove_child(c, name)
    }

    fn opendir(&mut self, c: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.inner.opendir(c, flags)
    }

    fn readdir(
        &mut self,
        c: &FsContext<'_>,
        handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.inner.readdir(c, handle, offset, callback)
    }

    fn mknod(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        self.inner.mknod(c, name, ino, kind, perm, rdev)
    }

    fn mkdir(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        self.inner.mkdir(c, name, ino, perm)
    }

    fn symlink(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        self.inner.symlink(c, name, ino, target)
    }

    fn getattr(&mut self, c: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.inner.getattr(c)
    }

    fn setattr(
        &mut self,
        c: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        self.inner.setattr(c, size, atime, mtime, ctime, perm)
    }
}

/// A fixture whose root fails its next `add_child` once `fail` is set.
fn failing_fixture() -> (Fixture, Arc<AtomicBool>) {
    let fail = Arc::new(AtomicBool::new(false));
    let root = FailingDirectory {
        inner: memory_root(),
        fail_add_child: fail.clone(),
    };
    (fixture_with_root(Box::new(root)), fail)
}

#[test]
fn failed_move_puts_the_source_entry_back() {
    let (f, fail) = failing_fixture();
    let a = f.write_file(ROOT, "a", b"a");
    fail.store(true, Ordering::SeqCst);
    assert_eq!(errno(f.rename(ROOT, "a", ROOT, "b", NONE)), libc::EIO);
    assert_eq!(f.lookup(ROOT, "a").unwrap().ino, a);
    assert_eq!(errno(f.lookup(ROOT, "b")), libc::ENOENT);
    assert_eq!(f.parents(a), vec![ROOT]);
}

#[test]
fn failed_move_across_directories_puts_the_source_entry_back() {
    let (f, fail) = failing_fixture();
    let d = f.mkdir(ROOT, "d").ino;
    let x = f.write_file(d, "x", b"x");
    // The target, the root, fails to add the entry.
    fail.store(true, Ordering::SeqCst);
    assert_eq!(errno(f.rename(d, "x", ROOT, "y", NONE)), libc::EIO);
    assert_eq!(f.lookup(d, "x").unwrap().ino, x);
    assert_eq!(errno(f.lookup(ROOT, "y")), libc::ENOENT);
    assert_eq!(f.parents(x), vec![d]);
}

#[test]
fn failed_overwrite_puts_both_entries_back() {
    let (f, fail) = failing_fixture();
    let a = f.write_file(ROOT, "a", b"a");
    let b = f.write_file(ROOT, "b", b"b");
    fail.store(true, Ordering::SeqCst);
    assert_eq!(errno(f.rename(ROOT, "a", ROOT, "b", NONE)), libc::EIO);
    assert_eq!(f.lookup(ROOT, "a").unwrap().ino, a);
    assert_eq!(f.lookup(ROOT, "b").unwrap().ino, b);
    assert_eq!(f.parents(a), vec![ROOT]);
    assert_eq!(f.parents(b), vec![ROOT]);
}

#[test]
fn failed_exchange_puts_both_entries_back() {
    let (f, fail) = failing_fixture();
    let a = f.write_file(ROOT, "a", b"a");
    let b = f.write_file(ROOT, "b", b"b");
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        errno(f.rename(ROOT, "a", ROOT, "b", RenameFlags::EXCHANGE)),
        libc::EIO
    );
    assert_eq!(f.lookup(ROOT, "a").unwrap().ino, a);
    assert_eq!(f.lookup(ROOT, "b").unwrap().ino, b);
    assert_eq!(f.parents(a), vec![ROOT]);
    assert_eq!(f.parents(b), vec![ROOT]);
}

#[test]
fn failed_second_add_of_an_exchange_puts_both_entries_back() {
    // The first add_child succeeds and the second fails: the exchange must
    // also take back the entry it already added.
    let (f, fail) = failing_fixture();
    let src_dir = f.mkdir(ROOT, "s").ino;
    let a = f.write_file(src_dir, "a", b"a");
    let b = f.write_file(ROOT, "b", b"b");
    // Exchange s/a with b: the source parent (a plain VirtualDirectory)
    // adds first and succeeds; the root then fails.
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        errno(f.rename(src_dir, "a", ROOT, "b", RenameFlags::EXCHANGE)),
        libc::EIO
    );
    assert_eq!(f.lookup(src_dir, "a").unwrap().ino, a);
    assert_eq!(f.lookup(ROOT, "b").unwrap().ino, b);
    assert_eq!(f.parents(a), vec![src_dir]);
    assert_eq!(f.parents(b), vec![ROOT]);
}

// ---------------------------------------------------------------------------
// Hard links through a backend that accepts them
// ---------------------------------------------------------------------------

/// A file that records that vfs_core called its `gone`.
struct GoneFile {
    gone: Arc<AtomicUsize>,
}

impl FileBackend for GoneFile {
    fn read(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: i64,
        _: &mut [u8],
    ) -> VfsResult<usize> {
        Ok(0)
    }

    fn write(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        Ok(data.len() as u32)
    }

    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(BackendAttr::default_for_file())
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
        self.getattr(context)
    }

    fn gone(&mut self, _: &FsContext<'_>) {
        self.gone.fetch_add(1, Ordering::SeqCst);
    }
}

/// A `FailingDirectory` (that never fails) whose `link_child` adds the
/// entry, as a backend that supports hard links does.
struct LinkingDirectory(FailingDirectory);

impl DirectoryBackend for LinkingDirectory {
    fn is_empty(&mut self, c: &FsContext<'_>) -> VfsResult<bool> {
        self.0.is_empty(c)
    }

    fn lookup(&mut self, c: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        self.0.lookup(c, name)
    }

    fn find_name_by_inode(&mut self, c: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString> {
        self.0.find_name_by_inode(c, ino)
    }

    fn get_children_count(&mut self, c: &FsContext<'_>) -> VfsResult<u64> {
        self.0.get_children_count(c)
    }

    fn add_child(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        self.0.add_child(c, name, ino, kind)
    }

    fn link_child(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        self.0.add_child(c, name, ino, kind)
    }

    fn remove_child(&mut self, c: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        self.0.remove_child(c, name)
    }

    fn opendir(&mut self, c: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.0.opendir(c, flags)
    }

    fn readdir(
        &mut self,
        c: &FsContext<'_>,
        handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.0.readdir(c, handle, offset, callback)
    }

    fn mknod(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        self.0.mknod(c, name, ino, kind, perm, rdev)
    }

    fn mkdir(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        self.0.mkdir(c, name, ino, perm)
    }

    fn symlink(
        &mut self,
        c: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        self.0.symlink(c, name, ino, target)
    }

    fn getattr(&mut self, c: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.0.getattr(c)
    }

    fn setattr(
        &mut self,
        c: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        self.0.setattr(c, size, atime, mtime, ctime, perm)
    }
}

/// A linking root holding one `GoneFile` named "f", and the count of its
/// `gone` calls.
fn linking_fixture() -> (Fixture, Arc<AtomicUsize>) {
    let gone = Arc::new(AtomicUsize::new(0));
    let mut inner = memory_root();
    inner
        .insert_new_child(
            "f".into(),
            INodeNo::new(1_000_000),
            FileType::RegularFile,
            NewChild::File(Box::new(GoneFile { gone: gone.clone() })),
        )
        .unwrap();
    let root = LinkingDirectory(FailingDirectory {
        inner,
        fail_add_child: Arc::new(AtomicBool::new(false)),
    });
    (fixture_with_root(Box::new(root)), gone)
}

#[test]
fn a_link_the_backend_accepts_is_a_second_name_of_one_inode() {
    let (f, gone) = linking_fixture();
    let ino = f.lookup(ROOT, "f").unwrap().ino;
    let before = f.lookup_count(ino);
    let attr = f.fs.link(user(), ino, ROOT, name("g")).unwrap();
    assert_eq!(attr.ino, ino);
    assert_eq!(attr.nlink, 2);
    // The entry reply hands the kernel the inode once more.
    assert_eq!(f.lookup_count(ino), before + 1);
    assert_eq!(f.lookup(ROOT, "g").unwrap().ino, ino);
    assert_eq!(f.lookup(ROOT, "f").unwrap().nlink, 2);
    assert_eq!(f.parents(ino), vec![ROOT, ROOT]);

    // One name goes: the inode stays, with one link, and is not gone.
    f.fs.unlink(user(), ROOT, name("f")).unwrap();
    assert_eq!(f.lookup(ROOT, "g").unwrap().nlink, 1);
    assert_eq!(gone.load(Ordering::SeqCst), 0);
    // The last name goes: now it is.
    f.fs.unlink(user(), ROOT, name("g")).unwrap();
    assert_eq!(gone.load(Ordering::SeqCst), 1);
}

#[test]
fn renaming_over_one_name_of_a_linked_file_keeps_the_other() {
    let (f, gone) = linking_fixture();
    let ino = f.lookup(ROOT, "f").unwrap().ino;
    f.fs.link(user(), ino, ROOT, name("g")).unwrap();
    let other = f.write_file(ROOT, "h", b"h");
    f.rename(ROOT, "h", ROOT, "g", NONE).unwrap();
    assert_eq!(f.lookup(ROOT, "g").unwrap().ino, other);
    assert_eq!(f.lookup(ROOT, "f").unwrap().nlink, 1);
    assert_eq!(gone.load(Ordering::SeqCst), 0);
    // A rename between two names of one inode does nothing (POSIX).
    f.fs.link(user(), ino, ROOT, name("i")).unwrap();
    f.rename(ROOT, "f", ROOT, "i", NONE).unwrap();
    assert_eq!(f.lookup(ROOT, "f").unwrap().ino, ino);
    assert_eq!(f.lookup(ROOT, "i").unwrap().nlink, 2);
}

#[test]
fn link_errors_follow_posix() {
    let (f, _) = linking_fixture();
    let ino = f.lookup(ROOT, "f").unwrap().ino;
    let dir = f.mkdir(ROOT, "d").ino;
    // A directory is never linked (Linux: EPERM).
    assert_eq!(errno(f.fs.link(user(), dir, ROOT, name("e"))), libc::EPERM);
    // The new name exists.
    f.write_file(ROOT, "x", b"x");
    assert_eq!(errno(f.fs.link(user(), ino, ROOT, name("x"))), libc::EEXIST);
    // The new parent is a file.
    let file = f.lookup(ROOT, "x").unwrap().ino;
    assert_eq!(
        errno(f.fs.link(user(), ino, file, name("y"))),
        libc::ENOTDIR
    );
    // Too long a name.
    let long = "n".repeat(256);
    assert_eq!(
        errno(f.fs.link(user(), ino, ROOT, name(&long))),
        libc::ENAMETOOLONG
    );
    // A backend without hard links (the in-memory subdirectory) refuses.
    assert_eq!(errno(f.fs.link(user(), ino, dir, name("y"))), libc::EPERM);
    assert_eq!(f.parents(ino), vec![ROOT]);
}
