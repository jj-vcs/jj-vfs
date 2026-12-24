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

//! How the entries of a directory come and go.
//!
//! * **In this order:** what can be missing or refused, the bytes file, the
//!   record in the index, the state in memory. A request that lacks something
//!   of jj-daemon's or that fails leaves everything as it was. Nothing after
//!   the record can fail. So a restart finds a new file from the moment it is
//!   answered, and an empty bytes file without a record at the worst.
//! * **The inode locks order it.** The core holds that of the directory, and
//!   that of an entry that goes. The guard is held with others, so no lookup in
//!   another directory waits while the index is written.
//! * **Every new file or symlink has a record,** like every changed file. For
//!   an ignored one it says that. A record of another one is kept until a
//!   checkout has it in its tree.
//! * **A deletion is in no record** if the tree has the name: after a crash it
//!   is back as in the tree, as with the default jjfsd. The record of what was
//!   deleted goes, but if the disk refuses that line, a crash can bring the
//!   file back, too.
//! * **A file without a name** lives on while it is open. It writes no record
//!   from then on: its path may belong to another file by now, whose record
//!   that would replace.

use std::ffi::OsStr;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_reimpl::types::INodeNo;

use super::Missing;
use super::NotLocal;
use super::answers::NewName;
use super::change::Prepared;
use super::directory::Children;
use super::directory::DirectoryBinding;
use super::directory::DirectoryState;
use super::file::FileState;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::inode_states::Registration;
use super::read_only;
use super::symlink::SymlinkState;
use crate::classify::GITIGNORE_NAME;
use crate::classify::OVERLAY_GENERATION;
use crate::classify::index_error;
use crate::local_file::LocalFile;
use crate::name_rules::EntryChange;
use crate::name_rules::already_exists;
use crate::name_rules::check_name;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;
use crate::snapshot::join_path;

/// The longest name that can be made or looked up, in bytes, as on Linux and
/// with the default jjfsd.
pub(super) const NAME_MAX: usize = 255;

/// A name before it changes.
struct Before<'a> {
    name: &'a OsStr,
    text: &'a str,
    /// Of the directory, in the mount.
    dir_path: String,
    /// Of the tree that the directory was read from, if any.
    base_path: Option<String>,
    /// What that tree has under the name.
    base_kind: Option<FileType>,
    /// What has the name now.
    child: Option<(InodeId, FileType)>,
}

impl Before<'_> {
    /// Its path in the tree, which is what times are stored for.
    fn tree_path(&self) -> Option<String> {
        Some(join_path(self.base_path.as_ref()?, self.text))
    }

    /// Its path in the mount, which is what records are for.
    fn path(&self) -> String {
        join_path(&self.dir_path, self.text)
    }
}

/// An entry that is about to be made.
struct NewEntry<'a> {
    states: Arc<InodeStates>,
    overlay: Arc<Overlay>,
    before: Before<'a>,
    ignored: bool,
    registration: Registration,
}

impl NewEntry<'_> {
    fn ino(&self) -> INodeNo {
        INodeNo::from(self.registration.ino())
    }
}

impl DirectoryBinding {
    /// Runs `change`. A panic in it is the last thing that changes here, as in
    /// [`super::Workspace`], and the core gets an error. Unwinding through the
    /// core would poison its lock of this directory, and then nothing in it
    /// could be looked up any more.
    pub(super) fn change_names<T>(
        &self,
        change: impl FnOnce(&Self) -> VfsResult<T>,
    ) -> VfsResult<T> {
        let states = self.states()?;
        // One that waited for the directory while another panicked.
        if states.changes_ended() {
            return Err(read_only());
        }
        // Nothing half done is seen by a further change: there is none.
        let done = catch_unwind(AssertUnwindSafe(|| change(self)));
        done.unwrap_or_else(|_panic| {
            tracing::error!(directory = %self.ino(), "a change of a name in it panicked");
            states.end_changes();
            // If the panic came under this lock, every use of it fails already.
            if let Ok(mut inner) = self.lock() {
                inner.half_changed = true;
            }
            Err(VfsError::internal("a change of a name panicked"))
        })
    }

    /// `EROFS` if there can be no changes.
    fn changes(&self) -> VfsResult<(Arc<InodeStates>, Arc<Overlay>)> {
        let states = self.states()?;
        let overlay = states.overlay().cloned().ok_or_else(read_only)?;
        Ok((states, overlay))
    }

    /// Looks at `name`, which is to change. Fails if the listing is not here.
    fn before<'a>(&self, overlay: &Overlay, name: &'a OsStr) -> VfsResult<Before<'a>> {
        check_name(name, self.ino() == InodeId::ROOT)?;
        let text = name
            .to_str()
            .ok_or_else(|| VfsError::invalid_argument("not UTF-8"))?;
        let classifier = overlay.classifier();
        // A directory that was removed has no place for a name.
        let gone = || VfsError::from_errno(libc::ENOENT);
        let dir_path = classifier
            .dir_path(INodeNo::from(self.ino()))
            .ok_or_else(gone)?;
        let mut inner = self.lock()?;
        if inner.unlinked {
            return Err(gone());
        }
        let children = self.children(&mut inner)?;
        let child = children.get(name).map(|child| (child.ino, child.kind));
        inner.capture_base(classifier);
        Ok(Before {
            name,
            text,
            dir_path,
            base_path: inner.tree.as_ref().map(|tree| tree.origin_path.clone()),
            base_kind: inner.table.base_kind(name),
            child,
        })
    }

    /// Whether the new entry is ignored. Fails if something is missing to tell.
    fn is_ignored(
        &self,
        states: &InodeStates,
        overlay: &Overlay,
        before: &Before<'_>,
        is_dir: bool,
    ) -> VfsResult<bool> {
        let new = NewName {
            dir: self.ino(),
            base_path: before.base_path.as_deref(),
            name: before.name,
            is_dir,
            base_kind: before.base_kind,
        };
        new.is_ignored(overlay, &states.answers()).ok_or_else(|| {
            let missing = Missing::Answers {
                name: before.name.to_owned(),
                is_dir,
            };
            NotLocal::error(self.ino(), missing, &before.dir_path)
        })
    }

    /// Looks whether `name` is free, and what a new entry there is.
    fn new_entry<'a>(&self, name: &'a OsStr, is_dir: bool) -> VfsResult<NewEntry<'a>> {
        let (states, overlay) = self.changes()?;
        if name.len() > NAME_MAX {
            return Err(VfsError::from_errno(libc::ENAMETOOLONG));
        }
        let before = self.before(&overlay, name)?;
        if before.child.is_some() {
            return Err(already_exists(name));
        }
        let ignored = self.is_ignored(&states, &overlay, &before, is_dir)?;
        let registration = states.reserve(self.ino())?;
        Ok(NewEntry {
            states,
            overlay,
            before,
            ignored,
            registration,
        })
    }

    /// Makes an empty file with the mode `perm`.
    pub(super) fn make_file(&self, name: &OsStr, perm: u16) -> VfsResult<InodeId> {
        let new = self.new_entry(name, false)?;
        let (overlay, ino) = (&new.overlay, new.ino());
        let classifier = overlay.classifier();
        let bytes = Prepared::empty(overlay, 0)?;
        let data = bytes.path().file_name().unwrap_or_default();
        let entry = Persist {
            kind: PersistKind::File {
                executable: perm & 0o111 != 0,
            },
            data: data.to_string_lossy().into_owned(),
            perm: Some(perm),
        };
        overlay.test_point("create:kept");
        let recorded = if new.ignored {
            classifier.record_new(self.ino().into(), &name.to_owned(), &entry)
        } else {
            classifier.record_change(&new.before.path(), &entry, ino)
        };
        recorded.map_err(|error| index_error(&error))?;
        overlay.test_point("create:recorded");

        let bytes = bytes.use_up();
        let (mut file, change) = if new.ignored {
            (LocalFile::new_overlay(bytes, perm, ino), None)
        } else {
            let generation = overlay.record_mutation();
            let file = LocalFile::new_empty(bytes, generation, perm);
            (file, Some(generation))
        };
        file.local.unwritten = false;
        file.own_bytes_by(overlay.classifier_handle());
        if name == GITIGNORE_NAME {
            file.attach_rules(classifier.cell_for(ino));
        }
        let node = Node::File(Arc::new(FileState::local(file)));
        self.show(new, node, entry, change)
    }

    /// Makes a symlink. Like a file, it has a record in any case: nothing else
    /// here says its target.
    pub(super) fn make_symlink(&self, name: &OsStr, target: &OsStr) -> VfsResult<InodeId> {
        let target = target
            .to_str()
            .ok_or_else(|| VfsError::invalid_argument("not UTF-8"))?;
        let new = self.new_entry(name, false)?;
        let classifier = new.overlay.classifier();
        let entry = Persist {
            kind: PersistKind::Symlink,
            data: target.to_owned(),
            perm: None,
        };
        let recorded = if new.ignored {
            classifier.record_new(self.ino().into(), &name.to_owned(), &entry)
        } else {
            classifier.record_changed_link(&new.before.path(), &entry, new.ino())
        };
        recorded.map_err(|error| index_error(&error))?;
        new.overlay.test_point("symlink:recorded");
        let change = (!new.ignored).then(|| new.overlay.record_mutation());
        let state = SymlinkState::local(target.to_owned(), change.unwrap_or(OVERLAY_GENERATION));
        let node = Node::Symlink(Arc::new(state));
        self.show(new, node, entry, change)
    }

    /// Makes an empty directory with the mode `perm`. Only an ignored one has a
    /// record: jj has no empty directories, so another one lives as long as
    /// this jjfsd, as with the default one. What is made in it brings it back.
    pub(super) fn make_directory(&self, name: &OsStr, perm: u16) -> VfsResult<InodeId> {
        let new = self.new_entry(name, true)?;
        let classifier = new.overlay.classifier();
        let entry = Persist {
            kind: PersistKind::Dir,
            data: String::new(),
            perm: Some(perm),
        };
        let (parent, owned) = (INodeNo::from(self.ino()), name.to_owned());
        if new.ignored {
            let recorded = classifier.record_new(parent, &owned, &entry);
            recorded.map_err(|error| index_error(&error))?;
        }
        new.overlay.test_point("mkdir:recorded");
        classifier.link_dir(new.ino(), parent, owned);
        let mut children = Children::default();
        // It has no rules yet, which is not the same as rules nobody knows.
        let ino = new.registration.ino();
        new.states.bind_rules(ino, None, &mut children)?;
        let node = Node::Directory(Arc::new(DirectoryState::local(children, perm)));
        let change = (!new.ignored).then(|| new.overlay.record_mutation());
        self.show(new, node, entry, change)
    }

    /// Gives the directory itself the mode `perm`. Only an ignored one keeps it
    /// over a restart: jj records none.
    pub(super) fn change_mode(&self, perm: u16) -> VfsResult<()> {
        let (_, overlay) = self.changes()?;
        let (classifier, ino) = (overlay.classifier(), INodeNo::from(self.ino()));
        let recorded = classifier.record_perm(ino, perm);
        recorded.map_err(|error| index_error(&error))?;
        overlay.test_point("chmod:recorded");
        classifier.set_perm(ino, perm);
        self.lock()?.mode = perm;
        Ok(())
    }

    /// Lists the new entry, whose record is written, if it has one.
    fn show(
        &self,
        new: NewEntry<'_>,
        node: Node,
        entry: Persist,
        change: Option<u64>,
    ) -> VfsResult<InodeId> {
        let kind = match node {
            Node::File(_) => FileType::RegularFile,
            Node::Symlink(_) => FileType::Symlink,
            Node::Directory(_) => FileType::Directory,
        };
        let NewEntry {
            states,
            overlay,
            before,
            ignored,
            registration,
        } = new;
        if ignored {
            let (ino, dir) = (registration.ino().into(), self.ino().into());
            let name = before.name.to_owned();
            overlay.classifier().mark_ignored(ino, dir, name, entry);
        }
        let ino = states.publish_local(self.ino(), registration, node)?;
        overlay.test_point("create:published");
        {
            let mut inner = self.lock()?;
            let children = self.children(&mut inner)?;
            children.add(before.text.to_owned(), ino, kind);
        }
        overlay.test_point("create:listed");
        self.changed(&states, &overlay, &before, change, Some(kind))?;
        Ok(ino)
    }

    /// Takes the name of a file, a symlink or an empty directory away. `None`
    /// if nothing has it.
    pub(super) fn remove(&self, name: &OsStr) -> VfsResult<Option<InodeId>> {
        let (states, overlay) = self.changes()?;
        let before = self.before(&overlay, name)?;
        let Some((child, kind)) = before.child else {
            return Ok(None);
        };
        overlay.test_point("remove:begin");
        let classifier = overlay.classifier();
        let (dir, ino) = (INodeNo::from(self.ino()), INodeNo::from(child));
        {
            let mut inner = self.lock()?;
            self.children(&mut inner)?.remove(before.text);
            inner.table.forget_overlay_change(name);
        }
        overlay.test_point("remove:listed");
        let ignored = classifier.is_ignored_node(ino);
        classifier.removed(ino, Some(dir), name, false);
        // The record of a changed file goes too: nothing may bring it back.
        classifier.name_replaced(dir, &before.name.to_owned(), ino, false, false);
        if kind == FileType::Directory || !ignored || classifier.name_count(ino) == 0 {
            match states.node(child) {
                Some(Node::File(state)) => state.unlink()?,
                Some(Node::Symlink(state)) => state.unlink()?,
                Some(Node::Directory(state)) => state.unlink()?,
                None => {}
            }
        }
        overlay.test_point("remove:recorded");
        // Of an ignored entry a snapshot could report nothing, unless the tree
        // has the name.
        let reported = before.base_kind.is_some() || !ignored;
        let change = reported.then(|| overlay.record_mutation());
        overlay.add_orphan(ino);
        self.changed(&states, &overlay, &before, change, None)?;
        Ok(Some(child))
    }

    /// Notes that the name has changed: what depends on it is up to date then.
    /// With a generation, it is a change that a snapshot has to report.
    fn changed(
        &self,
        states: &InodeStates,
        overlay: &Overlay,
        before: &Before<'_>,
        generation: Option<u64>,
        now: Option<FileType>,
    ) -> VfsResult<()> {
        let mut own_time = false;
        if let Some(generation) = generation {
            let mut inner = self.lock()?;
            let change = EntryChange {
                generation,
                base_kind: before.base_kind,
            };
            inner.table.record(before.name.to_owned(), change);
            // The listing is no longer the tree's, which is what a restart
            // brings back.
            own_time = inner.recorded.take().is_some();
        }
        // No older time may come back.
        if let Some(path) = before.tree_path() {
            states.forget_times_below(&path);
        }
        if let (true, Some(path)) = (own_time, &before.base_path) {
            states.forget_time(path);
        }
        if before.name == GITIGNORE_NAME {
            let classifier = overlay.classifier();
            let mut inner = self.lock()?;
            let file = self.children(&mut inner)?.get(before.name);
            let file = file.filter(|_| now == Some(FileType::RegularFile));
            let file = file.map(|child| INodeNo::from(child.ino));
            classifier.set_dir_gitignore(INodeNo::from(self.ino()), file);
            classifier.mark_rules_changed();
        }
        Ok(())
    }
}
