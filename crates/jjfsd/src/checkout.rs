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
use std::sync::Arc;

use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::inode::Inode;
use core_vfs_reimpl::inode::InodeKind;
use core_vfs_reimpl::inode_store::InodeAllocator;
use core_vfs_reimpl::locking::LockedInodes;
use core_vfs_reimpl::locking::lock_all;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::vfs_core::VfsCore;

use crate::backends::jj_directory::EntryChange;
use crate::backends::jj_directory::JjDirectory;
use crate::backends::jj_directory::JjHydrator;
use crate::backends::jj_directory::JjNotHydrated;
use crate::backends::jj_file::JjFile;
use crate::backends::jj_file::JjFileState;
use crate::backends::jj_symlink::JjSymlink;
use crate::backends::jj_symlink::JjSymlinkState;
use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::classify::OVERLAY_GENERATION;
use crate::control::ControlFailure;
use crate::control::ControlHandler;
use crate::control::SnapshotOutcome;
use crate::marker::MARKER_NAME;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;
use crate::read_only::WriteGate;
use crate::snapshot::ChangesLeft;
use crate::snapshot::count_and_record_changes;
use crate::snapshot::has_changes;
use crate::snapshot::jj_directory;
use crate::snapshot::join_path;
use crate::snapshot::register_child;

/// jjfsd's [`ControlHandler`]: snapshots and checkouts of one mount.
pub struct JjControlHandler {
    fs: Arc<VfsCore>,
    overlay: Arc<Overlay>,
    cas: Arc<dyn CasClient>,
    workspace: WorkspaceRef,
    gate: Arc<WriteGate>,
}

impl JjControlHandler {
    /// The handler for the mount `fs`, whose dirty state is `overlay`;
    /// uploads go through `cas`.
    pub fn new(
        fs: Arc<VfsCore>,
        overlay: Arc<Overlay>,
        cas: Arc<dyn CasClient>,
        workspace: WorkspaceRef,
    ) -> Self {
        Self {
            fs,
            overlay,
            cas,
            workspace,
            gate: WriteGate::new(),
        }
    }

    /// The switch behind [`ControlHandler::set_read_only`]. It takes effect
    /// only on a filesystem wrapped in a
    /// [`GatedFilesystem`](crate::read_only::GatedFilesystem) built with it.
    pub fn write_gate(&self) -> Arc<WriteGate> {
        self.gate.clone()
    }
}

impl JjControlHandler {
    /// How many changed entries no snapshot has retired yet: what a snapshot
    /// now would report. None marks the overlay known clean, like
    /// [`ControlHandler::has_dirty_entries`]; any are written to the
    /// overlay's manifest, for a stop that leaves them behind.
    pub fn changed_entry_count(&self) -> VfsResult<usize> {
        Ok(self.changes_left()?.count)
    }

    /// [`Self::changed_entry_count`], with what becomes of the changes at a
    /// stop. It neither asks jj-daemon for anything nor looks whether a
    /// checkout made a change of an ignored entry: that is a snapshot's work
    /// ([`Overlay::nothing_to_snapshot`] tells whether it is still due).
    pub fn changes_left(&self) -> VfsResult<ChangesLeft> {
        if self.overlay.is_known_clean() {
            return Ok(ChangesLeft::default());
        }
        let owner = self.fs.store().owner();
        let context = self.fs.create_context(owner);
        let mut locked = lock_all(self.fs.store())?;
        let generation = self.overlay.current_generation();
        let left = count_and_record_changes(&mut locked, &context, owner, &self.overlay)?;
        if left.count == 0 {
            self.overlay.mark_clean(generation);
        }
        Ok(left)
    }
}

impl ControlHandler for JjControlHandler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        let outcome =
            crate::snapshot::snapshot(&self.fs, &self.overlay, &*self.cas, &self.workspace);
        // After the store lock: names the snapshot split off their hard
        // links moved to inodes of their own, which the kernel must look up
        // again.
        self.overlay.take_invalidations().send(&self.fs);
        outcome
    }

    fn checkout(
        &self,
        root_tree_id: &TreeId,
        keep_entries_after_gen: Option<u64>,
    ) -> Result<(), ControlFailure> {
        checkout(
            &self.fs,
            &self.overlay,
            &*self.cas,
            &self.workspace,
            root_tree_id,
            keep_entries_after_gen,
        )
    }

    fn checkout_keeping(
        &self,
        root_tree_id: &TreeId,
        keep_entries_after_gen: Option<u64>,
        keep_paths: &[String],
    ) -> Result<(), ControlFailure> {
        checkout_keeping(
            &self.fs,
            &self.overlay,
            &*self.cas,
            &self.workspace,
            root_tree_id,
            keep_entries_after_gen,
            keep_paths,
        )
    }

    fn keeps_paths(&self) -> bool {
        true
    }

    fn current_root(&self) -> TreeId {
        self.overlay.root_tree_id()
    }

    fn unsaved_changes(&self) -> Option<usize> {
        self.changed_entry_count().ok()
    }

    fn set_read_only(&self, read_only: bool) {
        self.gate.set_read_only(read_only);
    }

    fn apply_settings(&self, settings: &crate::settings::Settings) -> Result<(), ControlFailure> {
        self.overlay.apply_settings(settings);
        Ok(())
    }

    fn has_dirty_entries(&self) -> bool {
        if self.overlay.is_known_clean() {
            return false;
        }
        let owner = self.fs.store().owner();
        let context = self.fs.create_context(owner);
        let dirty = lock_all(self.fs.store()).and_then(|mut locked| {
            let generation = self.overlay.current_generation();
            let dirty = has_changes(&mut locked, &context, owner)?;
            if !dirty {
                self.overlay.mark_clean(generation);
            }
            Ok(dirty)
        });
        self.overlay.take_invalidations().send(&self.fs);
        dirty.unwrap_or_else(|error| {
            tracing::error!("cannot tell whether the workspace is dirty: {error}");
            // Re-announcing too often is harmless; missing a change is not.
            true
        })
    }
}

fn internal(error: VfsError) -> ControlFailure {
    ControlFailure::Internal(error.to_string())
}

/// Swaps the workspace served by `fs` to `root_tree_id` (see the module
/// documentation).
pub fn checkout(
    fs: &VfsCore,
    overlay: &Overlay,
    cas: &dyn CasClient,
    workspace: &WorkspaceRef,
    root_tree_id: &TreeId,
    keep_entries_after_gen: Option<u64>,
) -> Result<(), ControlFailure> {
    checkout_keeping(
        fs,
        overlay,
        cas,
        workspace,
        root_tree_id,
        keep_entries_after_gen,
        &[],
    )
}

/// [`checkout`] that also keeps `keep_paths` (see the module documentation).
pub fn checkout_keeping(
    fs: &VfsCore,
    overlay: &Overlay,
    cas: &dyn CasClient,
    workspace: &WorkspaceRef,
    root_tree_id: &TreeId,
    keep_entries_after_gen: Option<u64>,
    keep_paths: &[String],
) -> Result<(), ControlFailure> {
    let owner = fs.store().owner();
    let context = fs.create_context(owner);
    let keep_paths: HashSet<String> = keep_paths
        .iter()
        .filter(|path| {
            !path.is_empty()
                && path
                    .split('/')
                    .all(|part| !part.is_empty() && part != "." && part != "..")
        })
        .cloned()
        .collect();
    overlay.start_checkout(root_tree_id);
    // Every way out but success, a panic included, ends the phase.
    let mut unfinished = Unfinished {
        overlay,
        applying: false,
    };
    let invalidations = {
        let mut locked = lock_all(fs.store()).map_err(internal)?;
        let keep = match keep_entries_after_gen {
            Some(keep) => keep,
            None => {
                if has_changes(&mut locked, &context, owner).map_err(internal)? {
                    return Err(ControlFailure::Dirty(
                        "the workspace has changes that no snapshot has seen".to_owned(),
                    ));
                }
                overlay.current_generation()
            }
        };
        for path in &keep_paths {
            hydrate_path(&mut locked, &context, &owner, path).map_err(internal)?;
        }
        let mut merge = Merge {
            locked: &mut locked,
            context: &context,
            owner,
            cas,
            workspace,
            overlay,
            keep,
            keep_paths: &keep_paths,
            prepared: HashMap::new(),
            apply: false,
            recording: false,
            kept: HashSet::new(),
            kept_at: HashSet::new(),
            trees: HashMap::new(),
            uploads: HashMap::new(),
            invalidations: Invalidations::default(),
        };
        // First read every tree the merge needs, then change things.
        merge.merge_root(root_tree_id).map_err(internal)?;
        // A shutdown that no longer waits for this answer: retiring now
        // would delete staging files that no published operation holds.
        if !overlay.begin_checkout() {
            return Err(ControlFailure::Internal(
                "jjfsd is shutting down and no longer applies checkouts".to_owned(),
            ));
        }
        // Taken only once the reads succeeded, so a failed checkout keeps
        // them for the next one.
        merge.uploads = overlay.take_uploads();
        // From here on a failure may leave some entries retired.
        unfinished.applying = true;
        // Kept entries first, with their index records: a record that cannot
        // be written fails here, before any directory has taken the new
        // tree's entries, so the directories that still hold the tracked
        // files still know them (a later deletion is then reported).
        merge.recording = true;
        let recorded = merge.merge_root(root_tree_id);
        merge.recording = false;
        merge.apply = true;
        overlay.clean_times().begin_batch();
        let applied = recorded
            .and_then(|()| merge.merge_root(root_tree_id))
            .and_then(|()| {
                // A line a failed attempt left queued (the entry is an overlay
                // entry already, so the retry keeps nothing again) is written
                // before this one answers.
                if !keep_paths.is_empty() && overlay.classifier().index_unwritten() {
                    overlay.classifier().repair_index()?;
                }
                Ok(())
            });
        overlay.clean_times().sync();
        if applied.is_ok() {
            // Only a checkout that went through gave its nodes their paths.
            overlay.clean_times().placed_again(&merge.kept_at);
        }
        let invalidations = std::mem::take(&mut merge.invalidations);
        // Releases the borrow of `locked`, and deletes unused kept copies.
        drop(merge);
        if let Err(error) = applied {
            // What changed before the failure must reach the kernel too.
            drop(locked);
            invalidations.send(fs);
            return Err(internal(error));
        }
        overlay.set_root_tree_id(root_tree_id.clone());
        overlay.classifier().checkout_applied(keep);
        overlay.end_checkout(keep);
        std::mem::forget(unfinished);
        // Names the merge took out behind the store's back (a link's name
        // that the tree tracks now) go from the store too, so `nlink` counts
        // what is left.
        overlay.settle_detached(&mut locked);
        overlay.clean_orphans(&mut locked);
        invalidations
    };
    // What the snapshot's work before the merge queued in the overlay (names
    // split off hard links), and the settling of detached names, goes too.
    let mut invalidations = invalidations;
    invalidations.merge(overlay.take_invalidations());
    invalidations.send(fs);
    Ok(())
}

/// Loads every directory on `path`, and its last entry, into the store, so
/// that the merge sees the entry to keep even where nobody looked: the
/// directory may never have been listed. A missing entry is fine (nothing to
/// keep). Reads trees under the lock, as a hydration does, and reads again one
/// whose earlier read failed: the cached failure would refuse every untrack
/// below it. A tree that still cannot be read fails the checkout, since the
/// file to keep would otherwise be dropped unseen.
fn hydrate_path(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: &UserContext,
    path: &str,
) -> VfsResult<()> {
    let mut parent = INodeNo::ROOT;
    let parts: Vec<&str> = path.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        let name = OsString::from(part);
        let InodeKind::Directory { backend } = &mut locked.get_mut(parent)?.kind else {
            return Ok(());
        };
        if let Some(directory) = backend
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<JjDirectory>())
        {
            directory.forget_failure();
        }
        let looked_up = match backend.lookup(context, &name) {
            Ok(looked_up) => looked_up,
            Err(error) if error.errno() == libc::ENOENT => return Ok(()),
            Err(error) => return Err(error),
        };
        let ino = looked_up.ino;
        if locked.get(ino).is_err()
            && let Some(child) = looked_up.new_child
        {
            locked.insert(Inode::new(ino, Some(parent), owner, child.into()))?;
        }
        if index + 1 < parts.len() {
            parent = ino;
        }
    }
    Ok(())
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
struct Unfinished<'a> {
    overlay: &'a Overlay,
    applying: bool,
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

/// Sends one invalidation, again a few times while the kernel answers
/// `EBUSY`. `ENOENT` (the kernel never looked the node up, or forgot it) is
/// expected; any other failure is a warning, since the kernel may then serve
/// stale data for the whole attribute timeout.
fn notify(what: &dyn Fn() -> String, mut send: impl FnMut() -> VfsResult<()>) {
    const ATTEMPTS: u32 = 5;
    for attempt in 1..=ATTEMPTS {
        match send() {
            Ok(()) => return,
            Err(error) if error.errno() == libc::EBUSY && attempt < ATTEMPTS => {
                std::thread::sleep(std::time::Duration::from_millis(u64::from(attempt)));
            }
            Err(error) if error.errno() == libc::ENOENT => {
                tracing::debug!("{}: {error}", what());
                return;
            }
            Err(error) => {
                tracing::warn!("{}: {error}", what());
                return;
            }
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

    pub(crate) fn send(self, fs: &VfsCore) {
        let Some(notifier) = fs.notifier() else {
            return;
        };
        for (parent, name) in self.entries {
            notify(
                &|| format!("inval_entry {parent} {}", name.to_string_lossy()),
                || notifier.inval_entry(parent, &name),
            );
        }
        for ino in &self.inodes {
            notify(&|| format!("inval_inode {ino}"), || {
                notifier.inval_inode(*ino, 0, -1)
            });
        }
        // A negative offset makes the kernel drop the attributes and keep
        // the pages (`fuse_reverse_inval_inode`).
        for ino in self.attributes.difference(&self.inodes) {
            notify(&|| format!("inval_inode {ino} (attributes)"), || {
                notifier.inval_inode(*ino, -1, 0)
            });
        }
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

fn directory_attr(context: &FsContext<'_>) -> BackendAttr {
    let now = context.clock.now();
    BackendAttr {
        atime: now,
        mtime: now,
        ctime: now,
        perm: 0o755,
        kind: FileType::Directory,
        ..BackendAttr::default_for_file()
    }
}

fn kind_of(entry: &TreeEntryKind) -> FileType {
    match entry {
        TreeEntryKind::File { .. } => FileType::RegularFile,
        TreeEntryKind::Symlink { .. } => FileType::Symlink,
        TreeEntryKind::Tree { .. } => FileType::Directory,
    }
}

struct Merge<'l, 'a, 'c> {
    locked: &'l mut LockedInodes<'a>,
    context: &'c FsContext<'c>,
    owner: UserContext,
    cas: &'c dyn CasClient,
    workspace: &'c WorkspaceRef,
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
    /// Tree paths where the apply pass kept a change or an entry and did not
    /// look further: while there is any, the clean-time store keeps all its
    /// moved-away paths (see `CleanTimes::placed_again`).
    kept_at: HashSet<String>,
    trees: HashMap<TreeId, BTreeMap<String, TreeEntryKind>>,
    /// What the last snapshot uploaded (see `Overlay::note_upload`).
    uploads: HashMap<INodeNo, (u64, FileId)>,
    invalidations: Invalidations,
}

impl Drop for Merge<'_, '_, '_> {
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

impl Merge<'_, '_, '_> {
    fn merge_root(&mut self, root_tree_id: &TreeId) -> VfsResult<()> {
        self.merge_directory(INodeNo::ROOT, "", Some(root_tree_id))
            .map(|_| ())
    }

    /// Every entry of `tree_id`, read once per checkout.
    fn tree(&mut self, path: &str, tree_id: &TreeId) -> VfsResult<BTreeMap<String, TreeEntryKind>> {
        if let Some(entries) = self.trees.get(tree_id) {
            return Ok(entries.clone());
        }
        if self.apply {
            return Err(VfsError::internal("tree not read in the first pass"));
        }
        let mut entries = BTreeMap::new();
        let mut page_token = String::new();
        loop {
            let page = self.context.block_on(self.cas.read_tree(
                self.workspace,
                path,
                tree_id,
                &page_token,
                0,
            ))?;
            entries.extend(
                page.entries
                    .into_iter()
                    .map(|entry| (entry.name, entry.kind)),
            );
            match page.next_page_token {
                // A server that hands back the token it was given would make
                // this loop forever.
                Some(token) if !token.is_empty() && token == page_token => {
                    return Err(VfsError::eio(format!(
                        "ReadTree of {} repeated page token {token:?}",
                        path
                    )));
                }
                Some(token) if !token.is_empty() => page_token = token,
                _ => break,
            }
        }
        self.trees.insert(tree_id.clone(), entries.clone());
        Ok(entries)
    }

    fn directory(&mut self, ino: INodeNo) -> VfsResult<&mut JjDirectory> {
        jj_directory(self.locked, ino)?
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
        let context = self.context;
        let apply = self.apply;
        let overlay = self.overlay;
        let directory = self.directory(ino)?;
        // Unread, or its read failed: unchanged either way, it simply becomes
        // the new tree. A failed one is reset even to the same tree, so it is
        // read again; its cached failure must not stop the checkout halfway.
        let failed = directory.read_failed();
        let unread = directory.not_hydrated().cloned();
        if failed || unread.is_some() {
            if let Some(tree_id) = new_tree
                && (failed
                    || unread.as_ref().is_some_and(|state| {
                        state.tree_id != *tree_id || state.origin_path != path
                    }))
                && apply
            {
                let mut attr = directory.unread_attr();
                // An unread directory's listing is not known: a new tree may
                // have changed it, so its mtime moves forward, and the new
                // time is what a restart must show again.
                let moved = directory.base().is_none_or(|base| {
                    Some(&base.tree_id) != Some(tree_id) || base.origin_path != path
                });
                if moved {
                    let now = context.clock.now();
                    attr.mtime = now;
                    attr.ctime = now;
                    overlay.clean_times().put_directory(path, tree_id, now);
                }
                directory.reset_to_tree(
                    JjNotHydrated {
                        origin_path: path.to_owned(),
                        tree_id: tree_id.clone(),
                    },
                    attr,
                );
                self.invalidations.inodes.insert(ino);
            }
            return Ok(false);
        }
        // An unchanged directory already showing the new tree needs no
        // ReadTree: after a `grep -r` most hydrated directories are like this.
        let same_base = directory
            .base()
            .is_some_and(|base| Some(&base.tree_id) == new_tree && base.origin_path == path);
        if same_base && self.is_clean(ino)? {
            if apply {
                self.forget_failures_below(ino)?;
            }
            return Ok(false);
        }
        let directory = self.directory(ino)?;
        let changes = directory.changes().clone();
        let current: BTreeMap<OsString, (INodeNo, FileType)> = directory
            .hydrated()
            .map(|hydrated| hydrated.entries())
            .unwrap_or_default()
            .into_iter()
            .map(|(name, ino, kind)| (name, (ino, kind)))
            .collect();
        let new_entries = match new_tree {
            Some(tree_id) => self.tree(path, tree_id)?,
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
                && change.generation > self.keep
            {
                new_changes.insert(
                    name.clone(),
                    EntryChange {
                        generation: change.generation,
                        base_kind,
                    },
                );
                kept_inside |= cur.is_some();
                self.kept_at.insert(child_path);
                continue;
            }
            let outcome = match cur {
                None => Outcome::Replace,
                Some((child, kind)) => {
                    register_child(self.locked, context, &self.owner, ino, &name, child)?;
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
            let base_kinds = new_entries
                .iter()
                .map(|(name, kind)| (OsString::from(name), kind_of(kind)))
                .collect();
            let taken = self.directory(ino)?.rebase(base, base_kinds, new_changes);
            // The kernel knows each such name as the overlay entry's inode,
            // which keeps its other names (fewer links now), or is gone.
            listing_changed |= !taken.is_empty();
            for (name, taken_ino) in taken {
                self.invalidations.entries.push((ino, name));
                self.invalidations.attributes.insert(taken_ino);
            }
            self.directory(ino)?
                .settle_times(context, overlay, path, new_tree, listing_changed);
            if listing_changed {
                self.invalidations.inodes.insert(ino);
            }
        }
        Ok(kept_inside)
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
        register_child(self.locked, self.context, &self.owner, parent, name, child)?;
        let (context, overlay) = (self.context, self.overlay);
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
                let Some(file) = self.file(child)? else {
                    return Ok(false);
                };
                if file.generation() == Some(OVERLAY_GENERATION) {
                    return Ok(false);
                }
                let dest = overlay.new_ignored_path();
                file.copy_for_overlay(context, &dest)?;
                Prepared::File(dest)
            } else {
                let Some(symlink) = self.symlink(child)? else {
                    return Ok(false);
                };
                if symlink.generation() == Some(OVERLAY_GENERATION) {
                    return Ok(false);
                }
                Prepared::Symlink(symlink.load_target(context)?)
            };
            self.prepared.insert(child, prepared);
            return Ok(true);
        }
        // Before the entry stops counting as the tree's: see the method.
        self.directory(parent)?.capture_base_kinds(classifier);
        let Some(prepared) = self.prepared.remove(&child) else {
            // Not prepared: the first pass declined it.
            return Ok(false);
        };
        let entry = match prepared {
            Prepared::File(dest) => {
                let Some(file) = self.file(child)? else {
                    return Err(VfsError::internal("a kept file is gone"));
                };
                let executable = file.executable();
                let data = dest
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let perm = file.become_overlay(context, overlay, dest, child);
                file.own_bytes_by(overlay.classifier_handle());
                Persist {
                    kind: PersistKind::File { executable },
                    data,
                    perm: Some(perm),
                }
            }
            Prepared::Symlink(target) => {
                let Some(symlink) = self.symlink(child)? else {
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
                let empty = !self.holds_files(ino)?;
                let kept = self.merge_directory(ino, path, None)?;
                if kept || (empty && new.is_none()) {
                    Ok(Outcome::Kept { generation: 0 })
                } else {
                    Ok(Outcome::Replace)
                }
            }
            (FileType::RegularFile, new) => {
                let keep = self.keep;
                let apply = self.apply;
                let upload = self.uploads.get(&ino).cloned();
                let overlay = self.overlay;
                let Some(file) = self.file(ino)? else {
                    return Ok(Outcome::Replace);
                };
                // A file the kernel may have written to since its snapshot
                // (a mapping outlives the handle) is changed again: it is not
                // what the snapshot committed, so it is kept.
                file.heal_unseen_writes(overlay);
                if let Some(generation) = file.generation()
                    && generation > keep
                {
                    return Ok(match new {
                        Some(TreeEntryKind::File { .. }) => Outcome::Merged { kept: true },
                        _ => Outcome::Kept { generation },
                    });
                }
                let Some(TreeEntryKind::File {
                    file_id,
                    executable,
                    size,
                }) = new
                else {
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
                    file.retire(file_id.clone(), path.to_owned(), *executable, *size);
                    file.persist_time(overlay.clean_times());
                    if as_uploaded {
                        self.invalidations.attributes.insert(ino);
                    } else if attr_changed {
                        self.invalidations.inodes.insert(ino);
                    }
                }
                Ok(Outcome::Merged { kept: false })
            }
            (FileType::Symlink, new) => {
                let keep = self.keep;
                let Some(symlink) = self.symlink(ino)? else {
                    return Ok(Outcome::Replace);
                };
                if let Some(generation) = symlink.generation()
                    && generation > keep
                {
                    return Ok(Outcome::Kept { generation });
                }
                match (symlink.state(), new) {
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

    /// Whether nothing at or below the directory `ino` differs from its base:
    /// no changed name, no dirty file, no local symlink.
    fn is_clean(&mut self, ino: INodeNo) -> VfsResult<bool> {
        let directory = self.directory(ino)?;
        if !directory.changes().is_empty() {
            return Ok(false);
        }
        let Some(hydrated) = directory.hydrated() else {
            return Ok(true);
        };
        for (_, child, kind) in hydrated.entries() {
            if self.locked.get(child).is_err() {
                // Never handed to vfs_core, so never changed.
                continue;
            }
            let clean = match kind {
                FileType::Directory => match jj_directory(self.locked, child)? {
                    Some(_) => self.is_clean(child)?,
                    None => true,
                },
                FileType::RegularFile => !self.file(child)?.is_some_and(|file| file.is_dirty()),
                FileType::Symlink => !self
                    .symlink(child)?
                    .is_some_and(|symlink| symlink.is_dirty()),
                _ => true,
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
        let Some(directory) = jj_directory(self.locked, ino)? else {
            return Ok(());
        };
        directory.forget_failure();
        let Some(hydrated) = directory.hydrated() else {
            return Ok(());
        };
        for (_, child, kind) in hydrated.entries() {
            // One that vfs_core has not seen was never read.
            if kind == FileType::Directory && self.locked.get(child).is_ok() {
                self.forget_failures_below(child)?;
            }
        }
        Ok(())
    }

    /// Whether the directory `ino` holds a file or symlink at any depth.
    fn holds_files(&mut self, ino: INodeNo) -> VfsResult<bool> {
        let directory = self.directory(ino)?;
        let Some(hydrated) = directory.hydrated() else {
            // An unread tree: jj trees are never empty.
            return Ok(true);
        };
        if directory.misses_entries() {
            // Tree entries that are there but could not be read yet.
            return Ok(true);
        }
        for (_, child, kind) in hydrated.entries() {
            match kind {
                FileType::Directory => {
                    if self.locked.get(child).is_err() || self.holds_files(child)? {
                        return Ok(true);
                    }
                }
                _ => return Ok(true),
            }
        }
        Ok(false)
    }

    fn file(&mut self, ino: INodeNo) -> VfsResult<Option<&mut JjFile>> {
        Ok(match &mut self.locked.get_mut(ino)?.kind {
            InodeKind::File { backend, .. } => backend
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<JjFile>()),
            _ => None,
        })
    }

    fn symlink(&mut self, ino: INodeNo) -> VfsResult<Option<&mut JjSymlink>> {
        Ok(match &mut self.locked.get_mut(ino)?.kind {
            InodeKind::Symlink { backend } => backend
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<JjSymlink>()),
            _ => None,
        })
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
        let context = self.context;
        if let Some(old) = old {
            let directory = self
                .directory(parent)?
                .hydrated_mut()
                .ok_or_else(|| VfsError::internal("merging an unread directory"))?;
            core_vfs_reimpl::backends::DirectoryBackend::remove_child(directory, context, name)?;
            self.locked
                .get_mut(old)?
                .add_remove_parent(None, Some(parent))?;
            self.discard_subtree(old)?;
        }
        if let Some(new) = new {
            let ino = context
                .extensions
                .require::<InodeAllocator>()?
                .next_for_workspace(None);
            let child = self.node(path, new);
            self.directory(parent)?
                .hydrated_mut()
                .ok_or_else(|| VfsError::internal("merging an unread directory"))?
                .insert_new_child(name.clone(), ino, kind_of(new), child)?;
        }
        if new.is_none() {
            // Nothing takes the path (`node` forgets it for a new entry): a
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
        let inode = self.locked.get_mut(ino)?;
        match &mut inode.kind {
            InodeKind::File { backend, .. } => {
                // The checkout removes it, not the user: a lent data file is
                // set aside by the orphan cleanup, not deleted.
                if let Some(file) = backend
                    .as_any_mut()
                    .and_then(|any| any.downcast_mut::<JjFile>())
                {
                    file.set_removed_by_checkout();
                }
                self.overlay.add_orphan(ino);
            }
            InodeKind::Directory { backend } => {
                let children: Vec<INodeNo> = backend
                    .as_any()
                    .and_then(|any| any.downcast_ref::<JjDirectory>())
                    .and_then(|directory| directory.hydrated())
                    .map(|hydrated| {
                        hydrated
                            .entries()
                            .into_iter()
                            .map(|(_, ino, _)| ino)
                            .collect()
                    })
                    .unwrap_or_default();
                for child in children {
                    if self.locked.get(child).is_ok() {
                        if let InodeKind::File {
                            backend,
                            open_count: 0,
                            ..
                        } = &mut self.locked.get_mut(child)?.kind
                            && let Some(file) = backend
                                .as_any_mut()
                                .and_then(|any| any.downcast_mut::<JjFile>())
                        {
                            file.discard_staging();
                        } else {
                            self.discard_subtree(child)?;
                        }
                    }
                }
            }
            InodeKind::Symlink { .. } => {}
        }
        Ok(())
    }

    /// The backend of a new tree entry at `path`.
    fn node(&self, path: &str, entry: &TreeEntryKind) -> NewChild {
        match entry.clone() {
            TreeEntryKind::File {
                file_id,
                executable,
                size,
            } => {
                // A new node: whatever time was shown at this path for other
                // content must not come back for this one.
                self.overlay.clean_times().forget(path);
                NewChild::File(Box::new(JjFile::clean(
                    file_id,
                    path.to_owned(),
                    executable,
                    size,
                )))
            }
            TreeEntryKind::Symlink { symlink_id, target } => {
                // As for a file: no older time may come back for a new node.
                self.overlay.clean_times().forget(path);
                NewChild::Symlink(Box::new(JjSymlink::clean(
                    symlink_id,
                    path.to_owned(),
                    target,
                )))
            }
            TreeEntryKind::Tree { tree_id } => {
                self.overlay.clean_times().forget_tree(path);
                NewChild::Directory(Box::new(JjDirectory::new(
                    JjNotHydrated {
                        origin_path: path.to_owned(),
                        tree_id,
                    },
                    directory_attr(self.context),
                    JjHydrator,
                )))
            }
        }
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
