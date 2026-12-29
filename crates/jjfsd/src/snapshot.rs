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

//! The snapshot walk (C-A, "Snapshot semantics"). Owner: package A6.
//!
//! * Walks the overlay from the root. The paths of the changed entries come
//!   from the walk (the current mount paths), not from the backends, whose
//!   recorded path is only their origin path for reads (see `cas`).
//! * The walk and the re-evaluation of the ignored entries before it ([`walk`],
//!   [`reclassify`]) reach the nodes through [`Nodes`], so they do not depend
//!   on the dispatcher. The rest of this module is the snapshot of a workspace
//!   that `core_vfs_reimpl` serves.
//! * Skips a directory that is not hydrated: an unhydrated subtree has no
//!   changes. A locally created directory has no base tree.
//! * Directory changes come from each directory's changed names (the generation
//!   of the last change and what the base had there): core's backends never
//!   learn their inode number, so a side table keyed by inode could not be kept
//!   up to date. A name without a change still names its base entry, whose node
//!   the walk visits for dirty files below it.
//! * Skips overlay files and symlinks (ignored entries, see `classify`)
//!   wherever it meets them, in the changed names and below them, but still
//!   walks overlay directories, since a dirty entry can be renamed into one; an
//!   entry that stopped being one (a rename or a rule change made it normal) is
//!   reported and takes a real generation, since a checkout keeps only what has
//!   one above its threshold. A dirty file or symlink that the rules ignore
//!   where it is now (a rename or a rule change came after its create), and
//!   that neither the base tree nor a snapshot since the last checkout holds,
//!   moves into the overlay instead of being reported, as stock jj leaves it
//!   untracked. At the start of a snapshot, a change to a rule file makes the
//!   classifier re-evaluate the overlay entries first (after making those a
//!   restart left waiting for their directory's hydration), so what no longer
//!   matches is in this snapshot.
//! * Before the re-evaluation, names of linked overlay files a restart left
//!   waiting are linked (`restore_links`); after it, a name of a linked file
//!   that the rules show now is split off as a file of its own (a copy of the
//!   bytes, a real generation), so it is reported and the others stay hidden. A
//!   handle opened on the file before the split stays on the shared inode, so
//!   its later writes reach the names that stay ignored, not the copy. A split
//!   that cannot copy leaves the name hidden and is tried again.
//! * A child the hydrated directory has not handed to vfs_core yet is clean;
//!   the walk registers it in the store only when it must report it.
//! * Skips the walk, and the store lock, when no mutation happened since a
//!   checkout retired everything (`Overlay::begin_clean_snapshot`): a clean `jj
//!   status` then costs nothing however many inodes are loaded. Orphans wait
//!   for the next walk or checkout then.
//! * Holds `lock_all` only for the walk. It collects what it needs (the
//!   entries, the dirty staging files) and uploads the dirty files with
//!   `WriteFile` after releasing the lock, up to [`PARALLEL_UPLOADS`] at once:
//!   each upload reads its own pin, so neither the lock nor the order matters.
//!   Contract note: provisional, part of the I/O-under-the-lock decision.
//! * Returns the changed entries in walk order, `snapshot_gen` (the `gen`
//!   counter at the start of the walk) and `base_root_tree_id` (the root the
//!   walk started from). Follows the proto's rules: no ignore filtering, no
//!   empty directories, and a renamed directory is `Deleted` at the old path
//!   plus its entries at the new path. A directory with a base tree (read from
//!   a tree, hydrated or not) is reported as `Tree` with that base, followed by
//!   its changes, which the proto allows ("a Tree entry at `a` followed by a
//!   File entry at `a/x`"); a local directory is reported entry by entry, after
//!   a `Deleted` when its base had something at its path.
//! * On any failure (walk or upload) it deletes the pins it made and announces
//!   the workspace dirty again, since the walk had cleared the flag.
//! * Clears nothing; `checkout` retires entries. Deletes the staging files of
//!   closed orphans while it holds the lock.
//! * Replaces the overlay's manifest (see `manifest`) when it finds changes,
//!   under the lock, so a crash before their checkout leaves their paths.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::locking::LockedInodes;
use core_vfs_reimpl::locking::lock_all;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::vfs_core::VfsCore;
use futures::StreamExt as _;

use crate::backends::locked::LockedNodes;
use crate::backends::locked::jj_directory;
use crate::backends::locked::register_child;
use crate::backends::locked::register_path;
use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::classify::Classifier;
use crate::classify::GITIGNORE_NAME;
use crate::classify::OVERLAY_GENERATION;
use crate::control::ChangedEntry;
use crate::control::ChangedEntryKind;
use crate::control::ControlFailure;
use crate::control::SnapshotOutcome;
use crate::local_file::JjFileState;
use crate::local_file::LocalFile;
use crate::marker_tree::MARKER_NAME;
use crate::nodes::DirectoryNode;
use crate::nodes::JjSymlinkState;
use crate::nodes::Nodes;
use crate::nodes::SplitCopy;
use crate::overlay::Overlay;
use crate::overlay::SnapshotStart;
use crate::overlay::StoreWalk;
use crate::overlay::WalkGuard;

/// How many `WriteFile` calls a snapshot runs at once.
pub const PARALLEL_UPLOADS: usize = 8;

/// How many bytes the uploads running at once may hold together. A larger
/// file goes up alone.
pub const PARALLEL_UPLOAD_BYTES: u64 = 64 << 20;

/// `repo_path` of the entry `name` of the directory at `directory`.
pub(crate) fn join_path(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    }
}

/// A dirty file to upload after the walk.
pub struct Upload {
    pub index: usize,
    pub pin: PathBuf,
    pub repo_path: String,
    pub ino: INodeNo,
    /// The file's generation when it was pinned.
    pub generation: u64,
    /// The pin's length, for the upload budget.
    pub size: u64,
}

/// The snapshot walk over the nodes of a workspace.
struct Walk<'n, 'o, N> {
    nodes: &'n mut N,
    /// The workspace's overlay, if it has one.
    overlay: Option<&'o Overlay>,
    /// Whether it pins dirty files; a dry run (`has_dirty_entries`) does not.
    pins: bool,
    entries: Vec<ChangedEntry>,
    uploads: Vec<Upload>,
    /// By entry index, the staging file of each dirty file, for the
    /// manifest.
    staging: Vec<(usize, PathBuf)>,
}

impl<'o, N: Nodes> Walk<'_, 'o, N> {
    fn classifier(&self) -> Option<&'o Classifier> {
        self.overlay.map(|overlay| overlay.classifier())
    }

    /// The overlay of a walk that makes the snapshot, not a dry run.
    fn pinning(&self) -> Option<&'o Overlay> {
        self.overlay.filter(|_| self.pins)
    }

    fn entries(&mut self, ino: INodeNo) -> VfsResult<BTreeMap<OsString, (INodeNo, FileType)>> {
        let children = self.nodes.children(ino)?.into_iter();
        Ok(children
            .map(|(name, ino, kind)| (name, (ino, kind)))
            .collect())
    }

    fn is_overlay(&self, ino: INodeNo) -> bool {
        self.classifier()
            .is_some_and(|classifier| classifier.is_ignored_node(ino))
    }

    /// Reports the changes below the directory `ino`, whose own entry is
    /// unchanged (or already reported as `Tree` of its base).
    fn changes_in(&mut self, ino: INodeNo, path: &str) -> VfsResult<()> {
        let Some(DirectoryNode::Read(_)) = self.nodes.directory(ino)? else {
            return Ok(());
        };
        let changes = self.nodes.changes(ino)?;
        let changes = changes.map_or_else(BTreeMap::new, |table| table.changes().clone());
        let entries = self.entries(ino)?;
        let names: Vec<&OsString> = if changes.is_empty() {
            entries.keys().collect()
        } else {
            let names: BTreeSet<_> = entries.keys().chain(changes.keys()).collect();
            names.into_iter().collect()
        };
        for name in names {
            if path.is_empty() && name == MARKER_NAME {
                continue;
            }
            let current = entries.get(name).copied();
            // Overlay directories are still walked: a dirty entry renamed into
            // one is not an overlay entry and must reach the snapshot.
            if let Some((child, kind)) = current
                && kind != FileType::Directory
                && self.is_overlay(child)
            {
                // What the base had under this name is gone from the directory:
                // an ignored file stands there now, which no snapshot reports.
                // Not while the file only waits for its passthrough handle to
                // close: it becomes a normal entry then, and its real content
                // replaces the base entry in the next snapshot, so reporting a
                // deletion now would record one that never happened.
                let waiting = self
                    .classifier()
                    .is_some_and(|classifier| classifier.is_promotion_deferred(child));
                if changes
                    .get(name)
                    .is_some_and(|change| change.base_kind.is_some())
                {
                    if waiting {
                        // The commit of this snapshot still has the base
                        // entry, and the checkout of it must not bring it
                        // back over the held file (which would set the file
                        // aside): a change newer than the snapshot is kept.
                        if let Some(overlay) = self.pinning()
                            && let Some(mut table) = self.nodes.changes(ino)?
                        {
                            table.restamp(name, || overlay.take_generation());
                        }
                    } else {
                        let child_path = join_path(path, &name.to_string_lossy());
                        self.push(child_path, ChangedEntryKind::Deleted);
                    }
                }
                continue;
            }
            // Most of a large workspace: a file or symlink of the base, at its
            // name. If it is not dirty, `demote` leaves it and `unchanged`
            // reports nothing, so it need not be looked up again for them.
            if let Some((child, kind)) = current
                && kind != FileType::Directory
                && !changes.contains_key(name)
                && !self.nodes.is_dirty(child, kind)?
            {
                continue;
            }
            let child_path = join_path(path, &name.to_string_lossy());
            if let Some((child, kind)) = current
                && kind != FileType::Directory
                && self.nodes.is_known(child)
            {
                let base_kind = match changes.get(name) {
                    Some(change) => change.base_kind,
                    // An unchanged name names its base entry.
                    None => Some(kind),
                };
                if self.demote(
                    ino,
                    name,
                    child,
                    kind,
                    &child_path,
                    base_kind,
                    changes.contains_key(name),
                )? {
                    continue;
                }
            }
            match (changes.get(name), current) {
                (Some(change), None) => {
                    if change.base_kind.is_some() {
                        self.push(child_path, ChangedEntryKind::Deleted);
                    }
                }
                (Some(change), Some((child, kind))) => {
                    self.nodes.register(ino, name, child)?;
                    if name == GITIGNORE_NAME && kind == FileType::RegularFile {
                        self.bind_rules(child)?;
                    }
                    self.whole(child, kind, child_path, change.base_kind.is_some())?;
                }
                (None, Some((child, kind))) => {
                    if !self.nodes.is_known(child) {
                        // Never handed to vfs_core, so never changed.
                        continue;
                    }
                    self.unchanged(child, kind, child_path)?;
                }
                (None, None) => {}
            }
        }
        Ok(())
    }

    /// A node under a name the base also has: report only what changed
    /// inside it.
    fn unchanged(&mut self, ino: INodeNo, kind: FileType, path: String) -> VfsResult<()> {
        match kind {
            FileType::Directory => self.changes_in(ino, &path),
            FileType::RegularFile => {
                if self.nodes.file(ino)?.is_some_and(|file| file.is_dirty()) {
                    self.report_file(ino, path)?;
                }
                Ok(())
            }
            FileType::Symlink => {
                if self
                    .nodes
                    .symlink(ino)?
                    .is_some_and(|symlink| symlink.is_dirty())
                {
                    self.report_symlink(ino, path)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// A node under a changed name: report all of it, replacing whatever the
    /// base had at `path`.
    fn whole(
        &mut self,
        ino: INodeNo,
        kind: FileType,
        path: String,
        base_had: bool,
    ) -> VfsResult<()> {
        match kind {
            FileType::RegularFile => self.report_file(ino, path),
            FileType::Symlink => self.report_symlink(ino, path),
            FileType::Directory => {
                let base = match self.nodes.directory(ino)? {
                    None => return Ok(()),
                    Some(DirectoryNode::Unread(tree) | DirectoryNode::Failed(tree)) => Some(tree),
                    Some(DirectoryNode::Read(base)) => base,
                };
                if let Some(base) = base {
                    let tree_id = base.tree_id;
                    self.push(path.clone(), ChangedEntryKind::Tree { tree_id });
                    return self.changes_in(ino, &path);
                }
                if base_had {
                    self.push(path.clone(), ChangedEntryKind::Deleted);
                }
                for (name, (child, kind)) in self.entries(ino)? {
                    self.nodes.register(ino, &name, child)?;
                    if kind != FileType::Directory
                        && (self.is_overlay(child)
                            || self.demote(
                                ino,
                                &name,
                                child,
                                kind,
                                &join_path(&path, &name.to_string_lossy()),
                                None,
                                true,
                            )?)
                    {
                        continue;
                    }
                    let child_path = join_path(&path, &name.to_string_lossy());
                    self.whole(child, kind, child_path, false)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Whether a subtree a snapshot reported above `path` holds a file there:
    /// tracked content that moved with its directory, which stock jj keeps
    /// tracked (an edit of it is a modification) whatever the rules say now.
    /// A name that is new in the directory is not in that tree.
    fn came_with_a_reported_tree(&self, overlay: &Overlay, path: &str) -> bool {
        let listing = |at: &str, tree: &TreeId| self.nodes.listing(at, tree);
        overlay
            .classifier()
            .reported_trees_above(path)
            .iter()
            .any(|(prefix, tree_id)| {
                crate::classify::tree_tracks(
                    &listing,
                    tree_id,
                    prefix,
                    &path[prefix.len() + 1..],
                    false,
                ) != Some(false)
            })
    }

    /// Moves the file or symlink `child`, the entry `name` of `parent` at
    /// `path`, into the overlay if it is an untracked new entry that the rules
    /// ignore, as stock jj would leave it untracked: a rename, or a rule
    /// change, made it ignored after its create. A dirty entry brings its
    /// bytes; a clean one that a rename brought to this name (`changed`)
    /// brings its committed content, and its old path counts as deleted.
    /// Tracked means in the base tree or reported by a snapshot since the
    /// checkout that applied it (stock jj's working-copy commit holds it
    /// then), and such an entry stays as it is; so does any entry in doubt,
    /// and one whose index line cannot be written (it stays a visible change).
    /// `base_kind` is what the base has under `name`, whose removal is then
    /// reported. Returns whether it moved.
    #[allow(clippy::too_many_arguments)]
    fn demote(
        &mut self,
        parent: INodeNo,
        name: &OsString,
        child: INodeNo,
        kind: FileType,
        path: &str,
        base_kind: Option<FileType>,
        changed: bool,
    ) -> VfsResult<bool> {
        let Some(overlay) = self.overlay else {
            return Ok(false);
        };
        let classifier = overlay.classifier();
        // A clean entry has no bytes of its own yet: it moves only at a name
        // that changed (a rename brought it), and brings its committed content.
        let (dirty, clean) = match kind {
            FileType::RegularFile => self.nodes.file(child)?.map_or((false, false), |file| {
                (
                    file.is_dirty() && file.generation() != Some(OVERLAY_GENERATION),
                    !file.is_dirty() && changed,
                )
            }),
            FileType::Symlink => self
                .nodes
                .symlink(child)?
                .map_or((false, false), |symlink| {
                    (
                        symlink.is_dirty() && symlink.generation() != Some(OVERLAY_GENERATION),
                        !symlink.is_dirty() && changed,
                    )
                }),
            _ => (false, false),
        };
        let Some(utf8) = name.to_str() else {
            return Ok(false);
        };
        if !(dirty || clean)
            || classifier.is_ignored_node(child)
            // A held file's class changes only at its last release.
            || classifier.is_held(child)
            || classifier.was_reported_as_file(path)
            || self.came_with_a_reported_tree(overlay, path)
            || classifier.verdict(parent, utf8, false, &|id, at| self.nodes.rule_file(id, at))
                != crate::classify::Verdict::Ignored
            || tracks(&*self.nodes, overlay, path) != Some(false)
        {
            return Ok(false);
        }
        // Without its committed content, which a walk may not be allowed to
        // read, a clean entry stays a change.
        let in_memory = kind == FileType::Symlink
            && self
                .nodes
                .symlink(child)?
                .is_some_and(|symlink| symlink.target().is_some());
        if clean && !in_memory && !(overlay.may_fetch() && self.nodes.has_content(child)?) {
            return Ok(false);
        }
        let entry = match kind {
            FileType::RegularFile => {
                let target = overlay.new_ignored_path();
                let Some(mut file) = self.nodes.file(child)? else {
                    return Ok(false);
                };
                // The index line first: without room for it the file stays a
                // change of the snapshot, visible, never hidden.
                let entry = file.overlay_entry(&target);
                if let Err(error) = classifier.record_new(parent, name, &entry) {
                    tracing::warn!(
                        "cannot record ignored file {path} in the overlay index: {error}"
                    );
                    return Ok(false);
                }
                let moved = if dirty {
                    let moved = file.demote_to_overlay(overlay, target, child);
                    drop(file);
                    moved
                } else {
                    drop(file);
                    self.nodes.demote_clean_file(child, target)
                };
                match moved {
                    Ok(Some(entry)) => {
                        if let Some(mut file) = self.nodes.file(child)? {
                            file.own_bytes_by(overlay.classifier_handle());
                        }
                        entry
                    }
                    Ok(None) => {
                        classifier.unrecord_new(parent, name);
                        return Ok(false);
                    }
                    Err(error) => {
                        tracing::warn!("cannot move ignored file {path} into the overlay: {error}");
                        classifier.unrecord_new(parent, name);
                        return Ok(false);
                    }
                }
            }
            _ => {
                if clean && self.nodes.load_target(child).is_err() {
                    return Ok(false);
                }
                let Some(mut symlink) = self.nodes.symlink(child)? else {
                    return Ok(false);
                };
                // The index line first, as for a file.
                let Some(target) = symlink.target().map(str::to_owned) else {
                    return Ok(false);
                };
                let entry = crate::overlay_index::Persist {
                    kind: crate::overlay_index::PersistKind::Symlink,
                    data: target,
                    perm: None,
                };
                if let Err(error) = classifier.record_new(parent, name, &entry) {
                    tracing::warn!(
                        "cannot record ignored link {path} in the overlay index: {error}"
                    );
                    return Ok(false);
                }
                symlink.become_overlay();
                entry
            }
        };
        classifier.mark_ignored(child, parent, name.clone(), entry);
        if let Some(mut table) = self.nodes.changes(parent)? {
            table.entry_demoted(name, base_kind, || overlay.record_mutation());
        }
        if base_kind.is_some() {
            self.push(path.to_owned(), ChangedEntryKind::Deleted);
        }
        Ok(true)
    }

    /// A `.gitignore` that was renamed into place has no node reporting its
    /// bytes to the classifier yet: it starts reporting now.
    fn bind_rules(&mut self, ino: INodeNo) -> VfsResult<()> {
        let Some(classifier) = self.classifier() else {
            return Ok(());
        };
        if classifier.has_cell(ino) {
            return Ok(());
        }
        if let Some(mut file) = self.nodes.file(ino)? {
            file.attach_rules(classifier.cell_for(ino));
            classifier.mark_rules_changed();
        }
        Ok(())
    }

    fn report_file(&mut self, ino: INodeNo, path: String) -> VfsResult<()> {
        if self.leaves_out(&path) {
            return Ok(());
        }
        let overlay = self.pinning();
        let Some(mut file) = self.nodes.file(ino)? else {
            return Ok(());
        };
        let executable = file.executable();
        if file.generation() == Some(OVERLAY_GENERATION)
            && let Some(overlay) = overlay
        {
            file.heal_generation(overlay.record_mutation());
        }
        if let JjFileState::Clean { file_id, .. } = file.state() {
            let file_id = file_id.clone();
            drop(file);
            self.push(
                path,
                ChangedEntryKind::File {
                    file_id,
                    executable,
                },
            );
            return Ok(());
        }
        let generation = file.generation().unwrap_or_default();
        let staging = match file.state() {
            JjFileState::Dirty { staging, .. } => Some(staging.clone()),
            JjFileState::Clean { .. } => None,
        };
        let pin = match overlay {
            Some(overlay) => file.pin_for_upload(overlay)?,
            None => None,
        };
        drop(file);
        let index = self.entries.len();
        if let Some(staging) = staging {
            self.staging.push((index, staging));
        }
        if let Some(pin) = pin {
            let size = std::fs::metadata(&pin).map_or(0, |metadata| metadata.len());
            self.uploads.push(Upload {
                index,
                pin,
                repo_path: path.clone(),
                ino,
                generation,
                size,
            });
        }
        // The id is filled in after the upload.
        self.push(
            path,
            ChangedEntryKind::File {
                file_id: FileId::new(Vec::new()),
                executable,
            },
        );
        Ok(())
    }

    fn report_symlink(&mut self, ino: INodeNo, path: String) -> VfsResult<()> {
        if self.leaves_out(&path) {
            return Ok(());
        }
        let overlay = self.pinning();
        let shared = self.overlay;
        let Some(mut symlink) = self.nodes.symlink(ino)? else {
            return Ok(());
        };
        if symlink.generation() == Some(OVERLAY_GENERATION)
            && let Some(overlay) = overlay
        {
            symlink.heal_generation(overlay.record_mutation());
        }
        let known = symlink.target().is_some();
        drop(symlink);
        if !known && overlay.is_none() && !shared.is_none_or(Overlay::may_fetch) {
            // The count needs no target, and the manifest says that it is not
            // known by an empty one, which no symlink has.
            let target = String::new();
            self.push(path, ChangedEntryKind::Symlink { target });
            return Ok(());
        }
        if !known {
            self.nodes.load_target(ino)?;
        }
        let target = self
            .nodes
            .symlink(ino)?
            .and_then(|symlink| symlink.target().map(str::to_owned))
            .ok_or_else(|| VfsError::internal("symlink target not loaded"))?;
        self.push(path, ChangedEntryKind::Symlink { target });
        Ok(())
    }

    /// jj-daemon refuses a whole snapshot with a path at a name that jj
    /// reserves. A tree can have one all the same, so it can have a change,
    /// which stays here: see `checkout::Merge::keep_at`.
    fn leaves_out(&self, path: &str) -> bool {
        self.classifier()
            .is_some_and(|classifier| classifier.is_reserved(path))
    }

    fn push(&mut self, repo_path: String, kind: ChangedEntryKind) {
        if self.leaves_out(&repo_path) {
            return;
        }
        self.entries.push(ChangedEntry { repo_path, kind });
    }
}

/// What a walk found: the changed entries, the pins to upload and the
/// staging files of the dirty files.
pub struct Found {
    pub entries: Vec<ChangedEntry>,
    pub uploads: Vec<Upload>,
    pub staging: Vec<(usize, PathBuf)>,
}

impl Found {
    /// The manifest's text for these changes, on `root_tree_id` at
    /// `generation`.
    fn manifest(&self, root_tree_id: &crate::cas::TreeId, generation: u64) -> String {
        let staging: Vec<(usize, &std::path::Path)> = self
            .staging
            .iter()
            .map(|(index, path)| (*index, path.as_path()))
            .collect();
        crate::manifest::render(root_tree_id, generation, &self.entries, &staging)
    }
}

fn ask_rules(nodes: &impl Nodes, overlay: &Overlay) {
    // Asked for overlay files and symlinks only (see `reclassify`), so
    // as a file: only a file or symlink in the tree tracks one.
    let tracked = |path: &str| tracks(nodes, overlay, path);
    overlay
        .classifier()
        .reclassify(&|id, at| nodes.rule_file(id, at), &tracked);
}

/// Whether the working-copy commit's tree tracks a new file at `path`, with
/// the trees that `nodes` knows. See [`crate::classify::base_tracks`].
fn tracks(nodes: &impl Nodes, overlay: &Overlay, path: &str) -> Option<bool> {
    let listing = |at: &str, tree: &TreeId| nodes.listing(at, tree);
    crate::classify::tree_tracks(&listing, &overlay.root_tree_id(), "", path, false)
}

/// Walks the whole workspace. With `pins`, pins every dirty file for an
/// upload; without, it is a dry run whose dirty files carry an empty id.
pub fn walk(nodes: &mut impl Nodes, overlay: Option<&Overlay>, pins: bool) -> VfsResult<Found> {
    let mut walk = Walk {
        nodes,
        overlay,
        pins,
        entries: Vec::new(),
        uploads: Vec::new(),
        staging: Vec::new(),
    };
    if let Err(error) = walk.changes_in(INodeNo::ROOT, "") {
        delete_pins(&walk.uploads);
        return Err(error);
    }
    Ok(Found {
        entries: walk.entries,
        uploads: walk.uploads,
        staging: walk.staging,
    })
}

fn delete_pins(uploads: &[Upload]) {
    for upload in uploads {
        if let Err(error) = std::fs::remove_file(&upload.pin)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("cannot delete pin {}: {error}", upload.pin.display());
        }
    }
}

/// When a rule file changed, makes every `.gitignore` node report its bytes
/// to the classifier (one renamed into place, or added by a checkout, has not
/// yet), then re-evaluates the overlay entries. Entries whose rules are still
/// unknown stay hidden, and the re-evaluation stays pending.
pub(crate) fn prepare_classes(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: UserContext,
) -> VfsResult<()> {
    let Some(overlay) = context.extensions.get::<Arc<Overlay>>() else {
        return Ok(());
    };
    overlay.settle_detached(locked);
    if overlay.has_link_work() {
        restore_links(locked, context, &owner, overlay);
    }
    let classifier = overlay.classifier();
    if !classifier.reclassify_pending() {
        return Ok(());
    }
    if overlay.has_restored_pending() {
        restore_everywhere(locked, context, &owner, overlay)?;
        // Those hydrations may have deferred names of linked files.
        if overlay.has_link_work() {
            restore_links(locked, context, &owner, overlay);
        }
    }
    reclassify(&mut LockedNodes::new(locked, context, owner), overlay)
}

/// Re-evaluates the overlay entries under the rules as they are now, and makes
/// a change of each that they show. To be called while
/// `Classifier::reclassify_pending`, before [`walk`].
pub fn reclassify(nodes: &mut impl Nodes, overlay: &Overlay) -> VfsResult<()> {
    let classifier = overlay.classifier();
    let name = OsString::from(GITIGNORE_NAME);
    for (dir, file) in classifier.unbound_gitignores() {
        if !nodes.is_known(dir) {
            continue;
        }
        // A rule file that vfs_core has not seen is handed over by its
        // directory's `lookup`, which binds its cell.
        if nodes.register(dir, &name, file).is_err() {
            continue;
        }
        if let Ok(Some(mut node)) = nodes.file(file) {
            node.attach_rules(classifier.cell_for(file));
        }
    }
    ask_rules(nodes, overlay);
    // Names of linked files that are visible now leave their inode first;
    // a file left with one name is then evaluated again, as any other.
    if split_links(nodes, overlay) {
        ask_rules(nodes, overlay);
    }
    // A node that stopped being an overlay entry takes a real generation
    // now, below the snapshot's, so the checkout that follows it retires the
    // node like any other dirty entry.
    for (ino, parent, name) in classifier.take_promoted() {
        // An entry made from the overlay index that nothing looked up is not
        // in the store yet; the walk can only report what is.
        if !nodes.reach(parent, &name, ino)? {
            continue;
        }
        if let Ok(Some(mut file)) = nodes.file(ino) {
            file.heal_generation(overlay.record_mutation());
        } else if let Ok(Some(mut symlink)) = nodes.symlink(ino) {
            let generation = overlay.record_mutation();
            symlink.heal_generation(generation);
            classifier.note_promoted_link(parent, &name, generation);
        }
    }
    if !overlay.restored_dirs().is_empty() {
        // Entries in a directory that could not be read were not looked at.
        classifier.mark_unfinished();
    } else {
        classifier.note_examined();
    }
    Ok(())
}

/// Makes every entry the overlay index holds that no hydration has made yet,
/// by hydrating and registering the directories on the way to it: the walk
/// skips a directory nobody read, and the rules a restart came up with may no
/// longer ignore an entry there, which must then reach this snapshot. A
/// directory that cannot be read keeps its entries pending, hidden, for a later
/// snapshot.
fn restore_everywhere(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: &UserContext,
    overlay: &Overlay,
) -> VfsResult<()> {
    // Every directory on the way to each pending entry is registered too,
    // also those an earlier hydration made from the index: a promoted entry
    // can only be reported where its parent is in the store.
    for path in overlay.restored_dirs() {
        register_path(locked, context, owner, &path)?;
    }
    Ok(())
}

/// Whether the directory at mount path `path` is gone: a directory on the
/// way was read and has no directory of that name (unlike one that cannot
/// be read).
fn path_is_gone(locked: &mut LockedInodes<'_>, context: &FsContext<'_>, path: &str) -> bool {
    let mut ino = INodeNo::ROOT;
    for part in path.split('/').filter(|part| !part.is_empty()) {
        let Ok(Some(directory)) = jj_directory(locked, ino) else {
            return false;
        };
        if core_vfs_reimpl::backends::DirectoryBackend::is_empty(directory, context).is_err() {
            return false;
        }
        let entry = jj_directory(locked, ino)
            .ok()
            .flatten()
            .and_then(|directory| directory.hydrated())
            .and_then(|hydrated| hydrated.entry(OsStr::new(part)));
        match entry {
            Some((child, FileType::Directory)) if locked.get(child).is_ok() => ino = child,
            Some((_, FileType::Directory)) => return false,
            _ => return true,
        }
    }
    false
}

/// Links again, after a restart, the names of each file that several
/// records of the overlay index name the bytes file of (hard links): it
/// hydrates their directories, whose hydration makes the inode at the first
/// name it meets and defers the others (`Overlay::defer_link`), then gives
/// that inode each deferred name, with its parent link. Runs at the start,
/// before the mount serves anything, and at each snapshot while names wait
/// (a directory that could not be read). A name whose place is taken
/// leaves the index (the bytes stay with the file's other names); one whose
/// file did not come back becomes that file, from its record.
pub(crate) fn restore_links(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: &UserContext,
    overlay: &Overlay,
) {
    let _busy = overlay.index_busy();
    let mut unread = Vec::new();
    for path in overlay.take_link_dirs() {
        if !matches!(register_path(locked, context, owner, &path), Ok(Some(_))) {
            unread.push(path);
        }
    }
    if !unread.is_empty() {
        tracing::warn!(
            "cannot read {} directories ({unread:?}) to restore the hard links of ignored files \
             there; their names stay hidden until a snapshot can read them",
            unread.len()
        );
    }
    let classifier = overlay.classifier();
    for (dir_path, name, entry) in overlay.take_deferred_links() {
        let path = join_path(&dir_path, &name);
        let Ok(Some(dir)) = register_path(locked, context, owner, &dir_path) else {
            if path_is_gone(locked, context, &dir_path) {
                // Its directory is gone (a checkout removed it): the name
                // cannot come back; its bytes go to `lost-` if no other
                // name of the file has them.
                tracing::warn!("{path} cannot come back: its directory is gone");
                overlay.lose_waiting(&path, &entry);
                continue;
            }
            // Hidden, with its record, until a later snapshot can read it.
            overlay.defer_link(&dir_path, name, entry);
            continue;
        };
        let file_name = OsString::from(&name);
        let target = overlay.link_inode(&entry).and_then(|ino| {
            let (parent, first) = classifier.first_name(ino)?;
            // The inode's own directory may be one a hydration made from the
            // index and nothing looked up yet.
            let parent_path = classifier.dir_path(parent)?;
            let parent = register_path(locked, context, owner, &parent_path).ok()??;
            register_child(locked, context, owner, parent, &first, ino).ok()?;
            Some(ino)
        });
        let Ok(Some(directory)) = jj_directory(locked, dir) else {
            overlay.defer_link(&dir_path, name, entry);
            continue;
        };
        match target {
            Some(ino) => {
                let kind = FileType::RegularFile;
                match directory.link_restored(context, &file_name, ino, kind) {
                    Ok(()) => {
                        if let Ok(inode) = locked.get_mut(ino) {
                            let _ = inode.add_remove_parent(Some(dir), None);
                        }
                        classifier.restore_link(ino, dir, file_name);
                        // The file has one more name: the kernel's cached
                        // link count is stale.
                        overlay.queue_attribute_change(ino);
                    }
                    Err(error) => {
                        tracing::warn!(
                            "{path} is not linked again ({error}); its bytes stay with the file's \
                             other names"
                        );
                        // Only this name's own record: one another entry
                        // wrote at the path since stays.
                        classifier.forget_record(&path, &entry);
                    }
                }
            }
            None => {
                if let Err(error) = directory.restore_file(context, &file_name, &entry) {
                    tracing::warn!("{path} cannot come back ({error})");
                    overlay.lose_waiting(&path, &entry);
                }
            }
        }
    }
}

/// [`restore_links`] at the start of jjfsd over `fs`, before it mounts.
pub fn restore_hard_links(fs: &VfsCore) -> VfsResult<()> {
    let owner = fs.store().owner();
    let context = fs.create_context(owner);
    let Some(overlay) = context.extensions.get::<Arc<Overlay>>().cloned() else {
        return Ok(());
    };
    if !overlay.has_link_work() {
        return Ok(());
    }
    let mut locked = lock_all(fs.store())?;
    restore_links(&mut locked, &context, &owner, &overlay);
    Ok(())
}

/// Splits off the names `Classifier::take_splits` queued: each becomes a
/// file (or symlink) of its own, with a copy of the bytes and a real
/// generation, so the walk reports it, while the other names keep the shared
/// inode. The copy is made before the name leaves the index, so a crash in
/// between loses nothing (the copy is a staging file, which a restart sets
/// aside in `lost-`). A split that cannot be made (no copy) leaves the name
/// hidden, as a link, and is tried again by the next snapshot. Returns
/// whether any was made.
fn split_links(nodes: &mut impl Nodes, overlay: &Overlay) -> bool {
    let classifier = overlay.classifier();
    let mut done = false;
    for split in classifier.take_splits() {
        let crate::classify::Split { ino, parent, name } = split;
        let made = (|| -> VfsResult<()> {
            let entry = classifier
                .entry_of(ino)
                .ok_or_else(|| VfsError::internal("no longer an overlay entry"))?;
            let generation = overlay.record_mutation();
            let copy = match &entry.kind {
                crate::overlay_index::PersistKind::File { executable } => {
                    let (source, source_unwritten) = nodes
                        .file(ino)?
                        .and_then(|file| match file.state() {
                            JjFileState::Dirty { staging, .. } => {
                                Some((staging.clone(), file.is_unwritten()))
                            }
                            JjFileState::Clean { .. } => None,
                        })
                        .ok_or_else(|| VfsError::internal("not an overlay file"))?;
                    let staging = overlay.new_staging_path();
                    let unwritten = match std::fs::copy(&source, &staging) {
                        Ok(_) => false,
                        // Only a file never written has no bytes file yet; one
                        // lost outside jjfsd is `EIO`, never an empty file (as
                        // in `staging_error`).
                        Err(error)
                            if error.kind() == std::io::ErrorKind::NotFound && source_unwritten =>
                        {
                            true
                        }
                        Err(error) => {
                            let _ = std::fs::remove_file(&staging);
                            return Err(if error.kind() == std::io::ErrorKind::NotFound {
                                VfsError::eio(format!(
                                    "the bytes file {} is gone; its content is lost",
                                    source.display()
                                ))
                            } else {
                                VfsError::from(error)
                            });
                        }
                    };
                    SplitCopy::File(Box::new(LocalFile::split_copy(
                        staging,
                        generation,
                        *executable,
                        entry.perm,
                        unwritten,
                    )))
                }
                crate::overlay_index::PersistKind::Symlink => {
                    SplitCopy::Symlink(JjSymlinkState::Local {
                        target: entry.data.clone(),
                        generation,
                    })
                }
                crate::overlay_index::PersistKind::Dir => {
                    return Err(VfsError::internal("a directory has no hard links"));
                }
            };
            let recorded = nodes.split_off(ino, parent, &name, copy, generation)?;
            classifier.finish_split(ino, parent, &name, recorded);
            // The kernel knows the name as the shared inode, whose link
            // count dropped.
            overlay.queue_name_change(parent, name.clone(), ino);
            Ok(())
        })();
        match made {
            Ok(()) => done = true,
            Err(error) => {
                tracing::error!(
                    "cannot split {} off its hard links ({error}); it stays hidden, as a link, \
                     until a later snapshot",
                    name.to_string_lossy()
                );
                nodes.not_split(parent, &name, error);
            }
        }
    }
    done
}

/// Notes in the classifier what a snapshot at `generation` reports.
fn note_reported(overlay: &Overlay, entries: &[ChangedEntry], generation: u64) {
    for entry in entries {
        let (subtree, deleted) = match &entry.kind {
            ChangedEntryKind::File { .. } | ChangedEntryKind::Symlink { .. } => (None, false),
            ChangedEntryKind::Tree { tree_id } => (Some(tree_id.clone()), false),
            ChangedEntryKind::Deleted => (None, true),
        };
        overlay
            .classifier()
            .note_reported(&entry.repo_path, generation, subtree, deleted);
    }
}

/// Whether a snapshot would report anything. Empty local directories do not
/// count. Like a snapshot's walk, this dry run moves into the overlay the
/// dirty entries that are untracked and ignored where they are (see
/// `Walk::demote`).
pub(crate) fn has_changes(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: UserContext,
) -> VfsResult<bool> {
    let reads = context
        .extensions
        .get::<Arc<Overlay>>()
        .map(|overlay| overlay.begin_walk(StoreWalk::Snapshot));
    prepare_classes(locked, context, owner)?;
    let overlay = context.extensions.get::<Arc<Overlay>>();
    let nodes = &mut LockedNodes::new(locked, context, owner);
    let found = walk(nodes, overlay.map(AsRef::as_ref), false)?;
    reads.as_ref().map_or(Ok(()), WalkGuard::check)?;
    Ok(!found.entries.is_empty())
}

/// The changes a stop finds in the store.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChangesLeft {
    /// How many entries a snapshot would report.
    pub count: usize,
    /// How many of them are files that a snapshot found no longer ignored:
    /// their bytes are still the overlay's, and the next start shows them in
    /// place.
    pub kept_in_place: usize,
    /// The generation of the last mutation it saw.
    pub generation: u64,
}

/// What a snapshot would report, after writing it to the manifest when there
/// is anything: for a stop that leaves it behind. Asks jj-daemon for nothing
/// ([`StoreWalk::Count`]): an entry that it cannot tell to be ignored, or whose
/// committed content it would have to read to move it into the overlay, counts
/// as a change.
///
/// Unlike a snapshot it does not re-evaluate the overlay entries against edited
/// rules: nothing here makes the edit survive the stop, and an ignored file
/// whose rule was edited away would lose its index record and be set aside
/// after the restart, which has the committed rules back. It stays an overlay
/// entry; the entries it leaves out of the count are ones only an edit that
/// does not survive would have made visible.
pub(crate) fn count_and_record_changes(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: UserContext,
    overlay: &Overlay,
) -> VfsResult<ChangesLeft> {
    count_and_record(&mut LockedNodes::new(locked, context, owner), overlay)
}

/// See [`count_and_record_changes`].
pub(crate) fn count_and_record(
    nodes: &mut impl Nodes,
    overlay: &Overlay,
) -> VfsResult<ChangesLeft> {
    let _reads = overlay.begin_walk(StoreWalk::Count);
    let found = walk(nodes, Some(overlay), false)?;
    if !found.entries.is_empty() {
        overlay
            .write_manifest(&found.manifest(&overlay.root_tree_id(), overlay.current_generation()));
    }
    Ok(ChangesLeft {
        count: found.entries.len(),
        kept_in_place: found
            .staging
            .iter()
            .filter(|(_, path)| overlay.is_ignored_path(path))
            .count(),
        generation: overlay.current_generation(),
    })
}

fn internal(error: VfsError) -> ControlFailure {
    ControlFailure::Internal(error.to_string())
}

/// Uploads every pin, at most [`PARALLEL_UPLOADS`] at once and holding at
/// most [`PARALLEL_UPLOAD_BYTES`] together; a larger file goes up alone.
/// Each upload's answer deadline assumes jj-daemon stores its bytes at a
/// minimum rate (`cas_grpc::ANSWER_BYTES_PER_SECOND`), and uploads running
/// together share that rate, so only small ones may share it. The first
/// failure drops the uploads still running: their objects may stay in
/// jj-daemon's store, unreferenced.
async fn upload_all<'u>(
    uploads: &'u [Upload],
    cas: &dyn CasClient,
    workspace: &WorkspaceRef,
) -> VfsResult<Vec<(&'u Upload, FileId)>> {
    let upload_one = |upload: &'u Upload| async move {
        let result = async {
            let mut content = tokio::fs::File::open(&upload.pin).await?;
            // The length of the file just opened, not the walk's: the upload
            // announces it, and fails if the content no longer matches it.
            let length = content.metadata().await?.len();
            cas.write_file(workspace, &upload.repo_path, Some(length), &mut content)
                .await
        }
        .await;
        (upload, result)
    };
    let mut running = futures::stream::FuturesUnordered::new();
    let mut bytes = 0;
    let mut done = Vec::with_capacity(uploads.len());
    for upload in uploads {
        while !running.is_empty()
            && (running.len() >= PARALLEL_UPLOADS || bytes + upload.size > PARALLEL_UPLOAD_BYTES)
        {
            let Some((finished, result)) = running.next().await else {
                break;
            };
            let finished: &Upload = finished;
            bytes -= finished.size;
            done.push((finished, result?));
        }
        bytes += upload.size;
        running.push(upload_one(upload));
    }
    while let Some((finished, result)) = running.next().await {
        done.push((finished, result?));
    }
    Ok(done)
}

/// Takes a snapshot of the workspace served by `fs` (see the module
/// documentation). Once a stop has given up on jj-daemon
/// ([`Overlay::close_fetching`]), one that needs something jjfsd has not read
/// fails as a whole: it never reports a file in doubt as a change.
pub fn snapshot(
    fs: &VfsCore,
    overlay: &Overlay,
    cas: &dyn CasClient,
    workspace: &WorkspaceRef,
) -> Result<SnapshotOutcome, ControlFailure> {
    if let Some(start) = overlay.begin_clean_snapshot() {
        return Ok(SnapshotOutcome {
            snapshot_gen: start.snapshot_gen,
            base_root_tree_id: start.base_root_tree_id,
            entries: Vec::new(),
        });
    }
    let owner = fs.store().owner();
    let context = fs.create_context(owner);
    let taken = {
        let mut locked = lock_all(fs.store()).map_err(internal)?;
        let reads = overlay.begin_walk(StoreWalk::Snapshot);
        prepare_classes(&mut locked, &context, owner).map_err(internal)?;
        // Most refusals come from there: fail before the walk makes a pin.
        if let Err(error) = reads.check() {
            overlay.keep_announced();
            return Err(internal(error));
        }
        let start = overlay.begin_snapshot();
        overlay.clean_orphans(&mut locked);
        // Under the store lock, so no create, rename or hydration races it.
        overlay.compact_index();
        let mut nodes = LockedNodes::new(&mut locked, &context, owner);
        take(&mut nodes, overlay, start, |_| reads.check())
            .inspect_err(|_| {
                // The walk cleared `dirty_announced`; the changes are still
                // there, so jj-daemon must hear about them again, unless the
                // next snapshot would fail as well.
                if reads.refused() {
                    overlay.keep_announced();
                } else {
                    overlay.reannounce();
                }
            })
            .map_err(internal)?
    };
    // After the store lock, as it waits for the disk.
    taken.write_manifest(overlay);
    let uploaded = context.block_on(taken.upload(cas, workspace));
    taken.finish(overlay, uploaded).map_err(internal)
}

/// What a snapshot found with the workspace locked. It holds the pins, so
/// whoever has one calls [`Self::finish`].
#[must_use]
pub(crate) struct Taken {
    start: SnapshotStart,
    entries: Vec<ChangedEntry>,
    uploads: Vec<Upload>,
    /// `None` if nothing changed.
    manifest: Option<String>,
}

/// Walks the workspace for the snapshot that began with `start`, with the
/// workspace locked since before that. `whole` fails if the walk had to do
/// without something: an entry in doubt is in it as a change, so none of it is
/// reported then. After an error the caller says whether the changes, which
/// `start` took as announced, are announced again.
pub(crate) fn take<N: Nodes>(
    nodes: &mut N,
    overlay: &Overlay,
    start: SnapshotStart,
    whole: impl FnOnce(&N) -> VfsResult<()>,
) -> VfsResult<Taken> {
    let found = walk(nodes, Some(overlay), true)?;
    whole(nodes).inspect_err(|_| delete_pins(&found.uploads))?;
    let manifest = if found.entries.is_empty() {
        overlay.mark_clean(start.snapshot_gen);
        None
    } else {
        Some(found.manifest(&start.base_root_tree_id, start.snapshot_gen))
    };
    // What this snapshot reports is tracked from now on, as in stock jj's
    // working-copy commit, until a checkout applies it: no dirty entry there
    // moves into the overlay. Noted under the store lock, before the upload, so
    // no walk in between (a has-changes one, say) can move one; a failed upload
    // leaves them noted, which errs toward tracked.
    note_reported(overlay, &found.entries, start.snapshot_gen);
    Ok(Taken {
        start,
        entries: found.entries,
        uploads: found.uploads,
        manifest,
    })
}

impl Taken {
    /// Before the uploads, so a crash while they run still leaves the paths.
    /// Waits for the disk.
    pub(crate) fn write_manifest(&self, overlay: &Overlay) {
        if let Some(manifest) = &self.manifest {
            overlay.write_manifest(manifest);
        }
    }

    /// Uploads every changed file and returns their ids, by the index of the
    /// entry. It changes nothing here, so it can be dropped where it waits.
    pub(crate) async fn upload(
        &self,
        cas: &dyn CasClient,
        workspace: &WorkspaceRef,
    ) -> VfsResult<Vec<(usize, FileId)>> {
        let uploaded = upload_all(&self.uploads, cas, workspace).await?;
        Ok(uploaded
            .into_iter()
            .map(|(upload, file_id)| (upload.index, file_id))
            .collect())
    }

    /// The snapshot, with what [`Self::upload`] returned. If that failed, the
    /// changes count as announced again.
    pub(crate) fn finish(
        mut self,
        overlay: &Overlay,
        uploaded: VfsResult<Vec<(usize, FileId)>>,
    ) -> VfsResult<SnapshotOutcome> {
        let result = uploaded.map(|uploaded| {
            let mut ids: BTreeMap<usize, FileId> = uploaded.into_iter().collect();
            for upload in &self.uploads {
                let Some(file_id) = ids.remove(&upload.index) else {
                    continue;
                };
                overlay.note_upload(upload.ino, upload.generation, file_id.clone());
                if let Some(entry) = self.entries.get_mut(upload.index)
                    && let ChangedEntryKind::File { file_id: id, .. } = &mut entry.kind
                {
                    *id = file_id;
                }
            }
        });
        // Deleting a pin also tells its file that the next write needs no copy.
        delete_pins(&self.uploads);
        if let Err(error) = result {
            overlay.reannounce();
            return Err(error);
        }
        Ok(SnapshotOutcome {
            snapshot_gen: self.start.snapshot_gen,
            base_root_tree_id: self.start.base_root_tree_id,
            entries: self.entries,
        })
    }
}

/// Whether a snapshot of `nodes` would report anything. Like a snapshot it may
/// move an entry into the overlay (see `Walk::demote`).
pub(crate) fn any_change(nodes: &mut impl Nodes, overlay: &Overlay) -> VfsResult<bool> {
    let reads = overlay.begin_walk(StoreWalk::Snapshot);
    let found = walk(nodes, Some(overlay), false)?;
    reads.check()?;
    Ok(!found.entries.is_empty())
}
