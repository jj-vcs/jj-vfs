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
//!   file dirty: its content (the cached copy, or one `ReadFile`) goes into a
//!   new staging file under the overlay's state directory, which then serves
//!   every read and write. A content cached by an earlier read is reused; a
//!   truncate otherwise fetches only the bytes it keeps (none for a truncate to
//!   0) and caches none of them. A failed fetch, or a reply shorter or longer
//!   than the bytes wanted (the prefix, or the size, known or asked with
//!   `StatFile`), leaves the file clean (`EIO`). An empty file needs no fetch,
//!   so it can be overwritten while jj-daemon is away. A truncate to exactly
//!   the known size changes no content: no fetch, the file stays clean.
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
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;

use super::JjFile;
use super::JjFileState;
use crate::cas::FileId;
use crate::overlay::Overlay;

/// What a file records about local changes besides its content.
#[derive(Clone, Debug, Default)]
pub(super) struct LocalAttrs {
    /// Permission bits from the last chmod, if any.
    perm: Option<u16>,
    atime: Option<SystemTime>,
    mtime: Option<SystemTime>,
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
    /// create it.
    fn open_staging_for_write(&self) -> VfsResult<fs::File> {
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
        // Only the whole content is cached, and only a cached one goes back
        // to the cache when the staging file cannot be written.
        let (content, whole) = match (self.content.take(), keep) {
            (Some(content), _) => (content, true),
            (None, Some(0)) => (Vec::new(), false),
            (None, Some(keep)) if self.size.is_none_or(|size| keep < size) => {
                (self.fetch_checked(context, Some(keep))?, false)
            }
            (None, _) => {
                self.clean_content(context)?;
                (self.content.take().unwrap_or_default(), true)
            }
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
            if whole {
                self.content = Some(content);
            }
            return Err(error.into());
        }
        if let Some(origin_path) = self.origin_path() {
            overlay.note_staging_origin(&staging, crate::manifest::Origin::Committed(origin_path));
        }
        self.state = JjFileState::Dirty {
            staging,
            generation: 0,
        };
        self.size = None;
        self.local.pinned = false;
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
        let bytes = context.block_on(cas.read_file(workspace, origin_path, file_id, 0, ask))?;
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

    fn reply_error(origin_path: &str, got: u64, expected: &str) -> VfsError {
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
        let next = overlay.record_mutation();
        if let JjFileState::Dirty { generation, .. } = &mut self.state {
            *generation = next;
        }
        let now = context.clock.now();
        self.local.ctime = Some(now);
        if content_changed {
            self.local.mtime = Some(now);
            self.local.uploaded = None;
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
        let file =
            fs::File::open(self.staging_path()?).map_err(|error| self.staging_error(error))?;
        let synced = if datasync {
            file.sync_data()
        } else {
            file.sync_all()
        };
        synced.map_err(|error| self.staging_error(error))?;
        // An fsync error (EIO, ENOSPC) goes back to the application as is.
        let overlay = overlay(context)?;
        overlay.sync_staging_dir()?;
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
        }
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
        self.getattr(context)
    }

    pub(super) fn read_dirty(&self, offset: usize, buffer: &mut [u8]) -> VfsResult<usize> {
        let offset = offset as u64;
        let file = match fs::File::open(self.staging_path()?) {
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
        let size = match fs::metadata(self.staging_path()?) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound && self.local.unwritten => 0,
            Err(error) => return Err(self.staging_error(error)),
        };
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
        fs::hard_link(staging, &pin).map_err(|error| self.staging_error(error))?;
        self.local.pinned = true;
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
        let as_uploaded = self.is_dirty() && self.local.uploaded.as_ref() == Some(&file_id);
        match &self.state {
            JjFileState::Dirty { staging, .. }
                if self.local.uploaded.as_ref() == Some(&file_id) =>
            {
                self.time = self.local.mtime.or(self.time);
                // The staging file holds the committed bytes: its length
                // spares a `StatFile` when the tree carries no size.
                if size.is_none() {
                    size = fs::metadata(staging).ok().map(|metadata| metadata.len());
                }
            }
            JjFileState::Dirty { .. } => {
                self.time = None;
            }
            JjFileState::Clean { file_id: old, .. } if *old != file_id => {
                self.time = None;
            }
            JjFileState::Clean { .. } => {}
        }
        // Only a clean file whose content stays (a rename or a change of the
        // executable bit) keeps the times set on it, and the mode only if
        // the executable bit stays too: a kept mode must not hide the bit
        // the new tree gives.
        let same_clean =
            matches!(&self.state, JjFileState::Clean { file_id: old, .. } if *old == file_id);
        self.discard_staging();
        self.state = JjFileState::Clean {
            file_id,
            origin_path,
        };
        self.size = size;
        self.content = None;
        let same_bit = self.executable == executable;
        self.executable = executable;
        self.local = if same_clean {
            LocalAttrs {
                perm: self.local.perm.filter(|_| same_bit),
                atime: self.local.atime,
                mtime: self.local.mtime,
                ctime: self.local.ctime,
                ..LocalAttrs::default()
            }
        } else if as_uploaded {
            // The same times as while it was dirty, so none goes backwards;
            // the ctime at least as late as the mtime, as a dirty file's.
            LocalAttrs {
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
    /// so a creation that core rolls back leaves nothing on disk.
    pub fn new_empty(staging: PathBuf, generation: u64, executable: bool) -> Self {
        let mut file = Self::dirty(staging, generation, executable);
        file.local.unwritten = true;
        file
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
    pub fn discard_staging(&mut self) {
        if let JjFileState::Dirty { staging, .. } = &self.state {
            remove_if_present(staging);
        }
        self.local.pinned = false;
    }
}
