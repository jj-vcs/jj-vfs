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

//! [`Nodes`] over the states of a workspace, for whoever has its exclusive
//! guard.
//!
//! * **Never less than there is.** What is left out of a snapshot is deleted by
//!   the commit made from it. So a node that cannot be read is an error, never
//!   `None`: a state that a panic left half changed, an inode whose lock a
//!   panic in the core poisoned, a directory that did not get back all that an
//!   earlier jjfsd left there, an inode that is in the store without a state.
//!   [`LockedNodes::blame`] says which path it was.
//! * **Nothing waits here.** A tree or a rule file that is not here is noted
//!   (see [`LockedNodes::missed`]), and the caller fetches it with no lock held
//!   and comes back. If that fails, the walk is in doubt: what is in doubt is
//!   reported, never hidden.
//! * **One node at a time:** each is behind its own lock, and the walk lets go
//!   of one before it asks for the next.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::ops::DerefMut;
use std::path::PathBuf;
use std::sync::Arc;

use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_reimpl::types::INodeNo;

use super::answers::Answers;
use super::answers::Missed;
use super::checkout::write_back::Replaced;
use super::checkout::write_back::WriteBack;
use super::file::ChangePlan;
use super::file::FileState;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::symlink::SymlinkState;
use crate::cas::FileId;
use crate::cas::TreeId;
use crate::classify::index_error;
use crate::local_file::LocalFile;
use crate::name_rules::ChangeTable;
use crate::nodes::DirectoryNode;
use crate::nodes::JjSymlinkState;
use crate::nodes::MergeNodes as _;
use crate::nodes::Nodes;
use crate::nodes::Reach;
use crate::nodes::Reachable;
use crate::nodes::SplitCopy;
use crate::overlay::Overlay;
use crate::overlay::TreeListing;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;
use crate::snapshot::join_path;

/// The nodes of a workspace that nobody else changes meanwhile.
pub(super) struct LockedNodes<'a> {
    pub(super) states: &'a Arc<InodeStates>,
    pub(super) overlay: &'a Overlay,
    /// What was fetched for this.
    answers: &'a Answers,
    /// What is in neither of them.
    missed: RefCell<Missed>,
    /// The directory `.jj` in the root.
    marker: Option<INodeNo>,
    /// The files whose content a checkout lacks.
    pub(super) lacks: Vec<InodeId>,
    /// For a checkout, which first has the kernel write back what is stored in
    /// the files that it replaces.
    pub(super) write_back: Option<&'a WriteBack<'a>>,
    /// The files that are still to be written back.
    pub(super) replaces: Vec<Replaced>,
    /// What got other content while somebody waited for the old.
    pub(super) awaited: BTreeSet<INodeNo>,
    /// Keeps the node that was handed out last.
    current: Option<Node>,
    /// The directories whose entries were asked for, in that order, for the
    /// errors.
    listed: Vec<INodeNo>,
    /// What could not be read.
    failed: Option<INodeNo>,
    /// Why a name is still a link, although it is not ignored any more.
    unsplit: Option<VfsError>,
    /// A change that may be of an ignored file (see [`Nodes::note_in_doubt`]).
    in_doubt: Option<String>,
}

impl<'a> LockedNodes<'a> {
    /// The caller has the exclusive guard for as long as this lives.
    pub(super) fn new(
        states: &'a Arc<InodeStates>,
        overlay: &'a Overlay,
        answers: &'a Answers,
    ) -> Self {
        Self {
            states,
            overlay,
            answers,
            missed: RefCell::default(),
            marker: states.marker().map(INodeNo::from),
            lacks: Vec::new(),
            write_back: None,
            replaces: Vec::new(),
            awaited: BTreeSet::new(),
            current: None,
            listed: Vec::new(),
            failed: None,
            unsplit: None,
            in_doubt: None,
        }
    }

    /// What had to be left in doubt, as it is not here.
    pub(super) fn missed(&self) -> bool {
        !self.missed.borrow().is_empty()
    }

    pub(super) fn into_missed(self) -> Missed {
        self.missed.into_inner()
    }

    /// The path of a change that may be of an ignored file, if the walk found
    /// one.
    pub(super) fn in_doubt(&self) -> Option<&str> {
        self.in_doubt.as_deref()
    }

    /// Fails if a name could not get a file of its own.
    pub(super) fn check_splits(&mut self) -> VfsResult<()> {
        self.unsplit.take().map_or(Ok(()), Err)
    }

    /// `error`, which the walk ended with, with the path of the node that could
    /// not be read, if it was one.
    pub(super) fn blame(&self, error: VfsError) -> VfsError {
        match self.failed {
            Some(ino) => VfsError::new(error.kind(), format!("{}: {error}", self.path(ino))),
            None => error,
        }
    }

    fn path(&self, mut ino: INodeNo) -> String {
        let mut path = String::new();
        let mut listed = &self.listed[..];
        // A directory is listed after its parent, so this ends at the root.
        while let Some((at, name)) = self.name_in(listed, ino) {
            path = if path.is_empty() {
                name
            } else {
                join_path(&name, &path)
            };
            (ino, listed) = (listed[at], &listed[..at]);
        }
        if path.is_empty() {
            "the root directory".to_owned()
        } else {
            path
        }
    }

    /// The last one of `listed` that has the node `ino`, and the name it has
    /// there. Looks through all of them, so only for an error.
    fn name_in(&self, listed: &[INodeNo], ino: INodeNo) -> Option<(usize, String)> {
        listed.iter().enumerate().rev().find_map(|(at, dir)| {
            let Some(Node::Directory(state)) = self.states.node(InodeId::from(*dir)) else {
                return None;
            };
            let entries = state.entries().ok()?.into_iter();
            let mut names = entries.filter_map(|(name, child, _)| (child == ino).then_some(name));
            Some((at, names.next()?.to_string_lossy().into_owned()))
        })
    }

    /// The node `ino`; `None` if the store does not have it, and for the
    /// marker, which is nobody's change.
    pub(super) fn node(&mut self, ino: INodeNo) -> VfsResult<Option<Node>> {
        if self.marker == Some(ino) {
            return Ok(None);
        }
        let found = self.states.whole_node(InodeId::from(ino));
        self.noted(ino, found)
    }

    /// Nothing may be recorded any more for the path of the file or symlink
    /// `ino` if it has lost its last name.
    pub(super) fn detached(&mut self, ino: INodeNo) -> VfsResult<()> {
        if !matches!(self.states.is_named(ino.into()), Some(Ok(false))) {
            return Ok(());
        }
        match self.node(ino)? {
            Some(Node::File(state)) => state.unlink(),
            Some(Node::Symlink(state)) => state.unlink(),
            Some(Node::Directory(_)) | None => Ok(()),
        }
    }

    fn noted<T>(&mut self, ino: INodeNo, result: VfsResult<T>) -> VfsResult<T> {
        if result.is_err() {
            self.failed = Some(ino);
        }
        result
    }
}

impl Nodes for LockedNodes<'_> {
    fn directory(&mut self, ino: INodeNo) -> VfsResult<Option<DirectoryNode>> {
        let Some(Node::Directory(state)) = self.node(ino)? else {
            return Ok(None);
        };
        let node = state.as_node();
        self.noted(ino, node).map(Some)
    }

    fn children(&mut self, ino: INodeNo) -> VfsResult<Vec<(OsString, INodeNo, FileType)>> {
        let Some(Node::Directory(state)) = self.node(ino)? else {
            return Ok(Vec::new());
        };
        let children = state.entries();
        let children = self.noted(ino, children)?;
        self.listed.push(ino);
        Ok(children)
    }

    fn child_nodes(&mut self, ino: INodeNo) -> VfsResult<Vec<(INodeNo, FileType)>> {
        let Some(Node::Directory(state)) = self.node(ino)? else {
            return Ok(Vec::new());
        };
        let children = state.child_nodes();
        let children = self.noted(ino, children)?;
        self.listed.push(ino);
        Ok(children)
    }

    fn changes(&mut self, ino: INodeNo) -> VfsResult<Option<impl DerefMut<Target = ChangeTable>>> {
        self.current = self.node(ino)?;
        let Some(Node::Directory(state)) = &self.current else {
            return Ok(None);
        };
        let table = state.changed_names();
        if table.is_err() {
            self.failed = Some(ino);
        }
        table.map(Some)
    }

    fn file(&mut self, ino: INodeNo) -> VfsResult<Option<impl DerefMut<Target = LocalFile>>> {
        self.current = self.node(ino)?;
        let Some(Node::File(state)) = &self.current else {
            return Ok(None);
        };
        let file = state.locked();
        if file.is_err() {
            self.failed = Some(ino);
        }
        file.map(Some)
    }

    fn symlink(
        &mut self,
        ino: INodeNo,
    ) -> VfsResult<Option<impl DerefMut<Target = JjSymlinkState>>> {
        self.current = self.node(ino)?;
        let Some(Node::Symlink(state)) = &self.current else {
            return Ok(None);
        };
        let symlink = state.locked();
        if symlink.is_err() {
            self.failed = Some(ino);
        }
        symlink.map(Some)
    }

    /// Notes it as missed if it is not here. A lookup fetches it, but a name
    /// can move without one: until the kernel has forgotten what a checkout
    /// replaced, it renames by what it has cached.
    fn load_target(&mut self, ino: INodeNo) -> VfsResult<()> {
        let known = self
            .symlink(ino)?
            .is_none_or(|symlink| symlink.target().is_some());
        if known {
            return Ok(());
        }
        let id = InodeId::from(ino);
        if let Some(error) = self.answers.target_error(id) {
            let error = error.clone();
            return self.noted(ino, Err(error));
        }
        self.missed.borrow_mut().targets.insert(id);
        Ok(())
    }

    /// One lookup, where the default takes three.
    fn is_dirty(&mut self, ino: INodeNo, kind: FileType) -> VfsResult<bool> {
        if !matches!(kind, FileType::RegularFile | FileType::Symlink) {
            return Ok(false);
        }
        let dirty = match (self.node(ino)?, kind) {
            (Some(Node::File(state)), FileType::RegularFile) => {
                state.locked().map(|file| file.is_dirty())
            }
            (Some(Node::Symlink(state)), FileType::Symlink) => {
                state.locked().map(|symlink| symlink.is_dirty())
            }
            _ => Ok(false),
        };
        self.noted(ino, dirty)
    }

    fn is_known(&self, ino: INodeNo) -> bool {
        self.states.is_in_store(InodeId::from(ino))
    }

    /// Only a checkout meets an entry that nobody has looked up yet.
    fn register(&mut self, parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<()> {
        if !self.is_known(ino)
            && let Some(Node::Directory(directory)) = self.node(parent)?
        {
            directory.make_child(self.states, self.overlay, parent.into(), name)?;
        }
        let known = self.is_known(ino).then_some(());
        let known = known.ok_or_else(|| VfsError::internal("a changed node is gone"));
        self.noted(ino, known)
    }

    fn reach(&mut self, _parent: INodeNo, _name: &OsStr, ino: INodeNo) -> VfsResult<bool> {
        Ok(self.is_known(ino))
    }

    /// Notes it as missed if it is not here.
    fn has_content(&mut self, ino: INodeNo) -> VfsResult<bool> {
        let Some(Node::File(file)) = self.node(ino)? else {
            return Ok(true);
        };
        let plan = file.now().and_then(|now| file.plan_change(None, now));
        if let ChangePlan::Ready(_) = self.noted(ino, plan)? {
            return Ok(true);
        }
        let ino = InodeId::from(ino);
        if !self.answers.is_unread(ino) {
            self.missed.borrow_mut().contents.insert(ino);
        }
        Ok(false)
    }

    fn demote_clean_file(&mut self, ino: INodeNo, target: PathBuf) -> VfsResult<Option<Persist>> {
        self.copy_for_overlay(ino, &target)?;
        self.become_overlay(ino, target.clone())?;
        let file = self.file(ino)?;
        Ok(file.map(|file| file.overlay_entry(&target)))
    }

    /// The record of the link gives way to that of the new node in one step, so
    /// a kill finds one or the other.
    fn split_off(
        &mut self,
        ino: INodeNo,
        parent: INodeNo,
        name: &OsStr,
        copy: SplitCopy,
        generation: u64,
    ) -> VfsResult<bool> {
        let overlay = self.overlay;
        let classifier = overlay.classifier();
        overlay.test_point("split:begin");
        let Some(Node::Directory(directory)) = self.node(parent)? else {
            return Err(VfsError::internal("not a workspace directory"));
        };
        let (old, dir) = (InodeId::from(ino), InodeId::from(parent));
        let path = classifier.dir_path(parent);
        let path = path.ok_or_else(|| VfsError::internal("a directory without a path"))?;
        let text = name.to_string_lossy();
        let path = join_path(&path, &text);
        let place = (&*path, parent, &*text);
        let registration = self.states.reserve(dir)?;
        let new = registration.ino().into();
        let node = match copy {
            SplitCopy::File(mut file) => {
                let link = self.file(ino)?.map(|mut link| link.dirty_attr(&RealClock));
                let link = link.ok_or_else(|| VfsError::internal("the link is no file"))??;
                let bytes = overlay.new_ignored_path();
                file.move_bytes_to(bytes.clone(), (link.atime, link.mtime))?;
                overlay.test_point("split:kept");
                let recorded = overlay.record_change(place, &file.overlay_entry(&bytes), new);
                if let Err(error) = recorded {
                    // Nothing names them, and the link has its own.
                    if let Err(error) = std::fs::remove_file(&bytes) {
                        tracing::warn!("cannot remove {}: {error}", bytes.display());
                    }
                    return Err(index_error(&error));
                }
                file.own_bytes_by(overlay.classifier_handle());
                Node::File(Arc::new(FileState::local(
                    *file,
                    dir,
                    &name.to_string_lossy(),
                )))
            }
            SplitCopy::Symlink(symlink) => {
                let target = symlink.target().unwrap_or_default().to_owned();
                let entry = Persist {
                    kind: PersistKind::Symlink,
                    data: target,
                    perm: None,
                };
                let recorded = overlay.record_changed_link(place, &entry, new);
                recorded.map_err(|error| index_error(&error))?;
                let place = (dir, name.to_string_lossy().into_owned());
                Node::Symlink(Arc::new(SymlinkState::new_at(place, symlink, None)))
            }
        };
        overlay.test_point("split:recorded");
        let new = self.states.publish_local(dir, registration, node)?;
        directory.split(classifier, name, (old, new), generation)?;
        self.states.remove_name(old, dir);
        overlay.test_point("split:done");
        Ok(true)
    }

    /// Fails the snapshot, which would leave out a change: see
    /// [`Self::check_splits`].
    fn not_split(&mut self, parent: INodeNo, name: &OsStr, error: VfsError) {
        let dir = self.overlay.classifier().dir_path(parent);
        let path = join_path(&dir.unwrap_or_default(), &name.to_string_lossy());
        let text = format!("cannot give {path}, which is not ignored any more, its own file");
        let named = VfsError::new(error.kind(), format!("{text}: {error}"));
        let named = named.with_errno(error.errno());
        self.unsplit.get_or_insert(named);
    }

    fn note_in_doubt(&mut self, path: &str) {
        self.in_doubt.get_or_insert_with(|| path.to_owned());
    }

    fn listing(&self, path: &str, tree_id: &TreeId) -> Option<Arc<TreeListing>> {
        let kept = self.overlay.kept_listing(tree_id);
        if kept.is_some() {
            return kept;
        }
        self.answers.tree(tree_id).unwrap_or_else(|| {
            let mut missed = self.missed.borrow_mut();
            missed.trees.insert(tree_id.clone(), path.to_owned());
            None
        })
    }

    fn rule_file(&self, file_id: &FileId, origin_path: &str) -> Option<Vec<u8>> {
        self.answers.rules(file_id).unwrap_or_else(|| {
            let mut missed = self.missed.borrow_mut();
            missed.rules.insert(file_id.clone(), origin_path.to_owned());
            None
        })
    }
}

impl Reachable for LockedNodes<'_> {
    /// What cannot be read counts as open: then its bytes stay.
    fn reach_of(&self, ino: INodeNo) -> Option<Reach> {
        let ino = InodeId::from(ino);
        let named = self.states.is_named(ino)?;
        let open = match self.states.file(ino) {
            Some(file) => file.is_open().unwrap_or(true),
            None => false,
        };
        Some(Reach {
            named: matches!(named, Ok(true)),
            open: open || named.is_err(),
        })
    }

    fn detach(&mut self, ino: INodeNo, parent: INodeNo) {
        self.states.remove_name(ino.into(), parent.into());
        if let Err(error) = self.detached(ino) {
            tracing::warn!("inode {ino} lost a name, but is broken: {error}");
        }
    }

    fn unreached_file(&mut self, ino: INodeNo) -> Option<impl DerefMut<Target = LocalFile>> {
        self.current = self.states.file(ino.into()).map(Node::File);
        match &self.current {
            Some(Node::File(state)) => state.locked().ok(),
            _ => None,
        }
    }
}
