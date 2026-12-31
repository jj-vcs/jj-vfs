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

//! What a directory of a workspace decides about its names. It knows no file
//! system layer, so both dispatchers can ask it. It decides and records; it
//! moves nothing itself.
//!
//! * **[`ChangeTable`]:** per changed name, the generation of its last change
//!   and what the base tree has under it. The base is the tree the directory
//!   was read from or last checked out to. A name without a change still names
//!   its base entry (whose node may itself be dirty).
//! * **[`Names`]** answers whether a name is ignored here, and which links and
//!   moves are allowed. A path that the working-copy commit's tree tracks is
//!   never ignored; that is decided by path, not by this directory's base. In
//!   doubt a name is visible.
//! * **Hard links** exist only between ignored names, none of them
//!   `.gitignore`. A rename never puts one on a tracked or visible path: it is
//!   refused with `EXDEV`, before anything is removed, and `mv` copies instead.
//! * **[`restored`]:** what a record of the overlay index becomes after a
//!   restart, where the tree may have an entry by now.
//! * **Waiting:** [`Names`] asks its caller for trees and rule files. One that
//!   must not wait answers `None`, which is doubt.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs_reimpl::types::INodeNo;

use crate::classify::Classifier;
use crate::classify::CleanReader;
use crate::classify::GITIGNORE_NAME;
use crate::classify::OVERLAY_GENERATION;
use crate::marker_tree::MARKER_NAME;
use crate::overlay::Overlay;
use crate::overlay_index::PersistKind;
use crate::snapshot::join_path;

/// Fails unless `name` can be a protocol path component.
pub fn utf8_name(name: &OsStr) -> VfsResult<&str> {
    name.to_str().ok_or_else(|| {
        VfsError::invalid_argument(format!(
            "jj paths are UTF-8; {} is not",
            name.to_string_lossy()
        ))
    })
}

/// Fails if `name` cannot be changed in this directory, whatever is there.
pub fn check_name(name: &OsStr, at_root: bool) -> VfsResult<()> {
    utf8_name(name)?;
    if at_root && name == MARKER_NAME {
        return Err(
            VfsError::permission_denied("the .jj marker is read-only").with_errno(libc::EPERM)
        );
    }
    Ok(())
}

pub fn already_exists(name: &OsStr) -> VfsError {
    VfsError::already_exists(format!("{} exists", name.to_string_lossy()))
}

/// One changed name of a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryChange {
    /// The workspace generation of the last change to this name.
    pub generation: u64,
    /// What the base tree has under this name; `None` if nothing.
    pub base_kind: Option<FileType>,
}

impl EntryChange {
    /// Whether somebody changed the name. A checkout also records why it kept
    /// an entry: 0 for a directory with something in it, and
    /// [`OVERLAY_GENERATION`] for an ignored entry.
    pub fn is_made(&self) -> bool {
        self.generation != 0 && self.generation != OVERLAY_GENERATION
    }
}

/// The changed names of a directory, and the kinds of its base entries.
#[derive(Default)]
pub struct ChangeTable {
    /// Kinds of the base tree's entries; `None` until needed.
    base_kinds: Option<BTreeMap<OsString, FileType>>,
    changes: BTreeMap<OsString, EntryChange>,
}

impl ChangeTable {
    /// The table of a directory that no tree has.
    pub fn without_base() -> Self {
        Self {
            base_kinds: Some(BTreeMap::new()),
            changes: BTreeMap::new(),
        }
    }

    /// Every changed name since the base, sorted by name.
    pub fn changes(&self) -> &BTreeMap<OsString, EntryChange> {
        &self.changes
    }

    pub fn base_kinds(&self) -> Option<&BTreeMap<OsString, FileType>> {
        self.base_kinds.as_ref()
    }

    /// Fixes which entries the base tree has, from the `entries` the directory
    /// holds now. To be called before the first change, and before an entry
    /// becomes an overlay entry: those are left out, as the base never had
    /// them.
    pub fn capture_base(
        &mut self,
        entries: impl IntoIterator<Item = (OsString, INodeNo, FileType)>,
        classifier: &Classifier,
    ) {
        let kinds = entries
            .into_iter()
            .filter(|(_, ino, _)| !classifier.is_ignored_node(*ino))
            .map(|(name, _, kind)| (name, kind))
            .collect();
        self.base_kinds = Some(kinds);
    }

    /// What the base has under `name`.
    pub fn base_kind(&self, name: &OsStr) -> Option<FileType> {
        match self.changes.get(name) {
            Some(change) => change.base_kind,
            None => self
                .base_kinds
                .as_ref()
                .and_then(|kinds| kinds.get(name).copied()),
        }
    }

    pub fn record(&mut self, name: OsString, change: EntryChange) {
        self.changes.insert(name, change);
    }

    pub fn forget(&mut self, name: &OsStr) {
        self.changes.remove(name);
    }

    /// Forgets the record that a checkout made for an overlay entry.
    pub fn forget_overlay_change(&mut self, name: &OsStr) {
        if self
            .changes
            .get(name)
            .is_some_and(|change| change.generation == OVERLAY_GENERATION)
        {
            self.changes.remove(name);
        }
    }

    /// A snapshot moved the entry `name` into the overlay: a change it made
    /// goes, as an overlay entry needs none, unless the base has an entry
    /// there (`base_kind`), whose removal stays recorded with `generation`.
    pub fn entry_demoted(
        &mut self,
        name: &OsStr,
        base_kind: Option<FileType>,
        generation: impl FnOnce() -> u64,
    ) {
        match base_kind {
            None => {
                self.changes.remove(name);
            }
            Some(kind) => {
                if !self.changes.contains_key(name) {
                    self.changes.insert(
                        name.to_owned(),
                        EntryChange {
                            generation: generation(),
                            base_kind: Some(kind),
                        },
                    );
                }
            }
        }
    }

    /// Gives the recorded change of `name`, if any, a fresh generation: a
    /// snapshot held its report back, so the checkout of that snapshot must
    /// keep the change (see `merge_directory`).
    pub fn restamp(&mut self, name: &OsStr, generation: impl FnOnce() -> u64) {
        if let Some(change) = self.changes.get_mut(name) {
            change.generation = generation();
        }
    }

    /// Sets a new base and the changes relative to it, after a checkout merged
    /// the entries.
    pub fn rebase(
        &mut self,
        base_kinds: BTreeMap<OsString, FileType>,
        changes: BTreeMap<OsString, EntryChange>,
    ) {
        self.base_kinds = Some(base_kinds);
        // A checkout keeps an overlay entry with a generation no counter
        // value reaches, and records it here; the record must not outlive the
        // entry (it would hide a later committed file of that name), so it is
        // dropped: an overlay entry needs no record.
        self.changes = changes
            .into_iter()
            .filter(|(_, change)| change.generation != OVERLAY_GENERATION)
            .collect();
    }
}

/// Whether jj tracks a new entry at a path, which is a directory if the second
/// argument says so: by the working-copy commit's tree (see
/// `classify::base_tracks`), and on core_vfs for a file also by what the last
/// snapshot reported (see `Classifier::came_with_a_reported_tree`). `None` if
/// that is not known.
pub type Tracks<'a> = &'a dyn Fn(&str, bool) -> Option<bool>;

/// One directory, for questions about names in it.
pub struct Names<'a> {
    pub overlay: &'a Overlay,
    /// Its inode, if its place is known.
    pub dir: Option<INodeNo>,
    /// The path of the tree it was read from; `None` if it was made here.
    pub base_path: Option<&'a str>,
    pub tracks: Tracks<'a>,
    pub reader: CleanReader<'a>,
}

impl Names<'_> {
    /// Whether the new entry `name` is ignored: an untracked name that the
    /// rules on disk match. `false` on any doubt.
    pub fn is_ignored(&self, name: &OsStr, is_dir: bool, base_kind: Option<FileType>) -> bool {
        let classifier = self.overlay.classifier();
        let (Some(dir), Some(name)) = (self.dir, name.to_str()) else {
            return false;
        };
        // Tracked is a question about the path. A directory read from the tree
        // it still sits in answers it with its base entries; a local one, or
        // one that moved, is asked of the working-copy commit's tree.
        let dir_path = classifier.dir_path(dir);
        if let Some(dir_path) = &dir_path
            && classifier.is_reserved(&join_path(dir_path, name))
        {
            return true;
        }
        let by_node = match (self.base_path, &dir_path) {
            (Some(base), Some(path)) => base == path,
            _ => false,
        };
        let tracked = if by_node {
            Some(crate::classify::tracks_new(base_kind, is_dir))
        } else {
            dir_path.and_then(|path| (self.tracks)(&join_path(&path, name), is_dir))
        };
        // A file or symlink that a snapshot reported at this very path stays
        // tracked until the next snapshot, as in stock jj, which reads
        // "tracked" from the last snapshot: a file deleted and made again
        // here, or saved by a rename over it, is not ignored whatever the
        // rules say by now.
        if !is_dir
            && let Some(dir_path) = classifier.dir_path(dir)
            && classifier.was_reported_as_file(&join_path(&dir_path, name))
        {
            return false;
        }
        // In doubt the entry is dirty: a visible change, never a hidden one.
        tracked == Some(false) && classifier.classify_new(dir, name, is_dir, self.reader)
    }

    /// Whether a rename that gives the inode `ino` (of `kind`) the name `name`
    /// here records it in the overlay index: an overlay entry that stays hidden
    /// there or keeps some below it, or a tree directory that holds records.
    pub fn records_move(
        &self,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        base_kind: Option<FileType>,
    ) -> bool {
        let classifier = self.overlay.classifier();
        let is_dir = kind == FileType::Directory;
        if classifier.is_ignored_node(ino) {
            self.is_ignored(name, is_dir, base_kind) || (is_dir && classifier.keeps_kids(ino))
        } else {
            is_dir
                && classifier
                    .dir_path(ino)
                    .is_some_and(|old| classifier.holds_records_at_or_below(&old))
        }
    }

    /// Before the inode `ino` takes the name `name` here: if another entry
    /// gives way to it there (an exchange), tells the classifier whether that
    /// one is ignored where `ino` came from, under the rules of now. In doubt
    /// it is not, and a start that finds it set aside keeps it in `lost-`.
    /// The answer holds for one move: once that is made or refused, the caller
    /// takes it back with [`Classifier::note_partner`].
    pub fn judge_partner(&self, name: &OsStr, ino: INodeNo) {
        let classifier = self.overlay.classifier();
        let Some(dir) = self.dir else {
            return;
        };
        let Some(displaced) = classifier.displaced_by(ino, dir, &name.to_owned()) else {
            return;
        };
        let tracked = (self.tracks)(&displaced.from, displaced.is_dir);
        let ignored = tracked == Some(false)
            && (displaced.is_dir || !classifier.was_reported_as_file(&displaced.from))
            && displaced.from_name.to_str().is_some_and(|from_name| {
                classifier.classify_new(
                    displaced.from_dir,
                    from_name,
                    displaced.is_dir,
                    self.reader,
                )
            });
        classifier.note_partner(ino, ignored.then_some(displaced.from));
    }

    /// A name of a linked overlay file moves only where it stays ignored, and
    /// never onto `.gitignore`; so does a directory holding such names, each
    /// at its new path (judged by the rules above the destination, the rule
    /// files inside the moved directory, which move with it, and the tree).
    /// Anything else fails with `EXDEV`, for the caller to return before the
    /// rename removes anything, and `mv` copies instead. So a rename never
    /// puts a hard link on a tracked path or a visible one.
    ///
    /// Needs to be asked only if [`moves_links`].
    pub fn check_links_move(
        &self,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        base_kind: Option<FileType>,
    ) -> VfsResult<()> {
        let classifier = self.overlay.classifier();
        if kind != FileType::Directory {
            if name == GITIGNORE_NAME || !self.is_ignored(name, false, base_kind) {
                return Err(link_leaves());
            }
            return Ok(());
        }
        // Everything below an ignored directory is ignored.
        if self.is_ignored(name, true, base_kind) {
            return Ok(());
        }
        let (Some(dir), Some(name)) = (self.dir, name.to_str()) else {
            return Err(link_leaves());
        };
        let Some(dir_path) = classifier.dir_path(dir) else {
            return Err(link_leaves());
        };
        for linked in classifier.linked_names_below(ino) {
            let moved = format!("{name}/{}", linked.rel);
            let full = join_path(&dir_path, &moved);
            if classifier.is_reserved(&full) {
                continue;
            }
            if (self.tracks)(&full, false) != Some(false) {
                return Err(link_leaves());
            }
            // Under the rules above the destination and the rule files that
            // move with the directory.
            if classifier.verdict_after_move(dir, name, &linked, self.reader)
                != crate::classify::Verdict::Ignored
            {
                return Err(link_leaves());
            }
        }
        Ok(())
    }

    /// Whether the overlay file `ino` can have the further name `name` here,
    /// which is free. Anything but an ignored file at an ignored name fails
    /// with `EPERM`, as before hard links were supported, so no hard link ever
    /// spans the tracked and the ignored files. Returns the directory's inode.
    pub fn check_link(
        &self,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        base_kind: Option<FileType>,
    ) -> VfsResult<INodeNo> {
        let refused = |why: &str| {
            VfsError::permission_denied(format!(
                "hard links are supported between ignored files only: {why}"
            ))
            .with_errno(libc::EPERM)
        };
        let classifier = self.overlay.classifier();
        // An open file whose last name is gone (`link(2)`: `ENOENT`, not a
        // refusal of links: a caller such as cargo copies on `EPERM`).
        if matches!(kind, FileType::RegularFile | FileType::Symlink)
            && classifier.is_ignored_node(ino)
            && classifier.name_count(ino) == 0
        {
            return Err(
                VfsError::not_found_with_message("the file has no name left")
                    .with_errno(libc::ENOENT),
            );
        }
        if !matches!(kind, FileType::RegularFile | FileType::Symlink) || !classifier.can_link(ino) {
            return Err(refused("the source is not an ignored file"));
        }
        // A rule file decides what is ignored; it is never a hard link, and
        // never linked from: its directory's rules are bound to its inode,
        // which a split would leave with the other name.
        if name == GITIGNORE_NAME || classifier.has_name(ino, OsStr::new(GITIGNORE_NAME)) {
            return Err(refused("a .gitignore is never linked"));
        }
        let Some(dir) = self.dir else {
            return Err(refused("the directory's place is not known yet"));
        };
        if !self.is_ignored(name, false, base_kind) {
            return Err(refused("the new name would not be ignored"));
        }
        Ok(dir)
    }
}

/// The error of a move that would take a hard link to a tracked or visible
/// path.
pub fn link_leaves() -> VfsError {
    VfsError::invalid_argument("a hard-linked ignored file moves only to another ignored name")
        .with_errno(libc::EXDEV)
}

/// Whether a move of the inode `ino` moves a name of a file that has others, so
/// that [`Names::check_links_move`] has to allow it. A name counts as linked
/// while another name of its file waits to be linked again, too (after a
/// restart that could not read its directory).
pub fn moves_links(overlay: &Overlay, ino: INodeNo, kind: FileType) -> bool {
    let classifier = overlay.classifier();
    if kind == FileType::Directory {
        return !classifier.linked_names_below(ino).is_empty();
    }
    let waiting = classifier
        .entry_of(ino)
        .is_some_and(|entry| overlay.bytes_shared(&entry));
    classifier.name_count(ino) >= 2 || waiting
}

/// What a record of the overlay index becomes after a restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restored {
    /// An overlay entry again.
    Entry,
    /// Nothing: the tree has the directory, whose own records stay pending
    /// until it is read.
    TreeDirectory,
    /// Nothing, and the record goes: the tree has the name, and the other names
    /// of the file keep the bytes.
    ForgetRecord,
    /// A change to the file that the tree has at the name, as after a checkout:
    /// the bytes on disk win.
    Change,
    /// Nothing: its bytes are set aside in `lost-`.
    SetAside,
}

/// Decides about the record of `kind` at a name where the tree has a directory
/// (`Some(true)`), something else (`Some(false)`) or nothing. `shared`: another
/// record names its bytes, so it is a name of a file with hard links.
/// `reserved`: the name is the marker's.
pub fn restored(
    kind: &PersistKind,
    in_tree: Option<bool>,
    shared: bool,
    reserved: bool,
) -> Restored {
    match in_tree {
        Some(true) if *kind == PersistKind::Dir => Restored::TreeDirectory,
        Some(_) if shared => Restored::ForgetRecord,
        Some(false) if matches!(kind, PersistKind::File { .. }) => Restored::Change,
        Some(_) => Restored::SetAside,
        None if reserved => Restored::SetAside,
        None => Restored::Entry,
    }
}
