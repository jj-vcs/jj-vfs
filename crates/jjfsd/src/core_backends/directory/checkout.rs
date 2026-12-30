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

//! What a checkout does to a directory.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_reimpl::types::INodeNo;
use tokio_util::sync::CancellationToken;

use super::super::inode_states::InodeStates;
use super::super::inode_states::Registration;
use super::super::inode_states::TreeNode;
use super::Child;
use super::Children;
use super::DirectoryState;
use super::Inner;
use super::Listing;
use super::Times;
use super::TreeDirectory;
use crate::cas::TreeEntryKind;
use crate::checkout::TreeEntries;
use crate::checkout::kind_of;
use crate::classify::Classifier;
use crate::content::FAILURE_HOLD;
use crate::name_rules::ChangeTable;
use crate::name_rules::EntryChange;
use crate::overlay::Overlay;
use crate::snapshot::join_path;

impl Children {
    fn take(&mut self, name: &OsStr) -> Option<Child> {
        self.entries.remove(&self.offsets.remove(name.to_str()?)?)
    }

    /// Adds what the tree has under `name`, which is free.
    fn insert(&mut self, name: String, entry: TreeEntryKind, registration: Registration) {
        let kind = kind_of(&entry);
        self.push(Child {
            name: name.into(),
            ino: registration.ino(),
            kind,
            in_tree: Some(kind),
            entry: Some(entry),
            reserved: Some(registration),
        });
    }

    /// Notes what the new tree has under each name. The merge has made them
    /// fit, but for the `changed` ones.
    fn rebase(
        &mut self,
        entries: &TreeEntries,
        changed: &HashSet<OsString>,
        marker: Option<InodeId>,
    ) {
        for child in self.entries.values_mut() {
            if Some(child.ino) == marker {
                // Whatever the tree has under its name.
                continue;
            }
            let entry = entries.get(&*child.name);
            child.in_tree = entry.map(kind_of);
            let same = child.in_tree == Some(child.kind);
            let as_in_tree = same && !changed.contains(OsStr::new(&*child.name));
            child.entry = entry.filter(|_| as_in_tree).cloned();
        }
        self.tree_len = entries.len();
    }
}

impl Inner {
    /// Nothing counts that is being read of the tree before.
    fn tree_replaced(&mut self) {
        self.version += 1;
        self.fetching = Arc::default();
        std::mem::replace(&mut self.replaced, CancellationToken::new()).cancel();
    }

    /// Whether a request reads the tree, or waits for one that does.
    fn is_awaited(&self) -> bool {
        Arc::strong_count(&self.fetching) > 1
    }
}

/// What a checkout has made of a directory that is not listed.
#[derive(Default)]
pub(in super::super) struct Placed {
    /// To store for its path, if that or its content is another one.
    pub time: Option<SystemTime>,
    /// Where it was, with the same content.
    pub moved_from: Option<String>,
}

impl DirectoryState {
    /// Makes a directory that is not listed the unread `tree`. With other
    /// content its times move to `now`. Returns also whether a request was
    /// waiting for the old one.
    pub(in super::super) fn reset_to_tree(
        &self,
        tree: TreeDirectory,
        now: SystemTime,
    ) -> VfsResult<(Placed, bool)> {
        let mut inner = self.lock()?;
        let awaited = inner.is_awaited();
        let mut placed = Placed::default();
        if inner.tree.as_ref() != Some(&tree) {
            let old = inner.tree.take();
            let same = old.filter(|old| old.tree_id == tree.tree_id);
            let time = inner.times.filter(|_| same.is_some());
            if time.is_none() {
                inner.show_time(now);
            }
            let time = time.map_or(now, |times| times.mtime);
            inner.recorded = Some(time);
            placed = Placed {
                time: Some(time),
                moved_from: same.map(|old| old.origin_path),
            };
        }
        inner.tree = Some(tree);
        inner.table = ChangeTable::default();
        inner.listing = Listing::Cold;
        inner.tree_replaced();
        Ok((placed, awaited))
    }

    /// Has the next request read the tree again if that failed.
    pub(in super::super) fn forget_failure(&self) -> VfsResult<()> {
        let mut inner = self.lock()?;
        if matches!(inner.listing, Listing::Failed(..)) {
            inner.listing = Listing::Cold;
        }
        Ok(())
    }

    pub(in super::super) fn note_base(&self, classifier: &Classifier) -> VfsResult<()> {
        self.lock()?.capture_base(classifier);
        Ok(())
    }

    /// Gives the inode of the tree entry `name` a node, if it has none yet.
    pub(in super::super) fn make_child(
        &self,
        states: &InodeStates,
        overlay: &Overlay,
        dir: InodeId,
        name: &OsStr,
    ) -> VfsResult<()> {
        let owner = states.owner();
        let owner = owner.ok_or_else(|| VfsError::internal("a checkout without changes"))?;
        let (registration, node) = {
            let mut inner = self.lock()?;
            let inner = &mut *inner;
            let (Listing::Loaded(children), Some(tree)) = (&mut inner.listing, &inner.tree) else {
                return Ok(());
            };
            let Some(child) = children.get_mut(name) else {
                return Ok(());
            };
            let Some(entry) = child.entry.clone() else {
                return Ok(());
            };
            let Some(registration) = child.reserved.take() else {
                return Ok(());
            };
            (registration, tree.child(&child.name, entry))
        };
        if let TreeNode::Directory(_) = &node {
            let (ino, parent) = (INodeNo::from(registration.ino()), INodeNo::from(dir));
            overlay.classifier().link_dir(ino, parent, name.to_owned());
        }
        let ino = states.staged(dir, registration, node).publish(&owner);
        states.made_unasked().push(ino);
        Ok(())
    }

    /// Takes the entry `name` out. Nothing is recorded.
    pub(in super::super) fn take_entry(&self, name: &OsStr) -> VfsResult<()> {
        let taken = match &mut self.lock()?.listing {
            Listing::Loaded(children) => children.take(name),
            Listing::Cold | Listing::Failed(..) | Listing::Broken => None,
        };
        // Without the lock: a number that goes back takes the one of the table.
        drop(taken);
        Ok(())
    }

    /// Adds what the new tree has under `name`. Nothing is recorded.
    pub(in super::super) fn insert_entry(
        &self,
        name: &OsStr,
        entry: TreeEntryKind,
        registration: Registration,
    ) -> VfsResult<()> {
        let name = name.to_string_lossy().into_owned();
        match &mut self.lock()?.listing {
            Listing::Loaded(children) => children.insert(name, entry, registration),
            Listing::Cold | Listing::Failed(..) | Listing::Broken => {
                return Err(VfsError::internal(
                    "a merge with a directory that is not read",
                ));
            }
        }
        Ok(())
    }

    /// Ends the merge of the directory `dir` with `tree`, which has `entries`.
    /// `changes` stay. Returns the ignored entries that gave way to one of the
    /// tree.
    pub(in super::super) fn rebase(
        &self,
        states: &Arc<InodeStates>,
        overlay: &Overlay,
        dir: InodeId,
        (tree, entries): (Option<TreeDirectory>, &TreeEntries),
        changes: BTreeMap<OsString, EntryChange>,
    ) -> VfsResult<Vec<(OsString, INodeNo)>> {
        let changed: HashSet<OsString> = changes.keys().cloned().collect();
        let made = changes.iter().filter(|(_, change)| change.is_made());
        let made: HashSet<OsString> = made.map(|(name, _)| name.clone()).collect();
        let (mut children, marker) = {
            let mut inner = self.lock()?;
            // Broken if this panics. Nobody else looks meanwhile.
            let listing = std::mem::replace(&mut inner.listing, Listing::Broken);
            let Listing::Loaded(children) = listing else {
                inner.listing = listing;
                return Err(VfsError::internal(
                    "a merge with a directory that is not read",
                ));
            };
            let kinds = entries
                .iter()
                .map(|(name, entry)| (name.into(), kind_of(entry)));
            inner.table.rebase(kinds.collect(), changes);
            inner.tree.clone_from(&tree);
            inner.tree_replaced();
            (children, inner.marker)
        };
        children.rebase(entries, &changed, marker);
        let place = Rebased {
            states,
            overlay,
            dir,
            tree,
            entries,
            changed: &changed,
            made: &made,
        };
        let settled = place.settle(&mut children);
        let mut inner = self.lock()?;
        inner.listing = Listing::Loaded(children);
        let gave_way = settled?;
        for (name, _) in &gave_way {
            // The checkout had kept the ignored entry with a change of its own.
            inner.table.forget(name);
        }
        Ok(gave_way)
    }

    /// Moves the times to `now` if the listing `changed`. `kept_ignored` are
    /// the names of kept ignored directories, for the root. Returns the time
    /// to store for the tree; `None` if none may be stored.
    pub(in super::super) fn settle_times(
        &self,
        now: SystemTime,
        changed: bool,
        kept_ignored: HashSet<OsString>,
    ) -> VfsResult<Option<SystemTime>> {
        let mut inner = self.lock()?;
        inner.kept_ignored = kept_ignored;
        if changed {
            inner.show_time(now);
        }
        let time = inner.times.map(|times| times.mtime);
        let as_in_tree = inner.tree.is_some() && inner.shows_all_after_restart();
        inner.recorded = time.filter(|_| as_in_tree);
        Ok(inner.recorded)
    }

    /// Ends the reads of the tree that somebody waits for, with `EIO`, which
    /// stands for a moment. Returns the path of the tree; `None` if nobody
    /// waits.
    pub(in super::super) fn end_waits(&self) -> VfsResult<Option<String>> {
        let mut inner = self.lock()?;
        let unread = matches!(inner.listing, Listing::Cold | Listing::Failed(..));
        if !unread || !inner.is_awaited() {
            return Ok(None);
        }
        inner.tree_replaced();
        let error = VfsError::eio("a checkout ended the read of this directory");
        inner.listing = Listing::Failed(error, Instant::now() + FAILURE_HOLD);
        Ok(inner.tree.as_ref().map(|tree| tree.origin_path.clone()))
    }
}

impl Inner {
    fn show_time(&mut self, now: SystemTime) {
        let atime = self.times.map_or(now, |times| times.atime);
        self.times = Some(Times {
            atime,
            mtime: now,
            ctime: now,
        });
    }
}

/// A directory that was merged with another tree.
struct Rebased<'a> {
    states: &'a Arc<InodeStates>,
    overlay: &'a Overlay,
    dir: InodeId,
    tree: Option<TreeDirectory>,
    entries: &'a TreeEntries,
    changed: &'a HashSet<OsString>,
    /// Those of `changed` that somebody changed after the snapshot.
    made: &'a HashSet<OsString>,
}

impl Rebased<'_> {
    /// Makes the ignored entries and the rules fit the tree. The caller holds
    /// no state lock.
    fn settle(&self, children: &mut Children) -> VfsResult<Vec<(OsString, INodeNo)>> {
        let classifier = self.overlay.classifier();
        let gave_way = self.settle_ignored(children)?;
        let dir = INodeNo::from(self.dir);
        let had_rules = classifier.dir_gitignore(dir).is_some();
        let tree = self.tree.as_ref();
        self.states.bind_rules(self.dir, tree, children)?;
        if had_rules || classifier.dir_gitignore(dir).is_some() {
            classifier.mark_rules_changed();
        }
        Ok(gave_way)
    }

    /// An ignored entry whose name the tree has now is tracked. Of the same
    /// kind it stays, as a change. Of another kind the tree wins, and the
    /// ignored one goes to `lost-*`, unless it took the name after the
    /// snapshot. A file with further names only loses this
    /// one. All as in the default jjfsd.
    fn settle_ignored(&self, children: &mut Children) -> VfsResult<Vec<(OsString, INodeNo)>> {
        let (overlay, dir) = (self.overlay, INodeNo::from(self.dir));
        let classifier = overlay.classifier();
        if !classifier.has_ignored() {
            return Ok(Vec::new());
        }
        let present = children.entries.values();
        let present = present.map(|child| INodeNo::from(child.ino)).collect();
        overlay.lose_taken(classifier.drop_gone_kids_first(dir, &present));
        let mut clashes = Vec::new();
        for child in children.entries.values() {
            let ino = INodeNo::from(child.ino);
            if let Some(in_tree) = child.in_tree
                && classifier.is_ignored_node(ino)
            {
                let name = OsString::from(&*child.name);
                let gives_way = in_tree != child.kind && !self.made.contains(&name);
                clashes.push((name, ino, gives_way));
            }
        }
        if clashes.is_empty() {
            return Ok(Vec::new());
        }
        classifier.mark_rules_changed();
        let mut gave_way = Vec::new();
        for (name, ino, gives_way) in clashes {
            if self.changed.contains(&name) && classifier.is_promotion_deferred(ino) {
                // An open file that is about to be a change of this name.
                continue;
            }
            let entry = classifier.entry_of(ino);
            let shared = entry.is_some_and(|entry| overlay.bytes_shared(&entry));
            if !gives_way && classifier.name_count(ino) <= 1 && !shared {
                classifier.unmark(ino);
                continue;
            }
            let text = name.to_string_lossy();
            let Some(entry) = self.entries.get(&*text) else {
                continue;
            };
            let registration = self.states.reserve(self.dir)?;
            let mut taken = classifier.take_name_first(ino, dir, &name);
            taken.by_directory = matches!(entry, TreeEntryKind::Tree { .. });
            overlay.lose_taken(taken);
            overlay.add_orphan(ino);
            overlay.queue_detach(ino, dir);
            drop(children.take(&name));
            if let Some(tree) = &self.tree {
                overlay
                    .clean_times()
                    .forget_tree(&join_path(&tree.origin_path, &text));
            }
            children.insert(text.into_owned(), entry.clone(), registration);
            gave_way.push((name, ino));
        }
        Ok(gave_way)
    }
}

#[cfg(test)]
mod tests {
    use core_vfs::core_vfs::types::FileType;

    use super::*;
    use crate::cas::TreeId;
    use crate::marker_tree::MARKER_NAME;

    /// As at the first listing: whatever the new tree has under its name.
    #[test]
    fn the_marker_is_no_entry_of_the_new_tree() {
        let marker = InodeId::new(7);
        let mut children = Children::default();
        children.add(MARKER_NAME.to_owned(), marker, FileType::Directory);
        let tree_id = TreeId::new(vec![1]);
        let entry = TreeEntryKind::Tree { tree_id };
        let entries = [(MARKER_NAME.to_owned(), entry)].into();
        children.rebase(&entries, &HashSet::new(), Some(marker));
        assert_eq!(children.tree_kind(MARKER_NAME), None);
    }
}
