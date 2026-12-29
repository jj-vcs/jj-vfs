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

//! Mount tests of `FuserAdapter` over an in-memory tree (needs `/dev/fuse`,
//! which GitHub-hosted runners provide). Owner: package A3.
//!
//! The test mounts `VfsCore` over a `VirtualDirectory` with in-memory
//! children in a temporary directory and drives it with plain `std::fs`
//! calls, the equivalents of `ls`, `stat`, `cat`, `mkdir`, `mv`, `rm` and
//! `ln -s`. It skips with a message when `/dev/fuse` or `fusermount3` is
//! missing, unless `JJ_VFS_REQUIRE_E2E=1`.
//!
//! The later tests check the kernel-facing options (`readdirplus`, the
//! writeback cache) by comparing what the kernel shows with what the
//! filesystem core holds, which is where a lost or mis-counted request
//! would show.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

use std::fs;
use std::io::ErrorKind;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::extensions::ExtensionsBuilder;
use core_vfs_reimpl::filesystem::BackingFile;
use core_vfs_reimpl::filesystem::BackingScope;
use core_vfs_reimpl::filesystem::Filesystem;
use core_vfs_reimpl::fuser_adapter::AdapterConfig;
use core_vfs_reimpl::fuser_adapter::FuserAdapter;
use core_vfs_reimpl::fuser_adapter::MountSession;
use core_vfs_reimpl::locking::lock_inode;
use core_vfs_reimpl::memory_nodes::MemoryChildFactory;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::vfs_core::VfsCore;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

/// Why the mount test cannot run here, if it cannot.
fn missing_prerequisite() -> Option<String> {
    if !Path::new("/dev/fuse").exists() {
        return Some("/dev/fuse does not exist".to_owned());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let has_fusermount3 = std::env::split_paths(&path).any(|dir| dir.join("fusermount3").exists());
    if !has_fusermount3 {
        return Some("fusermount3 is not on PATH".to_owned());
    }
    None
}

fn e2e_required() -> bool {
    std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() == Ok("1")
}

/// Fails when `JJ_VFS_REQUIRE_E2E=1`; otherwise prints why the test skips.
fn skip(reason: &str) {
    if e2e_required() {
        panic!("JJ_VFS_REQUIRE_E2E=1 but the FUSE mount test cannot run: {reason}");
    }
    eprintln!("skipping the FUSE mount test: {reason} (set JJ_VFS_REQUIRE_E2E=1 to fail instead)");
}

/// Returns false (after printing why) when the test must be skipped.
fn can_mount() -> bool {
    match missing_prerequisite() {
        None => true,
        Some(reason) => {
            skip(&reason);
            false
        }
    }
}

/// Whether `path` is a mount point, according to `/proc/self/mountinfo`.
fn is_mounted(path: &Path) -> bool {
    // Any mount of the machine may have a path that is not UTF-8.
    let mountinfo = fs::read("/proc/self/mountinfo").unwrap();
    let mountinfo = String::from_utf8_lossy(&mountinfo);
    let path = path.to_str().unwrap();
    mountinfo
        .lines()
        .any(|line| line.split(' ').nth(4) == Some(path))
}

fn raw_errno(error: std::io::Error) -> i32 {
    error.raw_os_error().expect("an OS error")
}

#[test]
fn mount_serves_the_in_memory_tree() {
    if !can_mount() {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let owner = UserContext::new(unsafe { libc::geteuid() }, unsafe { libc::getegid() });
    let root_attr = BackendAttr {
        kind: FileType::Directory,
        perm: 0o755,
        ..BackendAttr::default_for_file()
    };
    let root = VirtualDirectory::new(root_attr, Arc::new(MemoryChildFactory::new()));
    let fs_core = Arc::new(VfsCore::new(
        Box::new(root),
        owner,
        ExtensionsBuilder::new(),
        Arc::new(RealClock),
        rt.handle().clone(),
    ));

    let tempdir = tempfile::tempdir().unwrap();
    let mnt = tempdir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    let mnt = mnt.canonicalize().unwrap();
    // A container may have /dev/fuse and fusermount3 and still deny the
    // mount itself.
    let session = match FuserAdapter::new(fs_core.clone(), AdapterConfig::default()).mount(&mnt) {
        Ok(session) => session,
        Err(error) => {
            skip(&format!("mounting failed: {error}"));
            return;
        }
    };
    assert!(is_mounted(&mnt), "the mount is not in /proc/self/mountinfo");

    // ls of the empty root.
    assert_eq!(fs::read_dir(&mnt).unwrap().count(), 0);
    let root_meta = fs::metadata(&mnt).unwrap();
    assert!(root_meta.is_dir());
    assert_eq!(root_meta.uid(), owner.uid);

    // Write, stat and cat a file.
    let file = mnt.join("hello.txt");
    fs::write(&file, b"hello, world\n").unwrap();
    let meta = fs::metadata(&file).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.len(), 13);
    assert_eq!(meta.uid(), owner.uid);
    assert_eq!(meta.nlink(), 1);
    assert_eq!(fs::read_to_string(&file).unwrap(), "hello, world\n");

    // Overwrite in place, append, truncate.
    {
        let mut handle = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .unwrap();
        handle.seek(SeekFrom::Start(7)).unwrap();
        handle.write_all(b"jj").unwrap();
        handle.seek(SeekFrom::Start(0)).unwrap();
        let mut content = String::new();
        handle.read_to_string(&mut content).unwrap();
        assert_eq!(content, "hello, jjrld\n");
    }
    fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(b"more\n")
        .unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "hello, jjrld\nmore\n");
    fs::write(&file, b"short").unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "short");

    // chmod.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);

    // mkdir and a nested file.
    let dir = mnt.join("dir");
    fs::create_dir(&dir).unwrap();
    assert!(fs::metadata(&dir).unwrap().is_dir());
    fs::write(dir.join("inner"), b"inner").unwrap();

    // ls lists names.
    let mut names: Vec<String> = fs::read_dir(&mnt)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, vec!["dir", "hello.txt"]);

    // ln -s and readlink; following the link reads the target.
    let link = mnt.join("link");
    std::os::unix::fs::symlink("dir/inner", &link).unwrap();
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("dir/inner"));
    assert_eq!(fs::read_to_string(&link).unwrap(), "inner");

    // mv: within a directory, across directories, over an existing file.
    fs::rename(&file, mnt.join("renamed.txt")).unwrap();
    assert_eq!(fs::metadata(&file).unwrap_err().kind(), ErrorKind::NotFound);
    fs::rename(mnt.join("renamed.txt"), dir.join("moved.txt")).unwrap();
    assert_eq!(fs::read_to_string(dir.join("moved.txt")).unwrap(), "short");
    fs::rename(dir.join("moved.txt"), dir.join("inner")).unwrap();
    assert_eq!(fs::read_to_string(dir.join("inner")).unwrap(), "short");

    // Unlink of an open file: still readable through the open handle.
    let doomed = mnt.join("doomed");
    fs::write(&doomed, b"still here").unwrap();
    let mut open = fs::File::open(&doomed).unwrap();
    fs::remove_file(&doomed).unwrap();
    let mut content = String::new();
    open.read_to_string(&mut content).unwrap();
    assert_eq!(content, "still here");
    drop(open);

    // The errno cases.
    assert_eq!(
        raw_errno(fs::metadata(mnt.join("missing")).unwrap_err()),
        libc::ENOENT
    );
    assert_eq!(
        raw_errno(fs::create_dir(dir.join("inner").join("sub")).unwrap_err()),
        libc::ENOTDIR
    );
    assert_eq!(raw_errno(fs::create_dir(&dir).unwrap_err()), libc::EEXIST);
    assert_eq!(
        raw_errno(fs::remove_dir(&dir).unwrap_err()),
        libc::ENOTEMPTY
    );
    assert_eq!(
        raw_errno(fs::hard_link(dir.join("inner"), mnt.join("hard")).unwrap_err()),
        libc::EPERM
    );
    assert_eq!(
        raw_errno(fs::remove_file(mnt.join("missing")).unwrap_err()),
        libc::ENOENT
    );

    // rm -r.
    fs::remove_file(&link).unwrap();
    fs::remove_file(dir.join("inner")).unwrap();
    fs::remove_dir(&dir).unwrap();
    assert_eq!(fs::read_dir(&mnt).unwrap().count(), 0);

    // A clean unmount.
    session.unmount().unwrap();
    assert!(
        !is_mounted(&mnt),
        "the mount is still in /proc/self/mountinfo"
    );
    drop(fs_core);
}

/// A memory-backed mount for the option tests.
struct Mounted {
    core: Arc<VfsCore>,
    mnt: std::path::PathBuf,
    session: Option<MountSession>,
    owner: UserContext,
    // Dropped last: the core's backends `block_on` this runtime, and the
    // directory must outlive the mount.
    _rt: tokio::runtime::Runtime,
    _tempdir: tempfile::TempDir,
}

impl Mounted {
    /// Mounts an empty memory tree with `config`; `None` (after printing why)
    /// when this machine cannot mount.
    fn new(config: AdapterConfig) -> Option<Self> {
        Self::new_with_tree(config, &[], &[])
    }

    /// Mounts a memory tree with `config`, with files of 5 bytes and
    /// directories created in the root before the mount, so the kernel has
    /// seen none of them; `None` (after printing why) when this machine
    /// cannot mount.
    fn new_with_tree(config: AdapterConfig, files: &[&str], dirs: &[&str]) -> Option<Self> {
        if !can_mount() {
            return None;
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let owner = UserContext::new(unsafe { libc::geteuid() }, unsafe { libc::getegid() });
        let root_attr = BackendAttr {
            kind: FileType::Directory,
            perm: 0o755,
            ..BackendAttr::default_for_file()
        };
        let root = VirtualDirectory::new(root_attr, Arc::new(MemoryChildFactory::new()));
        let core = Arc::new(VfsCore::new(
            Box::new(root),
            owner,
            ExtensionsBuilder::new(),
            Arc::new(RealClock),
            rt.handle().clone(),
        ));
        let name = std::ffi::OsStr::new;
        for file in files {
            let (attr, opened) = core
                .create(
                    owner,
                    INodeNo::ROOT,
                    name(file),
                    0o100644,
                    0o022,
                    OpenFlags::new(libc::O_RDWR),
                )
                .unwrap();
            core.write(owner, attr.ino, opened.fh, 0, b"12345").unwrap();
            core.release(owner, attr.ino, opened.fh).unwrap();
            core.forget(attr.ino, 1);
        }
        for dir in dirs {
            let attr = core
                .mkdir(owner, INodeNo::ROOT, name(dir), 0o755, 0)
                .unwrap();
            core.forget(attr.ino, 1);
        }
        let mut mounted = Self {
            core,
            mnt: std::path::PathBuf::new(),
            session: None,
            owner,
            _rt: rt,
            _tempdir: tempfile::tempdir().unwrap(),
        };
        mounted.start(config)?;
        Some(mounted)
    }

    fn start(&mut self, config: AdapterConfig) -> Option<()> {
        let mnt = self._tempdir.path().join("mnt");
        fs::create_dir(&mnt).unwrap();
        self.mnt = mnt.canonicalize().unwrap();
        match FuserAdapter::new(self.core.clone(), config).mount(&self.mnt) {
            Ok(session) => {
                self.session = Some(session);
                Some(())
            }
            Err(error) => {
                skip(&format!("mounting failed: {error}"));
                None
            }
        }
    }

    fn unmount(&mut self) {
        self.session.take().unwrap().unmount().unwrap();
        assert!(!is_mounted(&self.mnt));
    }

    fn user(&self) -> UserContext {
        self.owner
    }

    /// The filesystem core's own copy of the file `name` in the root,
    /// read without the kernel.
    fn daemon_content(&self, name: &str) -> Vec<u8> {
        let attr = self
            .core
            .lookup(self.user(), INodeNo::ROOT, std::ffi::OsStr::new(name))
            .unwrap();
        let opened = self
            .core
            .open(self.user(), attr.ino, OpenFlags::new(libc::O_RDONLY))
            .unwrap();
        let data = self
            .core
            .read(self.user(), attr.ino, opened.fh, 0, 1 << 20)
            .unwrap();
        self.core.release(self.user(), attr.ino, opened.fh).unwrap();
        // The lookup above counted one for the kernel that never saw it.
        self.core.forget(attr.ino, 1);
        data
    }

    fn kernel_lookup_count(&self, ino: INodeNo) -> u64 {
        lock_inode(self.core.store(), ino)
            .unwrap()
            .get(ino)
            .unwrap()
            .lookup_count
    }
}

#[test]
fn readdirplus_primes_the_kernel_and_balances_lookup_counts() {
    let Some(mut m) = Mounted::new_with_tree(AdapterConfig::default(), &["a", "b"], &["d"]) else {
        return;
    };
    let before_listing = m.core.lookup_count();
    let names: Vec<String> = fs::read_dir(&m.mnt)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let after_listing = m.core.lookup_count();
    assert_eq!(names.len(), 3);
    // The listing itself resolved the entries (one lookup each)...
    assert_eq!(after_listing - before_listing, 3);
    // ...so statting them needs no lookup request.
    for name in &names {
        let meta = fs::symlink_metadata(m.mnt.join(name)).unwrap();
        assert_eq!(meta.is_dir(), name == "d");
        if name != "d" {
            assert_eq!(meta.len(), 5, "{name}");
        }
    }
    assert_eq!(m.core.lookup_count(), after_listing);

    // The kernel holds exactly one reference per entry it was handed.
    for name in &names {
        let attr = m
            .core
            .lookup(m.user(), INodeNo::ROOT, std::ffi::OsStr::new(name))
            .unwrap();
        // One from the listing, one from this lookup.
        assert_eq!(m.kernel_lookup_count(attr.ino), 2, "{name}");
        m.core.forget(attr.ino, 1);
    }

    // Invalidating the entries makes the kernel drop its dentries and
    // inodes, and with them send `forget` for everything it holds. Nothing
    // may be left over (a count that stays up is a leak), and no inode may be
    // forgotten more often than it was counted (a debug build panics on
    // that).
    let inos: Vec<INodeNo> = names
        .iter()
        .map(|name| {
            let attr = m
                .core
                .lookup(m.user(), INodeNo::ROOT, std::ffi::OsStr::new(name))
                .unwrap();
            // Keep this check's own lookup out of the count.
            m.core.forget(attr.ino, 1);
            attr.ino
        })
        .collect();
    for name in &names {
        m.core
            .notify_inval_entry(INodeNo::ROOT, std::ffi::OsStr::new(name))
            .unwrap();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while inos.iter().any(|ino| m.kernel_lookup_count(*ino) != 0) {
        assert!(
            std::time::Instant::now() < deadline,
            "the kernel did not forget every entry: {:?}",
            inos.iter()
                .map(|ino| m.kernel_lookup_count(*ino))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    m.unmount();
}

#[test]
fn writeback_cache_delivers_every_acknowledged_write() {
    // The memory backend offers no backing files, so passthrough (which
    // would win over the writeback cache) is not requested.
    let config = AdapterConfig {
        writeback_cache: true,
        ..AdapterConfig::default()
    };
    // "w" exists in the core with content the kernel has never read.
    let Some(mut m) = Mounted::new_with_tree(config, &["w"], &[]) else {
        return;
    };
    let file = m.mnt.join("f");

    // A write-only open overwriting the middle of a page the kernel has not
    // cached: with a writeback cache it must read the page first, although
    // the descriptor cannot read, or it would write zeros around the bytes.
    {
        let mut handle = fs::OpenOptions::new()
            .write(true)
            .open(m.mnt.join("w"))
            .unwrap();
        handle.seek(SeekFrom::Start(1)).unwrap();
        handle.write_all(b"jj").unwrap();
    }
    assert_eq!(m.daemon_content("w"), b"1jj45");

    // Write, read back through the kernel before closing, then close: the
    // close flushes the kernel's dirty pages to the filesystem core.
    {
        let mut handle = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&file)
            .unwrap();
        handle.write_all(b"hello, world\n").unwrap();
        handle.seek(SeekFrom::Start(0)).unwrap();
        let mut content = String::new();
        handle.read_to_string(&mut content).unwrap();
        assert_eq!(content, "hello, world\n");
    }
    assert_eq!(m.daemon_content("f"), b"hello, world\n");

    // O_APPEND lands after the end the kernel and the core agree on.
    for chunk in [b"one\n", b"two\n"] {
        fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(chunk)
            .unwrap();
    }
    assert_eq!(m.daemon_content("f"), b"hello, world\none\ntwo\n");
    assert_eq!(fs::read(&file).unwrap(), b"hello, world\none\ntwo\n");

    // fsync reaches the core while the file is still open.
    let mut open = fs::OpenOptions::new().append(true).open(&file).unwrap();
    open.write_all(b"three\n").unwrap();
    open.sync_all().unwrap();
    assert_eq!(m.daemon_content("f"), b"hello, world\none\ntwo\nthree\n");

    open.write_all(b"four\n").unwrap();
    drop(open);

    // The size the kernel reports is the size the core holds.
    let meta = fs::metadata(&file).unwrap();
    assert_eq!(meta.len(), 32);
    m.unmount();
}

use core_vfs_reimpl::error::VfsResult;

/// A `VirtualDirectory` whose `lookup` of `fail` fails with `EIO` once
/// `armed` is set, though `readdir` still lists it: a clean file whose
/// `StatFile` fails in jjfsd, for example.
struct FailingLookup {
    inner: VirtualDirectory,
    fail: &'static str,
    armed: Arc<std::sync::atomic::AtomicBool>,
}

impl core_vfs_reimpl::backends::DirectoryBackend for FailingLookup {
    fn is_empty(&mut self, c: &core_vfs_reimpl::fs_context::FsContext<'_>) -> VfsResult<bool> {
        self.inner.is_empty(c)
    }

    fn lookup(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        name: &std::ffi::OsStr,
    ) -> VfsResult<core_vfs_reimpl::backends::LookupResult> {
        if self.armed.load(std::sync::atomic::Ordering::SeqCst) && name == self.fail {
            return Err(core_vfs_reimpl::error::VfsError::from_errno(libc::EIO));
        }
        self.inner.lookup(c, name)
    }

    fn find_name_by_inode(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        ino: INodeNo,
    ) -> VfsResult<std::ffi::OsString> {
        self.inner.find_name_by_inode(c, ino)
    }

    fn get_children_count(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
    ) -> VfsResult<u64> {
        self.inner.get_children_count(c)
    }

    fn add_child(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        name: &std::ffi::OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        self.inner.add_child(c, name, ino, kind)
    }

    fn remove_child(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        name: &std::ffi::OsStr,
    ) -> VfsResult<INodeNo> {
        self.inner.remove_child(c, name)
    }

    fn opendir(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        flags: OpenFlags,
    ) -> VfsResult<core_vfs_reimpl::backends::OpendirResult> {
        self.inner.opendir(c, flags)
    }

    fn readdir(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        handle: core_vfs_reimpl::types::FileHandle,
        offset: u64,
        callback: &mut core_vfs_reimpl::backends::ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.inner.readdir(c, handle, offset, callback)
    }

    fn mknod(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        name: &std::ffi::OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn core_vfs_reimpl::backends::FileBackend>> {
        self.inner.mknod(c, name, ino, kind, perm, rdev)
    }

    fn mkdir(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        name: &std::ffi::OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn core_vfs_reimpl::backends::DirectoryBackend>> {
        self.inner.mkdir(c, name, ino, perm)
    }

    fn symlink(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        name: &std::ffi::OsStr,
        ino: INodeNo,
        target: &std::ffi::OsStr,
    ) -> VfsResult<Box<dyn core_vfs_reimpl::backends::SymlinkBackend>> {
        self.inner.symlink(c, name, ino, target)
    }

    fn getattr(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
    ) -> VfsResult<BackendAttr> {
        self.inner.getattr(c)
    }

    fn setattr(
        &mut self,
        c: &core_vfs_reimpl::fs_context::FsContext<'_>,
        size: Option<u64>,
        atime: Option<std::time::SystemTime>,
        mtime: Option<std::time::SystemTime>,
        ctime: Option<std::time::SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        self.inner.setattr(c, size, atime, mtime, ctime, perm)
    }
}

/// One `getdents64` call on `fd`: the names it returned, or its errno.
fn getdents_once(fd: libc::c_int) -> Result<Vec<String>, i32> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: `buf` is writable for its length.
    let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), buf.len()) };
    if n < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error().unwrap());
    }
    let mut names = Vec::new();
    let mut at = 0;
    while at < n as usize {
        // linux_dirent64: ino (8), off (8), reclen (2), type (1), name.
        let reclen = u16::from_ne_bytes([buf[at + 16], buf[at + 17]]) as usize;
        let name = &buf[at + 19..at + reclen];
        let len = name.iter().position(|b| *b == 0).unwrap();
        names.push(String::from_utf8(name[..len].to_vec()).unwrap());
        at += reclen;
    }
    Ok(names)
}

#[test]
fn test_readdirplus_skips_an_entry_whose_lookup_fails_and_lists_the_rest() {
    // Scenario: the root holds `a` to `e`, and `c` is listed but its lookup
    // fails with `EIO` (in jjfsd, a clean file whose `StatFile` fails).
    // The first `getdents` is a READDIRPLUS at offset 0. A lookup in the
    // directory (here `stat e`, as any concurrent tool or the lister itself
    // may do) sets the kernel's FUSE_I_ADVISE_RDPLUS, so the next `getdents`
    // is a READDIRPLUS again.
    //
    // Why it used to fail: `Filesystem::readdirplus` ended the reply early at
    // `c`, and the next READDIRPLUS, which starts at `c`, handed over nothing
    // and failed with `EIO`: `d` and `e` were never listed.
    //
    // Passing means: the listing has every entry except `c` and no `getdents`
    // fails. `c` cannot be listed: a READDIRPLUS entry needs valid
    // attributes (fuser takes the node id from them), which `c` lacks. The
    // warning that names `c` and the error is not asserted: the tests have no
    // log capture.
    if !can_mount() {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let owner = UserContext::new(unsafe { libc::geteuid() }, unsafe { libc::getegid() });
    let root_attr = BackendAttr {
        kind: FileType::Directory,
        perm: 0o755,
        ..BackendAttr::default_for_file()
    };
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let root = FailingLookup {
        inner: VirtualDirectory::new(root_attr, Arc::new(MemoryChildFactory::new())),
        fail: "c",
        armed: armed.clone(),
    };
    let core = Arc::new(VfsCore::new(
        Box::new(root),
        owner,
        ExtensionsBuilder::new(),
        Arc::new(RealClock),
        rt.handle().clone(),
    ));
    for name in ["a", "b", "c", "d", "e"] {
        let attr = core
            .mknod(
                owner,
                INodeNo::ROOT,
                std::ffi::OsStr::new(name),
                0o100644,
                0o022,
                0,
            )
            .unwrap();
        core.forget(attr.ino, 1);
    }
    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut m = Mounted {
        core,
        mnt: std::path::PathBuf::new(),
        session: None,
        owner,
        _rt: rt,
        _tempdir: tempfile::tempdir().unwrap(),
    };
    if m.start(AdapterConfig::default()).is_none() {
        return;
    }

    let dir = fs::File::open(&m.mnt).unwrap();
    let fd = std::os::fd::AsRawFd::as_raw_fd(&dir);
    let mut names = getdents_once(fd).unwrap();
    // A lookup in the directory between two `getdents` calls.
    fs::symlink_metadata(m.mnt.join("e")).unwrap();
    loop {
        match getdents_once(fd) {
            Ok(batch) if batch.is_empty() => break,
            Ok(batch) => names.extend(batch),
            Err(errno) => panic!("getdents failed with errno {errno} after listing {names:?}"),
        }
    }
    names.sort();
    assert_eq!(names, [".", "..", "a", "b", "d", "e"]);
    // `c` is unreadable, and only `c`.
    assert_eq!(
        raw_errno(fs::symlink_metadata(m.mnt.join("c")).unwrap_err()),
        libc::EIO
    );
    drop(dir);
    m.unmount();
}

/// `VfsCore` that offers a local file as the backing file of every open, and
/// counts the offers.
struct Offering {
    core: Arc<VfsCore>,
    backing_path: std::path::PathBuf,
    offers: std::sync::atomic::AtomicUsize,
    /// Offers that the adapter gave back.
    unused: std::sync::atomic::AtomicUsize,
    readlinks: std::sync::atomic::AtomicUsize,
    /// Whether `backing_file` returns the file; off, it only counts the call.
    offer_file: std::sync::atomic::AtomicBool,
    reads: ReadGauge,
    /// The operation that fails with `ENOSYS`.
    fails: std::sync::Mutex<Option<&'static str>>,
    /// The operations that can fail, as they arrived.
    asked: std::sync::Mutex<Vec<&'static str>>,
}

/// Counts `read` calls and how many ran at the same time.
#[derive(Default)]
struct ReadGauge {
    /// How long each `read` takes, so that reads sent together overlap.
    delay: std::time::Duration,
    total: std::sync::atomic::AtomicUsize,
    running: std::sync::atomic::AtomicUsize,
    most_running: std::sync::atomic::AtomicUsize,
}

impl ReadGauge {
    fn during<T>(&self, read: impl FnOnce() -> T) -> T {
        use std::sync::atomic::Ordering::SeqCst;
        self.total.fetch_add(1, SeqCst);
        let running = self.running.fetch_add(1, SeqCst) + 1;
        self.most_running.fetch_max(running, SeqCst);
        std::thread::sleep(self.delay);
        let result = read();
        self.running.fetch_sub(1, SeqCst);
        result
    }
}

macro_rules! delegate {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $name(&self, $($arg: $ty),*) -> $ret { self.core.$name($($arg),*) })*
    };
}

/// The same for what [`Offering::fails`] can name.
macro_rules! delegate_unless_failing {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        $(fn $name(&self, $($arg: $ty),*) -> $ret {
            self.asked(stringify!($name))?;
            self.core.$name($($arg),*)
        })*
    };
}

impl Offering {
    fn asked(&self, op: &'static str) -> core_vfs_reimpl::error::VfsResult<()> {
        self.asked.lock().unwrap().push(op);
        if *self.fails.lock().unwrap() == Some(op) {
            return Err(core_vfs_reimpl::error::VfsError::from_errno(libc::ENOSYS));
        }
        Ok(())
    }
}

impl Filesystem for Offering {
    delegate! {
        init() -> core_vfs_reimpl::error::VfsResult<()>;
        lookup(user: UserContext, parent: INodeNo, name: &std::ffi::OsStr)
            -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::FileAttr>;
        forget(ino: INodeNo, nlookup: u64) -> ();
        getattr(user: UserContext, ino: INodeNo, fh: Option<core_vfs_reimpl::types::FileHandle>)
            -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::FileAttr>;
        statfs(user: UserContext, ino: INodeNo)
            -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::StatFs>;
        setattr(user: UserContext, ino: INodeNo, fh: Option<core_vfs_reimpl::types::FileHandle>,
            changes: core_vfs_reimpl::filesystem::SetAttrRequest)
            -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::FileAttr>;
        mknod(user: UserContext, parent: INodeNo, name: &std::ffi::OsStr, mode: u32, umask: u32,
            rdev: u32) -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::FileAttr>;
        unlink(user: UserContext, parent: INodeNo, name: &std::ffi::OsStr)
            -> core_vfs_reimpl::error::VfsResult<()>;
        rmdir(user: UserContext, parent: INodeNo, name: &std::ffi::OsStr)
            -> core_vfs_reimpl::error::VfsResult<()>;
        write(user: UserContext, ino: INodeNo, fh: core_vfs_reimpl::types::FileHandle,
            offset: u64, data: &[u8]) -> core_vfs_reimpl::error::VfsResult<u32>;
        append(user: UserContext, ino: INodeNo, fh: core_vfs_reimpl::types::FileHandle,
            offset: u64, data: &[u8]) -> core_vfs_reimpl::error::VfsResult<u32>;
        release(user: UserContext, ino: INodeNo, fh: core_vfs_reimpl::types::FileHandle)
            -> core_vfs_reimpl::error::VfsResult<()>;
        readdir(user: UserContext, ino: INodeNo, fh: core_vfs_reimpl::types::FileHandle,
            offset: u64, callback: &mut core_vfs_reimpl::backends::ReaddirCallback<'_>)
            -> core_vfs_reimpl::error::VfsResult<()>;
        releasedir(user: UserContext, ino: INodeNo, fh: core_vfs_reimpl::types::FileHandle)
            -> core_vfs_reimpl::error::VfsResult<()>;
        set_notifier(notifier: Arc<dyn core_vfs_reimpl::filesystem::InvalidationNotifier>) -> ();
        notify_inval_entry(parent: INodeNo, name: &std::ffi::OsStr)
            -> core_vfs_reimpl::error::VfsResult<()>;
        notify_inval_inode(ino: INodeNo) -> core_vfs_reimpl::error::VfsResult<()>;
        create_context(user: UserContext) -> core_vfs_reimpl::fs_context::FsContext<'_>;
    }

    delegate_unless_failing! {
        mkdir(user: UserContext, parent: INodeNo, name: &std::ffi::OsStr, mode: u32, umask: u32)
            -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::FileAttr>;
        symlink(user: UserContext, parent: INodeNo, name: &std::ffi::OsStr,
            target: &std::ffi::OsStr)
            -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::FileAttr>;
        rename(user: UserContext, parent: INodeNo, name: &std::ffi::OsStr, new_parent: INodeNo,
            new_name: &std::ffi::OsStr, flags: core_vfs_reimpl::types::RenameFlags)
            -> core_vfs_reimpl::error::VfsResult<()>;
        link(user: UserContext, ino: INodeNo, new_parent: INodeNo, new_name: &std::ffi::OsStr)
            -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::FileAttr>;
        open(user: UserContext, ino: INodeNo, flags: OpenFlags)
            -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::Opened>;
        create(user: UserContext, parent: INodeNo, name: &std::ffi::OsStr, mode: u32, umask: u32,
            flags: OpenFlags) -> core_vfs_reimpl::error::VfsResult<(
                core_vfs_reimpl::filesystem::FileAttr, core_vfs_reimpl::filesystem::Opened)>;
        flush(user: UserContext, ino: INodeNo, fh: core_vfs_reimpl::types::FileHandle)
            -> core_vfs_reimpl::error::VfsResult<()>;
        fsync(user: UserContext, ino: INodeNo, fh: core_vfs_reimpl::types::FileHandle,
            datasync: bool) -> core_vfs_reimpl::error::VfsResult<()>;
        opendir(user: UserContext, ino: INodeNo, flags: OpenFlags)
            -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::Opened>;
        fallocate(user: UserContext, ino: INodeNo, fh: core_vfs_reimpl::types::FileHandle,
            offset: u64, length: u64, mode: i32) -> core_vfs_reimpl::error::VfsResult<()>;
        fsyncdir(user: UserContext, ino: INodeNo, fh: core_vfs_reimpl::types::FileHandle,
            datasync: bool) -> core_vfs_reimpl::error::VfsResult<()>;
    }

    fn notifier(&self) -> Option<Arc<dyn core_vfs_reimpl::filesystem::InvalidationNotifier>> {
        self.core.notifier()
    }

    fn rt(&self) -> &tokio::runtime::Handle {
        self.core.rt()
    }

    fn read(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: core_vfs_reimpl::types::FileHandle,
        offset: u64,
        size: u32,
    ) -> core_vfs_reimpl::error::VfsResult<Vec<u8>> {
        self.reads
            .during(|| self.core.read(user, ino, fh, offset, size))
    }

    fn readlink(
        &self,
        user: UserContext,
        ino: INodeNo,
    ) -> core_vfs_reimpl::error::VfsResult<std::ffi::OsString> {
        self.readlinks
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.core.readlink(user, ino)
    }

    fn supports_passthrough(&self) -> bool {
        true
    }

    fn backing_file_unused(&self, _user: UserContext, _ino: INodeNo) {
        self.unused
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn backing_file(
        &self,
        _user: UserContext,
        _ino: INodeNo,
        _flags: OpenFlags,
    ) -> Option<BackingFile> {
        self.offers
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.offer_file
            .load(std::sync::atomic::Ordering::Relaxed)
            .then(|| BackingFile {
                file: fs::File::open(&self.backing_path).unwrap(),
                scope: BackingScope::Overlay,
            })
    }
}

/// Remounts `m`'s core with passthrough on, through the offering wrapper.
fn mount_offering(m: &mut Mounted) -> Option<(Arc<Offering>, MountSession, std::path::PathBuf)> {
    m.unmount();
    let backing_path = m._tempdir.path().join("backing");
    fs::write(&backing_path, b"BACKING").unwrap();
    let offering = Arc::new(Offering {
        core: m.core.clone(),
        backing_path,
        offers: Default::default(),
        unused: Default::default(),
        readlinks: Default::default(),
        offer_file: std::sync::atomic::AtomicBool::new(true),
        reads: ReadGauge::default(),
        fails: Default::default(),
        asked: Default::default(),
    });
    let mnt = m._tempdir.path().join("mnt2");
    fs::create_dir(&mnt).unwrap();
    // The default config: passthrough is on by default.
    assert!(AdapterConfig::default().passthrough);
    match FuserAdapter::new(offering.clone(), AdapterConfig::default()).mount(&mnt) {
        Ok(session) => Some((offering, session, mnt)),
        Err(error) => {
            skip(&format!("mounting failed: {error}"));
            None
        }
    }
}

fn offers(offering: &Offering) -> usize {
    offering.offers.load(std::sync::atomic::Ordering::Relaxed)
}

/// Without `CAP_SYS_ADMIN` the kernel refuses to register a backing file
/// (`EPERM`). The open must still succeed and show the daemon's bytes, and
/// passthrough must be off from then on. Where the process is privileged, the
/// registration succeeds and the open shows the backing file's bytes instead;
/// either way the state must match what was read.
#[test]
fn passthrough_falls_back_to_the_normal_path_when_the_kernel_refuses() {
    let Some(mut m) = Mounted::new_with_tree(AdapterConfig::default(), &["f"], &[]) else {
        return;
    };
    let Some((offering, session, mnt)) = mount_offering(&mut m) else {
        return;
    };
    let offered_at_mount = session.passthrough_active();
    if !offered_at_mount {
        // The kernel offers no passthrough at all: nothing to fall back from.
        eprintln!("this kernel offers no FUSE passthrough; checking only the plain path");
    }

    let first = fs::read(mnt.join("f")).unwrap();
    let after_first = session.passthrough_active();
    let second = fs::read(mnt.join("f")).unwrap();
    // The first open is never failed, whatever the kernel decided.
    if after_first {
        // Privileged: the kernel served the backing file.
        assert_eq!(first, b"BACKING");
        assert_eq!(second, b"BACKING");
    } else {
        assert_eq!(first, b"12345");
        assert_eq!(second, b"12345");
        // Writes through the fallback path reach the daemon.
        fs::write(mnt.join("f"), b"written").unwrap();
        assert_eq!(m.daemon_content("f"), b"written");
        // After the first refusal the adapter stops asking the backend.
        assert_eq!(offers(&offering), usize::from(offered_at_mount));
        // The backend holds something for an offer until it hears of this.
        let unused = offering.unused.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(unused, usize::from(offered_at_mount));
    }
    session.unmount().unwrap();
}

/// `create` takes the same hook and the same fallback as `open`: the new
/// file is created and written through the daemon when the kernel refuses.
#[test]
fn create_falls_back_to_the_normal_path_when_the_kernel_refuses() {
    let Some(mut m) = Mounted::new(AdapterConfig::default()) else {
        return;
    };
    let Some((offering, session, mnt)) = mount_offering(&mut m) else {
        return;
    };
    let offered_at_mount = session.passthrough_active();
    fs::write(mnt.join("new"), b"created").unwrap();
    // The create asked the backend for a backing file exactly once.
    assert_eq!(offers(&offering), usize::from(offered_at_mount));
    if session.passthrough_active() {
        // Privileged: the new file lives in the backing file.
        return;
    }
    assert_eq!(m.daemon_content("new"), b"created");
    session.unmount().unwrap();
}

/// Requesting passthrough makes the kernel count the mount as one level of
/// filesystem stacking: it allows only one more level on top (an overlayfs
/// over the mount is the last) and backing files not on a stacked filesystem.
/// So a backend that offers no backing files must not cause the request, even
/// with the default config that asks for passthrough.
#[test]
fn passthrough_is_not_requested_for_a_backend_that_offers_no_backing_files() {
    assert!(AdapterConfig::default().passthrough);
    let Some(mut m) = Mounted::new(AdapterConfig::default()) else {
        return;
    };
    assert!(!m.session.as_ref().unwrap().passthrough_active());
    m.unmount();
}

/// `release` must reach the passthrough state: an inode with a live normal
/// open is not offered to the backend again (the kernel would fail a mix of
/// paths), so once the handle is closed, a later open must ask again. Without
/// the adapter's `release` call, the count of normal opens never drops and
/// the backend is never asked a second time. (Needs no privilege: the hook
/// declines, so no registration is tried.)
#[test]
fn closing_a_handle_makes_the_inode_eligible_for_passthrough_again() {
    let Some(mut m) = Mounted::new_with_tree(AdapterConfig::default(), &["f"], &[]) else {
        return;
    };
    let Some((offering, session, mnt)) = mount_offering(&mut m) else {
        return;
    };
    if !session.passthrough_active() {
        eprintln!("this kernel offers no FUSE passthrough; nothing to check");
        session.unmount().unwrap();
        return;
    }
    offering
        .offer_file
        .store(false, std::sync::atomic::Ordering::Relaxed);
    // The first open takes the normal path, as the hook returns nothing.
    drop(fs::File::open(mnt.join("f")).unwrap());
    assert_eq!(offers(&offering), 1);
    // The close reaches the daemon asynchronously: reopen until the backend
    // is asked again, which it is only once the release was processed.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while offers(&offering) < 2 && std::time::Instant::now() < deadline {
        drop(fs::File::open(mnt.join("f")).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        offers(&offering) >= 2,
        "the backend was not asked again after the handle was closed"
    );
    session.unmount().unwrap();
}

/// Opens up to `wanted` handles of the directories `dirs` of the mount `mnt`;
/// a refusal (for example a low descriptor limit) ends it early.
fn open_directories(mnt: &Path, dirs: &[&str], wanted: usize) -> Vec<fs::File> {
    let mut held = Vec::with_capacity(wanted);
    for i in 0..wanted {
        match fs::File::open(mnt.join(dirs[i % dirs.len()])) {
            Ok(file) => held.push(file),
            Err(_) => break,
        }
    }
    held
}

/// Mounts, opens many directory handles, detaches the mount lazily while they
/// are open, closes them 150 ms later, and ends the session with `end`.
///
/// The closes queue as many background `RELEASEDIR` requests, and the last
/// close drops the last reference to the detached mount, so the kernel aborts
/// the connection while the session thread still drains that backlog. A read
/// that dequeues in the abort's window fails with `ECONNABORTED` instead of
/// `ENODEV`; fuser 0.18 reports it as the session's error.
fn end_session_with_many_open_directories(end: impl FnOnce(MountSession) -> Result<(), String>) {
    let dirs = ["a", "b", "c"];
    let Some(mut mounted) = Mounted::new_with_tree(AdapterConfig::default(), &[], &dirs) else {
        return;
    };
    let held = open_directories(&mounted.mnt, &dirs, 3000);
    assert!(held.len() >= 200, "opened only {} handles", held.len());
    let status = std::process::Command::new("fusermount3")
        .arg("-uz")
        .arg(&mounted.mnt)
        .status()
        .unwrap();
    assert!(status.success(), "fusermount3 -uz failed: {status}");
    let closer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(held);
    });
    let result = end(mounted.session.take().unwrap());
    closer.join().unwrap();
    assert_eq!(result, Ok(()));
}

#[test]
fn a_session_aborted_by_the_kernel_after_a_lazy_unmount_ends_cleanly() {
    end_session_with_many_open_directories(|session| session.join().map_err(|e| e.to_string()));
}

/// The same when the session is ended with [`MountSession::unmount`], which a
/// signal does, and finds the mount detached already.
#[test]
fn an_unmount_of_a_session_the_kernel_aborts_ends_cleanly() {
    end_session_with_many_open_directories(|session| session.unmount().map_err(|e| e.to_string()));
}

/// The unmount is lazy, so a process that still has a file open can write
/// after it. `unmount` must keep serving that process until it lets go: jjfsd
/// settles those writes only then, and exits after. fuser's own
/// `umount_and_join` gives up after 5 s with `EBUSY`.
#[test]
fn unmount_waits_for_an_open_file_and_its_late_write_arrives() {
    let Some(mut m) = Mounted::new_with_tree(AdapterConfig::default(), &["f"], &[]) else {
        return;
    };
    let mut held = fs::OpenOptions::new()
        .write(true)
        .open(m.mnt.join("f"))
        .unwrap();
    let session = m.session.take().unwrap();
    let (done, result) = std::sync::mpsc::channel();
    let unmounter = std::thread::spawn(move || {
        done.send(session.unmount().map_err(|e| e.to_string()))
            .unwrap();
    });
    assert_eq!(
        result.recv_timeout(std::time::Duration::from_secs(7)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "unmount returned while a file was open"
    );
    assert!(!is_mounted(&m.mnt), "the unmount is not lazy");
    held.write_all(b"late!").unwrap();
    drop(held);
    assert_eq!(
        result.recv_timeout(std::time::Duration::from_secs(30)),
        Ok(Ok(()))
    );
    unmounter.join().unwrap();
    assert_eq!(m.daemon_content("f"), b"late!");
}

/// The kernel splits a large direct read into several requests. Without
/// `FUSE_ASYNC_DIO` it sends them one after another, in order, even with free
/// workers. fuser 0.19 does not ask for the flag, so the adapter has nothing
/// to switch off; fuser asks for it by default since 0.22, and this test then
/// fails until the adapter calls `KernelConfig::remove_capabilities`.
#[test]
fn the_parts_of_a_direct_read_arrive_one_at_a_time() {
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::sync::atomic::Ordering::SeqCst;

    let Some(mut m) = Mounted::new(AdapterConfig::default()) else {
        return;
    };
    let content: Vec<u8> = (0..8 << 20).map(|i: u32| (i >> 12) as u8).collect();
    fs::write(m.mnt.join("big"), &content).unwrap();
    m.unmount();

    let gauged = Arc::new(Offering {
        core: m.core.clone(),
        backing_path: Default::default(),
        offers: Default::default(),
        unused: Default::default(),
        readlinks: Default::default(),
        offer_file: Default::default(),
        reads: ReadGauge {
            delay: std::time::Duration::from_millis(50),
            ..ReadGauge::default()
        },
        fails: Default::default(),
        asked: Default::default(),
    });
    let config = AdapterConfig {
        n_threads: 4,
        ..AdapterConfig::default()
    };
    let mnt = m._tempdir.path().join("mnt2");
    fs::create_dir(&mnt).unwrap();
    let session = FuserAdapter::new(gauged.clone(), config)
        .mount(&mnt)
        .unwrap();
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(mnt.join("big"))
        .unwrap();
    let mut read = vec![0; content.len()];
    file.read_exact(&mut read).unwrap();
    drop(file);
    session.unmount().unwrap();
    assert!(read == content, "the direct read returned other bytes");
    let total = gauged.reads.total.load(SeqCst);
    assert!(
        total > 1,
        "the kernel did not split the read: {total} request"
    );
    assert_eq!(gauged.reads.most_running.load(SeqCst), 1);
}

/// Everything below changes behind the kernel's back and without an
/// invalidation, so what the mount shows is what the kernel has cached. Without
/// these caches jjfsd is correct, only slow, so nothing else would notice.
#[test]
fn the_kernel_caches_pages_attributes_and_absent_names() {
    let config = AdapterConfig {
        // So that a slow machine does not end it before the second look.
        negative_ttl: std::time::Duration::from_secs(3600),
        ..AdapterConfig::default()
    };
    let Some(mut m) = Mounted::new_with_tree(config, &["read", "seen"], &[]) else {
        return;
    };
    let name = std::ffi::OsStr::new;
    // Not `fs::read`, which asks for the size, and gets new attributes: a read
    // makes the access time uncertain. New attributes drop the pages.
    let read = || {
        let mut bytes = [0; 5];
        let mut file = fs::File::open(m.mnt.join("read")).unwrap();
        file.read_exact(&mut bytes).unwrap();
        bytes
    };
    let size = || fs::metadata(m.mnt.join("seen")).unwrap().len();
    assert_eq!((&read(), size()), (b"12345", 5));
    let absent = fs::metadata(m.mnt.join("new")).unwrap_err();
    assert_eq!(absent.kind(), ErrorKind::NotFound);

    let (core, user) = (m.core.clone(), m.user());
    let flags = OpenFlags::new(libc::O_RDWR);
    for (file, content) in [("read", "54321"), ("seen", "longer")] {
        let ino = core.lookup(user, INodeNo::ROOT, name(file)).unwrap().ino;
        let fh = core.open(user, ino, flags).unwrap().fh;
        core.write(user, ino, fh, 0, content.as_bytes()).unwrap();
        core.release(user, ino, fh).unwrap();
        core.forget(ino, 1);
    }
    let (attr, opened) = core
        .create(user, INodeNo::ROOT, name("new"), 0o100644, 0o022, flags)
        .unwrap();
    core.release(user, attr.ino, opened.fh).unwrap();
    core.forget(attr.ino, 1);

    assert_eq!(&read(), b"12345", "pages");
    assert_eq!(size(), 5, "attributes");
    assert!(!m.mnt.join("new").exists(), "absent names");
    m.unmount();
}

#[test]
fn the_kernel_caches_the_target_of_a_symlink() {
    let Some(mut m) = Mounted::new(AdapterConfig::default()) else {
        return;
    };
    let name = std::ffi::OsStr::new;
    let link = m
        .core
        .symlink(m.user(), INodeNo::ROOT, name("link"), name("target"))
        .unwrap();
    m.core.forget(link.ino, 1);
    let Some((offering, session, mnt)) = mount_offering(&mut m) else {
        return;
    };
    for _ in 0..3 {
        assert_eq!(
            fs::read_link(mnt.join("link")).unwrap(),
            Path::new("target")
        );
    }
    let asked = offering
        .readlinks
        .load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(asked, 1);
    session.unmount().unwrap();
}

/// The kernel's own limit of 12 or 16 starves the reads ahead of a build.
#[test]
fn the_kernel_gets_the_configured_background_limit() {
    let Some(mut m) = Mounted::new(AdapterConfig::default()) else {
        return;
    };
    let connection = libc::minor(fs::metadata(&m.mnt).unwrap().dev());
    let path = format!("/sys/fs/fuse/connections/{connection}/max_background");
    assert_eq!(fs::read_to_string(path).unwrap().trim(), "64");
    m.unmount();
}

/// A file system below may answer `ENOSYS`, say the disk of the state
/// directory. The kernel would remember it for the whole mount and not send the
/// operation again: an `fsync` would then succeed for everybody.
#[test]
fn an_enosys_fails_one_request_and_the_next_one_arrives() {
    let Some(mut m) = Mounted::new(AdapterConfig::default()) else {
        return;
    };
    fs::write(m.mnt.join("f"), b"text").unwrap();
    let Some((offering, session, mnt)) = mount_offering(&mut m) else {
        return;
    };
    let path = |name: &str| mnt.join(name);
    let file = fs::OpenOptions::new().write(true).open(path("f")).unwrap();
    let directory = fs::File::open(&mnt).unwrap();
    let run = |op: &str| match op {
        "fsync" => file.sync_all(),
        "fsyncdir" => directory.sync_all(),
        "open" => fs::File::open(path("f")).map(drop),
        "opendir" => fs::File::open(&mnt).map(drop),
        "create" => fs::File::create_new(path("new")).map(drop),
        "mkdir" => fs::create_dir(path("directory")),
        "symlink" => std::os::unix::fs::symlink("f", path("symlink")),
        "link" => fs::hard_link(path("f"), path("linked")),
        // A `close` has no result here, but the next one shows whether it
        // arrives.
        "flush" => file.try_clone().map(drop),
        _ => unreachable!(),
    };
    let mut wrong = Vec::new();
    for (op, expected) in [
        ("fsync", Some(libc::EIO)),
        ("fsyncdir", Some(libc::EIO)),
        ("flush", None),
        ("open", Some(libc::EIO)),
        ("opendir", Some(libc::EIO)),
        ("create", Some(libc::EOPNOTSUPP)),
        ("mkdir", Some(libc::EOPNOTSUPP)),
        ("symlink", Some(libc::EOPNOTSUPP)),
        ("link", Some(libc::EOPNOTSUPP)),
    ] {
        *offering.fails.lock().unwrap() = Some(op);
        let failed = run(op).err().map(raw_errno);
        *offering.fails.lock().unwrap() = None;
        offering.asked.lock().unwrap().clear();
        let again = run(op).map_err(raw_errno);
        let arrived = offering.asked.lock().unwrap().contains(&op);
        // The tree has no hard links, and says so with another errno.
        let expected_again = if op == "link" {
            Err(libc::EPERM)
        } else {
            Ok(())
        };
        if (failed, again, arrived) != (expected, expected_again, true) {
            wrong.push(format!(
                "{op}: {failed:?}, then {again:?}, arrived: {arrived}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    drop((file, directory));
    session.unmount().unwrap();
}
