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

//! What programs have stored through mappings of the files that a checkout
//! replaces or removes.
//!
//! jjfsd does not see such a store. The kernel has it in the page cache until
//! it writes it back, and there it is a change that no snapshot has seen. So
//! before the checkout replaces a file that a program may have mapped, the
//! kernel writes it back, and the merge is prepared again: what was stored is a
//! change like any other then.
//!
//! * **First what the write needs, then the write.** The kernel throws a page
//!   away that jjfsd refuses, and only the program hears of that, if it asks.
//!   So the content of the file, a copy of bytes that a snapshot still has, and
//!   room for the record in the index are here before the kernel is asked. A
//!   file system that copies on every write needs more room than that.
//! * **Nothing is replaced on a guess.** If a write to such a file is refused
//!   meanwhile, or the kernel is not done in time, the checkout fails and names
//!   the file, and the tree is the old one.
//! * **A store after that counts as made after the checkout.** For a file that
//!   was replaced it is a change of the new one: the page of the old file, with
//!   what was stored in it, over the new content. That needs the new content,
//!   which is fetched before anything is published. A file that was removed is
//!   like one after an `rm`: who has it open has the store, and nobody else.
//! * **Which files:** those with a handle that reads and writes, which every
//!   mapping that can be changed keeps, and of which the kernel can have pages.
//!   A file that is committed as the last snapshot took it keeps its pages, so
//!   it is none of them.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;

use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::InodeId;

use super::KernelCaches;
use super::Waits;
use super::holds_up;
use crate::cas::FileId;
use crate::control::ControlFailure;
use crate::core_backends::change::Prepared;
use crate::core_backends::file::FileState;
use crate::core_backends::file::TreeFile;
use crate::core_backends::inode_states::Node;
use crate::core_backends::workspace::RequestSource;
use crate::core_backends::workspace::Workspace;
use crate::overlay::Overlay;

/// A file that a checkout replaces, and a program may have mapped.
pub(in super::super) struct Replaced {
    pub(super) ino: InodeId,
    pub(super) path: String,
    /// What it will be; `None` if it goes.
    pub(super) new: Option<TreeFile>,
}

/// The content that a file will have.
pub(super) struct NewContent {
    pub(super) size: Option<u64>,
    pub(super) all: Arc<Prepared>,
}

/// What one checkout has had written back. Until it goes, it hears of every
/// write to these files that is refused.
pub(in super::super) struct WriteBack<'a> {
    workspace: &'a Workspace,
    /// The files that a program may have mapped now.
    mappable: HashSet<InodeId>,
    /// By the content that the file will have, if any.
    done: HashMap<(InodeId, Option<FileId>), Option<NewContent>>,
    paths: BTreeMap<InodeId, String>,
    /// Of the files as they are, for a write until the checkout is done.
    contents: Vec<Arc<Prepared>>,
}

impl Drop for WriteBack<'_> {
    fn drop(&mut self) {
        self.workspace.watched().clear();
    }
}

fn failed(path: &str, why: &str) -> ControlFailure {
    ControlFailure::Internal(format!("{path}: {why}, so the checkout did not begin"))
}

impl<'a> WriteBack<'a> {
    pub(super) fn new(workspace: &'a Workspace) -> Self {
        Self {
            workspace,
            mappable: HashSet::new(),
            done: HashMap::new(),
            paths: BTreeMap::new(),
            contents: Vec::new(),
        }
    }

    /// Called under the exclusive guard, so that no file is opened meanwhile.
    pub(super) fn look_who_maps(&mut self) {
        self.mappable = self.workspace.mappable().values().copied().collect();
    }

    /// Whether the file `ino` is to be written back before it becomes `new`.
    pub(super) fn has_to(&self, ino: InodeId, new: Option<&FileId>) -> bool {
        self.mappable.contains(&ino) && !self.done.contains_key(&(ino, new.cloned()))
    }

    pub(super) fn new_content(&self, ino: InodeId, id: &FileId) -> Option<&NewContent> {
        self.done.get(&(ino, Some(id.clone())))?.as_ref()
    }

    /// The files to which a write was refused.
    pub(super) fn refused(&self) -> Vec<&str> {
        let watched = self.workspace.watched();
        let paths = self.paths.iter();
        paths
            .filter(|(ino, _)| watched.get(ino) == Some(&true))
            .map(|(_, path)| &**path)
            .collect()
    }

    /// Fails if a write was refused.
    pub(super) fn check(&self) -> Result<(), ControlFailure> {
        match self.refused().first() {
            Some(path) => Err(failed(path, "a write to it was refused")),
            None => Ok(()),
        }
    }

    /// Has the kernel write back what is stored in `files`. Called with no lock
    /// held: the kernel sends writes and waits for them.
    pub(super) fn run(
        &mut self,
        files: Vec<Replaced>,
        overlay: &Overlay,
        source: &RequestSource<'_>,
        kernel: &dyn KernelCaches,
        waits: &Waits<'_>,
    ) -> Result<(), ControlFailure> {
        if files.is_empty() {
            return Ok(());
        }
        let mut before = Vec::new();
        for file in &files {
            self.workspace.watched().entry(file.ino).or_default();
            self.paths.insert(file.ino, file.path.clone());
            before.push(self.generation(file.ino));
            self.make_ready(file, overlay, source).map_err(|error| {
                failed(&file.path, &format!("it cannot take a write ({error})"))
            })?;
        }
        let paths = || files.iter().map(|file| &*file.path);
        let room = overlay.classifier().reserve_index_room(paths());
        room.map_err(|error| {
            let why = format!("there is no room for the record of a write ({error})");
            failed(&paths().collect::<Vec<_>>().join(", "), &why)
        })?;
        overlay.test_point("checkout:write-back");
        // The kernel writes back what it has to forget, and waits for that.
        let record = || files.iter().for_each(|file| kernel.inode(file.ino));
        record();
        let late = holds_up(kernel, waits, Some(waits.reads_may_take), &record).is_some();
        if late || !(waits.is_awaited)() {
            let paths = paths().collect::<Vec<_>>().join(", ");
            return Err(failed(&paths, "the kernel did not write back in time"));
        }
        self.check()?;
        overlay.test_point("checkout:written-back");
        for (file, before) in files.into_iter().zip(before) {
            if self.generation(file.ino) != before {
                // It has changed, so the next round decides what it will be.
                continue;
            }
            let content = match &file.new {
                Some(new) => Some(fetch(new, overlay, source).map_err(|error| {
                    failed(
                        &file.path,
                        &format!("cannot read its new content ({error})"),
                    )
                })?),
                None => None,
            };
            let id = file.new.map(|new| new.file_id);
            self.done.insert((file.ino, id), content);
        }
        Ok(())
    }

    /// Of the last change to the file `ino`.
    fn generation(&self, ino: InodeId) -> Option<u64> {
        let node = self.workspace.states.node(ino);
        // One that a panic left broken fails the next round, which names it.
        match node {
            Some(Node::File(state)) => state.locked().ok()?.generation(),
            _ => None,
        }
    }

    /// Fetches and copies what a write to `file` needs.
    fn make_ready(
        &mut self,
        file: &Replaced,
        overlay: &Overlay,
        source: &RequestSource<'_>,
    ) -> VfsResult<()> {
        let content = self.workspace.fetch_kept(file.ino, overlay, source)?;
        self.contents.extend(content);
        // As a write does it.
        let _together = self.workspace.guard.shared();
        if let Some(Node::File(state)) = self.workspace.states.node(file.ino) {
            let mut local = state.locked()?;
            if local.is_dirty() {
                local.unpin(overlay)?;
                // It can be a copy now, with the time of that.
                local.forget_kept_time();
                local.keep_time(&RealClock);
            }
        }
        Ok(())
    }
}

/// All of the content of `tree`, which no file has yet.
fn fetch(tree: &TreeFile, overlay: &Overlay, source: &RequestSource<'_>) -> VfsResult<NewContent> {
    let state = FileState::new(tree.clone(), None, None, InodeId::ROOT);
    let all = state.fetch_all(source, overlay)?;
    // Nobody else has this state, so nothing replaces its content.
    let all = all.ok_or_else(|| VfsError::internal("the content was replaced"))?;
    Ok(NewContent {
        size: state.tree_file()?.size,
        all,
    })
}
