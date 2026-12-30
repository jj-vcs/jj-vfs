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
//! * **A failure** stands for a second, but only for reads: the kernel tries a
//!   failed one again. A change takes it only if that fetch began while the
//!   change waited. The kernel drops a page of a mapping whose write is
//!   refused, so an error that is out of date would cost what was stored.
//! * **What a request fetched is its own.** Each fetched [`Piece`] belongs to
//!   the request, and the file refers to it weakly. So a read finds its bytes
//!   also when another one replaced the window meanwhile, and a request that
//!   ends leaves nothing.
//! * **The first change** of a file of the tree needs what it keeps of the
//!   content (see [`super::change`]). Then `FileState::begin` writes the record
//!   into the index, before the file has a changed byte. So no answer promises
//!   more than a restart finds. If the record can't be written, the change is
//!   refused and the file stays as it is. From then on the file is a
//!   [`LocalFile`] with its bytes in the state directory, and needs no
//!   jj-daemon.
//! * **Not a change:** times, and mode bits other than the executable ones. jj
//!   records neither, so they stay in memory, as in the default jjfsd.
//! * **An ignored file** may be lent to the kernel while it is open, which then
//!   reads and writes the bytes file itself (see [`crate::local_file`]). The
//!   last close ends that, whoever had it lent.
//! * Without a state directory every change fails with `EROFS`.
//!
//! [`InodeStates::file`]: super::InodeStates::file

use std::cell::Cell;
use std::ops::DerefMut;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::FileBackend;
use core_vfs::core_vfs::backends::FileDescriptor;
use core_vfs::core_vfs::backends::OpenResult;
use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenAccessMode;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs_reimpl::types::INodeNo;
use tokio_util::sync::CancellationToken;

use super::Missing;
use super::NotLocal;
use super::answers::settle_doubt;
use super::change::ChangeFetch;
use super::change::Kept;
use super::change::Prepared;
use super::inode_states::InodeStates;
use super::inode_states::Registration;
use super::order::Held;
use super::order::NodeGuard;
use super::order::NodeState;
use super::order::Rank;
use super::read_only;
use super::workspace::ObjectSource;
use super::workspace::RequestSource;
use crate::cas::FileId;
use crate::classify::RuleCell;
use crate::classify::index_error;
use crate::content::Content;
use crate::content::FAILURE_HOLD;
use crate::content::FetchRange;
use crate::content::HANDOFF_MIN_BYTES;
use crate::content::HoldSlot;
use crate::content::check_reply;
use crate::content::copy_from_window;
use crate::content::fetch_range;
use crate::content::usable;
use crate::local_file::JjFileState;
use crate::local_file::LocalChanges;
use crate::local_file::LocalFile;
use crate::mode_store::ModeStore;
use crate::overlay::Overlay;
use crate::overlay_index::PersistKind;
use crate::snapshot::join_path;

mod checkout;
#[cfg(test)]
mod tests;

/// The offset of a write that goes to the end of the file. The core hands an
/// offset on as it is, and has no word for an append. Only under its inode lock
/// can nothing move the end between the look at it and the write. No file is
/// that long.
pub(super) const AT_THE_END: u64 = i64::MAX as u64;

thread_local! {
    /// Where the last write of this thread ended, or began if it was refused.
    /// The core calls the file on the thread of the request, and its answer has
    /// no room for this. In the file, another write could take its place before
    /// anybody has looked.
    static WRITTEN_TO: Cell<Option<u64>> = const { Cell::new(None) };
}

/// See [`WRITTEN_TO`]. `None` if no write of this thread has got that far since
/// the last call.
pub(super) fn take_written_to() -> Option<u64> {
    WRITTEN_TO.take()
}

/// As a write leaves it that panics before anybody has looked.
#[cfg(test)]
pub(super) fn leave_written_to(place: u64) {
    WRITTEN_TO.set(Some(place));
}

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
    /// Held across a call of the core by who hands something past it, see
    /// [`Self::hand_mode`].
    turn: Mutex<()>,
}

struct Inner {
    /// Clean for as long as the content is the tree's.
    file: LocalFile,
    /// Counts the times that `file` got other content or stopped being clean.
    /// What was fetched for one version is never used for another.
    version: u64,
    /// Fires when `version` changes. Made for the first fetch, as `fetching`,
    /// and both go with the last close, or with the fetch of the size if the
    /// file is not open, unless a request has `fetching`: only such a one waits
    /// for this. There can be very many files.
    replaced: Option<CancellationToken>,
    /// What some running request has fetched for the first change.
    prepared: Weak<Prepared>,
    /// The mode of the last `chmod`, with the bits that the core drops. Each
    /// one hands its own before it asks the core.
    asked_mode: Option<u16>,
    /// The directory it is in, and its name there. For an ignored file with
    /// several names it is one of them, or one it had.
    place: (InodeId, String),
    /// It has lost its last name. Nothing is recorded for its path any more,
    /// which may be another file's.
    unlinked: bool,
    /// Open handles. Without one, no content is kept.
    opens: usize,
    /// Somebody has read or written it, so the kernel may have pages of it.
    has_pages: bool,
    /// Every piece that somebody still holds: a running request, or `window`.
    pieces: Vec<Weak<Piece>>,
    /// Keeps the window for the next reads.
    window: Option<Arc<Piece>>,
    /// The descriptor of a large file. Shared, so that a read from it does not
    /// hold the lock.
    content: Arc<Content>,
    /// Where the last read ended: one that goes on there gets a whole window.
    read_end: u64,
    /// The last fetch failed. In a box, as hardly any file has one.
    failed: Option<Box<Failure>>,
    /// How many fetches have begun, so the number of the last one.
    fetches: u64,
    /// Held by the one read that fetches bytes of this version.
    fetching: Option<Arc<tokio::sync::Mutex<()>>>,
}

struct Failure {
    error: VfsError,
    /// Until then it stands for reads: the kernel tries a failed one again.
    until: Instant,
    /// The number of the fetch.
    fetch: u64,
}

/// When a change came: the number of the last fetch by then.
#[derive(Clone, Copy)]
pub(super) struct Came(u64);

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
    /// The one of a first plan, made before the request has `fetching`, may be
    /// dropped by the file and then never fires. Nobody waits for that one:
    /// [`FileState::fetch_content`] plans again once it has its turn.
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

/// What a change needs before the core can make it.
pub(super) enum ChangePlan {
    /// Nothing, for as long as this is held.
    Ready(Option<Arc<Prepared>>),
    Size,
    Content(ChangeFetch),
}

/// The mode of a `chmod`, until the core has passed on its part of it.
pub(super) struct HandedMode<'a> {
    _turn: MutexGuard<'a, ()>,
    _held: Held,
}

impl<'a> HandedMode<'a> {
    /// Waits for `turn`, the one of the file or directory. The caller stores
    /// the mode then.
    pub(super) fn begin(turn: &'a Mutex<()>) -> Self {
        let held = Held::take(Rank::Turn);
        // Guards nothing itself.
        let turn = turn.lock().unwrap_or_else(PoisonError::into_inner);
        Self {
            _turn: turn,
            _held: held,
        }
    }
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

pub(super) enum FetchError {
    /// jj-daemon could not fetch the content.
    Failed(VfsError),
    /// It answered, but with something else than what was asked for, or there
    /// is no room for it. The next request may have better luck at once.
    NotKept(VfsError),
}

impl Inner {
    /// The entry of the tree whose content this is; `None` once changed.
    fn tree(&self) -> Option<TreeFile> {
        match self.file.state() {
            JjFileState::Clean {
                file_id,
                origin_path,
            } => Some(TreeFile {
                file_id: file_id.clone(),
                origin_path: origin_path.clone(),
                executable: self.file.executable(),
                size: self.file.size,
            }),
            JjFileState::Dirty { .. } => None,
        }
    }

    /// The failure of the last fetch, while it stands. For reads only.
    fn standing(&self) -> VfsResult<()> {
        match &self.failed {
            Some(failure) if Instant::now() < failure.until => Err(failure.error.clone()),
            _ => Ok(()),
        }
    }

    /// The failure of a fetch that began after a change `came`, and that it has
    /// waited for. Without this each of many changes would wait for a deadline
    /// of its own. An older one it must not take: jj-daemon may be back, and
    /// the kernel drops a page of a mapping whose write is refused.
    fn failed_since(&self, came: Came) -> VfsResult<()> {
        match &self.failed {
            Some(failure) if failure.fetch > came.0 => Err(failure.error.clone()),
            _ => Ok(()),
        }
    }

    /// Begins a fetch: its number.
    fn begin_fetch(&mut self) -> u64 {
        self.fetches += 1;
        self.fetches
    }

    /// Keeps the failure of `fetch` for those who ask next. A cancelled one
    /// says nothing about the content.
    fn failed(&mut self, fetch: u64, error: &VfsError) {
        if self.opens > 0 && error.kind() != VfsErrorKind::Cancelled {
            self.fail_waits(fetch, error.clone());
        }
    }

    fn fail_waits(&mut self, fetch: u64, error: VfsError) {
        self.failed = Some(Box::new(Failure {
            error,
            until: Instant::now() + FAILURE_HOLD,
            fetch,
        }));
    }

    /// Whether a checkout has moved the file since `tree`. If a fetch for the
    /// old path has failed, jj-daemon may have looked at the path, so nobody
    /// gets that error: the caller asks the core again, and then jj-daemon at
    /// the new path. An answer is good for both.
    fn has_moved_since(&self, tree: &TreeFile) -> bool {
        self.tree()
            .is_some_and(|now| now.origin_path != tree.origin_path)
    }

    /// The content is another one now, so nothing that was fetched counts, nor
    /// what is being fetched.
    fn content_replaced(&mut self) {
        self.version += 1;
        self.fetching = None;
        if let Some(replaced) = self.replaced.take() {
            replaced.cancel();
        }
        self.pieces.clear();
        self.forget_content();
    }

    fn replaced(&mut self) -> CancellationToken {
        self.replaced.get_or_insert_default().clone()
    }

    fn fetching(&mut self) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(self.fetching.get_or_insert_default())
    }

    /// Drops what only fetches need, if the file is not open and no request
    /// has `fetching`.
    fn drop_unneeded(&mut self) {
        if self.opens == 0 && !self.is_awaited() {
            self.fetching = None;
            self.replaced = None;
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
        self.content = Content::unasked();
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
            Ok(_) | Err(FetchError::NotKept(_)) => None,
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
        self.pieces(read).map_err(FetchError::NotKept)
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
    /// `time` is the one that the file showed before a restart, if any. It
    /// shows the mode on record in `modes` for its path and content, if any.
    pub(super) fn new(
        tree: TreeFile,
        time: Option<SystemTime>,
        modes: Option<&ModeStore>,
        dir: InodeId,
    ) -> Self {
        let name = tree
            .origin_path
            .rsplit_once('/')
            .map_or(&*tree.origin_path, |(_, name)| name);
        let place = (dir, name.to_owned());
        let mut file = clean(tree);
        if let Some(time) = time {
            file.remember_time(time);
        }
        if let Some(modes) = modes {
            file.adopt_mode(modes);
        }
        Self::local(file, place.0, &place.1)
    }

    /// A file that may be not as in the tree.
    pub(super) fn local(file: LocalFile, dir: InodeId, name: &str) -> Self {
        Self {
            turn: Mutex::default(),
            inner: NodeState::new(
                "file",
                Inner {
                    file,
                    version: 0,
                    replaced: None,
                    prepared: Weak::new(),
                    asked_mode: None,
                    place: (dir, name.to_owned()),
                    unlinked: false,
                    opens: 0,
                    has_pages: false,
                    pieces: Vec::new(),
                    window: None,
                    content: Content::unasked(),
                    read_end: 0,
                    failed: None,
                    fetches: 0,
                    fetching: None,
                },
            ),
        }
    }

    /// The tree entry the content comes from. Fails if it is in the state
    /// directory.
    pub fn tree_file(&self) -> VfsResult<TreeFile> {
        let changed = || VfsError::internal("the file is not as in the tree");
        self.lock()?.tree().ok_or_else(changed)
    }

    /// Asks jj-daemon for the size, unless it is known by now. An answer for
    /// content that was replaced meanwhile is dropped, a failure too: the
    /// caller asks the core again and finds what is missing then.
    pub(super) fn fetch_size(&self, source: &RequestSource<'_>) -> VfsResult<()> {
        let result = self.ask_size(source);
        // `ls -l` asks for the size of files that nobody opens, so no close
        // comes that would do this.
        self.lock()?.drop_unneeded();
        result
    }

    fn ask_size(&self, source: &RequestSource<'_>) -> VfsResult<()> {
        // Held to say that this waits, see `end_waits`.
        let (tree, version, replaced, came, _waits) = {
            let mut inner = self.lock()?;
            let (waits, came) = (inner.fetching(), Came(inner.fetches));
            match inner.tree() {
                Some(tree) if tree.size.is_none() => {
                    (tree, inner.version, inner.replaced(), came, waits)
                }
                _ => return Ok(()),
            }
        };
        let stat = source
            .cas
            .stat_file(&source.workspace, &tree.origin_path, &tree.file_id);
        let Some(size) = source.fetch(&replaced, stat)? else {
            // If a checkout has ended this, asking again would hold it up
            // again.
            return self.lock()?.failed_since(came);
        };
        let mut inner = self.lock()?;
        if inner.version == version && inner.file.size.is_none() {
            match size {
                Err(_) if inner.has_moved_since(&tree) => {}
                size => inner.file.size = Some(size?),
            }
        }
        Ok(())
    }

    /// What a read of `len` bytes at `offset` needs first. Fails at once while
    /// the failure of an earlier fetch stands.
    pub(super) fn plan_read(&self, offset: u64, len: usize) -> VfsResult<ReadPlan> {
        let mut inner = self.lock()?;
        let Some(tree) = inner.tree() else {
            return Ok(ReadPlan::Local(Vec::new()));
        };
        let Some(size) = tree.size else {
            inner.standing()?;
            return Ok(ReadPlan::Size);
        };
        let (local, ranges) = inner.find(offset, len, size);
        if ranges.is_empty() || matches!(*inner.content, Content::File { .. }) {
            return Ok(ReadPlan::Local(local));
        }
        inner.standing()?;
        Ok(ReadPlan::Content(ContentFetch {
            tree,
            size,
            version: inner.version,
            replaced: inner.replaced(),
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
        let fetching = self.lock()?.fetching();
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
        let fetch = self.lock()?.begin_fetch();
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
            Err(_) if inner.has_moved_since(&plan.tree) => {}
            Err(FetchError::NotKept(error)) => return Err(error),
            Err(FetchError::Failed(error)) => {
                inner.failed(fetch, &error);
                return Err(error);
            }
        }
        Ok(local)
    }

    /// Take it when a change comes, before it waits for anything.
    pub(super) fn now(&self) -> VfsResult<Came> {
        Ok(Came(self.lock()?.fetches))
    }

    /// What a change needs first that goes on with the first `keep` bytes, or
    /// all for `None`. Fails if a fetch has failed that began after it `came`.
    pub(super) fn plan_change(&self, keep: Option<u64>, came: Came) -> VfsResult<ChangePlan> {
        let mut inner = self.lock()?;
        let Some(tree) = inner.tree() else {
            return Ok(ChangePlan::Ready(None));
        };
        let Some(size) = tree.size else {
            inner.failed_since(came)?;
            return Ok(ChangePlan::Size);
        };
        let kept = Kept::of(keep, tree.size);
        let prepared = inner.prepared.upgrade();
        if let Some(prepared) = prepared.filter(|it| it.serves(inner.version, kept)) {
            return Ok(ChangePlan::Ready(Some(prepared)));
        }
        inner.failed_since(came)?;
        Ok(ChangePlan::Content(ChangeFetch {
            tree,
            size,
            version: inner.version,
            replaced: inner.replaced(),
            keep,
            kept,
            came,
        }))
    }

    /// Fetches what the change of `plan` needs by the time it is its turn, like
    /// [`Self::fetch_content`], and returns what it has to hold until the core
    /// has made it.
    pub(super) fn fetch_change(
        &self,
        plan: ChangeFetch,
        source: &RequestSource<'_>,
        overlay: &Overlay,
        wanted: impl Fn() -> bool,
    ) -> VfsResult<Option<Arc<Prepared>>> {
        let fetching = self.lock()?.fetching();
        let _alone = source.alone(&fetching)?;
        if !wanted() {
            return Ok(None);
        }
        let version = plan.version;
        let plan = match self.plan_change(plan.keep, plan.came)? {
            ChangePlan::Ready(prepared) => return Ok(prepared),
            ChangePlan::Content(plan) if plan.version == version => plan,
            // Of other content, whose fetches wait for each other.
            ChangePlan::Size | ChangePlan::Content(_) => return Ok(None),
        };
        let fetch = self.lock()?.begin_fetch();
        let Some(fetched) = source.fetch(&plan.replaced, plan.run(source, overlay))? else {
            return Ok(None);
        };
        let mut inner = self.lock()?;
        if inner.version != plan.version {
            return Ok(None);
        }
        match fetched {
            Ok(prepared) => {
                let prepared = Arc::new(prepared);
                inner.prepared = Arc::downgrade(&prepared);
                Ok(Some(prepared))
            }
            Err(_) if inner.has_moved_since(&plan.tree) => Ok(None),
            Err(FetchError::NotKept(error)) => Err(error),
            Err(FetchError::Failed(error)) => {
                inner.failed(fetch, &error);
                Err(error)
            }
        }
    }

    /// Hands `mode` to the backend for the one `chmod` that the caller asks the
    /// core for next: the core drops the bits above `0o777`. One at a time for
    /// each file. Takes no inode lock, so call it before the core.
    pub(super) fn hand_mode(&self, mode: u16) -> VfsResult<HandedMode<'_>> {
        let turn = HandedMode::begin(&self.turn);
        self.lock()?.asked_mode = Some(mode);
        Ok(turn)
    }

    /// A rename gave it the name `name` in `dir`.
    pub(super) fn set_place(&self, dir: InodeId, name: &str) -> VfsResult<()> {
        let mut inner = self.lock()?;
        inner.place = (dir, name.to_owned());
        // Its time is not that of its old path, whoever is there.
        inner.file.set_moved();
        Ok(())
    }

    /// The directory it is in, and its name there.
    pub(super) fn place(&self) -> VfsResult<(InodeId, String)> {
        Ok(self.lock()?.place.clone())
    }

    pub(super) fn unlink(&self) -> VfsResult<()> {
        self.lock()?.unlinked = true;
        Ok(())
    }

    pub(super) fn is_unlinked(&self) -> VfsResult<bool> {
        Ok(self.lock()?.unlinked)
    }

    /// Deletes the bytes of a removed file that nobody can get to.
    pub(super) fn delete_bytes(&self) -> VfsResult<()> {
        self.lock()?.file.discard_unreachable_staging();
        Ok(())
    }

    /// Makes this the file whose rules are in `cell`.
    pub(super) fn attach_rules(&self, cell: Arc<RuleCell>) -> VfsResult<()> {
        self.lock()?.file.attach_rules(cell);
        Ok(())
    }

    /// The local file, for a snapshot. It may move the bytes, but must leave
    /// the content as it is.
    pub(super) fn locked(&self) -> VfsResult<impl DerefMut<Target = LocalFile>> {
        Ok(self
            .lock()?
            .part(|inner| &inner.file, |inner| &mut inner.file))
    }

    /// Whether the kernel may have pages of it.
    pub(super) fn has_pages(&self) -> VfsResult<bool> {
        Ok(self.lock()?.has_pages)
    }

    /// Fetches all of the content, for a change that may come. It is found for
    /// as long as the result is held. `None` for a changed file, which has it,
    /// and if other content replaced it meanwhile.
    pub(super) fn fetch_all(
        &self,
        source: &RequestSource<'_>,
        overlay: &Overlay,
    ) -> VfsResult<Option<Arc<Prepared>>> {
        let came = self.now()?;
        if let ChangePlan::Size = self.plan_change(None, came)? {
            self.fetch_size(source)?;
        }
        match self.plan_change(None, came)? {
            ChangePlan::Ready(prepared) => Ok(prepared),
            ChangePlan::Content(plan) => self.fetch_change(plan, source, overlay, || true),
            ChangePlan::Size => Ok(None),
        }
    }

    /// The data file of an ignored file for one handle; `None` if it is not
    /// lent, or not open: only the last close ends a loan. See
    /// [`LocalFile::lend`] for `maps`.
    pub(super) fn lend(&self, overlay: &Overlay, maps: bool) -> Option<std::fs::File> {
        let mut inner = self.lock().ok()?;
        if inner.opens == 0 {
            return None;
        }
        inner.file.lend(&RealClock, overlay, maps)
    }

    /// See [`LocalFile::changes_unseen`].
    pub(super) fn changes_unseen(&self) -> bool {
        // Behind a poisoned lock nobody knows.
        self.lock()
            .map_or(true, |inner| inner.file.changes_unseen())
    }

    /// Whether the kernel has it now, so that a new handle is served by the
    /// kernel as well.
    pub(super) fn is_lent(&self) -> VfsResult<bool> {
        Ok(self.lock()?.file.is_lent_now())
    }

    /// The kernel did not take what [`Self::lend`] gave.
    pub(super) fn loan_unused(&self, overlay: &Overlay) {
        // Behind a poisoned lock the file is held until the end, which costs
        // no write.
        if let Ok(mut inner) = self.lock() {
            inner.file.loan_unused(overlay);
        }
    }

    pub(super) fn is_open(&self) -> VfsResult<bool> {
        Ok(self.lock()?.opens > 0)
    }

    /// What an fsync has to flush; `None` for a file of the tree.
    pub(super) fn start_sync(&self) -> VfsResult<Option<std::fs::File>> {
        self.lock()?.file.start_sync()
    }

    /// Panics under the lock.
    #[cfg(test)]
    pub(super) fn poison(self: Arc<Self>) {
        let panics = std::thread::spawn(move || {
            let _inner = self.lock().unwrap();
            panic!("expected by the test");
        });
        panics.join().unwrap_err();
    }

    /// Gives the file other content, as a checkout will.
    #[cfg(test)]
    pub(super) fn replace(&self, tree: TreeFile) {
        let mut inner = self.lock().unwrap();
        // Changed now, so never the time of the old one, stored or not.
        inner.file = clean(tree);
        inner.content_replaced();
    }

    /// The entry that the file can be made from again, with all it shows, or
    /// `None` if something is only here. A new field has to be named: what may
    /// be lost with it, a change above all, must answer `None`.
    /// `modes` has the mode a node made again would take (see [`Self::new`]).
    pub(super) fn made_again_from(&self, modes: Option<&ModeStore>) -> VfsResult<Option<TreeFile>> {
        let inner = self.lock()?;
        let Inner {
            file,
            unlinked,
            opens,
            // The listing it is made from says it.
            place: _,
            // Of a state that goes.
            version: _,
            replaced: _,
            // Only for speed, or gone by the last close.
            pieces: _,
            window: _,
            content: _,
            read_end: _,
            // The kernel has none once it has forgotten the inode.
            has_pages: _,
            // For the answer to that write.
            // The next read finds out.
            failed: _,
            fetches: _,
            fetching: _,
            // Of a request that runs, and so has a reference.
            prepared: _,
            asked_mode: _,
        } = &*inner;
        let on_record = match (file.state(), modes) {
            (
                JjFileState::Clean {
                    file_id,
                    origin_path,
                },
                Some(modes),
            ) => modes.get(origin_path, file_id, file.executable()),
            _ => None,
        };
        let same = *opens == 0 && !unlinked && file.is_as_from_tree(on_record);
        Ok(inner.tree().filter(|_| same))
    }

    /// See [`NodeState::turn_to_store`].
    pub(super) fn turn_to_store(&self) -> MutexGuard<'_, ()> {
        self.inner.turn_to_store()
    }

    /// The time that is not stored yet, if any, and the entry it is for. Call
    /// [`Self::time_recorded`] once it is. Until that none counts as stored: if
    /// the last one is set again meanwhile, it is stored again, too.
    pub(super) fn time_to_record(&self) -> VfsResult<Option<(TreeFile, SystemTime)>> {
        let mut inner = self.lock()?;
        let time = inner.file.time_to_store();
        let Some(time) = time.filter(|_| !inner.unlinked) else {
            return Ok(None);
        };
        Ok(inner.tree().map(|tree| (tree, time)))
    }

    /// `time` is stored now for `stored`. Returns whether that is what the file
    /// still is. Otherwise the stored time must go again.
    pub(super) fn time_recorded(&self, stored: &TreeFile, time: SystemTime) -> VfsResult<bool> {
        let mut inner = self.lock()?;
        let same = !inner.unlinked
            && inner.tree().is_some_and(|tree| {
                tree.file_id == stored.file_id && tree.origin_path == stored.origin_path
            });
        if same {
            inner.file.time_stored(time);
        }
        Ok(same)
    }

    fn lock(&self) -> VfsResult<NodeGuard<'_, Inner>> {
        self.inner.lock()
    }
}

fn clean(tree: TreeFile) -> LocalFile {
    LocalFile::clean(tree.file_id, tree.origin_path, tree.executable, tree.size)
}

/// For the changes of a file whose bytes are all here.
fn nothing_to_fetch(_file: &mut LocalFile, _keep: Option<u64>) -> VfsResult<Vec<u8>> {
    Err(VfsError::internal("a changed file has all its bytes"))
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

    fn lacks(&self, missing: Missing, inner: &Inner) -> VfsError {
        let path = inner.file.origin_path().unwrap_or_default();
        NotLocal::error(self.registration.ino(), missing, path)
    }

    /// Where the changes are. `EROFS` if there can be none.
    fn overlay(&self) -> VfsResult<Arc<Overlay>> {
        let states = self.registration.states();
        let overlay = states.as_deref().and_then(InodeStates::overlay);
        overlay.cloned().ok_or_else(read_only)
    }

    /// Makes a file of the tree a changed one that goes on with the first
    /// `keep` bytes, all for `None`, and shows the mode `perm`, if any. Its
    /// record is in the index before that, so a restart finds the same. On an
    /// error the file is as before.
    fn begin(
        &self,
        inner: &mut Inner,
        overlay: &Overlay,
        keep: Option<u64>,
        perm: Option<u16>,
    ) -> VfsResult<()> {
        let classifier = overlay.classifier();
        let (dir, name) = inner.place.clone();
        // Where it is now. The tree may have it somewhere else.
        let path = if inner.unlinked {
            None
        } else {
            let gone = || VfsError::internal("the directory of a file has no place");
            let above = classifier.dir_path(dir.into()).ok_or_else(gone)?;
            Some(join_path(&above, &name))
        };
        if let Some(path) = &path
            && let Some(states) = self.registration.states()
        {
            // Before the content, which is not held while something else is
            // fetched.
            settle_doubt(&states, overlay, path, (dir, &name))?;
        }
        let kept = Kept::of(keep, inner.file.size);
        let prepared = inner.prepared.upgrade();
        let prepared = match prepared.filter(|it| it.serves(inner.version, kept)) {
            Some(prepared) => prepared,
            None if kept == Kept::First(0) => Arc::new(Prepared::empty(overlay, inner.version)?),
            None => return Err(self.lacks(Missing::Kept { keep }, inner)),
        };
        let mut entry = inner.file.overlay_entry(prepared.path());
        if let Some(perm) = perm {
            entry.perm = Some(perm);
            entry.kind = PersistKind::File {
                executable: perm & 0o111 != 0,
            };
        }
        overlay.test_point("change:kept");
        if let Some(path) = path {
            let ino = INodeNo::from(self.registration.ino());
            let recorded = overlay.record_change((&path, dir.into(), &name), &entry, ino);
            recorded.map_err(|error| index_error(&error))?;
        }
        overlay.test_point("change:recorded");
        let is_cut = kept != Kept::All;
        inner.file.change_to(overlay, prepared.use_up(), is_cut);
        inner.file.own_bytes_by(overlay.classifier_handle());
        inner.content_replaced();
        Ok(())
    }

    /// Writes `perm` into the record of a changed file, which is no ignored
    /// one. Returns the mode there was.
    fn record_mode(&self, inner: &Inner, overlay: &Overlay, perm: u16) -> VfsResult<u16> {
        let entry = inner.file.overlay_entry(inner.file.staging_path()?);
        if !inner.unlinked {
            let recorded = overlay.classifier().record_change_perm(&entry.data, perm);
            recorded.map_err(|error| index_error(&error))?;
        }
        // An entry of a file always has one.
        Ok(entry.perm.unwrap_or(perm))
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
        if inner.file.is_dirty() {
            inner.has_pages = true;
            let offset = usize::try_from(offset)
                .map_err(|_large| VfsError::invalid_argument("read offset too large"))?;
            return inner.file.read_dirty(offset, buffer);
        }
        let missing = Missing::Content {
            offset,
            len: buffer.len(),
        };
        let Some(size) = inner.file.size else {
            return Err(self.lacks(missing, &inner));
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
                return Err(self.lacks(missing, &inner));
            };
            let path = inner.file.origin_path().unwrap_or_default().to_owned();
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
        inner.has_pages = true;
        Ok(len)
    }

    fn write(
        &mut self,
        context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let offset = u64::try_from(offset)
            .map_err(|_negative| VfsError::invalid_argument("negative write offset"))?;
        let overlay = self.overlay()?;
        let mut inner = self.state.lock()?;
        if data.is_empty() {
            return Ok(0);
        }
        if !inner.file.is_dirty() {
            self.begin(&mut inner, &overlay, None, None)?;
        }
        inner.has_pages = true;
        let offset = if offset == AT_THE_END {
            inner.file.dirty_attr(context.clock)?.size
        } else {
            offset
        };
        let fetch = &mut nothing_to_fetch;
        WRITTEN_TO.set(Some(offset));
        let written =
            inner
                .file
                .write_and_keep_time(context.clock, &overlay, offset, data, fetch)?;
        WRITTEN_TO.set(Some(offset + u64::from(written)));
        Ok(written)
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let mut inner = self.state.lock()?;
        if inner.file.is_dirty() {
            return inner.file.shown_attr(context.clock);
        }
        match inner.file.size {
            // The time is stored without this lock, see `record_time`.
            Some(size) => inner.file.clean_attr(size, None, context.clock),
            None => Err(self.lacks(Missing::Size, &inner)),
        }
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        let overlay = self.overlay()?;
        let clock = context.clock;
        let mut inner = self.state.lock()?;
        let perm = perm.map(|perm| inner.asked_mode.unwrap_or(perm));
        let mut changes = LocalChanges {
            size,
            atime,
            mtime,
            ctime,
            perm,
        };
        // The mode to put back into the record if the rest fails.
        let mut mode_was = None;
        let mut is_ignored = false;
        if inner.file.is_dirty() {
            if let Some(perm) = perm {
                is_ignored = inner.file.record_overlay_perm(&overlay, perm)?;
                if !is_ignored {
                    mode_was = Some(self.record_mode(&inner, &overlay, perm)?);
                }
            }
        } else if inner.file.size.is_none() && size != Some(0) {
            return Err(self.lacks(Missing::Size, &inner));
        } else if inner.file.stages(size, perm) {
            let before = inner.file.overlay_entry(Path::new("")).perm;
            // The new bytes file has the length of a cut then, so that nothing
            // of the cut can fail after the record.
            let cut =
                size.filter(|size| *size == 0 || inner.file.size.is_some_and(|old| *size < old));
            self.begin(&mut inner, &overlay, size, perm)?;
            if cut.is_some() {
                changes.size = None;
                changes.mtime = mtime.or_else(|| Some(clock.now()));
            }
            mode_was = perm.and(before);
        }
        // The size first: the mode is in the index already, so only that can
        // fail, and then nothing else may change.
        let has_name = !inner.unlinked;
        let sized = match changes.size.take() {
            Some(_) => {
                let changes = LocalChanges {
                    size,
                    ..Default::default()
                };
                let fetch = &mut nothing_to_fetch;
                inner
                    .file
                    .setattr_recorded(clock, Some(&overlay), changes, fetch, has_name)
            }
            None => Ok(None),
        };
        let changed = sized.and_then(|_| {
            let fetch = &mut nothing_to_fetch;
            inner
                .file
                .setattr_recorded(clock, Some(&overlay), changes, fetch, has_name)
        });
        if changed.is_err() && is_ignored {
            inner.file.unrecord_overlay_perm(&overlay);
        }
        if changed.is_err()
            && let Some(mode) = mode_was
            && let Err(error) = self.record_mode(&inner, &overlay, mode)
        {
            tracing::warn!("a chmod failed, but a restart will show it: {error}");
        }
        match (changed?, inner.file.size) {
            (Some(_), _) => {
                inner.file.forget_kept_time();
                inner.file.shown_attr(clock)
            }
            (None, Some(size)) => inner.file.clean_attr(size, None, clock),
            (None, None) => Err(self.lacks(Missing::Size, &inner)),
        }
    }

    fn open(&mut self, _context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpenResult> {
        let truncates = flags.contains(libc::O_TRUNC);
        if truncates || flags.access_mode() != OpenAccessMode::ReadOnly {
            self.overlay()?;
        }
        if truncates {
            let unsupported = "a file is truncated before it is opened";
            return Err(VfsError::internal(unsupported));
        }
        self.state.lock()?.opens += 1;
        Ok(OpenResult {
            fd: FileDescriptor::Stateless,
            // Nothing invalidates the kernel's pages yet.
            can_cache: false,
        })
    }

    /// The core calls this for each handle.
    fn release(&mut self, context: &FsContext<'_>, _fd: FileDescriptor) -> VfsResult<()> {
        let mut inner = self.state.lock()?;
        inner.opens = inner.opens.saturating_sub(1);
        if inner.opens == 0 {
            if let Ok(overlay) = self.overlay() {
                inner.file.end_loan(context.clock, &overlay);
            }
            inner.forget_content();
            inner.drop_unneeded();
        }
        Ok(())
    }
}
