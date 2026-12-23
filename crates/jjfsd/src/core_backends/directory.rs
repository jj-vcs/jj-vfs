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

//! A directory of the workspace tree, for `core_vfs`.
//!
//! * [`DirectoryState`] is what jjfsd knows, `DirectoryBinding` is the backend
//!   (see [`super::file`]). A directory starts cold: its tree is read before
//!   the first call that needs an entry, never for a `getattr`.
//! * **All or nothing.** Every page is read before any entry shows. A page that
//!   fails leaves the directory cold, with no number taken. The failure stands
//!   for [`FAILURE_HOLD`], whatever it was, and then the tree is read again.
//! * **One read at a time.** The other requests that need an entry wait for it
//!   and look again, so they find its entries, or its failure.
//! * **Numbers.** Every entry gets its inode number with the listing, and the
//!   number stays reserved for that name for as long as this state lives. So
//!   `readdir` and a later lookup give the same one. The inode itself is made
//!   by the first lookup: listing a large directory makes none, and no tree
//!   below is read. If the inode has left the store since, the next lookup
//!   makes a new one, under a new number. Not for the marker, which has no tree
//!   entry to make it from.
//! * **Offsets.** `.` has 1, `..` has 2, and the entry at place `n` of the
//!   listing has `n + 3`. A `readdir` goes on with the entry after the offset
//!   it is given. The listing never changes while this state has it, so none is
//!   skipped or comes twice. Once names can come and go, an entry has to keep
//!   its place: a new one goes to the end, and a removed one leaves a gap.
//! * Read-only: every change fails with `EROFS`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::DirectoryBackend;
use core_vfs::core_vfs::backends::OpendirResult;
use core_vfs::core_vfs::backends::ReaddirCallback;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::user_context::UserContext;

use super::Missing;
use super::NotLocal;
use super::file::TreeFile;
use super::inode_states::InodeStates;
use super::inode_states::Registration;
use super::inode_states::TreeNode;
use super::read_only;
use super::symlink::TreeSymlink;
use super::workspace::ObjectSource;
use crate::cas::TreeEntry;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::content::FAILURE_HOLD;
use crate::marker_tree::MARKER_NAME;
use crate::tree_pages::read_whole_tree;

#[cfg(test)]
mod tests;

/// The handle of every directory: none keeps anything for one.
pub(super) const DIRECTORY_HANDLE: FileHandle = FileHandle::new(0);

/// The offsets of `.` and `..`. The entries follow.
const DOT: u64 = 1;
const DOT_DOT: u64 = 2;

/// A directory as its parent's tree entry describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeDirectory {
    pub tree_id: TreeId,
    /// Its path in the committed tree, which jj-daemon is asked with. Empty
    /// for the root.
    pub origin_path: String,
}

impl TreeDirectory {
    /// The node that the entry `name` of this directory describes.
    fn child(&self, name: &str, kind: TreeEntryKind) -> TreeNode {
        let origin_path = if self.origin_path.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", self.origin_path)
        };
        match kind {
            TreeEntryKind::File {
                file_id,
                executable,
                size,
            } => TreeNode::File(TreeFile {
                file_id,
                origin_path,
                executable,
                size,
            }),
            TreeEntryKind::Symlink { symlink_id, target } => TreeNode::Symlink(TreeSymlink {
                symlink_id,
                origin_path,
                target,
            }),
            TreeEntryKind::Tree { tree_id } => TreeNode::Directory(TreeDirectory {
                tree_id,
                origin_path,
            }),
        }
    }
}

/// The state of one directory inode.
pub struct DirectoryState {
    inner: Mutex<Inner>,
}

struct Inner {
    tree: TreeDirectory,
    /// Counts the replacements of `tree`, as for a file.
    version: u64,
    /// The `.jj` of the root. No tree entry of that name shows there, with a
    /// marker or without.
    marker: Option<InodeId>,
    listing: Listing,
    /// Held by the one request that reads this tree.
    fetching: Arc<tokio::sync::Mutex<()>>,
    /// Every time field: the clock at the first `getattr`, then fixed.
    time: Option<SystemTime>,
    /// The time that is stored for after a restart.
    recorded: Option<SystemTime>,
}

enum Listing {
    Cold,
    Loaded(Children),
    /// The last read failed, and that stands until then.
    Failed(VfsError, Instant),
}

struct Children {
    entries: Vec<Child>,
    /// The place of each name in `entries`.
    places: HashMap<String, usize>,
}

struct Child {
    name: String,
    ino: InodeId,
    kind: FileType,
    /// What the inode is made from; `None` for the marker.
    entry: Option<TreeEntryKind>,
    /// Reserves the number until the first lookup makes the inode, which has
    /// it from then on.
    reserved: Option<Registration>,
}

impl Children {
    /// Reserves a number below `parent` for each entry. On an error every
    /// number is free again.
    fn new(
        states: &Arc<InodeStates>,
        parent: InodeId,
        marker: Option<InodeId>,
        entries: Vec<TreeEntry>,
    ) -> VfsResult<Self> {
        let mut children = Self {
            entries: Vec::with_capacity(entries.len()),
            places: HashMap::with_capacity(entries.len()),
        };
        if let Some(ino) = marker {
            children.places.insert(MARKER_NAME.to_owned(), 0);
            children.entries.push(Child {
                name: MARKER_NAME.to_owned(),
                ino,
                kind: FileType::Directory,
                entry: None,
                reserved: None,
            });
        }
        for TreeEntry { name, kind } in entries {
            if parent == InodeId::ROOT && name == MARKER_NAME {
                // The name is reserved, also when no marker shows.
                continue;
            }
            let place = children.entries.len();
            if children.places.insert(name.clone(), place).is_some() {
                return Err(VfsError::eio(format!("a tree lists {name:?} twice")));
            }
            let registration = states.reserve(parent)?;
            children.entries.push(Child {
                name,
                ino: registration.ino(),
                kind: match kind {
                    TreeEntryKind::File { .. } => FileType::RegularFile,
                    TreeEntryKind::Symlink { .. } => FileType::Symlink,
                    TreeEntryKind::Tree { .. } => FileType::Directory,
                },
                entry: Some(kind),
                reserved: Some(registration),
            });
        }
        Ok(children)
    }

    fn get_mut(&mut self, name: &OsStr) -> Option<&mut Child> {
        // A name that is not UTF-8 is in no tree.
        let place = *self.places.get(name.to_str()?)?;
        self.entries.get_mut(place)
    }
}

impl DirectoryState {
    /// `time` is the one that the directory showed before a restart, if any.
    pub(super) fn new(tree: TreeDirectory, time: Option<SystemTime>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                tree,
                version: 0,
                marker: None,
                listing: Listing::Cold,
                fetching: Arc::default(),
                time,
                recorded: time,
            }),
        }
    }

    /// Lists the inode `marker` as `.jj`, whatever the tree has there.
    pub(super) fn set_marker(&self, marker: InodeId) -> VfsResult<()> {
        self.lock()?.marker = Some(marker);
        Ok(())
    }

    /// Whether the tree has to be read. Fails at once while the failure of an
    /// earlier read stands.
    pub(super) fn needs_listing(&self) -> VfsResult<bool> {
        match &self.lock()?.listing {
            Listing::Loaded(_) => Ok(false),
            Listing::Failed(error, until) if Instant::now() < *until => Err(error.clone()),
            Listing::Cold | Listing::Failed(..) => Ok(true),
        }
    }

    /// Reads the tree of the directory `ino`, unless it is here by the time it
    /// is this request's turn. An answer for a tree that was replaced meanwhile
    /// is dropped, a failure too.
    ///
    /// The wait for another read has no deadline of its own. That read has, and
    /// its failure stands for all who waited. One that was cancelled or
    /// panicked leaves nothing, so the next request reads.
    pub(super) fn load(
        &self,
        ino: InodeId,
        states: &Arc<InodeStates>,
        source: &ObjectSource,
    ) -> VfsResult<()> {
        let fetching = Arc::clone(&self.lock()?.fetching);
        let _alone = source.alone(&fetching)?;
        if !self.needs_listing()? {
            return Ok(());
        }
        let (tree, version, marker) = {
            let inner = self.lock()?;
            if !Arc::ptr_eq(&inner.fetching, &fetching) {
                // Of another tree, whose reads wait for each other.
                return Ok(());
            }
            (inner.tree.clone(), inner.version, inner.marker)
        };
        // Before the guard, so that it is dropped after it: numbers that go
        // back take the lock of the table.
        let loaded = source
            .fetch(read_whole_tree(
                &*source.cas,
                &source.workspace,
                &tree.origin_path,
                &tree.tree_id,
            ))?
            .and_then(|entries| Children::new(states, ino, marker, entries));
        if let Ok(children) = &loaded {
            states.forget_other_times(&tree.origin_path, children.places.keys());
        }
        let mut inner = self.lock()?;
        if inner.version != version {
            return Ok(());
        }
        match loaded {
            Ok(children) => inner.listing = Listing::Loaded(children),
            Err(error) => {
                // A cancelled read says nothing about the tree.
                if error.kind() != VfsErrorKind::Cancelled {
                    inner.listing = Listing::Failed(error.clone(), Instant::now() + FAILURE_HOLD);
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// Shows `time` instead of the clock at the first `getattr`, unless a time
    /// was stored or shown before. It is the same after a restart without being
    /// stored.
    pub(super) fn show_at_first(&self, time: SystemTime) -> VfsResult<()> {
        let mut inner = self.lock()?;
        if inner.time.is_none() {
            (inner.time, inner.recorded) = (Some(time), Some(time));
        }
        Ok(())
    }

    /// The time that is not stored yet, if any, and the entry it is for. Call
    /// [`Self::time_recorded`] once it is.
    pub(super) fn time_to_record(&self) -> VfsResult<Option<(TreeDirectory, SystemTime)>> {
        let inner = self.lock()?;
        let Some(time) = inner.time.filter(|time| inner.recorded != Some(*time)) else {
            return Ok(None);
        };
        Ok(Some((inner.tree.clone(), time)))
    }

    /// `time` is stored now.
    pub(super) fn time_recorded(&self, time: SystemTime) -> VfsResult<()> {
        self.lock()?.recorded = Some(time);
        Ok(())
    }

    /// Gives a directory that was not listed another tree, as a checkout will.
    #[cfg(test)]
    pub(super) fn replace(&self, tree: TreeDirectory) {
        let mut inner = self.lock().unwrap();
        assert!(!matches!(inner.listing, Listing::Loaded(_)));
        inner.tree = tree;
        inner.version += 1;
        inner.listing = Listing::Cold;
        inner.fetching = Arc::default();
        // Changed now, so never the time of the old one, stored or not.
        (inner.time, inner.recorded) = (None, None);
    }

    /// As for a file: a panic under the lock fails the directory from then on.
    fn lock(&self) -> VfsResult<MutexGuard<'_, Inner>> {
        self.inner
            .lock()
            .map_err(|_poisoned| VfsError::internal("a directory's state was left half-changed"))
    }
}

/// The backend of a directory inode.
pub(super) struct DirectoryBinding {
    state: Arc<DirectoryState>,
    /// Ends the inode's entry in `InodeStates` when the core drops the inode.
    registration: Registration,
    /// Owns the inodes made here too.
    owner: UserContext,
}

impl DirectoryBinding {
    pub(super) fn new(
        state: Arc<DirectoryState>,
        registration: Registration,
        owner: UserContext,
    ) -> Self {
        Self {
            state,
            registration,
            owner,
        }
    }

    fn ino(&self) -> InodeId {
        self.registration.ino()
    }

    fn children<'a>(&self, inner: &'a mut Inner) -> VfsResult<&'a mut Children> {
        match &mut inner.listing {
            Listing::Loaded(children) => Ok(children),
            Listing::Cold | Listing::Failed(..) => Err(NotLocal::error(
                self.ino(),
                Missing::Listing,
                &inner.tree.origin_path,
            )),
        }
    }
}

impl DirectoryBackend for DirectoryBinding {
    fn is_empty(&mut self, _context: &FsContext<'_>) -> VfsResult<bool> {
        Ok(self.children(&mut *self.state.lock()?)?.entries.is_empty())
    }

    /// Makes the inode at the first lookup. The core holds the lock of this
    /// inode, so no other lookup sees the number before its inode is there.
    fn lookup(&mut self, _context: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>> {
        let states = self
            .registration
            .states()
            .ok_or_else(|| VfsError::internal("the workspace is gone"))?;
        let (listed, reserved) = {
            let mut inner = self.state.lock()?;
            // Needs no tree, so `jj` finds the workspace without jj-daemon.
            if name == MARKER_NAME
                && let Some(marker) = inner.marker
            {
                return Ok(Some(marker));
            }
            let Some(child) = self.children(&mut inner)?.get_mut(name) else {
                return Ok(None);
            };
            (child.ino, child.reserved.take())
        };
        let registration = match reserved {
            Some(registration) => registration,
            None if states.is_in_store(listed) => return Ok(Some(listed)),
            None => states.reserve(self.ino())?,
        };
        let ino = registration.ino();
        let node = {
            let mut inner = self.state.lock()?;
            let child = self.children(&mut inner)?.get_mut(name);
            let entry = child.and_then(|child| {
                child.ino = ino;
                child.entry.clone()
            });
            // Never: the core holds the lock of this inode, and a listing
            // stays.
            let entry = entry.ok_or_else(|| VfsError::internal("an entry is gone"))?;
            inner.tree.child(&name.to_string_lossy(), entry)
        };
        states
            .staged(self.ino(), registration, node)
            .publish(&self.owner);
        Ok(Some(ino))
    }

    fn find_name_by_inode(
        &mut self,
        _context: &FsContext<'_>,
        child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        let mut inner = self.state.lock()?;
        let mut entries = self.children(&mut inner)?.entries.iter();
        let found = entries.find(|entry| entry.ino == child);
        Ok(found.map(|entry| OsString::from(&entry.name)))
    }

    fn opendir(&mut self, _context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.children(&mut *self.state.lock()?)?;
        Ok(OpendirResult {
            directory_handle: DIRECTORY_HANDLE,
            // Nothing invalidates the kernel's pages yet.
            can_cache: false,
        })
    }

    fn releasedir(&mut self, _context: &FsContext<'_>, _handle: FileHandle) -> VfsResult<()> {
        Ok(())
    }

    fn readdir(
        &mut self,
        _context: &FsContext<'_>,
        _handle: FileHandle,
        parent_ino: InodeId,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        let mut inner = self.state.lock()?;
        let children = self.children(&mut inner)?;
        let own = self.registration.ino();
        for (at, ino, name) in [(DOT, own, "."), (DOT_DOT, parent_ino, "..")] {
            if offset < at && reply(ino, at, FileType::Directory, OsStr::new(name)) {
                return Ok(());
            }
        }
        let first = usize::try_from(offset.saturating_sub(DOT_DOT)).unwrap_or(usize::MAX);
        let rest = children.entries.iter().enumerate().skip(first);
        for (place, child) in rest {
            let at = DOT_DOT + 1 + place as u64;
            if reply(child.ino, at, child.kind, OsStr::new(&child.name)) {
                return Ok(());
            }
        }
        Ok(())
    }

    fn get_children_count(&mut self, _context: &FsContext<'_>) -> VfsResult<u64> {
        Ok(self.children(&mut *self.state.lock()?)?.entries.len() as u64)
    }

    fn add_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: OsString,
        _inode_id: InodeId,
        _file_type: FileType,
    ) -> VfsResult<()> {
        Err(read_only())
    }

    fn remove_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
    ) -> VfsResult<Option<InodeId>> {
        Err(read_only())
    }

    fn mknod(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        Err(read_only())
    }

    fn mkdir(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        Err(read_only())
    }

    fn symlink(
        &mut self,
        _context: &FsContext<'_>,
        _link_name: &OsStr,
        _target: &OsStr,
    ) -> VfsResult<InodeId> {
        Err(read_only())
    }

    /// Needs no tree: a stat of a directory never asks jj-daemon.
    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let mut inner = self.state.lock()?;
        let time = *inner.time.get_or_insert_with(|| context.clock.now());
        Ok(BackendAttr {
            size: 0,
            blksize: 4096,
            atime: time,
            mtime: time,
            ctime: time,
            perm: 0o755,
            kind: FileType::Directory,
        })
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(read_only())
    }
}
