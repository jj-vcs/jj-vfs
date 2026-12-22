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

//! The bridge from the FUSE transport to [`Filesystem`] (README,
//! "FuserAdapter"). Owner: package A3.
//!
//! * [`core_vfs_fuse`] mounts, converts requests, sends replies and counts the
//!   kernel's references. This module implements its [`Operations`] over this
//!   dispatcher and holds what is specific to it: the cache timeouts and kernel
//!   options, and passthrough.
//! * This dispatcher counts lookups in its store as well. Each count is one the
//!   transport was handed, and goes back with [`Operations::forgotten`]; one
//!   that never reached the transport is taken back here.
//! * Replies with the entry, attribute and negative-entry timeouts of
//!   [`AdapterConfig`]: 1 hour, 1 hour and 1 s. The long timeouts are safe only
//!   because nothing changes a node behind the kernel's back except jjfsd's
//!   checkout, which invalidates every entry and inode it changes.
//! * Asks for `FUSE_CACHE_SYMLINKS`, so the kernel answers repeated `readlink`
//!   itself, and not for `FUSE_AUTO_INVAL_DATA`: the kernel's own mtime after a
//!   write never matches the one jjfsd reports, so it would drop a written
//!   file's pages at the first getattr. A symlink's target never changes in
//!   place: checkout replaces a changed symlink with a new inode and
//!   invalidates its entry.
//! * Asks the kernel for parallel directory operations, a deeper background
//!   queue and `readdirplus` (see [`AdapterConfig`]). The writeback cache is
//!   off by default: acknowledged writes would sit in kernel memory and be
//!   dropped if the daemon crashed.
//! * Passthrough is on by default (`AdapterConfig::passthrough`) and applies
//!   only to opens and creates whose backend offers a backing file (overlay
//!   files only; see `passthrough`): those bypass the daemon's write path. A
//!   registration the kernel refuses with `EPERM` turns it off for the session
//!   and the open is served normally. It wins over the writeback cache. A
//!   passthrough reply carries no `FOPEN_KEEP_CACHE` (the kernel rejects it),
//!   and the last passthrough `release` of an inode invalidates its cached
//!   attributes, as `mmap` writes through the backing file change them unseen.
//! * Implements [`InvalidationNotifier`] over the session's [`KernelCache`] and
//!   installs it with `Filesystem::set_notifier` once the session runs.
//! * For the demo it never invalidates inside a FUSE callback: the README's
//!   `notify_inval_inode` after mutating operations needs
//!   `enable_readdir_caching`, which is off (`opendir` returns `can_cache =
//!   false`). Invalidations come only from jjfsd's checkout, off FUSE threads.
//! * Serves requests on [`AdapterConfig::n_threads`] threads, 1 by default.
//!   Contract note: provisional; with one store-wide lock, more threads gain
//!   only while a read waits on a fetch outside the lock (see `locking`).
//!
//! [`Filesystem`]: crate::filesystem::Filesystem
//! [`UserContext`]: crate::user_context::UserContext
//! [`InvalidationNotifier`]: crate::filesystem::InvalidationNotifier

use std::ffi::OsStr;
use std::io;
use std::num::NonZeroU16;
use std::num::NonZeroUsize;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types as core;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs_fuse::AttrChanges;
use core_vfs_fuse::AttrReply;
use core_vfs_fuse::Backing;
use core_vfs_fuse::CacheTtls;
use core_vfs_fuse::CreateReply;
use core_vfs_fuse::DataReply;
use core_vfs_fuse::DirectoryPlusReply;
use core_vfs_fuse::DirectoryReply;
use core_vfs_fuse::EmptyReply;
use core_vfs_fuse::EntryReply;
use core_vfs_fuse::Granted;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::KernelCache;
use core_vfs_fuse::KernelOptions;
use core_vfs_fuse::OpenReply;
use core_vfs_fuse::Operations;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::Statfs;
use core_vfs_fuse::StatfsReply;
use core_vfs_fuse::WriteReply;

use crate::error::VfsError;
use crate::error::VfsResult;
use crate::filesystem::FileAttr;
use crate::filesystem::Filesystem;
use crate::filesystem::InvalidationNotifier;
use crate::filesystem::SetAttrRequest;
use crate::passthrough::OpenSink;
use crate::passthrough::Passthrough;
use crate::types::FileHandle;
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
    /// Use FUSE passthrough, so the kernel reads and writes the local
    /// backing files that [`Filesystem::backing_file`] offers directly,
    /// without a round trip to the daemon. ON by default: it only applies to
    /// opens and creates of files a backend offers (overlay files), and when
    /// the kernel offers no passthrough or refuses a registration (it needs
    /// `CAP_SYS_ADMIN`), the open is served through the daemon and the
    /// session carries on. The one open it fails is a backend offering a
    /// different file for an inode already open through passthrough (`EBUSY`;
    /// see `passthrough`). It bypasses the daemon's
    /// write path, which is why the backend decides what may use it (see
    /// [`crate::filesystem::BackingFile`]); the default hook offers nothing.
    /// Set it to `false` to rule it out. Even when on, it is requested from
    /// the kernel only if the backend returns `true` from
    /// [`Filesystem::supports_passthrough`], because the request makes the
    /// kernel count the mount as one level of filesystem stacking: backing
    /// files must then not be on a stacked filesystem such as overlayfs
    /// themselves (`ELOOP`), though the mount can still be the lower layer of
    /// one. Incompatible with
    /// `writeback_cache`: if both are set, passthrough wins and the writeback
    /// cache stays off, because writes through passthrough land in the backing
    /// filesystem and survive a daemon crash, while writeback pages do not.
    pub passthrough: bool,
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
            passthrough: true,
        }
    }
}

impl AdapterConfig {
    pub(crate) fn ttls(&self) -> CacheTtls {
        CacheTtls {
            entry: self.entry_ttl,
            attr: self.attr_ttl,
            negative: self.negative_ttl,
        }
    }

    fn session_config(&self, supports_passthrough: bool) -> SessionConfig {
        let workers = NonZeroUsize::new(self.n_threads).unwrap_or(NonZeroUsize::MIN);
        SessionConfig {
            cache: self.ttls(),
            kernel: KernelOptions {
                parallel_dirops: self.parallel_dirops,
                readdirplus: self.readdirplus,
                cache_symlinks: true,
                writeback_cache: self.writeback_cache,
                passthrough: self.passthrough && supports_passthrough,
                abort_error: false,
                max_background: NonZeroU16::new(self.max_background).or(Some(NonZeroU16::MIN)),
            },
            ..SessionConfig::new("jjfsd", workers)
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
    session: Session,
    passthrough_active: Arc<AtomicBool>,
}

impl MountSession {
    /// Whether passthrough is currently on: requested, granted by the kernel
    /// and not yet switched off by a refused backing file.
    pub fn passthrough_active(&self) -> bool {
        self.passthrough_active.load(Ordering::Relaxed)
    }

    /// Waits until the filesystem is unmounted from outside (see
    /// [`core_vfs_fuse::Session::join`]).
    pub fn join(self) -> VfsResult<()> {
        Ok(self.session.join()?)
    }

    /// Unmounts, and waits for every process that still uses the mount and for
    /// the request threads (see [`core_vfs_fuse::Session::unmount`]).
    pub fn unmount(self) -> VfsResult<()> {
        Ok(self.session.unmount()?)
    }
}

impl FuserAdapter {
    pub fn new(fs: Arc<dyn Filesystem>, config: AdapterConfig) -> Self {
        Self { fs, config }
    }

    /// Mounts on `mountpoint` and serves requests on background threads.
    pub fn mount(self, mountpoint: &Path) -> VfsResult<MountSession> {
        let config = self.config.session_config(self.fs.supports_passthrough());
        let passthrough_active = Arc::new(AtomicBool::new(false));
        let invalidator = Invalidator::new();
        let operations = Arc::new(FilesystemOperations {
            fs: Arc::clone(&self.fs),
            passthrough: Passthrough::new(Arc::clone(&passthrough_active)),
            invalidator: invalidator.clone(),
        });
        let session = Session::mount(operations, mountpoint, &config, &invalidator)?;
        self.fs
            .set_notifier(Arc::new(KernelNotifier(session.kernel_cache())));
        Ok(MountSession {
            session,
            passthrough_active,
        })
    }
}

/// [`InvalidationNotifier`] over the session's [`KernelCache`].
struct KernelNotifier(KernelCache);

impl InvalidationNotifier for KernelNotifier {
    fn inval_entry(&self, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        self.0.invalidate_entry(inode_id(parent), name)
    }

    fn inval_inode(&self, ino: INodeNo, offset: i64, len: i64) -> VfsResult<()> {
        self.0.invalidate_inode(inode_id(ino), offset, len)
    }
}

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

fn ino(ino: core::InodeId) -> INodeNo {
    INodeNo::new(ino.as_u64())
}

fn inode_id(ino: INodeNo) -> core::InodeId {
    core::InodeId::new(ino.as_u64())
}

fn fh(fh: core::FileHandle) -> FileHandle {
    FileHandle::new(fh.as_u64())
}

fn core_fh(fh: FileHandle) -> core::FileHandle {
    core::FileHandle::new(fh.as_u64())
}

fn core_attr(attr: &FileAttr) -> core::FileAttr {
    core::FileAttr {
        ino: inode_id(attr.ino),
        size: attr.size,
        blocks: attr.blocks,
        atime: attr.atime,
        mtime: attr.mtime,
        ctime: attr.ctime,
        crtime: attr.ctime,
        kind: attr.kind,
        perm: attr.perm,
        nlink: attr.nlink,
        uid: attr.uid,
        gid: attr.gid,
        rdev: attr.rdev,
        blksize: attr.blksize,
        flags: 0,
    }
}

/// Every entry may be cached: what changes one behind the kernel's back also
/// invalidates it (see the module docs).
fn entry(attr: &FileAttr) -> EntryResult {
    EntryResult {
        attr: core_attr(attr),
        can_cache_attr: true,
        can_cache_name: true,
    }
}

fn reply_entry(reply: EntryReply, result: VfsResult<FileAttr>) {
    match result {
        Ok(attr) => reply.entry(&entry(&attr)),
        Err(error) => reply.error(&error),
    }
}

fn reply_empty(reply: EmptyReply, result: VfsResult<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(error) => reply.error(&error),
    }
}

fn reply_attr(reply: AttrReply, result: VfsResult<FileAttr>) {
    match result {
        Ok(attr) => reply.attr(&AttrResult {
            attr: core_attr(&attr),
            can_cache: true,
        }),
        Err(error) => reply.error(&error),
    }
}

/// [`Operations`] over a [`Filesystem`]. Every call answers before it returns.
struct FilesystemOperations {
    fs: Arc<dyn Filesystem>,
    passthrough: Passthrough<Backing>,
    invalidator: Invalidator,
}

impl FilesystemOperations {
    /// The backend's backing file for an open of `ino`, asked for only when
    /// the open may use one (see `Passthrough::wants_offer`).
    fn offer_backing_file(
        &self,
        user: UserContext,
        ino: INodeNo,
        flags: OpenFlags,
    ) -> Option<crate::filesystem::BackingFile> {
        if self.passthrough.wants_offer(ino) {
            self.fs.backing_file(user, ino, flags)
        } else {
            None
        }
    }

    /// Releases the backend's handle of an open that was failed after the
    /// backend opened it: the kernel never learns of that handle, so it will
    /// never send a `release` for it.
    fn release_refused(&self, user: UserContext, ino: INodeNo, handle: FileHandle) {
        if let Err(error) = self.fs.release(user, ino, handle) {
            tracing::warn!(ino = %ino, %error, "releasing the handle of a refused open failed");
        }
    }
}

/// An `open` reply that can carry a passthrough backing file.
struct OpenAnswer {
    reply: OpenReply,
    fh: FileHandle,
    can_cache: bool,
}

impl OpenSink for OpenAnswer {
    type Backing = Backing;

    fn open_backing(&self, file: &std::fs::File) -> io::Result<Backing> {
        self.reply.open_backing(file)
    }

    fn reply(self, backing: Option<&Backing>, keep_cache: bool) {
        match backing {
            Some(backing) => self.reply.opened_through(core_fh(self.fh), backing),
            None => self
                .reply
                .opened(core_fh(self.fh), self.can_cache && keep_cache),
        }
    }

    fn refuse(self, errno: i32) {
        self.reply.error(&VfsError::from_errno(errno));
    }
}

/// A `create` reply that can carry a passthrough backing file.
struct CreateAnswer {
    reply: CreateReply,
    entry: EntryResult,
    fh: FileHandle,
    can_cache: bool,
}

impl OpenSink for CreateAnswer {
    type Backing = Backing;

    fn open_backing(&self, file: &std::fs::File) -> io::Result<Backing> {
        self.reply.open_backing(file)
    }

    fn reply(self, backing: Option<&Backing>, keep_cache: bool) {
        let fh = core_fh(self.fh);
        match backing {
            Some(backing) => self.reply.created_through(&self.entry, fh, backing),
            None => self
                .reply
                .created(&self.entry, fh, self.can_cache && keep_cache),
        }
    }

    fn refuse(self, errno: i32) {
        self.reply.error(&VfsError::from_errno(errno));
    }
}

impl Operations for FilesystemOperations {
    fn init(&self, granted: Granted) -> VfsResult<()> {
        self.passthrough.set_active(granted.passthrough);
        self.fs.init()
    }

    fn forgotten(&self, node: core::InodeId, references: u64) {
        self.fs.forget(ino(node), references);
    }

    fn lookup(&self, caller: &OpContext, parent: core::InodeId, name: &OsStr, reply: EntryReply) {
        match self.fs.lookup(caller.user, ino(parent), name) {
            Err(error) if error.errno() == libc::ENOENT => reply.not_found(true),
            result => reply_entry(reply, result),
        }
    }

    fn getattr(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: Option<core::FileHandle>,
        reply: AttrReply,
    ) {
        let result = self.fs.getattr(caller.user, ino(node), handle.map(fh));
        reply_attr(reply, result);
    }

    fn setattr(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: Option<core::FileHandle>,
        changes: AttrChanges,
        reply: AttrReply,
    ) {
        // "Now" is the filesystem's injected clock, so tests with a fixed
        // clock see fixed times.
        let clock = self.fs.create_context(caller.user).clock;
        let changes = SetAttrRequest {
            perm: changes.perm,
            uid: changes.uid,
            gid: changes.gid,
            size: changes.size,
            atime: changes.atime.map(|time| time.resolve(clock.now())),
            mtime: changes.mtime.map(|time| time.resolve(clock.now())),
            ctime: changes.ctime,
        };
        let handle = handle.map(fh);
        reply_attr(
            reply,
            self.fs.setattr(caller.user, ino(node), handle, changes),
        );
    }

    fn readlink(&self, caller: &OpContext, node: core::InodeId, reply: DataReply) {
        match self.fs.readlink(caller.user, ino(node)) {
            Ok(target) => reply.data(target.as_bytes()),
            Err(error) => reply.error(&error),
        }
    }

    fn mknod(
        &self,
        caller: &OpContext,
        parent: core::InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        reply: EntryReply,
    ) {
        let result = self
            .fs
            .mknod(caller.user, ino(parent), name, mode, umask, rdev);
        reply_entry(reply, result);
    }

    fn mkdir(
        &self,
        caller: &OpContext,
        parent: core::InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: EntryReply,
    ) {
        let result = self.fs.mkdir(caller.user, ino(parent), name, mode, umask);
        reply_entry(reply, result);
    }

    fn symlink(
        &self,
        caller: &OpContext,
        parent: core::InodeId,
        name: &OsStr,
        target: &OsStr,
        reply: EntryReply,
    ) {
        let result = self.fs.symlink(caller.user, ino(parent), name, target);
        reply_entry(reply, result);
    }

    fn unlink(&self, caller: &OpContext, parent: core::InodeId, name: &OsStr, reply: EmptyReply) {
        reply_empty(reply, self.fs.unlink(caller.user, ino(parent), name));
    }

    fn rmdir(&self, caller: &OpContext, parent: core::InodeId, name: &OsStr, reply: EmptyReply) {
        reply_empty(reply, self.fs.rmdir(caller.user, ino(parent), name));
    }

    fn rename(
        &self,
        caller: &OpContext,
        parent: core::InodeId,
        name: &OsStr,
        new_parent: core::InodeId,
        new_name: &OsStr,
        flags: core::RenameFlags,
        reply: EmptyReply,
    ) {
        let result = self.fs.rename(
            caller.user,
            ino(parent),
            name,
            ino(new_parent),
            new_name,
            RenameFlags::new(flags.bits()),
        );
        reply_empty(reply, result);
    }

    fn link(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        new_parent: core::InodeId,
        new_name: &OsStr,
        reply: EntryReply,
    ) {
        let result = self
            .fs
            .link(caller.user, ino(node), ino(new_parent), new_name);
        reply_entry(reply, result);
    }

    fn open(&self, caller: &OpContext, node: core::InodeId, flags: OpenFlags, reply: OpenReply) {
        let (user, node) = (caller.user, ino(node));
        match self.fs.open(user, node, flags) {
            Ok(opened) => {
                // The backend's `release` still runs for this handle.
                let offer = self.offer_backing_file(user, node, flags);
                let sink = OpenAnswer {
                    reply,
                    fh: opened.fh,
                    can_cache: opened.can_cache,
                };
                let refused =
                    self.passthrough
                        .open_with(sink, node, opened.fh, flags, offer, || {
                            self.fs.backing_file_unused(user, node);
                        });
                if refused.is_err() {
                    self.release_refused(user, node, opened.fh);
                }
            }
            Err(error) => reply.error(&error),
        }
    }

    fn create(
        &self,
        caller: &OpContext,
        parent: core::InodeId,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: OpenFlags,
        reply: CreateReply,
    ) {
        let user = caller.user;
        match self.fs.create(user, ino(parent), name, mode, umask, flags) {
            Ok((attr, opened)) => {
                // Files a build creates are overlay files too: the same
                // hook and rules as `open`.
                let offer = self.offer_backing_file(user, attr.ino, flags);
                let sink = CreateAnswer {
                    reply,
                    entry: entry(&attr),
                    fh: opened.fh,
                    can_cache: opened.can_cache,
                };
                let refused =
                    self.passthrough
                        .open_with(sink, attr.ino, opened.fh, flags, offer, || {
                            self.fs.backing_file_unused(user, attr.ino);
                        });
                if refused.is_err() {
                    // The kernel got an error, not the entry the create
                    // counted.
                    self.release_refused(user, attr.ino, opened.fh);
                    self.fs.forget(attr.ino, 1);
                }
            }
            Err(error) => reply.error(&error),
        }
    }

    fn read(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        offset: u64,
        size: u32,
        reply: DataReply,
    ) {
        match self
            .fs
            .read(caller.user, ino(node), fh(handle), offset, size)
        {
            Ok(data) => reply.data(&data),
            Err(error) => reply.error(&error),
        }
    }

    fn write(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        offset: u64,
        data: &[u8],
        flags: OpenFlags,
        reply: WriteReply,
    ) {
        let (user, node, handle) = (caller.user, ino(node), fh(handle));
        let result = if flags.contains(libc::O_APPEND) {
            self.fs.append(user, node, handle, offset, data)
        } else {
            self.fs.write(user, node, handle, offset, data)
        };
        match result {
            Ok(written) => reply.written(written),
            Err(error) => reply.error(&error),
        }
    }

    fn fallocate(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: EmptyReply,
    ) {
        let result = self
            .fs
            .fallocate(caller.user, ino(node), fh(handle), offset, length, mode);
        reply_empty(reply, result);
    }

    fn flush(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        reply: EmptyReply,
    ) {
        reply_empty(reply, self.fs.flush(caller.user, ino(node), fh(handle)));
    }

    fn fsync(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        datasync: bool,
        reply: EmptyReply,
    ) {
        let result = self.fs.fsync(caller.user, ino(node), fh(handle), datasync);
        reply_empty(reply, result);
    }

    fn release(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        reply: EmptyReply,
    ) {
        // The kernel registration first, then the backend's release (see
        // `Passthrough::release_then`).
        let (result, released) = self.passthrough.release_then(fh(handle), || {
            self.fs.release(caller.user, ino(node), fh(handle))
        });
        if let Some(node) = released {
            // The kernel never saw writes through the backing file change the
            // size and times.
            self.invalidator.attributes(inode_id(node));
        }
        reply_empty(reply, result);
    }

    fn opendir(&self, caller: &OpContext, node: core::InodeId, flags: OpenFlags, reply: OpenReply) {
        match self.fs.opendir(caller.user, ino(node), flags) {
            // Never cached for the demo (see `Filesystem::opendir`).
            Ok(opened) => reply.opened(core_fh(opened.fh), false),
            Err(error) => reply.error(&error),
        }
    }

    fn readdir(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        offset: u64,
        mut reply: DirectoryReply,
    ) {
        let result = self.fs.readdir(
            caller.user,
            ino(node),
            fh(handle),
            offset,
            &mut |child, next_offset, kind, name| {
                reply.add(inode_id(child), next_offset, kind, name)
            },
        );
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(&error),
        }
    }

    fn readdirplus(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        offset: u64,
        mut reply: DirectoryPlusReply,
    ) {
        // The filesystem counts one lookup for each entry it passes to the
        // callback that is accepted (`false`), and takes it back for a refused
        // one. An error reply would discard accepted entries, so
        // `Filesystem::readdirplus` returns `Ok` once it handed any over.
        let result = self.fs.readdirplus(
            caller.user,
            ino(node),
            fh(handle),
            offset,
            &mut |attr, next_offset, name| reply.add(&entry(attr), next_offset, name),
        );
        match result {
            Ok(()) => reply.ok(),
            Err(error) => reply.error(&error),
        }
    }

    fn releasedir(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        reply: EmptyReply,
    ) {
        reply_empty(
            reply,
            self.fs.releasedir(caller.user, ino(node), fh(handle)),
        );
    }

    fn fsyncdir(
        &self,
        caller: &OpContext,
        node: core::InodeId,
        handle: core::FileHandle,
        datasync: bool,
        reply: EmptyReply,
    ) {
        let result = self
            .fs
            .fsyncdir(caller.user, ino(node), fh(handle), datasync);
        reply_empty(reply, result);
    }

    fn statfs(&self, caller: &OpContext, node: core::InodeId, reply: StatfsReply) {
        match self.fs.statfs(caller.user, ino(node)) {
            Ok(statfs) => reply.statfs(&Statfs {
                blocks: statfs.blocks,
                bfree: statfs.bfree,
                bavail: statfs.bavail,
                files: statfs.files,
                ffree: statfs.ffree,
                bsize: statfs.bsize,
                namelen: statfs.namelen,
                frsize: statfs.frsize,
            }),
            Err(error) => reply.error(&error),
        }
    }
}
