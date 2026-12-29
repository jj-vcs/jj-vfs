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

//! The bytes that a file of the tree keeps when it is changed for the first
//! time.
//!
//! * **Fetched into the state directory with no lock held,** a piece at a time,
//!   so that a large file needs no memory. The file of the tree stays as it is
//!   meanwhile.
//! * **All or nothing.** A reply or a cached copy of another length is an
//!   error, never a file with fewer bytes.
//! * **Nobody's until it is recorded.** [`FileState::begin`] writes the record
//!   first and makes the file a changed one then. A [`Prepared`] that is
//!   dropped before that is deleted. After a crash it is in the state directory
//!   without a record, and the next start moves it to `lost-*`: no answer
//!   depended on it.
//!
//! [`FileState::begin`]: super::FileState::begin

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use core_vfs::core_vfs::error::VfsError;
use tokio_util::sync::CancellationToken;

use super::file::Came;
use super::file::FetchError;
use super::file::TreeFile;
use super::file::is_large;
use super::workspace::ObjectSource;
use crate::content::check_reply;
use crate::content::fetch_range;
use crate::content::usable;
use crate::overlay::Overlay;

#[cfg(test)]
mod tests;

/// How much of a cached copy is copied before a cancel is looked for.
const COPIED_AT_A_TIME: usize = 1 << 20;

/// A new file in the state directory with the first bytes of a tree file.
pub(super) struct Prepared {
    path: PathBuf,
    /// Of the file's content.
    version: AtomicU64,
    kept: Kept,
    /// It belongs to a changed file now.
    used: AtomicBool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kept {
    All,
    First(u64),
}

/// What to fetch for a [`Prepared`].
pub(super) struct ChangeFetch {
    pub(super) tree: TreeFile,
    pub(super) size: u64,
    pub(super) version: u64,
    /// The one of a first plan may never fire, and nobody waits for it, as for
    /// a read: `FileState::fetch_change` plans again once it has its turn.
    pub(super) replaced: CancellationToken,
    /// The change goes on with this many bytes at most.
    pub(super) keep: Option<u64>,
    pub(super) kept: Kept,
    pub(super) came: Came,
}

impl Kept {
    /// What a change keeps of a file of `size` bytes that goes on with at most
    /// `keep` of them; `None` for all.
    pub(super) fn of(keep: Option<u64>, size: Option<u64>) -> Self {
        match keep {
            Some(0) => Self::First(0),
            _ if size == Some(0) => Self::First(0),
            Some(keep) if size.is_none_or(|size| keep < size) => Self::First(keep),
            _ => Self::All,
        }
    }
}

impl Prepared {
    /// One without a byte, which needs no jj-daemon.
    pub(super) fn empty(overlay: &Overlay, version: u64) -> io::Result<Self> {
        Ok(Self::create(overlay, version, Kept::First(0))?.0)
    }

    fn create(overlay: &Overlay, version: u64, kept: Kept) -> io::Result<(Self, File)> {
        let path = overlay.new_ignored_path();
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let prepared = Self {
            path,
            version: version.into(),
            kept,
            used: AtomicBool::new(false),
        };
        Ok((prepared, file))
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Whether it has exactly what a change of the content `version` keeps.
    pub(super) fn serves(&self, version: u64, kept: Kept) -> bool {
        self.is_of(version) && self.kept == kept
    }

    pub(super) fn is_of(&self, version: u64) -> bool {
        self.version.load(Ordering::Relaxed) == version
    }

    /// The file gets this content as its `version`. Called with the lock of the
    /// file held.
    pub(super) fn becomes(&self, version: u64) {
        self.version.store(version, Ordering::Relaxed);
    }

    /// The file stays, also when this is dropped.
    pub(super) fn use_up(&self) -> PathBuf {
        self.used.store(true, Ordering::Relaxed);
        self.path.clone()
    }
}

impl Drop for Prepared {
    fn drop(&mut self) {
        // After a panic the record may name it already. The next start sees to
        // a file without one.
        if !*self.used.get_mut()
            && !std::thread::panicking()
            && let Err(error) = std::fs::remove_file(&self.path)
        {
            let path = self.path.display();
            tracing::warn!("cannot remove {path}, a copy that no change used: {error}");
        }
    }
}

fn on_disk(error: io::Error) -> FetchError {
    FetchError::NotKept(VfsError::from(error))
}

impl ChangeFetch {
    fn len(&self) -> u64 {
        match self.kept {
            Kept::All => self.size,
            Kept::First(bytes) => bytes,
        }
    }

    pub(super) fn is_large(&self) -> bool {
        is_large(self.len())
    }

    /// Asks jj-daemon, with no lock held and in turn.
    pub(super) async fn run(
        &self,
        source: &ObjectSource,
        overlay: &Overlay,
    ) -> Result<Prepared, FetchError> {
        let turn = source.turns.take(self.len()).await;
        let turn = turn.map_err(FetchError::Failed)?;
        let fetched = self.download(source, overlay).await;
        turn.end(match &fetched {
            Err(FetchError::Failed(error)) => Some(error),
            _ => None,
        });
        fetched
    }

    async fn download(
        &self,
        source: &ObjectSource,
        overlay: &Overlay,
    ) -> Result<Prepared, FetchError> {
        let (prepared, to) = Prepared::create(overlay, self.version, self.kept).map_err(on_disk)?;
        let (workspace, tree) = (&source.workspace, &self.tree);
        let (path, id) = (&tree.origin_path, &tree.file_id);
        let len = self.len();
        if is_large(self.size)
            && let Some(_slot) = source.slots.take()
        {
            let opened = source.cas.open_content(workspace, path, id, self.size);
            match opened.await {
                Ok(Some(from)) if usable(&from, self.size) => {
                    let copied = copy(&from, &to, len).await;
                    copied.map_err(|failed| match failed {
                        CopyFailed::From(error) => FetchError::NotKept(VfsError::eio(format!(
                            "cannot read {path} from jj-daemon's cached copy: {error}"
                        ))),
                        CopyFailed::To(error) => on_disk(error),
                    })?;
                    return Ok(prepared);
                }
                Err(error) => return Err(FetchError::Failed(error)),
                Ok(_) => {}
            }
        }
        let mut at = 0;
        while at < len {
            // From one window to the next. What is after `len` is not needed.
            let mut range = fetch_range(at, at, 1, self.size);
            if range.start + range.want > len {
                range.want = len - range.start;
                range.ask = range.want;
            }
            let (from, ask) = (range.start, Some(range.ask));
            let read = source
                .cas
                .read_file_sized(workspace, path, id, from, ask, Some(self.size))
                .await
                .map_err(FetchError::Failed)?;
            check_reply(path, &read, range.want).map_err(FetchError::NotKept)?;
            to.write_all_at(&read, from).map_err(on_disk)?;
            at = from + range.want;
        }
        Ok(prepared)
    }
}

enum CopyFailed {
    /// Shortened behind jjfsd's back, say.
    From(io::Error),
    To(io::Error),
}

/// The first `len` bytes of `from`. By offsets: jj-daemon shares the position
/// of the descriptor.
async fn copy(from: &File, to: &File, len: u64) -> Result<(), CopyFailed> {
    let mut buffer = vec![0; COPIED_AT_A_TIME];
    let mut at = 0;
    while at < len {
        let rest = usize::try_from(len - at).unwrap_or(usize::MAX);
        let piece = &mut buffer[..rest.min(COPIED_AT_A_TIME)];
        from.read_exact_at(piece, at).map_err(CopyFailed::From)?;
        to.write_all_at(piece, at).map_err(CopyFailed::To)?;
        at += piece.len() as u64;
        // Where a cancel can end it.
        tokio::task::yield_now().await;
    }
    Ok(())
}
