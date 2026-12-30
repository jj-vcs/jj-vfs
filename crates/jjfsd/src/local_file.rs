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

//! [`LocalFile`]: a workspace file and what changed about it here. It knows no
//! file system layer, so both dispatchers can keep their files in it.
//!
//! * **Clean** until the first write, truncate or change of the executable bit,
//!   which moves the content into a new staging file under the overlay's state
//!   directory. That one serves every read and write from then on. The caller
//!   brings the content ([`Fetch`]) and is asked only for the bytes that are
//!   kept: none for a truncate to 0. If any of it fails, the file stays clean.
//! * **Generations:** every change takes the next one of the workspace
//!   (`Overlay::record_mutation`), which also raises the dirty signal. Changes
//!   only to times or to permission bits other than the executable bits do not
//!   dirty a file: jj records neither.
//! * **Pins:** the snapshot walk hard-links the staging file into the overlay's
//!   pin directory and uploads that. The next change first replaces the staging
//!   file with a copy (rename over the old path), so the pin keeps exactly what
//!   the walk saw and a write never waits for an upload.
//! * **No open files:** staging files are opened for each call, so retiring or
//!   discarding a file can delete its staging file at once. Only a file lent to
//!   the kernel is held open (see [`lending`]).
//! * **`fsync`** syncs the staging file, then the staging directory, then
//!   `origins`, which names the path the staging file was made for. So the
//!   bytes survive a crash, and the next start moves them to `lost-*` (of
//!   jjfsd-legacy; the default jjfsd shows them at their path again). This
//!   holds until a checkout retires the file: from then on the content is
//!   jj-daemon's.

use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use core_vfs::core_vfs::clock::Clock;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileType;
use core_vfs_reimpl::types::INodeNo;

use crate::cas::FileId;
use crate::classify::OVERLAY_GENERATION;
use crate::classify::RuleBytes;
use crate::classify::RuleCell;
use crate::clean_times::CleanTimes;
use crate::mode_store::FileMode;
use crate::mode_store::default_mode;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;

mod lending;

/// Brings the first bytes of a clean file, or all of them for `None`. The reply
/// must be exactly as long as what the file has of that, or an error: it
/// becomes the file's content. It may note the size it learns.
pub type Fetch<'a> = &'a mut dyn FnMut(&mut LocalFile, Option<u64>) -> VfsResult<Vec<u8>>;

/// The kernel takes the times of a written file from a clock that moves on with
/// each timer tick: every 10 ms with the slowest setting (`CONFIG_HZ=100`), 1
/// ms with the fastest. So such a time is up to a tick too early. This is twice
/// the longest, for a tick that comes late.
const COARSE_CLOCK: Duration = Duration::from_millis(20);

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

/// What a file records about local changes besides its content.
#[derive(Clone, Debug, Default)]
pub(crate) struct LocalAttrs {
    /// Permission bits from the last chmod, or the mode the file was created
    /// with. A clean file's are also in the overlay's `ModeStore` (an ignored
    /// file's in the index), so a restart shows them again; a dirty file's
    /// are stored once a checkout commits it.
    perm: Option<u16>,
    pub(crate) atime: Option<SystemTime>,
    pub(crate) mtime: Option<SystemTime>,
    pub(crate) ctime: Option<SystemTime>,
    /// The bytes file has the `mtime` too, see [`LocalFile::shown_attr`].
    kept: bool,
    /// The last `ctime` that somebody saw. A program can set the `mtime` to an
    /// older one, so that says nothing about when it was seen.
    seen: Option<SystemTime>,
    /// The staging file is hard-linked into a pin for an upload.
    pinned: bool,
    /// The id the last snapshot's upload returned for this content, if it
    /// still is the content.
    uploaded: Option<FileId>,
    /// Created empty and not written yet: the staging file may not exist.
    pub(crate) unwritten: bool,
    /// An `fsync` succeeded, or was started (see [`LocalFile::start_sync`]),
    /// since the file turned dirty, so bytes in the staging file were or will
    /// be reported durable. A later write doesn't clear it:
    /// the bytes before that write still are. Only retiring the file does.
    fsynced: bool,
}

impl LocalAttrs {
    /// `attr` with the permission bits and times set locally, which a clean
    /// file keeps too until a checkout gives it other content: the kernel
    /// may show them for the whole attribute timeout.
    fn apply(&self, attr: BackendAttr) -> BackendAttr {
        BackendAttr {
            perm: self.perm.unwrap_or(attr.perm),
            atime: self.atime.unwrap_or(attr.atime),
            mtime: self.mtime.unwrap_or(attr.mtime),
            ctime: self.ctime.unwrap_or(attr.ctime),
            ..attr
        }
    }
}

/// Only changes that jj does not record work without an overlay.
fn required(overlay: Option<&Overlay>) -> VfsResult<&Overlay> {
    let missing = "no overlay to change a file in";
    overlay.ok_or_else(|| VfsError::new(VfsErrorKind::FailedPrecondition, missing))
}

/// What a data file the kernel may write to held when a snapshot pinned it:
/// its length and a hash of its bytes. A timestamp cannot say whether the
/// bytes changed: a store through a mapping to a page that is already dirty
/// changes no ctime until writeback, and filesystems with coarse timestamps
/// give two stores one ctime. Only the content can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Digest {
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

/// The status-change time of `metadata`.
fn ctime_of(metadata: &fs::Metadata) -> SystemTime {
    let seconds = metadata.ctime();
    let nanos = u32::try_from(metadata.ctime_nsec()).unwrap_or(0);
    match u64::try_from(seconds) {
        Ok(seconds) => SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos),
        Err(_) => SystemTime::UNIX_EPOCH,
    }
}

/// The time of the last change that a restart shows, from the times of the
/// bytes file. Nobody can set `ctime`, so the kernel gives it that of its
/// coarser clock when the `mtime` is set. So close to it, the `mtime` says
/// better when that was, and is not before a time that somebody saw.
fn ctime_after_restart(mtime: SystemTime, ctime: SystemTime) -> SystemTime {
    match mtime.duration_since(ctime) {
        Ok(late) if late < COARSE_CLOCK => mtime,
        _ => ctime,
    }
}

fn is_overlay_generation(generation: u64) -> bool {
    generation == OVERLAY_GENERATION
}

/// Removes `path`; a file that is already gone is fine.
pub(crate) fn remove_if_present(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!("cannot delete staging file {}: {error}", path.display()),
    }
}

/// The changes of one `setattr`. `None` leaves a value as it is.
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalChanges {
    pub size: Option<u64>,
    pub atime: Option<SystemTime>,
    pub mtime: Option<SystemTime>,
    pub ctime: Option<SystemTime>,
    pub perm: Option<u16>,
}

/// A file with its local changes (see the module docs).
pub struct LocalFile {
    pub(crate) state: JjFileState,
    pub(crate) executable: bool,
    /// Known size of a clean file, if any (from the tree entry or
    /// `stat_file`).
    pub(crate) size: Option<u64>,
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
    /// Local changes to attributes, and the upload pin.
    pub(crate) local: LocalAttrs,
    /// The inode, for an overlay file: whether it is still one is the
    /// classifier's answer for this inode.
    pub(crate) overlay_ino: Option<INodeNo>,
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
    /// passthrough): the open data file. Its metadata, not
    /// this node's record, is the size and the times, and it keeps answering
    /// when the path moves (a checkout sets the file aside in `lost-`).
    held: Option<fs::File>,
    /// The data file was lent to the kernel at some time (or may have been: a
    /// file restored after a restart by a state directory that lent files). A
    /// mapping made through passthrough outlives every handle (the kernel keeps
    /// the backing file mapped), so such a file may change behind jjfsd for the
    /// rest of its life: it is digested when pinned, a checkout keeps it dirty
    /// if its content changed since, it is copied (never hard-linked) into a
    /// pin and never replaced, and where it would be deleted it is set aside in
    /// `lost-`.
    lent: bool,
    /// It was lent to a program that could map it to store in it, see
    /// [`Self::changes_unseen`]. Says nothing unless `lent`.
    mapped: bool,
    /// The state of the data file when jjfsd last looked at it, for a lent
    /// file.
    digest: Option<Digest>,
    /// A checkout removed this file (not the user): see
    /// `discard_unreachable_staging`. Its times are nobody's to remember.
    removed_by_checkout: bool,
    /// The offers of the data file since it is held (see [`lending`]). In a
    /// box, as few files are lent and there can be very many.
    offers: Option<Box<lending::Offers>>,
    /// The times shown when the file was last offered, while it is held: a
    /// held file never shows earlier ones.
    floor: Option<(SystemTime, SystemTime, SystemTime)>,
    /// Where a lent data file is set aside (`lost-`). In a box, as few files
    /// are lent and there can be very many.
    aside: Option<Box<crate::overlay::LostDir>>,
}

impl LocalFile {
    /// A file from a tree entry.
    pub fn clean(
        file_id: FileId,
        origin_path: String,
        executable: bool,
        size: Option<u64>,
    ) -> Self {
        let state = JjFileState::Clean {
            file_id,
            origin_path,
        };
        Self::new(state, executable, size)
    }

    /// A file whose content is in `staging`, changed at `generation` (the
    /// workspace `gen` counter).
    pub fn dirty(staging: PathBuf, generation: u64, executable: bool) -> Self {
        let state = JjFileState::Dirty {
            staging,
            generation,
        };
        Self::new(state, executable, None)
    }

    fn new(state: JjFileState, executable: bool, size: Option<u64>) -> Self {
        Self {
            state,
            executable,
            size,
            time: None,
            recorded: None,
            fresh_time: false,
            moved: false,
            local: LocalAttrs::default(),
            overlay_ino: None,
            bytes_owner: None,
            handed_over: None,
            rules: None,
            held: None,
            lent: false,
            digest: None,
            removed_by_checkout: false,
            mapped: false,
            offers: None,
            floor: None,
            aside: None,
        }
    }

    /// After a checkout retired this file: stores the time it keeps, or
    /// forgets the path if it will take the clock, so no older record for the
    /// path outlives what was shown (see `clean_times`).
    pub fn persist_time(&mut self, times: &CleanTimes) {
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

    /// Shows `time`, which is stored for this file, instead of the clock.
    pub fn remember_time(&mut self, time: SystemTime) {
        (self.time, self.recorded) = (Some(time), Some(time));
    }

    /// The modification time that this clean file has shown and that is not
    /// stored yet, for who stores it without the lock of the file. Call
    /// [`Self::time_stored`] then. Until that none counts as stored.
    pub fn time_to_store(&mut self) -> Option<SystemTime> {
        if self.is_dirty() {
            return None;
        }
        let shown = self.local.mtime.or(self.time);
        let time = shown.filter(|time| self.recorded != Some(*time))?;
        self.recorded = None;
        Some(time)
    }

    /// `time` is stored for this file now, if it is still clean.
    pub fn time_stored(&mut self, time: SystemTime) {
        if !self.is_dirty() {
            self.recorded = Some(time);
        }
    }

    /// Whether a file made from the same tree entry, with the stored time,
    /// would be the same as this one. A new field has to be named: what would
    /// be lost with it, a change above all, must answer `false`.
    /// `on_record` is the mode on record for it in the mode store, which a
    /// file made again takes.
    pub(crate) fn is_as_from_tree(&self, on_record: Option<u16>) -> bool {
        let Self {
            state,
            executable,
            size: _,
            time,
            recorded,
            fresh_time,
            moved,
            local,
            overlay_ino,
            bytes_owner,
            handed_over,
            // The cell stays, and says the same without this file.
            rules: _,
            held,
            lent,
            digest,
            removed_by_checkout,
            mapped,
            offers,
            floor,
            // Says nothing of this file.
            aside: _,
        } = self;
        let LocalAttrs {
            perm,
            atime,
            mtime,
            ctime,
            pinned,
            uploaded,
            unwritten,
            fsynced,
            // Both say something of a changed file only.
            kept: _,
            seen: _,
        } = local;
        matches!(state, JjFileState::Clean { .. })
            && time == recorded
            && !(*fresh_time || *moved || *lent || *mapped || *removed_by_checkout)
            && !(*pinned || *unwritten || *fsynced)
            && overlay_ino.is_none()
            && bytes_owner.is_none()
            && handed_over.is_none()
            && held.is_none()
            && digest.is_none()
            && offers.is_none()
            && floor.is_none()
            // The default mode, which a checkout keeps for a file it moves
            // (`kept_perm`), is what a new node shows: no record for it is
            // left in the mode store. So is the mode on record.
            && perm.is_none_or(|perm| perm == default_mode(*executable) || Some(perm) == on_record)
            && uploaded.is_none()
            && [atime, mtime, ctime].into_iter().all(Option::is_none)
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

    pub(crate) fn staging_path(&self) -> VfsResult<&Path> {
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
        overlay: &Overlay,
        keep: Option<u64>,
        fetch: Fetch<'_>,
    ) -> VfsResult<()> {
        if self.is_dirty() {
            return Ok(());
        }
        let content = match keep {
            Some(0) => Vec::new(),
            Some(keep) if self.size.is_none_or(|size| keep < size) => fetch(self, Some(keep))?,
            _ => fetch(self, None)?,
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
        self.turn_dirty(overlay, staging);
        Ok(())
    }

    /// The content of this clean file is in `staging` from now on.
    fn turn_dirty(&mut self, overlay: &Overlay, staging: PathBuf) {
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
    }

    /// Makes this clean file a changed one, and announces it. `bytes` has all
    /// that the change keeps of the content, and the index names it for this
    /// file (see [`crate::classify::Classifier::record_change`]), so that a
    /// restart finds the same. If it is only the copy for a change that follows
    /// at once, `is_change` is false: that change is recorded by itself.
    pub fn change_to(&mut self, overlay: &Overlay, bytes: PathBuf, is_change: bool) {
        // Here and not at the write, which finds the file changed already.
        self.local.seen = self.local.ctime.or(self.local.mtime).or(self.time);
        self.turn_dirty(overlay, bytes);
        let next = overlay.record_mutation();
        if let JjFileState::Dirty { generation, .. } = &mut self.state {
            *generation = next;
        }
        if is_change {
            self.content_changed(overlay);
        }
    }

    /// What was derived from the old content does not hold any more.
    fn content_changed(&mut self, overlay: &Overlay) {
        if let Some(cell) = &self.rules {
            cell.touch();
            overlay.classifier().mark_rules_changed();
        }
        self.local.uploaded = None;
        // jjfsd's own write: the digest of the last pin no longer says
        // what the data file held when a snapshot looked, and a pin that
        // compared it would take this write for one the kernel made
        // behind jjfsd's back. The next pin digests the file again.
        self.digest = None;
    }

    /// Gives a pinned staging file a private copy before it changes, unless
    /// the upload already deleted its pin (the staging file has one link).
    pub(crate) fn unpin(&mut self, overlay: &Overlay) -> VfsResult<()> {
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
                    let synced = fs::File::open(&copy).and_then(|file| file.sync_data());
                    overlay.test_point("copy:synced");
                    synced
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
    fn record(&mut self, clock: &dyn Clock, overlay: &Overlay, content_changed: bool) {
        // An overlay file is not dirty state: no generation, no dirty signal.
        // One that a rename or a rule change made a normal entry takes a real
        // generation with its next change.
        let next = if self.is_overlay(overlay) {
            OVERLAY_GENERATION
        } else {
            overlay.record_mutation()
        };
        if let JjFileState::Dirty { generation, .. } = &mut self.state {
            *generation = next;
        }
        if content_changed {
            self.content_changed(overlay);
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
        let now = clock.now();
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
    pub fn sync(&mut self, overlay: Option<&Overlay>, datasync: bool) -> VfsResult<()> {
        let Some(file) = self.bytes_to_sync()? else {
            return Ok(());
        };
        let synced = if datasync {
            file.sync_data()
        } else {
            file.sync_all()
        };
        synced.map_err(|error| self.staging_error(error))?;
        // An fsync error (EIO, ENOSPC) goes back to the application as is.
        let overlay = required(overlay)?;
        overlay.sync_staging_dir()?;
        if self.is_overlay(overlay) {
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

    /// The first step of an fsync whose caller flushes the file itself, with no
    /// lock held; `None` if there is nothing to flush. A copy made from now on
    /// (see [`Self::unpin`]) is synced: the flush may cover the old file only.
    pub fn start_sync(&mut self) -> VfsResult<Option<fs::File>> {
        let file = self.bytes_to_sync()?;
        self.local.fsynced |= file.is_some();
        Ok(file)
    }

    fn bytes_to_sync(&self) -> VfsResult<Option<fs::File>> {
        if !self.is_dirty() || self.local.unwritten {
            // A clean file has nothing local. A file created and never
            // written has no bytes (at most an empty staging file, which a
            // snapshot walk made to pin it), and its name is only in memory.
            return Ok(None);
        }
        let file = match &self.held {
            // The open data file: its path may have been vacated by a checkout.
            Some(held) => held.try_clone()?,
            None => {
                fs::File::open(self.staging_path()?).map_err(|error| self.staging_error(error))?
            }
        };
        Ok(Some(file))
    }

    /// Writes all of `data`, or fails. The bytes before a failure may be in the
    /// staging file then, as with any file.
    pub fn write(
        &mut self,
        clock: &dyn Clock,
        overlay: &Overlay,
        offset: u64,
        data: &[u8],
        fetch: Fetch<'_>,
    ) -> VfsResult<u32> {
        let (_, written) = self.write_bytes(clock, overlay, offset, data, fetch)?;
        written
    }

    /// As [`Self::write`], for a file whose changes a restart shows again. No
    /// time that was shown may go back then ([`Self::shown_attr`]).
    pub(crate) fn write_and_keep_time(
        &mut self,
        clock: &dyn Clock,
        overlay: &Overlay,
        offset: u64,
        data: &[u8],
        fetch: Fetch<'_>,
    ) -> VfsResult<u32> {
        let (bytes, written) = self.write_bytes(clock, overlay, offset, data, fetch)?;
        self.local.kept = false;
        // The kernel's time for this write can be before the one that was
        // shown, but only by as much as its clock is coarse.
        let since_seen = self.local.seen.zip(self.local.mtime);
        let since_seen = since_seen.and_then(|(seen, now)| now.duration_since(seen).ok());
        if since_seen.is_some_and(|since| since < COARSE_CLOCK) {
            // A failed write can have changed some bytes, and the time.
            self.keep_time_in(clock, &bytes);
        }
        written
    }

    /// The bytes file, and how the write of `data` to it went.
    fn write_bytes(
        &mut self,
        clock: &dyn Clock,
        overlay: &Overlay,
        offset: u64,
        data: &[u8],
        fetch: Fetch<'_>,
    ) -> VfsResult<(fs::File, VfsResult<u32>)> {
        let written = u32::try_from(data.len())
            .map_err(|_| VfsError::invalid_argument("write larger than 4 GiB"))?;
        self.make_dirty(overlay, None, fetch)?;
        self.record(clock, overlay, true);
        self.unpin(overlay)?;
        let bytes = self.open_staging_for_write()?;
        let written = match bytes.write_all_at(data, offset) {
            Ok(()) => {
                self.local.unwritten = false;
                Ok(written)
            }
            Err(error) => Err(self.staging_error(error)),
        };
        Ok((bytes, written))
    }

    /// The attributes of a changed file, to show them. From then on a restart
    /// shows the same time of the change. Setting it costs about as much as a
    /// small write, so a time that nobody asks for is left to the kernel.
    pub(crate) fn shown_attr(&mut self, clock: &dyn Clock) -> VfsResult<BackendAttr> {
        let mut attr = match self.keep_time(clock) {
            Some(metadata) if self.held.is_none() => self.attr_of(clock, Some(&metadata)),
            _ => self.dirty_attr(clock)?,
        };
        if self.overlay_ino.is_some() {
            // It shows the times of its bytes file, which can be a changed one
            // that a restart brought back.
            attr.ctime = ctime_after_restart(attr.mtime, attr.ctime);
        }
        self.local.seen = Some(attr.ctime);
        Ok(attr)
    }

    /// For a change that is not a write: its time is not on the bytes file.
    pub(crate) fn forget_kept_time(&mut self) {
        self.local.kept = false;
    }

    /// Sets the time that the file shows on its bytes file, unless it is there.
    /// Best effort: the change is made, whatever comes of this. Returns what
    /// the bytes file is like then, if it was looked at.
    pub(crate) fn keep_time(&mut self, clock: &dyn Clock) -> Option<fs::Metadata> {
        if self.local.kept || !self.is_dirty() || self.overlay_ino.is_some() {
            return None;
        }
        match self.open_staging_for_write() {
            Ok(bytes) => self.keep_time_in(clock, &bytes),
            Err(error) => {
                tracing::warn!("cannot keep the time of a file for a restart: {error}");
                self.local.kept = true;
                None
            }
        }
    }

    /// Sets the time that the file shows on `bytes`, its bytes file. The one
    /// that the kernel gives it there is of a coarser clock, so some ms older.
    /// An ignored file shows that one, so it needs nothing.
    fn keep_time_in(&mut self, clock: &dyn Clock, bytes: &fs::File) -> Option<fs::Metadata> {
        if self.overlay_ino.is_some() {
            return None;
        }
        // Once for each change, even if it fails.
        self.local.kept = true;
        let time = &mut self.time;
        let shown = self
            .local
            .mtime
            .unwrap_or_else(|| *time.get_or_insert_with(|| clock.now()));
        let kept = bytes.set_modified(shown).and_then(|()| bytes.metadata());
        match &kept {
            // The ctime is now the time of this call, so it is not shown. But
            // if what a restart shows is earlier than ours, by the clock tick,
            // it would be a time before the one that was seen.
            Ok(metadata) => {
                let kept = ctime_of(metadata);
                // If a program has set an older `mtime`, that does not help a
                // restart. But until then no time goes back.
                let shown = ctime_after_restart(shown, kept).max(self.local.seen.unwrap_or(kept));
                self.local.ctime = Some(self.local.ctime.map_or(shown, |ours| ours.min(shown)));
                if self.local.seen.is_some_and(|seen| kept >= seen) {
                    // The clock of the kernel is past the look: its times for
                    // the writes to come will do.
                    self.local.seen = None;
                }
            }
            Err(error) => tracing::warn!("cannot keep the time of a file for a restart: {error}"),
        }
        kept.ok()
    }

    /// Whether a `setattr` changes what jj records, so that the file becomes
    /// dirty and a clean one's content is needed. A clean file truncated to its
    /// known size keeps every byte.
    pub(crate) fn stages(&self, size: Option<u64>, perm: Option<u16>) -> bool {
        let executable_changes = perm.is_some_and(|perm| (perm & 0o111 != 0) != self.executable);
        let same_size = !self.is_dirty() && self.size == size;
        executable_changes || (size.is_some() && !same_size)
    }

    /// Makes the changes and answers with the attributes, `None` for a file
    /// that is still clean (see [`Self::clean_attr`]). Without an overlay only
    /// times and permission bits can change.
    pub fn setattr(
        &mut self,
        clock: &dyn Clock,
        overlay: Option<&Overlay>,
        changes: LocalChanges,
        fetch: Fetch<'_>,
    ) -> VfsResult<Option<BackendAttr>> {
        let recorded = match (changes.perm, overlay) {
            (Some(perm), Some(overlay)) => self.record_overlay_perm(overlay, perm)?,
            _ => false,
        };
        // The default dispatcher can't tell whether the file still has a name,
        // so it records the mode for the path the file had.
        let result = self.setattr_recorded(clock, overlay, changes, fetch, true);
        if let Some(overlay) = overlay.filter(|_| recorded && result.is_err()) {
            self.unrecord_overlay_perm(overlay);
        }
        result
    }

    /// Writes the mode `perm` of an overlay file into the index, which keeps it
    /// for a restart, at each of its names. That comes before the change: a
    /// chmod whose line cannot be written is refused, changing nothing. Returns
    /// whether it is an overlay file.
    pub(crate) fn record_overlay_perm(&self, overlay: &Overlay, perm: u16) -> VfsResult<bool> {
        let Some(ino) = self.overlay_ino.filter(|_| self.is_overlay(overlay)) else {
            return Ok(false);
        };
        let recorded = overlay.classifier().record_perm(ino, perm & 0o7777);
        recorded.map_err(|error| crate::classify::index_error(&error))?;
        Ok(true)
    }

    /// Takes back what [`Self::record_overlay_perm`] wrote.
    pub(crate) fn unrecord_overlay_perm(&self, overlay: &Overlay) {
        if let Some(ino) = self.overlay_ino {
            overlay.classifier().unrecord_perm(ino);
        }
    }

    /// [`Self::setattr`], once a new mode of an overlay file is in the index
    /// (see [`Self::record_overlay_perm`]). `has_name` says whether the file
    /// is still at its path: the new mode of a clean file that has none (the
    /// user unlinked it, or renamed another file over it) changes this file
    /// only, not the record of the file now at that path.
    pub(crate) fn setattr_recorded(
        &mut self,
        clock: &dyn Clock,
        overlay: Option<&Overlay>,
        changes: LocalChanges,
        fetch: Fetch<'_>,
        has_name: bool,
    ) -> VfsResult<Option<BackendAttr>> {
        let perm = changes.perm;
        let shown = self.local.perm;
        let result = self
            .setattr_apply(clock, overlay, changes, fetch)
            .and_then(|attr| {
                // A file still clean (a plain chmod, or one with a truncate to
                // its size) has its mode stored before the chmod answers; one
                // that cannot be stored is refused.
                if let (Some(perm), Some(overlay), true) = (perm, overlay, has_name) {
                    self.store_clean_mode(overlay, perm & 0o7777)?;
                }
                Ok(attr)
            });
        if result.is_err() {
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

    fn setattr_apply(
        &mut self,
        clock: &dyn Clock,
        overlay: Option<&Overlay>,
        changes: LocalChanges,
        fetch: Fetch<'_>,
    ) -> VfsResult<Option<BackendAttr>> {
        let LocalChanges {
            size,
            atime,
            mtime,
            ctime,
            perm,
        } = changes;
        let stages = self.stages(size, perm);
        let executable = perm.map(|perm| perm & 0o111 != 0);
        // A clean file truncated to its known size keeps every byte: nothing
        // to fetch or stage. Like any truncate it still sets mtime and ctime.
        let size = if size.is_some() && !stages {
            // Fail without an overlay like every other truncate.
            required(overlay)?;
            let now = clock.now();
            self.local.mtime = Some(now);
            self.local.ctime = Some(now);
            None
        } else {
            size
        };
        if stages {
            let overlay = required(overlay)?;
            // A truncate keeps at most `size` bytes of the old content, and
            // a clean file's new staging file already has the new length.
            let was_dirty = self.is_dirty();
            self.make_dirty(overlay, size, fetch)?;
            self.record(clock, overlay, size.is_some());
            if let Some(executable) = executable {
                self.executable = executable;
            }
            if let Some(size) = size.filter(|_| was_dirty) {
                self.unpin(overlay)?;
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
            if let Some(overlay) = overlay
                && self.is_overlay(overlay)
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
            self.local.ctime = Some(clock.now());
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
        if !self.is_dirty() {
            return Ok(None);
        }
        self.dirty_attr(clock).map(Some)
    }

    /// The attributes of a clean file of `size` bytes. The first call settles
    /// its time: the one that `times` remembers for this path and content, else
    /// the clock.
    pub fn clean_attr(
        &mut self,
        size: u64,
        times: Option<&CleanTimes>,
        clock: &dyn Clock,
    ) -> VfsResult<BackendAttr> {
        let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
        else {
            return Err(VfsError::internal("a dirty file has its own attributes"));
        };
        // The path may be another file's by now, and with the same content
        // nothing tells the two times apart.
        let times = times.filter(|_| !self.removed_by_checkout);
        let time = match (self.time, times) {
            (Some(time), _) => time,
            (None, Some(times)) => {
                let remembered = if self.fresh_time {
                    None
                } else {
                    times.get(origin_path, file_id, self.executable)
                };
                self.recorded = remembered;
                remembered.unwrap_or_else(|| clock.now())
            }
            (None, None) => clock.now(),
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
            times.put_again(
                origin_path,
                file_id,
                self.executable,
                self.recorded,
                attr.mtime,
            );
            self.recorded = Some(attr.mtime);
        }
        Ok(attr)
    }

    pub fn read_dirty(&self, offset: usize, buffer: &mut [u8]) -> VfsResult<usize> {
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

    pub fn dirty_attr(&mut self, clock: &dyn Clock) -> VfsResult<BackendAttr> {
        if let Some(held) = &self.held {
            // The kernel writes to this file behind jjfsd's back: its size
            // and times are the file's, never a record from before those
            // writes. And never earlier than what was shown before the file
            // was lent (the file's own times can be older: a restart, a
            // clock jjfsd owns).
            let metadata = held.metadata()?;
            let (atime, mtime, ctime) = self.held_times(clock, &metadata);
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
        Ok(self.attr_of(clock, metadata.as_ref()))
    }

    /// The attributes of a changed file that is not held, whose bytes file has
    /// `metadata`; `None` if it was not written yet.
    fn attr_of(&mut self, clock: &dyn Clock, metadata: Option<&fs::Metadata>) -> BackendAttr {
        let size = metadata.map_or(0, fs::Metadata::len);
        // A file made as an overlay file shows the times of its bytes file,
        // which a restart keeps; any other shows the times jjfsd recorded.
        let from_file = metadata
            .filter(|_| self.overlay_ino.is_some())
            .and_then(|metadata| {
                let ctime = u32::try_from(metadata.ctime_nsec()).ok().and_then(|nanos| {
                    let seconds = u64::try_from(metadata.ctime()).ok()?;
                    Some(SystemTime::UNIX_EPOCH + Duration::new(seconds, nanos))
                });
                Some((metadata.accessed().ok()?, metadata.modified().ok()?, ctime))
            });
        if let Some((atime, mtime, ctime)) = from_file {
            // A mapping can have stored something in a lent file after the
            // times were recorded.
            let later = |recorded: Option<SystemTime>, now: Option<SystemTime>| {
                recorded.max(now.filter(|_| self.lent || recorded.is_none()))
            };
            let mtime = later(self.local.mtime, Some(mtime)).unwrap_or(mtime);
            let perm = self
                .local
                .perm
                .unwrap_or(if self.executable { 0o755 } else { 0o644 });
            return BackendAttr {
                size,
                blksize: 4096,
                atime: self.local.atime.unwrap_or(atime),
                mtime,
                ctime: later(self.local.ctime, ctime).unwrap_or(mtime),
                perm,
                kind: FileType::RegularFile,
            };
        }
        let fallback = *self.time.get_or_insert_with(|| clock.now());
        let mtime = self.local.mtime.unwrap_or(fallback);
        let perm = self
            .local
            .perm
            .unwrap_or(if self.executable { 0o755 } else { 0o644 });
        BackendAttr {
            size,
            blksize: 4096,
            atime: self.local.atime.unwrap_or(mtime),
            mtime,
            ctime: self.local.ctime.unwrap_or(mtime),
            perm,
            kind: FileType::RegularFile,
        }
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
            overlay.test_point("pin:looked");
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
                Ok(digest) => {
                    // A store that landed since the look above is in the copy,
                    // and no earlier snapshot has it.
                    if self.digest.is_some_and(|seen| seen != digest) {
                        self.changed_unseen(overlay);
                    }
                    self.digest = Some(digest);
                }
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
        file.may_be_mapped(aside, lent);
        file
    }

    /// Shows the times of the bytes file, which an earlier jjfsd has written.
    /// As the time of the last access it shows the `mtime`, like any changed
    /// file for which nobody has set one.
    pub(crate) fn take_times_of_bytes(&mut self) -> VfsResult<()> {
        let metadata = fs::metadata(self.staging_path()?);
        let metadata = metadata.map_err(|error| self.staging_error(error))?;
        // `None` on a file system without that time.
        self.local.mtime = metadata.modified().ok();
        let ctime = ctime_of(&metadata);
        let mtime = self.local.mtime.unwrap_or(ctime);
        self.local.ctime = Some(ctime_after_restart(mtime, ctime));
        self.local.kept = true;
        Ok(())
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
        clock: &dyn Clock,
        overlay: &Overlay,
        path: PathBuf,
        ino: INodeNo,
        fetch: Fetch<'_>,
    ) -> VfsResult<Option<Persist>> {
        if self.is_dirty() {
            return Ok(None);
        }
        self.make_dirty(overlay, None, fetch)?;
        match self.demote_to_overlay(overlay, path, ino) {
            Ok(entry) => Ok(entry),
            Err(error) => {
                // Dirty with the committed bytes: a change like any other,
                // announced as one.
                self.record(clock, overlay, false);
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

    /// Moves the bytes of this dirty file to the new file `path`, which exists
    /// then, also if nothing was ever written. Not while an upload has them.
    /// It shows the times `atime` and `mtime`, also after a restart.
    pub fn move_bytes_to(
        &mut self,
        path: PathBuf,
        (atime, mtime): (SystemTime, SystemTime),
    ) -> VfsResult<()> {
        let unwritten = self.local.unwritten;
        let JjFileState::Dirty { staging, .. } = &mut self.state else {
            return Err(VfsError::internal("a clean file has no bytes to move"));
        };
        match fs::rename(&*staging, &path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound && unwritten => {
                fs::File::create_new(&path)?;
            }
            moved => moved?,
        }
        *staging = path;
        self.local.unwritten = false;
        self.local.atime = Some(atime);
        self.local.mtime = Some(mtime);
        let times = fs::FileTimes::new().set_accessed(atime);
        let bytes = OpenOptions::new().write(true).open(self.staging_path()?);
        let stored = bytes.and_then(|bytes| bytes.set_times(times.set_modified(mtime)));
        if let Err(error) = stored {
            tracing::warn!("cannot keep the times of a file for a restart: {error}");
        }
        Ok(())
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
    /// from `fetch`, a dirty one's from its staging file), for
    /// [`Self::become_overlay`]. Removes `dest` again on failure. Never
    /// changes the file.
    pub fn copy_for_overlay(&mut self, dest: &Path, fetch: Fetch<'_>) -> VfsResult<()> {
        let copied = match &self.state {
            JjFileState::Clean { .. } => {
                let bytes = fetch(self, None)?;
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
        clock: &dyn Clock,
        overlay: &Overlay,
        data: PathBuf,
        ino: INodeNo,
    ) -> u16 {
        self.keep_shown_times(clock);
        if !self.move_lent_into(overlay, &data) {
            self.discard_staging();
        }
        self.state = JjFileState::Dirty {
            staging: data,
            generation: OVERLAY_GENERATION,
        };
        self.overlay_ino = Some(ino);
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
    fn keep_shown_times(&mut self, clock: &dyn Clock) {
        let shown = match &self.state {
            JjFileState::Clean { .. } => {
                let time = *self.time.get_or_insert_with(|| clock.now());
                Some((
                    self.local.atime.unwrap_or(time),
                    self.local.mtime.unwrap_or(time),
                    self.local.ctime.unwrap_or(time),
                ))
            }
            JjFileState::Dirty { .. } => self
                .dirty_attr(clock)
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

    /// The times of a held file: the data file's, but never earlier than
    /// jjfsd's record (or, without one, the times shown when the file was
    /// offered: a file restored after a restart has no record, and the clock
    /// would make an untouched file look newer than what was built from it).
    fn held_times(
        &mut self,
        clock: &dyn Clock,
        metadata: &fs::Metadata,
    ) -> (SystemTime, SystemTime, SystemTime) {
        let (floor_atime, floor_mtime, floor_ctime) = match self.floor {
            Some(floor) => floor,
            None => {
                let now = *self.time.get_or_insert_with(|| clock.now());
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
        self.changed_unseen(overlay);
        self.digest = now;
    }

    /// Counts a change that the kernel made behind jjfsd's back.
    fn changed_unseen(&mut self, overlay: &Overlay) {
        if let JjFileState::Dirty { generation, .. } = &mut self.state {
            *generation = overlay.record_mutation();
        }
        self.local.uploaded = None;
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
            JjFileState::Dirty { staging, .. } if self.lent => RuleBytes::Lent(staging.clone()),
            JjFileState::Dirty { staging, .. } => RuleBytes::Staging(staging.clone()),
        });
    }

    /// Records the id the snapshot's upload returned for the current content.
    /// A later change of the content forgets it.
    pub fn note_upload(&mut self, file_id: FileId) {
        self.local.uploaded = Some(file_id);
    }

    /// No older time may come back for a path whose file is gone. If the
    /// file was open for longer than its path stood, a checkout may have
    /// put another one there: the time of that one stays.
    pub(crate) fn forget_clean_time(&self, times: &CleanTimes) {
        if let JjFileState::Clean {
            file_id,
            origin_path,
        } = &self.state
            // The checkout that removed it has forgotten its time. The one at
            // its path now is that of another file.
            && !self.removed_by_checkout
        {
            times.forget_own(origin_path, file_id, self.executable, self.recorded);
        }
    }

    /// A rename moved the file away from its path (see `moved`).
    pub(crate) fn set_moved(&mut self) {
        self.moved = true;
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
            self.mapped = false;
            self.digest = None;
        }
        self.local.pinned = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever a checkout or a change leaves in a file keeps it in memory.
    #[test]
    fn a_file_with_anything_of_its_own_is_not_as_from_its_tree() {
        let now = SystemTime::now();
        let as_from_tree = |change: &dyn Fn(&mut LocalFile)| {
            let id = FileId::new(vec![1]);
            let mut file = LocalFile::clean(id, "a".to_owned(), false, Some(1));
            file.remember_time(now);
            change(&mut file);
            file.is_as_from_tree(None)
        };
        assert!(as_from_tree(&|_| {}));
        assert!(as_from_tree(&|file| file.size = None));
        type Change<'a> = &'a dyn Fn(&mut LocalFile);
        let changes: [(&str, Change<'_>); 23] = [
            ("content", &|file| {
                let (staging, generation) = (PathBuf::from("1"), 1);
                file.state = JjFileState::Dirty {
                    staging,
                    generation,
                };
            }),
            ("time", &|file| file.time = None),
            ("recorded", &|file| file.recorded = None),
            ("fresh_time", &|file| file.fresh_time = true),
            ("moved", &|file| file.moved = true),
            ("perm", &|file| file.local.perm = Some(0o600)),
            ("atime", &|file| file.local.atime = Some(now)),
            ("mtime", &|file| file.local.mtime = Some(now)),
            ("ctime", &|file| file.local.ctime = Some(now)),
            ("pinned", &|file| file.local.pinned = true),
            ("uploaded", &|file| {
                file.local.uploaded = Some(FileId::new(vec![2]))
            }),
            ("unwritten", &|file| file.local.unwritten = true),
            ("fsynced", &|file| file.local.fsynced = true),
            ("overlay_ino", &|file| {
                file.overlay_ino = Some(INodeNo::ROOT)
            }),
            ("bytes_owner", &|file| {
                file.bytes_owner = Some(Arc::default())
            }),
            ("handed_over", &|file| {
                file.handed_over = Some(PathBuf::from("1"))
            }),
            ("held", &|file| {
                file.held = Some(tempfile::tempfile().unwrap())
            }),
            ("lent", &|file| file.lent = true),
            ("mapped", &|file| file.mapped = true),
            ("removed_by_checkout", &|file| {
                file.removed_by_checkout = true
            }),
            ("digest", &|file| {
                file.digest = Some(Digest { len: 1, hash: 1 })
            }),
            ("offers", &|file| file.offers = Some(Box::default())),
            ("floor", &|file| file.floor = Some((now, now, now))),
        ];
        let missed = changes
            .into_iter()
            .filter(|(_, change)| as_from_tree(change));
        assert_eq!(missed.map(|(what, _)| what).collect::<Vec<_>>(), [""; 0]);
    }
}
