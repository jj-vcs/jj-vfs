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

//! The bridge from `fuser` to [`Filesystem`] (README, "FuserAdapter").
//! Owner: package A3. The only module of core_vfs_reimpl that depends on
//! `fuser`.
//!
//! * Builds a [`UserContext`] from each `fuser::Request`, calls the filesystem,
//!   and turns a `VfsError` into its errno, logging unexpected ones.
//! * Replies with the entry, attribute and negative-entry timeouts of
//!   [`AdapterConfig`]: 1 hour, 1 hour and 1 s. The long timeouts are safe only
//!   because nothing changes a node behind the kernel's back except jjfsd's
//!   checkout, which invalidates every entry and inode it changes.
//! * Asks for `FUSE_CACHE_SYMLINKS`, so the kernel answers repeated `readlink`
//!   itself, and not for `FUSE_AUTO_INVAL_DATA` (see `init`). A symlink's
//!   target never changes in place: checkout replaces a changed symlink with a
//!   new inode and invalidates its entry.
//! * Asks the kernel for parallel directory operations, a deeper background
//!   queue and `readdirplus` (see [`AdapterConfig`]). `readdirplus` hands the
//!   kernel an inode per entry, so each entry counts one lookup like `lookup`
//!   does and a refused one is taken back before the reply. The writeback cache
//!   is off by default: acknowledged writes would sit in kernel memory and be
//!   dropped if the daemon crashed.
//! * Mounts with `default_permissions` and without `allow_other` (C-D).
//! * Implements [`InvalidationNotifier`] over `fuser::Notifier` and installs it
//!   with `Filesystem::set_notifier` once the session runs.
//! * For the demo it never invalidates inside a FUSE callback: the README's
//!   `notify_inval_inode` after mutating operations needs
//!   `enable_readdir_caching`, which is off (`opendir` returns `can_cache =
//!   false`). Invalidations come only from jjfsd's checkout, off FUSE threads.
//! * Serves requests on [`AdapterConfig::n_threads`] threads, 1 for the demo.
//!   Contract note: provisional; with one store-wide lock, more threads would
//!   only queue on it.
//!
//! [`Filesystem`]: crate::filesystem::Filesystem
//! [`UserContext`]: crate::user_context::UserContext
//! [`InvalidationNotifier`]: crate::filesystem::InvalidationNotifier

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use fuser::BsdFileFlags;
use fuser::Errno;
use fuser::FopenFlags;
use fuser::Generation;
use fuser::InitFlags;
use fuser::KernelConfig;
use fuser::LockOwner;
use fuser::MountOption;
use fuser::ReplyAttr;
use fuser::ReplyCreate;
use fuser::ReplyData;
use fuser::ReplyDirectory;
use fuser::ReplyDirectoryPlus;
use fuser::ReplyEmpty;
use fuser::ReplyEntry;
use fuser::ReplyOpen;
use fuser::ReplyStatfs;
use fuser::ReplyWrite;
use fuser::Request;
use fuser::SessionACL;
use fuser::TimeOrNow;
use fuser::WriteFlags;

use crate::clock::Clock;
use crate::error::VfsError;
use crate::error::VfsResult;
use crate::filesystem::FileAttr;
use crate::filesystem::Filesystem;
use crate::filesystem::InvalidationNotifier;
use crate::filesystem::Opened;
use crate::filesystem::SetAttrRequest;
use crate::types::FileHandle;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::types::OpenFlags;
use crate::types::RenameFlags;
use crate::user_context::UserContext;

/// Kernel cache timeouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdapterConfig {
    pub entry_ttl: Duration,
    pub attr_ttl: Duration,
    pub negative_ttl: Duration,
    /// FUSE request threads.
    pub n_threads: usize,
    /// Let the kernel run `lookup` and `readdir` on one directory at the same
    /// time (`FUSE_PARALLEL_DIROPS`). Safe: every operation takes the
    /// store-wide lock, so the core already serializes what it must.
    pub parallel_dirops: bool,
    /// Pending background requests (readahead, asynchronous writes) the
    /// kernel allows before it blocks the caller; its congestion threshold
    /// is set to three quarters of it. The kernel default of 16 starves a
    /// parallel build's I/O.
    pub max_background: u16,
    /// Answer `readdir` with entries and attributes (`FUSE_DO_READDIRPLUS`,
    /// in its adaptive form), which saves the `lookup` the kernel would send
    /// for each entry of a listing that is then stat'ed.
    pub readdirplus: bool,
    /// Let the kernel acknowledge `write` from its page cache and send the
    /// data later (`FUSE_WRITEBACK_CACHE`). **Unsafe for jjfsd: for tests and
    /// experiments only.** OFF by default, and it must stay off in production,
    /// for these reasons:
    ///
    /// * An acknowledged write exists only in kernel memory until it is written
    ///   back. If the daemon crashes, the connection aborts and the kernel
    ///   drops those dirty pages, while without this option the bytes are
    ///   already in the daemon's own storage when `write` returns.
    /// * Besides `close` and `fsync`, background writeback and memory pressure
    ///   flush too, at times the daemon does not control. There is no reliable
    ///   way to drain the pages of files that stay open: on the kernels tried
    ///   (7.x), `syncfs` returned before the writes reached the daemon, so a
    ///   snapshot of the daemon's files can miss acknowledged writes. Other
    ///   kernel versions may differ; do not rely on it.
    /// * The kernel then trusts its own size, `mtime` and `ctime` of a file, so
    ///   `inval_inode` after a checkout does not refresh the size.
    /// * Dirty pages from before a checkout are written back by the kernel
    ///   (`fuse_launder_folio`) during the checkout's invalidation: whole pages
    ///   land on top of the new tree's content, under a new generation, and
    ///   corrupt it.
    ///
    /// It also lets the kernel read through write-only descriptors, handle
    /// `O_APPEND` itself from its cached size, and set `mtime` and `ctime`
    /// with `setattr`, all of which the adapter handles.
    pub writeback_cache: bool,
}

impl Default for AdapterConfig {
    /// 1 hour for entries and attributes, 1 s for negative entries. Without
    /// a long timeout the kernel looks up and stats every node again each
    /// time it expires, one call per node. Negative entries keep 1 s:
    /// checkout invalidates the names it adds, and a short timeout bounds
    /// any case it might miss.
    fn default() -> Self {
        Self {
            entry_ttl: Duration::from_secs(60 * 60),
            attr_ttl: Duration::from_secs(60 * 60),
            negative_ttl: Duration::from_secs(1),
            n_threads: 1,
            parallel_dirops: true,
            max_background: 64,
            readdirplus: true,
            writeback_cache: false,
        }
    }
}

/// Serves a [`Filesystem`] to the kernel.
pub struct FuserAdapter {
    fs: Arc<dyn Filesystem>,
    config: AdapterConfig,
}

/// A running mount. Dropping it unmounts.
pub struct MountSession {
    session: fuser::BackgroundSession,
}

impl MountSession {
    /// Waits until the filesystem is unmounted from outside (for example
    /// with `fusermount -u`). Mirrors `fuser::BackgroundSession::join`.
    pub fn join(self) -> VfsResult<()> {
        Ok(self.session.join()?)
    }

    /// Unmounts and waits for the request threads to finish. Mirrors
    /// `fuser::BackgroundSession::umount_and_join`.
    pub fn unmount(self) -> VfsResult<()> {
        Ok(self.session.umount_and_join()?)
    }
}

impl FuserAdapter {
    pub fn new(fs: Arc<dyn Filesystem>, config: AdapterConfig) -> Self {
        Self { fs, config }
    }

    /// Mounts on `mountpoint` and serves requests on background threads.
    pub fn mount(self, mountpoint: &Path) -> VfsResult<MountSession> {
        let mut options = fuser::Config::default();
        options.mount_options = vec![
            MountOption::FSName("jjfsd".to_owned()),
            MountOption::DefaultPermissions,
        ];
        // Only the user who mounts may use the mount (no `allow_other`).
        options.acl = SessionACL::Owner;
        options.n_threads = Some(self.config.n_threads.max(1));
        let fs = Arc::clone(&self.fs);
        let session = fuser::spawn_mount(self, mountpoint, &options)?;
        fs.set_notifier(Arc::new(FuserNotifier(session.notifier())));
        Ok(MountSession { session })
    }

    fn reply_entry(&self, reply: ReplyEntry, result: VfsResult<FileAttr>, op: &str) {
        match result {
            Ok(attr) => reply.entry_with_ttls(
                &self.config.attr_ttl,
                &self.config.entry_ttl,
                &to_fuser_attr(&attr),
                Generation(0),
            ),
            Err(error) => reply.error(errno(op, &error)),
        }
    }

    fn reply_empty(&self, reply: ReplyEmpty, result: VfsResult<()>, op: &str) {
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno(op, &error)),
        }
    }

    fn reply_attr(&self, reply: ReplyAttr, result: VfsResult<FileAttr>, op: &str) {
        match result {
            Ok(attr) => reply.attr(&self.config.attr_ttl, &to_fuser_attr(&attr)),
            Err(error) => reply.error(errno(op, &error)),
        }
    }
}

/// [`InvalidationNotifier`] over the session's `fuser::Notifier`.
struct FuserNotifier(fuser::Notifier);

impl InvalidationNotifier for FuserNotifier {
    fn inval_entry(&self, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        Ok(self.0.inval_entry(fuser_ino(parent), name)?)
    }

    fn inval_inode(&self, ino: INodeNo, offset: i64, len: i64) -> VfsResult<()> {
        Ok(self.0.inval_inode(fuser_ino(ino), offset, len)?)
    }
}

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

fn user(req: &Request) -> UserContext {
    UserContext::with_pid(req.uid(), req.gid(), req.pid())
}

fn ino(ino: fuser::INodeNo) -> INodeNo {
    INodeNo::new(ino.0)
}

fn fuser_ino(ino: INodeNo) -> fuser::INodeNo {
    fuser::INodeNo(ino.as_u64())
}

fn fh(fh: fuser::FileHandle) -> FileHandle {
    FileHandle::new(fh.0)
}

fn fuser_fh(fh: FileHandle) -> fuser::FileHandle {
    fuser::FileHandle(fh.as_u64())
}

fn fuser_kind(kind: FileType) -> fuser::FileType {
    match kind {
        FileType::NamedPipe => fuser::FileType::NamedPipe,
        FileType::CharDevice => fuser::FileType::CharDevice,
        FileType::BlockDevice => fuser::FileType::BlockDevice,
        FileType::Directory => fuser::FileType::Directory,
        FileType::RegularFile => fuser::FileType::RegularFile,
        FileType::Symlink => fuser::FileType::Symlink,
        FileType::Socket => fuser::FileType::Socket,
    }
}

fn to_fuser_attr(attr: &FileAttr) -> fuser::FileAttr {
    fuser::FileAttr {
        ino: fuser_ino(attr.ino),
        size: attr.size,
        blocks: attr.blocks,
        atime: attr.atime,
        mtime: attr.mtime,
        ctime: attr.ctime,
        crtime: attr.ctime,
        kind: fuser_kind(attr.kind),
        perm: attr.perm,
        nlink: attr.nlink,
        uid: attr.uid,
        gid: attr.gid,
        rdev: attr.rdev,
        blksize: attr.blksize,
        flags: 0,
    }
}

/// The flags of an open reply. A file the kernel may cache keeps its page
/// cache across opens; jjfsd invalidates it when a checkout changes the
/// file. Directories never get `FOPEN_CACHE_DIR` (see `Filesystem::opendir`).
fn fopen_flags(opened: &Opened) -> FopenFlags {
    if opened.can_cache {
        FopenFlags::FOPEN_KEEP_CACHE
    } else {
        FopenFlags::empty()
    }
}

/// The one timeout `readdirplus` gives an entry together with its attributes
/// (fuser's `add` takes a single one). `lookup` gives them separate ones, and
/// the kernel keeps the name for the entry timeout, so the shorter of the two
/// keeps an entry from outliving its configured timeout.
pub(crate) fn readdirplus_ttl(config: &AdapterConfig) -> Duration {
    config.entry_ttl.min(config.attr_ttl)
}

/// Resolves a `setattr` time; "now" is the filesystem's injected clock
/// (`FsContext::clock`), so tests with a fixed clock see fixed times.
fn resolve_time(time: Option<TimeOrNow>, clock: &dyn Clock) -> Option<SystemTime> {
    time.map(|time| match time {
        TimeOrNow::SpecificTime(time) => time,
        TimeOrNow::Now => clock.now(),
    })
}

/// The errno for `error`, logging the ones that point at a bug or an outage
/// rather than at an ordinary failed call.
fn errno(op: &str, error: &VfsError) -> Errno {
    let errno = error.errno();
    let expected = matches!(
        errno,
        libc::ENOENT
            | libc::EEXIST
            | libc::ENOTDIR
            | libc::EISDIR
            | libc::ENOTEMPTY
            | libc::EINVAL
            | libc::EPERM
            | libc::EACCES
            | libc::ELOOP
            | libc::ENOSYS
            | libc::EOPNOTSUPP
    );
    if expected {
        tracing::debug!(op, errno, error = %error, "FUSE request failed");
    } else {
        tracing::warn!(op, errno, error = %error, "FUSE request failed unexpectedly");
    }
    Errno::from_i32(errno)
}

impl FuserAdapter {
    /// Requests the throughput options of [`AdapterConfig`]. A kernel that
    /// refuses one only costs speed, never correctness, so each refusal is
    /// logged and skipped.
    fn configure_kernel(&self, config: &mut KernelConfig) {
        let wanted = [
            (self.config.parallel_dirops, InitFlags::FUSE_PARALLEL_DIROPS),
            (self.config.readdirplus, InitFlags::FUSE_DO_READDIRPLUS),
            // Without the adaptive form the kernel would ask for entries
            // and attributes on every listing, even of directories nobody
            // stats.
            (self.config.readdirplus, InitFlags::FUSE_READDIRPLUS_AUTO),
            (self.config.writeback_cache, InitFlags::FUSE_WRITEBACK_CACHE),
        ];
        for (enabled, flag) in wanted {
            if enabled && let Err(unsupported) = config.add_capabilities(flag) {
                tracing::warn!("the kernel refuses {unsupported:?}; continuing without it");
            }
        }
        let max_background = self.config.max_background.max(1);
        // Both setters only reject values below 1 or above a kernel limit
        // they report; the nearest accepted value is good enough.
        let _ = config.set_max_background(max_background);
        let _ = config.set_congestion_threshold((max_background / 4 * 3).max(1));
    }
}

impl fuser::Filesystem for FuserAdapter {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // Not FUSE_AUTO_INVAL_DATA: the kernel's own mtime after a write
        // never matches the one jjfsd reports, so it would drop a written
        // file's pages at the first getattr. Checkout invalidates instead.
        if let Err(unsupported) = config.add_capabilities(InitFlags::FUSE_CACHE_SYMLINKS) {
            tracing::warn!("the kernel refuses {unsupported:?}; every readlink will reach jjfsd");
        }
        self.configure_kernel(config);
        Ok(self.fs.init()?)
    }

    fn lookup(&self, req: &Request, parent: fuser::INodeNo, name: &OsStr, reply: ReplyEntry) {
        match self.fs.lookup(user(req), ino(parent), name) {
            Ok(attr) => self.reply_entry(reply, Ok(attr), "lookup"),
            // A negative entry with a timeout: node id 0 (see the FUSE
            // protocol); the kernel caches the absence for `negative_ttl`.
            Err(error) if error.errno() == libc::ENOENT && !self.config.negative_ttl.is_zero() => {
                let mut attr = to_fuser_attr(&FileAttr {
                    ino: INodeNo::new(0),
                    size: 0,
                    blocks: 0,
                    atime: SystemTime::UNIX_EPOCH,
                    mtime: SystemTime::UNIX_EPOCH,
                    ctime: SystemTime::UNIX_EPOCH,
                    kind: FileType::RegularFile,
                    perm: 0,
                    nlink: 0,
                    uid: 0,
                    gid: 0,
                    rdev: 0,
                    blksize: 4096,
                });
                attr.ino = fuser::INodeNo(0);
                reply.entry_with_ttls(
                    &Duration::ZERO,
                    &self.config.negative_ttl,
                    &attr,
                    Generation(0),
                );
            }
            Err(error) => reply.error(errno("lookup", &error)),
        }
    }

    // fuser's default `batch_forget` calls this once per node.
    fn forget(&self, _req: &Request, ino_: fuser::INodeNo, nlookup: u64) {
        self.fs.forget(ino(ino_), nlookup);
    }

    fn getattr(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: Option<fuser::FileHandle>,
        reply: ReplyAttr,
    ) {
        let result = self.fs.getattr(user(req), ino(ino_), fh_.map(fh));
        self.reply_attr(reply, result, "getattr");
    }

    fn setattr(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        fh_: Option<fuser::FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let context = self.fs.create_context(user(req));
        let clock = context.clock;
        let changes = SetAttrRequest {
            // Masked to 12 bits, so the cast is lossless.
            perm: mode.map(|mode| (mode & 0o7777) as u16),
            uid,
            gid,
            size,
            atime: resolve_time(atime, clock),
            mtime: resolve_time(mtime, clock),
            ctime,
        };
        let result = self.fs.setattr(user(req), ino(ino_), fh_.map(fh), changes);
        self.reply_attr(reply, result, "setattr");
    }

    fn readlink(&self, req: &Request, ino_: fuser::INodeNo, reply: ReplyData) {
        match self.fs.readlink(user(req), ino(ino_)) {
            Ok(target) => reply.data(target.as_bytes()),
            Err(error) => reply.error(errno("readlink", &error)),
        }
    }

    fn mknod(
        &self,
        req: &Request,
        parent: fuser::INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        reply: ReplyEntry,
    ) {
        let result = self
            .fs
            .mknod(user(req), ino(parent), name, mode, umask, rdev);
        self.reply_entry(reply, result, "mknod");
    }

    fn mkdir(
        &self,
        req: &Request,
        parent: fuser::INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let result = self.fs.mkdir(user(req), ino(parent), name, mode, umask);
        self.reply_entry(reply, result, "mkdir");
    }

    fn unlink(&self, req: &Request, parent: fuser::INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let result = self.fs.unlink(user(req), ino(parent), name);
        self.reply_empty(reply, result, "unlink");
    }

    fn rmdir(&self, req: &Request, parent: fuser::INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let result = self.fs.rmdir(user(req), ino(parent), name);
        self.reply_empty(reply, result, "rmdir");
    }

    fn symlink(
        &self,
        req: &Request,
        parent: fuser::INodeNo,
        link_name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let result = self
            .fs
            .symlink(user(req), ino(parent), link_name, target.as_os_str());
        self.reply_entry(reply, result, "symlink");
    }

    fn rename(
        &self,
        req: &Request,
        parent: fuser::INodeNo,
        name: &OsStr,
        newparent: fuser::INodeNo,
        newname: &OsStr,
        flags: fuser::RenameFlags,
        reply: ReplyEmpty,
    ) {
        let result = self.fs.rename(
            user(req),
            ino(parent),
            name,
            ino(newparent),
            newname,
            RenameFlags::new(flags.bits()),
        );
        self.reply_empty(reply, result, "rename");
    }

    fn link(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        newparent: fuser::INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let result = self.fs.link(user(req), ino(ino_), ino(newparent), newname);
        self.reply_entry(reply, result, "link");
    }

    fn open(&self, req: &Request, ino_: fuser::INodeNo, flags: fuser::OpenFlags, reply: ReplyOpen) {
        match self.fs.open(user(req), ino(ino_), OpenFlags::new(flags.0)) {
            Ok(opened) => reply.opened(fuser_fh(opened.fh), fopen_flags(&opened)),
            Err(error) => reply.error(errno("open", &error)),
        }
    }

    fn read(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        offset: u64,
        size: u32,
        _flags: fuser::OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.fs.read(user(req), ino(ino_), fh(fh_), offset, size) {
            Ok(data) => reply.data(&data),
            Err(error) => reply.error(errno("read", &error)),
        }
    }

    fn write(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        flags: fuser::OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        // `flags` are the descriptor's current flags, so an `O_APPEND` set
        // later with `fcntl` counts too.
        let result = if flags.0 & libc::O_APPEND != 0 {
            self.fs.append(user(req), ino(ino_), fh(fh_), offset, data)
        } else {
            self.fs.write(user(req), ino(ino_), fh(fh_), offset, data)
        };
        match result {
            Ok(written) => reply.written(written),
            Err(error) => reply.error(errno("write", &error)),
        }
    }

    fn flush(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        let result = self.fs.flush(user(req), ino(ino_), fh(fh_));
        self.reply_empty(reply, result, "flush");
    }

    fn release(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        _flags: fuser::OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let result = self.fs.release(user(req), ino(ino_), fh(fh_));
        self.reply_empty(reply, result, "release");
    }

    fn fsync(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        let result = self.fs.fsync(user(req), ino(ino_), fh(fh_), datasync);
        self.reply_empty(reply, result, "fsync");
    }

    fn opendir(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        flags: fuser::OpenFlags,
        reply: ReplyOpen,
    ) {
        match self
            .fs
            .opendir(user(req), ino(ino_), OpenFlags::new(flags.0))
        {
            // Never `FOPEN_CACHE_DIR` for the demo (see `Filesystem::opendir`).
            Ok(opened) => reply.opened(fuser_fh(opened.fh), FopenFlags::empty()),
            Err(error) => reply.error(errno("opendir", &error)),
        }
    }

    fn readdir(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let result = self.fs.readdir(
            user(req),
            ino(ino_),
            fh(fh_),
            offset,
            &mut |child, next_offset, kind, name| {
                reply.add(fuser_ino(child), next_offset, fuser_kind(kind), name)
            },
        );
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno("readdir", &error)),
        }
    }

    fn readdirplus(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        // The filesystem counts one kernel lookup for each entry it passes
        // to the callback that is accepted (`false`), and takes it back for
        // a refused one. An error reply would discard accepted entries, so
        // `Filesystem::readdirplus` returns `Ok` once it handed any over.
        let result = self.fs.readdirplus(
            user(req),
            ino(ino_),
            fh(fh_),
            offset,
            &mut |attr, next_offset, name| {
                reply.add(
                    fuser_ino(attr.ino),
                    next_offset,
                    name,
                    &readdirplus_ttl(&self.config),
                    &to_fuser_attr(attr),
                    Generation(0),
                )
            },
        );
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(errno("readdirplus", &error)),
        }
    }

    fn releasedir(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        _flags: fuser::OpenFlags,
        reply: ReplyEmpty,
    ) {
        let result = self.fs.releasedir(user(req), ino(ino_), fh(fh_));
        self.reply_empty(reply, result, "releasedir");
    }

    fn fsyncdir(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        let result = self.fs.fsyncdir(user(req), ino(ino_), fh(fh_), datasync);
        self.reply_empty(reply, result, "fsyncdir");
    }

    fn statfs(&self, req: &Request, ino_: fuser::INodeNo, reply: ReplyStatfs) {
        match self.fs.statfs(user(req), ino(ino_)) {
            Ok(statfs) => reply.statfs(
                statfs.blocks,
                statfs.bfree,
                statfs.bavail,
                statfs.files,
                statfs.ffree,
                statfs.bsize,
                statfs.namelen,
                statfs.frsize,
            ),
            Err(error) => reply.error(errno("statfs", &error)),
        }
    }

    fn create(
        &self,
        req: &Request,
        parent: fuser::INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        match self.fs.create(
            user(req),
            ino(parent),
            name,
            mode,
            umask,
            OpenFlags::new(flags),
        ) {
            Ok((attr, opened)) => reply.created(
                &self.config.entry_ttl,
                &to_fuser_attr(&attr),
                Generation(0),
                fuser_fh(opened.fh),
                fopen_flags(&opened),
            ),
            Err(error) => reply.error(errno("create", &error)),
        }
    }

    fn fallocate(
        &self,
        req: &Request,
        ino_: fuser::INodeNo,
        fh_: fuser::FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: ReplyEmpty,
    ) {
        let result = self
            .fs
            .fallocate(user(req), ino(ino_), fh(fh_), offset, length, mode);
        self.reply_empty(reply, result, "fallocate");
    }
}
