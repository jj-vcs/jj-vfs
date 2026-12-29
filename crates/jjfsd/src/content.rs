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

//! How a clean file's content is fetched and kept, without a dispatcher.
//!
//! Both sets of node backends build on it: the legacy ones in
//! [`crate::backends`] and the ones for `core_vfs`. The rules and the
//! measurements behind them are in the module docs of
//! `crate::backends::jj_file`.
//!
//! * **Windows:** `fetch_range` decides whether a read fetches a whole aligned
//!   window, to be kept, or exactly its range.
//! * **Failures:** `Fetches` makes a failed fetch stand for `FAILURE_HOLD`, so
//!   that the kernel's immediate retry does not wait a second time, and orders
//!   fetches that end out of order.
//! * **Replies:** `check_reply` fails a reply of any other length than asked
//!   for. A short one would look like the end of the file.
//! * **Descriptors:** `Content` is what a file knows of jj-daemon's descriptor.
//!   Each one held takes one of the process's [`HoldSlots`].
//!
//! Nothing here locks, waits or calls jj-daemon.

use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;

/// The most content a clean file holds: one window, aligned to this size.
/// Each `ReadFile` has a fixed cost (about 0.85 ms, measured on Linux), so a
/// larger window means fewer calls for a large read; 4 MiB bounds what each
/// open clean file holds.
pub(crate) const WINDOW_BYTES: u64 = 4 << 20;

/// A clean file larger than this reads through jj-daemon's descriptor.
/// Measured on Linux against 4 MiB: the first read of a 1 MiB file took a
/// median 0.7 ms instead of 2.0 ms; files of 64 KiB and under did not change.
pub(crate) const HANDOFF_MIN_BYTES: u64 = 512 << 10;

/// How long a clean file remembers that jj-daemon failed to fetch its
/// content: the kernel retries a failed read at once (a second `FUSE_READ`
/// of the same page), and that retry fails with the same error instead of
/// waiting for the content again. Short, so the failure can't outlive its
/// cause: a read after it asks jj-daemon again.
pub(crate) const FAILURE_HOLD: Duration = Duration::from_secs(1);

/// The fetches of a clean file's content from jj-daemon, numbered as they
/// start (under the store lock, though some finish without it): the last
/// failure, which stands for `FAILURE_HOLD`, and the last success. A failure
/// is remembered only if no fetch that started later succeeded, and a
/// success clears a failure of a fetch that started before it, so that
/// fetches finishing out of order never leave an older failure standing.
#[derive(Default)]
pub(crate) struct Fetches {
    /// The number of the last fetch started.
    started: u64,
    /// The number of the latest fetch that succeeded.
    succeeded: u64,
    /// The latest failure: its error, until when it stands, and its number.
    failed: Option<(VfsError, Instant, u64)>,
}

impl Fetches {
    /// Starts a fetch: its number.
    pub(crate) fn start(&mut self) -> u64 {
        self.started += 1;
        self.started
    }

    /// Fetch `fetch` failed with `error`: remembered for `FAILURE_HOLD`
    /// unless a later fetch succeeded or failed already. Returns `error`.
    pub(crate) fn failed(&mut self, fetch: u64, error: VfsError) -> VfsError {
        self.failed_for(fetch, error, FAILURE_HOLD)
    }

    /// The same, but remembered for as long as `hold`.
    pub(crate) fn failed_for(&mut self, fetch: u64, error: VfsError, hold: Duration) -> VfsError {
        let latest = self
            .failed
            .as_ref()
            .is_none_or(|(_, _, last)| fetch > *last);
        if fetch > self.succeeded && latest {
            self.failed = Some((error.clone(), Instant::now() + hold, fetch));
        }
        error
    }

    /// Fetch `fetch` succeeded: clears a failure of an earlier fetch.
    pub(crate) fn succeeded(&mut self, fetch: u64) {
        self.succeeded = self.succeeded.max(fetch);
        if self
            .failed
            .as_ref()
            .is_some_and(|(_, _, last)| *last < fetch)
        {
            self.failed = None;
        }
    }

    /// Forgets the last failure: the content it was about is gone.
    pub(crate) fn forget_failure(&mut self) {
        self.failed = None;
    }

    /// The failure that stands, if any.
    pub(crate) fn standing(&self) -> Option<VfsError> {
        self.failed
            .as_ref()
            .filter(|(_, until, _)| Instant::now() < *until)
            .map(|(error, _, _)| error.clone())
    }
}

/// What a clean file larger than `HANDOFF_MIN_BYTES` knows of jj-daemon's
/// descriptor of its content.
pub(crate) enum Content {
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

impl Content {
    /// That nobody has asked. All files share one: most are never read, and
    /// there can be very many.
    pub(crate) fn unasked() -> Arc<Self> {
        static UNASKED: LazyLock<Arc<Content>> = LazyLock::new(|| Arc::new(Content::Unasked));
        Arc::clone(&UNASKED)
    }
}

/// Slots for files that jjfsd holds open for a long time: data files lent to
/// the kernel, and jj-daemon's descriptors of clean files. Each keeps a
/// descriptor, and a process at its limit fails every open, tracked files
/// included.
pub struct HoldSlots {
    held: AtomicUsize,
    max: AtomicUsize,
}

impl HoldSlots {
    pub fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            held: AtomicUsize::new(0),
            max: AtomicUsize::new(max),
        })
    }

    /// A slot that is given back when it is dropped; `None` when they are all
    /// taken.
    pub(crate) fn take(self: &Arc<Self>) -> Option<HoldSlot> {
        self.take_raw().then(|| HoldSlot(Arc::clone(self)))
    }

    /// Takes a slot that [`Self::give_back`] returns; `false` when they are
    /// all taken.
    pub(crate) fn take_raw(&self) -> bool {
        let mut held = self.held.load(Ordering::SeqCst);
        loop {
            if held >= self.max.load(Ordering::SeqCst) {
                return false;
            }
            match self
                .held
                .compare_exchange(held, held + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(now) => held = now,
            }
        }
    }

    pub(crate) fn give_back(&self) {
        let mut held = self.held.load(Ordering::SeqCst);
        while held > 0 {
            match self
                .held
                .compare_exchange(held, held - 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return,
                Err(now) => held = now,
            }
        }
    }

    /// Sets how many files may be held.
    pub(crate) fn set_max(&self, max: usize) {
        self.max.store(max, Ordering::SeqCst);
    }
}

/// One of the [`HoldSlots`], given back when dropped.
pub(crate) struct HoldSlot(Arc<HoldSlots>);

impl Drop for HoldSlot {
    fn drop(&mut self) {
        self.0.give_back();
    }
}

/// Whether jj-daemon's descriptor can serve a clean file of `size` bytes:
/// a regular file of that length, open read-only (not `O_PATH`, which can't
/// be read).
pub(crate) fn usable(file: &std::fs::File, size: u64) -> bool {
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

/// What one `ReadFile` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FetchRange {
    pub(crate) start: u64,
    /// The bytes expected from `start`.
    pub(crate) want: u64,
    /// The bytes asked for: one more at the end of the file, so that a longer
    /// file shows.
    pub(crate) ask: u64,
    /// Whether the bytes are a whole window, to be kept.
    pub(crate) windowed: bool,
}

/// What to fetch for a read of `len` bytes at `offset`, before the end of a
/// file of `size` bytes whose last read ended at `read_end`.
pub(crate) fn fetch_range(read_end: u64, offset: u64, len: usize, size: u64) -> FetchRange {
    // A file no larger than a window is fetched whole by any read.
    let windowed = offset == read_end || size <= WINDOW_BYTES;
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
    FetchRange {
        start,
        want,
        ask,
        windowed,
    }
}

/// Copies what the window `bytes`, which starts at `start`, holds from
/// `offset` on; `None` if it holds no byte at `offset`.
pub(crate) fn copy_from_window(
    start: u64,
    bytes: &[u8],
    offset: u64,
    buffer: &mut [u8],
) -> Option<usize> {
    let skip = usize::try_from(offset.checked_sub(start)?).ok()?;
    let rest = bytes.get(skip..).filter(|rest| !rest.is_empty())?;
    let n = rest.len().min(buffer.len());
    buffer[..n].copy_from_slice(&rest[..n]);
    Some(n)
}

/// Fails a `ReadFile` reply that is not the `want` bytes asked for.
pub(crate) fn check_reply(origin_path: &str, bytes: &[u8], want: u64) -> VfsResult<()> {
    if bytes.len() as u64 == want {
        Ok(())
    } else {
        Err(reply_error(
            origin_path,
            bytes.len() as u64,
            &want.to_string(),
        ))
    }
}

pub(crate) fn reply_error(origin_path: &str, got: u64, expected: &str) -> VfsError {
    tracing::error!("ReadFile of {origin_path} returned {got} bytes, not the expected {expected}");
    VfsError::data_loss(format!(
        "jj-daemon returned {got} bytes of {origin_path}, not the expected {expected}"
    ))
    .with_errno(libc::EIO)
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
