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

//! The answers to requests: owned, so any thread can send one.
//!
//! * A reply that hands the kernel an inode counts the reference right before
//!   it is sent (see `lookups`). An error or a dropped reply counts nothing.
//! * Every reply keeps its request open until it was sent or dropped; the
//!   session ends only after the last one (see [`OpenRequests`]).
//! * fuser does not say whether the kernel took a reply. The kernel refuses one
//!   only when the connection is gone, and all its references with it.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::types::FileAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use fuser::Errno;
use fuser::FopenFlags;
use fuser::Generation;

use crate::config::CacheTtls;
use crate::convert::fuser_attr;
use crate::convert::fuser_inode;
use crate::convert::fuser_kind;
use crate::error::reply_errno;
use crate::lookups::LookupCounts;
use crate::passthrough::BackedOpen;
use crate::passthrough::OpenSink;

/// How often a session that cannot end says what it waits for.
const WAIT_WARNING: Duration = Duration::from_secs(10);

/// Counts the requests that have not been answered yet.
#[derive(Default)]
pub(crate) struct OpenRequests {
    count: Mutex<usize>,
    none_left: Condvar,
}

impl OpenRequests {
    fn count(&self) -> MutexGuard<'_, usize> {
        self.count.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits until every request was answered. Like the wait for a worker,
    /// this has no limit: the file system must not be torn down under an
    /// operation that still runs.
    pub(crate) fn wait_until_answered(&self) {
        let mut count = self.count();
        while *count > 0 {
            let (guard, timeout) = self
                .none_left
                .wait_timeout(count, WAIT_WARNING)
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
            if timeout.timed_out() && *count > 0 {
                tracing::warn!(requests = *count, "the FUSE session waits for replies");
            }
        }
    }
}

/// What the replies of a session share.
#[derive(Default)]
pub(crate) struct Replies {
    pub(crate) ttls: CacheTtls,
    pub(crate) lookups: LookupCounts,
    pub(crate) open: OpenRequests,
}

/// One request that was not answered yet.
pub(crate) struct Request {
    op: &'static str,
    replies: Arc<Replies>,
}

impl Request {
    pub(crate) fn new(op: &'static str, replies: &Arc<Replies>) -> Self {
        *replies.open.count() += 1;
        Self {
            op,
            replies: Arc::clone(replies),
        }
    }

    fn errno(&self, error: &VfsError) -> Errno {
        reply_errno(self.op, error)
    }

    fn entry_ttl(&self, entry: &EntryResult) -> Duration {
        if_cached(entry.can_cache_name, self.replies.ttls.entry)
    }

    fn attr_ttl(&self, entry: &EntryResult) -> Duration {
        if_cached(entry.can_cache_attr, self.replies.ttls.attr)
    }

    /// The one timeout for name and attributes (see
    /// [`CacheTtls::listed_entry`]).
    fn listed_ttl(&self, entry: &EntryResult) -> Duration {
        if_cached(
            entry.can_cache_name && entry.can_cache_attr,
            self.replies.ttls.listed_entry(),
        )
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        let mut count = self.replies.open.count();
        *count -= 1;
        if *count == 0 {
            self.replies.open.none_left.notify_all();
        }
    }
}

fn if_cached(can_cache: bool, ttl: Duration) -> Duration {
    if can_cache { ttl } else { Duration::ZERO }
}

/// The flags of an open reply. A file the kernel may cache keeps its page cache
/// across opens (`can_cache` and `keep_cache`).
///
/// A reply that carries a backing file (`passthrough`) gets no flags at all:
/// the kernel accepts only `FOPEN_DIRECT_IO`, `FOPEN_PARALLEL_DIRECT_WRITES`
/// and `FOPEN_NOFLUSH` besides the passthrough flag, and fails the open with
/// `EINVAL` on any other (`FOPEN_KEEP_CACHE` included, which would mean
/// nothing there, as the kernel's page cache is bypassed).
pub(crate) fn fopen_flags(can_cache: bool, keep_cache: bool, passthrough: bool) -> FopenFlags {
    if can_cache && keep_cache && !passthrough {
        FopenFlags::FOPEN_KEEP_CACHE
    } else {
        FopenFlags::empty()
    }
}

macro_rules! reply {
    ($(#[$doc:meta])* $name:ident($fuser:ty)) => {
        $(#[$doc])*
        ///
        /// Dropped unsent, it fails the request with `EIO`.
        #[must_use = "dropping a reply fails the request"]
        pub struct $name {
            // Dropped first: a request is open until its answer is sent.
            reply: $fuser,
            request: Request,
        }

        impl $name {
            pub(crate) fn new(reply: $fuser, request: Request) -> Self {
                Self { reply, request }
            }

            /// Fails the request with the errno of `error`, and logs one that
            /// points at a bug or an outage.
            pub fn error(self, error: &VfsError) {
                self.reply.error(self.request.errno(error));
            }
        }
    };
}

reply!(
    /// The answer to a request that has no result.
    EmptyReply(fuser::ReplyEmpty)
);
reply!(
    /// The answer to a `read` or `readlink`.
    DataReply(fuser::ReplyData)
);
reply!(
    /// The answer to a `write`.
    WriteReply(fuser::ReplyWrite)
);
reply!(
    /// The answer to a `getattr` or `setattr`.
    AttrReply(fuser::ReplyAttr)
);
reply!(
    /// The answer to a request that looks up or makes an entry.
    EntryReply(fuser::ReplyEntry)
);
reply!(
    /// The answer to a `readdir`, filled entry by entry.
    DirectoryReply(fuser::ReplyDirectory)
);
reply!(
    /// The answer to a `statfs`.
    StatfsReply(fuser::ReplyStatfs)
);

impl EmptyReply {
    pub fn ok(self) {
        self.reply.ok();
    }
}

impl DataReply {
    pub fn data(self, data: &[u8]) {
        self.reply.data(data);
    }
}

impl WriteReply {
    pub fn written(self, bytes: u32) {
        self.reply.written(bytes);
    }
}

impl AttrReply {
    pub fn attr(self, result: &AttrResult) {
        let ttl = if_cached(result.can_cache, self.request.replies.ttls.attr);
        self.reply.attr(&ttl, &fuser_attr(&result.attr));
    }
}

impl EntryReply {
    /// Hands the kernel the inode of `entry`, and one reference to it.
    pub fn entry(self, entry: &EntryResult) {
        self.request.replies.lookups.add([entry.attr.ino]);
        self.reply.entry_with_ttls(
            &self.request.attr_ttl(entry),
            &self.request.entry_ttl(entry),
            &fuser_attr(&entry.attr),
            Generation(0),
        );
    }

    /// The name does not exist. The kernel remembers that for the negative
    /// timeout if `can_cache` allows it.
    pub fn not_found(self, can_cache: bool) {
        let ttl = if_cached(can_cache, self.request.replies.ttls.negative);
        if ttl.is_zero() {
            self.reply.error(Errno::ENOENT);
            return;
        }
        // Node id 0 is the protocol's negative entry; the rest is ignored.
        let attr = FileAttr {
            blksize: 4096,
            ..FileAttr::zero()
        };
        self.reply
            .entry_with_ttls(&Duration::ZERO, &ttl, &fuser_attr(&attr), Generation(0));
    }
}

/// The answer to an `open` or `opendir`.
///
/// Dropped unsent, it fails the request with `EIO`.
#[must_use = "dropping a reply fails the request"]
pub struct OpenReply {
    sink: OpenedSink,
    /// Absent for a directory, and without backing files.
    backed: Option<(InodeId, BackedOpen)>,
}

impl OpenReply {
    pub(crate) fn new(
        reply: fuser::ReplyOpen,
        request: Request,
        backed: Option<(InodeId, BackedOpen)>,
    ) -> Self {
        let sink = OpenedSink {
            reply,
            request,
            fh: FileHandle::new(0),
            keep_cache: false,
        };
        Self { sink, backed }
    }

    /// Opened as `fh`. `keep_cache` lets the kernel keep the pages it cached
    /// for the file before.
    ///
    /// Hold no lock that [`BackingFiles::offer`] takes: it is called from here.
    ///
    /// [`BackingFiles::offer`]: crate::BackingFiles::offer
    pub fn opened(mut self, fh: FileHandle, keep_cache: bool) {
        self.sink.fh = fh;
        self.sink.keep_cache = keep_cache;
        match self.backed {
            Some((ino, backed)) => backed.answer(self.sink, ino, fh),
            None => self.sink.reply(None, true),
        }
    }

    /// Fails the request with the errno of `error`, and logs one that points at
    /// a bug or an outage.
    pub fn error(self, error: &VfsError) {
        self.sink.reply.error(self.sink.request.errno(error));
    }
}

/// What sends an [`OpenReply`].
struct OpenedSink {
    // Dropped first: a request is open until its answer is sent.
    reply: fuser::ReplyOpen,
    request: Request,
    fh: FileHandle,
    keep_cache: bool,
}

impl OpenSink for OpenedSink {
    type Backing = fuser::BackingId;

    fn open_backing(&self, file: &File) -> io::Result<fuser::BackingId> {
        self.reply.open_backing(file)
    }

    fn reply(self, backing: Option<&fuser::BackingId>, keep_cache: bool) {
        let fh = fuser::FileHandle(self.fh.as_u64());
        let flags = fopen_flags(self.keep_cache, keep_cache, backing.is_some());
        match backing {
            Some(backing) => self.reply.opened_passthrough(fh, flags, backing),
            None => self.reply.opened(fh, flags),
        }
    }

    fn refuse(self, errno: i32) {
        self.reply
            .error(self.request.errno(&VfsError::from_errno(errno)));
    }
}

/// The answer to a `create`.
///
/// Dropped unsent, it fails the request with `EIO`.
#[must_use = "dropping a reply fails the request"]
pub struct CreateReply {
    // Dropped first: a request is open until its answer is sent.
    reply: fuser::ReplyCreate,
    request: Request,
    /// Absent without backing files.
    backed: Option<BackedOpen>,
}

impl CreateReply {
    pub(crate) fn new(
        reply: fuser::ReplyCreate,
        request: Request,
        backed: Option<BackedOpen>,
    ) -> Self {
        Self {
            reply,
            request,
            backed,
        }
    }

    /// Created `entry` and opened it as `fh`. Hands the kernel one reference.
    /// `keep_cache` and the rule on locks are those of [`OpenReply::opened`].
    pub fn created(self, entry: &EntryResult, fh: FileHandle, keep_cache: bool) {
        let sink = CreatedSink {
            reply: self.reply,
            request: self.request,
            entry,
            fh,
            keep_cache,
        };
        match self.backed {
            Some(backed) => backed.answer(sink, entry.attr.ino, fh),
            None => sink.reply(None, true),
        }
    }

    /// Fails the request with the errno of `error`, and logs one that points at
    /// a bug or an outage.
    pub fn error(self, error: &VfsError) {
        self.reply.error(self.request.errno(error));
    }
}

/// What sends a [`CreateReply`].
struct CreatedSink<'a> {
    reply: fuser::ReplyCreate,
    request: Request,
    entry: &'a EntryResult,
    fh: FileHandle,
    keep_cache: bool,
}

impl OpenSink for CreatedSink<'_> {
    type Backing = fuser::BackingId;

    fn open_backing(&self, file: &File) -> io::Result<fuser::BackingId> {
        self.reply.open_backing(file)
    }

    fn reply(self, backing: Option<&fuser::BackingId>, keep_cache: bool) {
        let entry = self.entry;
        self.request.replies.lookups.add([entry.attr.ino]);
        let ttl = self.request.listed_ttl(entry);
        let attr = fuser_attr(&entry.attr);
        let generation = Generation(0);
        let fh = fuser::FileHandle(self.fh.as_u64());
        let flags = fopen_flags(self.keep_cache, keep_cache, backing.is_some());
        match backing {
            Some(backing) => self
                .reply
                .created_passthrough(&ttl, &attr, generation, fh, flags, backing),
            None => self.reply.created(&ttl, &attr, generation, fh, flags),
        }
    }

    fn refuse(self, errno: i32) {
        self.reply
            .error(self.request.errno(&VfsError::from_errno(errno)));
    }
}

impl DirectoryReply {
    /// Adds an entry; `next_offset` resumes the listing after it. Returns
    /// `true` if it did not fit, and then the reply must be sent without it.
    pub fn add(&mut self, ino: InodeId, next_offset: u64, kind: FileType, name: &OsStr) -> bool {
        self.reply
            .add(fuser_inode(ino), next_offset, fuser_kind(kind), name)
    }

    /// Sends the entries. None means the end of the directory.
    pub fn ok(self) {
        self.reply.ok();
    }
}

/// The answer to a `readdirplus`, filled entry by entry.
///
/// Dropped unsent, it fails the request with `EIO`.
#[must_use = "dropping a reply fails the request"]
pub struct DirectoryPlusReply {
    reply: fuser::ReplyDirectoryPlus,
    /// The inodes the kernel gets a reference to once the reply is sent.
    handed_out: Vec<InodeId>,
    request: Request,
}

impl DirectoryPlusReply {
    pub(crate) fn new(reply: fuser::ReplyDirectoryPlus, request: Request) -> Self {
        Self {
            reply,
            handed_out: Vec::new(),
            request,
        }
    }

    /// Adds an entry; `next_offset` resumes the listing after it. Returns
    /// `true` if it did not fit, and then the reply must be sent without it:
    /// the kernel gets no reference to that inode.
    pub fn add(&mut self, entry: &EntryResult, next_offset: u64, name: &OsStr) -> bool {
        let full = self.reply.add(
            fuser_inode(entry.attr.ino),
            next_offset,
            name,
            &self.request.listed_ttl(entry),
            &fuser_attr(&entry.attr),
            Generation(0),
        );
        // The kernel takes no reference to `.` and `..`.
        if !full && name != "." && name != ".." {
            self.handed_out.push(entry.attr.ino);
        }
        full
    }

    /// Sends the entries. None means the end of the directory.
    pub fn ok(self) {
        self.request.replies.lookups.add(self.handed_out);
        self.reply.ok();
    }

    /// Fails the request. The entries added so far are not sent, and the
    /// kernel gets no reference to them.
    pub fn error(self, error: &VfsError) {
        self.reply.error(self.request.errno(error));
    }
}

/// The totals of a file system, for `statfs`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Statfs {
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub bsize: u32,
    pub namelen: u32,
    pub frsize: u32,
}

impl StatfsReply {
    pub fn statfs(self, totals: &Statfs) {
        self.reply.statfs(
            totals.blocks,
            totals.bfree,
            totals.bavail,
            totals.files,
            totals.ffree,
            totals.bsize,
            totals.namelen,
            totals.frsize,
        );
    }
}
