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
//! * **Hard links:** a name moves only to where it is ignored, too. Everything
//!   else is `EXDEV`, and `mv` copies.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs_reimpl::types::INodeNo;

use super::directory::DirectoryBinding;
use super::directory::DirectoryState;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::names::NAME_MAX;
use super::names::unlinked;
use crate::classify::GITIGNORE_NAME;
use crate::classify::RenamedEntry;
use crate::classify::index_error;
use crate::name_rules::already_exists;
use crate::overlay::Overlay;

/// The rename that the core is asked for.
pub(super) struct Renaming {
    from: (InodeId, OsString),
    to: (InodeId, OsString),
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
        let source = self.directory(from.0)?.find(from.0, from.1)?;
        let target = self.directory(to.0)?.find(to.0, to.1)?;
        // The core says it if one is missing that must be there.
        if let (Some((_, kind)), Some((target, _))) = (source, target) {
            match flags {
                // The core forgets this one if both are names of one file.
                NOREPLACE => return Err(already_exists(to.1)),
                // Refused until the step that makes it.
                EXCHANGE => return Err(errno(libc::EINVAL)),
                _ => {}
            }
            // It holds the source, for which the core says `EINVAL`.
            if target == from.0 {
                return Err(errno(match kind {
                    FileType::Directory => libc::ENOTEMPTY,
                    _ => libc::EISDIR,
                }));
            }
        }
        *self.renaming() = Some(Renaming {
            from: (from.0, from.1.to_owned()),
            to: (to.0, to.1.to_owned()),
            done: false,
        });
        Ok(RenameScope(self))
    }

    /// The directory `ino`; `ENOENT` for one that is gone.
    fn directory(&self, ino: InodeId) -> VfsResult<Arc<DirectoryState>> {
        match self.node(ino) {
            Some(Node::Directory(state)) => Ok(state),
            Some(_) => Err(errno(libc::ENOTDIR)),
            None => Err(errno(libc::ENOENT)),
        }
    }

    fn is_renaming(&self) -> Option<bool> {
        self.renaming().as_ref().map(|renaming| renaming.done)
    }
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
        let (states, overlay) = self.changes()?;
        let gone = || VfsError::internal("no rename is announced");
        let (from, to) = {
            let renaming = states.renaming();
            let renaming = renaming.as_ref().ok_or_else(gone)?;
            (renaming.from.clone(), renaming.to.clone())
        };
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
        let stays = was_ignored && {
            // As the default one, which has taken both names away by now.
            let _source = WithoutRules::of(&overlay, from.0, &from.1);
            let _target = WithoutRules::of(&overlay, to.0, &to.1);
            target_dir.is_ignored(to.0, &states, &overlay, &new, is_dir)?
        };
        let node = states.node(moved).ok_or_else(|| errno(libc::ENOENT))?;
        if to.1 == GITIGNORE_NAME
            && let Node::File(file) = &node
        {
            file.attach_rules(classifier.cell_for(ino))?;
        }

        // The index.
        overlay.test_point("rename:begin");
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
        overlay
            .note_renamed(&entry)
            .map_err(|error| index_error(&error))?;
        overlay.test_point("rename:recorded");

        // The state in memory.
        source_dir.unlist(from.0, old.text)?;
        target_dir.unlist(to.0, new.text)?;
        target_dir.list(to.0, new.text, moved, kind)?;
        if let Node::File(file) = &node {
            file.set_place(to.0, new.text)?;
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
        if let Some(renaming) = states.renaming().as_mut() {
            renaming.done = true;
        }
        overlay.test_point("rename:moved");
        Ok(moved)
    }
}
