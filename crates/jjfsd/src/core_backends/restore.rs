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

//! Brings back what an earlier jjfsd left in the state directory.
//!
//! * **When a directory is listed,** before anybody sees the listing. The
//!   [`Overlay`] has read its index at the start and keeps each record until
//!   then. So a start reads no tree for them, but see
//!   [`super::Workspace::restore_links`].
//! * **Once.** A record that was taken is nowhere else in memory. The caller
//!   has the workspace for itself, and if this fails, the directory must fail
//!   too: a listing that lacks a user's file is worse than none.
//! * **The rules are those of the default jjfsd** (see
//!   [`crate::name_rules::restored`]). What had a name that the tree has now is
//!   an edit of that file, whatever tree the workspace is at by now. It takes a
//!   generation, which announces it. What the tree lacks counts as ignored
//!   until a snapshot asks the rules.
//! * **Bytes that go missing later are an error,** never an empty file: the
//!   start has dropped every record that has no bytes.
//! * **Nothing is deleted.** What can have no name goes to `lost-*`.
//! * **The nodes are in the store at once,** with the only state there is of
//!   them. So they must never be evicted.

use std::ffi::OsString;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_reimpl::types::INodeNo;

use super::directory::Children;
use super::directory::DirectoryState;
use super::file::FileState;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::inode_states::Registration;
use super::symlink::SymlinkState;
use crate::classify::OVERLAY_GENERATION;
use crate::clean_times::DEFAULT_MODE;
use crate::clean_times::NewDirectory;
use crate::local_file::LocalFile;
use crate::marker_tree::MARKER_NAME;
use crate::name_rules::Restored;
use crate::name_rules::restored;
use crate::nodes::JjSymlinkState;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;
use crate::snapshot::join_path;

#[cfg(test)]
pub(super) mod tests;

/// What directories show of which nothing is kept.
const DEFAULT: NewDirectory = NewDirectory {
    mode: DEFAULT_MODE,
    time: None,
};

/// A directory whose entries come back.
struct Place<'a> {
    states: &'a Arc<InodeStates>,
    overlay: &'a Arc<Overlay>,
    ino: InodeId,
    /// In the mount.
    path: String,
}

/// Adds to `children`, what the tree has in the directory `ino`, all that the
/// index has at and below it. The caller holds the exclusive guard and no other
/// lock.
pub(super) fn restore(
    states: &Arc<InodeStates>,
    overlay: &Arc<Overlay>,
    ino: InodeId,
    path: String,
    children: &mut Children,
) -> VfsResult<()> {
    let place = Place {
        states,
        overlay,
        ino,
        path,
    };
    place.restore(children)
}

impl Place<'_> {
    fn restore(&self, children: &mut Children) -> VfsResult<()> {
        let classifier = self.overlay.classifier();
        for (name, entry) in self.overlay.take_restored_children(&self.path) {
            let path = join_path(&self.path, &name);
            let shared = self.overlay.bytes_shared(&entry);
            let in_tree = children.tree_kind(&name);
            let in_tree = in_tree.map(|kind| kind == FileType::Directory);
            match restored(&entry.kind, in_tree, shared, self.is_marker(&name)) {
                Restored::Entry => self.add(name, path, entry, shared, children)?,
                // Its own records come back when it is listed.
                Restored::TreeDirectory => {}
                Restored::ForgetRecord => classifier.forget_record(&path, &entry),
                Restored::Change => self.change(&name, &path, &entry, children)?,
                Restored::SetAside => self.overlay.lose_restored(&path, &entry),
            }
        }
        // Directories without a record that hold entries with one: the tree
        // had them before, and lacks them now, or has a file there.
        for name in self.overlay.pending_subdirs(&self.path) {
            let path = join_path(&self.path, &name);
            match children.kind(&name) {
                Some(FileType::Directory) => {}
                // Of the tree, or one that has just come back. Nobody can list
                // it, so this would wait for ever and fail every snapshot.
                Some(_) => self.overlay.lose_below(&path),
                None => {
                    let registration = self.states.reserve(self.ino)?;
                    let ino = INodeNo::from(registration.ino());
                    classifier.link_dir(ino, INodeNo::from(self.ino), OsString::from(&name));
                    let kept = self.overlay.clean_times().new_directory(&path);
                    let kept = kept.unwrap_or(DEFAULT);
                    self.add_directory(name, path, kept, registration, children)?;
                }
            }
        }
        // Empty directories did not come back.
        let times = self.overlay.clean_times();
        times.retain_new(&self.path, |name| children.contains(name));
        Ok(())
    }

    /// Whether `name` is one that no file of the user's can have here.
    fn is_marker(&self, name: &str) -> bool {
        self.ino == InodeId::ROOT && name == MARKER_NAME
    }

    /// Makes a node for the record `entry`. `shared`: other records name the
    /// same bytes, so that they are names of one file.
    fn add(
        &self,
        name: String,
        path: String,
        entry: Persist,
        shared: bool,
        children: &mut Children,
    ) -> VfsResult<()> {
        let classifier = self.overlay.classifier();
        let parent = INodeNo::from(self.ino);
        if shared && let Some(ino) = self.overlay.link_inode(&entry) {
            classifier.restore_link(ino, parent, OsString::from(&name));
            let ino = InodeId::from(ino);
            self.states.add_name(ino, self.ino)?;
            children.add(name, ino, FileType::RegularFile);
            return Ok(());
        }
        let registration = self.states.reserve(self.ino)?;
        let ino = INodeNo::from(registration.ino());
        classifier.restore_ignored(ino, parent, OsString::from(&name), entry.clone());
        let (kind, node) = match entry.kind {
            PersistKind::File { executable } => {
                if shared {
                    self.overlay.set_link_inode(&entry, ino);
                }
                let mut file = LocalFile::restored_overlay(
                    self.overlay.restored_data_path(&entry),
                    executable,
                    entry.perm,
                    ino,
                    self.overlay.lost_dir(),
                    self.overlay.lent_before_start(),
                );
                file.local.unwritten = false;
                file.own_bytes_by(self.overlay.classifier_handle());
                let state = Arc::new(FileState::local(file, self.ino, &name));
                (FileType::RegularFile, Node::File(state))
            }
            PersistKind::Symlink => {
                let time = self.overlay.clean_times().new_symlink(&path, &entry.data);
                let symlink = JjSymlinkState::Local {
                    target: entry.data,
                    generation: OVERLAY_GENERATION,
                };
                let place = (self.ino, name.clone());
                let state = Arc::new(SymlinkState::new_at(place, symlink, time));
                (FileType::Symlink, Node::Symlink(state))
            }
            PersistKind::Dir => {
                // Its record can be from before a rename that made it visible.
                let mode = entry.perm.unwrap_or(DEFAULT.mode);
                let kept = self.overlay.clean_times().new_directory(&path);
                let kept = kept.filter(|kept| kept.mode == mode);
                let kept = kept.unwrap_or(NewDirectory { mode, time: None });
                return self.add_directory(name, path, kept, registration, children);
            }
        };
        let ino = self.states.publish_local(self.ino, registration, node)?;
        children.add(name, ino, kind);
        Ok(())
    }

    /// Makes the directory `path`, whose place the classifier knows, with all
    /// that comes back in it.
    fn add_directory(
        &self,
        name: String,
        path: String,
        kept: NewDirectory,
        registration: Registration,
        children: &mut Children,
    ) -> VfsResult<()> {
        let mut entries = Children::default();
        let below = Place {
            ino: registration.ino(),
            path,
            ..*self
        };
        below.restore(&mut entries)?;
        self.states.bind_rules(below.ino, None, &mut entries)?;
        let node = Node::Directory(Arc::new(DirectoryState::restored(entries, kept)));
        let ino = self.states.publish_local(self.ino, registration, node)?;
        children.add(name, ino, FileType::Directory);
        Ok(())
    }

    /// Makes the tree entry `name` a changed file with the bytes of `entry`.
    /// The record stays until a checkout brings the change back: until then
    /// the bytes are nowhere else.
    fn change(
        &self,
        name: &str,
        path: &str,
        entry: &Persist,
        children: &mut Children,
    ) -> VfsResult<()> {
        let executable = matches!(entry.kind, PersistKind::File { executable: true });
        let mode = entry.perm.unwrap_or(if executable { 0o755 } else { 0o644 });
        let bytes = self.overlay.restored_data_path(entry);
        let mut file = LocalFile::new_empty(bytes, self.overlay.record_mutation(), mode);
        // It can have been an ignored file until now.
        file.may_be_mapped(self.overlay.lost_dir(), self.overlay.lent_before_start());
        file.local.unwritten = false;
        file.own_bytes_by(self.overlay.classifier_handle());
        // With a later time, the restart alone would make a build run again.
        if let Err(error) = file.take_times_of_bytes() {
            tracing::warn!("{path} shows the time of this start: {error}");
        }
        let registration = match children.replace(name, FileType::RegularFile) {
            Some(registration) => registration,
            None => self.states.reserve(self.ino)?,
        };
        let node = Node::File(Arc::new(FileState::local(file, self.ino, name)));
        let ino = self.states.publish_local(self.ino, registration, node)?;
        let owner = INodeNo::from(ino);
        self.overlay.classifier().retain_record(path, entry, owner);
        Ok(())
    }
}
