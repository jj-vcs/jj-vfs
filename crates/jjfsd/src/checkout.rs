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

//! Checkout and retiring of dirty entries (C-A). Owner: package A6.
//!
//! * Swaps the workspace root to a new tree and drops every dirty entry with
//!   `gen <= keep_entries_after_gen`; later entries stay on top of the new
//!   tree.
//! * Keeps every directory that held no file or symlink at any depth before the
//!   checkout (created locally, or emptied locally), as a local directory: jj
//!   trees hold no empty directories, so it survives snapshot and checkout
//!   until it is removed. Such a directory is not a dirty entry: it never makes
//!   a checkout without `keep_entries_after_gen` fail with `DIRTY`.
//! * Puts a file or symlink of the new tree in the place of a directory, unless
//!   something in there is newer than the threshold. Empty directories in there
//!   go, and ignored files are set aside in `lost-*`. If they kept the
//!   directory, the next snapshot would report the committed file as deleted.
//! * Without `keep_entries_after_gen`, any dirty entry fails the checkout with
//!   `DIRTY` and changes nothing.
//! * Live inodes whose content changed are invalidated in the kernel after the
//!   store lock is released, never inside a FUSE callback. The kernel keeps
//!   entries and attributes for an hour (`AdapterConfig`), so every entry and
//!   attribute a checkout changes must be invalidated here: a miss stays
//!   visible for that hour.
//! * Staging files of dropped entries are deleted when their last open handle
//!   closes.
//! * Merges in place, under `lock_all`, so live inodes keep their numbers: a
//!   shell's working directory inside the mount survives a checkout. Every
//!   directory's base becomes its tree in the new root, and its changes are
//!   only the kept ones. New trees are read with `ReadTree` under the lock
//!   (allowed like a hydration, see `core_vfs_reimpl::locking`), all of them
//!   before anything changes, so a failed read leaves the workspace as it was.
//!   A hydrated directory whose base already is its new tree at the same path,
//!   with nothing changed at or below it, is skipped without a `ReadTree`; a
//!   directory below it whose read failed is read again when next used.
//! * A retired file whose content or executable bit changed is invalidated, and
//!   a new content gets a new mtime, so tools that compare times see it. A
//!   dirty file committed as jjfsd uploaded it (the new id is the one its
//!   upload returned, with no write since) has only its attributes invalidated:
//!   the kernel's pages already hold the committed bytes, so a read after the
//!   snapshot needs no `ReadFile`.
//! * `keep_paths` (set only by `jj file untrack`): a file or symlink at one of
//!   those paths that the new tree has nothing at becomes an overlay entry in
//!   place, instead of being retired and deleted: same inode (open handles go
//!   on), its current bytes (a dirty file's, including writes newer than the
//!   snapshot, from its staging file; a clean file's from jj-daemon, read in
//!   the first pass with the other reads, under the store lock) copied to
//!   `<state dir>/overlay/data` and recorded in the overlay index before the
//!   checkout answers. A failed first pass changes nothing and removes the
//!   copies. Nothing is kept for a path the new tree has an entry at (the tree
//!   wins, as in any checkout). Whether the rules ignore the kept path is not
//!   decided here: the next snapshot re-evaluates every overlay entry, and one
//!   no rule ignores becomes an ordinary dirty entry, so nothing is deleted or
//!   hidden on a wrong guess.
//! * Strict and keeping checkouts share one rule: a change with a generation
//!   above the threshold is kept as it is; everything else takes the new tree's
//!   state. A strict checkout uses the current generation, after checking that
//!   a snapshot would report nothing.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs_reimpl::types::INodeNo;

pub use crate::backends::checkout::JjControlHandler;
use crate::cas::FileId;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::classify::OVERLAY_GENERATION;
use crate::local_file::JjFileState;
use crate::marker_tree::MARKER_NAME;
use crate::name_rules::EntryChange;
use crate::nodes::DirectoryNode;
use crate::nodes::JjNotHydrated;
use crate::nodes::JjSymlinkState;
use crate::nodes::MergeNodes;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;
use crate::snapshot::join_path;

/// Those of `paths` that can name an entry.
pub(crate) fn paths_to_keep(paths: &[String]) -> HashSet<String> {
    let is_name = |part: &str| !part.is_empty() && part != "." && part != "..";
    let paths = paths.iter().filter(|path| path.split('/').all(is_name));
    paths.cloned().collect()
}

/// What the first pass prepared for a kept entry.
enum Prepared {
    /// A new file under `overlay/data` holding the bytes.
    File(PathBuf),
    /// The target of a symlink.
    Symlink(String),
}

/// Ends a checkout's phase in the overlay unless it reached `end_checkout`.
/// One that failed or panicked in its apply pass (`applying`) may have
/// retired some entries: the instance id changes, so that jj-daemon no
/// longer takes this jjfsd as the one holding every write it reported.
pub(crate) struct Unfinished<'a> {
    overlay: &'a Overlay,
    applying: bool,
}

impl<'a> Unfinished<'a> {
    pub(crate) fn new(overlay: &'a Overlay) -> Self {
        Self {
            overlay,
            applying: false,
        }
    }

    /// From here on a failure may leave some entries retired.
    pub(crate) fn applying(&mut self) {
        self.applying = true;
    }

    /// The checkout reached [`Overlay::end_checkout`].
    pub(crate) fn done(self) {
        std::mem::forget(self);
    }
}

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        self.overlay.clean_times().sync();
        self.overlay.fail_checkout();
        if self.applying {
            crate::control::renew_instance_id();
        }
    }
}

/// Kernel caches to drop once the store lock is released.
#[derive(Default)]
pub(crate) struct Invalidations {
    pub(crate) entries: Vec<(INodeNo, OsString)>,
    /// Attributes and cached pages.
    pub(crate) inodes: BTreeSet<INodeNo>,
    /// Attributes only.
    pub(crate) attributes: BTreeSet<INodeNo>,
}

impl Invalidations {
    pub(crate) fn merge(&mut self, other: Self) {
        self.entries.extend(other.entries);
        self.inodes.extend(other.inodes);
        self.attributes.extend(other.attributes);
    }
}

/// What became of one current entry.
enum Outcome {
    /// The node stays under its name and now matches the new tree, apart from
    /// kept changes inside it (`kept`).
    Merged { kept: bool },
    /// The node stays as a kept change of the name, with this generation.
    Kept { generation: u64 },
    /// The node goes; the new tree's entry, if any, takes its place.
    Replace,
}

/// Every entry of a tree.
pub type TreeEntries = BTreeMap<String, TreeEntryKind>;

/// Where a merge gets its trees from.
pub trait TreeSource {
    /// Every entry of `tree_id` at `path`, or `None` if it is not here and the
    /// source does not wait for it.
    fn entries(&mut self, path: &str, tree_id: &TreeId) -> VfsResult<Option<TreeEntries>>;
}

pub fn kind_of(entry: &TreeEntryKind) -> FileType {
    match entry {
        TreeEntryKind::File { .. } => FileType::RegularFile,
        TreeEntryKind::Symlink { .. } => FileType::Symlink,
        TreeEntryKind::Tree { .. } => FileType::Directory,
    }
}

/// The merge of a workspace with another tree. [`Self::prepare`] reads and
/// checks and changes no entry; [`Self::publish`] then needs no tree and no
/// content. Whoever has one keeps everybody else from changing the workspace
/// until it goes: `publish` relies on what `prepare` has seen.
pub struct Merge<'c, N, T> {
    nodes: &'c mut N,
    source: &'c mut T,
    overlay: &'c Overlay,
    keep: u64,
    /// The paths `jj file untrack` asked to keep (see the module docs).
    keep_paths: &'c HashSet<String>,
    /// Kept entries made ready by the first pass; whatever is left when the
    /// checkout ends, failed or not, is deleted again.
    prepared: HashMap<INodeNo, Prepared>,
    /// `false` for the first pass, which only reads trees.
    apply: bool,
    /// The pass between the first and the apply pass: it walks like the first
    /// one, changing no directory, but makes the prepared entries overlay
    /// entries and writes their records.
    recording: bool,
    /// The entries that pass made overlay entries.
    kept: HashSet<INodeNo>,
    /// The modes of the files the apply pass will retire with a kept mode,
    /// collected by the recording pass and written before the apply pass.
    mode_changes: Vec<crate::mode_store::FileMode>,
    /// Directories nobody listed that the checkout shows at a new path with
    /// the tree they had, as `(from, to)`: their files have no nodes to carry
    /// their modes, so the records below `from` are copied below `to`.
    moves: Vec<(String, String)>,
    /// The directories that a pass found to be as in the new tree, with no
    /// change at or below them. No later pass looks again: nobody else changes
    /// the workspace for as long as there is a merge, and the merge itself
    /// leaves them alone. An entry that it keeps gets bytes of its own, which
    /// would show there too if it had a second name. Today only ignored files
    /// can have one, but keeping an entry empties this all the same.
    clean: HashSet<INodeNo>,
    /// Tree paths where the apply pass kept a change or an entry and did not
    /// look further, and those that the nodes kept there still carry: the
    /// clean-time store keeps its moved-away paths at, above or below them
    /// (see `CleanTimes::placed_again`).
    kept_at: BTreeSet<String>,
    trees: HashMap<TreeId, TreeEntries>,
    /// The source did not have a tree the first pass needs.
    missed: bool,
    /// The merge is below a directory whose name goes to a file or symlink of
    /// the new tree: nothing in there stays.
    clearing: bool,
    /// What the last snapshot uploaded (see `Overlay::note_upload`).
    uploads: HashMap<INodeNo, (u64, FileId)>,
    invalidations: Invalidations,
}

impl<N, T> Drop for Merge<'_, N, T> {
    fn drop(&mut self) {
        for (_, prepared) in self.prepared.drain() {
            if let Prepared::File(path) = prepared
                && let Err(error) = std::fs::remove_file(&path)
            {
                tracing::warn!("cannot remove {}: {error}", path.display());
            }
        }
    }
}

impl<'c, N: MergeNodes, T: TreeSource> Merge<'c, N, T> {
    /// A merge that keeps the changes with a generation above `keep`, and the
    /// entries at `keep_paths`.
    pub fn new(
        nodes: &'c mut N,
        source: &'c mut T,
        overlay: &'c Overlay,
        keep: u64,
        keep_paths: &'c HashSet<String>,
    ) -> Self {
        Self {
            nodes,
            source,
            overlay,
            keep,
            keep_paths,
            prepared: HashMap::new(),
            apply: false,
            recording: false,
            kept: HashSet::new(),
            mode_changes: Vec::new(),
            moves: Vec::new(),
            clean: HashSet::new(),
            kept_at: BTreeSet::new(),
            trees: HashMap::new(),
            missed: false,
            clearing: false,
            uploads: HashMap::new(),
            invalidations: Invalidations::default(),
        }
    }

    /// The first pass: reads every tree the merge with `root_tree_id` needs,
    /// and the bytes of the entries to keep. Returns `false` if the source does
    /// not have some of the trees. It has been asked for each that the merge is
    /// known to need by then, and nothing has changed.
    pub fn prepare(&mut self, root_tree_id: &TreeId) -> VfsResult<bool> {
        self.merge_root(root_tree_id)?;
        Ok(!self.missed)
    }

    /// Changes the workspace to `root_tree_id`, which [`Self::prepare`] has
    /// read; it fails, and changes nothing, if a tree was not there. `uploads`
    /// is what the last snapshot uploaded. After any other failure some entries
    /// may be retired.
    pub fn publish(
        &mut self,
        root_tree_id: &TreeId,
        uploads: HashMap<INodeNo, (u64, FileId)>,
    ) -> VfsResult<()> {
        if self.missed {
            return Err(VfsError::internal("tree not read in the first pass"));
        }
        let overlay = self.overlay;
        let _ends_moved = overlay.clean_times().ends_moved();
        self.uploads = uploads;
        // Kept entries first, with their index records: a record that cannot
        // be written fails here, before any directory has taken the new
        // tree's entries, so the directories that still hold the tracked
        // files still know them (a later deletion is then reported).
        self.recording = true;
        let recorded = self.merge_root(root_tree_id);
        if recorded.is_ok() {
            // The modes of the files about to be retired, on disk before any
            // is (a write that fails stays in memory; see `mode_store`).
            overlay.modes().checkout(&self.mode_changes, &self.moves);
        }
        self.recording = false;
        self.apply = true;
        overlay.clean_times().begin_batch();
        let applied = recorded
            .and_then(|()| self.merge_root(root_tree_id))
            .and_then(|()| {
                overlay.test_point("checkout:placed");
                // A line a failed attempt left queued (the entry is an overlay
                // entry already, so the retry keeps nothing again) is written
                // before this one answers.
                if !self.keep_paths.is_empty() && overlay.classifier().index_unwritten() {
                    overlay.classifier().repair_index()?;
                }
                Ok(())
            });
        overlay.clean_times().sync();
        if applied.is_ok() {
            // Only a checkout that went through gave its nodes their paths.
            overlay.clean_times().placed_again(&self.kept_at);
        }
        applied
    }

    pub(crate) fn nodes(&self) -> &N {
        self.nodes
    }

    /// What the kernel has to drop, also after a failure.
    pub(crate) fn take_invalidations(&mut self) -> Invalidations {
        std::mem::take(&mut self.invalidations)
    }

    fn merge_root(&mut self, root_tree_id: &TreeId) -> VfsResult<()> {
        self.merge_directory(INodeNo::ROOT, "", Some(root_tree_id))
            .map(|_| ())
    }

    /// Every entry of `tree_id`, read once per checkout. `None`, in the first
    /// pass, if the source does not have it.
    fn tree(&mut self, path: &str, tree_id: &TreeId) -> VfsResult<Option<TreeEntries>> {
        if let Some(entries) = self.trees.get(tree_id) {
            return Ok(Some(entries.clone()));
        }
        if self.apply {
            return Err(VfsError::internal("tree not read in the first pass"));
        }
        let entries = self.source.entries(path, tree_id)?;
        match &entries {
            Some(entries) => {
                self.trees.insert(tree_id.clone(), entries.clone());
            }
            None => self.missed = true,
        }
        Ok(entries)
    }

    fn directory(&mut self, ino: INodeNo) -> VfsResult<DirectoryNode> {
        self.nodes
            .directory(ino)?
            .ok_or_else(|| VfsError::internal(format!("inode {ino} is not a JjDirectory")))
    }

    /// Merges the directory `ino` at `path` with `new_tree`, or with nothing
    /// when the new root has no directory there. Returns whether it holds a
    /// kept change at any depth.
    fn merge_directory(
        &mut self,
        ino: INodeNo,
        path: &str,
        new_tree: Option<&TreeId>,
    ) -> VfsResult<bool> {
        let apply = self.apply;
        let overlay = self.overlay;
        let base = match self.directory(ino)? {
            // Unread, or its read failed: unchanged either way, it simply
            // becomes the new tree. A failed one is reset even to the same
            // tree, so it is read again; its cached failure must not stop the
            // checkout halfway.
            unread @ (DirectoryNode::Unread(_) | DirectoryNode::Failed(_)) => {
                if self.recording
                    && let (Some(tree_id), DirectoryNode::Unread(state)) = (new_tree, &unread)
                    && state.origin_path != path
                    && state.tree_id == *tree_id
                {
                    self.moves
                        .push((state.origin_path.clone(), path.to_owned()));
                }
                if let Some(tree_id) = new_tree
                    && !matches!(&unread, DirectoryNode::Unread(state)
                        if state.tree_id == *tree_id && state.origin_path == path)
                    && apply
                {
                    self.nodes.reset_to_tree(ino, path, tree_id)?;
                    self.invalidations.inodes.insert(ino);
                }
                return Ok(false);
            }
            DirectoryNode::Read(base) => base,
        };
        // An unchanged directory already showing the new tree needs no
        // ReadTree: after a `grep -r` most hydrated directories are like this.
        let same_base =
            base.is_some_and(|base| Some(&base.tree_id) == new_tree && base.origin_path == path);
        if same_base && (self.clean.contains(&ino) || self.is_clean(ino)?) {
            self.clean.insert(ino);
            if apply {
                self.forget_failures_below(ino)?;
            }
            return Ok(false);
        }
        let changes = self.nodes.changes(ino)?;
        let changes = changes.map_or_else(BTreeMap::new, |table| table.changes().clone());
        let current: BTreeMap<OsString, (INodeNo, FileType)> = self
            .nodes
            .children(ino)?
            .into_iter()
            .map(|(name, ino, kind)| (name, (ino, kind)))
            .collect();
        let new_entries = match new_tree {
            Some(tree_id) => match self.tree(path, tree_id)? {
                Some(entries) => entries,
                // What is below is asked for once this tree is here.
                None => return Ok(false),
            },
            None => BTreeMap::new(),
        };
        let mut names: BTreeSet<OsString> = current.keys().cloned().collect();
        names.extend(changes.keys().cloned());
        names.extend(new_entries.keys().map(OsString::from));

        let mut kept_inside = false;
        let mut new_changes = BTreeMap::new();
        let mut listing_changed = false;
        // Set once an entry is replaced: from then on the directory's
        // recorded time is older than the mtime it shows.
        let mut time_forgotten = false;
        for name in names {
            if path.is_empty() && name == MARKER_NAME {
                continue;
            }
            let utf8 = name.to_string_lossy().into_owned();
            let child_path = join_path(path, &utf8);
            let new = new_entries.get(&utf8);
            let base_kind = new.map(kind_of);
            let cur = current.get(&name).copied();
            // The tree takes a name that waits to be linked again: the wait
            // ends (its bytes go to `lost-` if it was the file's last name).
            if apply && new.is_some() {
                self.overlay.claim_waiting(path, &utf8);
            }
            if new.is_none()
                && self.keep_paths.contains(&child_path)
                && let Some((child, kind)) = cur
                && self.keep_entry(ino, &name, child, kind)?
            {
                // An overlay entry now: no record in `new_changes`, which
                // would hide a later committed file of that name.
                kept_inside = true;
                self.kept_at.insert(child_path);
                continue;
            }
            if let Some(change) = changes.get(&name)
                && self.keeps(change, cur.map(|(_, kind)| kind), &child_path)
            {
                new_changes.insert(
                    name.clone(),
                    EntryChange {
                        generation: change.generation,
                        base_kind,
                    },
                );
                kept_inside |= cur.is_some();
                if apply && let Some((child, kind)) = cur {
                    let carried = self.carried_path(ino, &name, child, kind)?;
                    self.kept_at.extend(carried);
                }
                self.kept_at.insert(child_path);
                continue;
            }
            let outcome = match cur {
                None => Outcome::Replace,
                Some((child, kind)) => {
                    self.nodes.register(ino, &name, child)?;
                    self.merge_child(child, kind, &child_path, new)?
                }
            };
            match outcome {
                Outcome::Merged { kept } => {
                    // A directory was walked, so what is below it is
                    // recorded on its own; a file is not looked at again.
                    if kept && cur.is_some_and(|(_, kind)| kind != FileType::Directory) {
                        self.kept_at.insert(child_path.clone());
                    }
                    kept_inside |= kept;
                }
                Outcome::Kept { generation } => {
                    self.kept_at.insert(child_path.clone());
                    // The tree's entry is of another kind (an ignored entry
                    // it now tracks): it takes the name over at the next
                    // call, so the kernel must not go on serving the node it
                    // knows under it.
                    if self.apply
                        && let (Some((_, kind)), Some(base_kind)) = (cur, base_kind)
                        && base_kind != kind
                    {
                        self.invalidations.entries.push((ino, name.clone()));
                        listing_changed = true;
                    }
                    new_changes.insert(
                        name.clone(),
                        EntryChange {
                            generation,
                            base_kind,
                        },
                    );
                    kept_inside = true;
                }
                Outcome::Replace => {
                    if cur.is_none() && new.is_none() {
                        continue;
                    }
                    listing_changed = true;
                    if self.apply {
                        if !time_forgotten {
                            // The removal touches the directory; a failure
                            // below must not leave an older time on record.
                            overlay.clean_times().forget(path);
                            time_forgotten = true;
                        }
                        self.replace(ino, &name, cur.map(|(child, _)| child), &child_path, new)?;
                    }
                }
            }
        }
        if self.apply {
            let base = new_tree.map(|tree_id| JjNotHydrated {
                origin_path: path.to_owned(),
                tree_id: tree_id.clone(),
            });
            let taken = self.nodes.rebase(ino, base, &new_entries, new_changes)?;
            // The kernel knows each such name as the overlay entry's inode,
            // which keeps its other names (fewer links now), or is gone.
            listing_changed |= !taken.is_empty();
            for (name, taken_ino) in taken {
                self.invalidations.entries.push((ino, name));
                self.invalidations.attributes.insert(taken_ino);
            }
            self.nodes
                .settle_times(ino, path, new_tree, listing_changed)?;
            if listing_changed {
                self.invalidations.inodes.insert(ino);
            }
        }
        Ok(kept_inside)
    }

    /// The changes at `path` with a higher generation stay; `None` stands for
    /// all of them. A snapshot leaves out what is at a name that jj reserves
    /// (see `snapshot::Walk::leaves_out`), so no tree ever has a change there.
    fn keep_at(&self, path: &str) -> Option<u64> {
        let reserved = self.overlay.classifier().is_reserved(path);
        (!reserved).then_some(self.keep)
    }

    /// Whether the `change` of the name at `path` stays, where something of
    /// the kind `now` is, if anything.
    fn keeps(&self, change: &EntryChange, now: Option<FileType>, path: &str) -> bool {
        // An earlier checkout kept the directory for what is in it: nobody made
        // or moved it, so the merge looks at each entry.
        if now == Some(FileType::Directory) && change.generation == 0 {
            return false;
        }
        Some(change.generation) > self.keep_at(path)
    }

    /// The tree path that `child` (of `kind`), entry `name` of `parent`,
    /// which the merge keeps without looking into it, can still carry from
    /// before a rename (see `CleanTimes::placed_again`): a clean file's or
    /// symlink's origin path, and for a directory the root (`""`), as
    /// anything renamed can be below it. So a kept new directory that is not
    /// ignored still keeps every moved-away path.
    fn carried_path(
        &mut self,
        parent: INodeNo,
        name: &OsString,
        child: INodeNo,
        kind: FileType,
    ) -> VfsResult<Option<String>> {
        if kind == FileType::Directory {
            return Ok(Some(String::new()));
        }
        // The store may not have made the node yet.
        self.nodes.register(parent, name, child)?;
        Ok(match kind {
            FileType::RegularFile => {
                (self.nodes.file(child)?).and_then(|file| file.origin_path().map(str::to_owned))
            }
            FileType::Symlink => (self.nodes.symlink(child)?).and_then(|symlink| match &*symlink {
                JjSymlinkState::Clean { origin_path, .. } => Some(origin_path.clone()),
                JjSymlinkState::Local { .. } => None,
            }),
            _ => None,
        })
    }

    /// Keeps the file or symlink `child`, entry `name` of `parent`, as an
    /// overlay entry (see the module docs): the first pass copies its bytes
    /// aside, the second makes it the overlay entry. Returns `false` for an
    /// entry this does not apply to (a directory, one that already is an
    /// overlay entry); the ordinary rules then decide.
    fn keep_entry(
        &mut self,
        parent: INodeNo,
        name: &OsString,
        child: INodeNo,
        kind: FileType,
    ) -> VfsResult<bool> {
        if !matches!(kind, FileType::RegularFile | FileType::Symlink) {
            return Ok(false);
        }
        self.nodes.register(parent, name, child)?;
        let overlay = self.overlay;
        let classifier = overlay.classifier();
        if self.apply {
            // Made an overlay entry by the recording pass, which left it
            // out of the directory's changes.
            return Ok(self.kept.contains(&child));
        }
        if !self.recording {
            // A record without a path would not survive a restart: refuse
            // before anything changes rather than keep a file that is lost
            // later.
            if !classifier.child_path_known(parent, name) {
                return Err(VfsError::internal(format!(
                    "cannot record the kept entry {} in the overlay index: its directory is \
                     unknown",
                    name.to_string_lossy()
                )));
            }
            let prepared = if kind == FileType::RegularFile {
                let Some(file) = self.nodes.file(child)? else {
                    return Ok(false);
                };
                if file.generation() == Some(OVERLAY_GENERATION) {
                    return Ok(false);
                }
                drop(file);
                let dest = overlay.new_ignored_path();
                self.nodes.copy_for_overlay(child, &dest)?;
                Prepared::File(dest)
            } else {
                let Some(symlink) = self.nodes.symlink(child)? else {
                    return Ok(false);
                };
                if symlink.generation() == Some(OVERLAY_GENERATION) {
                    return Ok(false);
                }
                drop(symlink);
                self.nodes.load_target(child)?;
                let target = self
                    .nodes
                    .symlink(child)?
                    .and_then(|symlink| symlink.target().map(str::to_owned))
                    .ok_or_else(|| VfsError::internal("symlink target not loaded"))?;
                Prepared::Symlink(target)
            };
            self.prepared.insert(child, prepared);
            return Ok(true);
        }
        self.clean.clear();
        // Before the entry stops counting as the tree's: see the method.
        self.nodes.capture_base(parent)?;
        let Some(prepared) = self.prepared.remove(&child) else {
            // Not prepared: the first pass declined it.
            return Ok(false);
        };
        let entry = match prepared {
            Prepared::File(dest) => {
                let Some(file) = self.nodes.file(child)? else {
                    return Err(VfsError::internal("a kept file is gone"));
                };
                let executable = file.executable();
                drop(file);
                let data = dest
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let perm = self.nodes.become_overlay(child, dest)?;
                if let Some(mut file) = self.nodes.file(child)? {
                    file.own_bytes_by(overlay.classifier_handle());
                }
                Persist {
                    kind: PersistKind::File { executable },
                    data,
                    perm: Some(perm),
                }
            }
            Prepared::Symlink(target) => {
                let Some(mut symlink) = self.nodes.symlink(child)? else {
                    return Err(VfsError::internal("a kept symlink is gone"));
                };
                symlink.become_overlay();
                Persist {
                    kind: PersistKind::Symlink,
                    data: target,
                    perm: None,
                }
            }
        };
        classifier.mark_ignored(child, parent, name.clone(), entry);
        // The next snapshot asks the rules: an entry no rule ignores becomes
        // an ordinary change, never a deleted or hidden one. Set before the
        // record is written, so that a failure below keeps it: the checkout
        // then fails and publishes nothing, the tree still tracks the file,
        // and the re-evaluation promotes the entry again (a file at a path
        // the tree tracks is tracked, whatever the rules say), so an edit of
        // it is reported by the next snapshot.
        classifier.mark_rules_changed();
        // The record must be on disk before the checkout answers: a stop
        // while its line is only queued would lose the kept entry at the next
        // start. Failing here fails the checkout visibly; the file is
        // still visible with its bytes in place, and the queued line is
        // written by the next repair, or at shutdown.
        if classifier.index_unwritten() {
            classifier.repair_index().map_err(|error| {
                VfsError::eio(format!(
                    "cannot record the kept entry {} in the overlay index: {error}",
                    name.to_string_lossy()
                ))
            })?;
        }
        self.invalidations.attributes.insert(child);
        self.kept.insert(child);
        overlay.test_point("checkout:kept");
        Ok(true)
    }

    /// Merges the current node `ino` (of `kind`) with the new tree's entry at
    /// the same path.
    fn merge_child(
        &mut self,
        ino: INodeNo,
        kind: FileType,
        path: &str,
        new: Option<&TreeEntryKind>,
    ) -> VfsResult<Outcome> {
        match (kind, new) {
            (FileType::Directory, Some(TreeEntryKind::Tree { tree_id })) => {
                let kept = self.merge_directory(ino, path, Some(tree_id))?;
                Ok(Outcome::Merged { kept })
            }
            (FileType::Directory, _) => {
                // Absent from the new tree, or replaced by a file there. A
                // directory that held no file stays as a local directory, and
                // so does one with kept changes inside.
                if self.clears(ino, path, new)? {
                    let clearing = std::mem::replace(&mut self.clearing, true);
                    let cleared = self.merge_directory(ino, path, None);
                    self.clearing = clearing;
                    cleared?;
                    return Ok(Outcome::Replace);
                }
                let empty = !self.holds_files(ino)?;
                let kept = self.merge_directory(ino, path, None)?;
                if kept || (empty && new.is_none()) {
                    Ok(Outcome::Kept { generation: 0 })
                } else {
                    Ok(Outcome::Replace)
                }
            }
            (FileType::RegularFile, new) => {
                let keep = self.keep_at(path);
                let apply = self.apply;
                let recording = self.recording;
                let upload = self.uploads.get(&ino).cloned();
                let overlay = self.overlay;
                let Some(mut file) = self.nodes.file(ino)? else {
                    return Ok(Outcome::Replace);
                };
                // A file the kernel may have written to since its snapshot
                // (a mapping outlives the handle) is changed again: it is not
                // what the snapshot committed, so it is kept.
                file.heal_unseen_writes(overlay);
                if let Some(generation) = file.generation()
                    && Some(generation) > keep
                    && !(self.clearing && generation == OVERLAY_GENERATION)
                {
                    return Ok(match new {
                        Some(TreeEntryKind::File { .. }) => Outcome::Merged { kept: true },
                        _ => Outcome::Kept { generation },
                    });
                }
                let first_pass = !apply && !self.recording;
                let Some(TreeEntryKind::File {
                    file_id,
                    executable,
                    size,
                }) = new
                else {
                    drop(file);
                    if first_pass {
                        self.nodes.will_replace(ino, path, new)?;
                    }
                    return Ok(Outcome::Replace);
                };
                let (same_content, same_path) = match file.state() {
                    JjFileState::Clean {
                        file_id: id,
                        origin_path,
                    } => (id == file_id, origin_path == path),
                    JjFileState::Dirty { .. } => (false, false),
                };
                let unchanged = same_content && same_path && file.executable() == *executable;
                if first_pass && !same_content {
                    drop(file);
                    self.nodes.will_replace(ino, path, new)?;
                    return Ok(Outcome::Merged { kept: false });
                }
                let mode_change = (!unchanged && recording)
                    .then(|| file.mode_change(file_id, path, *executable, upload.as_ref()))
                    .flatten();
                if !unchanged && apply {
                    // The executable bit shows in the mode the kernel caches.
                    let attr_changed = !same_content || file.executable() != *executable;
                    let mut as_uploaded = false;
                    if let Some((generation, uploaded)) = upload
                        && file.generation() == Some(generation)
                    {
                        as_uploaded = uploaded == *file_id;
                        file.note_upload(uploaded);
                    }
                    drop(file);
                    self.nodes
                        .retire(ino, file_id.clone(), path.to_owned(), *executable, *size)?;
                    if let Some(mut file) = self.nodes.file(ino)? {
                        file.persist_time(overlay.clean_times());
                        // One that keeps no mode takes the one on record for
                        // its new content.
                        file.adopt_mode(overlay.modes());
                    }
                    if as_uploaded {
                        self.invalidations.attributes.insert(ino);
                    } else if attr_changed {
                        self.invalidations.inodes.insert(ino);
                    }
                }
                if let Some(change) = mode_change {
                    self.mode_changes.push(change);
                }
                Ok(Outcome::Merged { kept: false })
            }
            (FileType::Symlink, new) => {
                let keep = self.keep_at(path);
                let Some(symlink) = self.nodes.symlink(ino)? else {
                    return Ok(Outcome::Replace);
                };
                if let Some(generation) = symlink.generation()
                    && Some(generation) > keep
                    && !(self.clearing && generation == OVERLAY_GENERATION)
                {
                    return Ok(Outcome::Kept { generation });
                }
                match (&*symlink, new) {
                    (
                        JjSymlinkState::Clean {
                            symlink_id,
                            origin_path,
                            ..
                        },
                        Some(TreeEntryKind::Symlink {
                            symlink_id: new_id, ..
                        }),
                    ) if symlink_id == new_id && origin_path == path => {
                        Ok(Outcome::Merged { kept: false })
                    }
                    _ => Ok(Outcome::Replace),
                }
            }
            _ => Ok(Outcome::Replace),
        }
    }

    /// Whether the directory `ino` at `path` goes with all that is in it, as
    /// the new tree has the file or symlink `new` there, or above it. An
    /// ignored directory goes whole, see [`MergeNodes::rebase`].
    fn clears(&mut self, ino: INodeNo, path: &str, new: Option<&TreeEntryKind>) -> VfsResult<bool> {
        if self.clearing {
            return Ok(true);
        }
        Ok(new.is_some()
            && !self.overlay.classifier().is_ignored_node(ino)
            && !self.holds_newer(ino, path)?)
    }

    /// Whether something below the directory `ino` at `path` has to stay: a
    /// change newer than the threshold, or an entry of `keep_paths`.
    fn holds_newer(&mut self, ino: INodeNo, path: &str) -> VfsResult<bool> {
        let Some(DirectoryNode::Read(_)) = self.nodes.directory(ino)? else {
            // Nobody read it, so nobody changed it.
            return Ok(false);
        };
        let changes = self.nodes.changes(ino)?;
        let changes = changes.map_or_else(BTreeMap::new, |table| table.changes().clone());
        for (name, child, kind) in self.nodes.children(ino)? {
            let child_path = join_path(path, &name.to_string_lossy());
            let change = changes.get(&name);
            if change.is_some_and(|change| self.keeps(change, Some(kind), &child_path))
                || self.keep_paths.contains(&child_path)
            {
                return Ok(true);
            }
            if !self.nodes.is_known(child) {
                // Never handed to vfs_core, so never changed.
                continue;
            }
            let generation = match kind {
                FileType::Directory => {
                    if self.holds_newer(child, &child_path)? {
                        return Ok(true);
                    }
                    None
                }
                FileType::RegularFile => {
                    let overlay = self.overlay;
                    self.nodes.file(child)?.and_then(|mut file| {
                        // As in `merge_child`.
                        file.heal_unseen_writes(overlay);
                        file.generation()
                    })
                }
                FileType::Symlink => {
                    let symlink = self.nodes.symlink(child)?;
                    symlink.and_then(|symlink| symlink.generation())
                }
                _ => None,
            };
            let generation = generation.filter(|generation| *generation != OVERLAY_GENERATION);
            if generation.is_some() && generation > self.keep_at(&child_path) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether nothing at or below the directory `ino` differs from its base:
    /// no changed name, no dirty file, no local symlink.
    fn is_clean(&mut self, ino: INodeNo) -> VfsResult<bool> {
        let changes = self.nodes.changes(ino)?;
        if changes.is_some_and(|table| !table.changes().is_empty()) {
            return Ok(false);
        }
        for (child, kind) in self.nodes.child_nodes(ino)? {
            let clean = match kind {
                // One never handed to vfs_core has never changed.
                FileType::Directory if !self.nodes.is_known(child) => true,
                FileType::Directory => match self.nodes.directory(child)? {
                    Some(_) => self.is_clean(child)?,
                    None => true,
                },
                _ => !self.nodes.is_dirty(child, kind)?,
            };
            if !clean {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Has every directory below the unchanged directory `ino` whose read
    /// failed read its tree again at the next call that needs it.
    fn forget_failures_below(&mut self, ino: INodeNo) -> VfsResult<()> {
        self.nodes.forget_failure(ino)?;
        for (child, kind) in self.nodes.child_nodes(ino)? {
            // One that vfs_core has not seen was never read.
            if kind == FileType::Directory && self.nodes.is_known(child) {
                self.forget_failures_below(child)?;
            }
        }
        Ok(())
    }

    /// Whether the directory `ino` holds a file or symlink at any depth.
    fn holds_files(&mut self, ino: INodeNo) -> VfsResult<bool> {
        let DirectoryNode::Read(_) = self.directory(ino)? else {
            // An unread tree: jj trees are never empty.
            return Ok(true);
        };
        if self.nodes.misses_entries(ino)? {
            // Tree entries that are there but could not be read yet.
            return Ok(true);
        }
        for (_, child, kind) in self.nodes.children(ino)? {
            match kind {
                FileType::Directory => {
                    if !self.nodes.is_known(child) || self.holds_files(child)? {
                        return Ok(true);
                    }
                }
                _ => return Ok(true),
            }
        }
        Ok(false)
    }

    /// Replaces the entry `name` of `parent` (naming `old`, if any) with the
    /// new tree's entry `new`, if any.
    fn replace(
        &mut self,
        parent: INodeNo,
        name: &OsString,
        old: Option<INodeNo>,
        path: &str,
        new: Option<&TreeEntryKind>,
    ) -> VfsResult<()> {
        if let Some(old) = old {
            self.nodes.remove_entry(parent, name, old)?;
            self.discard_subtree(old)?;
        }
        if let Some(new) = new {
            // A new node: whatever time was shown at this path for other
            // content must not come back for this one.
            match new {
                TreeEntryKind::Tree { .. } => self.overlay.clean_times().forget_tree(path),
                _ => self.overlay.clean_times().forget(path),
            }
            self.nodes.insert_entry(parent, name, path, new)?;
        }
        if new.is_none() {
            // Nothing takes the path (a new entry's is forgotten above): a
            // time recorded for the old entry, or below it, must not come
            // back once something else shows a time there.
            self.overlay.clean_times().forget_tree(path);
        }
        self.invalidations.entries.push((parent, name.clone()));
        Ok(())
    }

    /// Drops the staging files of a node the workspace no longer reaches,
    /// and of everything below it. Open files keep theirs until closed.
    fn discard_subtree(&mut self, ino: INodeNo) -> VfsResult<()> {
        if let Some(mut file) = self.nodes.file(ino)? {
            // The checkout removes it, not the user: a lent data file is
            // set aside by the orphan cleanup, not deleted.
            file.set_removed_by_checkout();
            self.overlay.add_orphan(ino);
            return Ok(());
        }
        if self.nodes.symlink(ino)?.is_some() {
            return Ok(());
        }
        for (_, child, _) in self.nodes.children(ino)? {
            if !self.nodes.is_known(child) {
                continue;
            }
            if !self.nodes.is_open(child)?
                && let Some(mut file) = self.nodes.file(child)?
            {
                file.discard_staging();
            } else {
                self.discard_subtree(child)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Unfinished;
    use crate::cas::TreeId;
    use crate::control::DirtySignal;
    use crate::control::instance_id;
    use crate::overlay::Overlay;

    /// A checkout that ends unfinished changes the instance id only if it
    /// got to its apply pass, which may have retired some entries.
    #[test]
    fn only_a_checkout_that_failed_while_applying_changes_the_instance_id() {
        let dir = tempfile::tempdir().unwrap();
        let (signal, _receiver) = DirtySignal::new();
        let overlay = Overlay::new(dir.path(), TreeId::new(b"root".to_vec()), signal).unwrap();
        let before = instance_id();
        drop(Unfinished {
            overlay: &overlay,
            applying: false,
        });
        assert_eq!(instance_id(), before, "failed while reading");
        drop(Unfinished {
            overlay: &overlay,
            applying: true,
        });
        assert_ne!(instance_id(), before, "failed while applying");
    }
}
