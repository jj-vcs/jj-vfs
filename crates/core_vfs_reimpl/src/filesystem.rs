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

//! The transport-independent filesystem trait (README, "Filesystem").
//!
//! [`Filesystem`] is what `FuserAdapter` calls and what `vfs_core`
//! implements. It uses no `fuser` request or reply types, so the whole
//! dispatch can be unit tested without a mount. Status: contract; change it
//! only through Bogdan. Package A3 implements it in `vfs_core`.
//!
//! # Threading rules
//!
//! * FUSE callbacks run on fuser's threads, never on a tokio runtime thread, so
//!   every method here may call [`FsContext::block_on`].
//! * Handlers of the jjfsd `Control` stream run on tokio. They must move to
//!   `tokio::task::spawn_blocking` before they call into this trait or touch
//!   inodes.
//! * No lock is held across a call that may wait on jj-daemon's command flow
//!   (the `Control` stream, or anything that waits for a `SnapshotResult`).
//!   jj-daemon's `VfsObjects` never takes its workspace lock, so jjfsd may call
//!   it while jj-daemon waits on jjfsd. See `locking` for what that means for
//!   the store lock.
//!
//! # Differences from the README list
//!
//! * Added: `forget` (no-op for now), `create` (mknod followed by open),
//!   `flush` (no-op for now), `fsync` (routed to the file's backend), and
//!   `set_notifier`.
//! * `link` fails with `EPERM` unless the new parent's backend accepts the name
//!   (`DirectoryBackend::link_child`): jj trees have no hard links, so a
//!   product allows them only where no tree sees them (jjfsd: between ignored
//!   files).
//! * `open` takes no `ReplyOpen`. A backend offers a backing file for FUSE
//!   passthrough through [`Filesystem::backing_file`] instead, and the adapter
//!   registers it (see [`BackingFile`] for the contract).

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::sync::Arc;
use std::time::SystemTime;

use crate::backends::ReaddirCallback;
use crate::error::VfsError;
use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::types::FileHandle;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::types::OpenFlags;
use crate::types::RenameFlags;
use crate::user_context::UserContext;

/// Attributes as the kernel sees them: the backend's [`BackendAttr`] plus
/// the inode layer's `ino`, `nlink`, `uid` and `gid`.
///
/// [`BackendAttr`]: crate::types::BackendAttr
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileAttr {
    pub ino: INodeNo,
    pub size: u64,
    /// Number of 512-byte blocks.
    pub blocks: u64,
    pub atime: SystemTime,
    pub mtime: SystemTime,
    pub ctime: SystemTime,
    pub kind: FileType,
    pub perm: u16,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
}

/// Why a backend may let the kernel read and write a file directly
/// (FUSE passthrough). The kernel then bypasses the daemon for that handle, so
/// the daemon never sees the I/O: no new generation, no copy away from a
/// snapshot's pin, no dirty notification. That is only safe where nothing
/// needs to see it, and the scope states which case this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackingScope {
    /// An overlay file: an ignored build output that is a real file on local
    /// disk and is not part of any snapshot. Any open may use passthrough.
    /// This is the only scope: a clean file of the tree is never offered,
    /// because the kernel refuses to mix passthrough and normal opens of one
    /// inode (the later open fails with `EIO`), and a reader on passthrough
    /// next to an editor saving the file would produce exactly that mix.
    Overlay,
}

/// A marker a product registers in the [`Extensions`] it gives `VfsCore` when
/// its file backends may offer backing files ([`FileBackend::backing_file`]):
/// `VfsCore::supports_passthrough` is then true, and the mount asks the kernel
/// for passthrough, which has a price (see
/// [`Filesystem::supports_passthrough`]).
///
/// [`Extensions`]: crate::extensions::Extensions
/// [`FileBackend::backing_file`]: crate::backends::FileBackend::backing_file
#[derive(Clone, Copy, Debug, Default)]
pub struct OffersBackingFiles;

/// A local file a backend offers as the backing store of one open, from
/// [`Filesystem::backing_file`].
///
/// The contract:
/// * The file holds exactly the bytes the mount shows for the inode, and keeps
///   doing so for as long as the handle is open.
/// * With passthrough, reads and writes of the handle go straight to this file
///   and never reach [`Filesystem::read`] or [`Filesystem::write`]. So the
///   backend must not keep a second, buffered copy of an overlay file: a write
///   to it would otherwise sit in the kernel's backing file while the backend
///   serves or snapshots older bytes, and a later write-back of the backend's
///   copy would overwrite it, losing the write. The backend must answer
///   `getattr` (size, times) from this same file.
/// * Truncation never arrives with the open: fuser does not negotiate
///   `FUSE_ATOMIC_O_TRUNC`, so the kernel sends `O_TRUNC` as a `setattr` of the
///   size. A backend serving passthrough must apply that size change (and every
///   other `setattr`) to this file.
/// * The file's own open mode gives no protection: the kernel reopens the
///   registered path with the caller's flags and the daemon's credentials, so a
///   read-only `File` does not stop a writable open from writing.
/// * A backend must not reclassify an inode out of [`BackingScope::Overlay`]
///   while it has passthrough handles open. If it must, it treats the file as
///   dirty-unknown and rehashes it at the next snapshot, since writes through
///   those handles were never seen.
/// * Offer a file for every open of an inode or for none. An inode is on one
///   path at a time: while a registration is live, the adapter reuses it for
///   every open of the inode, and a different file offered meanwhile is refused
///   (that open fails with `EBUSY`, and the backend's handle is released).
/// * The adapter releases the registration at the inode's last handle; the
///   backend's own `release` still runs for each.
/// * The kernel may refuse the registration (it needs `CAP_SYS_ADMIN`). The
///   open is then served normally, so a backend must keep serving `read` and
///   `write` correctly for the same file.
#[derive(Debug)]
pub struct BackingFile {
    pub file: File,
    pub scope: BackingScope,
}

impl BackingFile {
    /// Whether the open with `flags` may use passthrough. The one place the
    /// scope rule is applied; the adapter asks it before registering.
    pub fn permits(&self, _flags: OpenFlags) -> bool {
        // The one scope permits every open. A new scope must decide here:
        // this irrefutable pattern stops compiling when one is added.
        let BackingScope::Overlay = self.scope;
        true
    }
}

/// Receives one `readdirplus` entry: its attributes, the offset to resume
/// after it, and its name. Returns `true` when the kernel's buffer is full,
/// in which case the entry was not added.
pub type ReaddirPlusCallback<'a> = dyn FnMut(&FileAttr, u64, &OsStr) -> bool + 'a;

/// Result of `statfs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct StatFs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
}

/// The changes of one `setattr` call. `None` leaves a field unchanged.
/// Times arrive resolved: the adapter turns "now" into the clock's time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct SetAttrRequest {
    /// Permission bits (`mode & 0o7777`).
    pub perm: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    /// Truncate or extend to this size.
    pub size: Option<u64>,
    pub atime: Option<SystemTime>,
    pub mtime: Option<SystemTime>,
    pub ctime: Option<SystemTime>,
}

/// Result of `open`, `opendir` and `create`: the handle the kernel will
/// pass back, and whether it may keep cached data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
    pub fh: FileHandle,
    pub can_cache: bool,
}

/// Kernel cache invalidation (README: `notifier`, `notify_inval_entry`,
/// `notify_inval_inode`). The FUSE adapter implements it over
/// `fuser::Notifier`; tests can record calls.
///
/// Never call it from inside a FUSE callback that the kernel waits on, and
/// never with the inode store locked: the kernel may call back into the
/// filesystem while it invalidates.
pub trait InvalidationNotifier: Send + Sync {
    /// Drops the kernel's dentry for `name` in `parent`.
    fn inval_entry(&self, parent: INodeNo, name: &OsStr) -> VfsResult<()>;
    /// Drops cached attributes and the page-cache range of `ino`. A negative
    /// `len` means to the end of the file.
    fn inval_inode(&self, ino: INodeNo, offset: i64, len: i64) -> VfsResult<()>;
}

/// The error `link` returns where hard links are not supported, with `EPERM`
/// (C-C). `PermissionDenied` alone would map to `EACCES`.
pub fn link_not_permitted() -> VfsError {
    VfsError::permission_denied("hard links are not supported").with_errno(libc::EPERM)
}

/// The POSIX surface vfs_core implements (README, "Filesystem"). Every
/// method takes the caller's [`UserContext`] where the kernel supplies one,
/// and returns a [`VfsResult`] whose error the adapter turns into an errno.
pub trait Filesystem: Send + Sync {
    /// Called once when the mount is ready.
    fn init(&self) -> VfsResult<()>;

    /// Resolves `name` in `parent` and counts one kernel lookup.
    fn lookup(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<FileAttr>;

    /// The kernel dropped `nlookup` references. No-op for now: inodes are
    /// never evicted (README, "Known Gaps").
    fn forget(&self, _ino: INodeNo, _nlookup: u64) {}

    fn getattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: Option<FileHandle>,
    ) -> VfsResult<FileAttr>;

    fn statfs(&self, user: UserContext, ino: INodeNo) -> VfsResult<StatFs>;

    fn setattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: Option<FileHandle>,
        changes: SetAttrRequest,
    ) -> VfsResult<FileAttr>;

    /// `mode` carries the file type bits and permissions; `umask` is the
    /// caller's.
    fn mknod(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
    ) -> VfsResult<FileAttr>;

    fn mkdir(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
    ) -> VfsResult<FileAttr>;

    fn symlink(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<FileAttr>;

    fn unlink(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()>;

    fn rmdir(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()>;

    fn rename(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> VfsResult<()>;

    /// A hard link: the new entry `new_parent/new_name` for `ino`. The
    /// default fails with `EPERM`, as a filesystem without hard links does.
    fn link(
        &self,
        _user: UserContext,
        _ino: INodeNo,
        _new_parent: INodeNo,
        _new_name: &OsStr,
    ) -> VfsResult<FileAttr> {
        Err(link_not_permitted())
    }

    fn open(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened>;

    /// Whether this filesystem ever offers backing files from
    /// [`Self::backing_file`]. Default `false`. The adapter asks the kernel
    /// for passthrough only if this is `true`: the request makes the kernel
    /// count the mount as one level of filesystem stacking, which forbids
    /// backing files on a stacked filesystem and counts against the stacking
    /// depth of anything mounted on top, a price only a backend that uses
    /// passthrough should make its mount pay.
    fn supports_passthrough(&self) -> bool {
        false
    }

    /// Called by the adapter after a successful `open` of `ino` with `flags`
    /// when passthrough is on: the local file to back this open, or `None`
    /// for the standard path (the default). Also called for `create`, with
    /// the new inode. See [`BackingFile`] for the contract; the adapter
    /// applies [`BackingFile::permits`] to `flags`.
    fn backing_file(
        &self,
        _user: UserContext,
        _ino: INodeNo,
        _flags: OpenFlags,
    ) -> Option<BackingFile> {
        None
    }

    /// Called by the adapter when a file [`Self::backing_file`] offered for
    /// an open was not used: the kernel refused it, so that open is served
    /// through `read` and `write`. Nothing writes behind the backend's back
    /// on account of that offer. Default: nothing.
    fn backing_file_unused(&self, _user: UserContext, _ino: INodeNo) {}

    /// Creates and opens a regular file: `mknod` followed by `open`.
    fn create(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: OpenFlags,
    ) -> VfsResult<(FileAttr, Opened)>;

    /// Reads up to `size` bytes; fewer only at end of file.
    fn read(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> VfsResult<Vec<u8>>;

    /// Writes `data` and returns the number of bytes written.
    fn write(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32>;

    /// Writes `data` at the end of the file, as the backend knows it, for a
    /// descriptor opened with `O_APPEND`; returns the number of bytes
    /// written. The kernel's own offset may come from a size it cached
    /// before a checkout changed the file. The default writes at `offset`.
    fn append(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32> {
        self.write(user, ino, fh, offset, data)
    }

    /// Called on every `close` of a descriptor. No-op for now.
    fn flush(&self, _user: UserContext, _ino: INodeNo, _fh: FileHandle) -> VfsResult<()> {
        Ok(())
    }

    /// The last descriptor of an open handle closed. Errors are never seen
    /// by the application (FUSE delivers `release` asynchronously).
    fn release(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()>;

    /// Makes an open file's content durable (`FileBackend::fsync`). The
    /// default does nothing.
    fn fsync(
        &self,
        _user: UserContext,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
    ) -> VfsResult<()> {
        Ok(())
    }

    /// For the demo, `can_cache` is always `false`: listings change on
    /// checkout and the kernel's directory cache is not invalidated yet.
    fn opendir(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened>;

    /// Lists `.` (offset 1) and `..` (offset 2) itself, then the backend's
    /// entries, whose offsets start at 3 (see `DirectoryBackend::readdir`).
    fn readdir(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()>;

    /// `readdir` that also resolves each entry, so the kernel needs no
    /// `lookup` for it (`FUSE_READDIRPLUS`).
    ///
    /// Every entry other than `.` and `..` is a reply that hands the kernel
    /// an inode, so it counts one lookup exactly as `lookup` does and the
    /// kernel's later `forget` balances it. An entry the callback refuses
    /// (buffer full) is forgotten again here before this returns, so no count
    /// outlives the reply that created it. `.` and `..` are never looked up
    /// by the kernel and count nothing.
    ///
    /// The default builds this from `readdir`, `lookup` and `forget`: it
    /// collects a batch of entries under `readdir`'s lock first, because
    /// `lookup` takes the same lock. An entry that disappears in between is
    /// skipped; if that empties a whole batch, the next batch is read, since
    /// an empty reply would end the listing. An entry whose lookup fails is
    /// skipped and logged at warn level, with its name and the error, and the
    /// listing goes on: an error reply would discard the entries already handed
    /// over (their lookups are counted) and end the listing for every entry
    /// after it. The entry cannot be listed without attributes, because fuser
    /// takes the node id of a `readdirplus` entry from its attributes. A plain
    /// `readdir` still lists it by name.
    fn readdirplus(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        callback: &mut ReaddirPlusCallback<'_>,
    ) -> VfsResult<()> {
        // Bounds the lookups wasted when the kernel's buffer holds fewer.
        const BATCH: usize = 128;
        let mut handed_over = false;
        let mut from = offset;
        loop {
            let mut entries = Vec::new();
            self.readdir(user, ino, fh, from, &mut |child, next, _kind, name| {
                entries.push((child, next, name.to_os_string()));
                entries.len() >= BATCH
            })?;
            let Some(&(_, last_offset, _)) = entries.last() else {
                // The directory really ended.
                return Ok(());
            };
            for (child, next, name) in entries {
                let is_dot = name == "." || name == "..";
                let result = if is_dot {
                    self.getattr(user, child, None)
                } else {
                    self.lookup(user, ino, &name)
                };
                let attr = match result {
                    Ok(attr) => attr,
                    Err(error) if error.errno() == libc::ENOENT && !is_dot => continue,
                    Err(error) if !is_dot => {
                        tracing::warn!(
                            ino = %ino,
                            name = %name.to_string_lossy(),
                            error = %error,
                            "readdirplus skips an entry whose lookup failed"
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if callback(&attr, next, &name) {
                    if !is_dot {
                        self.forget(attr.ino, 1);
                    }
                    return Ok(());
                }
                handed_over = true;
            }
            // An empty reply means end of directory to the kernel, so when
            // every entry of the batch vanished, go on with the next batch.
            if handed_over {
                return Ok(());
            }
            from = last_offset;
        }
    }

    fn releasedir(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()>;

    fn readlink(&self, user: UserContext, ino: INodeNo) -> VfsResult<OsString>;

    fn fallocate(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> VfsResult<()>;

    /// No-op for now: a directory's entries (names, renames, deletions) are
    /// only in memory until a snapshot records them, and there is no
    /// write-ahead log to make them durable yet.
    fn fsyncdir(
        &self,
        _user: UserContext,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
    ) -> VfsResult<()> {
        Ok(())
    }

    /// Installs the kernel notifier once the session exists. README silent;
    /// chosen by us, because fuser hands out its notifier only after the
    /// filesystem has moved into the session.
    fn set_notifier(&self, notifier: Arc<dyn InvalidationNotifier>);

    /// The notifier, once installed.
    fn notifier(&self) -> Option<Arc<dyn InvalidationNotifier>>;

    /// Invalidates the dentry `name` in `parent`, if a notifier is installed.
    fn notify_inval_entry(&self, parent: INodeNo, name: &OsStr) -> VfsResult<()>;

    /// Invalidates the attributes and cached data of `ino`, if a notifier is
    /// installed.
    fn notify_inval_inode(&self, ino: INodeNo) -> VfsResult<()>;

    /// The tokio runtime that [`FsContext::block_on`] uses.
    fn rt(&self) -> &tokio::runtime::Handle;

    /// Builds the context passed to backends for one request.
    fn create_context(&self, user: UserContext) -> FsContext<'_>;
}
