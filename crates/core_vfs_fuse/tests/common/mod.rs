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

//! What the mount tests share: a place to mount, and a flat file system whose
//! answers a test can hold, fail or drop.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::Read as _;
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::error::VfsError;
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
use core_vfs_fuse::CacheTtls;
use core_vfs_fuse::CreateReply;
use core_vfs_fuse::DataReply;
use core_vfs_fuse::DirectoryPlusReply;
use core_vfs_fuse::DirectoryReply;
use core_vfs_fuse::EmptyReply;
use core_vfs_fuse::EntryReply;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::OpenReply;
use core_vfs_fuse::Operations;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::Statfs;
use core_vfs_fuse::StatfsReply;

/// Every wait of a test ends after this.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// Returns false (after printing why) when the test must be skipped.
pub fn can_mount() -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let missing = if !Path::new("/dev/fuse").exists() {
        "/dev/fuse does not exist"
    } else if !std::env::split_paths(&path).any(|dir| dir.join("fusermount3").exists()) {
        "fusermount3 is not on PATH"
    } else {
        return true;
    };
    assert!(
        std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"),
        "JJ_VFS_REQUIRE_E2E=1 but the FUSE mount test cannot run: {missing}"
    );
    eprintln!("skipping the FUSE mount test: {missing} (set JJ_VFS_REQUIRE_E2E=1 to fail instead)");
    false
}

/// The line of `/proc/self/mountinfo` for `path`, if it is a mount point.
pub fn mount_entry(path: &Path) -> Option<String> {
    // Not a string: any mount of the machine may have a path that is not UTF-8.
    String::from_utf8_lossy(&fs::read("/proc/self/mountinfo").unwrap())
        .lines()
        .find(|line| line.split(' ').nth(4) == path.to_str())
        .map(str::to_owned)
}

/// Runs `fusermount3`, and fails the test if it has not ended after
/// [`PATIENCE`] (killed then, so that it does not outlive the test).
pub fn fusermount(flags: &str, mountpoint: &Path) {
    let mut helper = Command::new("fusermount3")
        .arg(flags)
        .arg(mountpoint)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + PATIENCE;
    let status = loop {
        if let Some(status) = helper.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = helper.kill();
            let _ = helper.wait();
            panic!("fusermount3 {flags} has not ended after {PATIENCE:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(status.success(), "fusermount3 {flags} failed: {status}");
}

/// Aborts the connection of a mount, as a dying kernel side would.
pub fn abort_connection(mountpoint: &Path) {
    abort(fs::metadata(mountpoint).unwrap().dev());
}

/// The same for the mount with the device number `device`.
pub fn abort(device: u64) {
    let connection = libc::minor(device);
    fs::write(format!("/sys/fs/fuse/connections/{connection}/abort"), "1").unwrap();
}

/// A setting of the connection of a mount, such as `max_background`.
pub fn connection_setting(mountpoint: &Path, name: &str) -> u32 {
    let connection = libc::minor(fs::metadata(mountpoint).unwrap().dev());
    let path = format!("/sys/fs/fuse/connections/{connection}/{name}");
    fs::read_to_string(path).unwrap().trim().parse().unwrap()
}

/// Reads without the page cache, which would let readers of one page share a
/// request, and send a failed readahead again.
pub fn read_direct(path: &Path) -> io::Result<Vec<u8>> {
    let mut content = Vec::new();
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)?
        .read_to_end(&mut content)?;
    Ok(content)
}

/// An empty directory to mount on.
pub struct MountPoint {
    pub path: PathBuf,
    pub owner: (u32, u32),
    _dir: tempfile::TempDir,
}

impl MountPoint {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap().join("mnt");
        fs::create_dir(&path).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        Self {
            path,
            owner: (metadata.uid(), metadata.gid()),
            _dir: dir,
        }
    }
}

pub fn config(workers: usize) -> SessionConfig {
    SessionConfig::new("hello", NonZeroUsize::new(workers).unwrap())
}

/// Timeouts so long that only an invalidation makes the kernel ask again.
pub const LONG: CacheTtls = CacheTtls {
    entry: Duration::from_secs(3600),
    attr: Duration::from_secs(3600),
    negative: Duration::from_secs(3600),
};

#[derive(Default)]
pub struct State {
    pub files: BTreeMap<OsString, InodeId>,
    /// These are directories. Each shows every file.
    pub directories: Vec<InodeId>,
    pub size: u64,
    /// Entries sent to the kernel, for each inode.
    pub given: HashMap<InodeId, u64>,
    /// References that came back, for each inode.
    pub returned: HashMap<InodeId, u64>,
    pub calls: HashMap<&'static str, usize>,
    /// The `getattr` calls for each inode.
    pub getattrs: HashMap<InodeId, usize>,
    /// Entries `readdirplus` offered that did not fit.
    pub refused: Vec<InodeId>,
    /// Replies to reads of a file whose name starts with `held`.
    pub held_reads: Vec<DataReply>,
    /// Replies to lookups of a name that starts with `late`.
    pub held_lookups: Vec<(EntryReply, InodeId)>,
    /// What every `setattr` asked for. Nothing is changed.
    pub changes: Vec<AttrChanges>,
    /// `statfs` waits while this is set, and so does its worker.
    pub busy: bool,
    pub destroyed: bool,
    pub panics_at_the_end: bool,
}

/// A root directory with files of one size.
pub struct FlatFs {
    owner: (u32, u32),
    state: Mutex<State>,
    changed: Condvar,
    /// Whether the kernel may cache what it gets.
    can_cache: bool,
    pub invalidator: Invalidator,
}

impl FlatFs {
    pub fn new(owner: (u32, u32), names: impl IntoIterator<Item = String>) -> Self {
        let mut state = State {
            size: 5,
            ..State::default()
        };
        for name in names {
            add_file(&mut state, OsStr::new(&name));
        }
        Self {
            owner,
            state: Mutex::new(state),
            changed: Condvar::new(),
            can_cache: true,
            invalidator: Invalidator::new(),
        }
    }

    pub fn uncached(mut self) -> Self {
        self.can_cache = false;
        self
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state());
        self.changed.notify_all();
    }

    /// Waits until `reached`, and fails the test after [`PATIENCE`].
    pub fn wait(&self, what: &str, reached: impl Fn(&State) -> bool) -> MutexGuard<'_, State> {
        let (state, timeout) = self
            .changed
            .wait_timeout_while(self.state(), PATIENCE, |state| !reached(state))
            .unwrap();
        assert!(!timeout.timed_out(), "waited in vain for {what}");
        state
    }

    pub fn calls(&self, op: &str) -> usize {
        self.state().calls.get(op).copied().unwrap_or(0)
    }

    /// The `getattr` calls for `ino`. Tests count those of their own file,
    /// since other processes may stat the mount root at any time.
    pub fn getattrs(&self, ino: InodeId) -> usize {
        self.state().getattrs.get(&ino).copied().unwrap_or(0)
    }

    pub fn mount(self: &Arc<Self>, at: &MountPoint, config: &SessionConfig) -> Session {
        Session::mount(self.clone(), &at.path, config, &self.invalidator).unwrap()
    }

    pub fn entry_of(&self, ino: InodeId) -> EntryResult {
        self.entry(&self.state(), ino)
    }

    fn call(&self, op: &'static str) -> MutexGuard<'_, State> {
        let mut state = self.state();
        *state.calls.entry(op).or_default() += 1;
        self.changed.notify_all();
        state
    }

    fn attr(&self, state: &State, ino: InodeId) -> FileAttr {
        let directory = ino == InodeId::ROOT || state.directories.contains(&ino);
        FileAttr {
            ino,
            size: if directory { 0 } else { state.size },
            kind: if directory {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: if directory { 0o755 } else { 0o644 },
            nlink: 1,
            uid: self.owner.0,
            gid: self.owner.1,
            blksize: 4096,
            ..FileAttr::zero()
        }
    }

    fn entry(&self, state: &State, ino: InodeId) -> EntryResult {
        EntryResult {
            attr: self.attr(state, ino),
            can_cache_attr: self.can_cache,
            can_cache_name: self.can_cache,
        }
    }
}

fn add_file(state: &mut State, name: &OsStr) -> InodeId {
    let ino = InodeId::new(state.files.len() as u64 + 2);
    *state.files.entry(name.to_owned()).or_insert(ino)
}

/// A process that uses a mount, until it is dropped.
pub struct User(Child);

impl User {
    /// Has its working directory at `path`.
    pub fn inside(path: &Path) -> Self {
        Self::start(Command::new("sleep").current_dir(path), "cwd", path)
    }

    /// Has the file `path` open.
    pub fn of(path: &Path) -> Self {
        let file = fs::File::open(path).unwrap();
        Self::start(Command::new("sleep").stdin(file), "fd/0", path)
    }

    fn start(command: &mut Command, link: &str, path: &Path) -> Self {
        let child = command.arg("60").spawn().unwrap();
        let link = format!("/proc/{}/{link}", child.id());
        eventually("the process", || {
            fs::read_link(&link).is_ok_and(|target| target == path)
        });
        Self(child)
    }
}

impl Drop for User {
    fn drop(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

pub fn eio() -> VfsError {
    VfsError::from_errno(libc::EIO)
}

/// Waits for `condition` where nothing can signal it.
pub fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
        assert!(Instant::now() < deadline, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Operations for FlatFs {
    fn destroy(&self) {
        self.update(|state| state.destroyed = true);
        let panics = self.state().panics_at_the_end;
        assert!(!panics, "expected by the test");
    }

    fn forgotten(&self, ino: InodeId, references: u64) {
        self.update(|state| *state.returned.entry(ino).or_default() += references);
    }

    fn lookup(&self, _caller: &OpContext, _parent: InodeId, name: &OsStr, reply: EntryReply) {
        let mut state = self.call("lookup");
        let Some(&ino) = state.files.get(name) else {
            return reply.not_found(self.can_cache);
        };
        if name.to_string_lossy().starts_with("dropped") {
            return drop(reply);
        }
        *state.given.entry(ino).or_default() += 1;
        if name.to_string_lossy().starts_with("late") {
            state.held_lookups.push((reply, ino));
            return;
        }
        reply.entry(&self.entry(&state, ino));
    }

    fn getattr(
        &self,
        _caller: &OpContext,
        ino: InodeId,
        _fh: Option<FileHandle>,
        reply: AttrReply,
    ) {
        let mut state = self.call("getattr");
        *state.getattrs.entry(ino).or_default() += 1;
        reply.attr(&AttrResult {
            attr: self.attr(&state, ino),
            can_cache: self.can_cache,
        });
    }

    fn setattr(
        &self,
        _caller: &OpContext,
        ino: InodeId,
        _fh: Option<FileHandle>,
        changes: AttrChanges,
        reply: AttrReply,
    ) {
        let mut state = self.call("setattr");
        state.changes.push(changes);
        reply.attr(&AttrResult {
            attr: self.attr(&state, ino),
            can_cache: false,
        });
    }

    /// Makes a file, records its entry for invalidation, and tries to wait for
    /// that, which must fail: the kernel holds the directory until the reply.
    fn mkdir(
        &self,
        _caller: &OpContext,
        parent: InodeId,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: EntryReply,
    ) {
        let _state = self.call("mkdir");
        self.invalidator.entry(parent, name);
        match self.invalidator.flush(PATIENCE) {
            Err(error) => reply.error(&error),
            Ok(()) => reply.error(&eio()),
        }
    }

    /// Fails for a name that starts with `refused`, after making the file.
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
        let mut state = self.call("create");
        let ino = add_file(&mut state, name);
        if name.to_string_lossy().starts_with("refused") {
            return reply.error(&VfsError::from_errno(libc::EBUSY));
        }
        *state.given.entry(ino).or_default() += 1;
        reply.created(
            &self.entry(&state, ino),
            FileHandle::new(ino.as_u64()),
            false,
        );
    }

    fn open(&self, _caller: &OpContext, ino: InodeId, _flags: OpenFlags, reply: OpenReply) {
        let _state = self.call("open");
        reply.opened(FileHandle::new(ino.as_u64()), false);
    }

    fn read(
        &self,
        _caller: &OpContext,
        ino: InodeId,
        _fh: FileHandle,
        _offset: u64,
        _size: u32,
        reply: DataReply,
    ) {
        let mut state = self.call("read");
        let held = state
            .files
            .iter()
            .any(|(name, file)| *file == ino && name.to_string_lossy().starts_with("held"));
        if held {
            state.held_reads.push(reply);
        } else {
            reply.data(b"hello");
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

    fn release(&self, _caller: &OpContext, _ino: InodeId, _fh: FileHandle, reply: EmptyReply) {
        reply.ok();
    }

    fn opendir(&self, _caller: &OpContext, _ino: InodeId, _flags: OpenFlags, reply: OpenReply) {
        reply.opened(FileHandle::new(1), false);
    }

    fn readdir(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        offset: u64,
        mut reply: DirectoryReply,
    ) {
        let state = self.call("readdir");
        for (index, (name, ino)) in (1..).zip(&state.files).skip(offset as usize) {
            if reply.add(*ino, index, FileType::RegularFile, name) {
                break;
            }
        }
        reply.ok();
    }

    fn serves_readdirplus(&self) -> bool {
        true
    }

    /// The first call fails after adding entries if there is a file `failing`.
    fn readdirplus(
        &self,
        _caller: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        offset: u64,
        mut reply: DirectoryPlusReply,
    ) {
        let mut state = self.call("readdirplus");
        let fail =
            state.calls["readdirplus"] == 1 && state.files.contains_key(OsStr::new("failing"));
        let mut given = Vec::new();
        let mut refused = None;
        for (index, (name, ino)) in (1..).zip(&state.files).skip(offset as usize) {
            if reply.add(&self.entry(&state, *ino), index, name) {
                refused = Some(*ino);
                break;
            }
            // The kernel takes no reference to these.
            if name != "." && name != ".." {
                given.push(*ino);
            }
        }
        if fail {
            assert!(!given.is_empty());
            return reply.error(&eio());
        }
        for ino in given {
            *state.given.entry(ino).or_default() += 1;
        }
        state.refused.extend(refused);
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

    fn releasedir(&self, _caller: &OpContext, _ino: InodeId, _fh: FileHandle, reply: EmptyReply) {
        reply.ok();
    }

    fn statfs(&self, _caller: &OpContext, _ino: InodeId, reply: StatfsReply) {
        drop(self.call("statfs"));
        drop(self.wait("the end of being busy", |state| !state.busy));
        reply.statfs(&Statfs::default());
    }
}
