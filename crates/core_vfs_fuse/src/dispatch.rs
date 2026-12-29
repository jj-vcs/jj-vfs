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

//! The one implementation of `fuser::Filesystem`: it converts each request,
//! hands it to [`Operations`] with an owned reply, and decides nothing about
//! the file system itself. A call that panics fails its own request only.

use std::ffi::OsStr;
use std::io;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use fuser::BsdFileFlags;
use fuser::INodeNo;
use fuser::InitFlags;
use fuser::KernelConfig;
use fuser::LockOwner;
use fuser::Owner;
use fuser::TimeOrNow;
use fuser::WriteFlags;

use crate::config::KernelOptions;
use crate::convert::caller;
use crate::convert::inode;
use crate::convert::time;
use crate::invalidate::Invalidator;
use crate::invalidate::Serving;
use crate::operations::AttrChanges;
use crate::operations::Operations;
use crate::operations::Writer;
use crate::passthrough::BackedOpen;
use crate::passthrough::BackedOpens;
use crate::reply::AttrReply;
use crate::reply::CreateReply;
use crate::reply::DataReply;
use crate::reply::DirectoryPlusReply;
use crate::reply::DirectoryReply;
use crate::reply::EmptyReply;
use crate::reply::EntryReply;
use crate::reply::OpenReply;
use crate::reply::Replies;
use crate::reply::Request;
use crate::reply::StatfsReply;
use crate::reply::WriteReply;

pub(crate) struct Dispatch {
    pub(crate) operations: Arc<dyn Operations>,
    pub(crate) options: KernelOptions,
    pub(crate) invalidator: Invalidator,
    pub(crate) replies: Arc<Replies>,
    /// Absent if the file system has no backing files.
    pub(crate) backed: Option<Arc<BackedOpens>>,
}

impl Dispatch {
    fn caller(&self, req: &fuser::Request) -> OpContext {
        caller(req, self.invalidator.origin())
    }

    fn request(&self, op: &'static str) -> Request {
        Request::new(op, &self.replies)
    }

    fn backed_open(
        &self,
        caller: OpContext,
        flags: OpenFlags,
        created: bool,
    ) -> Option<BackedOpen> {
        self.backed.as_ref().map(|opens| BackedOpen {
            opens: Arc::clone(opens),
            caller,
            flags,
            created,
        })
    }

    /// Asks for [`KernelOptions`]. A kernel that refuses one only costs speed,
    /// never correctness, so each refusal is logged and skipped.
    fn configure_kernel(&self, config: &mut KernelConfig) {
        let options = self.options;
        if options.writeback_cache && self.backed.is_some() {
            tracing::warn!(
                "passthrough and the writeback cache are both requested; using passthrough and \
                 leaving the writeback cache off"
            );
        }
        let wanted = [
            (options.cache_symlinks, InitFlags::FUSE_CACHE_SYMLINKS),
            (options.parallel_dirops, InitFlags::FUSE_PARALLEL_DIROPS),
            (options.readdirplus, InitFlags::FUSE_DO_READDIRPLUS),
            // Without the adaptive form the kernel would ask for entries
            // and attributes on every listing, even of directories nobody
            // stats.
            (options.readdirplus, InitFlags::FUSE_READDIRPLUS_AUTO),
            (
                options.writeback_cache && self.backed.is_none(),
                InitFlags::FUSE_WRITEBACK_CACHE,
            ),
            (options.abort_error, InitFlags::FUSE_ABORT_ERROR),
        ];
        for (enabled, flag) in wanted {
            if enabled && let Err(unsupported) = config.add_capabilities(flag) {
                tracing::warn!("the kernel refuses {unsupported:?}; continuing without it");
            }
        }
        if let Some(max_background) = options.max_background {
            // Only 0 is refused. fuser sets the congestion threshold to three
            // quarters of it.
            let _ = config.set_max_background(max_background.get());
        }
        if let Some(backed) = &self.backed {
            backed.passthrough.set_active(request_passthrough(config));
        }
    }
}

/// Turns passthrough on only if the kernel offers it, logging once when it
/// does not. A stack depth of 1 allows backing files on an ordinary filesystem
/// (not on a stacked one such as overlayfs) and still lets this mount be the
/// lower layer of one level of stacking. It is set even if the process lacks
/// `CAP_SYS_ADMIN` (the first registration then fails with `EPERM`): that costs
/// nothing, and the kernel, not a guess from `/proc`, decides who may register.
fn request_passthrough(config: &mut KernelConfig) -> bool {
    let granted = config.add_capabilities(InitFlags::FUSE_PASSTHROUGH);
    let depth = config.set_max_stack_depth(1);
    let on = granted.is_ok() && depth.is_ok();
    if !on {
        tracing::warn!("the kernel offers no FUSE passthrough; serving every open normally");
    }
    on
}

/// Makes one call into the file system. If it panics, the reply that it had is
/// dropped, which fails the request with `EIO`. The worker goes on: each one
/// that ends is missing for good, and the last one takes the mount along.
fn serve(op: &'static str, call: impl FnOnce()) {
    let _serving = Serving::start();
    caught(op, call);
}

/// For a call that has something to do after it, whatever happens in it.
fn caught(op: &'static str, call: impl FnOnce()) {
    // The file system's own locks tell it what the panic left behind.
    if catch_unwind(AssertUnwindSafe(call)).is_err() {
        tracing::error!(op, "a FUSE request panicked");
    }
}

fn handle(fh: fuser::FileHandle) -> FileHandle {
    FileHandle::new(fh.0)
}

impl fuser::Filesystem for Dispatch {
    fn init(&mut self, _req: &fuser::Request, config: &mut KernelConfig) -> io::Result<()> {
        self.configure_kernel(config);
        self.operations.init().map_err(|error| {
            // The caller of `Session::mount` gets the errno, not the text.
            tracing::error!(%error, "the file system cannot start");
            io::Error::from_raw_os_error(error.errno())
        })
    }

    /// A panic in the file system's `destroy` is not caught: it must not look
    /// like a clean end, and [`Session::join`] reports it.
    ///
    /// [`Session::join`]: crate::Session::join
    fn destroy(&mut self) {
        // The connection has ended, so nobody is left who could use an answer.
        serve("connection_ended", || self.operations.connection_ended());
        self.replies.open.wait_until_answered();
        self.operations.destroy();
    }

    fn lookup(
        &self,
        req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        reply: fuser::ReplyEntry,
    ) {
        serve("lookup", || {
            let reply = EntryReply::new(reply, self.request("lookup"));
            self.operations
                .lookup(&self.caller(req), inode(parent), name, reply);
        });
    }

    // fuser's default `batch_forget` calls this once per node.
    fn forget(&self, _req: &fuser::Request, ino: INodeNo, nlookup: u64) {
        serve("forget", || {
            if let Some(references) = self.replies.lookups.forget(inode(ino), nlookup) {
                self.operations.forgotten(inode(ino), references);
            }
        });
    }

    fn getattr(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: Option<fuser::FileHandle>,
        reply: fuser::ReplyAttr,
    ) {
        serve("getattr", || {
            let reply = AttrReply::new(reply, self.request("getattr"));
            self.operations
                .getattr(&self.caller(req), inode(ino), fh.map(handle), reply);
        });
    }

    fn setattr(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        fh: Option<fuser::FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: fuser::ReplyAttr,
    ) {
        serve("setattr", || {
            let changes = AttrChanges {
                // Masked to 12 bits, so the cast is lossless.
                perm: mode.map(|mode| (mode & 0o7777) as u16),
                uid,
                gid,
                size,
                atime: atime.map(time),
                mtime: mtime.map(time),
                ctime,
            };
            let reply = AttrReply::new(reply, self.request("setattr"));
            let fh = fh.map(handle);
            self.operations
                .setattr(&self.caller(req), inode(ino), fh, changes, reply);
        });
    }

    fn readlink(&self, req: &fuser::Request, ino: INodeNo, reply: fuser::ReplyData) {
        serve("readlink", || {
            let reply = DataReply::new(reply, self.request("readlink"));
            self.operations
                .readlink(&self.caller(req), inode(ino), reply);
        });
    }

    fn mknod(
        &self,
        req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
        _owner: Owner,
        reply: fuser::ReplyEntry,
    ) {
        serve("mknod", || {
            let reply = EntryReply::new(reply, self.request("mknod"));
            let caller = self.caller(req);
            self.operations
                .mknod(&caller, inode(parent), name, mode, umask, rdev, reply);
        });
    }

    fn mkdir(
        &self,
        req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: Owner,
        reply: fuser::ReplyEntry,
    ) {
        serve("mkdir", || {
            let reply = EntryReply::new(reply, self.request("mkdir"));
            self.operations
                .mkdir(&self.caller(req), inode(parent), name, mode, umask, reply);
        });
    }

    fn unlink(
        &self,
        req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        reply: fuser::ReplyEmpty,
    ) {
        serve("unlink", || {
            let reply = EmptyReply::new(reply, self.request("unlink"));
            self.operations
                .unlink(&self.caller(req), inode(parent), name, reply);
        });
    }

    fn rmdir(&self, req: &fuser::Request, parent: INodeNo, name: &OsStr, reply: fuser::ReplyEmpty) {
        serve("rmdir", || {
            let reply = EmptyReply::new(reply, self.request("rmdir"));
            self.operations
                .rmdir(&self.caller(req), inode(parent), name, reply);
        });
    }

    fn symlink(
        &self,
        req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        target: &Path,
        _owner: Owner,
        reply: fuser::ReplyEntry,
    ) {
        serve("symlink", || {
            let reply = EntryReply::new(reply, self.request("symlink"));
            let target = target.as_os_str();
            self.operations
                .symlink(&self.caller(req), inode(parent), name, target, reply);
        });
    }

    fn rename(
        &self,
        req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: fuser::RenameFlags,
        _owner: Option<Owner>,
        reply: fuser::ReplyEmpty,
    ) {
        serve("rename", || {
            self.operations.rename(
                &self.caller(req),
                inode(parent),
                name,
                inode(new_parent),
                new_name,
                RenameFlags::from_bits_retain(flags.bits()),
                EmptyReply::new(reply, self.request("rename")),
            );
        });
    }

    fn link(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        new_parent: INodeNo,
        new_name: &OsStr,
        reply: fuser::ReplyEntry,
    ) {
        serve("link", || {
            let reply = EntryReply::new(reply, self.request("link"));
            let caller = self.caller(req);
            self.operations
                .link(&caller, inode(ino), inode(new_parent), new_name, reply);
        });
    }

    fn open(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        flags: fuser::OpenFlags,
        _kill_suid_gid: bool,
        reply: fuser::ReplyOpen,
    ) {
        serve("open", || {
            let (caller, ino) = (self.caller(req), inode(ino));
            let flags = OpenFlags::new(flags.0);
            let backed = self.backed_open(caller, flags, false);
            let reply = OpenReply::new(reply, self.request("open"), backed.map(|open| (ino, open)));
            self.operations.open(&caller, ino, flags, reply);
        });
    }

    fn create(
        &self,
        req: &fuser::Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: Owner,
        reply: fuser::ReplyCreate,
    ) {
        serve("create", || {
            let caller = self.caller(req);
            let flags = OpenFlags::new(flags);
            let backed = self.backed_open(caller, flags, true);
            self.operations.create(
                &caller,
                inode(parent),
                name,
                mode,
                umask,
                flags,
                CreateReply::new(reply, self.request("create"), backed),
            );
        });
    }

    fn read(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        offset: u64,
        size: u32,
        _flags: fuser::OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: fuser::ReplyData,
    ) {
        serve("read", || {
            let reply = DataReply::new(reply, self.request("read"));
            let caller = self.caller(req);
            self.operations
                .read(&caller, inode(ino), handle(fh), offset, size, reply);
        });
    }

    fn write(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        flags: fuser::OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: fuser::ReplyWrite,
    ) {
        let writer = if write_flags.contains(WriteFlags::FUSE_WRITE_CACHE) {
            Writer::Kernel
        } else {
            Writer::Program(OpenFlags::new(flags.0))
        };
        serve("write", || {
            self.operations.write(
                &self.caller(req),
                inode(ino),
                handle(fh),
                offset,
                data,
                writer,
                WriteReply::new(reply, self.request("write")),
            );
        });
    }

    fn fallocate(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
        reply: fuser::ReplyEmpty,
    ) {
        serve("fallocate", || {
            self.operations.fallocate(
                &self.caller(req),
                inode(ino),
                handle(fh),
                offset,
                length,
                mode,
                EmptyReply::new(reply, self.request("fallocate")),
            );
        });
    }

    fn flush(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        _lock_owner: LockOwner,
        reply: fuser::ReplyEmpty,
    ) {
        serve("flush", || {
            let reply = EmptyReply::new(reply, self.request("flush"));
            self.operations
                .flush(&self.caller(req), inode(ino), handle(fh), reply);
        });
    }

    fn fsync(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        serve("fsync", || {
            let reply = EmptyReply::new(reply, self.request("fsync"));
            self.operations
                .fsync(&self.caller(req), inode(ino), handle(fh), datasync, reply);
        });
    }

    fn release(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        _flags: fuser::OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: fuser::ReplyEmpty,
    ) {
        serve("release", || {
            let reply = EmptyReply::new(reply, self.request("release"));
            let release = || {
                self.operations
                    .release(&self.caller(req), inode(ino), handle(fh), reply);
            };
            let Some(backed) = &self.backed else {
                return release();
            };
            let release = || caught("release", release);
            let ((), released) = backed
                .passthrough
                .release_then(inode(ino), handle(fh), release);
            if let Some(ino) = released {
                // Writes through the backing file changed size and times
                // unseen.
                self.invalidator.attributes(ino);
            }
        });
    }

    fn opendir(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        flags: fuser::OpenFlags,
        reply: fuser::ReplyOpen,
    ) {
        serve("opendir", || {
            let reply = OpenReply::new(reply, self.request("opendir"), None);
            let flags = OpenFlags::new(flags.0);
            self.operations
                .opendir(&self.caller(req), inode(ino), flags, reply);
        });
    }

    fn readdir(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        offset: u64,
        reply: fuser::ReplyDirectory,
    ) {
        serve("readdir", || {
            let reply = DirectoryReply::new(reply, self.request("readdir"));
            self.operations
                .readdir(&self.caller(req), inode(ino), handle(fh), offset, reply);
        });
    }

    fn readdirplus(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        offset: u64,
        reply: fuser::ReplyDirectoryPlus,
    ) {
        serve("readdirplus", || {
            let reply = DirectoryPlusReply::new(reply, self.request("readdirplus"));
            self.operations
                .readdirplus(&self.caller(req), inode(ino), handle(fh), offset, reply);
        });
    }

    fn releasedir(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        _flags: fuser::OpenFlags,
        reply: fuser::ReplyEmpty,
    ) {
        serve("releasedir", || {
            let reply = EmptyReply::new(reply, self.request("releasedir"));
            self.operations
                .releasedir(&self.caller(req), inode(ino), handle(fh), reply);
        });
    }

    fn fsyncdir(
        &self,
        req: &fuser::Request,
        ino: INodeNo,
        fh: fuser::FileHandle,
        datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        serve("fsyncdir", || {
            let reply = EmptyReply::new(reply, self.request("fsyncdir"));
            self.operations
                .fsyncdir(&self.caller(req), inode(ino), handle(fh), datasync, reply);
        });
    }

    fn statfs(&self, req: &fuser::Request, ino: INodeNo, reply: fuser::ReplyStatfs) {
        serve("statfs", || {
            let reply = StatfsReply::new(reply, self.request("statfs"));
            self.operations.statfs(&self.caller(req), inode(ino), reply);
        });
    }
}
