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

//! A regular file of the workspace tree. Owner: package A5, then A6.
//!
//! * Records its file id, executable bit, size (from the tree entry, or
//!   `CasClient::stat_file` on the first `getattr`, so `stat` reads no content)
//!   and its origin path, which every read passes to jj-daemon.
//! * Clean: holds at most one window of its content, up to `WINDOW_BYTES`
//!   aligned to that size, for sequential reads. A `read` inside the window is
//!   served from it. Any other `read` makes one `ReadFile`: one that starts
//!   where the last read ended (the first at 0 too) fetches the window that
//!   holds its offset, and so does any read of a file no larger than a window
//!   (the whole file, kept while the file is open); any other fetches exactly
//!   its range and keeps the window, since a 4 MiB fetch per random 4 KiB read
//!   costs about ten times more (measured on Linux: 1000 random reads of a 100
//!   MiB file took about 3.7 s with windows, 0.4 s with exact ranges). The last
//!   read position is per file, not per handle: two readers interleaving on one
//!   file fall back to exact ranges (slower, never wrong). A first read at 0
//!   fetches a whole window even if only a header is read (up to 4 MiB once per
//!   open). The fetch that reaches the end asks for one byte more, so a longer
//!   file shows (`EIO`, as a reply of any other length). `release`, `retire`,
//!   `become_overlay` and `make_dirty` drop the window. A range is verified
//!   only by a jj-daemon that verifies the whole file before serving it (from
//!   its cache or a transient download); an older one verifies only a read from
//!   0 that covers the whole file.
//! * A `ReadFile` of a clean file whose size is known runs without the store
//!   lock (`read_fetch`, see `core_vfs_reimpl::locking`), except while the
//!   descriptor below is held or unasked (then asking for it runs without the
//!   lock instead). Its bytes are kept, as the window or for the one read, only
//!   if the file is still clean with the same file id, origin path and size
//!   when the lock is taken again; otherwise the read runs under the lock as
//!   before (a write made the file dirty, a checkout gave it other content).
//!   Two readers of one file may fetch the same window; the last one kept wins.
//! * Clean and larger than `HANDOFF_MIN_BYTES`: the first read asks jj-daemon
//!   once for an open, read-only descriptor of the file in its content cache
//!   (`CasClient::open_content`), holding one of the overlay's slots for open
//!   files (see `Overlay::take_hold_slot`), and then serves every read with
//!   `pread` on it, no `ReadFile`, no window. When the size is known, the slot
//!   and the descriptor are asked for without the store lock, as the `ReadFile`
//!   above (jj-daemon may download the whole file first), and the answer is
//!   kept under the lock only if the file is still clean with the same file id,
//!   size and origin path and no other read answered first (with a descriptor,
//!   or with no descriptor and a `ReadFile` reply that was kept); otherwise the
//!   descriptor closes, the slot is given back, and the read runs under the
//!   lock as before. Without a usable descriptor, the same unlocked fetch makes
//!   the read's `ReadFile` too, kept under the `ReadFile` rule above unless
//!   another read kept a descriptor first; only a reply kept by that rule
//!   settles the file on `ReadFile`. Two readers asking at once hold two slots
//!   until one answer is dropped. The descriptor must be a regular file of the
//!   known size opened read-only. Without a slot, a descriptor or a check, once
//!   a `ReadFile` succeeded (under the lock too: a failed one leaves the
//!   descriptor to be asked for again), the file reads through windows until
//!   the answer is dropped; a failed `pread` fails that read with `EIO` and the
//!   file reads through windows after it. The answer is dropped, and the slot
//!   given back, wherever the window is. The descriptor keeps the bytes
//!   readable after jj-daemon evicts them, so they take disk outside
//!   jj-daemon's cache budget until it closes: at most the overlay's
//!   `max_held_files` descriptors (a quarter of the soft limit on open files)
//!   times the size of the files they hold, since nothing bounds their bytes.
//! * A fetch from jj-daemon that fails (`ReadFile`, or the descriptor when
//!   jj-daemon could not fetch the content) fails its read, and for
//!   `FAILURE_HOLD` (1 s) every read of the file that would ask jj-daemon again
//!   fails at once with the same error: the kernel retries a failed read at
//!   once, which would otherwise wait for the content a second time. Reads from
//!   the window or a held descriptor go on; a read after that time asks again,
//!   for the descriptor too. A fetch that succeeds clears the failure of one
//!   that started before it, and a fetch that fails after a later one succeeded
//!   is not remembered (`Fetches`), since unlocked fetches may end in any
//!   order.
//! * `copy_for_overlay` and `become_overlay` turn the file, in place, into an
//!   overlay entry (see `checkout`): same inode, so open handles go on.
//! * On the first write, truncate or change of the executable bit, the content
//!   moves to a staging file, which then serves every read and write (see
//!   `write`).
//! * FUSE passthrough: an overlay file (never a tree file, a dirty file or a
//!   rule file) offers its data file to the kernel, which then writes to it
//!   without jjfsd seeing any write. Never lose such a write: from the offer
//!   until the inode's last `release` the file is *held* in the classifier and
//!   stays an overlay file whatever its class would otherwise become (a rule
//!   change, a rename out of an ignored directory, a checkout that tracks its
//!   path), so no snapshot pins or uploads bytes that keep changing and no
//!   checkout retires them; the last release announces a file whose change
//!   waited. While held, size and times are the open data file's (never earlier
//!   than jjfsd showed before), and the release keeps them as jjfsd's record. A
//!   refused offer is undone completely.
//! * A mapping made through passthrough outlives the handle, so a data file
//!   ever lent (`lent`) may change behind jjfsd for the rest of its life: it is
//!   digested (content) when pinned, a checkout keeps it dirty when it changed
//!   since, its pin is a copy, and it is set aside in `lost-` where it would be
//!   deleted by a retire. A restart does not end mappings, so a file restored
//!   from the index counts as lent if its state directory ever lent a data file
//!   (the `lent` marker file, written before the first offer reaches the kernel
//!   and removed again if every offer of that run was refused); on a state
//!   directory that never did, restored files are as any others. Cost: a lent
//!   file is digested, copied and digested again under the store lock when
//!   pinned, so one large lent file (a build directory that stops being
//!   ignored) delays every other request for as long as that takes. A store
//!   through a mapping after the last release sends no dirty signal; the next
//!   snapshot or checkout finds it by content.

use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::FileDescriptor;
use core_vfs_reimpl::backends::ReadFetch;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::BackingFile;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;

use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::WorkspaceRef;
use crate::classify::RuleCell;

mod write;

/// The most content a clean file holds: one window, aligned to this size.
/// Each `ReadFile` has a fixed cost (about 0.85 ms, measured on Linux), so a
/// larger window means fewer calls for a large read; 4 MiB bounds what each
/// open clean file holds.
const WINDOW_BYTES: u64 = 4 << 20;

/// A clean file larger than this reads through jj-daemon's descriptor.
/// Measured on Linux against 4 MiB: the first read of a 1 MiB file took a
/// median 0.7 ms instead of 2.0 ms; files of 64 KiB and under did not change.
const HANDOFF_MIN_BYTES: u64 = 512 << 10;

/// How long a clean file remembers that jj-daemon failed to fetch its
/// content: the kernel retries a failed read at once (a second `FUSE_READ`
/// of the same page), and that retry fails with the same error instead of
/// waiting for the content again. Short, so the failure can't outlive its
/// cause: a read after it asks jj-daemon again.
const FAILURE_HOLD: Duration = Duration::from_secs(1);

/// The fetches of a clean file's content from jj-daemon, numbered as they
/// start (under the store lock, though some finish without it): the last
/// failure, which stands for `FAILURE_HOLD`, and the last success. A failure
/// is remembered only if no fetch that started later succeeded, and a
/// success clears a failure of a fetch that started before it, so that
/// fetches finishing out of order never leave an older failure standing.
#[derive(Default)]
struct Fetches {
    /// The number of the last fetch started.
    started: u64,
    /// The number of the latest fetch that succeeded.
    succeeded: u64,
    /// The latest failure: its error, until when it stands, and its number.
    failed: Option<(VfsError, Instant, u64)>,
}

impl Fetches {
    /// Starts a fetch: its number.
    fn start(&mut self) -> u64 {
        self.started += 1;
        self.started
    }

    /// Fetch `fetch` failed with `error`: remembered for `FAILURE_HOLD`
    /// unless a later fetch succeeded or failed already. Returns `error`.
    fn failed(&mut self, fetch: u64, error: VfsError) -> VfsError {
        let latest = self
            .failed
            .as_ref()
            .is_none_or(|(_, _, last)| fetch > *last);
        if fetch > self.succeeded && latest {
            self.failed = Some((error.clone(), Instant::now() + FAILURE_HOLD, fetch));
        }
        error
    }

    /// Fetch `fetch` succeeded: clears a failure of an earlier fetch.
    fn succeeded(&mut self, fetch: u64) {
        self.succeeded = self.succeeded.max(fetch);
        if self
            .failed
            .as_ref()
            .is_some_and(|(_, _, last)| *last < fetch)
        {
            self.failed = None;
        }
    }

    /// The failure that stands, if any.
    fn standing(&self) -> Option<VfsError> {
        self.failed
            .as_ref()
            .filter(|(_, until, _)| Instant::now() < *until)
            .map(|(error, _, _)| error.clone())
    }
}

/// What a clean file larger than `HANDOFF_MIN_BYTES` knows of jj-daemon's
/// descriptor of its content.
enum Content {
    /// Not asked since the file was opened, or since its content changed.
    Unasked,
    /// The descriptor, and the slot it holds until it closes.
    File {
        file: std::fs::File,
        _slot: HoldSlot,
    },
    /// No descriptor: read with `ReadFile` until the answer is dropped.
    ReadFile,
}

/// One of the overlay's slots for open files, given back when dropped.
struct HoldSlot(Arc<crate::overlay::Overlay>);

impl HoldSlot {
    fn take(context: &FsContext<'_>) -> Option<Self> {
        let overlay = context.extensions.get::<Arc<crate::overlay::Overlay>>()?;
        overlay.take_hold_slot().then(|| Self(Arc::clone(overlay)))
    }
}

impl Drop for HoldSlot {
    fn drop(&mut self) {
        self.0.give_back_hold_slot();
    }
}

/// Whether jj-daemon's descriptor can serve a clean file of `size` bytes:
/// a regular file of that length, open read-only (not `O_PATH`, which can't
/// be read).
fn usable(file: &std::fs::File, size: u64) -> bool {
    use rustix::fs::OFlags;
    #[cfg(target_os = "linux")]
    let path_only = OFlags::PATH;
    #[cfg(not(target_os = "linux"))]
    let path_only = OFlags::empty();
    let read_only = rustix::fs::fcntl_getfl(file).is_ok_and(|flags| {
        flags & OFlags::ACCMODE == OFlags::RDONLY && !flags.intersects(path_only)
    });
    read_only
        && file
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == size)
}

/// Where a file's content is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JjFileState {
    /// Unchanged since the tree it came from.
    Clean {
        file_id: FileId,
        origin_path: String,
    },
    /// Changed locally; the content is in a staging file. `generation` is the
    /// workspace counter of the last mutation.
    Dirty { staging: PathBuf, generation: u64 },
}

/// A regular file of the workspace.
pub struct JjFile {
    state: JjFileState,
    executable: bool,
    /// Known size, if any (from the tree entry or `stat_file`).
    size: Option<u64>,
    /// A clean file's window: its first byte and its content (see the module
    /// docs).
    window: Option<(u64, Vec<u8>)>,
    /// A clean file larger than `HANDOFF_MIN_BYTES`: whether jj-daemon handed
    /// over a descriptor of its content (see the module docs).
    content: Content,
    /// A clean file: the last failure to fetch its content, from `ReadFile`
    /// or the descriptor, which fails reads that would ask again until it
    /// is `FAILURE_HOLD` old (see the module docs).
    fetches: Fetches,
    /// Where the last read of a clean file ended: a read that starts here is
    /// sequential and fetches a window.
    read_end: u64,
    /// Synthetic timestamp for every time field: the one the overlay's
    /// `CleanTimes` remembers for this path and content, else the clock at the
    /// first `getattr`; then fixed.
    time: Option<SystemTime>,
    /// The mtime last handed to `CleanTimes`, so a changed one (a `touch`, a
    /// committed edit) is recorded once and a stat costs nothing more.
    recorded: Option<SystemTime>,
    /// Set when the content changed here (a dirty file committed, a checkout
    /// with new content): the time is the clock, whatever `CleanTimes` holds.
    fresh_time: bool,
    /// A rename moved the clean file away from `origin_path`: its time is
    /// not recorded for that path (a new file may stand there), until a
    /// checkout retires it at its new path. `CleanTimes` also remembers the
    /// moved-away paths, which covers symlinks and what is below a renamed
    /// directory; but a checkout can drop a path from that set while this file
    /// still stands elsewhere, so the flag is kept for this one file.
    moved: bool,
    /// Local changes to attributes, and the upload pin (package A6).
    local: write::LocalAttrs,
    /// The inode, for an overlay file: whether it is still one is the
    /// classifier's answer for this inode.
    overlay_ino: Option<INodeNo>,
    /// For a file made as an overlay file: the classifier, which deletes its
    /// bytes only once the index no longer records them on disk.
    bytes_owner: Option<Arc<crate::classify::Classifier>>,
    /// The bytes file already handed to `bytes_owner` for deletion: never
    /// handed twice, since by a later cleanup another inode may use it (a
    /// further name of the file restored after a restart).
    handed_over: Option<PathBuf>,
    /// Where this file's bytes are, when it is a directory's `.gitignore`;
    /// kept current so the classifier can read the rules (see `classify`).
    rules: Option<Arc<RuleCell>>,
    /// While the kernel may write to the overlay file directly (FUSE
    /// passthrough, see `backing_file`): the open data file. Its metadata, not
    /// this node's record, is the size and the times, and it keeps answering
    /// when the path moves (a checkout sets the file aside in `lost-`).
    held: Option<std::fs::File>,
    /// Offers of the data file not yet reported unused; the file stops being
    /// held when the last one is (the kernel refused the file) or at release.
    offers: usize,
    /// What the offers of the current hold change, to put back if the kernel
    /// refuses them all.
    undo: Option<write::OfferUndo>,
    /// The data file was lent to the kernel at some time (or may have been: a
    /// file restored after a restart by a state directory that lent files). A
    /// mapping made through passthrough outlives every handle (the kernel keeps
    /// the backing file mapped), so such a file may change behind jjfsd for the
    /// rest of its life: it is digested when pinned, a checkout keeps it dirty
    /// if its content changed since, it is copied (never hard-linked) into a
    /// pin and never replaced, and where it would be deleted it is set aside in
    /// `lost-`.
    lent: bool,
    /// The state of the data file when jjfsd last looked at it, for a lent
    /// file.
    digest: Option<write::Digest>,
    /// A checkout removed this file (not the user): see
    /// `discard_unreachable_staging`.
    removed_by_checkout: bool,
    /// The times shown when the file was last offered, while it is held: a
    /// held file never shows earlier ones.
    floor: Option<(
        std::time::SystemTime,
        std::time::SystemTime,
        std::time::SystemTime,
    )>,
    /// Where a lent data file is set aside (`lost-`).
    aside: Option<crate::overlay::LostDir>,
}

impl JjFile {
    /// A file from a tree entry.
    pub fn clean(
        file_id: FileId,
        origin_path: String,
        executable: bool,
        size: Option<u64>,
    ) -> Self {
        Self {
            state: JjFileState::Clean {
                file_id,
                origin_path,
            },
            executable,
            size,
            window: None,
            content: Content::Unasked,
            fetches: Fetches::default(),
            read_end: 0,
            time: None,
            recorded: None,
            fresh_time: false,
            moved: false,
            local: write::LocalAttrs::default(),
            overlay_ino: None,
            bytes_owner: None,
            handed_over: None,
            rules: None,
            held: None,
            offers: 0,
            undo: None,
            lent: false,
            digest: None,
            removed_by_checkout: false,
            aside: None,
            floor: None,
        }
    }

    /// A file whose content is in `staging`, changed at `generation` (the
    /// workspace `gen` counter).
    pub fn dirty(staging: PathBuf, generation: u64, executable: bool) -> Self {
        Self {
            state: JjFileState::Dirty {
                staging,
                generation,
            },
            executable,
            size: None,
            window: None,
            content: Content::Unasked,
            fetches: Fetches::default(),
            read_end: 0,
            time: None,
            recorded: None,
            fresh_time: false,
            moved: false,
            local: write::LocalAttrs::default(),
            overlay_ino: None,
            bytes_owner: None,
            handed_over: None,
            rules: None,
            held: None,
            offers: 0,
            undo: None,
            lent: false,
            digest: None,
            removed_by_checkout: false,
            aside: None,
            floor: None,
        }
    }

    /// After a checkout retired this file: stores the time it keeps, or
    /// forgets the path if it will take the clock, so no older record for the
    /// path outlives what was shown (see `clean_times`).
    pub fn persist_time(&mut self, times: &crate::clean_times::CleanTimes) {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return;
        };
        match self.time {
            Some(time) => {
                let mtime = self.local.mtime.unwrap_or(time);
                times.put(origin_path, file_id, self.executable, mtime);
                self.recorded = Some(mtime);
            }
            None => times.forget(origin_path),
        }
    }

    /// Takes the mode recorded for this clean file's path and content (see
    /// `mode_store`), unless a mode is set already. Called when the node is
    /// made, and when a checkout gives it other content, so that every later
    /// use (a stat, a checkout that keeps it as an ignored file) sees it.
    pub fn adopt_mode(&mut self, modes: &crate::mode_store::ModeStore) {
        if let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
            && self.local.perm.is_none()
        {
            self.local.perm = modes.get(origin_path, file_id, self.executable);
        }
    }

    /// The permission bits set on the file, if any (else it shows 644 or
    /// 755).
    pub fn mode(&self) -> Option<u16> {
        self.local.perm
    }

    pub fn state(&self) -> &JjFileState {
        &self.state
    }

    pub fn executable(&self) -> bool {
        self.executable
    }

    pub fn is_dirty(&self) -> bool {
        matches!(self.state, JjFileState::Dirty { .. })
    }

    /// The `gen` counter value of the last mutation; `None` while clean. Named
    /// `generation` because `gen` is a reserved word in Rust 2024.
    pub fn generation(&self) -> Option<u64> {
        match self.state {
            JjFileState::Dirty { generation, .. } => Some(generation),
            JjFileState::Clean { .. } => None,
        }
    }

    /// The path in the committed tree; `None` once dirty.
    pub fn origin_path(&self) -> Option<&str> {
        match &self.state {
            JjFileState::Clean { origin_path, .. } => Some(origin_path),
            JjFileState::Dirty { .. } => None,
        }
    }
}

/// The `CasClient` and the served workspace, from the context's extensions.
fn cas_and_workspace<'a>(
    context: &'a FsContext<'_>,
) -> VfsResult<(&'a Arc<dyn CasClient>, &'a WorkspaceRef)> {
    Ok((
        context.extensions.require::<Arc<dyn CasClient>>()?,
        context.extensions.require::<WorkspaceRef>()?,
    ))
}

impl JjFile {
    /// Fills `buffer` from `offset` of a clean file: from the window, or with
    /// one `ReadFile` for a new window or for exactly the range (see the
    /// module docs); `StatFile` first if the size is not known.
    fn read_clean(
        &mut self,
        context: &FsContext<'_>,
        offset: u64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return Err(VfsError::internal("content of a dirty file"));
        };
        if buffer.is_empty() {
            return Ok(0);
        }
        if let Some(n) = self.read_window(offset, buffer) {
            self.read_end = offset + n as u64;
            return Ok(n);
        }
        let (cas, workspace) = cas_and_workspace(context)?;
        let size = match self.size {
            Some(size) => size,
            None => {
                let size = context.block_on(cas.stat_file(workspace, origin_path, file_id))?;
                self.size = Some(size);
                size
            }
        };
        if offset >= size {
            return Ok(0);
        }
        // Only a read that would ask jj-daemon again.
        if !matches!(self.content, Content::File { .. })
            && let Some(error) = self.fetches.standing()
        {
            return Err(error);
        }
        if size > HANDOFF_MIN_BYTES
            && let Some(read) = read_content(
                &mut self.content,
                &mut self.fetches,
                context,
                (origin_path, file_id),
                size,
                offset,
                buffer,
            )
        {
            // So a later read that falls back to `ReadFile` still looks
            // sequential and fetches a window.
            if let Ok(n) = &read {
                self.read_end = offset + *n as u64;
            }
            return read;
        }
        let (start, want, ask, windowed) = self.fetch_range(offset, buffer.len(), size);
        let fetch = self.fetches.start();
        let bytes = context
            .block_on(cas.read_file_sized(
                workspace,
                origin_path,
                file_id,
                start,
                Some(ask),
                Some(size),
            ))
            .map_err(|error| self.fetches.failed(fetch, error))?;
        check_reply(origin_path, &bytes, want)?;
        self.fetches.succeeded(fetch);
        // Asked and answered without a descriptor (see `read_content`).
        if size > HANDOFF_MIN_BYTES && matches!(self.content, Content::Unasked) {
            self.content = Content::ReadFile;
        }
        Ok(self.keep_fetched(start, bytes, windowed, offset, buffer))
    }

    /// What one `ReadFile` for a read of `len` bytes at `offset`, before the
    /// end of a file of `size` bytes, asks for: `(start, want, ask,
    /// windowed)`, the bytes expected (`want`) and asked for (`ask`, one
    /// more at the end) from `start`, and whether they become the window.
    fn fetch_range(&self, offset: u64, len: usize, size: u64) -> (u64, u64, u64, bool) {
        // A file no larger than a window is fetched whole by any read.
        let windowed = offset == self.read_end || size <= WINDOW_BYTES;
        let (start, want) = if windowed {
            let start = offset - offset % WINDOW_BYTES;
            (start, WINDOW_BYTES.min(size - start))
        } else {
            (offset, (len as u64).min(size - offset))
        };
        let ask = if start + want == size {
            want.saturating_add(1)
        } else {
            want
        };
        (start, want, ask, windowed)
    }

    /// Serves `buffer` from `offset` with the `bytes` of a `ReadFile` from
    /// `start`, kept as the window if `windowed`.
    fn keep_fetched(
        &mut self,
        start: u64,
        bytes: Vec<u8>,
        windowed: bool,
        offset: u64,
        buffer: &mut [u8],
    ) -> usize {
        let n = if windowed {
            self.window = Some((start, bytes));
            self.read_window(offset, buffer).unwrap_or(0)
        } else {
            buffer[..bytes.len()].copy_from_slice(&bytes);
            bytes.len()
        };
        self.read_end = offset + n as u64;
        n
    }

    /// The call to jj-daemon of a clean file's read that vfs_core may make
    /// without the store lock (see the module docs): only for a known size
    /// and a window miss before the end; the descriptor while it is unasked,
    /// else a `ReadFile` unless the descriptor is held.
    fn fetch_clean(
        &mut self,
        context: &FsContext<'_>,
        offset: u64,
        len: usize,
    ) -> Option<ReadFetch> {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return None;
        };
        let size = self.size?;
        let in_window = self
            .window
            .as_ref()
            .is_some_and(|(start, bytes)| offset >= *start && offset - start < bytes.len() as u64);
        // A standing failure fails the read under the lock, at once.
        let failed =
            !matches!(self.content, Content::File { .. }) && self.fetches.standing().is_some();
        if len == 0 || offset >= size || in_window || failed {
            return None;
        }
        let (cas, workspace) = cas_and_workspace(context).ok()?;
        let (cas, workspace) = (Arc::clone(cas), workspace.clone());
        let (file_id, origin_path) = (file_id.clone(), origin_path.clone());
        let (start, want, ask, windowed) = self.fetch_range(offset, len, size);
        let fetch = self.fetches.start();
        let read_file = {
            let (cas, workspace) = (Arc::clone(&cas), workspace.clone());
            let (file_id, origin_path) = (file_id.clone(), origin_path.clone());
            move |context: &FsContext<'_>| {
                let bytes = context.block_on(cas.read_file_sized(
                    &workspace,
                    &origin_path,
                    &file_id,
                    start,
                    Some(ask),
                    Some(size),
                ));
                Fetched {
                    fetch,
                    file_id,
                    origin_path,
                    size,
                    start,
                    want,
                    windowed,
                    bytes,
                }
            }
        };
        if size > HANDOFF_MIN_BYTES {
            match self.content {
                Content::ReadFile => {}
                Content::File { .. } => return None,
                // The slot is taken without the lock too: a result dropped
                // under it gives the slot back. Without a descriptor, the
                // `ReadFile` the read then needs runs here as well.
                Content::Unasked => {
                    return Some(ReadFetch::new(move |context| {
                        let opened = HoldSlot::take(context).map(|slot| {
                            let file = context.block_on(cas.open_content(
                                &workspace,
                                &origin_path,
                                &file_id,
                                size,
                            ));
                            (file, slot)
                        });
                        let answer = match opened {
                            Some((Ok(Some(file)), slot)) if usable(&file, size) => {
                                Ok(Ok((file, slot)))
                            }
                            // Not fetched: no second wait for it through
                            // `ReadFile`.
                            Some((Err(error), _)) => Err(error),
                            // The slot goes back before the `ReadFile`.
                            other => {
                                drop(other);
                                Ok(Err(read_file(context)))
                            }
                        };
                        Box::new(HandedOver {
                            fetch,
                            file_id,
                            origin_path,
                            size,
                            answer,
                        })
                    }));
                }
            }
        }
        Some(ReadFetch::new(move |context| Box::new(read_file(context))))
    }

    /// Serves a read from an unlocked fetch if the file is still the clean
    /// content it read (same file id); `None` otherwise (see the module docs).
    fn read_clean_fetched(
        &mut self,
        fetched: Fetched,
        offset: u64,
        buffer: &mut [u8],
    ) -> VfsResult<Option<usize>> {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return Ok(None);
        };
        if *file_id != fetched.file_id
            || *origin_path != fetched.origin_path
            || self.size != Some(fetched.size)
            || (!fetched.windowed && fetched.want > buffer.len() as u64)
        {
            return Ok(None);
        }
        let bytes = match fetched.bytes {
            Ok(bytes) => bytes,
            // Another reader may have filled the window, or kept a
            // descriptor (after a checkout that kept the file id reset the
            // answer), meanwhile; the error matters only if the read still
            // needs it.
            Err(error) => {
                if let Content::File { .. } = self.content {
                    return Ok(None);
                }
                let Some(n) = self.read_window(offset, buffer) else {
                    return Err(self.fetches.failed(fetched.fetch, error));
                };
                self.read_end = offset + n as u64;
                return Ok(Some(n));
            }
        };
        check_reply(origin_path, &bytes, fetched.want)?;
        self.fetches.succeeded(fetched.fetch);
        Ok(Some(self.keep_fetched(
            fetched.start,
            bytes,
            fetched.windowed,
            offset,
            buffer,
        )))
    }

    /// Keeps jj-daemon's answer for the descriptor, asked without the lock,
    /// if the file is still the clean content it was asked for (same file id,
    /// origin path and size): a descriptor only if no other read answered
    /// first, the `ReadFile` made instead unless another read kept a
    /// descriptor. Then serves the read from it; `None` otherwise, and a
    /// descriptor closes and its slot is given back (see the module docs).
    fn read_clean_handed_over(
        &mut self,
        context: &FsContext<'_>,
        handed_over: HandedOver,
        offset: u64,
        buffer: &mut [u8],
    ) -> VfsResult<Option<usize>> {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return Ok(None);
        };
        if *file_id != handed_over.file_id
            || *origin_path != handed_over.origin_path
            || self.size != Some(handed_over.size)
        {
            return Ok(None);
        }
        match (handed_over.answer, &self.content) {
            (Ok(Ok((file, slot))), Content::Unasked) => {
                self.fetches.succeeded(handed_over.fetch);
                self.content = Content::File { file, _slot: slot };
                self.read_clean(context, offset, buffer).map(Some)
            }
            (Ok(Ok(_)), _) | (_, Content::File { .. }) => Ok(None),
            // Kept also when another read answered first without a
            // descriptor; a failed `ReadFile` decides nothing about the
            // descriptor.
            (Ok(Err(fetched)), _) => {
                let settle = matches!(self.content, Content::Unasked) && fetched.bytes.is_ok();
                let served = self.read_clean_fetched(fetched, offset, buffer)?;
                // Only a reply that was kept settles the file on `ReadFile`.
                if settle && served.is_some() {
                    self.content = Content::ReadFile;
                }
                Ok(served)
            }
            // Not fetched: no second wait for it through `ReadFile`, nor
            // through the kernel's retry (`failed`); the descriptor is asked
            // for again after that. Another reader may have filled the
            // window meanwhile, as for a failed `ReadFile`.
            (Err(error), _) => {
                let Some(n) = self.read_window(offset, buffer) else {
                    return Err(self.fetches.failed(handed_over.fetch, error));
                };
                self.read_end = offset + n as u64;
                Ok(Some(n))
            }
        }
    }

    /// Forgets the window, where the last read ended, and the answer about
    /// jj-daemon's descriptor (closing it and giving its slot back).
    fn drop_window(&mut self) {
        self.window = None;
        self.content = Content::Unasked;
        self.fetches.failed = None;
        self.read_end = 0;
    }

    /// Copies what the window holds from `offset` on; `None` if it holds no
    /// byte at `offset`.
    fn read_window(&self, offset: u64, buffer: &mut [u8]) -> Option<usize> {
        let (start, bytes) = self.window.as_ref()?;
        let skip = usize::try_from(offset.checked_sub(*start)?).ok()?;
        let rest = bytes.get(skip..).filter(|rest| !rest.is_empty())?;
        let n = rest.len().min(buffer.len());
        buffer[..n].copy_from_slice(&rest[..n]);
        Some(n)
    }
}

/// A `ReadFile` made without the store lock, and what it was planned for.
struct Fetched {
    /// Its number in `Fetches`.
    fetch: u64,
    file_id: FileId,
    /// The path asked for: jj-daemon may answer by path (access, routing).
    origin_path: String,
    size: u64,
    start: u64,
    want: u64,
    windowed: bool,
    bytes: VfsResult<Vec<u8>>,
}

/// jj-daemon's answer for a clean file's descriptor, asked without the store
/// lock: the descriptor and its slot, if it handed over a usable one, else
/// the `ReadFile` made instead; an error if jj-daemon could not fetch the
/// content.
struct HandedOver {
    /// Its number in `Fetches`.
    fetch: u64,
    file_id: FileId,
    /// The path asked for: jj-daemon may answer by path (access, routing),
    /// as for `Fetched`.
    origin_path: String,
    size: u64,
    answer: VfsResult<Result<(std::fs::File, HoldSlot), Fetched>>,
}

/// Fails a `ReadFile` reply that is not the `want` bytes asked for.
fn check_reply(origin_path: &str, bytes: &[u8], want: u64) -> VfsResult<()> {
    if bytes.len() as u64 == want {
        Ok(())
    } else {
        Err(JjFile::reply_error(
            origin_path,
            bytes.len() as u64,
            &want.to_string(),
        ))
    }
}

/// Serves a read of a clean file of `size` bytes, past `HANDOFF_MIN_BYTES`,
/// from jj-daemon's descriptor of its content, asking for one first if
/// `content` is `Unasked`. `None`: read with `ReadFile`.
fn read_content(
    content: &mut Content,
    fetches: &mut Fetches,
    context: &FsContext<'_>,
    (origin_path, file_id): (&str, &FileId),
    size: u64,
    offset: u64,
    buffer: &mut [u8],
) -> Option<VfsResult<usize>> {
    use std::os::unix::fs::FileExt as _;

    if let Content::Unasked = content {
        // Without a slot, `Unasked` as without a descriptor: `read_clean`
        // settles it once a `ReadFile` succeeds.
        let slot = HoldSlot::take(context)?;
        let (cas, workspace) = cas_and_workspace(context).ok()?;
        let fetch = fetches.start();
        let file = match context.block_on(cas.open_content(workspace, origin_path, file_id, size)) {
            // No usable descriptor: `Unasked` until a `ReadFile` succeeds
            // (`read_clean` settles it then), so a jj-daemon that was away
            // is asked again.
            Ok(file) => file.filter(|file| usable(file, size))?,
            // Not fetched: no second wait for it through `ReadFile`.
            Err(error) => return Some(Err(fetches.failed(fetch, error))),
        };
        fetches.succeeded(fetch);
        *content = Content::File { file, _slot: slot };
    }
    let Content::File { file, .. } = content else {
        return None;
    };
    // Below `size - offset`, which is positive, so it fits the buffer.
    let n = (buffer.len() as u64).min(size - offset) as usize;
    match file.read_exact_at(&mut buffer[..n], offset) {
        Ok(()) => Some(Ok(n)),
        Err(error) => {
            *content = Content::ReadFile;
            Some(Err(VfsError::eio(format!(
                "cannot read {origin_path} from jj-daemon's cached copy: {error}"
            ))))
        }
    }
}

impl FileBackend for JjFile {
    fn read(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let _ = fh;
        let offset = usize::try_from(offset)
            .map_err(|_| VfsError::invalid_argument("negative read offset"))?;
        let JjFileState::Clean { .. } = &self.state else {
            return self.read_dirty(offset, buffer);
        };
        self.read_clean(context, offset as u64, buffer)
    }

    fn read_fetch(
        &mut self,
        context: &FsContext<'_>,
        offset: i64,
        len: usize,
    ) -> Option<ReadFetch> {
        self.fetch_clean(context, u64::try_from(offset).ok()?, len)
    }

    fn read_fetched(
        &mut self,
        context: &FsContext<'_>,
        fetched: Box<dyn Any>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<Option<usize>> {
        let Ok(offset) = u64::try_from(offset) else {
            return Ok(None);
        };
        match fetched.downcast::<Fetched>() {
            Ok(fetched) => self.read_clean_fetched(*fetched, offset, buffer),
            Err(fetched) => match fetched.downcast::<HandedOver>() {
                Ok(handed_over) => {
                    self.read_clean_handed_over(context, *handed_over, offset, buffer)
                }
                Err(_) => Ok(None),
            },
        }
    }

    fn write(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let _ = fh;
        self.write_local(context, offset, data)
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return self.dirty_attr(context);
        };
        let size = match self.size {
            Some(size) => size,
            None => {
                let (cas, workspace) = cas_and_workspace(context)?;
                let size = context.block_on(cas.stat_file(workspace, origin_path, file_id))?;
                self.size = Some(size);
                size
            }
        };
        let times = context
            .extensions
            .get::<Arc<crate::overlay::Overlay>>()
            .map(|overlay| overlay.clean_times());
        let time = match (self.time, times) {
            (Some(time), _) => time,
            (None, Some(times)) => {
                let remembered = if self.fresh_time {
                    None
                } else {
                    times.get(origin_path, file_id, self.executable)
                };
                self.recorded = remembered;
                remembered.unwrap_or_else(|| context.clock.now())
            }
            (None, None) => context.clock.now(),
        };
        self.time = Some(time);
        self.fresh_time = false;
        let attr = self.local.apply(BackendAttr {
            size,
            blksize: 4096,
            atime: time,
            mtime: time,
            ctime: time,
            perm: if self.executable { 0o755 } else { 0o644 },
            kind: FileType::RegularFile,
        });
        // What a restart must show again: the mtime, once per change.
        if let Some(times) = times
            && !self.moved
            && self.recorded != Some(attr.mtime)
        {
            times.put(origin_path, file_id, self.executable, attr.mtime);
            self.recorded = Some(attr.mtime);
        }
        Ok(attr)
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        let _ = fh;
        self.setattr_local(context, size, atime, mtime, ctime, perm)
    }

    fn fsync(
        &mut self,
        context: &FsContext<'_>,
        _fh: FileDescriptor,
        datasync: bool,
    ) -> VfsResult<()> {
        self.sync_local(context, datasync)
    }

    fn backing_file(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> Option<BackingFile> {
        self.offer_backing_file(context, flags)
    }

    fn backing_file_unused(&mut self, context: &FsContext<'_>) {
        self.offer_unused(context);
    }

    /// vfs_core calls this when the last handle closes. A clean file drops
    /// its window. A file the kernel wrote to directly takes back its size,
    /// times and class changes that waited for the handle (see `write`).
    fn release(
        &mut self,
        context: &FsContext<'_>,
        _file_descriptor: FileDescriptor,
    ) -> VfsResult<()> {
        self.drop_window();
        self.release_backing_file(context);
        Ok(())
    }

    /// Nothing reaches this file any more: its bytes (a staging file, or an
    /// ignored file's bytes under the overlay directory) are deleted now, not
    /// at the next snapshot's cleanup, so a restart in between finds no bytes
    /// without a record to set aside. A lent file (see `lent`) is deleted when
    /// the user removed it, and set aside in `lost-` when a checkout did.
    fn gone(&mut self, context: &FsContext<'_>) {
        // No older time may come back for a path whose file is gone.
        if let (Some(path), Some(overlay)) = (
            self.origin_path(),
            context.extensions.get::<Arc<crate::overlay::Overlay>>(),
        ) {
            overlay.clean_times().forget(path);
        }
        self.discard_unreachable_staging();
    }

    fn moved(&mut self, _context: &FsContext<'_>) {
        self.moved = true;
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::usable;

    /// A file of the right length, open read-only, is usable; the fixtures
    /// below differ from it in one way each.
    fn file_of(len: usize) -> (tempfile::TempPath, std::fs::File) {
        let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
        std::fs::write(&path, vec![7; len]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        (path, file)
    }

    #[test]
    fn a_read_only_regular_file_of_the_size_is_usable() {
        let (_path, file) = file_of(10);
        assert!(usable(&file, 10));
        assert!(!usable(&file, 11));
    }

    /// Of its own length, so that only the file-type check refuses it.
    #[test]
    fn a_directory_is_not_usable() {
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::open(dir.path()).unwrap();
        let len = file.metadata().unwrap().len();
        assert!(!usable(&file, len));
    }

    /// `O_PATH` has no access bits, as `O_RDONLY`, and `fstat` works on it,
    /// but it can't be read.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_o_path_descriptor_is_not_usable() {
        use rustix::fs::Mode;
        use rustix::fs::OFlags;
        let (path, _) = file_of(10);
        let fd = rustix::fs::open(&*path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).unwrap();
        assert!(!usable(&std::fs::File::from(fd), 10));
    }
}
