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

//! [`JjDirectory`]: a workspace directory that records its own entry
//! changes. Owner: package A6.
//!
//! * It wraps either a `HydratingDirectoryBackend` over the tree it was read
//!   from, or, for a directory created locally, a bare `VirtualDirectory`, and
//!   forwards every call. The snapshot walk and checkout downcast to this one
//!   type.
//! * Core's backend methods never learn their own inode number, so the "removed
//!   names" of a directory cannot live in a side table keyed by inode. They
//!   live here: per changed name, the generation of its last change and what
//!   the base tree had under it ([`EntryChange`]). A name without a change
//!   still names its base entry (whose node may itself be dirty).
//! * The base is the tree the directory was read from or last checked out to
//!   ([`JjDirectory::base`]); a local directory has none. The kinds of the base
//!   entries are read from the hydrated directory before its first change.
//! * Every successful `mknod`, `mkdir`, `symlink`, `add_child` and
//!   `remove_child` records one change and takes one generation; vfs_core's
//!   rollbacks are recorded too, which can only add an entry whose content
//!   equals the base. A removed inode is queued as an overlay orphan.
//! * Classification: before a create (or a rename into this directory) the
//!   directory asks the overlay's classifier whether the new entry is ignored
//!   (see `classify`). An ignored entry is not recorded here at all: no change
//!   and no generation. A path the working-copy commit's tree tracks is never
//!   ignored; that is decided by path, not by this directory's base, so an
//!   overlay entry can stand at a name the base has (in a renamed tracked
//!   directory), and a new file where the tree has a directory is untracked, as
//!   stock jj tracks files only. To know its own place the directory keeps its
//!   inode number, which its parent gives it when it hands the directory to
//!   vfs_core (or creates it), and it reports to the classifier where its
//!   `.gitignore` is. A dirty entry renamed to an ignored path stays dirty
//!   until the next snapshot, which moves it into the overlay if nothing tracks
//!   it (see `snapshot`).
//! * Hard links (`link_child`): only an overlay file or symlink, to a name the
//!   classifier ignores here; anything else is `EPERM`. A name of a linked file
//!   moves by rename only to another ignored name (not `.gitignore`), and a
//!   directory holding linked names only where each stays ignored (by the rules
//!   above the destination, the rule files that move with the directory and the
//!   tree; `check_move_in`): anything else fails with `EXDEV` before vfs_core
//!   removes anything. So a rename never puts a hard link on a tracked or
//!   visible path; only a rule change can show one, and the next snapshot
//!   splits it off. A rollback is never refused, whatever the rules say by
//!   then.
//! * Names must be UTF-8 (the protocol's paths are), else `EINVAL`. `.jj` at
//!   the root is the marker's: no change may name it (`EPERM`).
//! * A failed read of the tree is cached by core's hydrating backend, unless it
//!   is transient (`Unavailable` or `DeadlineExceeded`: jj-daemon down,
//!   restarting or slow; see `cas_grpc` for how gRPC codes map). Then a call at
//!   least [`RETRY_PAUSE`] after the failed one returned (on a monotonic clock)
//!   starts over from the unread tree, so the mount recovers when jj-daemon is
//!   back; calls in between get the cached failure without waiting on jj-daemon
//!   again. Nothing can have changed in between: every change hydrates first.
//!   Chosen by us; core_vfs_reimpl's README caches the failures of a broken
//!   hydrator, and an unreachable daemon is not one. Checkout treats a
//!   directory whose read failed like an unread one
//!   ([`JjDirectory::read_failed`]) and has it read again, also after an error
//!   that is not transient (`forget_failure`), and `getattr` answers for it as
//!   for an unread directory, since a stat needs no tree. So a directory whose
//!   tree was lost and is back stays failed until the next checkout, also one
//!   to the same tree, or a restart of jjfsd. jj-daemon sends a checkout for a
//!   jj command that finds a change in the mount to snapshot (say, `jj status`
//!   after a file was written) or that moves `@` to a commit with another tree,
//!   and none if neither is so (`jj new` in an unchanged mount).
//! * A tree entry that displaced an overlay entry at a checkout is read again
//!   by the next call (`fill_missing`). While that read fails, the name still
//!   exists: a call that names it, and a listing, fail with the store's error
//!   (`EIO`), never as if it were absent, and tries the read again, whatever
//!   the error was. Every other name goes on working: a call about one tries
//!   again only `FAILURE_HOLD` after the last failure, since the read is of the
//!   whole tree and may take a deadline. While a `.gitignore` is missing, every
//!   call tries: its rules are about the other names.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::LookupResult;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::backends::OpendirResult;
use core_vfs_reimpl::backends::ReaddirCallback;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsErrorKind;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::hydrating_directory_backend::HydratingDirectoryBackend;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

use super::JjChildFactory;
use super::JjHydrator;
use super::JjNotHydrated;
use crate::backends::jj_file::JjFile;
use crate::backends::jj_file::JjFileState;
use crate::backends::jj_symlink::JjSymlink;
use crate::cas::CasClient;
use crate::cas::NextPage;
use crate::cas::PageTokens;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::classify::Classifier;
use crate::classify::GITIGNORE_NAME;
use crate::classify::NextClass;
use crate::classify::OVERLAY_GENERATION;
use crate::classify::base_tracks;
use crate::classify::clean_reader;
use crate::classify::index_error;
use crate::classify::with_next_class;
use crate::classify::with_next_ignored_path;
use crate::content::Fetches;
use crate::marker::MARKER_NAME;
use crate::overlay::ClaimedWaiting;
use crate::overlay::NotedSymlink;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;

/// How long a transiently failed read of a tree is returned from the cache
/// before the next call reads the tree again.
pub const RETRY_PAUSE: Duration = Duration::from_secs(1);

type TreeBackend = HydratingDirectoryBackend<JjNotHydrated, VirtualDirectory, JjHydrator>;

/// What `record_ahead` did for a create: whether it
/// wrote an index line, and the waiting names that gave way to it.
#[derive(Default)]
struct RecordedAhead {
    written: bool,
    claimed: Vec<ClaimedWaiting>,
}

/// One changed name of a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryChange {
    /// The workspace generation of the last change to this name.
    pub generation: u64,
    /// What the base tree has under this name; `None` if nothing.
    pub base_kind: Option<FileType>,
}

enum Inner {
    Tree(TreeBackend),
    Local(VirtualDirectory),
}

/// A directory of the workspace: read from a tree, or created locally.
pub struct JjDirectory {
    inner: Inner,
    base: Option<JjNotHydrated>,
    /// What `getattr` returns before the tree is read; kept to start over
    /// after a transient failure.
    not_hydrated_attr: BackendAttr,
    /// When the call whose read of the tree failed returned (monotonic).
    failed_at: Option<Instant>,
    /// Kinds of the base tree's entries; `None` until needed.
    base_kinds: Option<BTreeMap<OsString, FileType>>,
    changes: BTreeMap<OsString, EntryChange>,
    /// This directory's inode number, once its parent has told it.
    self_ino: Option<INodeNo>,
    classifier: Option<Arc<Classifier>>,
    overlay: Option<Arc<Overlay>>,
    /// Whether the overlay index's entries below this directory were added.
    restored_injected: bool,
    /// Names of tree entries that an overlay entry of another kind displaced:
    /// the next call adds the tree's entry. While a name is here it exists,
    /// though the entries in memory lack it (see [`Self::unfilled`]).
    missing: BTreeSet<OsString>,
    /// Why the last try to add the `missing` names failed.
    missing_error: Option<VfsError>,
    /// The reads for the `missing` names, for how long a failure stands.
    missing_reads: Fetches,
    /// Whether the classifier knows where this directory's `.gitignore` is.
    gitignore_synced: bool,
    /// The `.gitignore` child, taken from the hydrated entries to bind its
    /// rule cell before vfs_core has seen it; the next `lookup` returns it.
    stashed: Option<(INodeNo, NewChild)>,
    /// What a rename over an entry here took away, until the next name the
    /// directory gets: the same rename's (its source's, or the old entry's
    /// again when it fails), as the rename holds the directory throughout.
    /// Another name than its own settles nothing.
    replaced: Option<Replaced>,
    /// Whether the time `CleanTimes` remembers for this directory was looked
    /// up (see `load_time`): before any change of its entries.
    times_loaded: bool,
    /// The mtime last stored in `CleanTimes` for this directory, so a changed
    /// one is stored once and a stat costs nothing more.
    recorded: Option<SystemTime>,
    /// Whether the records below this directory were pruned to the names its
    /// tree lists (see `prune_times`). Cleared when it becomes another tree.
    times_pruned: bool,
}

/// Fails unless `name` can be a protocol path component.
/// How the index records the new overlay file `file`.
fn persist_of_file(file: &mut Box<dyn FileBackend>, perm: u16) -> Persist {
    let data = file
        .as_any_mut()
        .and_then(|any| any.downcast_mut::<JjFile>())
        .and_then(|file| match file.state() {
            JjFileState::Dirty { staging, .. } => staging
                .file_name()
                .map(|name| name.to_string_lossy().into_owned()),
            JjFileState::Clean { .. } => None,
        })
        .unwrap_or_default();
    Persist {
        kind: PersistKind::File {
            executable: perm & 0o111 != 0,
        },
        data,
        perm: Some(perm & 0o7777),
    }
}

pub(crate) fn utf8_name(name: &OsStr) -> VfsResult<&str> {
    name.to_str().ok_or_else(|| {
        VfsError::invalid_argument(format!(
            "jj paths are UTF-8; {} is not",
            name.to_string_lossy()
        ))
    })
}

/// The target of a rename over it.
struct Replaced {
    name: OsString,
    ino: INodeNo,
    /// Its index record was left for the arriving entry's line to replace.
    record_left: bool,
}

/// Why [`JjDirectory::remove_entry`] takes an entry out.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Removal {
    /// It is unlinked or removed.
    Gone,
    /// A rename gives it a name again.
    Move,
    /// A rename gives its name to the inode `by`, of `kind`.
    Replace { by: INodeNo, kind: FileType },
}

impl JjDirectory {
    /// A directory read lazily from `state`'s tree.
    pub fn new(state: JjNotHydrated, not_hydrated_attr: BackendAttr, hydrator: JjHydrator) -> Self {
        Self {
            base: Some(state.clone()),
            inner: Inner::Tree(TreeBackend::new(state, not_hydrated_attr, hydrator)),
            not_hydrated_attr,
            failed_at: None,
            base_kinds: None,
            changes: BTreeMap::new(),
            self_ino: None,
            classifier: None,
            overlay: None,
            restored_injected: false,
            missing: BTreeSet::new(),
            missing_error: None,
            missing_reads: Fetches::default(),
            gitignore_synced: false,
            stashed: None,
            replaced: None,
            times_loaded: false,
            recorded: None,
            times_pruned: false,
        }
    }

    /// An empty directory created locally.
    pub fn local(attr: BackendAttr) -> Self {
        Self {
            inner: Inner::Local(VirtualDirectory::new(attr, Arc::new(JjChildFactory))),
            base: None,
            not_hydrated_attr: attr,
            failed_at: None,
            base_kinds: Some(BTreeMap::new()),
            changes: BTreeMap::new(),
            self_ino: None,
            classifier: None,
            overlay: None,
            restored_injected: false,
            missing: BTreeSet::new(),
            missing_error: None,
            missing_reads: Fetches::default(),
            gitignore_synced: false,
            stashed: None,
            replaced: None,
            times_loaded: false,
            recorded: None,
            times_pruned: false,
        }
    }

    /// Whether the entries are in memory: a hydrated tree or a local
    /// directory. Never hydrates.
    pub fn is_hydrated(&self) -> bool {
        match &self.inner {
            Inner::Tree(tree) => tree.is_hydrated(),
            Inner::Local(_) => true,
        }
    }

    /// The tree not read yet, if any. Never hydrates.
    pub fn not_hydrated(&self) -> Option<&JjNotHydrated> {
        match &self.inner {
            Inner::Tree(tree) => tree.not_hydrated(),
            Inner::Local(_) => None,
        }
    }

    /// The entries, if in memory. Never hydrates.
    pub fn hydrated(&self) -> Option<&VirtualDirectory> {
        match &self.inner {
            Inner::Tree(tree) => tree.hydrated(),
            Inner::Local(directory) => Some(directory),
        }
    }

    /// Mutable form of [`Self::hydrated`]. Changes made through it are not
    /// recorded: only checkout uses it.
    pub fn hydrated_mut(&mut self) -> Option<&mut VirtualDirectory> {
        match &mut self.inner {
            Inner::Tree(tree) => tree.hydrated_mut(),
            Inner::Local(directory) => Some(directory),
        }
    }

    /// Hydrates if needed and returns the entries.
    pub fn ensure_hydrated(&mut self, context: &FsContext<'_>) -> VfsResult<&mut VirtualDirectory> {
        self.load_time(context);
        self.forget_transient_failure(context);
        self.check_may_hydrate(context)?;
        self.fill_missing(context);
        self.restore_pending(context);
        let result = match &mut self.inner {
            Inner::Tree(tree) => tree.ensure_hydrated(context),
            Inner::Local(directory) => Ok(directory),
        };
        if result.is_err() {
            // See `with_backend`.
            self.failed_at.get_or_insert_with(Instant::now);
        }
        result
    }

    /// The tree the entries are relative to; `None` for a local directory.
    pub fn base(&self) -> Option<&JjNotHydrated> {
        self.base.as_ref()
    }

    /// A snapshot moved the entry `name` into the overlay: a change it made
    /// goes, as an overlay entry needs none, unless the base has an entry
    /// there (`base_kind`), whose removal stays recorded with `generation`.
    pub(crate) fn entry_demoted(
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
    pub(crate) fn restamp_change(&mut self, name: &OsStr, generation: impl FnOnce() -> u64) {
        if let Some(change) = self.changes.get_mut(name) {
            change.generation = generation();
        }
    }

    /// Every changed name since the base, sorted by name.
    pub fn changes(&self) -> &BTreeMap<OsString, EntryChange> {
        &self.changes
    }

    /// Turns the directory into an unread copy of `state`'s tree, dropping
    /// every entry and change. For checkout, on a directory not hydrated or
    /// wholly replaced.
    pub fn reset_to_tree(&mut self, state: JjNotHydrated, attr: BackendAttr) {
        let (self_ino, classifier, overlay) =
            (self.self_ino, self.classifier.take(), self.overlay.take());
        if let (Some(ino), Some(classifier)) = (self_ino, &classifier) {
            classifier.set_dir_gitignore(ino, None);
            classifier.mark_rules_changed();
        }
        *self = Self::new(state, attr, JjHydrator);
        self.self_ino = self_ino;
        self.classifier = classifier;
        self.overlay = overlay;
    }

    /// Fixes which entries the base tree has, before checkout makes one of
    /// them an overlay entry: a lazy capture would leave out an overlay
    /// entry, as one the base never had, and a later removal of a tracked
    /// file would then go unreported. Does nothing for a directory that
    /// holds no entries in memory, or has captured them already.
    pub fn capture_base_kinds(&mut self, classifier: &crate::classify::Classifier) {
        if self.base_kinds.is_some() {
            return;
        }
        let Some(directory) = self.hydrated() else {
            return;
        };
        let kinds = directory
            .entries()
            .into_iter()
            .filter(|(_, ino, _)| !classifier.is_ignored_node(*ino))
            .map(|(name, _, kind)| (name, kind))
            .collect();
        self.base_kinds = Some(kinds);
    }

    /// Sets a new base and the changes relative to it, after checkout merged
    /// the entries. `base_kinds` lists the new base's entries. Returns the
    /// names of overlay entries that gave way to the tree's entry, each with
    /// the inode it named: the kernel still knows the name as that inode.
    pub fn rebase(
        &mut self,
        base: Option<JjNotHydrated>,
        base_kinds: BTreeMap<OsString, FileType>,
        changes: BTreeMap<OsString, EntryChange>,
    ) -> Vec<(OsString, INodeNo)> {
        self.base = base;
        self.base_kinds = Some(base_kinds);
        // The merge gave every name of the new tree its entry: a name still
        // waiting for one of the old tree must not come back later.
        self.missing.clear();
        self.missing_error = None;
        self.missing_reads.forget_failure();
        // A checkout keeps an overlay entry with a generation no counter
        // value reaches, and records it here; the record must not outlive the
        // entry (it would hide a later committed file of that name), so it is
        // dropped: an overlay entry needs no record.
        self.changes = changes
            .into_iter()
            .filter(|(_, change)| change.generation != OVERLAY_GENERATION)
            .collect();
        let taken = self.untrack_collisions();
        // The merge may have replaced the `.gitignore` entry: point the
        // classifier at the new one now (its rules are unknown until its
        // node reports them), and have the overlay entries re-evaluated.
        self.stashed = None;
        self.gitignore_synced = false;
        if let (Some(ino), Some(classifier)) = (self.own_ino(), &self.classifier) {
            let slot = self.gitignore_entry();
            // Only a directory with a rule file, now or before, can change
            // any classification.
            if slot.is_some() || classifier.dir_gitignore(ino).is_some() {
                classifier.mark_rules_changed();
            }
            classifier.set_dir_gitignore(ino, slot);
        }
        taken
    }

    /// What `getattr` returns while the tree is unread. Never hydrates.
    pub fn unread_attr(&self) -> BackendAttr {
        self.not_hydrated_attr
    }

    /// Whether reading the tree failed: neither hydrated nor unread. Such a
    /// directory has no entries and no changes. Never hydrates.
    pub fn read_failed(&self) -> bool {
        match &self.inner {
            Inner::Tree(tree) => !tree.is_hydrated() && tree.not_hydrated().is_none(),
            Inner::Local(_) => false,
        }
    }

    /// After a transient failure to read the tree, and a pause, goes back to
    /// the unread tree, so the next hydration tries again (see the module
    /// docs).
    fn forget_transient_failure(&mut self, context: &FsContext<'_>) {
        if !self.read_failed() {
            self.failed_at = None;
            return;
        }
        // Stamped when the failed call returned; a failure reached some other
        // way (checkout's reads, say) is stamped now.
        let failed_at = *self.failed_at.get_or_insert_with(Instant::now);
        if failed_at.elapsed() < RETRY_PAUSE {
            return;
        }
        let Inner::Tree(tree) = &mut self.inner else {
            return;
        };
        // The failure is cached: asking for it again returns it without
        // calling the hydrator.
        let transient = tree.ensure_hydrated(context).err().is_some_and(|error| {
            matches!(
                error.kind(),
                VfsErrorKind::Unavailable | VfsErrorKind::DeadlineExceeded
            )
        });
        if transient {
            self.forget_failure();
        }
    }

    /// If reading the tree failed, goes back to the unread tree, so the next
    /// call that needs the entries reads it again, whatever the error was and
    /// however recent. For checkout: jj-daemon asks for one explicitly, and
    /// the tree may be back. Reads nothing itself.
    pub(crate) fn forget_failure(&mut self) {
        self.missing_reads.forget_failure();
        if self.read_failed()
            && self.changes.is_empty()
            && let Some(base) = &self.base
        {
            self.inner = Inner::Tree(TreeBackend::new(
                base.clone(),
                self.not_hydrated_attr,
                JjHydrator,
            ));
            self.failed_at = None;
        }
    }

    /// Fails for an unread directory during a walk that may not read
    /// ([`Overlay::may_fetch`]). Before the hydration, which would cache the
    /// refusal as a failure for the user operations that follow.
    fn check_may_hydrate(&self, context: &FsContext<'_>) -> VfsResult<()> {
        if self.not_hydrated().is_some() {
            crate::overlay::jj_daemon(context)?;
        }
        Ok(())
    }

    /// Runs `call` on the wrapped backend: first retries a transient failure
    /// whose pause is over, then stamps a read that failed during `call` with
    /// the time it returned, so the pause counts from there even when the
    /// call waited out a long deadline.
    fn with_backend<T>(
        &mut self,
        context: &FsContext<'_>,
        call: impl FnOnce(&mut dyn DirectoryBackend) -> VfsResult<T>,
    ) -> VfsResult<T> {
        self.load_time(context);
        self.forget_transient_failure(context);
        self.check_may_hydrate(context)?;
        self.fill_missing(context);
        self.restore_pending(context);
        let result = match &mut self.inner {
            Inner::Tree(tree) => call(tree),
            Inner::Local(directory) => call(directory),
        };
        if self.read_failed() {
            self.failed_at.get_or_insert_with(Instant::now);
        }
        self.after_call(context);
        result
    }

    /// This directory's inode number: the root's is known, any other's once
    /// its parent has handed it over or created it.
    fn own_ino(&self) -> Option<INodeNo> {
        self.self_ino
            .or_else(|| self.is_root().then_some(INodeNo::ROOT))
    }

    /// Gives the directory its inode number and the classifier.
    fn bind(&mut self, ino: INodeNo, overlay: &Arc<Overlay>) {
        self.self_ino = Some(ino);
        self.classifier = Some(overlay.classifier_handle());
        self.overlay = Some(Arc::clone(overlay));
        self.gitignore_synced = false;
    }

    /// Adds the entries the overlay index holds below this directory's mount
    /// path (which is not its tree path once it was renamed), and sets aside
    /// those below names the tree lacks. Before a call it hydrates a directory
    /// that has entries to add, so the call sees them.
    fn restore_pending(&mut self, context: &FsContext<'_>) {
        if self.restored_injected || !matches!(self.inner, Inner::Tree(_)) {
            return;
        }
        let Some(overlay) = context.extensions.get::<Arc<Overlay>>().cloned() else {
            return;
        };
        if !overlay.has_restored_pending() {
            self.restored_injected = true;
            return;
        }
        let Some(ino) = self.own_ino() else {
            return;
        };
        let Some(path) = overlay.classifier().dir_path(ino) else {
            return;
        };
        if !self.is_hydrated() {
            // Entries below it may need a directory of their own here, so a
            // call must see them: hydrate before it.
            if !overlay.has_restored_at_or_below(&path) {
                return;
            }
            let Inner::Tree(tree) = &mut self.inner else {
                return;
            };
            if tree.ensure_hydrated(context).is_err() {
                return;
            }
        }
        let Some(allocator) = context
            .extensions
            .get::<core_vfs_reimpl::inode_store::InodeAllocator>()
        else {
            return;
        };
        // The directories restored from the index are ignored ones, which no
        // tree gives a time: they show the restart time, never the older time
        // this tracked directory persisted.
        let now = context.clock.now();
        let attr = BackendAttr {
            mtime: now,
            ctime: now,
            ..self.not_hydrated_attr
        };
        if !self.is_hydrated() {
            return;
        }
        self.restored_injected = true;
        let _busy = overlay.index_busy();
        // What the tree has: its base entries after a checkout, else (before
        // the first change) the entries read from it, kept as the base
        // entries now, before entries made from the index join them: one of
        // those must never pass for a tree entry, even once it stops being an
        // overlay entry.
        if self.base_kinds.is_none() {
            let kinds = self.hydrated().map(|directory| {
                directory
                    .entries()
                    .into_iter()
                    .filter(|(_, ino, _)| !overlay.classifier().is_ignored_node(*ino))
                    .map(|(name, _, kind)| (name, kind))
                    .collect()
            });
            self.base_kinds = kinds;
        }
        let in_tree: BTreeMap<String, bool> = self
            .base_kinds
            .iter()
            .flatten()
            .map(|(name, kind)| {
                (
                    name.to_string_lossy().into_owned(),
                    *kind == FileType::Directory,
                )
            })
            .collect();
        let Some(directory) = self.hydrated_mut() else {
            return;
        };
        let at_root = path.is_empty();
        let mut modified = Vec::new();
        if let Err(error) = restore_overlay(
            &overlay,
            allocator,
            directory,
            &path,
            ino,
            &in_tree,
            at_root,
            attr,
            &mut modified,
        ) {
            tracing::error!("cannot restore ignored entries in {path:?}: {error}");
        }
        // A recorded file whose path the tree has now: as after a checkout, the
        // bytes on disk win and show as a change to the tracked file.
        for (name, entry) in modified {
            let PersistKind::File { executable } = entry.kind else {
                continue;
            };
            let generation = overlay.record_mutation();
            // The index records the mode, so a file at 600 keeps it here too.
            let perm = entry.perm.unwrap_or(if executable { 0o755 } else { 0o644 });
            let mut file = JjFile::new_empty(overlay.restored_data_path(&entry), generation, perm);
            // Its record stays in the index (below) until the checkout
            // retires the file: the classifier deletes the bytes then.
            file.own_bytes_by(overlay.classifier_handle());
            let child = OsString::from(&name);
            if let Some(directory) = self.hydrated_mut() {
                directory.forget_entry(&child);
                let new_ino = allocator.next_for_workspace(None);
                if directory
                    .insert_new_child(
                        child.clone(),
                        new_ino,
                        FileType::RegularFile,
                        NewChild::File(Box::new(file)),
                    )
                    .is_ok()
                {
                    self.changes.insert(
                        child,
                        EntryChange {
                            generation,
                            base_kind: Some(FileType::RegularFile),
                        },
                    );
                    let entry_path = if at_root {
                        name.clone()
                    } else {
                        format!("{path}/{name}")
                    };
                    // The record stays until the checkout retires the file:
                    // until then its bytes are nowhere else.
                    overlay
                        .classifier()
                        .retain_record(&entry_path, &entry, new_ino);
                }
            }
        }
    }

    /// Adds `name` as a further name of the overlay file `ino` (a hard link
    /// restored after a restart), recording nothing: the index holds it.
    /// Fails with `AlreadyExists` if the name is taken.
    pub(crate) fn link_restored(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        self.ensure_hydrated(context)?;
        if self.is_taken(name) {
            return Err(VfsError::already_exists(format!(
                "{} exists",
                name.to_string_lossy()
            )));
        }
        let entries = self.entries_mut()?;
        DirectoryBackend::add_child(entries, context, name, ino, kind)
    }

    /// Makes the overlay file `name` from its record alone, as a hydration
    /// does (a further name of a linked file whose other names did not come
    /// back). Returns its new inode; fails with `AlreadyExists` if the name is
    /// taken.
    pub(crate) fn restore_file(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        entry: &Persist,
    ) -> VfsResult<INodeNo> {
        let (Some(parent), Some(overlay), Some(allocator)) = (
            self.own_ino(),
            self.overlay.clone(),
            context
                .extensions
                .get::<core_vfs_reimpl::inode_store::InodeAllocator>(),
        ) else {
            return Err(VfsError::internal("the directory is not bound"));
        };
        let PersistKind::File { executable } = entry.kind else {
            return Err(VfsError::invalid_argument("not a file record"));
        };
        self.ensure_hydrated(context)?;
        if self.is_taken(name) {
            return Err(VfsError::already_exists(format!(
                "{} exists",
                name.to_string_lossy()
            )));
        }
        let ino = allocator.next_for_workspace(None);
        let mut file = JjFile::restored_overlay(
            overlay.restored_data_path(entry),
            executable,
            entry.perm,
            ino,
            overlay.lost_dir(),
            overlay.lent_before_start(),
        );
        file.own_bytes_by(overlay.classifier_handle());
        let entries = self.entries_mut()?;
        entries.insert_new_child(
            name.to_owned(),
            ino,
            FileType::RegularFile,
            NewChild::File(Box::new(file)),
        )?;
        overlay
            .classifier()
            .restore_ignored(ino, parent, name.to_owned(), entry.clone());
        overlay.set_link_inode(entry, ino);
        Ok(ino)
    }

    /// Replaces the entry `name -> old` (a name of a linked overlay entry)
    /// with the new node `new` of its own, made by a snapshot's split, and
    /// records the change with `generation`. Fails if the entry changed.
    pub(crate) fn replace_split(
        &mut self,
        name: &OsStr,
        old: INodeNo,
        new: INodeNo,
        child: NewChild,
        generation: u64,
    ) -> VfsResult<()> {
        let base_kind = match self.changes.get(name) {
            Some(change) => change.base_kind,
            None => self
                .base_kinds
                .as_ref()
                .and_then(|kinds| kinds.get(name).copied()),
        };
        let Some(entries) = self.hydrated_mut() else {
            return Err(VfsError::internal("a split in an unread directory"));
        };
        let Some((found, kind)) = entries.entry(name) else {
            return Err(VfsError::not_found_with_message("the split name is gone"));
        };
        if found != old {
            return Err(VfsError::internal("the split name changed"));
        }
        entries.forget_entry(name);
        // The name was just freed, so the insert cannot find it taken.
        entries.insert_new_child(name.to_owned(), new, kind, child)?;
        self.changes.insert(
            name.to_owned(),
            EntryChange {
                generation,
                base_kind,
            },
        );
        Ok(())
    }

    /// Adds the tree's entries that an overlay entry of another kind
    /// displaced at a checkout, now that a call has a context to read them.
    /// If they cannot be read, they stay `missing` with the error, for the
    /// caller to check ([`Self::unfilled`], [`Self::check_listing`]): the call
    /// at hand may not concern them. A later call tries again, once the failure
    /// does not stand any more.
    fn fill_missing(&mut self, context: &FsContext<'_>) {
        if self.missing.is_empty() {
            return;
        }
        let rules = self.missing.contains(OsStr::new(GITIGNORE_NAME));
        if self.missing_reads.standing().is_some() && !rules {
            return;
        }
        let read = self.missing_reads.start();
        // A refusal is about who asks, and says nothing to the next one.
        let filled = crate::overlay::jj_daemon(context).and_then(|(cas, workspace)| {
            self.try_fill_missing(context, cas, workspace)
                .map_err(|error| self.missing_reads.failed(read, error))
        });
        if let Err(error) = filled {
            tracing::warn!(
                "cannot read the tree entries {:?} after a checkout: {error}",
                self.missing
            );
            self.missing_error = Some(error);
        }
    }

    /// Reads the `missing` entries, and adds them once all were found; on an
    /// error nothing changed.
    fn try_fill_missing(
        &mut self,
        context: &FsContext<'_>,
        cas: &Arc<dyn CasClient>,
        workspace: &WorkspaceRef,
    ) -> VfsResult<()> {
        let base = self
            .base
            .clone()
            .ok_or_else(|| VfsError::internal("a directory without a tree misses entries"))?;
        let allocator = context
            .extensions
            .require::<core_vfs_reimpl::inode_store::InodeAllocator>()?;
        let mut found = Vec::new();
        let mut tokens = PageTokens::default();
        loop {
            let page = context.block_on(cas.read_tree(
                workspace,
                &base.origin_path,
                &base.tree_id,
                tokens.current(),
                0,
            ))?;
            found.extend(
                page.entries
                    .into_iter()
                    .filter(|entry| self.missing.contains(OsStr::new(&entry.name))),
            );
            match tokens.advance(page.next_page_token) {
                NextPage::Read => {}
                NextPage::End => break,
                NextPage::Repeated(token) => {
                    return Err(VfsError::eio(format!(
                        "ReadTree of {} repeated page token {token:?}",
                        base.origin_path
                    )));
                }
            }
        }
        // The checkout saw every one of them in this very tree.
        if let Some(name) = self
            .missing
            .iter()
            .find(|name| !found.iter().any(|entry| OsStr::new(&entry.name) == *name))
        {
            return Err(VfsError::eio(format!(
                "ReadTree of {} no longer lists {}",
                base.origin_path,
                name.to_string_lossy()
            )));
        }
        let attr = self.not_hydrated_attr;
        let directory = self
            .hydrated_mut()
            .ok_or_else(|| VfsError::internal("an unread directory misses entries"))?;
        for entry in found {
            let origin = crate::snapshot::join_path(&base.origin_path, &entry.name);
            let (kind, child) = super::tree_child(entry.kind, origin, attr);
            if let Err(error) = directory.insert_new_child(
                OsString::from(entry.name),
                allocator.next_for_workspace(None),
                kind,
                child,
            ) {
                tracing::error!("cannot add a tree entry after a checkout: {error}");
            }
        }
        if self.missing.contains(OsStr::new(GITIGNORE_NAME)) {
            // An earlier call may have taken the directory for one without
            // rules of its own.
            self.gitignore_synced = false;
            if let Some(classifier) = &self.classifier {
                classifier.mark_rules_changed();
            }
        }
        self.missing.clear();
        self.missing_error = None;
        Ok(())
    }

    /// Before a call that needs the entry `name`: if it is missing, its read is
    /// tried again now.
    fn need(&mut self, name: &OsStr) {
        if self.missing.contains(name) {
            self.missing_reads.forget_failure();
        }
    }

    /// Whether the tree has entries here that are not in memory yet (see
    /// `missing`).
    pub(crate) fn misses_entries(&self) -> bool {
        !self.missing.is_empty()
    }

    /// Why the tree entry `name`, which exists, is not in memory; `None` for
    /// any other name. To ask after `fill_missing` ran.
    fn unfilled(&self, name: &OsStr) -> Option<VfsError> {
        self.missing.contains(name).then(|| self.missing_error())
    }

    /// Whether an entry has `name`: one in memory, or a tree entry that could
    /// not be read yet.
    fn is_taken(&self, name: &OsStr) -> bool {
        self.missing.contains(name)
            || self
                .hydrated()
                .is_some_and(|entries| entries.entry(name).is_some())
    }

    /// The entries of a directory that a call has just hydrated.
    fn entries_mut(&mut self) -> VfsResult<&mut VirtualDirectory> {
        self.hydrated_mut()
            .ok_or_else(|| VfsError::internal("the directory is not hydrated"))
    }

    /// Fails while the entries in memory lack one of the tree's, for a call
    /// that answers for all of them.
    fn check_listing(&mut self, context: &FsContext<'_>) -> VfsResult<()> {
        self.missing_reads.forget_failure();
        self.fill_missing(context);
        if self.missing.is_empty() {
            Ok(())
        } else {
            Err(self.missing_error())
        }
    }

    fn missing_error(&self) -> VfsError {
        self.missing_error
            .clone()
            .unwrap_or_else(|| VfsError::eio("a tree entry was not read after a checkout"))
    }

    /// The inode of the `.gitignore` regular file among the entries in
    /// memory.
    fn gitignore_entry(&self) -> Option<INodeNo> {
        self.hydrated()?
            .entry(OsStr::new(GITIGNORE_NAME))
            .filter(|(_, kind)| *kind == FileType::RegularFile)
            .map(|(ino, _)| ino)
    }

    /// After a call: fetches the classifier on first use and, once the
    /// entries are in memory, tells it where this directory's `.gitignore`
    /// is. A `.gitignore` that vfs_core has not seen yet is taken out of the
    /// hydrated entries here to bind its rule cell, and handed to the next
    /// `lookup`.
    fn after_call(&mut self, context: &FsContext<'_>) {
        if self.classifier.is_none() {
            self.overlay = context.extensions.get::<Arc<Overlay>>().cloned();
            self.classifier = self.overlay.as_ref().map(|o| o.classifier_handle());
        }
        self.restore_pending(context);
        if !self.gitignore_synced && self.is_hydrated() {
            self.sync_gitignore(context, false);
        }
        self.prune_times(context);
        self.sync_time(context);
    }

    /// Once the listing of this tree directory is in memory, forgets the
    /// times recorded below it for names its tree does not list. A name can
    /// only be seen missing through its parent's listing, so this is the
    /// moment: if the name returns later (a checkout back, or a restart on
    /// the old tree), the entry must not get its old time back. The records
    /// of the names the tree lists stay, changed below or not.
    fn prune_times(&mut self, context: &FsContext<'_>) {
        if self.times_pruned || !self.is_hydrated() {
            return;
        }
        let (Some(base), Some(overlay)) = (
            &self.base,
            context.extensions.get::<Arc<Overlay>>().cloned(),
        ) else {
            return;
        };
        // The tree's own names: not an overlay entry's, and not one made by
        // a change.
        let names: BTreeSet<String> = match &self.base_kinds {
            Some(kinds) => kinds
                .keys()
                .map(|name| name.to_string_lossy().into_owned())
                .collect(),
            None if self.changes.is_empty() => self
                .hydrated()
                .into_iter()
                .flat_map(|directory| directory.entries())
                .filter(|(_, ino, _)| !overlay.classifier().is_ignored_node(*ino))
                .map(|(name, _, _)| name.to_string_lossy().into_owned())
                .collect(),
            None => return,
        };
        self.times_pruned = true;
        overlay
            .clean_times()
            .retain_children(&base.origin_path, &names);
    }

    /// The tree path and tree id this directory's time is recorded under, if
    /// it is a tracked directory still at its tree path: a renamed one shows
    /// a time that belongs to no path of the tree, and a local one has none.
    fn time_key(&self, overlay: &Overlay) -> Option<(String, TreeId)> {
        let base = self.base.as_ref()?;
        if !base.origin_path.is_empty() {
            let ino = self.self_ino?;
            if overlay.classifier().dir_path(ino).as_deref() != Some(base.origin_path.as_str()) {
                return None;
            }
        }
        Some((base.origin_path.clone(), base.tree_id.clone()))
    }

    /// The mtime this directory shows; `None` when its read failed.
    fn current_mtime(&mut self, context: &FsContext<'_>) -> Option<SystemTime> {
        if self.read_failed() {
            return None;
        }
        match self.hydrated_mut() {
            Some(directory) => DirectoryBackend::getattr(directory, context)
                .ok()
                .map(|attr| attr.mtime),
            None => Some(self.not_hydrated_attr.mtime),
        }
    }

    /// Shows `time` as the mtime and ctime, without hydrating.
    fn show_time(&mut self, context: &FsContext<'_>, time: SystemTime) {
        self.not_hydrated_attr.mtime = time;
        self.not_hydrated_attr.ctime = time;
        match &mut self.inner {
            Inner::Tree(tree) => {
                if let Some(state) = tree.not_hydrated().cloned() {
                    *tree = TreeBackend::new(state, self.not_hydrated_attr, JjHydrator);
                } else if let Some(directory) = tree.hydrated_mut() {
                    // A read-only directory refuses; this one does not.
                    let _ = DirectoryBackend::setattr(
                        directory,
                        context,
                        None,
                        None,
                        Some(time),
                        Some(time),
                        None,
                    );
                }
            }
            Inner::Local(directory) => {
                let _ = DirectoryBackend::setattr(
                    directory,
                    context,
                    None,
                    None,
                    Some(time),
                    Some(time),
                    None,
                );
            }
        }
    }

    /// Before the first call that can change the entries: takes the time the
    /// store remembers for this tree at this path (see `clean_times`).
    fn load_time(&mut self, context: &FsContext<'_>) {
        if self.times_loaded {
            return;
        }
        let Some(overlay) = context.extensions.get::<Arc<Overlay>>().cloned() else {
            return;
        };
        let Some((path, tree_id)) = self.time_key(&overlay) else {
            return;
        };
        self.times_loaded = true;
        if let Some(time) = overlay.clean_times().get_directory(&path, &tree_id) {
            self.show_time(context, time);
            self.recorded = Some(time);
        }
    }

    /// After a call: stores the mtime if it changed since it was last stored
    /// (the first stat, a name added or removed, a `touch`).
    fn sync_time(&mut self, context: &FsContext<'_>) {
        if !self.times_loaded {
            return;
        }
        let Some(mtime) = self.current_mtime(context) else {
            return;
        };
        if !self.changes.is_empty() {
            // A restart sets these changes aside, and the listing is the
            // tree's again: no time may stay recorded under its id.
            self.forget_own_time();
            return;
        }
        if self.recorded == Some(mtime) {
            return;
        }
        self.recorded = Some(mtime);
        let Some(overlay) = context.extensions.get::<Arc<Overlay>>() else {
            return;
        };
        if let Some((path, tree_id)) = self.time_key(overlay) {
            overlay.clean_times().put_directory(&path, &tree_id, mtime);
        }
    }

    /// Drops this directory's own record, if one is held: while it has
    /// changes recorded, its listing is not its tree's, and a restart brings
    /// the tree's back. The checkout that clears them stores a time again
    /// (`settle_times`).
    fn forget_own_time(&mut self) {
        if self.recorded.take().is_none() {
            return;
        }
        let Some(overlay) = self.overlay.clone() else {
            return;
        };
        if let Some((path, _)) = self.time_key(&overlay) {
            overlay.clean_times().forget(&path);
        }
    }

    /// After checkout merged this hydrated directory at `path` with
    /// `new_tree`: a changed listing moves the mtime forward, and the time
    /// kept is stored under the new tree (or forgotten, with none).
    pub(crate) fn settle_times(
        &mut self,
        context: &FsContext<'_>,
        overlay: &Overlay,
        path: &str,
        new_tree: Option<&TreeId>,
        listing_changed: bool,
    ) {
        if listing_changed {
            self.show_time(context, context.clock.now());
        }
        self.times_loaded = true;
        let Some(tree_id) = new_tree else {
            overlay.clean_times().forget(path);
            self.recorded = None;
            return;
        };
        let Some(mtime) = self.current_mtime(context) else {
            overlay.clean_times().forget(path);
            self.recorded = None;
            return;
        };
        if self.changes.is_empty() {
            overlay.clean_times().put_directory(path, tree_id, mtime);
            self.recorded = Some(mtime);
        } else {
            overlay.clean_times().forget(path);
            self.recorded = None;
        }
    }

    /// `changed`: a mutation touched the `.gitignore` entry, so the overlay
    /// entries must be re-evaluated.
    fn sync_gitignore(&mut self, context: &FsContext<'_>, changed: bool) {
        let (Some(ino), Some(classifier)) = (self.own_ino(), self.classifier.clone()) else {
            return;
        };
        self.gitignore_synced = true;
        let slot = self.gitignore_entry();
        classifier.set_dir_gitignore(ino, slot);
        if changed {
            classifier.mark_rules_changed();
        }
        let Some(file) = slot else {
            return;
        };
        if classifier.has_cell(file) {
            return;
        }
        let name = OsStr::new(GITIGNORE_NAME);
        let looked_up = match &mut self.inner {
            Inner::Tree(tree) => tree.lookup(context, name),
            Inner::Local(directory) => directory.lookup(context, name),
        };
        if let Ok(LookupResult {
            ino: found,
            new_child: Some(NewChild::File(mut backend)),
        }) = looked_up
        {
            if let Some(file) = backend
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<JjFile>())
            {
                file.attach_rules(classifier.cell_for(found));
            }
            self.stashed = Some((found, NewChild::File(backend)));
        }
    }

    /// Whether the new entry `name` is ignored: an untracked name that the
    /// rules on disk match. `false` on any doubt.
    fn classify_new(
        &self,
        context: &FsContext<'_>,
        name: &OsStr,
        is_dir: bool,
        base_kind: Option<FileType>,
    ) -> bool {
        let (Some(dir), Some(name), Some(classifier), Some(overlay)) = (
            self.own_ino(),
            name.to_str(),
            &self.classifier,
            &self.overlay,
        ) else {
            return false;
        };
        // Tracked is a question about the path. A directory read from the tree
        // it still sits in answers it with its base entries; a local one, or
        // one that moved, is asked of the working-copy commit's tree.
        let dir_path = classifier.dir_path(dir);
        let by_node = match (&self.base, &dir_path) {
            (Some(base), Some(path)) => base.origin_path == *path,
            _ => false,
        };
        let tracked = if by_node {
            Some(crate::classify::tracks_new(base_kind, is_dir))
        } else {
            dir_path.and_then(|path| {
                let full = if path.is_empty() {
                    name.to_owned()
                } else {
                    format!("{path}/{name}")
                };
                base_tracks(context, overlay, &full, is_dir)
            })
        };
        // A file or symlink that a snapshot reported at this very path stays
        // tracked until the next snapshot, as in stock jj, which reads
        // "tracked" from the last snapshot: a file deleted and made again
        // here, or saved by a rename over it, is not ignored whatever the
        // rules say by now.
        if !is_dir && let Some(dir_path) = classifier.dir_path(dir) {
            let full = if dir_path.is_empty() {
                name.to_owned()
            } else {
                format!("{dir_path}/{name}")
            };
            if classifier.was_reported_as_file(&full) {
                return false;
            }
        }
        // In doubt the entry is dirty: a visible change, never a hidden one.
        tracked == Some(false) && classifier.classify_new(dir, name, is_dir, &clean_reader(context))
    }

    /// After a checkout: an overlay entry whose name the new base tree has is
    /// tracked now. Of the same kind it becomes a normal entry (a directory
    /// only itself: what is below it stays ignored); the on-disk bytes win and
    /// show as a modification, a visible change, never a hidden one. As in
    /// stock jj, a file whose path the tree starts to track is snapshotted: an
    /// ignored secret is recorded once the tree tracks its path. Of another
    /// kind the tree wins: the overlay entry is set aside in `lost-` (never
    /// deleted) and the tree's entry is added by the next call. Entries the
    /// overlay index holds below a directory the tree lacks bring it back as an
    /// ordinary directory (the next call does), as stock jj keeps a directory
    /// that holds ignored files.
    ///
    /// Returns the names that gave way, each with the inode it named, so the
    /// caller can have the kernel look them up again.
    fn untrack_collisions(&mut self) -> Vec<(OsString, INodeNo)> {
        let (Some(classifier), Some(overlay)) = (self.classifier.clone(), self.overlay.clone())
        else {
            return Vec::new();
        };
        // Entries the index holds below directories the tree lacks now are
        // brought back (as directories of their own) by the next call.
        if overlay.has_restored_pending() {
            self.restored_injected = false;
        }
        if !classifier.has_ignored() {
            return Vec::new();
        }
        if let (Some(ino), Some(hydrated)) = (self.own_ino(), self.hydrated()) {
            let present = hydrated
                .entries()
                .into_iter()
                .map(|(_, ino, _)| ino)
                .collect();
            overlay.lose_taken(&classifier.drop_gone_kids(ino, &present));
        }
        let (Some(hydrated), Some(kinds)) = (self.hydrated(), &self.base_kinds) else {
            return Vec::new();
        };
        let mut found = false;
        let mut clashes = Vec::new();
        for (name, ino, kind) in hydrated.entries() {
            let Some(base_kind) = kinds.get(&name) else {
                continue;
            };
            if !classifier.is_ignored_node(ino) {
                continue;
            }
            found = true;
            // A held file whose promotion waits for its handle, and whose
            // name a snapshot kept a change for (it held back the deletion of
            // what the base had there), is about to replace the base's entry:
            // it keeps the name, so the file is not set aside and its later
            // writes still reach a snapshot.
            if self.changes.contains_key(&name) && classifier.is_promotion_deferred(ino) {
                continue;
            }
            // A name of a file with hard links gives way to the tree's entry,
            // whatever its kind: the other names keep the bytes.
            // A file whose bytes another record names (a name of it waits to
            // be linked again) is no file of this name alone either: the
            // tree's entry must not share its bytes with that name.
            let shared = classifier
                .entry_of(ino)
                .is_some_and(|entry| overlay.bytes_shared(&entry));
            if *base_kind != kind || classifier.name_count(ino) > 1 || shared {
                clashes.push((name, ino, *base_kind != kind));
            } else {
                classifier.unmark(ino);
            }
        }
        let mut gave_way = Vec::new();
        for (name, ino, other_kind) in clashes {
            // Names taken earlier in this loop may have left this one the
            // last name of its file: it is then a file of one name, which
            // keeps its bytes (they may be open) like the one-name case above.
            let shared = classifier
                .entry_of(ino)
                .is_some_and(|entry| overlay.bytes_shared(&entry));
            if !other_kind && classifier.name_count(ino) <= 1 && !shared {
                classifier.unmark(ino);
                continue;
            }
            gave_way.push((name.clone(), ino));
            let taken = match self.own_ino() {
                Some(parent) => classifier.take_name(ino, parent, &name),
                None => classifier.take_subtree(ino),
            };
            overlay.lose_taken(&taken);
            overlay.add_orphan(ino);
            if let Some(hydrated) = self.hydrated_mut() {
                hydrated.forget_entry(&name);
            }
            // vfs_core still lists this directory as the inode's parent; the
            // next snapshot unlinks it in the store.
            if let Some(parent) = self.own_ino() {
                overlay.queue_detach(ino, parent);
            }
            // Checkout kept the overlay entry with a record of its own.
            self.changes.remove(&name);
            self.missing.insert(name);
        }
        if found {
            classifier.mark_rules_changed();
        }
        gave_way
    }

    /// Tells a directory that this one hands to vfs_core, or creates, who it
    /// is, and tells the classifier where it sits.
    fn adopt_directory(
        &mut self,
        name: &OsStr,
        ino: INodeNo,
        child: &mut Box<dyn DirectoryBackend>,
    ) {
        let (Some(parent), Some(classifier), Some(overlay)) = (
            self.own_ino(),
            self.classifier.clone(),
            self.overlay.clone(),
        ) else {
            return;
        };
        if let Some(directory) = child
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<JjDirectory>())
        {
            directory.bind(ino, &overlay);
            classifier.link_dir(ino, parent, name.to_owned());
        } else {
            classifier.link_dir(ino, parent, name.to_owned());
        }
    }

    /// Binds the rule cell of a file that is this directory's `.gitignore`.
    fn adopt_file(&self, name: &OsStr, ino: INodeNo, child: &mut Box<dyn FileBackend>) {
        let Some(classifier) = &self.classifier else {
            return;
        };
        if name != GITIGNORE_NAME {
            return;
        }
        if let Some(file) = child
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<JjFile>())
        {
            file.attach_rules(classifier.cell_for(ino));
        }
    }

    /// A new entry took `name` here: a further name of a linked file that
    /// waits for it gives way (see `Overlay::claim_waiting`).
    /// Returns what gave way, for [`Overlay::restore_waiting`] when the
    /// operation that claimed the name fails after all.
    fn claim_waiting(&self, overlay: &Overlay, name: &OsStr) -> Vec<ClaimedWaiting> {
        let (Some(dir), Some(name)) = (self.own_ino(), name.to_str()) else {
            return Vec::new();
        };
        match overlay.classifier().dir_path(dir) {
            Some(path) => overlay.claim_waiting(&path, name),
            None => Vec::new(),
        }
    }

    /// Notes a new symlink in the overlay's `origins` before it is made: no
    /// walk has seen it, and it has no staging file (see `manifest`). An
    /// error means the line is not there, and the symlink is refused: with
    /// `ENOSPC` if the disk is full, `EIO` otherwise.
    fn note_symlink(
        &self,
        overlay: &Overlay,
        name: &OsStr,
        target: &OsStr,
        generation: u64,
    ) -> VfsResult<NotedSymlink> {
        let dir_path = self
            .own_ino()
            .zip(self.classifier.as_ref())
            .and_then(|(ino, classifier)| classifier.dir_path(ino));
        let name = name.to_string_lossy();
        let (path, known) = match dir_path {
            Some(dir) if dir.is_empty() => (name.into_owned(), true),
            Some(dir) => (format!("{dir}/{name}"), true),
            None => (name.into_owned(), false),
        };
        overlay
            .note_symlink(&path, known, &target.to_string_lossy(), generation)
            .map_err(|error| {
                tracing::warn!("cannot note the symlink {path} in the origins file: {error}");
                let errno = match error.raw_os_error() {
                    Some(libc::ENOSPC) => libc::ENOSPC,
                    _ => libc::EIO,
                };
                VfsError::from(std::io::Error::from_raw_os_error(errno))
            })
    }

    /// Records an ignored entry: it is an overlay entry, and the directory
    /// records no change and takes no generation.
    fn record_ignored(&self, name: &OsStr, ino: INodeNo, entry: Persist) {
        if let (Some(parent), Some(classifier)) = (self.own_ino(), &self.classifier) {
            classifier.mark_ignored(ino, parent, name.to_owned(), entry);
        }
    }

    /// Writes the index line of the ignored entry `entry` about to be made
    /// at `name`, before it is made; an error means the create is refused,
    /// with the names it claimed given back. The result is for
    /// [`Self::unrecord_ahead`].
    fn record_ahead(&self, name: &OsStr, entry: &Persist) -> VfsResult<RecordedAhead> {
        let (Some(parent), Some(classifier)) = (self.own_ino(), &self.classifier) else {
            return Ok(RecordedAhead::default());
        };
        // A further name of a linked file that waits for `name` gives way
        // first: its bytes are set aside before its record is replaced.
        let claimed = match &self.overlay {
            Some(overlay) => self.claim_waiting(overlay, name),
            None => Vec::new(),
        };
        if let Err(error) = classifier.record_new(parent, &name.to_owned(), entry) {
            if let Some(overlay) = &self.overlay {
                overlay.restore_waiting(claimed);
            }
            return Err(index_error(&error));
        }
        Ok(RecordedAhead {
            written: true,
            claimed,
        })
    }

    /// The create whose line [`Self::record_ahead`] wrote failed: the line is
    /// taken back, or stays stale if that fails too, and the waiting names
    /// the create claimed come back.
    fn unrecord_ahead(&self, name: &OsStr, recorded: RecordedAhead) {
        if let (true, Some(parent), Some(classifier)) =
            (recorded.written, self.own_ino(), &self.classifier)
        {
            classifier.unrecord_new(parent, &name.to_owned());
        }
        if let Some(overlay) = &self.overlay {
            overlay.restore_waiting(recorded.claimed);
        }
    }

    /// Before a rename removes anything: an entry that needs index lines at
    /// `name` (an overlay entry that stays hidden there, or a tree directory
    /// that holds records) is refused here if the disk has no room for a
    /// line, so the refusal changes nothing, not even the target the rename
    /// replaces.
    fn check_index_room(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        let (_, base_kind) = self.before_change(context, name)?;
        let Some(classifier) = self.classifier.clone() else {
            return Ok(());
        };
        if self.records_move(context, &classifier, name, ino, kind, base_kind) {
            classifier
                .check_index_room()
                .map_err(|error| index_error(&error))?;
        }
        Ok(())
    }

    /// Whether a rename that gives the inode `ino` (of `kind`) the name `name`
    /// here records it in the overlay index (see `add_child_at`).
    fn records_move(
        &mut self,
        context: &FsContext<'_>,
        classifier: &Classifier,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        base_kind: Option<FileType>,
    ) -> bool {
        let is_dir = kind == FileType::Directory;
        if classifier.is_ignored_node(ino) {
            self.classify_new(context, name, is_dir, base_kind)
                || (is_dir && classifier.keeps_kids(ino))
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
    fn judge_partner(
        &mut self,
        context: &FsContext<'_>,
        overlay: &Overlay,
        name: &OsStr,
        ino: INodeNo,
    ) {
        let (Some(dir), Some(classifier)) = (self.own_ino(), self.classifier.clone()) else {
            return;
        };
        let Some(displaced) = classifier.displaced_by(ino, dir, &name.to_owned()) else {
            return;
        };
        let tracked = base_tracks(context, overlay, &displaced.from, displaced.is_dir);
        let ignored = tracked == Some(false)
            && (displaced.is_dir || !classifier.was_reported_as_file(&displaced.from))
            && displaced.from_name.to_str().is_some_and(|from_name| {
                classifier.classify_new(
                    displaced.from_dir,
                    from_name,
                    displaced.is_dir,
                    &clean_reader(context),
                )
            });
        classifier.note_partner(ino, ignored.then_some(displaced.from));
    }

    /// What [`Self::judge_partner`] said holds for one move only.
    fn forget_partner(&self, ino: INodeNo) {
        if let Some(classifier) = &self.classifier {
            classifier.note_partner(ino, None);
        }
    }

    /// A name of a linked overlay file moves only where it stays ignored, and
    /// never onto `.gitignore`; so does a directory holding such names, each
    /// at its new path (judged by the rules above the destination, the rule
    /// files inside the moved directory, which move with it, and the tree).
    /// A name counts as linked while another name of its file waits to be
    /// linked again, too. Anything else fails with `EXDEV`, before the
    /// rename removes anything, and `mv` copies instead. So a rename never
    /// puts a hard link on a tracked path or a visible one.
    fn check_links_move_in(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        let Some(overlay) = context.extensions.get::<Arc<Overlay>>().cloned() else {
            return Ok(());
        };
        let refused = || {
            VfsError::invalid_argument(
                "a hard-linked ignored file moves only to another ignored name",
            )
            .with_errno(libc::EXDEV)
        };
        if kind != FileType::Directory {
            // Linked: another name of it lives, or waits to be linked again
            // (a restart that could not read its directory).
            let waiting = overlay
                .classifier()
                .entry_of(ino)
                .is_some_and(|entry| overlay.bytes_shared(&entry));
            if overlay.classifier().name_count(ino) < 2 && !waiting {
                return Ok(());
            }
            let (_, base_kind) = self.before_change(context, name)?;
            if name == GITIGNORE_NAME || !self.classify_new(context, name, false, base_kind) {
                return Err(refused());
            }
            return Ok(());
        }
        let below = overlay.classifier().linked_names_below(ino);
        if below.is_empty() {
            return Ok(());
        }
        let (_, base_kind) = self.before_change(context, name)?;
        // Everything below an ignored directory is ignored.
        if self.classify_new(context, name, true, base_kind) {
            return Ok(());
        }
        let (Some(dir), Some(name)) = (self.own_ino(), name.to_str()) else {
            return Err(refused());
        };
        let Some(dir_path) = overlay.classifier().dir_path(dir) else {
            return Err(refused());
        };
        let reader = clean_reader(context);
        for linked in below {
            let moved = format!("{name}/{}", linked.rel);
            let full = crate::snapshot::join_path(&dir_path, &moved);
            if base_tracks(context, &overlay, &full, false) != Some(false) {
                return Err(refused());
            }
            // Under the rules above the destination and the rule files that
            // move with the directory.
            if overlay
                .classifier()
                .verdict_after_move(dir, name, &linked, &reader)
                != crate::classify::Verdict::Ignored
            {
                return Err(refused());
            }
        }
        Ok(())
    }

    /// Fails with `EEXIST` if `name` is taken. An ignored create asks this
    /// before it writes its line: the line replaces the record of whatever
    /// has that name, and taking it back would leave that entry with none.
    fn check_name_free(&self, name: &OsStr) -> VfsResult<()> {
        if self
            .hydrated()
            .is_some_and(|entries| entries.entry(name).is_some())
        {
            return Err(VfsError::already_exists(format!(
                "{} exists",
                name.to_string_lossy()
            )));
        }
        Ok(())
    }

    /// Creates the ignored file `name`: its index line first, then its (empty)
    /// bytes file, so that a line whose bytes are missing is one whose
    /// operation never completed, which a restart reads as nothing.
    #[allow(clippy::too_many_arguments)]
    fn mknod_ignored(
        &mut self,
        context: &FsContext<'_>,
        overlay: &Overlay,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        let bytes = overlay.new_ignored_path();
        let entry = Persist {
            kind: PersistKind::File {
                executable: perm & 0o111 != 0,
            },
            data: bytes
                .file_name()
                .map(|file| file.to_string_lossy().into_owned())
                .unwrap_or_default(),
            perm: Some(perm & 0o7777),
        };
        let recorded = self.record_ahead(name, &entry)?;
        if let Err(error) = std::fs::File::create_new(&bytes) {
            self.unrecord_ahead(name, recorded);
            return Err(VfsError::from(error));
        }
        let created = with_next_ignored_path(bytes.clone(), || {
            self.with_backend(context, |backend| {
                backend.mknod(context, name, ino, kind, perm, rdev)
            })
        });
        if created.is_err() {
            let _ = std::fs::remove_file(&bytes);
            self.unrecord_ahead(name, recorded);
        }
        created
    }

    fn is_root(&self) -> bool {
        self.base
            .as_ref()
            .is_some_and(|base| base.origin_path.is_empty())
    }

    /// Checks `name`, hydrates, and returns the overlay and what the base has
    /// under `name`, before a change.
    fn before_change(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<(Arc<Overlay>, Option<FileType>)> {
        utf8_name(name)?;
        if self.is_root() && name == MARKER_NAME {
            return Err(
                VfsError::permission_denied("the .jj marker is read-only").with_errno(libc::EPERM)
            );
        }
        let overlay = context.extensions.require::<Arc<Overlay>>()?.clone();
        let capture = self.base_kinds.is_none();
        self.need(name);
        let directory = self.ensure_hydrated(context)?;
        if capture {
            // Entries made from the overlay index are not in the base tree.
            let kinds = directory
                .entries()
                .into_iter()
                .filter(|(_, ino, _)| !overlay.classifier().is_ignored_node(*ino))
                .map(|(name, _, kind)| (name, kind))
                .collect();
            self.base_kinds = Some(kinds);
        }
        self.after_call(context);
        // Before anything changes: the tree's entry must not be replaced by a
        // call that takes the name for a free one.
        if let Some(error) = self.unfilled(name) {
            return Err(error);
        }
        let base_kind = match self.changes.get(name) {
            Some(change) => change.base_kind,
            None => self
                .base_kinds
                .as_ref()
                .and_then(|kinds| kinds.get(name).copied()),
        };
        Ok((overlay, base_kind))
    }

    /// `remove_child` and `remove_child_to_move`: `moving` when a rename
    /// gives the entry a name again.
    fn remove_entry(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        removal: Removal,
    ) -> VfsResult<INodeNo> {
        let (overlay, base_kind) = self.before_change(context, name)?;
        let ino = self.with_backend(context, |backend| backend.remove_child(context, name))?;
        if self
            .changes
            .get(name)
            .is_some_and(|change| change.generation == OVERLAY_GENERATION)
        {
            self.changes.remove(name);
        }
        // The classifier learns whether the entry is gone or only moving
        // (see `Classifier::removed`), also at a name the base tree has: by
        // path, an entry there can be ignored (in a renamed tracked
        // directory). Taking an overlay entry away is no change a snapshot
        // could report, unless the base had an entry there, whose removal
        // must stay reported.
        let ignored = overlay.classifier().is_ignored_node(ino);
        let moving = removal == Removal::Move;
        let classifier = overlay.classifier();
        let record_left = match removal {
            // Its record is the only copy of its target: it stays until the
            // name is given to another (`Classifier::name_replaced`), as a
            // rename refused before that gives the link its name back.
            Removal::Replace { .. } if classifier.keeps_link_record(ino) => false,
            Removal::Replace { by, kind }
                if self.classifier.clone().is_some_and(|classifier| {
                    self.records_move(context, &classifier, name, by, kind, base_kind)
                }) =>
            {
                classifier.replaced(ino, self.own_ino(), name)
            }
            Removal::Gone | Removal::Move | Removal::Replace { .. } => {
                classifier.removed(ino, self.own_ino(), name, moving);
                false
            }
        };
        if let Removal::Replace { .. } = removal {
            self.replaced = Some(Replaced {
                name: name.to_owned(),
                ino,
                record_left,
            });
        }
        // An ignored entry shows times at its path too, and `record` below
        // runs only for a change a snapshot could report.
        if moving && base_kind.is_some() {
            // A tree entry moving away takes its clean files and symlinks,
            // and those below it, with it: they must not record times for
            // the path they leave.
            self.forget_moved_times(&overlay, name);
        } else {
            self.forget_times(&overlay, name);
        }
        if base_kind.is_some() || !ignored {
            self.record(&overlay, name, base_kind);
        }
        overlay.add_orphan(ino);
        if name == GITIGNORE_NAME {
            self.stashed = None;
            self.sync_gitignore(context, true);
        }
        Ok(ino)
    }

    /// A new, renamed or removed entry at a tree path, of any class (tracked,
    /// or ignored and so no change to record): no older time recorded there,
    /// or below it, may come back (see `clean_times`).
    fn forget_times(&self, overlay: &Overlay, name: &OsStr) {
        if let Some(path) = self.tree_path(name) {
            overlay.clean_times().forget_tree(&path);
        }
    }

    /// [`Self::forget_times`] for a tree entry that a rename moves away.
    fn forget_moved_times(&self, overlay: &Overlay, name: &OsStr) {
        if let Some(path) = self.tree_path(name) {
            overlay.clean_times().forget_moved_tree(&path);
        }
    }

    fn tree_path(&self, name: &OsStr) -> Option<String> {
        let (base, name) = (self.base.as_ref()?, name.to_str()?);
        Some(if base.origin_path.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", base.origin_path)
        })
    }

    fn record(&mut self, overlay: &Overlay, name: &OsStr, base_kind: Option<FileType>) {
        self.forget_times(overlay, name);
        self.forget_own_time();
        let generation = overlay.record_mutation();
        self.changes.insert(
            name.to_owned(),
            EntryChange {
                generation,
                base_kind,
            },
        );
    }
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static FAIL_ADD_CHILD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FAIL_SYMLINK_BACKEND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Countdowns to the `add_child`, or the `remove_child_to_move`, that
    /// fails; negative for none.
    static FAIL_NTH_ADD_CHILD: std::cell::Cell<i64> = const { std::cell::Cell::new(-1) };
    static FAIL_NTH_MOVE_REMOVAL: std::cell::Cell<i64> = const { std::cell::Cell::new(-1) };
}

/// Makes every `add_child` on this thread fail while `fail` is set, so tests
/// can make a rename and its rollback fail.
#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn fail_add_child(fail: bool) {
    FAIL_ADD_CHILD.with(|cell| cell.set(fail));
}

/// Makes the backend refuse every `symlink` on this thread while `fail` is
/// set, after the `origins` line was written, so tests can check the line is
/// taken back.
#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn fail_symlink_backend(fail: bool) {
    FAIL_SYMLINK_BACKEND.with(|cell| cell.set(fail));
}

/// Makes the `n`-th next `add_child` on this thread fail (counting from 0),
/// or none if `n` is negative.
#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn fail_nth_add_child(n: i64) {
    FAIL_NTH_ADD_CHILD.with(|cell| cell.set(n));
}

/// The same for `remove_child_to_move`.
#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn fail_nth_move_removal(n: i64) {
    FAIL_NTH_MOVE_REMOVAL.with(|cell| cell.set(n));
}

#[cfg(feature = "test-hooks")]
fn trips(countdown: &'static std::thread::LocalKey<std::cell::Cell<i64>>) -> bool {
    countdown.with(|cell| {
        let left = cell.get();
        if left >= 0 {
            cell.set(left - 1);
        }
        left == 0
    })
}

impl DirectoryBackend for JjDirectory {
    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool> {
        let empty = self.with_backend(context, |backend| backend.is_empty(context))?;
        // An entry that cannot be read is there all the same.
        Ok(empty && self.missing.is_empty())
    }

    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        self.need(name);
        let found = self.with_backend(context, |backend| backend.lookup(context, name));
        if let Some(error) = self.unfilled(name) {
            return Err(error);
        }
        let mut found = found?;
        if name == GITIGNORE_NAME {
            match (&found.new_child, self.stashed.take()) {
                // The child this directory took out earlier to bind its rules.
                (None, Some((ino, child))) if ino == found.ino => found.new_child = Some(child),
                // A new entry replaced it: the stash is stale.
                _ => {}
            }
        }
        match &mut found.new_child {
            Some(NewChild::Directory(directory)) => {
                self.adopt_directory(name, found.ino, directory);
            }
            Some(NewChild::File(file)) => self.adopt_file(name, found.ino, file),
            _ => {}
        }
        Ok(found)
    }

    fn find_name_by_inode(&mut self, context: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString> {
        self.with_backend(context, |backend| backend.find_name_by_inode(context, ino))
    }

    fn get_children_count(&mut self, context: &FsContext<'_>) -> VfsResult<u64> {
        self.check_listing(context)?;
        self.with_backend(context, |backend| backend.get_children_count(context))
    }

    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        let added = self.add_child_at(context, name, ino, kind, false);
        self.forget_partner(ino);
        added
    }

    fn restore_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        let added = self.add_child_at(context, name, ino, kind, true);
        self.forget_partner(ino);
        added
    }

    fn remove_child(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        self.remove_entry(context, name, Removal::Gone)
    }

    fn remove_child_to_replace(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        by: INodeNo,
        kind: FileType,
    ) -> VfsResult<INodeNo> {
        self.remove_entry(context, name, Removal::Replace { by, kind })
    }

    fn remove_child_to_move(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<INodeNo> {
        #[cfg(feature = "test-hooks")]
        if trips(&FAIL_NTH_MOVE_REMOVAL) {
            return Err(
                VfsError::internal("a move's removal fails (test hook)").with_errno(libc::EIO)
            );
        }
        self.remove_entry(context, name, Removal::Move)
    }

    fn check_move_in(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        self.check_links_move_in(context, name, ino, kind)?;
        self.check_index_room(context, name, ino, kind)
    }

    /// A hard link: only between ignored names. The source must be an
    /// overlay file or symlink, and the new name one the classifier ignores
    /// here; then both names are the one overlay entry, with one bytes file,
    /// and the index records the new name before this returns. Anything else
    /// (a tracked or dirty source, a name that would be visible) fails with
    /// `EPERM`, as before hard links were supported, so no hard link ever
    /// spans the tracked and the ignored files.
    fn link_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        let refused = |why: &str| {
            VfsError::permission_denied(format!(
                "hard links are supported between ignored files only: {why}"
            ))
            .with_errno(libc::EPERM)
        };
        let (overlay, base_kind) = self.before_change(context, name)?;
        if self
            .hydrated()
            .is_some_and(|entries| entries.entry(name).is_some())
        {
            return Err(VfsError::already_exists(format!(
                "{} exists",
                name.to_string_lossy()
            )));
        }
        // An open file whose last name is gone (`link(2)`: `ENOENT`, not a
        // refusal of links: a caller such as cargo copies on `EPERM`).
        if matches!(kind, FileType::RegularFile | FileType::Symlink)
            && overlay.classifier().is_ignored_node(ino)
            && overlay.classifier().name_count(ino) == 0
        {
            return Err(
                VfsError::not_found_with_message("the file has no name left")
                    .with_errno(libc::ENOENT),
            );
        }
        if !matches!(kind, FileType::RegularFile | FileType::Symlink)
            || !overlay.classifier().can_link(ino)
        {
            return Err(refused("the source is not an ignored file"));
        }
        // A rule file decides what is ignored; it is never a hard link, and
        // never linked from: its directory's rules are bound to its inode,
        // which a split would leave with the other name.
        if name == GITIGNORE_NAME
            || overlay
                .classifier()
                .has_name(ino, OsStr::new(GITIGNORE_NAME))
        {
            return Err(refused("a .gitignore is never linked"));
        }
        let Some(parent) = self.own_ino() else {
            return Err(refused("the directory's place is not known yet"));
        };
        if !self.classify_new(context, name, false, base_kind) {
            return Err(refused("the new name would not be ignored"));
        }
        // A further name of a linked file that waits for `name` gives way
        // first, before the link's line replaces its record; a link that
        // fails gives it back.
        let claimed = self.claim_waiting(&overlay, name);
        // The line first: a link that cannot be recorded is refused, and one
        // that fails after its line takes the line back.
        if let Err(error) = overlay
            .classifier()
            .record_link(ino, parent, &name.to_owned())
        {
            overlay.restore_waiting(claimed);
            return Err(index_error(&error));
        }
        let linked = (|| {
            #[cfg(feature = "test-hooks")]
            if FAIL_ADD_CHILD.with(std::cell::Cell::get) {
                return Err(VfsError::internal("link fails (test hook)").with_errno(libc::EIO));
            }
            self.with_backend(context, |backend| {
                backend.add_child(context, name, ino, kind)
            })
        })();
        if let Err(error) = linked {
            overlay.classifier().unrecord_new(parent, &name.to_owned());
            overlay.restore_waiting(claimed);
            return Err(error);
        }
        overlay.classifier().add_link(ino, parent, name.to_owned());
        Ok(())
    }

    fn opendir(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.check_listing(context)?;
        self.with_backend(context, |backend| backend.opendir(context, flags))
    }

    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.check_listing(context)?;
        self.with_backend(context, |backend| {
            backend.readdir(context, directory_handle, offset, callback)
        })
    }

    fn releasedir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
    ) -> VfsResult<()> {
        self.with_backend(context, |backend| {
            backend.releasedir(context, directory_handle)
        })
    }

    /// Makes the `origins` lines of symlinks made so far durable, which is
    /// what POSIX promises a new symlink after an fsync of its directory. A
    /// failure (`EIO`, `ENOSPC`) goes back to the caller.
    fn fsyncdir(
        &mut self,
        context: &FsContext<'_>,
        _directory_handle: FileHandle,
        _datasync: bool,
    ) -> VfsResult<()> {
        let overlay = context.extensions.require::<Arc<Overlay>>()?.clone();
        overlay.sync_origins().map_err(|error| {
            tracing::warn!("cannot sync the origins file: {error}");
            VfsError::from(error)
        })
    }

    fn mknod(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        let (overlay, base_kind) = self.before_change(context, name)?;
        let ignored = self.classify_new(context, name, false, base_kind);
        if ignored {
            self.check_name_free(name)?;
        }
        let mut file = if ignored {
            self.mknod_ignored(context, &overlay, name, ino, kind, perm, rdev)?
        } else {
            self.with_backend(context, |backend| {
                backend.mknod(context, name, ino, kind, perm, rdev)
            })?
        };
        self.claim_waiting(&overlay, name);
        if ignored {
            let entry = persist_of_file(&mut file, perm);
            self.forget_times(&overlay, name);
            self.record_ignored(name, ino, entry);
        } else {
            self.record(&overlay, name, base_kind);
        }
        self.adopt_file(name, ino, &mut file);
        if name == GITIGNORE_NAME {
            self.sync_gitignore(context, true);
        }
        Ok(file)
    }

    fn mkdir(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        let (overlay, base_kind) = self.before_change(context, name)?;
        let ignored = self.classify_new(context, name, true, base_kind);
        if ignored {
            self.check_name_free(name)?;
        }
        let dir = Persist {
            kind: PersistKind::Dir,
            data: String::new(),
            perm: Some(perm & 0o7777),
        };
        // The index line first: with it on disk the directory survives a
        // restart, and without it the create is refused.
        let recorded = if ignored {
            self.record_ahead(name, &dir)?
        } else {
            RecordedAhead::default()
        };
        let mut directory =
            match self.with_backend(context, |backend| backend.mkdir(context, name, ino, perm)) {
                Ok(directory) => directory,
                Err(error) => {
                    self.unrecord_ahead(name, recorded);
                    return Err(error);
                }
            };
        self.claim_waiting(&overlay, name);
        self.adopt_directory(name, ino, &mut directory);
        if ignored {
            self.forget_times(&overlay, name);
            self.record_ignored(name, ino, dir);
        } else {
            self.record(&overlay, name, base_kind);
        }
        Ok(directory)
    }

    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        let (overlay, base_kind) = self.before_change(context, name)?;
        let ignored = self.classify_new(context, name, false, base_kind);
        // Before any line is written: `ln -s T existing` is `EEXIST`, even
        // when `origins` cannot be written, and leaves no line behind.
        self.check_name_free(name)?;
        let class = if ignored {
            NextClass::Ignored
        } else {
            NextClass::Dirty
        };
        let link = Persist {
            kind: PersistKind::Symlink,
            data: target.to_string_lossy().into_owned(),
            perm: None,
        };
        // The index line first; see `mkdir`.
        let recorded = if ignored {
            self.record_ahead(name, &link)?
        } else {
            RecordedAhead::default()
        };
        // The `origins` line of a symlink no walk has seen, first as well: if
        // it cannot be written the symlink is refused, and nothing is made.
        // The store stays locked, so the backend gives the symlink this
        // generation.
        let generation = overlay.next_generation();
        let noted = if ignored {
            None
        } else {
            match self.note_symlink(&overlay, name, target, generation) {
                Ok(noted) => Some(noted),
                Err(error) => {
                    self.unrecord_ahead(name, recorded);
                    return Err(error);
                }
            }
        };
        let created = with_next_class(class, || {
            #[cfg(feature = "test-hooks")]
            if FAIL_SYMLINK_BACKEND.with(std::cell::Cell::get) {
                return Err(VfsError::internal("symlink fails (test hook)").with_errno(libc::EIO));
            }
            self.with_backend(context, |backend| {
                backend.symlink(context, name, ino, target)
            })
        });
        let symlink = match created {
            Ok(symlink) => symlink,
            Err(error) => {
                if let Some(noted) = noted {
                    overlay.unnote_symlink(noted);
                }
                self.unrecord_ahead(name, recorded);
                return Err(error);
            }
        };
        self.claim_waiting(&overlay, name);
        if ignored {
            self.forget_times(&overlay, name);
            self.record_ignored(name, ino, link);
        } else {
            self.record(&overlay, name, base_kind);
        }
        if name == GITIGNORE_NAME {
            self.sync_gitignore(context, true);
        }
        Ok(symlink)
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        // A stat needs no tree: it works even while reading the tree fails.
        self.load_time(context);
        self.forget_transient_failure(context);
        if self.read_failed() {
            return Ok(self.not_hydrated_attr);
        }
        self.with_backend(context, |backend| backend.getattr(context))
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        // An overlay directory keeps its mode over a restart: the line is
        // written first, and a chmod whose line cannot be written is refused.
        let recorded = match (perm, self.own_ino(), &self.classifier) {
            (Some(perm), Some(ino), Some(classifier)) => {
                classifier
                    .record_perm(ino, perm & 0o7777)
                    .map_err(|error| index_error(&error))?;
                Some((ino, perm & 0o7777, Arc::clone(classifier)))
            }
            _ => None,
        };
        let attr = match self.with_backend(context, |backend| {
            backend.setattr(context, size, atime, mtime, ctime, perm)
        }) {
            Ok(attr) => attr,
            Err(error) => {
                if let Some((ino, _, classifier)) = &recorded {
                    classifier.unrecord_perm(*ino);
                }
                return Err(error);
            }
        };
        if let Some((ino, perm, classifier)) = recorded {
            classifier.set_perm(ino, perm);
        }
        Ok(attr)
    }

    fn get_digest(&mut self, context: &FsContext<'_>) -> VfsResult<String> {
        self.check_listing(context)?;
        self.with_backend(context, |backend| backend.get_digest(context))
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

/// Adds to `directory`, the one at mount path `dir_path` (inode `parent`), the
/// entries the overlay index holds there, as overlay entries. A file whose name
/// the tree has too is returned in `modified` (it shows as a change to the
/// tracked file); any other kind of clash sets the bytes aside in `lost-` (a
/// directory the tree also has keeps its ignored children, which its own
/// hydration adds).
#[allow(clippy::too_many_arguments)]
fn restore_overlay(
    overlay: &Arc<Overlay>,
    allocator: &core_vfs_reimpl::inode_store::InodeAllocator,
    directory: &mut VirtualDirectory,
    dir_path: &str,
    parent: INodeNo,
    in_tree: &BTreeMap<String, bool>,
    at_root: bool,
    attr: BackendAttr,
    modified: &mut Vec<(String, Persist)>,
) -> VfsResult<()> {
    let taken = overlay.take_restored_children(dir_path);
    overlay.test_point("restore:taken");
    for (name, entry) in taken {
        let path = if at_root {
            name.clone()
        } else {
            format!("{dir_path}/{name}")
        };
        let reserved = at_root && name == MARKER_NAME;
        // A name of a file with hard links (another record names its bytes):
        // where the tree has an entry, the tree wins and the other names keep
        // the bytes.
        let shared = overlay.bytes_shared(&entry);
        match in_tree.get(&name) {
            Some(true) if entry.kind == PersistKind::Dir => continue,
            Some(_) if shared => {
                overlay.classifier().forget_record(&path, &entry);
                continue;
            }
            Some(false) if matches!(entry.kind, PersistKind::File { .. }) => {
                modified.push((name, entry));
                continue;
            }
            Some(_) => {
                overlay.lose_restored(&path, &entry);
                continue;
            }
            None if reserved => {
                overlay.lose_restored(&path, &entry);
                continue;
            }
            None => {}
        }
        if shared && overlay.link_inode(&entry).is_some() {
            // The file has an inode already, under another name: this name
            // joins it, under the store lock (`snapshot::restore_links`).
            overlay.defer_link(dir_path, name, entry);
            continue;
        }
        let ino = allocator.next_for_workspace(None);
        if shared {
            overlay.set_link_inode(&entry, ino);
        }
        let (kind, child) = match &entry.kind {
            PersistKind::File { executable } => {
                let mut file = JjFile::restored_overlay(
                    overlay.restored_data_path(&entry),
                    *executable,
                    entry.perm,
                    ino,
                    overlay.lost_dir(),
                    overlay.lent_before_start(),
                );
                file.own_bytes_by(overlay.classifier_handle());
                (FileType::RegularFile, NewChild::File(Box::new(file)))
            }
            PersistKind::Symlink => (
                FileType::Symlink,
                NewChild::Symlink(Box::new(JjSymlink::local(
                    entry.data.clone(),
                    OVERLAY_GENERATION,
                ))),
            ),
            PersistKind::Dir => {
                let attr = BackendAttr {
                    perm: entry.perm.unwrap_or(attr.perm),
                    ..attr
                };
                let mut local = JjDirectory::local(attr);
                local.bind(ino, overlay);
                overlay.classifier().restore_ignored(
                    ino,
                    parent,
                    OsString::from(&name),
                    entry.clone(),
                );
                if let Some(entries) = local.hydrated_mut() {
                    restore_overlay(
                        overlay,
                        allocator,
                        entries,
                        &path,
                        ino,
                        &BTreeMap::new(),
                        false,
                        attr,
                        modified,
                    )?;
                    note_gitignore(overlay, ino, entries);
                }
                directory.insert_new_child(
                    OsString::from(name),
                    ino,
                    FileType::Directory,
                    NewChild::Directory(Box::new(local)),
                )?;
                continue;
            }
        };
        overlay
            .classifier()
            .restore_ignored(ino, parent, OsString::from(&name), entry);
        directory.insert_new_child(OsString::from(name), ino, kind, child)?;
    }
    // Entries the index holds in directories that are neither in the tree nor
    // recorded as ignored (a tracked directory a checkout removed, or one the
    // restart's tree lacks): the directory comes back as an ordinary one, with
    // them, as stock jj keeps a directory that holds ignored files. A tree
    // directory keeps its entries pending for its own hydration; where the
    // tree has a file, they are set aside.
    for name in overlay.pending_subdirs(dir_path) {
        let path = if at_root {
            name.clone()
        } else {
            format!("{dir_path}/{name}")
        };
        match in_tree.get(&name) {
            Some(true) => continue,
            Some(false) => {
                overlay.lose_below(&path);
                continue;
            }
            None => {}
        }
        if directory.entry(OsStr::new(&name)).is_some() {
            continue;
        }
        let ino = allocator.next_for_workspace(None);
        let mut local = JjDirectory::local(attr);
        local.bind(ino, overlay);
        overlay
            .classifier()
            .link_dir(ino, parent, OsString::from(&name));
        if let Some(entries) = local.hydrated_mut() {
            restore_overlay(
                overlay,
                allocator,
                entries,
                &path,
                ino,
                &BTreeMap::new(),
                false,
                attr,
                modified,
            )?;
            note_gitignore(overlay, ino, entries);
        }
        directory.insert_new_child(
            OsString::from(name),
            ino,
            FileType::Directory,
            NewChild::Directory(Box::new(local)),
        )?;
    }
    Ok(())
}

/// Tells the classifier where the restored directory `ino` keeps its
/// `.gitignore`, from the entries just built. Without it the directory's rules
/// would be unknown until a call reaches it, and a re-evaluation before then
/// would read them as absent.
fn note_gitignore(overlay: &Overlay, ino: INodeNo, entries: &VirtualDirectory) {
    let slot = entries
        .entry(OsStr::new(GITIGNORE_NAME))
        .filter(|(_, kind)| *kind == FileType::RegularFile)
        .map(|(file, _)| file);
    overlay.classifier().set_dir_gitignore(ino, slot);
}

impl JjDirectory {
    /// `add_child`, or with `rollback` the `restore_child` of a failed rename.
    fn add_child_at(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        rollback: bool,
    ) -> VfsResult<()> {
        // Taken before anything can return, so it never outlives its rename.
        // A rollback gives the old entry its name back: nothing was replaced.
        let replaced = (self.replaced.take()).filter(|old| !rollback && old.name == name);
        #[cfg(feature = "test-hooks")]
        if FAIL_ADD_CHILD.with(std::cell::Cell::get) || trips(&FAIL_NTH_ADD_CHILD) {
            return Err(VfsError::internal("add_child fails (test hook)").with_errno(libc::EIO));
        }
        if name == GITIGNORE_NAME
            && self
                .classifier
                .as_ref()
                .is_some_and(|classifier| classifier.is_held(ino))
        {
            // Writes the kernel makes straight to the file would never reach
            // the classifier, which must see every change of a rule file.
            // This is the only guard: `Classifier::hold` refuses a file that
            // is named `.gitignore`, so a held file never is one, and without
            // this refusal a rename could make one of it.
            return Err(VfsError::failed_precondition(
                "a file the kernel writes to directly cannot become a .gitignore; close it first",
            )
            .with_errno(libc::EBUSY));
        }
        let (overlay, base_kind) = self.before_change(context, name)?;
        self.forget_times(&overlay, name);
        let was_overlay = overlay.classifier().is_ignored_node(ino);
        let is_dir = kind == FileType::Directory;
        // Whether an overlay entry stays hidden here: only if its new path
        // is ignored too.
        let stays_hidden = was_overlay && self.classify_new(context, name, is_dir, base_kind);
        // `check_move_in` refused every move of a linked name to where it
        // would not stay ignored before anything was removed; this is a
        // backstop for the rename's source only (its first half took the
        // name, so an overlay entry with a name left is a linked one). A
        // rollback (back to where its records are, or a target the same
        // rename removed) is never refused, whatever the rules say by now.
        let returning = self
            .own_ino()
            .is_some_and(|dir| overlay.classifier().returns_to_its_records(ino, dir, name));
        if was_overlay
            && !returning
            && overlay.classifier().is_moving(ino)
            && overlay.classifier().name_count(ino) > 0
            && (!stays_hidden || name == GITIGNORE_NAME)
        {
            return Err(VfsError::invalid_argument(
                "a hard-linked ignored file moves only to another ignored name",
            )
            .with_errno(libc::EXDEV));
        }
        // The index lines of the move are written first: a rename whose
        // lines cannot be written is refused, and nothing has moved. An
        // overlay entry that goes to a visible name leaves the index instead
        // (a removal), so it needs no room, unless it is a directory that
        // keeps overlay entries below it.
        // A further name of a linked file that waits for `name` gives way
        // first, as for a new entry: the move's lines replace its record, so
        // they must find it gone (and its file's bytes set aside, if it was
        // the file's last name) rather than count it as a name of the moved
        // file. A rename that fails after all gives it back.
        let claimed = self.claim_waiting(&overlay, name);
        self.judge_partner(context, &overlay, name, ino);
        let mut prepared = false;
        if let (Some(parent), Some(classifier)) = (self.own_ino(), self.classifier.clone()) {
            // A directory that keeps overlay entries below it moves out of
            // the index's way too: its record stays, at the new path.
            let keeps_kids = was_overlay && is_dir && classifier.keeps_kids(ino);
            // A rollback is never refused: the target a refused rename took
            // away gets its name back, and its line is queued like any line
            // that frees or restores what was there (`move_ignored`).
            if (stays_hidden || keeps_kids) && !classifier.was_removed_for_good(ino) {
                if let Err(error) = classifier.record_move(ino, parent, &name.to_owned(), rollback)
                {
                    overlay.restore_waiting(claimed);
                    return Err(index_error(&error));
                }
                prepared = true;
            } else if is_dir
                && !was_overlay
                && let Some(old) = classifier.peek_moving_dir(ino)
                && classifier.holds_records_at_or_below(&old)
            {
                if let Err(error) =
                    classifier.record_dir_move(&old, ino, parent, &name.to_owned(), rollback)
                {
                    overlay.restore_waiting(claimed);
                    return Err(index_error(&error));
                }
                prepared = true;
            }
        }
        // An ignored symlink that moves to a visible name becomes a change no
        // walk has seen, and has no staging file: its `origins` line is
        // written first, as `symlink` does, and a rename whose line cannot be
        // written is refused with nothing moved. A rollback is never refused.
        let mut noted = None;
        if was_overlay
            && !stays_hidden
            && !rollback
            && kind == FileType::Symlink
            && let Some(Persist {
                kind: PersistKind::Symlink,
                data,
                ..
            }) = overlay.classifier().entry_of(ino)
        {
            let generation = overlay.next_generation();
            match self.note_symlink(&overlay, name, OsStr::new(&data), generation) {
                Ok(line) => noted = Some(line),
                Err(error) => {
                    overlay.restore_waiting(claimed);
                    return Err(error);
                }
            }
        }
        if let Err(error) = self.with_backend(context, |backend| {
            backend.add_child(context, name, ino, kind)
        }) {
            if let Some(noted) = noted {
                overlay.unnote_symlink(noted);
            }
            if prepared {
                overlay.classifier().abandon_move(ino);
            }
            overlay.restore_waiting(claimed);
            return Err(error);
        }
        // The name is replaced for good. The records of the old entry go,
        // whatever was decided when it was removed: the rules may have changed
        // since (this rename can take a `.gitignore` away), so a record left
        // for a line that was not written goes too.
        if let Some(replaced) = replaced
            && let (Some(parent), Some(classifier)) = (self.own_ino(), &self.classifier)
        {
            let left = replaced.record_left && !prepared;
            classifier.name_replaced(parent, &name.to_owned(), replaced.ino, left, prepared);
        }
        let mut old_path = None;
        if is_dir && let (Some(parent), Some(classifier)) = (self.own_ino(), &self.classifier) {
            // Where its records were when the rename took its name (set aside
            // since, by an exchange, maybe); none when it had none. An overlay
            // entry's move is the classifier's (below).
            if !was_overlay {
                old_path = classifier.take_moving_dir(ino);
            }
            classifier.link_dir(ino, parent, name.to_owned());
        }
        if was_overlay {
            // An overlay entry moved here. It stays hidden only if its new
            // path is ignored too; otherwise it becomes a normal entry (what
            // is below it is classified on its own at the next snapshot), and
            // the change below records it.
            let hidden = self.classify_new(context, name, is_dir, base_kind);
            if let Some(parent) = self.own_ino() {
                overlay.note_ignored_moved(ino, parent, name.to_owned(), !hidden);
            }
            if hidden {
                return Ok(());
            }
            if overlay.classifier().name_count(ino) > 1 {
                // A linked name put back by a rollback while the rules no
                // longer ignore it: hidden, as it was, until the next
                // snapshot splits it off.
                overlay.classifier().mark_rules_changed();
                return Ok(());
            }
            if !overlay.classifier().unmark(ino) {
                // The kernel writes to this file directly: it stays an
                // overlay entry, hidden, until its last handle is released,
                // which announces it. No change is recorded now; the walk
                // reports it where it stands once it is a normal entry.
                return Ok(());
            }
        } else if let Some(old) = old_path {
            // Overlay entries below a directory that moves move with it.
            overlay.note_dir_moved(&old, ino);
        }
        self.record(&overlay, name, base_kind);
        if name == GITIGNORE_NAME {
            self.sync_gitignore(context, true);
        }
        Ok(())
    }
}
