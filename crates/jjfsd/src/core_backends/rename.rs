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

//! Renames.
//!
//! * **The core has no undo.** It takes the source away, then the target, then
//!   adds the name again, and leaves it at that if one of these fails. So the
//!   whole rename is made in the first of these calls, and the others do
//!   nothing. The core has looked both names up by then and has their locks.
//! * **In this order:** every check, one append to the index, the state in
//!   memory. A rename that lacks something of jj-daemon's, or that is refused,
//!   leaves everything as it was. Nothing after the append can fail.
//! * **The exclusive guard** is held: a rename changes more nodes than the core
//!   locks, and nobody may see it half done.
//! * **One line of the index** moves the records of the source, and replaces
//!   that of the target. A new or changed file has one, ignored or not, so
//!   after a crash it is at the old name or at the new one. A file as in the
//!   tree has none: after a crash it is back at its old name, as with the
//!   default jjfsd. So is the content that the tree has for a changed file that
//!   was renamed, next to the changed one at its new name.
//! * **An exchange** goes the same way. What the tree has is not exchanged with
//!   what only this mount has: after a crash one of them would be there twice,
//!   or not at all. Nor are two directories of the tree if either has something
//!   new or changed below it, an ignored file or a link, too: after a crash
//!   that would be in the other one. Both are `EXDEV`, but the default jjfsd
//!   does them. An edit after the exchange of two clean directories is still in
//!   the other one after a crash, with both.
//! * **Hard links:** a name moves only to where it is ignored, too. Everything
//!   else is `EXDEV`, and `mv` copies.
//! * **Reserved names:** what is not ignored gets none (see
//!   [`check_reserved`]).

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs_reimpl::types::INodeNo;

use super::answers::settle_doubt;
use super::directory::DirectoryBinding;
use super::directory::DirectoryState;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::names::Before;
use super::names::NAME_MAX;
use super::names::unlinked;
use crate::classify::Classifier;
use crate::classify::GITIGNORE_NAME;
use crate::classify::RenamedEntry;
use crate::classify::index_error;
use crate::name_rules::already_exists;
use crate::name_rules::check_name;
use crate::overlay::Overlay;

/// The rename that the core is asked for.
pub(super) struct Renaming {
    from: (InodeId, OsString),
    to: (InodeId, OsString),
    exchange: bool,
    /// What the core believes to do itself is done.
    done: bool,
}

/// Until this goes, the changes of names that the core asks for are those of
/// one rename. The caller has the exclusive guard.
pub(super) struct RenameScope<'a>(&'a InodeStates);

impl Drop for RenameScope<'_> {
    fn drop(&mut self) {
        *self.0.renaming() = None;
    }
}

fn errno(errno: i32) -> VfsError {
    VfsError::from_errno(errno)
}

impl InodeStates {
    /// Checks what the core does not, and announces the rename.
    pub(super) fn begin_rename(
        &self,
        from: (InodeId, &OsStr),
        to: (InodeId, &OsStr),
        flags: RenameFlags,
    ) -> VfsResult<RenameScope<'_>> {
        const EXCHANGE: RenameFlags = RenameFlags::EXCHANGE;
        const NOREPLACE: RenameFlags = RenameFlags::NOREPLACE;
        if ![RenameFlags::empty(), NOREPLACE, EXCHANGE].contains(&flags) {
            return Err(errno(libc::EINVAL));
        }
        // Before the core, which would say `ENOTEMPTY` for a directory
        // moved over `.jj` or `.jj` moved over one: every change of `.jj` is
        // `EPERM`. A source that is not there is `ENOENT`, from the core.
        check_name(to.1, to.0 == InodeId::ROOT)?;
        let source = self.directory(from.0)?.find(from.0, from.1)?;
        if source.is_some() {
            check_name(from.1, from.0 == InodeId::ROOT)?;
        }
        let target = self.directory(to.0)?.find(to.0, to.1)?;
        // The core says it if one is missing that must be there.
        if let (Some((source_ino, kind)), Some((target, _))) = (source, target) {
            // Only so that the error names the target: the core says it too.
            if flags == NOREPLACE {
                return Err(already_exists(to.1));
            }
            // It holds the source. The core says `ENOTEMPTY`, for a file too.
            if target == from.0 && flags != EXCHANGE {
                return Err(errno(match kind {
                    FileType::Directory => libc::ENOTEMPTY,
                    _ => libc::EISDIR,
                }));
            }
            // Below itself: the kernel says it before the core would find
            // the target not empty.
            if kind == FileType::Directory && self.is_below(to.0, source_ino) {
                return Err(errno(libc::EINVAL));
            }
        }
        *self.renaming() = Some(Renaming {
            from: (from.0, from.1.to_owned()),
            to: (to.0, to.1.to_owned()),
            exchange: flags == EXCHANGE,
            done: false,
        });
        Ok(RenameScope(self))
    }

    /// Whether `dir` is `ancestor` or below it, by the parents in the store.
    /// A directory has one parent, and the exclusive guard keeps them. Can go
    /// once `VfsCore::rename` refuses a move below itself (a TODO there).
    fn is_below(&self, mut dir: InodeId, ancestor: InodeId) -> bool {
        // Deeper than any path the kernel sends: a cycle cannot loop.
        for _ in 0..libc::PATH_MAX {
            if dir == ancestor {
                return true;
            }
            match self.parents(dir).first() {
                Some(&parent) if parent != dir => dir = parent,
                _ => return false,
            }
        }
        false
    }

    /// The directory `ino`; `ENOENT` for one that is gone.
    fn directory(&self, ino: InodeId) -> VfsResult<Arc<DirectoryState>> {
        match self.node(ino) {
            Some(Node::Directory(state)) => Ok(state),
            Some(_) => Err(errno(libc::ENOTDIR)),
            None => Err(errno(libc::ENOENT)),
        }
    }

    fn rename_is_done(&self) {
        if let Some(renaming) = self.renaming().as_mut() {
            renaming.done = true;
        }
    }

    fn is_renaming(&self) -> Option<bool> {
        self.renaming().as_ref().map(|renaming| renaming.done)
    }
}

/// `EXDEV` if something that is not ignored, and stays that wherever it goes,
/// would get a reserved name: jj-daemon refuses a snapshot that reports one,
/// with all other changes in it. `mv` makes a copy then, which is ignored.
fn check_reserved(classifier: &Classifier, ignored: bool, to: &Before<'_>) -> VfsResult<()> {
    if ignored || !classifier.is_reserved(&to.path()) {
        return Ok(());
    }
    Err(errno(libc::EXDEV))
}

/// `EBUSY` if the kernel writes to `ino` itself (see [`crate::local_file`]),
/// which is about to be a `.gitignore`: jjfsd has to see each change of one.
/// Nor is a file lent that is one. A mapping can be left of an earlier loan;
/// for that the classifier compares the bytes (`RuleBytes::Lent`).
fn check_not_lent(classifier: &Classifier, ino: INodeNo) -> VfsResult<()> {
    if classifier.is_held(ino) {
        return Err(errno(libc::EBUSY));
    }
    Ok(())
}

/// The rules of the directory `dir` do not count while this is held, as its
/// `.gitignore` is about to go. The exclusive guard hides that.
struct WithoutRules<'a> {
    overlay: &'a Overlay,
    dir: INodeNo,
    file: Option<INodeNo>,
}

impl<'a> WithoutRules<'a> {
    fn of(overlay: &'a Overlay, dir: InodeId, name: &OsStr) -> Option<Self> {
        let dir = INodeNo::from(dir);
        let classifier = overlay.classifier();
        let file = classifier.dir_gitignore(dir);
        (name == GITIGNORE_NAME && file.is_some()).then(|| {
            classifier.set_dir_gitignore(dir, None);
            Self { overlay, dir, file }
        })
    }
}

impl Drop for WithoutRules<'_> {
    fn drop(&mut self) {
        let classifier = self.overlay.classifier();
        classifier.set_dir_gitignore(self.dir, self.file);
    }
}

impl DirectoryBinding {
    /// Whether the core asks for its part of a rename that is done.
    pub(super) fn is_renamed(&self) -> VfsResult<bool> {
        Ok(self.states()?.is_renaming() == Some(true))
    }

    /// Takes `name` away: for good, or for the rename that is announced.
    /// `None` if nothing has it.
    pub(super) fn take_name(&self, name: &OsStr) -> VfsResult<Option<InodeId>> {
        match self.states()?.is_renaming() {
            None => self.change_names(|directory| directory.remove(name)),
            Some(false) => self.change_names(|directory| directory.rename()).map(Some),
            // The rename has done it, and the core only asks whether anything
            // had the name.
            Some(true) => Ok(Some(self.ino())),
        }
    }

    /// Makes the rename that is announced. Returns the inode that moved.
    fn rename(&self) -> VfsResult<InodeId> {
        let states = self.states()?;
        let gone = || VfsError::internal("no rename is announced");
        let (from, to, exchange) = {
            let renaming = states.renaming();
            let renaming = renaming.as_ref().ok_or_else(gone)?;
            (
                renaming.from.clone(),
                renaming.to.clone(),
                renaming.exchange,
            )
        };
        // First, so that it is the same without changes.
        for (dir, name) in [&from, &to] {
            check_name(name, *dir == InodeId::ROOT)?;
        }
        let (_, overlay) = self.changes()?;
        if exchange {
            return Self::exchange(&states, &overlay, [from, to]);
        }
        let classifier = overlay.classifier();
        let (source_dir, target_dir) = (states.directory(from.0)?, states.directory(to.0)?);

        // Every check.
        if to.1.len() > NAME_MAX {
            return Err(errno(libc::ENAMETOOLONG));
        }
        let old = source_dir.before(from.0, &overlay, &from.1)?;
        let new = target_dir.before(to.0, &overlay, &to.1)?;
        let (moved, kind) = old.child.ok_or_else(|| errno(libc::ENOENT))?;
        let is_dir = kind == FileType::Directory;
        if is_dir && format!("{}/", new.dir_path).starts_with(&format!("{}/", old.path())) {
            return Err(errno(libc::EINVAL));
        }
        if let Some((target, target_kind)) = new.child {
            match (is_dir, target_kind == FileType::Directory) {
                (true, false) => return Err(errno(libc::ENOTDIR)),
                (false, true) => return Err(errno(libc::EISDIR)),
                (true, true) if !states.directory(target)?.is_known_empty()? => {
                    return Err(errno(libc::ENOTEMPTY));
                }
                _ => {}
            }
        }
        let ino = INodeNo::from(moved);
        target_dir.check_links(to.0, &overlay, &states, &new, (ino, is_dir))?;
        let was_ignored = classifier.is_ignored_node(ino);
        check_reserved(classifier, was_ignored, &new)?;
        let stays = was_ignored && {
            // As the default one, which has taken both names away by now.
            let _source = WithoutRules::of(&overlay, from.0, &from.1);
            let _target = WithoutRules::of(&overlay, to.0, &to.1);
            target_dir.is_ignored(to.0, &states, &overlay, &new, is_dir)?
        };
        if !is_dir && !stays {
            settle_doubt(&states, &overlay, &new.path(), (to.0, new.text))?;
        }
        let node = states.node(moved).ok_or_else(|| errno(libc::ENOENT))?;
        if to.1 == GITIGNORE_NAME
            && let Node::File(file) = &node
        {
            check_not_lent(classifier, ino)?;
            file.attach_rules(classifier.cell_for(ino))?;
        }

        // The index.
        overlay.test_point("rename:begin");
        source_dir.begin_change(&states, &old)?;
        target_dir.begin_change(&states, &new)?;
        // Before the index: a kill may lose a mode, but not leave a name with
        // that of the entry it had before.
        let kept = states.kept();
        let [moved_new, replaced_new] = [&old, &new].map(|before| kept.take(&before.path()));
        let replaced = new.child.map(|(target, kind)| {
            let ino = INodeNo::from(target);
            (target, kind, classifier.is_ignored_node(ino))
        });
        let entry = RenamedEntry {
            ino,
            is_dir,
            from: (from.0.into(), from.1.clone()),
            to: (to.0.into(), to.1.clone()),
            stays,
            replaced: replaced.map(|(target, ..)| target.into()),
        };
        if let Err(error) = overlay.note_renamed(&entry) {
            kept.put(&old.path(), moved_new.as_ref());
            kept.put(&new.path(), replaced_new.as_ref());
            return Err(index_error(&error));
        }
        overlay.test_point("rename:recorded");

        // The state in memory.
        source_dir.unlist(from.0, old.text)?;
        target_dir.unlist(to.0, new.text)?;
        target_dir.list(to.0, new.text, moved, kind)?;
        match &node {
            Node::File(file) => file.set_place(to.0, new.text)?,
            Node::Symlink(symlink) => symlink.set_place(to.0, new.text)?,
            Node::Directory(_) => {}
        }
        if let Some((target, kind, was_ignored)) = replaced {
            unlinked(&states, &overlay, (target, kind), was_ignored)?;
        }
        if old.base_kind.is_some()
            && let Some(path) = old.tree_path()
        {
            states.forget_moved_times(&path);
        }
        // Of ignored entries a snapshot could report nothing, unless the tree
        // has the name.
        let leaves = old.base_kind.is_some() || !was_ignored;
        let replaces = replaced.is_some_and(|(_, _, ignored)| new.base_kind.is_some() || !ignored);
        let arrives = !stays || replaces;
        let change = |reported: bool| reported.then(|| overlay.record_mutation());
        source_dir.changed(from.0, &states, &overlay, &old, (change(leaves), None))?;
        let arrived = (change(arrives), Some(kind));
        target_dir.changed(to.0, &states, &overlay, &new, arrived)?;
        kept.put(&new.path(), moved_new.as_ref());
        if is_dir && was_ignored && !stays {
            kept.directories_from(moved)?;
        }
        drop(kept);
        states.rename_is_done();
        overlay.test_point("rename:moved");
        Ok(moved)
    }

    /// Makes the entries at the two `places` change places. Returns the inode
    /// that was at the first.
    fn exchange(
        states: &InodeStates,
        overlay: &Overlay,
        places: [(InodeId, OsString); 2],
    ) -> VfsResult<InodeId> {
        let classifier = overlay.classifier();
        let dirs = [
            states.directory(places[0].0)?,
            states.directory(places[1].0)?,
        ];

        // Every check.
        let [(one_dir, one_name), (other_dir, other_name)] = &places;
        let befores = [
            dirs[0].before(*one_dir, overlay, one_name)?,
            dirs[1].before(*other_dir, overlay, other_name)?,
        ];
        let missing = || errno(libc::ENOENT);
        let [one, other] = &befores;
        let entries = [
            one.child.ok_or_else(missing)?,
            other.child.ok_or_else(missing)?,
        ];
        let paths = befores.each_ref().map(Before::path);
        let holds = |outer: &str, inner: &str| {
            let rest = inner.strip_prefix(outer);
            rest.is_some_and(|rest| rest.starts_with('/'))
        };
        if holds(&paths[0], &paths[1]) || holds(&paths[1], &paths[0]) {
            return Err(errno(libc::EINVAL));
        }
        let mut stay = [false; 2];
        for (at, there) in [(0, 1), (1, 0)] {
            let (dir, before) = (places[there].0, &befores[there]);
            let is_dir = entries[at].1 == FileType::Directory;
            let ino = INodeNo::from(entries[at].0);
            dirs[there].check_links(dir, overlay, states, before, (ino, is_dir))?;
            let was_ignored = classifier.is_ignored_node(ino);
            check_reserved(classifier, was_ignored, before)?;
            stay[at] = was_ignored && {
                // As the default one, which has taken both names away by now.
                let _rules = places
                    .each_ref()
                    .map(|(dir, name)| WithoutRules::of(overlay, *dir, name));
                dirs[there].is_ignored(dir, states, overlay, before, is_dir)?
            };
            if !is_dir && !stay[at] {
                settle_doubt(states, overlay, &paths[there], (dir, before.text))?;
            }
        }
        // Without a record for one of them, a crash would show the other one
        // twice or not at all.
        let mut recorded = [false; 2];
        for (at, (ino, kind)) in entries.into_iter().enumerate() {
            recorded[at] = match kind {
                FileType::Directory => !states.directory(ino)?.is_of_a_tree()?,
                _ => classifier.holds_records_at_or_below(&paths[at]),
            };
        }
        if recorded[0] != recorded[1] {
            return Err(errno(libc::EXDEV));
        }
        // Both directories would be back at their names, and what has a record
        // below either of them in the other.
        let of_the_tree = |at: usize| entries[at].1 == FileType::Directory && !recorded[at];
        let has_records = |at: usize| classifier.holds_records_at_or_below(&paths[at]);
        if of_the_tree(0) && of_the_tree(1) && (has_records(0) || has_records(1)) {
            return Err(errno(libc::EXDEV));
        }
        let mut nodes = Vec::with_capacity(2);
        for (at, there) in [(0, 1), (1, 0)] {
            let node = states.node(entries[at].0).ok_or_else(missing)?;
            if places[there].1 == GITIGNORE_NAME
                && let Node::File(file) = &node
            {
                check_not_lent(classifier, entries[at].0.into())?;
                file.attach_rules(classifier.cell_for(entries[at].0.into()))?;
            }
            nodes.push(node);
        }

        // The index.
        overlay.test_point("rename:begin");
        for (dir, before) in dirs.iter().zip(&befores) {
            dir.begin_change(states, before)?;
        }
        let ignored = entries.map(|(ino, _)| classifier.is_ignored_node(ino.into()));
        let place = |at: usize| (INodeNo::from(places[at].0), places[at].1.clone());
        let [one, other] = [(0, 1), (1, 0)].map(|(at, there)| RenamedEntry {
            ino: entries[at].0.into(),
            is_dir: entries[at].1 == FileType::Directory,
            from: place(at),
            to: place(there),
            stays: stay[at],
            replaced: None,
        });
        // As in a rename.
        let kept = states.kept();
        let new = paths.each_ref().map(|path| kept.take(path));
        if let Err(error) = overlay.note_exchanged(&one, &other) {
            for (path, new) in paths.iter().zip(&new) {
                kept.put(path, new.as_ref());
            }
            return Err(index_error(&error));
        }
        overlay.test_point("rename:recorded");

        // The state in memory.
        for (at, dir) in dirs.iter().enumerate() {
            dir.unlist(places[at].0, befores[at].text)?;
        }
        for (at, there) in [(0, 1), (1, 0)] {
            let (dir, name, (ino, kind)) = (places[there].0, befores[there].text, entries[at]);
            dirs[there].list(dir, name, ino, kind)?;
            match &nodes[at] {
                Node::File(file) => file.set_place(dir, name)?,
                Node::Symlink(symlink) => symlink.set_place(dir, name)?,
                Node::Directory(_) => {}
            }
        }
        for before in befores.iter().filter(|before| before.base_kind.is_some()) {
            if let Some(path) = before.tree_path() {
                states.forget_moved_times(&path);
            }
        }
        for (at, there) in [(0, 1), (1, 0)] {
            // As in a rename: whatever a snapshot could report of the name.
            let before = &befores[at];
            let reported = before.base_kind.is_some() || !ignored[at] || !stay[there];
            let change = reported.then(|| overlay.record_mutation());
            let now = (change, Some(entries[there].1));
            dirs[at].changed(places[at].0, states, overlay, before, now)?;
        }
        for (at, there) in [(0, 1), (1, 0)] {
            kept.put(&paths[there], new[at].as_ref());
            if ignored[at] && !stay[at] && entries[at].1 == FileType::Directory {
                kept.directories_from(entries[at].0)?;
            }
        }
        drop(kept);
        states.rename_is_done();
        overlay.test_point("rename:moved");
        Ok(entries[0].0)
    }
}
