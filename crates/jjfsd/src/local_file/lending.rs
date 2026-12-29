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

//! Lends the data file of an ignored file to the kernel, which then reads and
//! writes it without asking jjfsd (FUSE passthrough).
//!
//! * **Only an overlay file is lent,** and no rule file: no snapshot reads the
//!   one, and the classifier must see every write to the other.
//! * **While it is lent** ([`LocalFile::lend`] to [`LocalFile::end_loan`]) the
//!   file is held in the classifier (see `Classifier::hold`) and stays an
//!   overlay file, whatever the rules, a rename or a checkout say meanwhile. So
//!   the bytes that the kernel writes are never pinned, uploaded or retired
//!   behind its back. Its size and times are those of the open data file.
//! * **After that** a mapping can still write to it, for as long as a program
//!   has one. So a file that was lent counts as such for the rest of its life
//!   (the field `lent`), and only its content says whether it has changed.
//! * **An offer that is not used** leaves no trace (see
//!   [`LocalFile::loan_unused`]): the kernel never had the file.
//! * **The state directory** gets its marker before the kernel gets the first
//!   file, so that the next jjfsd knows that mappings may be left.
//! * **Each lent file is open here,** so only so many are at a time. The others
//!   are served by jjfsd, as when the kernel refuses one.

use std::fs;
use std::fs::OpenOptions;
use std::path::Path;

use core_vfs::core_vfs::clock::Clock;

use super::LocalFile;
use super::remove_if_present;
use crate::overlay::Overlay;

/// The offers of a file since it is held.
#[cfg_attr(test, derive(Default))]
pub(super) struct Offers {
    /// Those not reported unused.
    count: usize,
    /// What the file was like before, to put back if none is used.
    lent: bool,
    mapped: bool,
    unwritten: bool,
    /// The first offer made the (empty) data file of a file never written.
    created: bool,
}

impl LocalFile {
    /// The data file of an overlay file that is no rule file, for one open or
    /// create, or `None` if jjfsd must serve that itself. For every open the
    /// same one, until [`Self::end_loan`]. `maps` says that the program can
    /// store through a mapping: it opens the file for reading and writing.
    ///
    /// While the kernel has the file, it serves this open as well, also with
    /// `None`. So what `maps` says is noted either way.
    pub fn lend(&mut self, clock: &dyn Clock, overlay: &Overlay, maps: bool) -> Option<fs::File> {
        if !self.is_overlay(overlay) {
            return None;
        }
        if self.held.is_none() {
            self.begin_loan(clock, overlay)?;
        }
        let file = self.held.as_ref()?.try_clone().ok();
        if let Some(offers) = &mut self.offers {
            offers.count += 1;
        }
        let marker = overlay.note_offer();
        let Some(file) = file.filter(|_| marker.is_ok()) else {
            match marker {
                Err(error) => {
                    tracing::warn!("cannot record that a data file is lent, so none is: {error}");
                }
                Ok(()) => overlay.note_offer_declined(),
            }
            self.withdraw_offer(overlay);
            // Still lent: this open joins the others.
            self.mapped |= maps && self.is_lent_now();
            return None;
        };
        self.mapped |= maps;
        Some(file)
    }

    /// Between [`Self::lend`] and [`Self::end_loan`].
    pub fn is_lent_now(&self) -> bool {
        self.held.is_some()
    }

    /// Opens the data file and has the classifier hold the inode. `None` if
    /// that may not be, with nothing changed.
    fn begin_loan(&mut self, clock: &dyn Clock, overlay: &Overlay) -> Option<()> {
        let ino = self.overlay_ino?;
        if !overlay.take_hold_slot() {
            return None;
        }
        // What is shown now is the floor of what is shown while held.
        let shown = self.dirty_attr(clock).ok();
        let Ok(path) = self.staging_path().map(Path::to_owned) else {
            overlay.give_back_hold_slot();
            return None;
        };
        let existed = path.exists();
        // A file created and never written may have no data file yet.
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
        self.offers = Some(Box::new(Offers {
            count: 0,
            lent: self.lent,
            mapped: self.mapped,
            unwritten: self.local.unwritten,
            created,
        }));
        self.floor = shown.map(|attr| (attr.atime, attr.mtime, attr.ctime));
        self.lent = true;
        self.aside = Some(Box::new(overlay.lost_dir()));
        self.local.unwritten = false;
        self.held = Some(file);
        Some(())
    }

    /// An offer was not used: the kernel refused the file, so that open is
    /// served by jjfsd. With no other offer left (each use of one is paid by
    /// the release), the kernel never had the file: everything the offer did
    /// is undone, the times and the record included (none was touched).
    pub fn loan_unused(&mut self, overlay: &Overlay) {
        overlay.note_offer_declined();
        self.withdraw_offer(overlay);
    }

    fn withdraw_offer(&mut self, overlay: &Overlay) {
        if let Some(offers) = &mut self.offers {
            offers.count = offers.count.saturating_sub(1);
            if offers.count > 0 {
                return;
            }
        }
        let offers = self.offers.take();
        let Some(held) = self.held.take() else {
            return;
        };
        if let Some(before) = offers {
            self.lent = before.lent;
            self.mapped = before.mapped;
            self.local.unwritten = before.unwritten;
            if before.created
                && held.metadata().is_ok_and(|metadata| metadata.len() == 0)
                && let Ok(path) = self.staging_path()
            {
                remove_if_present(path);
            }
        }
        self.end_hold(overlay);
    }

    /// For a file that an earlier run left: it may have lent the bytes file to
    /// the kernel, and a mapping made then outlives jjfsd. Assume it did, but
    /// only if that state directory ever lent anything (`lent`, see
    /// `Overlay::lent_before_start`). `aside` is where the bytes file goes
    /// instead of being deleted.
    pub fn may_be_mapped(&mut self, aside: crate::overlay::LostDir, lent: bool) {
        self.lent = lent;
        self.mapped = lent;
        self.aside = Some(Box::new(aside));
    }

    /// Whether a program may change the bytes and times of the file without
    /// jjfsd or the kernel's FUSE side hearing of it: it may have mapped the
    /// file while that was lent, and the mapping outlives the handle, and jjfsd
    /// as well: see [`Self::may_be_mapped`].
    pub fn changes_unseen(&self) -> bool {
        self.lent && self.mapped
    }

    /// The last handle is released: nothing writes through a handle behind
    /// jjfsd's back any more. What jjfsd showed becomes its record, so that no
    /// time goes backwards. Does nothing for a file that is not lent.
    pub fn end_loan(&mut self, clock: &dyn Clock, overlay: &Overlay) {
        self.offers = None;
        let Some(held) = self.held.take() else {
            return;
        };
        if let Ok(metadata) = held.metadata() {
            let (atime, mtime, ctime) = self.held_times(clock, &metadata);
            self.local.atime = Some(atime);
            self.local.mtime = Some(mtime);
            self.local.ctime = Some(ctime);
        }
        self.end_hold(overlay);
    }

    /// Ends the classifier's hold. A class change that waited for it is
    /// announced, so that the next snapshot makes it.
    fn end_hold(&mut self, overlay: &Overlay) {
        self.floor = None;
        overlay.give_back_hold_slot();
        if let Some(ino) = self.overlay_ino
            && overlay.classifier().release_hold(ino)
        {
            overlay.record_mutation();
        }
    }
}
