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

//! A regular file of the workspace tree, for `core_vfs`.
//!
//! * [`FileState`] is what jjfsd knows of the file. There is one per inode,
//!   however many names and handles the inode has. The inode's backend owns it;
//!   everyone else borrows it through [`InodeStates::file`], without the inode
//!   lock.
//! * `FileBinding` is the backend: it answers the core from the state and never
//!   waits for jj-daemon (see [`super`]). A read of bytes that are not here
//!   fails, never with a short read: the kernel takes that for the end of the
//!   file.
//! * **Content.** The rules are those of the legacy backend (see
//!   [`crate::content`]): one window for the next reads, or jj-daemon's
//!   descriptor for a large file. Both are kept while a handle is open and go
//!   with the last one.
//! * **One fetch at a time** for each file. The other reads that lack bytes
//!   wait for it and look again, so they find what it brought, or its failure.
//!   Most fetches bring all the bytes there are.
//! * **What a request fetched is its own.** Each fetched [`Piece`] belongs to
//!   the request, and the file refers to it weakly. So a read finds its bytes
//!   also when another one replaced the window meanwhile, and a request that
//!   ends leaves nothing.
//! * Read-only: every change fails with `EROFS`.
//!
//! [`InodeStates::file`]: super::InodeStates::file

use std::os::unix::fs::FileExt as _;
use std::sync::Arc;
use std::sync::Weak;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::FileBackend;
use core_vfs::core_vfs::backends::FileDescriptor;
use core_vfs::core_vfs::backends::OpenResult;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::OpenAccessMode;
use core_vfs::core_vfs::types::OpenFlags;
use tokio_util::sync::CancellationToken;

use super::Missing;
use super::NotLocal;
use super::inode_states::Registration;
use super::order::NodeGuard;
use super::order::NodeState;
use super::read_only;
use super::workspace::ObjectSource;
use super::workspace::RequestSource;
use crate::cas::FileId;
use crate::content::Content;
use crate::content::FAILURE_HOLD;
use crate::content::FetchRange;
use crate::content::HANDOFF_MIN_BYTES;
use crate::content::HoldSlot;
use crate::content::check_reply;
use crate::content::copy_from_window;
use crate::content::fetch_range;
use crate::content::usable;
use crate::local_file::LocalFile;

#[cfg(test)]
mod tests;

/// A file as its tree entry describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeFile {
    pub file_id: FileId,
    /// Its path in the committed tree, which every read passes to jj-daemon.
    pub origin_path: String,
    pub executable: bool,
    /// `None` when the tree entry does not say it.
    pub size: Option<u64>,
}

/// The state of one file inode.
pub struct FileState {
    inner: NodeState<Inner>,
}

/// What a file is.
enum Body {
    /// As in the tree.
    Tree(TreeFile),
    /// Its bytes are in the state directory.
    Local(Box<LocalFile>),
}

struct Inner {
    body: Body,
    /// Counts the replacements of `body`. What was fetched for one version is
    /// never used for another.
    version: u64,
    /// Fires when `body` is replaced.
    replaced: CancellationToken,
    /// Every time field: the clock at the first `getattr`, then fixed.
    time: Option<SystemTime>,
    /// The time that is stored for after a restart.
    recorded: Option<SystemTime>,
    /// Open handles. Without one, no content is kept.
    opens: usize,
    /// Every piece that somebody still holds: a running request, or `window`.
    pieces: Vec<Weak<Piece>>,
    /// Keeps the window for the next reads.
    window: Option<Arc<Piece>>,
    /// The descriptor of a large file. Shared, so that a read from it does not
    /// hold the lock.
    content: Arc<Content>,
    /// Where the last read ended: one that goes on there gets a whole window.
    read_end: u64,
    /// The last fetch failed, and that stands until then.
    failed: Option<(VfsError, Instant)>,
    /// Held by the one read that fetches bytes of this version.
    fetching: Arc<tokio::sync::Mutex<()>>,
}

/// Bytes of a file from `start` on.
pub(super) struct Piece {
    start: u64,
    bytes: Vec<u8>,
}

/// What a read needs before the core can serve it.
pub(super) enum ReadPlan {
    /// Nothing, for as long as these pieces are held.
    Local(Vec<Arc<Piece>>),
    Size,
    Content(ContentFetch),
}

/// The bytes that one read lacks, and what they were planned for.
pub(super) struct ContentFetch {
    tree: TreeFile,
    size: u64,
    version: u64,
    replaced: CancellationToken,
    /// The read.
    offset: u64,
    len: usize,
    /// Whether to ask for the descriptor first.
    ask_descriptor: bool,
    ranges: Vec<FetchRange>,
    /// The bytes that are here.
    local: Vec<Arc<Piece>>,
}

/// Whether jj-daemon is asked for a descriptor of a file of `size` bytes.
pub(super) fn is_large(size: u64) -> bool {
    size > HANDOFF_MIN_BYTES
}

enum Fetched {
    Descriptor(std::fs::File, HoldSlot),
    /// The ranges, and the last whole window among them.
    Pieces(Vec<Arc<Piece>>, Option<Arc<Piece>>),
}

enum FetchError {
    /// jj-daemon could not fetch the content.
    Failed(VfsError),
    /// It answered with something else than what was asked for.
    WrongReply(VfsError),
}

impl Inner {
    fn tree(&self) -> Option<&TreeFile> {
        match &self.body {
            Body::Tree(tree) => Some(tree),
            Body::Local(_) => None,
        }
    }

    fn pieces(&self) -> impl Iterator<Item = Arc<Piece>> + '_ {
        self.pieces.iter().filter_map(Weak::upgrade)
    }

    /// Fills `buffer`, all of which is before the end of the file, from the
    /// pieces. `false` if a byte is missing.
    fn copy(&self, offset: u64, buffer: &mut [u8]) -> bool {
        let mut done = 0;
        while done < buffer.len() {
            let rest = &mut buffer[done..];
            let at = offset + done as u64;
            let copied = self
                .pieces()
                .find_map(|piece| copy_from_window(piece.start, &piece.bytes, at, rest));
            match copied {
                Some(n) => done += n,
                None => return false,
            }
        }
        true
    }

    /// Which pieces a read of `len` bytes at `offset` finds here, and what it
    /// has to fetch.
    fn find(&self, offset: u64, len: usize, size: u64) -> (Vec<Arc<Piece>>, Vec<FetchRange>) {
        let (mut local, mut ranges) = (Vec::new(), Vec::new());
        let end = offset.saturating_add(len as u64).min(size);
        let sequential = offset == self.read_end;
        let mut at = offset;
        while at < end {
            let here = self
                .pieces()
                .find(|piece| at >= piece.start && at - piece.start < piece.bytes.len() as u64);
            if let Some(piece) = here {
                at = piece.start + piece.bytes.len() as u64;
                local.push(piece);
            } else {
                let read_end = if sequential { at } else { self.read_end };
                // At most a request, so it fits.
                let range = fetch_range(read_end, at, (end - at) as usize, size);
                at = range.start + range.want;
                ranges.push(range);
            }
        }
        (local, ranges)
    }

    fn add(&mut self, pieces: &[Arc<Piece>]) {
        self.pieces.retain(|piece| piece.strong_count() > 0);
        self.pieces.extend(pieces.iter().map(Arc::downgrade));
    }

    fn forget_content(&mut self) {
        self.window = None;
        self.content = Arc::new(Content::Unasked);
        self.failed = None;
        self.read_end = 0;
    }
}

impl ContentFetch {
    pub(super) fn is_large(&self) -> bool {
        is_large(self.size)
    }

    /// Asks jj-daemon, with no lock held and in turn: for the descriptor if
    /// the read may have it, else for each range. `None` without asking if the
    /// read is not `wanted` any more once it has its turn.
    async fn run(
        &self,
        source: &ObjectSource,
        wanted: impl Fn() -> bool,
    ) -> Result<Option<Fetched>, FetchError> {
        let turn = source.turns.take(self.size).await;
        let turn = turn.map_err(FetchError::Failed)?;
        if !wanted() {
            return Ok(None);
        }
        let fetched = self.download(source).await;
        turn.end(match &fetched {
            Err(FetchError::Failed(error)) => Some(error),
            Ok(_) | Err(FetchError::WrongReply(_)) => None,
        });
        fetched.map(Some)
    }

    async fn download(&self, source: &ObjectSource) -> Result<Fetched, FetchError> {
        let (workspace, tree) = (&source.workspace, &self.tree);
        let (path, id) = (&tree.origin_path, &tree.file_id);
        if self.ask_descriptor
            && let Some(slot) = source.slots.take()
        {
            match source
                .cas
                .open_content(workspace, path, id, self.size)
                .await
            {
                Ok(Some(file)) if usable(&file, self.size) => {
                    return Ok(Fetched::Descriptor(file, slot));
                }
                // No second wait for the same content through `ReadFile`.
                Err(error) => return Err(FetchError::Failed(error)),
                // The slot goes back here, before `ReadFile`.
                Ok(_) => {}
            }
        }
        let read = self.read_ranges(source).await;
        let read = read.map_err(FetchError::Failed)?;
        self.pieces(read).map_err(FetchError::WrongReply)
    }

    /// The bytes of each range, one after the other.
    async fn read_ranges(&self, source: &ObjectSource) -> VfsResult<Vec<Vec<u8>>> {
        let tree = &self.tree;
        let mut read = Vec::with_capacity(self.ranges.len());
        for range in &self.ranges {
            let bytes = source
                .cas
                .read_file_sized(
                    &source.workspace,
                    &tree.origin_path,
                    &tree.file_id,
                    range.start,
                    Some(range.ask),
                    Some(self.size),
                )
                .await?;
            read.push(bytes);
        }
        Ok(read)
    }

    /// What was `read` for the ranges, if it is what was asked for.
    fn pieces(&self, read: Vec<Vec<u8>>) -> VfsResult<Fetched> {
        let (mut pieces, mut window) = (Vec::new(), None);
        for (range, bytes) in self.ranges.iter().zip(read) {
            check_reply(&self.tree.origin_path, &bytes, range.want)?;
            let piece = Arc::new(Piece {
                start: range.start,
                bytes,
            });
            if range.windowed {
                window = Some(piece.clone());
            }
            pieces.push(piece);
        }
        Ok(Fetched::Pieces(pieces, window))
    }
}

impl FileState {
    /// `time` is the one that the file showed before a restart, if any.
    pub(super) fn new(tree: TreeFile, time: Option<SystemTime>) -> Self {
        Self::with(Body::Tree(tree), time)
    }

    /// A file that is not as in the tree.
    pub(super) fn local(file: LocalFile) -> Self {
        Self::with(Body::Local(Box::new(file)), None)
    }

    fn with(body: Body, time: Option<SystemTime>) -> Self {
        Self {
            inner: NodeState::new(
                "file",
                Inner {
                    body,
                    version: 0,
                    replaced: CancellationToken::new(),
                    time,
                    recorded: time,
                    opens: 0,
                    pieces: Vec::new(),
                    window: None,
                    content: Arc::new(Content::Unasked),
                    read_end: 0,
                    failed: None,
                    fetching: Arc::default(),
                },
            ),
        }
    }

    /// The tree entry the content comes from. Fails if it is in the state
    /// directory.
    pub fn tree_file(&self) -> VfsResult<TreeFile> {
        let changed = || VfsError::internal("the file is not as in the tree");
        self.lock()?.tree().cloned().ok_or_else(changed)
    }

    /// Asks jj-daemon for the size, unless it is known by now. An answer for
    /// content that was replaced meanwhile is dropped, a failure too: the
    /// caller asks the core again and finds what is missing then.
    pub(super) fn fetch_size(&self, source: &RequestSource<'_>) -> VfsResult<()> {
        let (tree, version, replaced) = {
            let inner = self.lock()?;
            match inner.tree() {
                Some(tree) if tree.size.is_none() => {
                    (tree.clone(), inner.version, inner.replaced.clone())
                }
                _ => return Ok(()),
            }
        };
        let stat = source
            .cas
            .stat_file(&source.workspace, &tree.origin_path, &tree.file_id);
        let Some(size) = source.fetch(&replaced, stat)? else {
            return Ok(());
        };
        let mut inner = self.lock()?;
        if inner.version == version
            && let Body::Tree(tree) = &mut inner.body
            && tree.size.is_none()
        {
            tree.size = Some(size?);
        }
        Ok(())
    }

    /// What a read of `len` bytes at `offset` needs first. Fails at once while
    /// the failure of an earlier fetch stands.
    pub(super) fn plan_read(&self, offset: u64, len: usize) -> VfsResult<ReadPlan> {
        let inner = self.lock()?;
        let Some(tree) = inner.tree() else {
            return Ok(ReadPlan::Local(Vec::new()));
        };
        let Some(size) = tree.size else {
            return Ok(ReadPlan::Size);
        };
        let (local, ranges) = inner.find(offset, len, size);
        if ranges.is_empty() || matches!(*inner.content, Content::File { .. }) {
            return Ok(ReadPlan::Local(local));
        }
        if let Some((error, until)) = &inner.failed
            && Instant::now() < *until
        {
            return Err(error.clone());
        }
        Ok(ReadPlan::Content(ContentFetch {
            tree: tree.clone(),
            size,
            version: inner.version,
            replaced: inner.replaced.clone(),
            offset,
            len,
            ask_descriptor: is_large(size) && matches!(*inner.content, Content::Unasked),
            ranges,
            local,
        }))
    }

    /// Fetches what the read of `plan` lacks by the time it is its turn, and
    /// returns the pieces that the read has to hold until the core has served
    /// it.
    ///
    /// The wait for another fetch has no deadline of its own. That fetch has
    /// (see [`super::workspace`]), and when it misses it, that failure stands
    /// for all who waited. One that was cancelled or panicked leaves nothing,
    /// so the next read fetches.
    ///
    /// Fetches nothing if the read is not `wanted` any more by then: its handle
    /// is closed, though others may be open. The core refuses the handle.
    pub(super) fn fetch_content(
        &self,
        plan: ContentFetch,
        source: &RequestSource<'_>,
        wanted: impl Fn() -> bool,
    ) -> VfsResult<Vec<Arc<Piece>>> {
        let fetching = Arc::clone(&self.lock()?.fetching);
        let _alone = source.alone(&fetching)?;
        if !wanted() {
            return Ok(Vec::new());
        }
        let version = plan.version;
        let plan = match self.plan_read(plan.offset, plan.len)? {
            ReadPlan::Local(pieces) => return Ok(pieces),
            // Of other content, whose fetches wait for each other.
            ReadPlan::Size => return Ok(Vec::new()),
            ReadPlan::Content(plan) if plan.version != version => return Ok(Vec::new()),
            ReadPlan::Content(plan) => plan,
        };
        let Some(fetched) = source.fetch(&plan.replaced, plan.run(source, wanted))? else {
            return Ok(Vec::new());
        };
        let mut inner = self.lock()?;
        if inner.version != plan.version {
            // Of other content, a failure too.
            return Ok(Vec::new());
        }
        let keep = inner.opens > 0;
        let unasked = matches!(*inner.content, Content::Unasked);
        let mut local = plan.local;
        match fetched {
            Ok(None) => {}
            Ok(Some(Fetched::Descriptor(file, _slot))) => {
                if keep && unasked {
                    inner.content = Arc::new(Content::File { file, _slot });
                }
            }
            Ok(Some(Fetched::Pieces(pieces, window))) => {
                if keep && window.is_some() {
                    inner.window = window;
                }
                // Asked and answered without a descriptor.
                if keep && unasked && is_large(plan.size) {
                    inner.content = Arc::new(Content::ReadFile);
                }
                inner.add(&pieces);
                local.extend(pieces);
            }
            Err(FetchError::WrongReply(error)) => return Err(error),
            Err(FetchError::Failed(error)) => {
                // A cancelled fetch says nothing about the content.
                if keep && error.kind() != VfsErrorKind::Cancelled {
                    inner.failed = Some((error.clone(), Instant::now() + FAILURE_HOLD));
                }
                return Err(error);
            }
        }
        Ok(local)
    }

    /// Gives the file other content, as a checkout will.
    #[cfg(test)]
    pub(super) fn replace(&self, tree: TreeFile) {
        let mut inner = self.lock().unwrap();
        inner.body = Body::Tree(tree);
        inner.version += 1;
        inner.fetching = Arc::default();
        std::mem::take(&mut inner.replaced).cancel();
        // Changed now, so never the time of the old one, stored or not.
        (inner.time, inner.recorded) = (None, None);
        inner.pieces.clear();
        inner.forget_content();
    }

    /// The time that is not stored yet, if any, and the entry it is for. Call
    /// [`Self::time_recorded`] once it is.
    pub(super) fn time_to_record(&self) -> VfsResult<Option<(TreeFile, SystemTime)>> {
        let inner = self.lock()?;
        let Some(time) = inner.time.filter(|time| inner.recorded != Some(*time)) else {
            return Ok(None);
        };
        Ok(inner.tree().map(|tree| (tree.clone(), time)))
    }

    /// `time` is stored now.
    pub(super) fn time_recorded(&self, time: SystemTime) -> VfsResult<()> {
        self.lock()?.recorded = Some(time);
        Ok(())
    }

    fn lock(&self) -> VfsResult<NodeGuard<'_, Inner>> {
        self.inner.lock()
    }
}

/// The backend of a file inode.
pub(super) struct FileBinding {
    state: Arc<FileState>,
    /// Ends the inode's entry in `InodeStates` when the core drops the inode.
    registration: Registration,
}

impl FileBinding {
    pub(super) fn new(state: Arc<FileState>, registration: Registration) -> Self {
        Self {
            state,
            registration,
        }
    }

    fn lacks(&self, missing: Missing, tree: &TreeFile) -> VfsError {
        NotLocal::error(self.registration.ino(), missing, &tree.origin_path)
    }
}

impl FileBackend for FileBinding {
    fn read(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let offset = u64::try_from(offset)
            .map_err(|_negative| VfsError::invalid_argument("negative read offset"))?;
        let mut inner = self.state.lock()?;
        if buffer.is_empty() {
            return Ok(0);
        }
        let tree = match &inner.body {
            Body::Tree(tree) => tree,
            Body::Local(file) => {
                let offset = usize::try_from(offset)
                    .map_err(|_large| VfsError::invalid_argument("read offset too large"))?;
                return file.read_dirty(offset, buffer);
            }
        };
        let missing = Missing::Content {
            offset,
            len: buffer.len(),
        };
        let Some(size) = tree.size else {
            return Err(self.lacks(missing, tree));
        };
        let Some(rest) = size.checked_sub(offset).filter(|rest| *rest > 0) else {
            return Ok(0);
        };
        // At most the length of the buffer, so it fits.
        let len = (buffer.len() as u64).min(rest) as usize;
        let buffer = &mut buffer[..len];
        if !inner.copy(offset, buffer) {
            let content = Arc::clone(&inner.content);
            let Content::File { file, .. } = &*content else {
                return Err(self.lacks(missing, tree));
            };
            let path = tree.origin_path.clone();
            drop(inner);
            let read = file.read_exact_at(buffer, offset);
            inner = self.state.lock()?;
            if let Err(error) = read {
                // Shortened behind jjfsd's back. Later reads do without it.
                if Arc::ptr_eq(&inner.content, &content) {
                    inner.content = Arc::new(Content::ReadFile);
                }
                return Err(VfsError::eio(format!(
                    "cannot read {path} from jj-daemon's cached copy: {error}"
                )));
            }
        }
        inner.read_end = offset + len as u64;
        Ok(len)
    }

    fn write(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _offset: i64,
        _data: &[u8],
    ) -> VfsResult<u32> {
        Err(read_only())
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let mut inner = self.state.lock()?;
        let tree = match &mut inner.body {
            Body::Tree(tree) => tree,
            Body::Local(file) => return file.dirty_attr(context.clock),
        };
        let Some(size) = tree.size else {
            return Err(self.lacks(Missing::Size, tree));
        };
        let perm = if tree.executable { 0o755 } else { 0o644 };
        let time = *inner.time.get_or_insert_with(|| context.clock.now());
        Ok(BackendAttr {
            size,
            blksize: 4096,
            atime: time,
            mtime: time,
            ctime: time,
            perm,
            kind: FileType::RegularFile,
        })
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(read_only())
    }

    fn open(&mut self, _context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpenResult> {
        if flags.access_mode() != OpenAccessMode::ReadOnly || flags.contains(libc::O_TRUNC) {
            return Err(read_only());
        }
        self.state.lock()?.opens += 1;
        Ok(OpenResult {
            fd: FileDescriptor::Stateless,
            // Nothing invalidates the kernel's pages yet.
            can_cache: false,
        })
    }

    /// The core calls this for each handle.
    fn release(&mut self, _context: &FsContext<'_>, _fd: FileDescriptor) -> VfsResult<()> {
        let mut inner = self.state.lock()?;
        inner.opens = inner.opens.saturating_sub(1);
        if inner.opens == 0 {
            inner.forget_content();
        }
        Ok(())
    }
}
