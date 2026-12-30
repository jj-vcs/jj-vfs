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
//! * **A hard link** is one more record, of the same bytes. Only ignored files
//!   and symlinks get further names, and only ignored ones, as with the default
//!   jjfsd. A file whose last name went gets no other: `ENOENT`.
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
pub(super) struct Before<'a> {
    name: &'a OsStr,
    pub(super) text: &'a str,
    /// Of the directory, in the mount.
    pub(super) dir_path: String,
    /// Of the tree that the directory was read from, if any.
    base_path: Option<String>,
    /// What that tree has under the name.
    pub(super) base_kind: Option<FileType>,
    /// What has the name now.
    pub(super) child: Option<(InodeId, FileType)>,
}

impl Before<'_> {
    /// Its path in the tree, which is what times are stored for.
    pub(super) fn tree_path(&self) -> Option<String> {
        Some(join_path(self.base_path.as_ref()?, self.text))
    }

    /// Its path in the mount, which is what records are for.
    pub(super) fn path(&self) -> String {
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
    pub(super) fn changes(&self) -> VfsResult<(Arc<InodeStates>, Arc<Overlay>)> {
        let states = self.states()?;
        let overlay = states.overlay().cloned().ok_or_else(read_only)?;
        Ok((states, overlay))
    }
}

/// What a change of a name needs of its directory, whose inode is `ino`.
impl DirectoryState {
    /// Looks at `name`, which is to change. Fails if the listing is not here.
    pub(super) fn before<'a>(
        &self,
        ino: InodeId,
        overlay: &Overlay,
        name: &'a OsStr,
    ) -> VfsResult<Before<'a>> {
        check_name(name, ino == InodeId::ROOT)?;
        let text = name
            .to_str()
            .ok_or_else(|| VfsError::invalid_argument("not UTF-8"))?;
        let classifier = overlay.classifier();
        // A directory that was removed has no place for a name.
        let gone = || VfsError::from_errno(libc::ENOENT);
        let dir_path = classifier.dir_path(INodeNo::from(ino)).ok_or_else(gone)?;
        let mut inner = self.lock()?;
        if inner.unlinked {
            return Err(gone());
        }
        let children = inner.children(ino)?;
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
    pub(super) fn is_ignored(
        &self,
        ino: InodeId,
        states: &InodeStates,
        overlay: &Overlay,
        before: &Before<'_>,
        is_dir: bool,
    ) -> VfsResult<bool> {
        let new = before.new_name(ino, is_dir, None);
        new.is_ignored(overlay, &states.answers())
            .ok_or_else(|| before.lacks_answers(&new))
    }

    /// `EXDEV` if the entry `moved`, a directory for `is_dir`, takes a name of
    /// a file with others to where it would not be ignored.
    pub(super) fn check_links(
        &self,
        ino: InodeId,
        overlay: &Overlay,
        states: &InodeStates,
        before: &Before<'_>,
        (moved, is_dir): (INodeNo, bool),
    ) -> VfsResult<()> {
        let new = before.new_name(ino, is_dir, Some(moved));
        new.check_links(overlay, &states.answers())
            .unwrap_or_else(|| Err(before.lacks_answers(&new)))
    }

    /// A change of the name in `before` begins, and has written nothing yet.
    /// The stored time of the directory goes first, so that no kill leaves the
    /// change with a time from before it. The next look stores one again, so
    /// that of many changes only the first after a look writes here.
    pub(super) fn begin_change(&self, states: &InodeStates, before: &Before<'_>) -> VfsResult<()> {
        // Nobody stores one for the same directory meanwhile.
        let kept = before.base_path.is_none().then(|| states.kept());
        let (is_stored, mode) = {
            let mut inner = self.lock()?;
            inner.changing = true;
            (inner.recorded.take().is_some(), inner.mode)
        };
        // Or by a look that has not noted it here yet.
        let is_stored =
            |path: &str| is_stored || states.times().is_some_and(|times| times.has(path));
        match (&before.base_path, kept) {
            (Some(path), _) if is_stored(path) => states.forget_time(path),
            (None, Some(kept)) if is_stored(&before.dir_path) => {
                kept.mode(&before.dir_path, mode);
            }
            _ => {}
        }
        Ok(())
    }

    /// Lists `ino`, which the store has, under the free name `name`.
    pub(super) fn list(
        &self,
        dir: InodeId,
        name: &str,
        ino: InodeId,
        kind: FileType,
    ) -> VfsResult<()> {
        let mut inner = self.lock()?;
        inner.children(dir)?.add(name.to_owned(), ino, kind);
        Ok(())
    }

    /// Takes `name` out of the listing, if it is there.
    pub(super) fn unlist(&self, dir: InodeId, name: &str) -> VfsResult<()> {
        let mut inner = self.lock()?;
        inner.children(dir)?.remove(name);
        inner.table.forget_overlay_change(OsStr::new(name));
        Ok(())
    }
}

impl Before<'_> {
    fn new_name(&self, dir: InodeId, is_dir: bool, moved: Option<INodeNo>) -> NewName<'_> {
        NewName {
            dir,
            base_path: self.base_path.as_deref(),
            name: self.name,
            is_dir,
            base_kind: self.base_kind,
            moved,
            replaced: self.child.map(|(ino, _)| ino.into()),
        }
    }

    fn lacks_answers(&self, new: &NewName<'_>) -> VfsError {
        let missing = Missing::Answers {
            name: self.name.to_owned(),
            is_dir: new.is_dir,
            moved: new.moved,
            replaced: new.replaced,
        };
        NotLocal::error(new.dir, missing, &self.dir_path)
    }
}

impl DirectoryBinding {
    /// Looks whether `name` is free, and what a new entry there is.
    fn new_entry<'a>(&self, name: &'a OsStr, is_dir: bool) -> VfsResult<NewEntry<'a>> {
        // First, so that it is the same without changes.
        check_name(name, self.ino() == InodeId::ROOT)?;
        let (states, overlay) = self.changes()?;
        if name.len() > NAME_MAX {
            return Err(VfsError::from_errno(libc::ENAMETOOLONG));
        }
        let before = self.state().before(self.ino(), &overlay, name)?;
        if before.child.is_some() {
            return Err(already_exists(name));
        }
        let ignored = self
            .state()
            .is_ignored(self.ino(), &states, &overlay, &before, is_dir)?;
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
        self.state().begin_change(&new.states, &new.before)?;
        let recorded = if new.ignored {
            classifier.record_new(self.ino().into(), &name.to_owned(), &entry)
        } else {
            let path = new.before.path();
            let place = (&*path, self.ino().into(), new.before.text);
            overlay.record_change(place, &entry, ino)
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
        let node = Node::File(Arc::new(FileState::local(
            file,
            self.ino(),
            new.before.text,
        )));
        self.show(new, node, entry, change)
    }

    /// Makes a symlink. Like a file, it has a record in any case: nothing else
    /// here says its target.
    pub(super) fn make_symlink(&self, name: &OsStr, target: &OsStr) -> VfsResult<InodeId> {
        let target = target
            .to_str()
            .ok_or_else(|| VfsError::invalid_argument("not UTF-8"))?;
        let new = self.new_entry(name, false)?;
        self.state().begin_change(&new.states, &new.before)?;
        let classifier = new.overlay.classifier();
        let entry = Persist {
            kind: PersistKind::Symlink,
            data: target.to_owned(),
            perm: None,
        };
        let recorded = if new.ignored {
            classifier.record_new(self.ino().into(), &name.to_owned(), &entry)
        } else {
            let path = new.before.path();
            let place = (&*path, self.ino().into(), new.before.text);
            new.overlay.record_changed_link(place, &entry, new.ino())
        };
        recorded.map_err(|error| index_error(&error))?;
        new.overlay.test_point("symlink:recorded");
        let change = (!new.ignored).then(|| new.overlay.record_mutation());
        let generation = change.unwrap_or(OVERLAY_GENERATION);
        let place = (self.ino(), new.before.text.to_owned());
        let state = SymlinkState::local(target.to_owned(), generation, place);
        let node = Node::Symlink(Arc::new(state));
        self.show(new, node, entry, change)
    }

    /// Makes an empty directory with the mode `perm`. Only an ignored one has a
    /// record: jj has no empty directories, so another one lives as long as
    /// this jjfsd, as with the default one. What is made in it brings it back.
    pub(super) fn make_directory(&self, name: &OsStr, perm: u16) -> VfsResult<InodeId> {
        let new = self.new_entry(name, true)?;
        self.state().begin_change(&new.states, &new.before)?;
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
        let states = Arc::clone(&new.states);
        let ino = self.show(new, node, entry, change)?;
        // Before the answer: what is made in it brings it back.
        states.kept().made(ino, perm);
        Ok(ino)
    }

    /// Gives the ignored file or symlink `child` the further name `name`, which
    /// is ignored, too. The core has looked whether the name is free, and has
    /// the locks of both.
    pub(super) fn link(&self, name: &OsStr, child: InodeId, kind: FileType) -> VfsResult<()> {
        // First, so that it is the same without changes.
        check_name(name, self.ino() == InodeId::ROOT)?;
        let (states, overlay) = self.changes()?;
        if name.len() > NAME_MAX {
            return Err(VfsError::from_errno(libc::ENAMETOOLONG));
        }
        let before = self.state().before(self.ino(), &overlay, name)?;
        // One that is only open still. A new name would bring nothing back that
        // a restart could find.
        let node = states.node(child);
        if node.map_or(Ok(true), |node| node.is_unlinked())? {
            return Err(VfsError::from_errno(libc::ENOENT));
        }
        let (dir, ino) = (INodeNo::from(self.ino()), INodeNo::from(child));
        let new = before.new_name(self.ino(), false, None);
        new.check_new_link(&overlay, &states.answers(), ino, kind)
            .unwrap_or_else(|| Err(before.lacks_answers(&new)))?;

        let (classifier, owned) = (overlay.classifier(), name.to_owned());
        overlay.test_point("link:begin");
        self.state().begin_change(&states, &before)?;
        let recorded = classifier.record_link(ino, dir, &owned);
        recorded.map_err(|error| index_error(&error))?;
        overlay.test_point("link:recorded");
        classifier.add_link(ino, dir, owned);
        self.state().list(self.ino(), before.text, child, kind)?;
        overlay.test_point("link:listed");
        states.kept().forget_tree(&before.path());
        // A snapshot could report nothing of it: the name is ignored.
        self.state()
            .changed(self.ino(), &states, &overlay, &before, (None, Some(kind)))?;
        // After that, which forgets the times of whatever had the name.
        if let Err(error) = states.kept().linked(child, &before.path()) {
            tracing::warn!("a new link may show another time after a restart: {error}");
        }
        Ok(())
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
        let mut inner = self.lock()?;
        inner.mode = perm;
        if inner.tree.is_none() {
            // That of a new one is kept with its time, before the answer.
            inner.recorded = None;
        }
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
        self.state().list(self.ino(), before.text, ino, kind)?;
        overlay.test_point("create:listed");
        states.kept().forget_tree(&before.path());
        self.state()
            .changed(self.ino(), &states, &overlay, &before, (change, Some(kind)))?;
        Ok(ino)
    }

    /// Takes the name of a file, a symlink or an empty directory away. `None`
    /// if nothing has it.
    pub(super) fn remove(&self, name: &OsStr) -> VfsResult<Option<InodeId>> {
        let (states, overlay) = self.changes()?;
        let before = self.state().before(self.ino(), &overlay, name)?;
        let Some((child, kind)) = before.child else {
            return Ok(None);
        };
        overlay.test_point("remove:begin");
        self.state().begin_change(&states, &before)?;
        let classifier = overlay.classifier();
        let (dir, ino) = (INodeNo::from(self.ino()), INodeNo::from(child));
        self.state().unlist(self.ino(), before.text)?;
        overlay.test_point("remove:listed");
        let ignored = classifier.is_ignored_node(ino);
        classifier.removed(ino, Some(dir), name, false);
        // The record of a changed file goes too: nothing may bring it back.
        classifier.name_replaced(dir, &before.name.to_owned(), ino, false, false);
        unlinked(&states, &overlay, (child, kind), ignored)?;
        overlay.test_point("remove:recorded");
        states.kept().forget_tree(&before.path());
        // Of an ignored entry a snapshot could report nothing, unless the tree
        // has the name.
        let reported = before.base_kind.is_some() || !ignored;
        let change = reported.then(|| overlay.record_mutation());
        self.state()
            .changed(self.ino(), &states, &overlay, &before, (change, None))?;
        Ok(Some(child))
    }
}

/// Notes that `child` has lost a name. Without another one it lives on only for
/// who has it open.
pub(super) fn unlinked(
    states: &InodeStates,
    overlay: &Overlay,
    (child, kind): (InodeId, FileType),
    ignored: bool,
) -> VfsResult<()> {
    let ino = INodeNo::from(child);
    if kind == FileType::Directory || !ignored || overlay.classifier().name_count(ino) == 0 {
        match states.node(child) {
            Some(Node::File(state)) => state.unlink()?,
            Some(Node::Symlink(state)) => state.unlink()?,
            Some(Node::Directory(state)) => state.unlink()?,
            None => {}
        }
    }
    overlay.add_orphan(ino);
    Ok(())
}

impl DirectoryState {
    /// Notes that the name has changed: what depends on it is up to date then,
    /// but for what is kept of a new entry (see [`super::inode_states::Kept`]).
    /// With a generation, it is a change that a snapshot has to report.
    pub(super) fn changed(
        &self,
        ino: InodeId,
        states: &InodeStates,
        overlay: &Overlay,
        before: &Before<'_>,
        (generation, now): (Option<u64>, Option<FileType>),
    ) -> VfsResult<()> {
        if let Some(generation) = generation {
            let mut inner = self.lock()?;
            let change = EntryChange {
                generation,
                base_kind: before.base_kind,
            };
            inner.record(before.name.to_owned(), change);
        }
        // No older time may come back.
        if let Some(path) = before.tree_path() {
            states.forget_times_below(&path);
        }
        if before.name == GITIGNORE_NAME {
            let classifier = overlay.classifier();
            let mut inner = self.lock()?;
            let file = inner.children(ino)?.get(before.name);
            let file = file.filter(|_| now == Some(FileType::RegularFile));
            let file = file.map(|child| INodeNo::from(child.ino));
            classifier.set_dir_gitignore(INodeNo::from(ino), file);
            classifier.mark_rules_changed();
        }
        Ok(())
    }
}
