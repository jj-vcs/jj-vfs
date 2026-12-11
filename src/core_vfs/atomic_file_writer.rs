// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Atomic file writes: the bytes go to a uniquely named temporary file, which
//! is renamed to its target once complete, so a reader or a crash never sees a
//! partially written target. A write that fails or is abandoned deletes its
//! temporary file. Files get the default mode (subject to the umask).
//!
//! Writes are atomic but not durable unless synced: [`write_atomic_synced`]
//! syncs one file, [`group_fsync`] makes many already written files durable at
//! once.

use std::collections::BTreeSet;
use std::fs::File;
use std::fs::{self};
use std::io::Read;
use std::io::{self};
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::ready;

use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;

use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;

/// Maximum number of threads group_fsync uses for concurrent fsyncs.
const MAX_SYNC_THREADS: usize = 16;

/// Distinguishes the temporary files of concurrent writes in one process.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// RAII async writer of one file, published atomically: the bytes go to a
/// uniquely named temporary file in `tmp_dir`, which
/// [`AtomicFileWriter::commit`] renames to its target. Dropped without `commit`
/// (e.g. on an error), the temporary file is deleted.
pub struct AtomicFileWriter {
    tmp: TmpPath,
    file: tokio::fs::File,
    bytes_written: u64,
}

impl AtomicFileWriter {
    /// Creates `tmp_dir` if needed, and the temporary file in it. `tmp_dir`
    /// must be on the same filesystem as the target.
    pub async fn new(tmp_dir: impl AsRef<Path>) -> VfsResult<Self> {
        let tmp_dir = tmp_dir.as_ref();
        tokio::fs::create_dir_all(tmp_dir).await?;
        let tmp = TmpPath::new(tmp_dir);
        let file = tokio::fs::File::create(&tmp.path).await?;
        Ok(Self {
            tmp,
            file,
            bytes_written: 0,
        })
    }

    /// Writes data to the temporary file and tracks byte count.
    pub async fn write_all(&mut self, data: &[u8]) -> VfsResult<()> {
        self.file.write_all(data).await?;
        self.bytes_written += data.len() as u64;
        Ok(())
    }

    /// Number of bytes written so far.
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Flushes, creates `target_path`'s parent directory if needed, and renames
    /// the file to `target_path`, replacing it. Atomic but not durable:
    /// nothing is fsynced (see [`group_fsync`]).
    pub async fn commit(self, target_path: impl AsRef<Path>) -> VfsResult<()> {
        let target_path = target_path.as_ref();
        let Self { tmp, mut file, .. } = self;
        // Waits for tokio's in-flight background write to reach the kernel (and
        // surfaces its error) before the rename. Not an fsync.
        file.flush().await?;
        drop(file);
        tokio::fs::create_dir_all(parent_dir(target_path)).await?;
        tmp.persist_async(target_path).await
    }
}

impl AsyncWrite for AtomicFileWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = ready!(Pin::new(&mut self.file).poll_write(cx, buf))?;
        self.bytes_written += n as u64;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.file).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.file).poll_shutdown(cx)
    }
}

/// Atomically replaces the contents of `path` with the bytes read from
/// `reader`, without any `fsync`: a crash never leaves a partially written file
/// under `path`, but the write may be lost (or leave an empty file under
/// `path`) until the file and its parent directory are synced, e.g. in bulk by
/// [`group_fsync`]. The temporary file is in `path`'s directory, which must
/// exist.
pub fn write_atomic(path: &Path, reader: impl Read) -> VfsResult<()> {
    let (tmp, _file) = write_tmp(path, reader)?;
    tmp.persist(path)
}

/// Like [`write_atomic`], but durable: `fsync`s the file before the rename and
/// the parent directory after it. After it returns, a crash leaves the new
/// contents; before it returns, a crash leaves either the old or the new
/// contents, never a partially written file.
///
/// Both the file and its directory are `fsync`ed because a file's data and its
/// directory entry are persisted independently: `fsync(file)` persists the
/// contents but not the name, `rename` only updates the directory entry in
/// memory, and `fsync(parent)` persists that entry.
/// * Without the file `fsync`, after a power loss the rename can be durable
///   while the data is not, leaving an empty or zero-filled file under the
///   final name.
/// * Without the directory `fsync`, the rename itself can be lost and the old
///   file reappears. This matters because callers act on a completed write:
///   after `workspaces/<workspace_name>` is replaced, the journal files it
///   covers are deleted, so losing the rename would lose the records that were
///   only in those journals.
pub fn write_atomic_synced(path: &Path, reader: impl Read) -> VfsResult<()> {
    let (tmp, file) = write_tmp(path, reader)?;
    file.sync_all()?;
    tmp.persist(path)?;
    Ok(File::open(parent_dir(path))?.sync_all()?)
}

/// Makes already written `files` durable in bulk, without
/// `write_atomic_synced`'s per-file cost.
///
/// `fsync`s `files` concurrently (at most 16 threads; ext4 coalesces concurrent
/// `fsync`s into one journal commit), then their parent directories plus
/// `extra_dirs` (e.g. a store root whose entries change when a shard directory
/// is created). Returns the first error; on error nothing may be assumed
/// durable. TODO: add throttling if there is disk starvation.
pub fn group_fsync(files: &[PathBuf], extra_dirs: &[&Path]) -> VfsResult<()> {
    // The same blob can be listed twice (e.g. identical directories in one
    // pass).
    let files: Vec<&Path> = files
        .iter()
        .map(PathBuf::as_path)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut dirs: Vec<&Path> = files.iter().map(|file| parent_dir(file)).collect();
    dirs.extend_from_slice(extra_dirs);
    dirs.sort();
    dirs.dedup();
    fsync_concurrently(&files)?;
    fsync_concurrently(&dirs)
}

/// `fsync`s every path, spread over at most [`MAX_SYNC_THREADS`] threads.
// TODO: throttle (e.g. cap in-flight fsyncs or bytes per pass) if large passes
// overload ext4.
fn fsync_concurrently(paths: &[&Path]) -> VfsResult<()> {
    let fsync = |path: &&Path| -> VfsResult<()> { Ok(File::open(path)?.sync_all()?) };
    if paths.len() <= 1 {
        return paths.iter().try_for_each(fsync);
    }
    let chunk_size = paths.len().div_ceil(MAX_SYNC_THREADS);
    std::thread::scope(|scope| {
        let handles: Vec<_> = paths
            .chunks(chunk_size)
            .map(|chunk| scope.spawn(move || chunk.iter().try_for_each(fsync)))
            .collect();
        // Join every thread before returning: an unjoined thread that panicked
        // would make the scope panic on exit instead of returning an error.
        let results: Vec<VfsResult<()>> = handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err(VfsError::eio("fsync thread panicked")))
            })
            .collect();
        results.into_iter().collect()
    })
}

/// Streams `reader` to a new temporary file next to `path` and returns it,
/// still open and unsynced.
fn write_tmp(path: &Path, mut reader: impl Read) -> VfsResult<(TmpPath, File)> {
    let tmp = TmpPath::new(parent_dir(path));
    let mut file = File::create(&tmp.path)?;
    io::copy(&mut reader, &mut file)?;
    Ok((tmp, file))
}

/// Path of a temporary file, deleted on drop unless persisted.
struct TmpPath {
    path: PathBuf,
    persisted: bool,
}

impl TmpPath {
    /// A new unique path in `dir`: `atomic.<pid>.<n>.tmp`. The `.tmp` suffix
    /// lets owners of `dir` recognize leftovers of a crash (e.g. the
    /// merkle-tree registry deletes `*.tmp` at load).
    fn new(dir: &Path) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        Self {
            path: dir.join(format!("atomic.{}.{id}.tmp", std::process::id())),
            persisted: false,
        }
    }

    /// Renames the file to `target`, replacing it, and keeps it.
    fn persist(mut self, target: &Path) -> VfsResult<()> {
        fs::rename(&self.path, target)?;
        self.persisted = true;
        Ok(())
    }

    /// Async variant of [`TmpPath::persist`] for use on the tokio runtime, so
    /// the rename does not block a worker thread.
    async fn persist_async(mut self, target: &Path) -> VfsResult<()> {
        tokio::fs::rename(&self.path, target).await?;
        self.persisted = true;
        Ok(())
    }
}

impl Drop for TmpPath {
    fn drop(&mut self) {
        if !self.persisted {
            // It may not exist (its creation failed); nothing else can be done
            // on error.
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Directory containing `path`: "." for a relative path with a single
/// component, whose parent() is the empty path.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}
