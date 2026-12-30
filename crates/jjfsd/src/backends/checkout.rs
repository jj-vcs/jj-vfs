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

//! The part of a checkout that works on the inode store of `core_vfs_reimpl`:
//! locking it, reading trees under the lock, handing its nodes to the merge in
//! [`crate::checkout`], and telling the kernel. And the [`ControlHandler`] that
//! `jjfsd` serves.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::inode::Inode;
use core_vfs_reimpl::inode::InodeKind;
use core_vfs_reimpl::locking::LockedInodes;
use core_vfs_reimpl::locking::lock_all;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::vfs_core::VfsCore;

use super::jj_directory::JjDirectory;
use super::locked::LockedNodes;
use super::snapshot::count_and_record_changes;
use super::snapshot::has_changes;
use crate::cas::CasClient;
use crate::cas::PageTokens;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::checkout::Invalidations;
use crate::checkout::Merge;
use crate::checkout::TreeEntries;
use crate::checkout::TreeSource;
use crate::checkout::Unfinished;
use crate::checkout::paths_to_keep;
use crate::control::ControlFailure;
use crate::control::ControlHandler;
use crate::control::SnapshotOutcome;
use crate::overlay::Overlay;
use crate::read_only::WriteGate;
use crate::settling::CountsChanges;
use crate::settling::NextStart;
use crate::snapshot::ChangesLeft;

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

impl CountsChanges for JjControlHandler {
    fn changes_left(&self) -> VfsResult<Option<ChangesLeft>> {
        JjControlHandler::changes_left(self).map(Some)
    }

    fn at_the_next_start(&self) -> NextStart {
        NextStart::MovesThem
    }
}

impl ControlHandler for JjControlHandler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        let outcome =
            super::snapshot::snapshot(&self.fs, &self.overlay, &*self.cas, &self.workspace);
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

/// Swaps the workspace served by `fs` to `root_tree_id` (see
/// [`crate::checkout`]).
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

/// [`checkout`] that also keeps `keep_paths` (see [`crate::checkout`]).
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
    let keep_paths = paths_to_keep(keep_paths);
    overlay.start_checkout(root_tree_id);
    // Every way out but success, a panic included, ends the phase.
    let mut unfinished = Unfinished::new(overlay);
    let invalidations = {
        let mut locked = lock_all(fs.store()).map_err(internal)?;
        let held = overlay.hold_store_for_checkout();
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
        let mut nodes = LockedNodes::new(&mut locked, &context, owner);
        let mut source = DaemonTrees {
            context: &context,
            cas,
            workspace,
        };
        let mut merge = Merge::new(&mut nodes, &mut source, overlay, keep, &keep_paths);
        // First read every tree the merge needs, then change things.
        if !merge.prepare(root_tree_id).map_err(internal)? {
            return Err(ControlFailure::Internal(
                "a tree of the new root is not known".to_owned(),
            ));
        }
        // A shutdown that no longer waits for this answer: retiring now
        // would delete staging files that no published operation holds.
        if !overlay.begin_checkout() {
            return Err(ControlFailure::Internal(
                "jjfsd is shutting down and no longer applies checkouts".to_owned(),
            ));
        }
        // Taken only once the reads succeeded, so a failed checkout keeps
        // them for the next one.
        let uploads = overlay.take_uploads();
        unfinished.applying();
        let applied = merge.publish(root_tree_id, uploads);
        let invalidations = merge.take_invalidations();
        // Releases the borrow of `locked`, and deletes unused kept copies.
        drop(merge);
        if let Err(error) = applied {
            // What changed before the failure must reach the kernel too.
            drop(held);
            drop(locked);
            invalidations.send(fs);
            return Err(internal(error));
        }
        overlay.set_root_tree_id(root_tree_id.clone());
        overlay.classifier().checkout_applied(keep);
        overlay.end_checkout(keep);
        unfinished.done();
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

impl Invalidations {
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

/// The trees of jj-daemon, waited for.
struct DaemonTrees<'c> {
    context: &'c FsContext<'c>,
    cas: &'c dyn CasClient,
    workspace: &'c WorkspaceRef,
}

impl TreeSource for DaemonTrees<'_> {
    fn entries(&mut self, path: &str, tree_id: &TreeId) -> VfsResult<Option<TreeEntries>> {
        let mut entries = BTreeMap::new();
        let mut tokens = PageTokens::default();
        loop {
            let page = self.context.block_on(self.cas.read_tree(
                self.workspace,
                path,
                tree_id,
                tokens.current(),
                0,
            ))?;
            let more = tokens
                .advance(&page)
                .map_err(|bad| VfsError::eio(format!("ReadTree of {path} {bad}")))?;
            entries.extend(
                page.entries
                    .into_iter()
                    .map(|entry| (entry.name, entry.kind)),
            );
            if !more {
                break;
            }
        }
        Ok(Some(entries))
    }
}
