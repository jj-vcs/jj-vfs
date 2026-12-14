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
//!   ([`JjDirectory::read_failed`]), and `getattr` answers for it as for an
//!   unread directory, since a stat needs no tree.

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
use crate::classify::Classifier;
use crate::classify::GITIGNORE_NAME;
use crate::classify::NextClass;
use crate::classify::OVERLAY_GENERATION;
use crate::classify::base_tracks;
use crate::classify::clean_reader;
use crate::classify::with_next_class;
use crate::marker::MARKER_NAME;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;

/// How long a transiently failed read of a tree is returned from the cache
/// before the next call reads the tree again.
pub const RETRY_PAUSE: Duration = Duration::from_secs(1);

type TreeBackend = HydratingDirectoryBackend<JjNotHydrated, VirtualDirectory, JjHydrator>;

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
    /// the next call adds the tree's entry.
    missing: BTreeSet<OsString>,
    /// Whether the classifier knows where this directory's `.gitignore` is.
    gitignore_synced: bool,
    /// The `.gitignore` child, taken from the hydrated entries to bind its
    /// rule cell before vfs_core has seen it; the next `lookup` returns it.
    stashed: Option<(INodeNo, NewChild)>,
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
            gitignore_synced: false,
            stashed: None,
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
            gitignore_synced: false,
            stashed: None,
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
        self.forget_transient_failure(context);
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

    /// Sets a new base and the changes relative to it, after checkout merged
    /// the entries. `base_kinds` lists the new base's entries.
    pub fn rebase(
        &mut self,
        base: Option<JjNotHydrated>,
        base_kinds: BTreeMap<OsString, FileType>,
        changes: BTreeMap<OsString, EntryChange>,
    ) {
        self.base = base;
        self.base_kinds = Some(base_kinds);
        // A checkout keeps an overlay entry with a generation no counter
        // value reaches, and records it here; the record must not outlive the
        // entry (it would hide a later committed file of that name), so it is
        // dropped: an overlay entry needs no record.
        self.changes = changes
            .into_iter()
            .filter(|(_, change)| change.generation != OVERLAY_GENERATION)
            .collect();
        self.untrack_collisions();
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
        if transient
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

    /// Runs `call` on the wrapped backend: first retries a transient failure
    /// whose pause is over, then stamps a read that failed during `call` with
    /// the time it returned, so the pause counts from there even when the
    /// call waited out a long deadline.
    fn with_backend<T>(
        &mut self,
        context: &FsContext<'_>,
        call: impl FnOnce(&mut dyn DirectoryBackend) -> VfsResult<T>,
    ) -> VfsResult<T> {
        self.forget_transient_failure(context);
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
        let attr = self.not_hydrated_attr;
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
            let file =
                JjFile::new_empty(overlay.restored_data_path(&entry), generation, executable);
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
                    overlay.classifier().forget_path(&entry_path);
                }
            }
        }
    }

    /// Adds the tree's entries that an overlay entry of another kind
    /// displaced at a checkout, now that a call has a context to read them.
    fn fill_missing(&mut self, context: &FsContext<'_>) {
        if self.missing.is_empty() {
            return;
        }
        let (Some(base), Some(cas), Some(workspace), Some(allocator)) = (
            self.base.clone(),
            context.extensions.get::<Arc<dyn crate::cas::CasClient>>(),
            context.extensions.get::<crate::cas::WorkspaceRef>(),
            context
                .extensions
                .get::<core_vfs_reimpl::inode_store::InodeAllocator>(),
        ) else {
            return;
        };
        let mut wanted = std::mem::take(&mut self.missing);
        let attr = self.not_hydrated_attr;
        let mut page_token = String::new();
        loop {
            let Ok(page) = context.block_on(cas.read_tree(
                workspace,
                &base.origin_path,
                &base.tree_id,
                &page_token,
                0,
            )) else {
                self.missing = wanted;
                return;
            };
            for entry in page.entries {
                let name = OsString::from(&entry.name);
                if !wanted.remove(&name) {
                    continue;
                }
                let origin = if base.origin_path.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{}/{}", base.origin_path, entry.name)
                };
                let (kind, child) = super::tree_child(entry.kind, origin, attr);
                let Some(directory) = self.hydrated_mut() else {
                    return;
                };
                if let Err(error) = directory.insert_new_child(
                    name,
                    allocator.next_for_workspace(None),
                    kind,
                    child,
                ) {
                    tracing::error!("cannot add a tree entry after a checkout: {error}");
                }
            }
            match page.next_page_token {
                Some(token) if !token.is_empty() && token != page_token => page_token = token,
                _ => break,
            }
        }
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
    fn untrack_collisions(&mut self) {
        let (Some(classifier), Some(overlay)) = (self.classifier.clone(), self.overlay.clone())
        else {
            return;
        };
        // Entries the index holds below directories the tree lacks now are
        // brought back (as directories of their own) by the next call.
        if overlay.has_restored_pending() {
            self.restored_injected = false;
        }
        if !classifier.has_ignored() {
            return;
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
            return;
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
            if *base_kind != kind {
                clashes.push((name, ino));
            } else {
                classifier.unmark(ino);
            }
        }
        for (name, ino) in clashes {
            overlay.lose_taken(&classifier.take_subtree(ino));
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

    /// Records an ignored entry: it is an overlay entry, and the directory
    /// records no change and takes no generation.
    fn record_ignored(&self, name: &OsStr, ino: INodeNo, entry: Persist) {
        if let (Some(parent), Some(classifier)) = (self.own_ino(), &self.classifier) {
            classifier.mark_ignored(ino, parent, name.to_owned(), entry);
        }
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
        moving: bool,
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
        overlay.classifier().removed(ino, moving);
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

    fn record(&mut self, overlay: &Overlay, name: &OsStr, base_kind: Option<FileType>) {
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
        self.with_backend(context, |backend| backend.is_empty(context))
    }

    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        let mut found = self.with_backend(context, |backend| backend.lookup(context, name))?;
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
        self.with_backend(context, |backend| backend.get_children_count(context))
    }

    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        #[cfg(feature = "test-hooks")]
        if FAIL_ADD_CHILD.with(std::cell::Cell::get) || trips(&FAIL_NTH_ADD_CHILD) {
            return Err(VfsError::internal("add_child fails (test hook)").with_errno(libc::EIO));
        }
        let (overlay, base_kind) = self.before_change(context, name)?;
        let was_overlay = overlay.classifier().is_ignored_node(ino);
        self.with_backend(context, |backend| {
            backend.add_child(context, name, ino, kind)
        })?;
        let is_dir = kind == FileType::Directory;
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
            if let Some(parent) = self.own_ino() {
                overlay.note_ignored_moved(ino, parent, name.to_owned());
            }
            if self.classify_new(context, name, is_dir, base_kind) {
                return Ok(());
            }
            overlay.classifier().unmark(ino);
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

    fn remove_child(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        self.remove_entry(context, name, false)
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
        self.remove_entry(context, name, true)
    }

    fn opendir(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.with_backend(context, |backend| backend.opendir(context, flags))
    }

    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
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
        let class = if ignored {
            NextClass::Ignored
        } else {
            NextClass::Dirty
        };
        let mut file = with_next_class(class, || {
            self.with_backend(context, |backend| {
                backend.mknod(context, name, ino, kind, perm, rdev)
            })
        })?;
        if ignored {
            self.record_ignored(name, ino, persist_of_file(&mut file, perm));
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
        let mut directory =
            self.with_backend(context, |backend| backend.mkdir(context, name, ino, perm))?;
        self.adopt_directory(name, ino, &mut directory);
        if ignored {
            let dir = Persist {
                kind: PersistKind::Dir,
                data: String::new(),
                perm: None,
            };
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
        let class = if ignored {
            NextClass::Ignored
        } else {
            NextClass::Dirty
        };
        let symlink = with_next_class(class, || {
            self.with_backend(context, |backend| {
                backend.symlink(context, name, ino, target)
            })
        })?;
        if ignored {
            let link = Persist {
                kind: PersistKind::Symlink,
                data: target.to_string_lossy().into_owned(),
                perm: None,
            };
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
        self.with_backend(context, |backend| {
            backend.setattr(context, size, atime, mtime, ctime, perm)
        })
    }

    fn get_digest(&mut self, context: &FsContext<'_>) -> VfsResult<String> {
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
        match in_tree.get(&name) {
            Some(true) if entry.kind == PersistKind::Dir => continue,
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
        let ino = allocator.next_for_workspace(None);
        let (kind, child) = match &entry.kind {
            PersistKind::File { executable } => {
                let file = JjFile::restored_overlay(
                    overlay.restored_data_path(&entry),
                    *executable,
                    entry.perm,
                    ino,
                );
                let mut file = file;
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
