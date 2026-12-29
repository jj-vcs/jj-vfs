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

//! The write side of [`JjFile`]: what a [`LocalFile`] needs from outside, and
//! lending its data file to the kernel. Owner: package A6.
//!
//! * The content that a change keeps comes with one `ReadFile`. A failed fetch,
//!   or a reply shorter or longer than the bytes wanted (the prefix, or the
//!   size, known or asked with `StatFile`), leaves the file clean (`EIO`). An
//!   empty file needs no fetch, so it can be overwritten while jj-daemon is
//!   away. A truncate to exactly the known size changes no content: no fetch,
//!   the file stays clean.
//! * What was kept for reads of the clean file is dropped when it turns dirty
//!   and when a checkout retires it.
//! * The rest is `LocalFile`'s.

use std::fs::OpenOptions;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use core_vfs_reimpl::backends::FileBackend as _;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::BackingFile;
use core_vfs_reimpl::filesystem::BackingScope;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;

use super::JjFile;
use super::JjFileState;
use crate::cas::FileId;
use crate::classify::RuleCell;
use crate::content::reply_error;
use crate::local_file::LocalChanges;
use crate::local_file::LocalFile;
use crate::local_file::remove_if_present;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;

/// What a declined offer puts back.
pub(super) struct OfferUndo {
    lent: bool,
    unwritten: bool,
    /// The offer created the (empty) data file of a file never written.
    created: bool,
}

fn overlay(context: &FsContext<'_>) -> VfsResult<Arc<Overlay>> {
    context.extensions.require::<Arc<Overlay>>().cloned()
}

fn offset_of(offset: i64) -> VfsResult<u64> {
    u64::try_from(offset).map_err(|_| VfsError::invalid_argument("negative file offset"))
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
fn fetch_checked(
    file: &mut LocalFile,
    context: &FsContext<'_>,
    length: Option<u64>,
) -> VfsResult<Vec<u8>> {
    let JjFileState::Clean {
        file_id,
        origin_path,
    } = &file.state
    else {
        return Err(VfsError::internal("content of a dirty file"));
    };
    // Nothing to download: an empty file, or no bytes asked for.
    if file.size == Some(0) || length == Some(0) {
        return Ok(Vec::new());
    }
    let (cas, workspace) = super::cas_and_workspace(context)?;
    if file.size.is_none() && length.is_none() {
        let size = context.block_on(cas.stat_file(workspace, origin_path, file_id))?;
        file.size = Some(size);
    }
    let ask = match (length, file.size) {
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
        file.size,
    ))?;
    let got = bytes.len() as u64;
    if let Some(ask) = ask
        && got > ask
    {
        // A CasClient that does not hold to the length it was given.
        return Err(reply_error(origin_path, got, &format!("at most {ask}")));
    }
    let size = match file.size {
        Some(size) => size,
        None if length.is_some_and(|length| got == length) => return Ok(bytes),
        None => {
            let size = context.block_on(cas.stat_file(workspace, origin_path, file_id))?;
            file.size = Some(size);
            size
        }
    };
    let expected = length.map_or(size, |length| length.min(size));
    if got != expected {
        return Err(reply_error(origin_path, got, &expected.to_string()));
    }
    Ok(bytes)
}

impl JjFile {
    /// See [`LocalFile::is_unwritten`].
    pub fn is_unwritten(&self) -> bool {
        self.file.is_unwritten()
    }

    /// A clean file that is about to turn dirty needs nothing it kept for its
    /// reads any more.
    fn leave_clean(&mut self) {
        if !self.is_dirty() {
            self.drop_window();
        }
    }

    pub(super) fn write_local(
        &mut self,
        context: &FsContext<'_>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let offset = offset_of(offset)?;
        let overlay = overlay(context)?;
        self.leave_clean();
        self.file.write(
            context.clock,
            &overlay,
            offset,
            data,
            &mut |file, length| fetch_checked(file, context, length),
        )
    }

    pub(super) fn setattr_local(
        &mut self,
        context: &FsContext<'_>,
        changes: LocalChanges,
    ) -> VfsResult<BackendAttr> {
        let overlay = overlay(context).ok();
        if overlay.is_some() && self.file.stages(changes.size, changes.perm) {
            self.leave_clean();
        }
        let changed = self.file.setattr(
            context.clock,
            overlay.as_deref(),
            changes,
            &mut |file, length| fetch_checked(file, context, length),
        )?;
        match changed {
            Some(attr) => Ok(attr),
            None => self.getattr(context),
        }
    }

    pub(super) fn sync_local(&mut self, context: &FsContext<'_>, datasync: bool) -> VfsResult<()> {
        self.file.sync(overlay(context).ok().as_deref(), datasync)
    }

    /// See [`LocalFile::pin_for_upload`].
    pub fn pin_for_upload(&mut self, overlay: &Overlay) -> VfsResult<Option<PathBuf>> {
        self.file.pin_for_upload(overlay)
    }

    /// See [`LocalFile::retire`].
    pub fn retire(
        &mut self,
        file_id: FileId,
        origin_path: String,
        executable: bool,
        size: Option<u64>,
    ) {
        self.drop_window();
        self.file.retire(file_id, origin_path, executable, size);
    }

    /// See [`LocalFile::new_empty`].
    pub fn new_empty(staging: PathBuf, generation: u64, perm: u16) -> Self {
        Self::with(LocalFile::new_empty(staging, generation, perm))
    }

    /// See [`LocalFile::new_overlay`].
    pub fn new_overlay(path: PathBuf, perm: u16, ino: INodeNo) -> Self {
        Self::with(LocalFile::new_overlay(path, perm, ino))
    }

    /// See [`LocalFile::restored_overlay`].
    pub fn restored_overlay(
        path: PathBuf,
        executable: bool,
        perm: Option<u16>,
        ino: INodeNo,
        aside: crate::overlay::LostDir,
        lent: bool,
    ) -> Self {
        Self::with(LocalFile::restored_overlay(
            path, executable, perm, ino, aside, lent,
        ))
    }

    /// See [`LocalFile::may_be_mapped`].
    pub fn may_be_mapped(&mut self, aside: crate::overlay::LostDir, lent: bool) {
        self.file.may_be_mapped(aside, lent);
    }

    /// See [`LocalFile::overlay_entry`].
    pub fn overlay_entry(&self, target: &Path) -> Persist {
        self.file.overlay_entry(target)
    }

    /// See [`LocalFile::demote_clean_to_overlay`].
    pub fn demote_clean_to_overlay(
        &mut self,
        context: &FsContext<'_>,
        overlay: &Overlay,
        path: PathBuf,
        ino: INodeNo,
    ) -> VfsResult<Option<Persist>> {
        self.leave_clean();
        self.file
            .demote_clean_to_overlay(context.clock, overlay, path, ino, &mut |file, length| {
                fetch_checked(file, context, length)
            })
    }

    /// See [`LocalFile::split_copy`].
    pub fn split_copy(
        staging: PathBuf,
        generation: u64,
        executable: bool,
        perm: Option<u16>,
        unwritten: bool,
    ) -> Self {
        Self::with(LocalFile::split_copy(
            staging, generation, executable, perm, unwritten,
        ))
    }

    /// See [`LocalFile::demote_to_overlay`].
    pub fn demote_to_overlay(
        &mut self,
        overlay: &Overlay,
        path: PathBuf,
        ino: INodeNo,
    ) -> VfsResult<Option<Persist>> {
        self.file.demote_to_overlay(overlay, path, ino)
    }

    /// See [`LocalFile::own_bytes_by`].
    pub fn own_bytes_by(&mut self, classifier: Arc<crate::classify::Classifier>) {
        self.file.own_bytes_by(classifier);
    }

    /// See [`LocalFile::copy_for_overlay`].
    pub fn copy_for_overlay(&mut self, context: &FsContext<'_>, dest: &Path) -> VfsResult<()> {
        self.file.copy_for_overlay(dest, &mut |file, length| {
            fetch_checked(file, context, length)
        })
    }

    /// See [`LocalFile::become_overlay`].
    pub fn become_overlay(
        &mut self,
        context: &FsContext<'_>,
        overlay: &Overlay,
        data: PathBuf,
        ino: INodeNo,
    ) -> u16 {
        self.drop_window();
        self.file.become_overlay(context.clock, overlay, data, ino)
    }

    /// See [`LocalFile::is_overlay`].
    pub fn is_overlay(&self, overlay: &Overlay) -> bool {
        self.file.is_overlay(overlay)
    }

    /// See [`LocalFile::heal_generation`].
    pub fn heal_generation(&mut self, generation: u64) {
        self.file.heal_generation(generation);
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
        if !self.file.is_overlay(&overlay) {
            return None;
        }
        if self.file.held.is_none() {
            let ino = self.file.overlay_ino?;
            // Each held file keeps a descriptor open: past a bound (below the
            // process's limit, which tracked files and uploads need too) the
            // file is served by jjfsd, as when the kernel refuses.
            if !overlay.take_hold_slot() {
                return None;
            }
            // What is shown now is the floor of what is shown while held.
            let shown = self
                .file
                .dirty_attr(context.clock)
                .ok()
                .map(|attr| (attr.atime, attr.mtime, attr.ctime));
            let Ok(path) = self.file.staging_path().map(Path::to_owned) else {
                overlay.give_back_hold_slot();
                return None;
            };
            let existed = path.exists();
            // A file created and never written has no data file yet.
            let Ok(file) = OpenOptions::new()
                .read(true)
                .write(true)
                .create(self.file.local.unwritten)
                .truncate(false)
                .open(&path)
            else {
                overlay.give_back_hold_slot();
                return None;
            };
            let created = !existed && self.file.local.unwritten;
            if !overlay.classifier().hold(ino) {
                if created {
                    remove_if_present(&path);
                }
                overlay.give_back_hold_slot();
                return None;
            }
            self.undo = Some(OfferUndo {
                lent: self.file.lent,
                unwritten: self.file.local.unwritten,
                created,
            });
            self.file.floor = shown;
            self.file.lent = true;
            self.file.aside = Some(Box::new(overlay.lost_dir()));
            self.file.local.unwritten = false;
            self.file.held = Some(file);
        }
        let file = self.file.held.as_ref()?.try_clone().ok();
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
        let Some(held) = self.file.held.take() else {
            return;
        };
        if let Some(undo) = self.undo.take() {
            self.file.lent = undo.lent;
            self.file.local.unwritten = undo.unwritten;
            if undo.created
                && held.metadata().is_ok_and(|metadata| metadata.len() == 0)
                && let Ok(path) = self.file.staging_path()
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
        let Some(held) = self.file.held.take() else {
            return;
        };
        if let Ok(metadata) = held.metadata() {
            let (atime, mtime, ctime) = self.file.held_times(context.clock, &metadata);
            self.file.local.atime = Some(atime);
            self.file.local.mtime = Some(mtime);
            self.file.local.ctime = Some(ctime);
        }
        self.end_hold(context);
    }

    /// Ends the classifier's hold; a class change that waited for it is
    /// announced, so the next snapshot makes it.
    fn end_hold(&mut self, context: &FsContext<'_>) {
        self.file.floor = None;
        if let Ok(overlay) = overlay(context) {
            overlay.give_back_hold_slot();
        }
        if let (Some(ino), Ok(overlay)) = (self.file.overlay_ino, overlay(context))
            && overlay.classifier().release_hold(ino)
        {
            overlay.record_mutation();
        }
    }

    /// See [`LocalFile::heal_unseen_writes`].
    pub fn heal_unseen_writes(&mut self, overlay: &Overlay) {
        self.file.heal_unseen_writes(overlay);
    }

    /// See [`LocalFile::attach_rules`].
    pub fn attach_rules(&mut self, cell: Arc<RuleCell>) {
        self.file.attach_rules(cell);
    }

    /// See [`LocalFile::note_upload`].
    pub fn note_upload(&mut self, file_id: FileId) {
        self.file.note_upload(file_id);
    }

    /// See [`LocalFile::discard_staging`].
    pub fn discard_staging(&mut self) {
        self.file.discard_staging();
    }

    /// See [`LocalFile::discard_unreachable_staging`].
    pub fn discard_unreachable_staging(&mut self) {
        self.file.discard_unreachable_staging();
    }

    /// See [`LocalFile::set_removed_by_checkout`].
    pub fn set_removed_by_checkout(&mut self) {
        self.file.set_removed_by_checkout();
    }
}
