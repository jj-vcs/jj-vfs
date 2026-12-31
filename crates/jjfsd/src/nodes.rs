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

//! The nodes of a workspace as its snapshot and its checkout see them,
//! whichever dispatcher serves them.
//!
//! * **[`Nodes`]** is what the walk in [`crate::snapshot`] asks for: the names
//!   in a directory with their changes, the local file or link at a node, and
//!   the few steps that change a node on the way. The decisions stay in the
//!   walk, so there is one set of rules about what a snapshot reports.
//! * **[`MergeNodes`]** adds what [`crate::checkout`] changes.
//! * **Locks** are the implementation's: whoever hands out a `Nodes` holds
//!   whatever keeps the workspace still for as long as it lives.
//!   `backends::locked` implements it over the store of `core_vfs_reimpl` with
//!   every inode locked. A file, a symlink or the changes of a directory are
//!   handed out as whatever derefs to them, so each may be behind a lock of its
//!   own. The caller lets go of one before it asks for the next.
//! * **Waiting:** [`Nodes::listing`] and [`Nodes::rule_file`] may answer
//!   `None`, "not known". The walk is in doubt then, and what is in doubt stays
//!   as it is and is reported, never hidden. So an implementation that must not
//!   wait for jj-daemon answers `None`, notes what it missed, and has the walk
//!   run again.
//! * **Nodes nobody looked up** may be unknown to the store
//!   ([`Nodes::is_known`]). They are unchanged. The walk registers one only
//!   where it has to report it.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::ops::DerefMut;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs_reimpl::types::INodeNo;

use crate::cas::FileId;
use crate::cas::SymlinkId;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::checkout::TreeEntries;
use crate::classify::OVERLAY_GENERATION;
use crate::local_file::LocalFile;
use crate::name_rules::ChangeTable;
use crate::name_rules::EntryChange;
use crate::overlay::TreeListing;
use crate::overlay_index::Persist;

/// What an unhydrated directory remembers: where its tree is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JjNotHydrated {
    /// The directory's path in the committed tree, passed to `read_tree`.
    pub origin_path: String,
    pub tree_id: TreeId,
}

/// Where a symlink comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JjSymlinkState {
    /// From a tree entry; `target` is `None` until read.
    Clean {
        symlink_id: SymlinkId,
        origin_path: String,
        target: Option<String>,
    },
    /// Created locally at `generation` (the workspace `gen` counter).
    Local { target: String, generation: u64 },
}

impl JjSymlinkState {
    /// Makes this symlink a local one with no generation: an overlay entry.
    /// Does nothing while its target is not loaded.
    pub fn become_overlay(&mut self) {
        if let Some(target) = self.target().map(str::to_owned) {
            *self = Self::Local {
                target,
                generation: OVERLAY_GENERATION,
            };
        }
    }

    /// Gives a symlink that stopped being an overlay entry the real
    /// generation `generation`. Does nothing for any other symlink.
    pub fn heal_generation(&mut self, generation: u64) {
        if let Self::Local {
            generation: own, ..
        } = self
            && *own == OVERLAY_GENERATION
        {
            *own = generation;
        }
    }

    pub fn is_dirty(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    /// The `gen` counter value of its creation; `None` while clean.
    pub fn generation(&self) -> Option<u64> {
        match self {
            Self::Local { generation, .. } => Some(*generation),
            Self::Clean { .. } => None,
        }
    }

    /// The target, if known without a call.
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::Clean { target, .. } => target.as_deref(),
            Self::Local { target, .. } => Some(target),
        }
    }
}

/// A directory of the workspace, and the tree that its changes are relative to.
pub enum DirectoryNode {
    /// Nobody read its entries: it is this tree.
    Unread(JjNotHydrated),
    /// Reading its entries failed; nothing in it can have changed.
    Failed(JjNotHydrated),
    /// Its entries are in memory. One that was made here has no tree.
    Read(Option<JjNotHydrated>),
}

/// What a name split off its hard links becomes.
pub enum SplitCopy {
    File(Box<LocalFile>),
    Symlink(JjSymlinkState),
}

/// The nodes of one workspace (see the module documentation).
pub trait Nodes {
    /// A walk found the dirty entry at `path`, which the rules ignore, but
    /// could not tell whether it came with a moved directory, so that jj tracks
    /// it. It stays a change in that walk.
    fn note_in_doubt(&mut self, _path: &str) {}

    /// The directory `ino`; `None` if it is not one of the workspace's (the
    /// `.jj` marker).
    fn directory(&mut self, ino: INodeNo) -> VfsResult<Option<DirectoryNode>>;

    /// What the directory `ino` holds; nothing if its entries are not in
    /// memory.
    fn children(&mut self, ino: INodeNo) -> VfsResult<Vec<(OsString, INodeNo, FileType)>>;

    /// The same without the names, for whoever needs none.
    fn child_nodes(&mut self, ino: INodeNo) -> VfsResult<Vec<(INodeNo, FileType)>> {
        let children = self.children(ino)?.into_iter();
        Ok(children.map(|(_, ino, kind)| (ino, kind)).collect())
    }

    /// The recorded changes of the directory `ino`.
    fn changes(&mut self, ino: INodeNo) -> VfsResult<Option<impl DerefMut<Target = ChangeTable>>>;

    /// The file `ino`; `None` if it is something else.
    fn file(&mut self, ino: INodeNo) -> VfsResult<Option<impl DerefMut<Target = LocalFile>>>;

    /// The symlink `ino`; `None` if it is something else.
    fn symlink(
        &mut self,
        ino: INodeNo,
    ) -> VfsResult<Option<impl DerefMut<Target = JjSymlinkState>>>;

    /// Whether the file or symlink `ino`, which its directory has as `kind`,
    /// has bytes or a target of its own. Not if the store does not have it:
    /// nobody has changed it then. Fails as [`Self::file`] does.
    fn is_dirty(&mut self, ino: INodeNo, kind: FileType) -> VfsResult<bool> {
        if !self.is_known(ino) {
            return Ok(false);
        }
        Ok(match kind {
            FileType::RegularFile => self.file(ino)?.is_some_and(|file| file.is_dirty()),
            FileType::Symlink => {
                let symlink = self.symlink(ino)?;
                symlink.is_some_and(|symlink| symlink.is_dirty())
            }
            _ => false,
        })
    }

    /// Reads the target of the symlink `ino` if the tree did not inline it.
    /// An implementation that cannot wait for it notes it as missed, returns
    /// without it, and the walk is not whole.
    fn load_target(&mut self, ino: INodeNo) -> VfsResult<()>;

    /// Whether the store has `ino`.
    fn is_known(&self, ino: INodeNo) -> bool;

    /// Makes sure that the store has the child `name -> ino` of `parent`.
    fn register(&mut self, parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<()>;

    /// Like [`Self::register`], where `parent` may be unknown too. Returns
    /// whether the store has the child now.
    fn reach(&mut self, parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<bool>;

    /// Whether [`Self::demote_clean_file`] may be asked for `ino`. If not, the
    /// caller leaves the file where it is. By default it may: the content is
    /// read when it is needed.
    fn has_content(&mut self, _ino: INodeNo) -> VfsResult<bool> {
        Ok(true)
    }

    /// See [`LocalFile::demote_clean_to_overlay`]; reads the content first.
    fn demote_clean_file(&mut self, ino: INodeNo, target: PathBuf) -> VfsResult<Option<Persist>>;

    /// Gives the entry `name` of `parent`, a name of the linked file `ino`, a
    /// node of its own, and records that as a change with `generation`. Returns
    /// whether the overlay index has the new node at that path now, in place
    /// of the link.
    fn split_off(
        &mut self,
        ino: INodeNo,
        parent: INodeNo,
        name: &OsStr,
        copy: SplitCopy,
        generation: u64,
    ) -> VfsResult<bool>;

    /// Hears that the entry `name` of `parent` stays a link, as `error` kept it
    /// from getting a node of its own.
    fn not_split(&mut self, _parent: INodeNo, _name: &OsStr, _error: VfsError) {}

    /// Every name of the tree `tree_id` at `path`, or `None` if it is not
    /// known whole.
    fn listing(&self, path: &str, tree_id: &TreeId) -> Option<Arc<TreeListing>>;

    /// The bytes of a committed `.gitignore`, or `None` if they are not known.
    fn rule_file(&self, file_id: &FileId, origin_path: &str) -> Option<Vec<u8>>;
}

/// How a node can still be reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reach {
    /// A directory has a name for it.
    pub named: bool,
    /// A handle of it is open.
    pub open: bool,
}

/// The names and handles of the nodes, for the cleanup of files that nothing
/// reaches any more ([`crate::overlay::Overlay::clean_orphans`]).
pub trait Reachable {
    /// `None` if the store does not have `ino`.
    fn reach_of(&self, ino: INodeNo) -> Option<Reach>;

    /// Takes the link of `ino` to its directory `parent` away, if the store has
    /// both.
    fn detach(&mut self, ino: INodeNo, parent: INodeNo);

    /// The file `ino`; `None` if it is something else.
    fn unreached_file(&mut self, ino: INodeNo) -> Option<impl DerefMut<Target = LocalFile>>;
}

/// The nodes of a workspace that a checkout merges with another tree (see
/// [`crate::checkout::Merge`]). None of these steps waits for jj-daemon, but
/// for [`Self::copy_for_overlay`] and [`Nodes::load_target`], which belong to
/// the merge's first pass.
pub trait MergeNodes: Nodes {
    /// Makes the directory `ino`, whose entries are not in memory, the unread
    /// tree `tree_id` at `path`. Its times move on if that is another tree.
    fn reset_to_tree(&mut self, ino: INodeNo, path: &str, tree_id: &TreeId) -> VfsResult<()>;

    /// Has the directory `ino` read its tree again if that failed.
    fn forget_failure(&mut self, ino: INodeNo) -> VfsResult<()>;

    /// Whether the tree has entries that the directory `ino` could not read
    /// yet.
    fn misses_entries(&mut self, ino: INodeNo) -> VfsResult<bool>;

    /// See [`ChangeTable::capture_base`], unless that is done already.
    fn capture_base(&mut self, ino: INodeNo) -> VfsResult<()>;

    /// Gives the merged directory `ino` its new base, a tree with `entries`,
    /// and its changes against that. Returns the names of overlay entries that
    /// gave way to the tree's entry, each with the inode it named.
    fn rebase(
        &mut self,
        ino: INodeNo,
        base: Option<JjNotHydrated>,
        entries: &TreeEntries,
        changes: BTreeMap<OsString, EntryChange>,
    ) -> VfsResult<Vec<(OsString, INodeNo)>>;

    /// Settles the times of the merged directory `ino`, now `new_tree` at
    /// `path`.
    fn settle_times(
        &mut self,
        ino: INodeNo,
        path: &str,
        new_tree: Option<&TreeId>,
        listing_changed: bool,
    ) -> VfsResult<()>;

    /// Takes the entry `name -> ino` out of `parent`. Nothing is recorded.
    fn remove_entry(&mut self, parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<()>;

    /// Adds a new node for `entry`, at `path` in its tree, as `name` in
    /// `parent`. Nothing is recorded.
    fn insert_entry(
        &mut self,
        parent: INodeNo,
        name: &OsStr,
        path: &str,
        entry: &TreeEntryKind,
    ) -> VfsResult<()>;

    /// See [`LocalFile::copy_for_overlay`]; reads the content if the file `ino`
    /// is clean.
    fn copy_for_overlay(&mut self, ino: INodeNo, dest: &Path) -> VfsResult<()>;

    /// See [`LocalFile::become_overlay`].
    fn become_overlay(&mut self, ino: INodeNo, data: PathBuf) -> VfsResult<u16>;

    /// See [`LocalFile::retire`].
    fn retire(
        &mut self,
        ino: INodeNo,
        file_id: FileId,
        origin_path: String,
        executable: bool,
        size: Option<u64>,
    ) -> VfsResult<()>;

    /// Whether a handle of the file `ino` is open.
    fn is_open(&self, ino: INodeNo) -> VfsResult<bool>;

    /// The merge will put other content in the place of that of the file `ino`
    /// at `path`: the entry `new`, or nothing. Its first pass says so for each
    /// such file, and nothing has changed then.
    fn will_replace(
        &mut self,
        _ino: INodeNo,
        _path: &str,
        _new: Option<&TreeEntryKind>,
    ) -> VfsResult<()> {
        Ok(())
    }
}
