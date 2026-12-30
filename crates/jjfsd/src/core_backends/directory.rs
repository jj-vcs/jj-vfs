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
//!   below is read. An inode that nobody needs leaves the store and gives its
//!   number back (see [`super::retire`]), for the next lookup. If it left
//!   without that, the next lookup takes a new number. Not for the marker,
//!   which has no tree entry to make it from.
//! * **Offsets.** `.` has 1, `..` has 2, and the entries follow. A `readdir`
//!   goes on with the entry after the offset it is given. An entry keeps its
//!   offset: a new one goes to the end, and a removed one leaves a gap. So none
//!   is skipped or comes twice while others come and go.
//! * **Directories without a tree** are made here or by an earlier jjfsd, and
//!   have their listing from the start. What an earlier jjfsd left in one that
//!   has a tree is there when its listing first shows (see [`super::restore`]).
//! * **Entries can be made and removed** (see [`super::names`]) and renamed
//!   (see [`super::rename`]), and the mode and the times set. Every other
//!   change fails with `EROFS`.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::mem::ManuallyDrop;
use std::ops::DerefMut;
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
use core_vfs_reimpl::types::INodeNo;
use tokio_util::sync::CancellationToken;

use super::Missing;
use super::NotLocal;
use super::S_IFMT;
use super::S_IFREG;
use super::answers::Answers;
use super::answers::NewName;
use super::file::HandedMode;
use super::file::TreeFile;
use super::guard::WorkspaceGuard;
use super::inode_states::InodeStates;
use super::inode_states::Registration;
use super::inode_states::TreeNode;
use super::order::NodeGuard;
use super::order::NodeState;
use super::read_only;
use super::restore::restore;
use super::symlink::TreeSymlink;
use super::workspace::RequestSource;
use crate::cas::TreeEntry;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::classify::Classifier;
use crate::classify::GITIGNORE_NAME;
use crate::clean_times::NewDirectory;
use crate::content::FAILURE_HOLD;
use crate::marker_tree::MARKER_NAME;
use crate::name_rules::ChangeTable;
use crate::name_rules::EntryChange;
use crate::nodes::DirectoryNode;
use crate::nodes::JjNotHydrated;
use crate::overlay::Overlay;
use crate::tree_pages::read_whole_tree;

mod checkout;
#[cfg(test)]
mod tests;

pub(super) use checkout::Placed;

/// The handle of every directory: none keeps anything for one.
pub(super) const DIRECTORY_HANDLE: FileHandle = FileHandle::new(0);

/// The offsets of `.` and `..`. The entries follow.
const DOT: u64 = 1;
const DOT_DOT: u64 = 2;

/// The mode of a directory of the tree, for which jj has none.
const MODE: u16 = 0o755;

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

/// The name that a tree has for `node`.
fn name_of(node: &TreeNode) -> &str {
    let path = node.origin_path();
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

/// The state of one directory inode.
pub struct DirectoryState {
    inner: NodeState<Inner>,
    /// As for a file, see [`Self::hand_mode`].
    turn: Mutex<()>,
}

pub(super) struct Inner {
    /// `None`: no tree has it.
    pub(super) tree: Option<TreeDirectory>,
    /// Counts the replacements of `tree`, as for a file.
    version: u64,
    /// The `.jj` of the root. No tree entry of that name shows there, with a
    /// marker or without.
    marker: Option<InodeId>,
    listing: Listing,
    /// The names that changed since the tree was read.
    pub(super) table: ChangeTable,
    /// Those of `table` that are ignored directories which a checkout kept. A
    /// restart shows them, so they are no reason not to store a time. Of the
    /// root only: elsewhere a restart shows a later time, as with the default
    /// jjfsd, but that one shows 1970 for the root.
    kept_ignored: HashSet<OsString>,
    /// A change of a name panicked. The listing is as before it or as after it,
    /// but what else depends on the name may not fit.
    pub(super) half_changed: bool,
    /// It was removed, so it is empty for good.
    pub(super) unlinked: bool,
    /// Held by the one request that reads this tree.
    fetching: Arc<tokio::sync::Mutex<()>>,
    /// Fires when `tree` is replaced.
    replaced: CancellationToken,
    /// The clock at the first `getattr`, until a change sets them.
    times: Option<Times>,
    /// The `mtime` that is stored for after a restart.
    pub(super) recorded: Option<SystemTime>,
    /// A change of a name has begun, and the core has not set its time yet.
    /// `times` is one from before it, so it may not be stored. A change that
    /// fails leaves this until the next one: then a restart shows a later time.
    pub(super) changing: bool,
    pub(super) mode: u16,
    /// The mode of the last `chmod`, with the bits that the core drops.
    asked_mode: Option<u16>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Times {
    pub(super) atime: SystemTime,
    pub(super) mtime: SystemTime,
    pub(super) ctime: SystemTime,
}

impl Inner {
    /// Whether a restart shows the entries of now, whatever is in the table.
    fn shows_all_after_restart(&self) -> bool {
        let mut names = self.table.changes().keys();
        names.all(|name| self.kept_ignored.contains(name))
    }

    /// What a restart needs of a directory that no tree has. `None` for another
    /// one.
    fn new_to_keep(&self) -> Option<NewDirectory> {
        let (None, Listing::Loaded(children)) = (&self.tree, &self.listing) else {
            return None;
        };
        let time = self.times.filter(|_| !self.changing);
        let kept = NewDirectory {
            mode: self.mode,
            time: time.map(|times| (children.entries.len(), times.mtime)),
        };
        (!self.unlinked).then_some(kept)
    }

    /// Whether a restart shows the entries that `times` belong to.
    fn may_store_time(&self) -> bool {
        self.shows_all_after_restart() && !self.unlinked && !self.changing
    }
}

impl Inner {
    /// Notes the change of `name` that a snapshot has to report.
    pub(super) fn record(&mut self, name: OsString, change: EntryChange) {
        self.kept_ignored.remove(&name);
        self.table.record(name, change);
    }
}

impl Times {
    pub(super) fn all(time: SystemTime) -> Self {
        Self {
            atime: time,
            mtime: time,
            ctime: time,
        }
    }
}

enum Listing {
    Cold,
    Loaded(Children),
    /// The last read failed, and that stands until then.
    Failed(VfsError, Instant),
    /// Some of what an earlier jjfsd left here may be missing, for good.
    Broken,
}

/// The entries of a directory.
#[derive(Default)]
pub(super) struct Children {
    /// By the offset that each is listed at.
    entries: BTreeMap<u64, Child>,
    /// Each name is the one of the entry, not a copy.
    offsets: HashMap<Arc<str>, u64>,
    /// How many entries the tree has.
    tree_len: usize,
}

pub(super) struct Child {
    name: Arc<str>,
    pub(super) ino: InodeId,
    pub(super) kind: FileType,
    /// What the tree has under the name.
    in_tree: Option<FileType>,
    /// What the inode is made from; `None` for the marker, and for what is not
    /// as in the tree.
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
            entries: BTreeMap::new(),
            offsets: HashMap::with_capacity(entries.len()),
            tree_len: 0,
        };
        if let Some(ino) = marker {
            children.add(MARKER_NAME.to_owned(), ino, FileType::Directory);
        }
        for TreeEntry { name, kind } in entries {
            if parent == InodeId::ROOT && name == MARKER_NAME {
                // The name is reserved, also when no marker shows.
                continue;
            }
            if children.contains(&name) {
                return Err(VfsError::eio(format!("a tree lists {name:?} twice")));
            }
            let registration = states.reserve(parent)?;
            let file_type = match kind {
                TreeEntryKind::File { .. } => FileType::RegularFile,
                TreeEntryKind::Symlink { .. } => FileType::Symlink,
                TreeEntryKind::Tree { .. } => FileType::Directory,
            };
            children.push(Child {
                name: name.into(),
                ino: registration.ino(),
                kind: file_type,
                in_tree: Some(file_type),
                entry: Some(kind),
                reserved: Some(registration),
            });
            children.tree_len += 1;
        }
        Ok(children)
    }

    /// Whether anything has the name.
    pub(super) fn contains(&self, name: &str) -> bool {
        self.offsets.contains_key(name)
    }

    /// Adds `child` at the end.
    fn push(&mut self, child: Child) {
        let last = self.entries.last_key_value().map_or(DOT_DOT, |(at, _)| *at);
        // The last entry may go. Then the next one gets its offset: a listing
        // that has got there has not seen the new one.
        self.offsets.insert(Arc::clone(&child.name), last + 1);
        self.entries.insert(last + 1, child);
    }

    /// What the tree has under `name`. Not the marker, whatever the tree has.
    pub(super) fn tree_kind(&self, name: &str) -> Option<FileType> {
        let child = self.get(OsStr::new(name))?;
        child.entry.as_ref().map(|_| child.kind)
    }

    /// What has `name` now, of the tree or not.
    pub(super) fn kind(&self, name: &str) -> Option<FileType> {
        self.get(OsStr::new(name)).map(|child| child.kind)
    }

    /// Adds the inode `ino`, which the store has, under a name that is free.
    pub(super) fn add(&mut self, name: String, ino: InodeId, kind: FileType) {
        self.push(Child {
            name: name.into(),
            ino,
            kind,
            in_tree: None,
            entry: None,
            reserved: None,
        });
    }

    pub(super) fn remove(&mut self, name: &str) {
        if let Some(offset) = self.offsets.remove(name) {
            self.entries.remove(&offset);
        }
    }

    /// Tells the classifier which file has the rules of the directory `dir`.
    /// One that is as in the tree gets its inode here, which says where its
    /// bytes are from then on. The caller holds no state lock.
    pub(super) fn bind_rules(
        &mut self,
        states: &InodeStates,
        overlay: &Overlay,
        dir: InodeId,
        tree: Option<&TreeDirectory>,
        owner: &UserContext,
    ) -> VfsResult<()> {
        let classifier = overlay.classifier();
        let file = self.get_mut(OsStr::new(GITIGNORE_NAME));
        let file = file.filter(|child| child.kind == FileType::RegularFile);
        let slot = file.as_ref().map(|child| INodeNo::from(child.ino));
        if let Some(child) = file {
            if let (Some(tree), Some(entry)) = (tree, &child.entry)
                && let Some(registration) = child.reserved.take()
            {
                let node = tree.child(GITIGNORE_NAME, entry.clone());
                states.staged(dir, registration, node).publish(owner);
            }
            if let Some(state) = states.file(child.ino) {
                state.attach_rules(classifier.cell_for(INodeNo::from(child.ino)))?;
            }
        }
        classifier.set_dir_gitignore(INodeNo::from(dir), slot);
        Ok(())
    }

    /// Makes the tree entry `name` one of `kind` that is not as in the tree,
    /// and returns the number it had. The caller publishes the inode under it.
    pub(super) fn replace(&mut self, name: &str, kind: FileType) -> Option<Registration> {
        let child = self.get_mut(OsStr::new(name))?;
        (child.kind, child.entry) = (kind, None);
        child.reserved.take()
    }

    pub(super) fn get(&self, name: &OsStr) -> Option<&Child> {
        // Every name here is UTF-8.
        self.entries.get(self.offsets.get(name.to_str()?)?)
    }

    fn get_mut(&mut self, name: &OsStr) -> Option<&mut Child> {
        self.entries.get_mut(self.offsets.get(name.to_str()?)?)
    }
}

impl Inner {
    /// The entries of this directory, whose inode is `ino`.
    pub(super) fn children(&mut self, ino: InodeId) -> VfsResult<&mut Children> {
        match &mut self.listing {
            Listing::Loaded(children) => Ok(children),
            Listing::Cold | Listing::Failed(..) | Listing::Broken => {
                let path = self.tree.as_ref().map_or("", |tree| &tree.origin_path);
                Err(NotLocal::error(ino, Missing::Listing, path))
            }
        }
    }

    /// Notes what the tree has, before the first name changes. The listing has
    /// to be here.
    pub(super) fn capture_base(&mut self, classifier: &Classifier) {
        if let Listing::Loaded(children) = &self.listing
            && self.table.base_kinds().is_none()
        {
            let of_the_tree = children.entries.values().filter_map(|child| {
                let name = OsString::from(&*child.name);
                Some((name, INodeNo::from(child.ino), child.in_tree?))
            });
            self.table.capture_base(of_the_tree, classifier);
        }
    }
}

fn broken() -> VfsError {
    VfsError::eio(
        "a directory did not get back all that the state directory has for it; the next start \
         tries again",
    )
}

impl DirectoryState {
    /// `time` is the one that the directory showed before a restart, if any.
    pub(super) fn new(tree: TreeDirectory, time: Option<SystemTime>) -> Self {
        Self::with(Some(tree), Listing::Cold, time, MODE)
    }

    /// A directory that no tree has. It shows the clock, as one that was just
    /// made.
    pub(super) fn local(children: Children, mode: u16) -> Self {
        Self::with(None, Listing::Loaded(children), None, mode)
    }

    /// One that no tree has and that an earlier jjfsd has shown.
    pub(super) fn restored(children: Children, kept: NewDirectory) -> Self {
        let entries = children.entries.len();
        let time = kept.time.filter(|(before, _)| *before == entries);
        let time = time.map(|(_, time)| time);
        Self::with(None, Listing::Loaded(children), time, kept.mode)
    }

    fn with(
        tree: Option<TreeDirectory>,
        listing: Listing,
        time: Option<SystemTime>,
        mode: u16,
    ) -> Self {
        let table = match &tree {
            Some(_) => ChangeTable::default(),
            None => ChangeTable::without_base(),
        };
        Self {
            turn: Mutex::default(),
            inner: NodeState::new(
                "directory",
                Inner {
                    table,
                    kept_ignored: HashSet::new(),
                    half_changed: false,
                    unlinked: false,
                    tree,
                    version: 0,
                    marker: None,
                    listing,
                    fetching: Arc::default(),
                    replaced: CancellationToken::new(),
                    times: time.map(Times::all),
                    recorded: time,
                    changing: false,
                    mode,
                    asked_mode: None,
                },
            ),
        }
    }

    /// The directory as a snapshot sees it.
    pub(super) fn as_node(&self) -> VfsResult<DirectoryNode> {
        self.check_whole()?;
        let inner = self.lock()?;
        let tree = inner.tree.clone().map(|tree| JjNotHydrated {
            origin_path: tree.origin_path,
            tree_id: tree.tree_id,
        });
        match (&inner.listing, tree) {
            (Listing::Loaded(_), tree) => Ok(DirectoryNode::Read(tree)),
            (Listing::Cold, Some(tree)) => Ok(DirectoryNode::Unread(tree)),
            (Listing::Failed(..), Some(tree)) => Ok(DirectoryNode::Failed(tree)),
            (Listing::Broken, _) => Err(broken()),
            (_, None) => Err(VfsError::internal(
                "a directory has neither a tree nor entries",
            )),
        }
    }

    /// Its entries; none if they are not in memory.
    pub(super) fn entries(&self) -> VfsResult<Vec<(OsString, INodeNo, FileType)>> {
        self.each_child(|child| {
            let name = OsString::from(&*child.name);
            (name, INodeNo::from(child.ino), child.kind)
        })
    }

    /// The same without the names.
    pub(super) fn child_nodes(&self) -> VfsResult<Vec<(INodeNo, FileType)>> {
        self.each_child(|child| (INodeNo::from(child.ino), child.kind))
    }

    fn each_child<T>(&self, of: impl Fn(&Child) -> T) -> VfsResult<Vec<T>> {
        match &self.lock()?.listing {
            Listing::Loaded(children) => Ok(children.entries.values().map(of).collect()),
            Listing::Broken => Err(broken()),
            Listing::Cold | Listing::Failed(..) => Ok(Vec::new()),
        }
    }

    pub(super) fn changed_names(&self) -> VfsResult<impl DerefMut<Target = ChangeTable>> {
        Ok(self
            .lock()?
            .part(|inner| &inner.table, |inner| &mut inner.table))
    }

    /// Gives the entry `name`, one of the names of `old`, the inode `new` of
    /// its own, and records that with `generation`.
    pub(super) fn split(
        &self,
        classifier: &Classifier,
        name: &OsStr,
        (old, new): (InodeId, InodeId),
        generation: u64,
    ) -> VfsResult<()> {
        let mut inner = self.lock()?;
        inner.capture_base(classifier);
        let base_kind = inner.table.base_kind(name);
        let child = match &mut inner.listing {
            Listing::Loaded(children) => children.get_mut(name),
            Listing::Cold | Listing::Failed(..) | Listing::Broken => None,
        };
        let child = child.filter(|child| child.ino == old);
        let child = child.ok_or_else(|| VfsError::internal("the split name changed"))?;
        (child.ino, child.entry) = (new, None);
        let change = EntryChange {
            generation,
            base_kind,
        };
        inner.record(name.to_owned(), change);
        Ok(())
    }

    /// `None` also if a panic left this broken, which whoever reads it hears.
    pub(super) fn marker(&self) -> Option<InodeId> {
        self.lock().ok()?.marker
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
            Listing::Broken => Err(broken()),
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
        source: &RequestSource<'_>,
        guard: &WorkspaceGuard,
    ) -> VfsResult<()> {
        let fetching = Arc::clone(&self.lock()?.fetching);
        let _alone = source.alone(&fetching)?;
        if !self.needs_listing()? {
            return Ok(());
        }
        let (tree, version, marker, replaced) = {
            let inner = self.lock()?;
            if !Arc::ptr_eq(&inner.fetching, &fetching) {
                // Of another tree, whose reads wait for each other.
                return Ok(());
            }
            let Some(tree) = inner.tree.clone() else {
                return Ok(());
            };
            (tree, inner.version, inner.marker, inner.replaced.clone())
        };
        let read = read_whole_tree(
            &*source.cas,
            &source.workspace,
            &tree.origin_path,
            &tree.tree_id,
        );
        let Some(read) = source.fetch(&replaced, read)? else {
            return Ok(());
        };
        // Before the lock below, so that it is dropped after it: numbers that
        // go back take the lock of the table.
        let loaded = read.and_then(|entries| Children::new(states, ino, marker, entries));
        if let Ok(children) = &loaded {
            states.forget_other_times(&tree.origin_path, children.offsets.keys());
        }
        let error = match loaded {
            Ok(children) => return self.show(ino, (&tree, version), children, states, guard),
            Err(error) => error,
        };
        let mut inner = self.lock()?;
        if inner.version != version {
            return Ok(());
        }
        // A cancelled read says nothing about the tree.
        if error.kind() != VfsErrorKind::Cancelled {
            inner.listing = Listing::Failed(error.clone(), Instant::now() + FAILURE_HOLD);
        }
        Err(error)
    }

    /// Lists `children`, which were read from `tree` for `version`, and what an
    /// earlier jjfsd left here.
    fn show(
        &self,
        ino: InodeId,
        (tree, version): (&TreeDirectory, u64),
        mut children: Children,
        states: &Arc<InodeStates>,
        guard: &WorkspaceGuard,
    ) -> VfsResult<()> {
        // Nothing comes to what waits, so once it is empty it stays empty.
        if let Some(overlay) = states.overlay()
            && overlay.has_restored_pending()
        {
            let _alone = guard.exclusive();
            let path = overlay.classifier().dir_path(INodeNo::from(ino));
            let path = path.ok_or_else(|| VfsError::internal("a directory has no path"))?;
            {
                let mut inner = self.lock()?;
                if inner.version != version {
                    return Ok(());
                }
                // Until all is here, also if this panics.
                inner.listing = Listing::Broken;
            }
            // What was taken and did not come back is in the index alone, so it
            // must not be rewritten from memory any more.
            let index = ManuallyDrop::new(overlay.index_busy());
            if let Err(error) = restore(states, overlay, ino, path, &mut children) {
                tracing::error!("cannot bring back what the state directory has: {error}");
                return Err(error);
            }
            drop(ManuallyDrop::into_inner(index));
            states.bind_rules(ino, Some(tree), &mut children)?;
            self.lock()?.listing = Listing::Loaded(children);
            return Ok(());
        }
        // So that no checkout comes between the look at the version and the
        // end.
        let _with_others = guard.shared();
        if self.lock()?.version == version {
            states.bind_rules(ino, Some(tree), &mut children)?;
            // No new entry is here before the listing is, so what is kept of
            // one is from before a restart, and it did not come back.
            if let Some(overlay) = states.overlay()
                && let Some(path) = overlay.classifier().dir_path(INodeNo::from(ino))
            {
                let times = overlay.clean_times();
                times.retain_new(&path, |name| children.contains(name));
            }
        }
        let mut inner = self.lock()?;
        if inner.version == version {
            inner.listing = Listing::Loaded(children);
        }
        Ok(())
    }

    /// Brings back what waits below this directory, which is listed, in ones
    /// that it does not have. Called under the exclusive guard.
    pub(super) fn restore_more(
        &self,
        states: &Arc<InodeStates>,
        overlay: &Arc<Overlay>,
        ino: InodeId,
        path: String,
    ) -> VfsResult<()> {
        // Broken until all is here, as in `show`.
        let mut children = {
            let mut inner = self.lock()?;
            match std::mem::replace(&mut inner.listing, Listing::Broken) {
                Listing::Loaded(children) => children,
                other => {
                    inner.listing = other;
                    return Err(VfsError::internal("a directory is not listed"));
                }
            }
        };
        let index = ManuallyDrop::new(overlay.index_busy());
        if let Err(error) = restore(states, overlay, ino, path, &mut children) {
            tracing::error!("cannot bring back what the state directory has: {error}");
            return Err(error);
        }
        drop(ManuallyDrop::into_inner(index));
        self.lock()?.listing = Listing::Loaded(children);
        Ok(())
    }

    pub(super) fn is_listed(&self) -> VfsResult<bool> {
        Ok(matches!(self.lock()?.listing, Listing::Loaded(_)))
    }

    /// Fails if a panic has left it half changed. To be asked before anything
    /// is made of its names that lasts, like a snapshot. Reads don't need it.
    pub fn check_whole(&self) -> VfsResult<()> {
        if self.lock()?.half_changed {
            return Err(VfsError::eio(
                "a change of a name in this directory panicked",
            ));
        }
        Ok(())
    }

    /// Fetches what is missing to judge the new entry `name` of the directory
    /// `ino`, on top of the `known`. Called with no lock held.
    pub(super) fn fetch_answers(
        &self,
        (ino, name, (is_dir, moved, replaced)): (
            InodeId,
            &OsStr,
            (bool, Option<INodeNo>, Option<INodeNo>),
        ),
        known: Answers,
        overlay: &Overlay,
        source: &RequestSource<'_>,
    ) -> VfsResult<Answers> {
        let (base_path, base_kind) = {
            let inner = self.lock()?;
            let base_path = inner.tree.as_ref().map(|tree| tree.origin_path.clone());
            (base_path, inner.table.base_kind(name))
        };
        let new = NewName {
            dir: ino,
            base_path: base_path.as_deref(),
            name,
            is_dir,
            base_kind,
            moved,
            replaced,
        };
        known.fetch(&new, overlay, source)
    }

    /// Shows `time` instead of the clock at the first `getattr`, unless a time
    /// was stored or shown before.
    pub(super) fn show_at_first(&self, time: SystemTime) -> VfsResult<()> {
        let mut inner = self.lock()?;
        if inner.times.is_none() {
            inner.times = Some(Times::all(time));
        }
        Ok(())
    }

    /// Hands `mode` to the backend, as `FileState::hand_mode` does.
    pub(super) fn hand_mode(&self, mode: u16) -> VfsResult<HandedMode<'_>> {
        let turn = HandedMode::begin(&self.turn);
        self.lock()?.asked_mode = Some(mode);
        Ok(turn)
    }

    /// Its name is gone. Nothing can be made in it, and no time may be stored
    /// for it any more.
    pub(super) fn unlink(&self) -> VfsResult<()> {
        self.lock()?.unlinked = true;
        Ok(())
    }

    pub(super) fn is_unlinked(&self) -> VfsResult<bool> {
        Ok(self.lock()?.unlinked)
    }

    /// What has `name` in this directory, whose inode is `ino`.
    pub(super) fn find(
        &self,
        ino: InodeId,
        name: &OsStr,
    ) -> VfsResult<Option<(InodeId, FileType)>> {
        let mut inner = self.lock()?;
        let child = inner.children(ino)?.get(name);
        Ok(child.map(|child| (child.ino, child.kind)))
    }

    /// Whether a tree has it. Then no record says where it is.
    pub(super) fn is_of_a_tree(&self) -> VfsResult<bool> {
        Ok(self.lock()?.tree.is_some())
    }

    /// Whether nothing is in it. One that nobody has listed is as in its tree,
    /// and jj has no empty directories.
    pub(super) fn is_known_empty(&self) -> VfsResult<bool> {
        Ok(match &self.lock()?.listing {
            Listing::Loaded(children) => children.entries.is_empty(),
            Listing::Cold | Listing::Failed(..) | Listing::Broken => false,
        })
    }

    /// The entry that the directory can be made from again, or `None`; as for a
    /// file. Its listing must be exactly that of the tree, with no inode made
    /// from it: every number is reserved then.
    pub(super) fn made_again_from(&self) -> VfsResult<Option<TreeDirectory>> {
        let inner = self.lock()?;
        let Inner {
            tree,
            marker,
            listing,
            table,
            half_changed,
            unlinked,
            times,
            recorded,
            changing,
            mode,
            // Of the root, which stays.
            kept_ignored: _,
            // Of a state that goes.
            version: _,
            fetching: _,
            replaced: _,
            // Of a request that runs, and so has a reference.
            asked_mode: _,
        } = &*inner;
        let as_in_tree = match listing {
            // The next one that needs it reads it again.
            Listing::Cold | Listing::Failed(..) => true,
            // Another read would not notice what is missing.
            Listing::Broken => false,
            Listing::Loaded(children) => {
                let Children {
                    entries,
                    offsets: _,
                    tree_len,
                } = children;
                entries.len() == *tree_len
                    && entries
                        .values()
                        .all(|child| child.entry.is_some() && child.reserved.is_some())
            }
        };
        let same = as_in_tree
            && marker.is_none()
            && table.changes().is_empty()
            && !half_changed
            && !unlinked
            && !changing
            && *mode == MODE
            && *times == recorded.map(Times::all);
        Ok(tree.clone().filter(|_| same))
    }

    /// The number that the listing has for `name`.
    #[cfg(test)]
    pub(super) fn number_of(&self, name: &str) -> VfsResult<Option<InodeId>> {
        Ok(match &self.lock()?.listing {
            Listing::Loaded(children) => children.get(OsStr::new(name)).map(|child| child.ino),
            Listing::Cold | Listing::Failed(..) | Listing::Broken => None,
        })
    }

    /// How many entries are in memory.
    pub(super) fn listed(&self) -> VfsResult<usize> {
        Ok(match &self.lock()?.listing {
            Listing::Loaded(children) => children.entries.len(),
            Listing::Cold | Listing::Failed(..) | Listing::Broken => 0,
        })
    }

    /// Whether the next lookup of the inode `ino`, made from `node`, would make
    /// the same node again.
    pub(super) fn makes(&self, ino: InodeId, node: &TreeNode) -> VfsResult<bool> {
        let mut inner = self.lock()?;
        let Inner { tree, listing, .. } = &mut *inner;
        let (Some(tree), Listing::Loaded(children)) = (tree, listing) else {
            return Ok(false);
        };
        let name = name_of(node);
        let Some(child) = children.get_mut(OsStr::new(name)) else {
            return Ok(false);
        };
        let Some(entry) = child.entry.clone().filter(|_| child.ino == ino) else {
            return Ok(false);
        };
        Ok(tree.child(name, entry).is_same_object(node))
    }

    /// Takes back the number of `node`, whose inode has left the store. The
    /// next lookup makes it again, as if nobody had looked before, but a size
    /// or a target that was fetched meanwhile is not fetched again.
    pub(super) fn put_back(&self, node: &TreeNode, number: Registration) -> VfsResult<()> {
        let mut inner = self.lock()?;
        if let Listing::Loaded(children) = &mut inner.listing
            && let Some(child) = children.get_mut(OsStr::new(name_of(node)))
        {
            child.ino = number.ino();
            child.reserved = Some(number);
            match (&mut child.entry, node) {
                (Some(TreeEntryKind::File { size, .. }), TreeNode::File(file)) => {
                    *size = file.size;
                }
                (Some(TreeEntryKind::Symlink { target, .. }), TreeNode::Symlink(symlink)) => {
                    target.clone_from(&symlink.target);
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// See [`NodeState::turn_to_store`].
    pub(super) fn turn_to_store(&self) -> MutexGuard<'_, ()> {
        self.inner.turn_to_store()
    }

    /// The time that is not stored yet, if any, and the entry it is for. Call
    /// [`Self::time_recorded`] once it is. None is stored once names have
    /// changed: a restart may bring the listing of the tree back. Nor is one
    /// while a name changes. Until [`Self::time_recorded`] none counts as
    /// stored, as for a file.
    pub(super) fn time_to_record(&self) -> VfsResult<Option<(TreeDirectory, SystemTime)>> {
        let mut inner = self.lock()?;
        let time = inner.times.map(|times| times.mtime);
        let Some(time) = time.filter(|time| inner.recorded != Some(*time)) else {
            return Ok(None);
        };
        let tree = inner.tree.clone();
        let tree = tree.filter(|_| inner.may_store_time());
        if tree.is_some() {
            inner.recorded = None;
        }
        Ok(tree.map(|tree| (tree, time)))
    }

    /// `time` is stored now for `stored`. Returns whether it still may be.
    /// Otherwise the stored time must go again.
    pub(super) fn time_recorded(
        &self,
        stored: &TreeDirectory,
        time: SystemTime,
    ) -> VfsResult<bool> {
        let mut inner = self.lock()?;
        let same = inner.tree.as_ref() == Some(stored)
            && inner.times.is_some_and(|times| times.mtime == time)
            && inner.may_store_time();
        if same {
            inner.recorded = Some(time);
        }
        Ok(same)
    }

    pub(super) fn mode(&self) -> VfsResult<u16> {
        Ok(self.lock()?.mode)
    }

    /// The directories in one that no tree has. `None` for another one.
    pub(super) fn new_directories(&self) -> VfsResult<Option<Vec<InodeId>>> {
        let inner = self.lock()?;
        let (None, Listing::Loaded(children)) = (&inner.tree, &inner.listing) else {
            return Ok(None);
        };
        let children = children.entries.values();
        let directories = children.filter(|child| child.kind == FileType::Directory);
        Ok(Some(directories.map(|child| child.ino).collect()))
    }

    /// As [`Self::time_to_record`], for a directory that no tree has. All its
    /// entries come back after a restart but empty directories.
    pub(super) fn new_to_record(&self) -> VfsResult<Option<NewDirectory>> {
        let mut inner = self.lock()?;
        let is_stored =
            |kept: &NewDirectory| kept.time.is_some_and(|it| inner.recorded == Some(it.1));
        let new = inner.new_to_keep().filter(|kept| !is_stored(kept));
        if new.is_some() {
            inner.recorded = None;
        }
        Ok(new)
    }

    /// `kept` is stored now. Returns whether it still may be.
    pub(super) fn new_recorded(&self, kept: NewDirectory) -> VfsResult<bool> {
        let mut inner = self.lock()?;
        let same = inner.new_to_keep() == Some(kept);
        if same {
            inner.recorded = kept.time.map(|(_, time)| time);
        }
        Ok(same)
    }

    /// No time is stored any more: also not a newer one that another look has
    /// stored meanwhile. The next look stores it again.
    pub(super) fn time_forgotten(&self) -> VfsResult<()> {
        self.lock()?.recorded = None;
        Ok(())
    }

    /// Gives a directory that was not listed another tree, as a checkout will.
    #[cfg(test)]
    pub(super) fn replace(&self, tree: TreeDirectory) {
        let mut inner = self.lock().unwrap();
        assert!(!matches!(inner.listing, Listing::Loaded(_)));
        inner.tree = Some(tree);
        inner.version += 1;
        inner.listing = Listing::Cold;
        inner.fetching = Arc::default();
        std::mem::take(&mut inner.replaced).cancel();
        // Changed now, so never the time of the old one, stored or not.
        (inner.times, inner.recorded) = (None, None);
    }

    /// Changes the tree and the names of a listed directory, as a checkout
    /// will: `None` removes the name.
    #[cfg(test)]
    pub(super) fn check_out(&self, tree_id: TreeId, name: &str, entry: Option<TreeEntryKind>) {
        if entry.is_none() {
            self.remove_name(name);
        }
        let mut inner = self.lock().unwrap();
        inner.tree.as_mut().unwrap().tree_id = tree_id;
        let Listing::Loaded(children) = &mut inner.listing else {
            panic!("not listed");
        };
        match entry {
            Some(_) => children.get_mut(name.as_ref()).unwrap().entry = entry,
            None => children.tree_len -= 1,
        }
    }

    /// Removes a name that the tree has, as a program will.
    #[cfg(test)]
    pub(super) fn remove_name(&self, name: &str) {
        let mut inner = self.lock().unwrap();
        let Listing::Loaded(children) = &mut inner.listing else {
            panic!("not listed");
        };
        children.remove(name);
    }

    pub(super) fn lock(&self) -> VfsResult<NodeGuard<'_, Inner>> {
        self.inner.lock()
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

    pub(super) fn ino(&self) -> InodeId {
        self.registration.ino()
    }

    pub(super) fn states(&self) -> VfsResult<Arc<InodeStates>> {
        let gone = || VfsError::internal("the workspace is gone");
        self.registration.states().ok_or_else(gone)
    }

    pub(super) fn lock(&self) -> VfsResult<NodeGuard<'_, Inner>> {
        self.state.lock()
    }

    pub(super) fn state(&self) -> &DirectoryState {
        &self.state
    }

    fn children<'a>(&self, inner: &'a mut Inner) -> VfsResult<&'a mut Children> {
        inner.children(self.ino())
    }
}

impl DirectoryBackend for DirectoryBinding {
    fn is_empty(&mut self, _context: &FsContext<'_>) -> VfsResult<bool> {
        Ok(self.children(&mut *self.state.lock()?)?.entries.is_empty())
    }

    /// Makes the inode at the first lookup. The core holds the lock of this
    /// inode, so no other lookup sees the number before its inode is there.
    fn lookup(&mut self, _context: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>> {
        let states = self.states()?;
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
            // Never: the core holds the lock of this inode, a listing stays,
            // and what is not as in the tree stays in the store.
            let (Some(entry), Some(tree)) = (entry, &inner.tree) else {
                return Err(VfsError::internal("an entry is gone"));
            };
            tree.child(&name.to_string_lossy(), entry)
        };
        let classifier = states.overlay().map(|overlay| overlay.classifier());
        let dir = INodeNo::from(self.ino());
        if let (TreeNode::Directory(_), Some(classifier)) = (&node, classifier) {
            classifier.link_dir(ino.into(), dir, name.to_owned());
        }
        states
            .staged(self.ino(), registration, node)
            .publish(&self.owner);
        // It had left the store, and what is written to it from now on has to
        // count, too.
        if name == GITIGNORE_NAME
            && let (Some(classifier), Some(file)) = (classifier, states.file(ino))
        {
            file.attach_rules(classifier.cell_for(ino.into()))?;
            classifier.set_dir_gitignore(dir, Some(ino.into()));
        }
        Ok(Some(ino))
    }

    fn find_name_by_inode(
        &mut self,
        _context: &FsContext<'_>,
        child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        let mut inner = self.state.lock()?;
        let mut entries = self.children(&mut inner)?.entries.values();
        let found = entries.find(|entry| entry.ino == child);
        Ok(found.map(|entry| OsString::from(&*entry.name)))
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
        for (at, child) in children.entries.range(offset.saturating_add(1)..) {
            if reply(child.ino, *at, child.kind, OsStr::new(&*child.name)) {
                return Ok(());
            }
        }
        Ok(())
    }

    fn get_children_count(&mut self, _context: &FsContext<'_>) -> VfsResult<u64> {
        Ok(self.children(&mut *self.state.lock()?)?.entries.len() as u64)
    }

    /// The core asks for it for a hard link, and after a rename has taken the
    /// name away, which has added it, too.
    fn add_child(
        &mut self,
        _context: &FsContext<'_>,
        name: OsString,
        ino: InodeId,
        kind: FileType,
    ) -> VfsResult<()> {
        if self.is_renamed()? {
            return Ok(());
        }
        self.change_names(|directory| directory.link(&name, ino, kind))
    }

    fn remove_child(
        &mut self,
        _context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<Option<InodeId>> {
        self.take_name(name)
    }

    fn mknod(&mut self, _context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId> {
        if !matches!(mode & S_IFMT, 0 | S_IFREG) {
            // As in the default jjfsd: jj has no such entries.
            return Err(VfsError::from_errno(libc::ENOTSUP));
        }
        self.change_names(|directory| directory.make_file(name, (mode & 0o7777) as u16))
    }

    fn mkdir(&mut self, _context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId> {
        self.change_names(|directory| directory.make_directory(name, (mode & 0o7777) as u16))
    }

    fn symlink(
        &mut self,
        _context: &FsContext<'_>,
        link_name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<InodeId> {
        self.change_names(|directory| directory.make_symlink(link_name, target))
    }

    /// Needs no tree: a stat of a directory never asks jj-daemon.
    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let mut inner = self.state.lock()?;
        let now = || Times::all(context.clock.now());
        let times = *inner.times.get_or_insert_with(now);
        Ok(BackendAttr {
            size: 0,
            blksize: 4096,
            atime: times.atime,
            mtime: times.mtime,
            ctime: times.ctime,
            perm: inner.mode,
            kind: FileType::Directory,
        })
    }

    /// The core sets the times after an entry came or went, which can't fail.
    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        if self.states()?.overlay().is_none() || size.is_some() {
            return Err(read_only());
        }
        if let Some(perm) = perm {
            let asked = self.state.lock()?.asked_mode;
            self.change_names(|directory| directory.change_mode(asked.unwrap_or(perm)))?;
        }
        {
            let mut inner = self.state.lock()?;
            let now = context.clock.now();
            let times = inner.times.get_or_insert_with(|| Times::all(now));
            times.atime = atime.unwrap_or(times.atime);
            times.mtime = mtime.unwrap_or(times.mtime);
            times.ctime = ctime.unwrap_or(now);
            inner.changing &= mtime.is_none();
        }
        self.getattr(context)
    }
}
