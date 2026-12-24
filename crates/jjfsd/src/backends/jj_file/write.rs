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

//! The write side of [`JjFile`]. Owner: package A6.
//!
//! * The first write, truncate or change of the executable bit makes a clean
//!   file dirty: its content (one `ReadFile`) goes into a new staging file
//!   under the overlay's state directory, which then serves every read and
//!   write. A truncate fetches only the bytes it keeps (none for a truncate to
//!   0). A failed fetch, or a reply shorter or longer than the bytes wanted
//!   (the prefix, or the size, known or asked with `StatFile`), leaves the file
//!   clean (`EIO`). An empty file needs no fetch, so it can be overwritten
//!   while jj-daemon is away. A truncate to exactly the known size changes no
//!   content: no fetch, the file stays clean.
//! * Every change takes the next workspace generation
//!   (`Overlay::record_mutation`), which also raises the dirty signal. Changes
//!   only to times or to permission bits other than the executable bits do not
//!   dirty a file: jj records neither.
//! * The snapshot walk pins a dirty file by hard-linking its staging file into
//!   the overlay's pin directory, under the store lock, and uploads the pin
//!   after releasing the lock. The next change to a pinned file first replaces
//!   the staging file with a copy (rename over the old path), so the pin keeps
//!   exactly what the walk saw and a write never waits for an upload.
//! * Staging files are opened for each call, never kept open, so retiring or
//!   discarding a file can delete its staging file at once.
//! * `fsync` and `fdatasync` sync a dirty file's staging file, then the staging
//!   directory, so that the file's bytes and its entry there survive a crash of
//!   jjfsd or of the machine, and then `origins`, which names the path the
//!   staging file was made for. The next start moves them to `lost-*`. This
//!   holds until a checkout retires the file and deletes its staging file: from
//!   then on, as for any clean file, the content is jj-daemon's.

use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs_reimpl::backends::FileBackend as _;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::BackingFile;
use core_vfs_reimpl::filesystem::BackingScope;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;

use super::JjFile;
use super::JjFileState;
use crate::cas::FileId;
use crate::classify::OVERLAY_GENERATION;
use crate::classify::RuleBytes;
use crate::classify::RuleCell;
use crate::mode_store::FileMode;
use crate::mode_store::default_mode;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;

/// What a file records about local changes besides its content.
#[derive(Clone, Debug, Default)]
pub(super) struct LocalAttrs {
    /// Permission bits from the last chmod, or the mode the file was created
    /// with. A clean file's are also in the overlay's `ModeStore` (an ignored
    /// file's in the index), so a restart shows them again; a dirty file's
    /// are stored once a checkout commits it.
    pub(super) perm: Option<u16>,
    atime: Option<SystemTime>,
    pub(super) mtime: Option<SystemTime>,
    ctime: Option<SystemTime>,
    /// The staging file is hard-linked into a pin for an upload.
    pinned: bool,
    /// The id the last snapshot's upload returned for this content, if it
    /// still is the content.
    uploaded: Option<FileId>,
    /// Created empty and not written yet: the staging file may not exist.
    unwritten: bool,
    /// An `fsync` succeeded since the file turned dirty, so bytes in the
    /// staging file were reported durable. A later write doesn't clear it:
    /// the bytes before that write still are. Only retiring the file does.
    fsynced: bool,
}

impl LocalAttrs {
    /// `attr` with the permission bits and times set locally, which a clean
    /// file keeps too until a checkout gives it other content: the kernel
    /// may show them for the whole attribute timeout.
    pub(super) fn apply(&self, attr: BackendAttr) -> BackendAttr {
        BackendAttr {
            perm: self.perm.unwrap_or(attr.perm),
            atime: self.atime.unwrap_or(attr.atime),
            mtime: self.mtime.unwrap_or(attr.mtime),
            ctime: self.ctime.unwrap_or(attr.ctime),
            ..attr
        }
    }
}

/// What a data file the kernel may write to held when a snapshot pinned it:
/// its length and a hash of its bytes. A timestamp cannot say whether the
/// bytes changed: a store through a mapping to a page that is already dirty
/// changes no ctime until writeback, and filesystems with coarse timestamps
/// give two stores one ctime. Only the content can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Digest {
    len: u64,
    hash: u64,
}

/// The digest of the whole of `file`.
fn digest_of(file: &fs::File) -> io::Result<Digest> {
    use std::hash::Hasher as _;
    let mut hasher = std::hash::DefaultHasher::new();
    let mut buffer = vec![0u8; 1 << 16];
    let mut offset = 0u64;
    loop {
        match file.read_at(&mut buffer, offset) {
            Ok(0) => break,
            Ok(n) => {
                hasher.write(&buffer[..n]);
                offset += n as u64;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(Digest {
        len: offset,
        hash: hasher.finish(),
    })
}

/// What a declined offer puts back.
pub(super) struct OfferUndo {
    lent: bool,
    unwritten: bool,
    /// The offer created the (empty) data file of a file never written.
    created: bool,
}

/// The status-change time of `metadata`.
fn ctime_of(metadata: &fs::Metadata) -> SystemTime {
    let seconds = metadata.ctime();
    let nanos = u32::try_from(metadata.ctime_nsec()).unwrap_or(0);
    match u64::try_from(seconds) {
        Ok(seconds) => SystemTime::UNIX_EPOCH + std::time::Duration::new(seconds, nanos),
        Err(_) => SystemTime::UNIX_EPOCH,
    }
}

fn is_overlay_generation(generation: u64) -> bool {
    generation == OVERLAY_GENERATION
}

fn overlay(context: &FsContext<'_>) -> VfsResult<Arc<Overlay>> {
    context.extensions.require::<Arc<Overlay>>().cloned()
}

fn offset_of(offset: i64) -> VfsResult<u64> {
    u64::try_from(offset).map_err(|_| VfsError::invalid_argument("negative file offset"))
}

/// Removes `path`; a file that is already gone is fine.
fn remove_if_present(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!("cannot delete staging file {}: {error}", path.display()),
    }
}

impl JjFile {
    /// Created and never written: its staging file may not exist yet.
    pub fn is_unwritten(&self) -> bool {
        self.local.unwritten
    }

    /// Turns an I/O error on the staging file into a `VfsError`. A staging
    /// file missing after the first write was lost outside jjfsd: that is
    /// `EIO`, never an empty file to recreate or upload.
    fn staging_error(&self, error: io::Error) -> VfsError {
        if error.kind() == io::ErrorKind::NotFound && !self.local.unwritten {
            VfsError::eio(format!(
                "staging file {} is gone; its unsnapshotted writes are lost",
                self.staging_path()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default()
            ))
        } else {
            error.into()
        }
    }

    /// Opens the staging file for writing; only a file never written may
    /// create it. A held file's open data file is used, not its path, which
    /// may name another file by now (a checkout sets the data file aside).
    fn open_staging_for_write(&self) -> VfsResult<fs::File> {
        if let Some(held) = &self.held {
            return Ok(held.try_clone()?);
        }
        OpenOptions::new()
            .write(true)
            .create(self.local.unwritten)
            .truncate(false)
            .open(self.staging_path()?)
            .map_err(|error| self.staging_error(error))
    }

    fn staging_path(&self) -> VfsResult<&Path> {
        match &self.state {
            JjFileState::Dirty { staging, .. } => Ok(staging),
            JjFileState::Clean { .. } => {
                Err(VfsError::internal("a clean file has no staging file"))
            }
        }
    }

    /// Moves a clean file's content into a new staging file. `keep` is how
    /// many leading bytes a truncate keeps: only those are fetched, none for
    /// a truncate to 0, so `> file` needs no jj-daemon. `None` keeps all.
    /// The staging file gets its final length here (`keep`, padded with
    /// zeros past the end of the old content) before the file turns dirty,
    /// so a truncate's failure leaves the file clean.
    /// Takes no generation: the caller records the mutation right after,
    /// before any I/O that may fail, so a dirty file never goes unannounced.
    fn make_dirty(
        &mut self,
        context: &FsContext<'_>,
        overlay: &Overlay,
        keep: Option<u64>,
    ) -> VfsResult<()> {
        if self.is_dirty() {
            return Ok(());
        }
        self.drop_window();
        let content = match keep {
            Some(0) => Vec::new(),
            Some(keep) if self.size.is_none_or(|size| keep < size) => {
                self.fetch_checked(context, Some(keep))?
            }
            _ => self.fetch_checked(context, None)?,
        };
        let kept = match keep.and_then(|keep| usize::try_from(keep).ok()) {
            Some(keep) if keep < content.len() => &content[..keep],
            _ => &content[..],
        };
        let staging = overlay.new_staging_path();
        let written = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
            .and_then(|file| {
                file.write_all_at(kept, 0)?;
                match keep {
                    Some(keep) => file.set_len(keep),
                    None => Ok(()),
                }
            });
        if let Err(error) = written {
            remove_if_present(&staging);
            return Err(error.into());
        }
        if let Some(origin_path) = self.origin_path() {
            overlay.note_staging_origin(&staging, crate::manifest::Origin::Committed(origin_path));
        }
        // The content is about to change: the time recorded for the path
        // must never come back for what a later checkout puts there.
        if let Some(path) = self.origin_path() {
            overlay.clean_times().forget(path);
        }
        self.recorded = None;
        self.state = JjFileState::Dirty {
            staging,
            generation: 0,
        };
        self.size = None;
        self.local.pinned = false;
        self.publish_rules();
        Ok(())
    }

    /// The first `length` bytes of a clean file (all of it for `None`) with
    /// one `ReadFile`, not cached here. Nothing is asked for when no byte is
    /// needed (an empty file, or a length of 0), so `> file` on an empty file
    /// works while jj-daemon is away.
    ///
    /// The reply must be exactly `min(length, size)` bytes: a short one is
    /// `EIO`, never bytes to pad with zeros, and a long one is `EIO`, never
    /// bytes past the size the tree gave. The whole content is asked for
    /// with one byte more than its size, so a longer file shows and the
    /// reply stays bounded; without a known size, `StatFile` gives it first
    /// (and it is kept). A prefix of a file of unknown size is asked for
    /// as is; a reply shorter than the prefix is either the whole file or a
    /// broken reply, and `StatFile` tells them apart.
    pub(super) fn fetch_checked(
        &mut self,
        context: &FsContext<'_>,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return Err(VfsError::internal("content of a dirty file"));
        };
        // Nothing to download: an empty file, or no bytes asked for.
        if self.size == Some(0) || length == Some(0) {
            return Ok(Vec::new());
        }
        let (cas, workspace) = super::cas_and_workspace(context)?;
        if self.size.is_none() && length.is_none() {
            let size = context.block_on(cas.stat_file(workspace, origin_path, file_id))?;
            self.size = Some(size);
        }
        let ask = match (length, self.size) {
            (Some(length), Some(size)) if length < size => Some(length),
            (_, Some(size)) => Some(size.saturating_add(1)),
            (length, None) => length,
        };
        let bytes = context.block_on(cas.read_file_sized(
            workspace,
            origin_path,
            file_id,
            0,
            ask,
            self.size,
        ))?;
        let got = bytes.len() as u64;
        if let Some(ask) = ask
            && got > ask
        {
            // A CasClient that does not hold to the length it was given.
            return Err(Self::reply_error(
                origin_path,
                got,
                &format!("at most {ask}"),
            ));
        }
        let size = match self.size {
            Some(size) => size,
            None if length.is_some_and(|length| got == length) => return Ok(bytes),
            None => {
                let size = context.block_on(cas.stat_file(workspace, origin_path, file_id))?;
                self.size = Some(size);
                size
            }
        };
        let expected = length.map_or(size, |length| length.min(size));
        if got != expected {
            return Err(Self::reply_error(origin_path, got, &expected.to_string()));
        }
        Ok(bytes)
    }

    pub(super) fn reply_error(origin_path: &str, got: u64, expected: &str) -> VfsError {
        tracing::error!(
            "ReadFile of {origin_path} returned {got} bytes, not the expected {expected}"
        );
        VfsError::eio(format!(
            "jj-daemon returned {got} bytes of {origin_path}, not the expected {expected}"
        ))
    }

    /// Gives a pinned staging file a private copy before it changes, unless
    /// the upload already deleted its pin (the staging file has one link).
    fn unpin(&mut self, overlay: &Overlay) -> VfsResult<()> {
        if !self.local.pinned {
            return Ok(());
        }
        let staging = self.staging_path()?.to_owned();
        let links = match fs::metadata(&staging) {
            Ok(metadata) => metadata.nlink(),
            Err(error) if error.kind() == io::ErrorKind::NotFound && self.local.unwritten => 0,
            Err(error) => return Err(self.staging_error(error)),
        };
        if links <= 1 {
            self.local.pinned = false;
            return Ok(());
        }
        let copy = overlay.new_staging_path();
        // If an fsync made the old content durable, the copy's data is synced
        // before it replaces the staging file: a crash after the rename must
        // not leave an unsynced copy in its place. Without an fsync nothing
        // was promised, and the write doesn't wait for the disk.
        let fsynced = self.local.fsynced;
        let copied = fs::copy(&staging, &copy)
            .map_err(|error| self.staging_error(error))
            .and_then(|_| {
                let synced = if fsynced {
                    fs::File::open(&copy).and_then(|file| file.sync_data())
                } else {
                    Ok(())
                };
                synced
                    .and_then(|()| fs::rename(&copy, &staging))
                    .map_err(|error| match error.kind() {
                        // The staging file was there to copy: only its copy,
                        // or the directory, can be missing.
                        io::ErrorKind::NotFound => VfsError::eio(format!(
                            "{}, the copy of a staging file that is being uploaded, is gone",
                            copy.display()
                        )),
                        _ => error.into(),
                    })
            });
        if let Err(error) = copied {
            remove_if_present(&copy);
            return Err(error);
        }
        self.local.pinned = false;
        Ok(())
    }

    /// Records one mutation of a dirty file.
    fn record(&mut self, context: &FsContext<'_>, overlay: &Overlay, content_changed: bool) {
        // An overlay file is not dirty state: no generation, no dirty signal.
        // One that a rename or a rule change made a normal entry takes a real
        // generation with its next change.
        let next = if self.is_overlay(overlay) {
            OVERLAY_GENERATION
        } else {
            overlay.record_mutation()
        };
        if let Some(cell) = &self.rules {
            cell.touch();
            overlay.classifier().mark_rules_changed();
        }
        if let JjFileState::Dirty { generation, .. } = &mut self.state {
            *generation = next;
        }
        if content_changed {
            self.local.uploaded = None;
            // jjfsd's own write: the digest of the last pin no longer says
            // what the data file held when a snapshot looked, and a pin that
            // compared it would take this write for one the kernel made
            // behind jjfsd's back. The next pin digests the file again.
            self.digest = None;
        }
        if self.overlay_ino.is_some() {
            // A file made as an overlay file takes its times from its bytes
            // file, which keeps them across a restart (see `dirty_attr`).
            self.local.ctime = None;
            if content_changed {
                self.local.mtime = None;
            }
            return;
        }
        let now = context.clock.now();
        self.local.ctime = Some(now);
        if content_changed {
            self.local.mtime = Some(now);
        }
    }

    /// Gives the bytes file of a file made as an overlay file the times set
    /// on it, so they survive a restart. A times-only setattr of a file never
    /// written creates its (empty) bytes file for that. Best effort: the
    /// times shown until then are the ones set.
    fn store_times(&mut self, atime: Option<SystemTime>, mtime: Option<SystemTime>) {
        if self.overlay_ino.is_none() || (atime.is_none() && mtime.is_none()) {
            return;
        }
        let mut times = fs::FileTimes::new();
        if let Some(atime) = atime {
            times = times.set_accessed(atime);
        }
        if let Some(mtime) = mtime {
            times = times.set_modified(mtime);
        }
        if let Some(held) = &self.held {
            // The open data file, not its path, which a checkout may have
            // vacated: creating a file there would leave a stray empty one.
            if let Err(error) = held.set_times(times) {
                tracing::warn!("cannot keep the times of a held ignored file: {error}");
            }
            return;
        }
        let Ok(path) = self.staging_path() else {
            return;
        };
        let stored = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .and_then(|file| file.set_times(times));
        match stored {
            Ok(()) => self.local.unwritten = false,
            Err(error) => tracing::warn!(
                "cannot keep the times of ignored file {} for a restart: {error}",
                path.display()
            ),
        }
    }

    /// Makes a dirty file's content durable (see the module docs). `datasync`
    /// syncs only the bytes and the size.
    pub(super) fn sync_local(&mut self, context: &FsContext<'_>, datasync: bool) -> VfsResult<()> {
        if !self.is_dirty() || self.local.unwritten {
            // A clean file has nothing local. A file created and never
            // written has no bytes (at most an empty staging file, which a
            // snapshot walk made to pin it), and its name is only in memory.
            return Ok(());
        }
        let file = match &self.held {
            // The open data file: its path may have been vacated by a checkout.
            Some(held) => held.try_clone()?,
            None => {
                fs::File::open(self.staging_path()?).map_err(|error| self.staging_error(error))?
            }
        };
        let synced = if datasync {
            file.sync_data()
        } else {
            file.sync_all()
        };
        synced.map_err(|error| self.staging_error(error))?;
        // An fsync error (EIO, ENOSPC) goes back to the application as is.
        let overlay = overlay(context)?;
        overlay.sync_staging_dir()?;
        if self.is_overlay(&overlay) {
            // An ignored file's name is in `overlay/data` and its record in
            // the index, not in `staging/`.
            overlay
                .sync_overlay_files()
                .map_err(|error| self.staging_error(error))?;
        }
        overlay.sync_new_origins();
        self.local.fsynced = true;
        Ok(())
    }

    pub(super) fn write_local(
        &mut self,
        context: &FsContext<'_>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let offset = offset_of(offset)?;
        let written = u32::try_from(data.len())
            .map_err(|_| VfsError::invalid_argument("write larger than 4 GiB"))?;
        let overlay = overlay(context)?;
        self.make_dirty(context, &overlay, None)?;
        self.record(context, &overlay, true);
        self.unpin(&overlay)?;
        self.open_staging_for_write()?
            .write_all_at(data, offset)
            .map_err(|error| self.staging_error(error))?;
        self.local.unwritten = false;
        Ok(written)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn setattr_local(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        // An overlay file's mode is kept in the index for a restart: the line
        // is written first, and a chmod whose line cannot be written is
        // refused, changing nothing.
        let recorded = match (perm, self.overlay_ino, overlay(context)) {
            (Some(perm), Some(ino), Ok(overlay)) if self.is_overlay(&overlay) => {
                overlay
                    .classifier()
                    .record_perm(ino, perm & 0o7777)
                    .map_err(|error| crate::classify::index_error(&error))?;
                Some((ino, overlay))
            }
            _ => None,
        };
        let shown = self.local.perm;
        let result = self
            .setattr_apply(context, size, atime, mtime, ctime, perm)
            .and_then(|attr| {
                // A file still clean (a plain chmod, or one with a truncate to
                // its size) has its mode stored before the chmod answers; one
                // that cannot be stored is refused.
                if let (Some(perm), Ok(overlay)) = (perm, overlay(context)) {
                    self.store_clean_mode(&overlay, perm & 0o7777)?;
                }
                Ok(attr)
            });
        if result.is_err() {
            if let Some((ino, overlay)) = recorded {
                overlay.classifier().unrecord_perm(ino);
            }
            // A refused chmod shows the mode from before, as a restart does.
            self.local.perm = shown;
        }
        result
    }

    /// Records `perm` for a clean file at its path in the mounted tree (a
    /// restart undoes an uncommitted rename). Nothing to record for a dirty
    /// file (a checkout stores its mode when it commits it) or one a checkout
    /// removed.
    fn store_clean_mode(&self, overlay: &Overlay, perm: u16) -> VfsResult<()> {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return Ok(());
        };
        if self.removed_by_checkout {
            return Ok(());
        }
        overlay
            .modes()
            .set(origin_path, file_id, self.executable, perm)
            .map_err(|error| crate::mode_store::vfs_error(&error))
    }

    /// The mode [`Self::retire`] keeps for `file_id` with `executable`: only
    /// a clean file whose content stays, or a dirty one committed as
    /// uploaded (`uploaded`), keeps one, and only with the same executable
    /// bit, so a kept mode never hides the bit the new tree gives. The
    /// default mode is kept too, so the file takes no record left by a file
    /// it replaced with the same content.
    fn kept_perm(
        &self,
        file_id: &FileId,
        executable: bool,
        uploaded: Option<&FileId>,
    ) -> Option<u16> {
        let same_clean =
            matches!(&self.state, JjFileState::Clean { file_id: old, .. } if old == file_id);
        let as_uploaded = self.is_dirty() && uploaded == Some(file_id);
        ((same_clean || as_uploaded) && self.executable == executable)
            .then(|| self.local.perm.unwrap_or(default_mode(executable)))
    }

    /// The mode the mode store must hold before a checkout retires this file
    /// as `file_id` at `path` (see [`Self::retire`]), or `None` when it keeps
    /// no mode (it then takes the one on record, [`Self::adopt_mode`]).
    /// `upload` is what the last snapshot uploaded for it (generation, id).
    pub fn mode_change(
        &self,
        file_id: &FileId,
        path: &str,
        executable: bool,
        upload: Option<&(u64, FileId)>,
    ) -> Option<FileMode> {
        let uploaded = match upload {
            Some((generation, uploaded)) if self.generation() == Some(*generation) => {
                Some(uploaded)
            }
            _ => self.local.uploaded.as_ref(),
        };
        let perm = self.kept_perm(file_id, executable, uploaded)?;
        Some(FileMode {
            path: path.to_owned(),
            file_id: file_id.clone(),
            executable,
            perm,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr_apply(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        let executable = perm.map(|perm| perm & 0o111 != 0);
        let executable_changes = executable.is_some_and(|executable| executable != self.executable);
        // A clean file truncated to its known size keeps every byte: nothing
        // to fetch or stage. Like any truncate it still sets mtime and ctime.
        let same_size = size.is_some() && !self.is_dirty() && self.size == size;
        let size = if same_size && !executable_changes {
            // Fail without an overlay like every other truncate.
            overlay(context)?;
            let now = context.clock.now();
            self.local.mtime = Some(now);
            self.local.ctime = Some(now);
            None
        } else {
            size
        };
        if size.is_some() || executable_changes {
            let overlay = overlay(context)?;
            // A truncate keeps at most `size` bytes of the old content, and
            // a clean file's new staging file already has the new length.
            let was_dirty = self.is_dirty();
            self.make_dirty(context, &overlay, size)?;
            self.record(context, &overlay, size.is_some());
            if let Some(executable) = executable {
                self.executable = executable;
            }
            if let Some(size) = size.filter(|_| was_dirty) {
                self.unpin(&overlay)?;
                self.open_staging_for_write()?
                    .set_len(size)
                    .map_err(|error| self.staging_error(error))?;
                self.local.unwritten = false;
            }
        }
        if let Some(perm) = perm {
            self.local.perm = Some(perm & 0o7777);
            // An overlay file's permission bits are kept in the index, for a
            // restart: an ignored secret stays readable by its owner alone.
            if let Ok(overlay) = overlay(context)
                && self.is_overlay(&overlay)
                && let Some(ino) = self.overlay_ino
            {
                overlay.classifier().set_perm(ino, perm & 0o7777);
            }
        }
        self.store_times(atime, mtime);
        if let Some(atime) = atime {
            self.local.atime = Some(atime);
        }
        if let Some(mtime) = mtime {
            self.local.mtime = Some(mtime);
        }
        if let Some(ctime) = ctime {
            self.local.ctime = Some(ctime);
        } else if perm.is_some() || atime.is_some() || mtime.is_some() {
            self.local.ctime = Some(context.clock.now());
        }
        if let Some(held) = &self.held
            && (atime.is_some() || mtime.is_some())
        {
            // The file's own times are the ones shown while the kernel writes
            // to it.
            let mut times = fs::FileTimes::new();
            if let Some(atime) = atime {
                times = times.set_accessed(atime);
            }
            if let Some(mtime) = mtime {
                times = times.set_modified(mtime);
            }
            held.set_times(times)?;
        }
        self.getattr(context)
    }

    pub(super) fn read_dirty(&self, offset: usize, buffer: &mut [u8]) -> VfsResult<usize> {
        let offset = offset as u64;
        let opened = match &self.held {
            Some(held) => held.try_clone(),
            None => fs::File::open(self.staging_path()?),
        };
        let file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound && self.local.unwritten => {
                return Ok(0);
            }
            Err(error) => return Err(self.staging_error(error)),
        };
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read_at(&mut buffer[filled..], offset + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(filled)
    }

    pub(super) fn dirty_attr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        if let Some(held) = &self.held {
            // The kernel writes to this file behind jjfsd's back: its size
            // and times are the file's, never a record from before those
            // writes. And never earlier than what was shown before the file
            // was lent (the file's own times can be older: a restart, a
            // clock jjfsd owns).
            let metadata = held.metadata()?;
            let (atime, mtime, ctime) = self.held_times(context, &metadata);
            let perm = self
                .local
                .perm
                .unwrap_or(if self.executable { 0o755 } else { 0o644 });
            return Ok(BackendAttr {
                size: metadata.len(),
                blksize: 4096,
                atime,
                mtime,
                ctime,
                perm,
                kind: FileType::RegularFile,
            });
        }
        let metadata = match fs::metadata(self.staging_path()?) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == io::ErrorKind::NotFound && self.local.unwritten => None,
            Err(error) => return Err(self.staging_error(error)),
        };
        let size = metadata.as_ref().map_or(0, fs::Metadata::len);
        // A file made as an overlay file shows the times of its bytes file,
        // which a restart keeps; any other shows the times jjfsd recorded.
        let from_file = metadata
            .as_ref()
            .filter(|_| self.overlay_ino.is_some())
            .and_then(|metadata| {
                let ctime = u32::try_from(metadata.ctime_nsec()).ok().and_then(|nanos| {
                    let seconds = u64::try_from(metadata.ctime()).ok()?;
                    Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(seconds, nanos))
                });
                Some((metadata.accessed().ok()?, metadata.modified().ok()?, ctime))
            });
        if let Some((atime, mtime, ctime)) = from_file {
            let mtime = self.local.mtime.unwrap_or(mtime);
            let perm = self
                .local
                .perm
                .unwrap_or(if self.executable { 0o755 } else { 0o644 });
            return Ok(BackendAttr {
                size,
                blksize: 4096,
                atime: self.local.atime.unwrap_or(atime),
                mtime,
                ctime: self.local.ctime.or(ctime).unwrap_or(mtime),
                perm,
                kind: FileType::RegularFile,
            });
        }
        let fallback = *self.time.get_or_insert_with(|| context.clock.now());
        let mtime = self.local.mtime.unwrap_or(fallback);
        let perm = self
            .local
            .perm
            .unwrap_or(if self.executable { 0o755 } else { 0o644 });
        Ok(BackendAttr {
            size,
            blksize: 4096,
            atime: self.local.atime.unwrap_or(mtime),
            mtime,
            ctime: self.local.ctime.unwrap_or(mtime),
            perm,
            kind: FileType::RegularFile,
        })
    }

    /// Pins a dirty file's content for an upload outside the store lock: a
    /// hard link to the staging file, which later changes leave alone. The
    /// caller deletes the pin after the upload. `None` for a clean file.
    pub fn pin_for_upload(&mut self, overlay: &Overlay) -> VfsResult<Option<PathBuf>> {
        let JjFileState::Dirty { staging, .. } = &self.state else {
            return Ok(None);
        };
        let pin = overlay.new_pin_path();
        if self.local.unwritten {
            // A new file never written has no staging file yet.
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(staging)?;
        }
        if self.lent {
            // The kernel may write to this inode behind jjfsd's back, now or
            // through a mapping later: the pin is a copy, so the inode stays
            // in place and nothing ever has to replace it (a copy-away would
            // leave later stores in an inode no name reaches). Content that
            // changed since an earlier pin takes a new generation first, so
            // one generation never stands for two contents.
            self.heal_unseen_writes_with(overlay, false);
            let staging = self.staging_path()?.to_owned();
            if let Err(error) = fs::copy(&staging, &pin) {
                // A copy that failed half way (a full disk) leaves a partial
                // file the walk never hears of.
                remove_if_present(&pin);
                return Err(self.staging_error(error));
            }
            // What the upload will have: the copy, read back. A pin that
            // cannot be read back fails the snapshot (visibly) rather than
            // leave no digest, which the next pin would take for a first look.
            match fs::File::open(&pin).and_then(|file| digest_of(&file)) {
                Ok(digest) => self.digest = Some(digest),
                Err(error) => {
                    remove_if_present(&pin);
                    return Err(self.staging_error(error));
                }
            }
        } else {
            fs::hard_link(staging, &pin).map_err(|error| self.staging_error(error))?;
            self.local.pinned = true;
        }
        Ok(Some(pin))
    }

    /// Makes the file clean again after a checkout committed its content as
    /// `file_id`, at `origin_path` in the new tree, and deletes the staging
    /// file. No handle keeps the staging file open, so open handles go on
    /// reading through `ReadFile`.
    pub fn retire(
        &mut self,
        file_id: FileId,
        origin_path: String,
        executable: bool,
        size: Option<u64>,
    ) {
        // The times tools compare: a dirty file committed as it is (the new id
        // is the one its upload returned) keeps its local mtime; any other new
        // content gets a new one (the clock at the next getattr), so make and
        // editors notice.
        let mut size = size;
        // The new path and content are recorded at the next `getattr`.
        self.recorded = None;
        self.moved = false;
        let as_uploaded = self.is_dirty() && self.local.uploaded.as_ref() == Some(&file_id);
        match &self.state {
            JjFileState::Dirty { staging, .. }
                if self.local.uploaded.as_ref() == Some(&file_id) =>
            {
                self.time = if self.overlay_ino.is_some() {
                    // An overlay file shows the mtime of its bytes file (see
                    // `dirty_attr`); `self.time` is the clean time it had
                    // before it was untracked, which an edit has outdated.
                    self.local.mtime.or_else(|| {
                        fs::metadata(staging)
                            .and_then(|metadata| metadata.modified())
                            .ok()
                    })
                } else {
                    self.local.mtime.or(self.time)
                };
                // The staging file holds the committed bytes: its length
                // spares a `StatFile` when the tree carries no size.
                if size.is_none() {
                    // A lent file may change under us: the length of what was
                    // uploaded, never of the file as it is now.
                    size = match (self.lent, self.digest) {
                        (true, digest) => digest.map(|digest| digest.len),
                        (false, _) => fs::metadata(staging).ok().map(|metadata| metadata.len()),
                    };
                }
            }
            JjFileState::Dirty { .. } => {
                self.time = None;
                self.fresh_time = true;
            }
            JjFileState::Clean { file_id: old, .. } if *old != file_id => {
                self.time = None;
                self.fresh_time = true;
            }
            JjFileState::Clean { .. } => {}
        }
        // Only a clean file whose content stays (a rename or a change of the
        // executable bit) keeps the times set on it, and the mode only if
        // the executable bit stays too (`kept_perm`).
        let same_clean =
            matches!(&self.state, JjFileState::Clean { file_id: old, .. } if *old == file_id);
        let perm = self.kept_perm(&file_id, executable, self.local.uploaded.as_ref());
        self.discard_staging();
        self.state = JjFileState::Clean {
            file_id,
            origin_path,
        };
        self.publish_rules();
        self.size = size;
        self.drop_window();
        self.executable = executable;
        self.local = if same_clean {
            LocalAttrs {
                perm,
                atime: self.local.atime,
                mtime: self.local.mtime,
                ctime: self.local.ctime,
                ..LocalAttrs::default()
            }
        } else if as_uploaded {
            // The same times as while it was dirty, so none goes backwards;
            // the ctime at least as late as the mtime, as a dirty file's. The
            // mode stays too, as on a disk where jj records only the
            // executable bit (a `chmod 600` key must stay 600).
            LocalAttrs {
                perm,
                atime: self.local.atime,
                mtime: self.local.mtime,
                ctime: self.local.ctime.max(self.local.mtime),
                ..LocalAttrs::default()
            }
        } else {
            LocalAttrs::default()
        };
    }

    /// A new, empty file whose staging file `staging` its first write creates,
    /// so a creation that core rolls back leaves nothing on disk. It shows
    /// `perm`, the mode it was created with (the umask applied).
    pub fn new_empty(staging: PathBuf, generation: u64, perm: u16) -> Self {
        let mut file = Self::dirty(staging, generation, perm & 0o111 != 0);
        file.local.perm = Some(perm & 0o7777);
        file.local.unwritten = true;
        file
    }

    /// A new, empty overlay file (an ignored entry): its bytes go to `path`
    /// under the overlay directory, and it takes no generation.
    pub fn new_overlay(path: PathBuf, perm: u16, ino: INodeNo) -> Self {
        let mut file = Self::new_empty(path, OVERLAY_GENERATION, perm);
        file.overlay_ino = Some(ino);
        // Recorded with its index entry, so it comes back after a restart.
        file.local.perm = Some(perm & 0o7777);
        file
    }

    /// An overlay file made from the index: its bytes are already in `path`,
    /// and its times are that file's. `perm` is the permission bits recorded.
    /// `aside` is where a data file that may be mapped is set aside, and
    /// `lent` whether an earlier run lent data files to the kernel
    /// (`Overlay::lent_before_start`).
    pub fn restored_overlay(
        path: PathBuf,
        executable: bool,
        perm: Option<u16>,
        ino: INodeNo,
        aside: crate::overlay::LostDir,
        lent: bool,
    ) -> Self {
        // A file created and never written has no bytes file; this one may be
        // that, so it is read as empty until the first write creates it.
        let mode = if executable { 0o755 } else { 0o644 };
        let mut file = Self::new_empty(path, OVERLAY_GENERATION, mode);
        file.overlay_ino = Some(ino);
        file.local.perm = perm;
        // A session before the restart may have lent it to the kernel, and a
        // mapping made then outlives jjfsd: assume it did, but only if that
        // state directory ever lent anything.
        file.lent = lent;
        file.aside = Some(aside);
        file
    }

    /// How the index records this file once its bytes are at `target` (see
    /// [`Self::demote_to_overlay`]), for the line written before the move.
    pub fn overlay_entry(&self, target: &Path) -> Persist {
        let perm = self
            .local
            .perm
            .unwrap_or(if self.executable { 0o755 } else { 0o644 });
        Persist {
            kind: PersistKind::File {
                executable: self.executable,
            },
            data: target
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            perm: Some(perm),
        }
    }

    /// Makes this clean file an overlay file: its content, fetched now, is
    /// the bytes of the overlay file at `path`, and the committed tree keeps
    /// its own copy. As [`Self::demote_to_overlay`] otherwise. `None` for a
    /// file that is not clean. When the content cannot be fetched the file
    /// stays clean.
    pub fn demote_clean_to_overlay(
        &mut self,
        context: &FsContext<'_>,
        overlay: &Overlay,
        path: PathBuf,
        ino: INodeNo,
    ) -> VfsResult<Option<Persist>> {
        if self.is_dirty() {
            return Ok(None);
        }
        self.make_dirty(context, overlay, None)?;
        match self.demote_to_overlay(overlay, path, ino) {
            Ok(entry) => Ok(entry),
            Err(error) => {
                // Dirty with the committed bytes: a change like any other,
                // announced as one.
                self.record(context, overlay, false);
                Err(error)
            }
        }
    }

    /// A dirty file split off a linked overlay file: `staging` holds a copy
    /// of its bytes (or does not exist yet, for `unwritten`, a file never
    /// written), with the permission bits the overlay file had.
    pub fn split_copy(
        staging: PathBuf,
        generation: u64,
        executable: bool,
        perm: Option<u16>,
        unwritten: bool,
    ) -> Self {
        let mut file = Self::dirty(staging, generation, executable);
        file.local.unwritten = unwritten;
        file.local.perm = perm;
        file
    }

    /// Makes this dirty file an overlay file (an ignored entry): its bytes
    /// move to `path` under the overlay directory, it takes no generation any
    /// more, and its times move with it. Returns how the index records it;
    /// `None` for a clean file, which has no bytes of its own to move.
    ///
    /// A staging file an upload still holds a pin of (a second link to the
    /// same inode) gets its private copy first (`unpin`): the inode that
    /// moves into the overlay may be offered to the kernel, whose writes
    /// must never reach the bytes an upload reads, and a later truncate must
    /// never replace the inode the kernel writes to.
    pub fn demote_to_overlay(
        &mut self,
        overlay: &Overlay,
        path: PathBuf,
        ino: INodeNo,
    ) -> VfsResult<Option<Persist>> {
        if !matches!(self.state, JjFileState::Dirty { .. }) {
            return Ok(None);
        }
        self.unpin(overlay)?;
        let JjFileState::Dirty { staging, .. } = &self.state else {
            return Ok(None);
        };
        match fs::rename(staging, &path) {
            Ok(()) => {}
            // Never written: the bytes file of an overlay file always exists,
            // empty here, as a record without one names nothing.
            Err(error) if error.kind() == io::ErrorKind::NotFound && self.local.unwritten => {
                fs::File::create_new(&path)?;
            }
            Err(error) => return Err(error.into()),
        }
        self.state = JjFileState::Dirty {
            staging: path.clone(),
            generation: OVERLAY_GENERATION,
        };
        self.overlay_ino = Some(ino);
        let perm = self
            .local
            .perm
            .unwrap_or(if self.executable { 0o755 } else { 0o644 });
        self.local.perm = Some(perm);
        self.store_times(self.local.atime, self.local.mtime);
        self.publish_rules();
        Ok(Some(Persist {
            kind: PersistKind::File {
                executable: self.executable,
            },
            data: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            perm: Some(perm),
        }))
    }

    /// Hands the deletion of this overlay file's bytes to `classifier` (see
    /// `discard_staging`).
    pub fn own_bytes_by(&mut self, classifier: Arc<crate::classify::Classifier>) {
        if self.bytes_owner.is_none()
            && let JjFileState::Dirty { staging, .. } = &self.state
        {
            classifier.add_bytes_user(staging.clone());
        }
        self.bytes_owner = Some(classifier);
    }

    /// Writes the file's current bytes to the new file `dest` (a clean file's
    /// from jj-daemon, a dirty one's from its staging file), for
    /// [`Self::become_overlay`]. Removes `dest` again on failure. Never
    /// changes the file.
    pub fn copy_for_overlay(&mut self, context: &FsContext<'_>, dest: &Path) -> VfsResult<()> {
        let copied = match &self.state {
            JjFileState::Clean { .. } => {
                let bytes = self.fetch_checked(context, None)?;
                fs::write(dest, &bytes).map_err(VfsError::from)
            }
            JjFileState::Dirty { staging, .. } => match fs::copy(staging, dest) {
                Ok(_) => Ok(()),
                // A file created and not written has no staging file yet.
                Err(error) if error.kind() == io::ErrorKind::NotFound && self.local.unwritten => {
                    fs::write(dest, b"").map_err(VfsError::from)
                }
                Err(error) => Err(self.staging_error(error)),
            },
        };
        if copied.is_err() {
            remove_if_present(dest);
        }
        copied
    }

    /// Makes this file the overlay file whose bytes are in `data` (made by
    /// [`Self::copy_for_overlay`]): the same inode `ino`, no generation, and no
    /// staging file of its own any more. An upload that still holds a pin of
    /// the old staging file keeps its link. Returns the permission bits the
    /// index records.
    ///
    /// The file keeps the times it shows now: the new bytes file is newer than
    /// the file it stands for, and stock jj leaves an untracked file alone.
    ///
    /// A file lent to the kernel moves its own inode into `data` instead
    /// (replacing the copy), as a demotion by the rules does: a store through
    /// a mapping that outlives the handle then reaches the file that stays at
    /// the path, not a set-aside one. It stays lent. If the move is not
    /// possible the copy serves and the lent inode is set aside.
    pub fn become_overlay(
        &mut self,
        context: &FsContext<'_>,
        overlay: &Overlay,
        data: PathBuf,
        ino: INodeNo,
    ) -> u16 {
        self.keep_shown_times(context);
        if !self.move_lent_into(overlay, &data) {
            self.discard_staging();
        }
        self.state = JjFileState::Dirty {
            staging: data,
            generation: OVERLAY_GENERATION,
        };
        self.overlay_ino = Some(ino);
        self.drop_window();
        self.size = None;
        self.local.pinned = false;
        self.local.uploaded = None;
        self.local.unwritten = false;
        let perm = self
            .local
            .perm
            .unwrap_or(if self.executable { 0o755 } else { 0o644 });
        self.local.perm = Some(perm);
        // Times set locally move into the bytes file, as for any overlay file.
        self.store_times(self.local.atime, self.local.mtime);
        self.publish_rules();
        perm
    }

    /// Renames the lent staging file over `data` (see
    /// [`Self::become_overlay`]); `false`, with nothing changed, for any file
    /// that is not lent or whose bytes another record names.
    fn move_lent_into(&mut self, overlay: &Overlay, data: &Path) -> bool {
        if !self.lent || self.held.is_some() {
            return false;
        }
        if !matches!(self.state, JjFileState::Dirty { .. }) || self.unpin(overlay).is_err() {
            return false;
        }
        let JjFileState::Dirty { staging, .. } = &self.state else {
            return false;
        };
        let staging = staging.clone();
        // Another record names these bytes: they stay in place for it.
        if let Some(classifier) = &self.bytes_owner
            && classifier.names_bytes_file(&staging)
        {
            return false;
        }
        if fs::rename(&staging, data).is_err() {
            return false;
        }
        // A file that was an overlay file before keeps a record of the old
        // bytes file until it is retired: hand that over, as a discard does
        // (the path is gone, so only the record and the count are settled).
        if let Some(classifier) = &self.bytes_owner
            && self.handed_over.as_ref() != Some(&staging)
        {
            classifier.discard_bytes(staging.clone());
            self.handed_over = Some(staging);
        }
        if let Some(cell) = &self.rules {
            cell.set(RuleBytes::Gone);
        }
        true
    }

    /// Records the times the file shows now as set locally, so that they
    /// survive a change of the bytes file that serves it.
    fn keep_shown_times(&mut self, context: &FsContext<'_>) {
        let shown = match &self.state {
            JjFileState::Clean { .. } => {
                let time = *self.time.get_or_insert_with(|| context.clock.now());
                Some((
                    self.local.atime.unwrap_or(time),
                    self.local.mtime.unwrap_or(time),
                    self.local.ctime.unwrap_or(time),
                ))
            }
            JjFileState::Dirty { .. } => self
                .dirty_attr(context)
                .ok()
                .map(|attr| (attr.atime, attr.mtime, attr.ctime)),
        };
        if let Some((atime, mtime, ctime)) = shown {
            self.local.atime.get_or_insert(atime);
            self.local.mtime.get_or_insert(mtime);
            self.local.ctime.get_or_insert(ctime);
        }
    }

    /// Whether this file is an overlay file now: made as one, and not made a
    /// normal entry since.
    pub fn is_overlay(&self, overlay: &Overlay) -> bool {
        self.generation() == Some(OVERLAY_GENERATION)
            && self
                .overlay_ino
                .is_some_and(|ino| overlay.classifier().is_ignored_node(ino))
    }

    /// Gives a file that stopped being an overlay file the real generation
    /// `generation`, so checkout can retire it like any dirty file. Does
    /// nothing for any other file.
    pub fn heal_generation(&mut self, generation: u64) {
        if let JjFileState::Dirty {
            generation: own, ..
        } = &mut self.state
            && *own == OVERLAY_GENERATION
        {
            *own = generation;
        }
    }

    /// The data file of an overlay file for the kernel to read and write
    /// directly (FUSE passthrough), or `None` for the standard path. Offered
    /// for every open of an overlay file that is not a rule file, and never
    /// for another class: the kernel's writes bypass jjfsd, so only a file no
    /// snapshot reads is safe to give away.
    ///
    /// Until the inode's last handle is released the file stays an overlay
    /// file, whatever happens to its class meanwhile (see `Classifier::hold`),
    /// so the bytes the kernel writes are never pinned, uploaded or retired
    /// behind its back. Afterwards a mapping can still write (see `lent`).
    ///
    /// Nothing about the file changes until the kernel uses the offer, but
    /// that is only known when it does not (`offer_unused` puts it all back).
    pub(super) fn offer_backing_file(
        &mut self,
        context: &FsContext<'_>,
        _flags: OpenFlags,
    ) -> Option<BackingFile> {
        let overlay = overlay(context).ok()?;
        if !self.is_overlay(&overlay) {
            return None;
        }
        if self.held.is_none() {
            let ino = self.overlay_ino?;
            // Each held file keeps a descriptor open: past a bound (below the
            // process's limit, which tracked files and uploads need too) the
            // file is served by jjfsd, as when the kernel refuses.
            if !overlay.take_hold_slot() {
                return None;
            }
            // What is shown now is the floor of what is shown while held.
            let shown = self
                .dirty_attr(context)
                .ok()
                .map(|attr| (attr.atime, attr.mtime, attr.ctime));
            let Ok(path) = self.staging_path().map(Path::to_owned) else {
                overlay.give_back_hold_slot();
                return None;
            };
            let existed = path.exists();
            // A file created and never written has no data file yet.
            let Ok(file) = OpenOptions::new()
                .read(true)
                .write(true)
                .create(self.local.unwritten)
                .truncate(false)
                .open(&path)
            else {
                overlay.give_back_hold_slot();
                return None;
            };
            let created = !existed && self.local.unwritten;
            if !overlay.classifier().hold(ino) {
                if created {
                    remove_if_present(&path);
                }
                overlay.give_back_hold_slot();
                return None;
            }
            self.undo = Some(OfferUndo {
                lent: self.lent,
                unwritten: self.local.unwritten,
                created,
            });
            self.floor = shown;
            self.lent = true;
            self.aside = Some(overlay.lost_dir());
            self.local.unwritten = false;
            self.held = Some(file);
        }
        let file = self.held.as_ref()?.try_clone().ok();
        self.offers += 1;
        // Before the kernel gets the file, so that no run lends one without
        // leaving the marker a restart reads. Without the marker there is no
        // offer: the file is served by jjfsd.
        let marker = overlay.note_offer();
        let Some(file) = file.filter(|_| marker.is_ok()) else {
            match marker {
                Err(error) => {
                    tracing::warn!("cannot record that a data file is lent, so none is: {error}");
                }
                Ok(()) => overlay.note_offer_declined(),
            }
            self.withdraw_offer(context);
            return None;
        };
        Some(BackingFile {
            file,
            scope: BackingScope::Overlay,
        })
    }

    /// An offer was not used: the kernel refused the file, so that open is
    /// served by jjfsd. With no other offer left (each use of one is paid by
    /// the release), the kernel never had the file: everything the offer did
    /// is undone, the times and the record included (none was touched).
    pub(super) fn offer_unused(&mut self, context: &FsContext<'_>) {
        if let Ok(overlay) = overlay(context) {
            overlay.note_offer_declined();
        }
        self.withdraw_offer(context);
    }

    /// Takes one offer back (see [`Self::offer_unused`]).
    fn withdraw_offer(&mut self, context: &FsContext<'_>) {
        self.offers = self.offers.saturating_sub(1);
        if self.offers > 0 {
            return;
        }
        let Some(held) = self.held.take() else {
            return;
        };
        if let Some(undo) = self.undo.take() {
            self.lent = undo.lent;
            self.local.unwritten = undo.unwritten;
            if undo.created
                && held.metadata().is_ok_and(|metadata| metadata.len() == 0)
                && let Ok(path) = self.staging_path()
            {
                remove_if_present(path);
            }
        }
        self.end_hold(context);
    }

    /// The last handle is released: nothing writes through a handle behind
    /// jjfsd's back any more. What jjfsd showed becomes its record (so the
    /// times never go backwards). A mapping may still write afterwards, which
    /// `heal_unseen_writes` finds by content.
    pub(super) fn release_backing_file(&mut self, context: &FsContext<'_>) {
        self.offers = 0;
        self.undo = None;
        let Some(held) = self.held.take() else {
            return;
        };
        if let Ok(metadata) = held.metadata() {
            let (atime, mtime, ctime) = self.held_times(context, &metadata);
            self.local.atime = Some(atime);
            self.local.mtime = Some(mtime);
            self.local.ctime = Some(ctime);
        }
        self.end_hold(context);
    }

    /// Ends the classifier's hold; a class change that waited for it is
    /// announced, so the next snapshot makes it.
    fn end_hold(&mut self, context: &FsContext<'_>) {
        self.floor = None;
        if let Ok(overlay) = overlay(context) {
            overlay.give_back_hold_slot();
        }
        if let (Some(ino), Ok(overlay)) = (self.overlay_ino, overlay(context))
            && overlay.classifier().release_hold(ino)
        {
            overlay.record_mutation();
        }
    }

    /// The times of a held file: the data file's, but never earlier than
    /// jjfsd's record (or, without one, the times shown when the file was
    /// offered: a file restored after a restart has no record, and the clock
    /// would make an untouched file look newer than what was built from it).
    fn held_times(
        &mut self,
        context: &FsContext<'_>,
        metadata: &fs::Metadata,
    ) -> (SystemTime, SystemTime, SystemTime) {
        let (floor_atime, floor_mtime, floor_ctime) = match self.floor {
            Some(floor) => floor,
            None => {
                let now = *self.time.get_or_insert_with(|| context.clock.now());
                (now, now, now)
            }
        };
        let recorded = self.local.mtime.unwrap_or(floor_mtime);
        let mtime = metadata.modified().unwrap_or(recorded).max(recorded);
        let atime = metadata
            .accessed()
            .unwrap_or(floor_atime)
            .max(self.local.atime.unwrap_or(floor_atime));
        let ctime = ctime_of(metadata).max(self.local.ctime.unwrap_or(floor_ctime));
        (atime, mtime, ctime)
    }

    /// The digest of the data file now.
    fn current_digest(&self) -> Option<Digest> {
        let file = match &self.held {
            Some(held) => held.try_clone().ok()?,
            None => fs::File::open(self.staging_path().ok()?).ok()?,
        };
        digest_of(&file).ok()
    }

    /// Writes the kernel made to a data file after the last snapshot pinned it
    /// (a mapping outlives the handle it was made through) are changes no
    /// snapshot has: such a dirty file takes a new generation, so a checkout
    /// of an older snapshot keeps it and the next snapshot reports it again.
    /// Does nothing for a file never lent, an overlay file or a clean one.
    ///
    /// Judged by content (see [`Digest`]): the whole data file is read, but
    /// only of a lent file that was promoted and pinned, which is rare. A file
    /// with no digest was never pinned, so nothing says what a snapshot saw:
    /// here that counts as changed (a checkout must not retire what it cannot
    /// vouch for).
    pub fn heal_unseen_writes(&mut self, overlay: &Overlay) {
        self.heal_unseen_writes_with(overlay, true);
    }

    /// `unknown_is_change`: whether a file with no digest counts as changed.
    /// Not at a pin: the first pin is the first look, not a change.
    fn heal_unseen_writes_with(&mut self, overlay: &Overlay, unknown_is_change: bool) {
        if !self.lent || self.held.is_some() || self.generation().is_none_or(is_overlay_generation)
        {
            return;
        }
        let now = self.current_digest();
        match (self.digest, now) {
            (Some(seen), Some(now)) if seen == now => return,
            (None, _) if !unknown_is_change => return,
            _ => {}
        }
        // A data file that cannot be read now (`now` is `None`) counts as
        // changed too: nothing vouches that the snapshot saw its bytes.
        if let JjFileState::Dirty { generation, .. } = &mut self.state {
            *generation = overlay.record_mutation();
        }
        self.local.uploaded = None;
        self.digest = now;
    }

    /// Makes this file the source of a `.gitignore`'s rules: `cell` always
    /// says where its bytes are.
    pub fn attach_rules(&mut self, cell: Arc<RuleCell>) {
        self.rules = Some(cell);
        self.publish_rules();
    }

    fn publish_rules(&self) {
        let Some(cell) = &self.rules else {
            return;
        };
        cell.set(match &self.state {
            JjFileState::Clean {
                file_id,
                origin_path,
            } => RuleBytes::Clean {
                file_id: file_id.clone(),
                origin_path: origin_path.clone(),
            },
            JjFileState::Dirty { staging, .. } => RuleBytes::Staging(staging.clone()),
        });
    }

    /// Records the id the snapshot's upload returned for the current content.
    /// A later change of the content forgets it.
    pub fn note_upload(&mut self, file_id: FileId) {
        self.local.uploaded = Some(file_id);
    }

    /// Deletes the staging file of a dirty file that no entry and no handle
    /// reaches any more. The file stays dirty, without content.
    ///
    /// Never called when the store drops a file: a shutdown drops every node,
    /// and its unsnapshotted bytes must survive for the next run's `lost-`
    /// directory. Once `forget` evicts inodes, eviction must not delete
    /// staging files either.
    ///
    /// A file the kernel may still write to (see `lent`) is set aside in
    /// `lost-`, not deleted: a store through a mapping that lands later must
    /// reach a file somebody can find.
    pub fn discard_staging(&mut self) {
        self.discard(self.lent);
    }

    /// [`Self::discard_staging`] for a file no entry reaches any more (an
    /// unlinked file, closed): the user deleted it, so there is no entry a
    /// late store could be lost from, and setting aside every deleted build
    /// output would fill the disk.
    ///
    /// Unless a checkout removed it (`set_removed_by_checkout`): then the user
    /// did not delete it, and a lent file is set aside like a retired one.
    pub fn discard_unreachable_staging(&mut self) {
        self.discard(self.lent && self.removed_by_checkout);
    }

    /// A checkout removed this file from the workspace (the new tree lacks
    /// it); see [`Self::discard_unreachable_staging`].
    ///
    /// Never reset: the file has no name left, and an inode a checkout
    /// removed is not linked again.
    pub fn set_removed_by_checkout(&mut self) {
        self.removed_by_checkout = true;
    }

    fn discard(&mut self, set_aside: bool) {
        if let JjFileState::Dirty { staging, .. } = &self.state {
            let named_elsewhere = set_aside
                && self
                    .bytes_owner
                    .as_ref()
                    .is_some_and(|classifier| classifier.names_bytes_file(staging));
            if named_elsewhere {
                // Another record names these bytes (a name of the file that
                // waits to be linked): they are that name's, in place, and
                // its inode is the one a mapping reaches. As for a deletion
                // (`Classifier::discard_bytes`), a record that names them
                // decides.
                tracing::debug!("keeping {}: a record still names it", staging.display());
            } else if set_aside && let Some(aside) = &self.aside {
                aside.set_aside_data_file(
                    staging,
                    "the data file was lent to the kernel, which may still write to it",
                );
            } else if set_aside {
                tracing::error!(
                    "not deleting {}, which the kernel may still write to",
                    staging.display()
                );
            } else {
                match &self.bytes_owner {
                    // Handed over once already: by now another inode may use
                    // it.
                    Some(_) if self.handed_over.as_ref() == Some(staging) => {}
                    // An overlay file's record may still be on disk (its
                    // removal queued after a failed append): its bytes go
                    // after it, or a crash would bring the record back as an
                    // empty file.
                    Some(classifier) => {
                        classifier.discard_bytes(staging.clone());
                        self.handed_over = Some(staging.clone());
                    }
                    None => remove_if_present(staging),
                }
            }
            if let Some(cell) = &self.rules {
                cell.set(RuleBytes::Gone);
            }
        }
        if set_aside {
            self.lent = false;
            self.digest = None;
        }
        self.local.pinned = false;
    }
}
