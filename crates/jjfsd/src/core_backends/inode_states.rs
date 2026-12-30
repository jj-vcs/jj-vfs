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

//! Finds the state of a node by its inode number.
//!
//! The core's inode store hands out `Box<dyn FileBackend>`s, under the inode
//! lock. Reads that fetch before they lock, and later snapshot and checkout,
//! need the concrete state, and not only while they hold that lock.
//!
//! * **Weak both ways.** An entry holds weak references only, and the backend
//!   holds this table weakly. The table keeps no inode and no state alive.
//! * **The core decides who is a member.** A state is found only for the inode
//!   that the store has under that number at that moment, compared by address.
//!   An inode without a name (unlinked, still open) is a member until it leaves
//!   the store. An inode that left it is not, even while someone still holds
//!   it.
//! * **One entry per live node.** [`Registration`] makes the entry and takes it
//!   away when it is dropped, with the staged node or with the backend. So
//!   evicting needs no call here, and the table is as large as the set of nodes
//!   that exist. A number is free again only when its entry is gone.
//! * **What evicting needs:** exclusive access to the workspace, and an inode
//!   with no open handle and no kernel reference, that is as in the tree: the
//!   store has the only state of any other. Nothing here checks that:
//!   [`super::retire`] does, and is the only one that evicts.
//! * **Two steps.** A staged node has a number and an entry and is in no store:
//!   no lookup finds it, and dropping it undoes everything. Publishing cannot
//!   fail. Give the inode a name only after that.
//! * **Locking.** The table's lock covers one map access. The store can drop an
//!   inode under a shard lock, and that takes this lock, so nothing here may
//!   call the store, or drop an inode, while holding it.

use std::collections::hash_map::Entry as MapEntry;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::inode_store::InodeStore;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs_reimpl::types::INodeNo;
use foldhash::HashMap;

use super::answers::Answers;
use super::directory::Children;
use super::directory::DirectoryBinding;
use super::directory::DirectoryState;
use super::directory::TreeDirectory;
use super::file::FileBinding;
use super::file::FileState;
use super::file::TreeFile;
use super::marker::marker_inodes;
use super::order::Held;
use super::order::Rank;
use super::rename::Renaming;
use super::retire::give_back_room;
use super::symlink::SymlinkBinding;
use super::symlink::SymlinkState;
use super::symlink::TreeSymlink;
use crate::clean_times::CleanTimes;
use crate::clean_times::NewDirectory;
use crate::clean_times::NewEntries;
use crate::marker_tree::MarkerConfig;
use crate::mode_store::ModeStore;
use crate::overlay::Overlay;
use crate::snapshot::join_path;

#[cfg(test)]
mod tests;

/// The typed states of the nodes in one inode store.
pub struct InodeStates {
    store: Arc<InodeStore>,
    /// The times that nodes showed before a restart.
    times: Option<Arc<CleanTimes>>,
    changes: Option<Changes>,
    /// A change has panicked.
    changes_ended: AtomicBool,
    /// The rename that runs, if any (see [`super::rename`]).
    renaming: Mutex<Option<Renaming>>,
    /// What a checkout or a snapshot has made without a request for it. Its end
    /// looks whether somebody uses them by now.
    made_unasked: Mutex<Vec<InodeId>>,
    entries: Mutex<Entries>,
    /// See [`Kept`]. It guards nothing in memory.
    kept: Mutex<()>,
}

/// The right to change what is kept of new entries, which is stored by path.
/// Who has it reads the path and the state of an entry, and writes both before
/// anybody else does: nobody stores a mode that is not the last one, or for a
/// path that has another entry by then. A rename has it from before it is
/// recorded until the entries are kept at their new paths.
///
/// It is held over appends to one file, and never while something waits for
/// jj-daemon, for a request or for the lock of an inode.
pub(super) struct Kept<'a> {
    states: &'a InodeStates,
    _turn: MutexGuard<'a, ()>,
    _held: Held,
}

/// Where the changes made here are.
struct Changes {
    overlay: Arc<Overlay>,
    /// Who owns the nodes that come from there.
    owner: UserContext,
    /// What running requests have fetched to judge new names.
    answers: Mutex<Vec<Weak<Answers>>>,
}

/// With a fast hash, as in the store: a snapshot asks for every node, and the
/// numbers are our own.
type Entries = HashMap<InodeId, Entry>;

enum Entry {
    /// The number is taken by a node that is not published.
    Staged,
    Published {
        inode: Weak<Mutex<Inode>>,
        node: WeakNode,
    },
}

/// The state of a node, by its kind.
#[derive(Clone)]
pub(super) enum Node {
    File(Arc<FileState>),
    Symlink(Arc<SymlinkState>),
    Directory(Arc<DirectoryState>),
}

/// A node as its tree entry describes it.
pub(super) enum TreeNode {
    File(TreeFile),
    Symlink(TreeSymlink),
    Directory(TreeDirectory),
}

enum WeakNode {
    File(Weak<FileState>),
    Symlink(Weak<SymlinkState>),
    Directory(Weak<DirectoryState>),
}

impl Node {
    fn downgrade(&self) -> WeakNode {
        match self {
            Self::File(state) => WeakNode::File(Arc::downgrade(state)),
            Self::Symlink(state) => WeakNode::Symlink(Arc::downgrade(state)),
            Self::Directory(state) => WeakNode::Directory(Arc::downgrade(state)),
        }
    }
}

impl WeakNode {
    fn upgrade(&self) -> Option<Node> {
        match self {
            Self::File(state) => state.upgrade().map(Node::File),
            Self::Symlink(state) => state.upgrade().map(Node::Symlink),
            Self::Directory(state) => state.upgrade().map(Node::Directory),
        }
    }
}

impl TreeNode {
    pub(super) fn origin_path(&self) -> &str {
        match self {
            Self::File(file) => &file.origin_path,
            Self::Symlink(symlink) => &symlink.origin_path,
            Self::Directory(tree) => &tree.origin_path,
        }
    }

    /// Whether both are the same object at the same path. A size or a target
    /// that only one of them says makes no difference.
    pub(super) fn is_same_object(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::File(one), Self::File(other)) => {
                let TreeFile {
                    file_id,
                    origin_path,
                    executable,
                    size: _,
                } = one;
                *file_id == other.file_id
                    && *origin_path == other.origin_path
                    && *executable == other.executable
            }
            (Self::Symlink(one), Self::Symlink(other)) => {
                let TreeSymlink {
                    symlink_id,
                    origin_path,
                    target: _,
                } = one;
                *symlink_id == other.symlink_id && *origin_path == other.origin_path
            }
            (Self::Directory(one), Self::Directory(other)) => one == other,
            _ => false,
        }
    }
}

impl Node {
    /// Whether it has lost its last name.
    pub(super) fn is_unlinked(&self) -> VfsResult<bool> {
        match self {
            Self::File(state) => state.is_unlinked(),
            Self::Symlink(state) => state.is_unlinked(),
            Self::Directory(state) => state.is_unlinked(),
        }
    }

    /// What the node can be made from again, as it is now. `None` if anything
    /// would be lost: the node must stay in memory then. The parent has to say
    /// that it has the same (see [`DirectoryState::makes`]).
    pub(super) fn made_again_from(&self, modes: Option<&ModeStore>) -> VfsResult<Option<TreeNode>> {
        Ok(match self {
            Self::File(state) => state.made_again_from(modes)?.map(TreeNode::File),
            Self::Symlink(state) => state.made_again_from()?.map(TreeNode::Symlink),
            Self::Directory(state) => state.made_again_from()?.map(TreeNode::Directory),
        })
    }
}

impl InodeStates {
    /// The states of the nodes that will be in `store`. Without `times`, each
    /// node shows a new time after a restart.
    pub fn new(store: Arc<InodeStore>, times: Option<Arc<CleanTimes>>) -> Arc<Self> {
        Arc::new(Self {
            store,
            times,
            changes: None,
            changes_ended: AtomicBool::new(false),
            renaming: Mutex::default(),
            made_unasked: Mutex::default(),
            entries: Mutex::default(),
            kept: Mutex::default(),
        })
    }

    /// The same for a workspace with the changes that `overlay` has, which has
    /// the times too. What comes from there belongs to `owner`.
    pub fn with_changes(
        store: Arc<InodeStore>,
        overlay: Arc<Overlay>,
        owner: UserContext,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            times: None,
            changes: Some(Changes {
                overlay,
                owner,
                answers: Mutex::default(),
            }),
            changes_ended: AtomicBool::new(false),
            renaming: Mutex::default(),
            made_unasked: Mutex::default(),
            entries: Mutex::default(),
            kept: Mutex::default(),
        })
    }

    /// Where the changes made here are; `None` if there can be none.
    pub(super) fn overlay(&self) -> Option<&Arc<Overlay>> {
        self.changes.as_ref().map(|changes| &changes.overlay)
    }

    /// Who owns the changes made here.
    pub(super) fn owner(&self) -> Option<UserContext> {
        self.changes.as_ref().map(|changes| changes.owner)
    }

    /// Lets no further change begin: one has panicked.
    pub(super) fn end_changes(&self) {
        if !self.changes_ended.swap(true, Ordering::SeqCst) {
            tracing::error!(
                "a change panicked: every further one is refused until jjfsd is started again; \
                 what was written before is kept"
            );
        }
    }

    pub(super) fn changes_ended(&self) -> bool {
        self.changes_ended.load(Ordering::SeqCst)
    }

    /// Lets every question about a new name use `answers` for as long as the
    /// caller holds them.
    pub(super) fn offer(&self, answers: Answers) -> Arc<Answers> {
        let answers = Arc::new(answers);
        if let Some(changes) = &self.changes {
            let mut offered = lock(&changes.answers);
            offered.retain(|other| other.strong_count() > 0);
            offered.push(Arc::downgrade(&answers));
        }
        answers
    }

    pub(super) fn answers(&self) -> Vec<Arc<Answers>> {
        let Some(changes) = &self.changes else {
            return Vec::new();
        };
        let offered = lock(&changes.answers);
        offered.iter().filter_map(Weak::upgrade).collect()
    }

    /// See [`Children::bind_rules`]. Nothing to do if there can be no changes.
    pub(super) fn bind_rules(
        &self,
        dir: InodeId,
        tree: Option<&TreeDirectory>,
        children: &mut Children,
    ) -> VfsResult<()> {
        match &self.changes {
            Some(changes) => children.bind_rules(self, &changes.overlay, dir, tree, &changes.owner),
            None => Ok(()),
        }
    }

    pub(super) fn times(&self) -> Option<&CleanTimes> {
        match &self.changes {
            Some(changes) => Some(changes.overlay.clean_times()),
            None => self.times.as_deref(),
        }
    }

    /// The state of the file inode `ino`; `None` if the store has no such
    /// inode, or one that is not a file of jjfsd's.
    pub fn file(&self, ino: InodeId) -> Option<Arc<FileState>> {
        match self.node(ino)? {
            Node::File(state) => Some(state),
            Node::Symlink(_) | Node::Directory(_) => None,
        }
    }

    /// The state of the inode `ino`; `None` if the store has no such inode, or
    /// one that is not jjfsd's.
    pub(super) fn node(&self, ino: InodeId) -> Option<Node> {
        self.node_of(ino, &self.store.get_inode(ino)?)
    }

    /// The state of the inode `ino`, which the store has as `current`. The
    /// caller keeps that until this returns: dropping the last reference takes
    /// the lock of the table.
    fn node_of(&self, ino: InodeId, current: &Arc<Mutex<Inode>>) -> Option<Node> {
        match self.entries().get(&ino) {
            Some(Entry::Published { inode, node })
                if std::ptr::eq(inode.as_ptr(), Arc::as_ptr(current)) =>
            {
                node.upgrade()
            }
            _ => None,
        }
    }

    pub(super) fn inode(&self, ino: InodeId) -> Option<Arc<Mutex<Inode>>> {
        self.store.get_inode(ino)
    }

    /// Takes the inode `ino`, which has no name any more, out of the store. For
    /// the caller the same holds as for [`Self::evict`].
    pub(super) fn remove(&self, ino: InodeId) {
        drop(self.store.remove_inode(ino));
    }

    /// Takes the inode `ino` below `parent` out of the store. The caller has
    /// the exclusive guard and has checked that nobody needs it (see
    /// [`super::retire`]). Returns the number for the next inode of its name:
    /// the same one, unless somebody still looks at the old inode.
    pub(super) fn evict(
        self: &Arc<Self>,
        ino: InodeId,
        parent: InodeId,
    ) -> VfsResult<Registration> {
        // Its backend goes with it, and ends the entry.
        drop(self.store.remove_inode(ino));
        self.register(ino).or_else(|_taken| self.reserve(parent))
    }

    /// The directory `.jj`, if the root shows one.
    pub(super) fn marker(&self) -> Option<InodeId> {
        match self.node(InodeId::ROOT) {
            Some(Node::Directory(root)) => root.marker(),
            _ => None,
        }
    }

    /// The same for a snapshot, which must not take a node for another that
    /// could not be read: `None` only if the store has no such inode.
    pub(super) fn whole_node(&self, ino: InodeId) -> VfsResult<Option<Node>> {
        let Some(inode) = self.store.get_inode(ino) else {
            return Ok(None);
        };
        if inode.is_poisoned() {
            return Err(VfsError::internal("a panic left it half-changed"));
        }
        match self.node_of(ino, &inode) {
            Some(node) => Ok(Some(node)),
            None => Err(VfsError::internal(format!("inode {ino} has no state"))),
        }
    }

    /// Whether the store has the inode `ino`.
    pub(super) fn is_in_store(&self, ino: InodeId) -> bool {
        self.store.get_inode(ino).is_some()
    }

    /// Makes a new file below `parent`; see [`StagedNode`].
    pub fn stage_file(
        self: &Arc<Self>,
        parent: InodeId,
        file: TreeFile,
    ) -> VfsResult<StagedNode<'_>> {
        Ok(self.staged(parent, self.reserve(parent)?, TreeNode::File(file)))
    }

    /// Makes a new symlink below `parent`; see [`StagedNode`].
    pub fn stage_symlink(
        self: &Arc<Self>,
        parent: InodeId,
        symlink: TreeSymlink,
    ) -> VfsResult<StagedNode<'_>> {
        Ok(self.staged(parent, self.reserve(parent)?, TreeNode::Symlink(symlink)))
    }

    /// Puts the root directory into the store, whose number is fixed, with the
    /// `.jj` that `marker` describes. Fails if the store has a root. Every node
    /// found below it belongs to `owner` too.
    pub fn publish_root(
        self: &Arc<Self>,
        tree: TreeDirectory,
        marker: Option<&MarkerConfig>,
        owner: &UserContext,
    ) -> VfsResult<InodeId> {
        let root = InodeId::ROOT;
        if self.store.get_inode(root).is_some() {
            return Err(taken(root));
        }
        // Its own parent, as `..` says. So it has one link, like every
        // directory.
        let staged = self.staged(root, self.register(root)?, TreeNode::Directory(tree));
        if let (Some(config), Node::Directory(state)) = (marker, &staged.node) {
            let inodes = marker_inodes(self, root, config, owner)?;
            if let Some(marker) = inodes.first() {
                state.set_marker(marker.id)?;
            }
            // Nothing can fail from here on.
            for inode in inodes {
                self.store.store_inode(inode);
            }
        }
        Ok(staged.publish(owner))
    }

    /// The node `tree` below `parent`, under a number that is reserved.
    pub(super) fn staged(
        &self,
        parent: InodeId,
        registration: Registration,
        tree: TreeNode,
    ) -> StagedNode<'_> {
        let times = self.times();
        let node = match tree {
            TreeNode::File(file) => {
                let time =
                    times.and_then(|t| t.get(&file.origin_path, &file.file_id, file.executable));
                let modes = self.overlay().map(|overlay| overlay.modes());
                Node::File(Arc::new(FileState::new(file, time, modes, parent)))
            }
            TreeNode::Symlink(symlink) => {
                let time =
                    times.and_then(|t| t.get_symlink(&symlink.origin_path, &symlink.symlink_id));
                Node::Symlink(Arc::new(SymlinkState::new(symlink, time)))
            }
            TreeNode::Directory(tree) => {
                let time = times.and_then(|t| t.get_directory(&tree.origin_path, &tree.tree_id));
                Node::Directory(Arc::new(DirectoryState::new(tree, time)))
            }
        };
        StagedNode {
            states: self,
            parent,
            node,
            registration,
        }
    }

    /// Puts a node that is not as in the tree into the store, under a number
    /// that is reserved. The caller adds its name to `parent`.
    pub(super) fn publish_local(
        &self,
        parent: InodeId,
        registration: Registration,
        node: Node,
    ) -> VfsResult<InodeId> {
        let owner = self
            .owner()
            .ok_or_else(|| VfsError::internal("a change without a state directory"))?;
        let staged = StagedNode {
            states: self,
            parent,
            node,
            registration,
        };
        Ok(staged.publish(&owner))
    }

    /// Notes that the inode `ino` has a further name, in `parent`. Takes the
    /// lock of the inode.
    pub(super) fn add_name(&self, ino: InodeId, parent: InodeId) -> VfsResult<()> {
        let gone = || VfsError::internal(format!("inode {ino} with several names is gone"));
        let inode = self.store.get_inode(ino).ok_or_else(gone)?;
        let mut inode = inode.lock().map_err(|_poisoned| gone())?;
        inode.add_remove_parent(Some(parent), None);
        Ok(())
    }

    /// Notes that the inode `ino` has a name less, in `parent`. Takes the lock
    /// of the inode. Nothing to do if the store does not have it.
    pub(super) fn remove_name(&self, ino: InodeId, parent: InodeId) {
        if let Some(inode) = self.store.get_inode(ino)
            && let Ok(mut inode) = inode.lock()
        {
            inode.add_remove_parent(None, Some(parent));
        }
    }

    /// The directories with a name for `ino`; none if it is gone. Takes the
    /// lock of the inode.
    pub(super) fn parents(&self, ino: InodeId) -> Vec<InodeId> {
        let Some(inode) = self.store.get_inode(ino) else {
            return Vec::new();
        };
        // After a panic the parents may be wrong, but no worse than none.
        let inode = inode.lock().unwrap_or_else(PoisonError::into_inner);
        inode.parents.clone()
    }

    /// Whether a directory has a name for `ino`. `None` if the store does not
    /// have it. Takes the lock of the inode, and an error if a panic left that.
    pub(super) fn is_named(&self, ino: InodeId) -> Option<VfsResult<bool>> {
        let inode = self.store.get_inode(ino)?;
        let inode = inode.lock().map(|inode| !inode.parents.is_empty());
        Some(inode.map_err(|_poisoned| VfsError::internal("a panic left it half-changed")))
    }

    /// Stores the time that `ino` shows, if it is a new one, so that it shows
    /// the same after a restart. When this returns, it or a newer one is
    /// stored, whoever did it: requests for the same node take turns. Appends
    /// to a file, so call it with no lock held. A time that is lost costs a
    /// rebuild, never a write.
    ///
    /// What was renamed has no path to store it for. Its time is kept in memory
    /// until a checkout, or, if that can't be, the inode is
    /// ([`Self::lacks_time`]).
    pub(super) fn record_time(&self, ino: InodeId) -> VfsResult<()> {
        let Some(times) = self.times() else {
            return Ok(());
        };
        match self.node(ino) {
            Some(Node::File(state)) => {
                // Most looks have nothing to store, and wait for nobody.
                if state.time_to_record()?.is_none() {
                    return Ok(());
                }
                let _turn = state.turn_to_store();
                if let Some((file, time)) = state.time_to_record()?
                    && times.takes(&file.origin_path)
                {
                    self.test_point("time:shown");
                    times.put(&file.origin_path, &file.file_id, file.executable, time);
                    if !state.time_recorded(&file, time)? {
                        // A change came first and has forgotten it: the same
                        // content must not come back with an old time.
                        times.forget(&file.origin_path);
                    }
                }
            }
            Some(Node::Symlink(state)) => {
                if state.new_to_record()?.is_some() {
                    return self.kept().symlink(ino, &state);
                }
                if state.time_to_record()?.is_none() {
                    return Ok(());
                }
                let _turn = state.turn_to_store();
                if let Some((symlink, time)) = state.time_to_record()?
                    && times.takes(&symlink.origin_path)
                {
                    self.test_point("time:symlink");
                    times.put_symlink(&symlink.origin_path, &symlink.symlink_id, time);
                    if !state.time_recorded(time)? {
                        times.forget(&symlink.origin_path);
                    }
                }
            }
            Some(Node::Directory(state)) => {
                if state.new_to_record()?.is_some() {
                    // Not for an ignored one: a look need not wait there for a
                    // rename that writes.
                    if self.path_of_new(ino).is_some() {
                        self.kept().directory(ino, &state)?;
                    }
                    return Ok(());
                }
                if state.time_to_record()?.is_none() {
                    return Ok(());
                }
                let _turn = state.turn_to_store();
                if let Some((tree, time)) = state.time_to_record()?
                    && times.takes(&tree.origin_path)
                {
                    self.test_point("time:directory");
                    times.put_directory(&tree.origin_path, &tree.tree_id, time);
                    if !state.time_recorded(&tree, time)? {
                        times.forget(&tree.origin_path);
                        state.time_forgotten()?;
                    }
                }
            }
            None => {}
        }
        Ok(())
    }

    /// See [`Overlay::test_point`].
    fn test_point(&self, point: &str) {
        if let Some(overlay) = self.overlay() {
            overlay.test_point(point);
        }
    }

    fn path_of(&self, (dir, name): &(InodeId, String)) -> Option<String> {
        let dir = self.overlay()?.classifier().dir_path(INodeNo::from(*dir))?;
        Some(join_path(&dir, name))
    }

    /// The path of the directory `ino`, for what is kept of a new one. `None`
    /// for one that is ignored: the index has its mode, and nothing its time.
    fn path_of_new(&self, ino: InodeId) -> Option<String> {
        let classifier = self.overlay()?.classifier();
        let ino = INodeNo::from(ino);
        let is_ignored = classifier.is_ignored_node(ino);
        classifier.dir_path(ino).filter(|_| !is_ignored)
    }

    /// Waits for whoever changes what is kept of new entries.
    pub(super) fn kept(&self) -> Kept<'_> {
        let held = Held::take(Rank::Kept);
        // A panic can have left one entry without a mode or time, which is what
        // a full disk does, too.
        let turn = self.kept.lock().unwrap_or_else(PoisonError::into_inner);
        Kept {
            states: self,
            _turn: turn,
            _held: held,
        }
    }

    /// Forgets the times stored for `path` and all below it, which a rename
    /// took from there. For what moved they are kept in memory.
    pub(super) fn forget_moved_times(&self, path: &str) {
        if let Some(times) = self.times() {
            times.keep_moved_tree(path);
        }
    }

    /// Whether the time that a node made from `tree` shows would be lost with
    /// it: what is elsewhere now has nothing stored.
    pub(super) fn lacks_time(&self, tree: &TreeNode) -> bool {
        let times = self.times();
        times.is_some_and(|times| times.lacks_moved(tree.origin_path()))
    }

    /// Forgets the time stored for `path`.
    pub(super) fn forget_time(&self, path: &str) {
        if let Some(times) = self.times() {
            times.forget(path);
        }
    }

    /// Forgets the times stored for `path` and all below it.
    pub(super) fn forget_times_below(&self, path: &str) {
        if let Some(times) = self.times() {
            times.forget_tree_if_any(path);
        }
    }

    /// Forgets the stored times below the directory `path` of the names that
    /// are not among `names`, all that its tree has. If one comes back with
    /// another tree, it must not show the time from before. Appends to a file,
    /// so call it with no lock held.
    pub(super) fn forget_other_times<'a>(
        &self,
        path: &str,
        names: impl Iterator<Item = &'a Arc<str>>,
    ) {
        if let Some(times) = self.times() {
            times.retain_children_and_new(path, &names.map(|name| name.to_string()).collect());
        }
    }

    /// Takes a number for a node below `parent`. Fails if the store's
    /// allocator hands out one that is reserved or in use: publishing under it
    /// would replace an inode, with whatever it holds.
    pub(super) fn reserve(self: &Arc<Self>, parent: InodeId) -> VfsResult<Registration> {
        let ino = self.store.next_inode_id(parent);
        let reserved = ino == InodeId::INVALID || ino == InodeId::ROOT;
        if reserved || self.store.get_inode(ino).is_some() {
            return Err(taken(ino));
        }
        self.register(ino)
    }

    fn register(self: &Arc<Self>, ino: InodeId) -> VfsResult<Registration> {
        match self.entries().entry(ino) {
            MapEntry::Occupied(_) => Err(taken(ino)),
            MapEntry::Vacant(entry) => {
                entry.insert(Entry::Staged);
                Ok(Registration {
                    states: Arc::downgrade(self),
                    ino,
                })
            }
        }
    }

    /// How many numbers are taken.
    #[cfg(test)]
    pub(super) fn taken(&self) -> usize {
        self.entries().len()
    }

    pub(super) fn renaming(&self) -> MutexGuard<'_, Option<Renaming>> {
        lock(&self.renaming)
    }

    pub(super) fn made_unasked(&self) -> MutexGuard<'_, Vec<InodeId>> {
        lock(&self.made_unasked)
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        lock(&self.entries)
    }
}

/// Every change under these locks is one operation of the table, so a poisoned
/// lock guards a whole one.
fn lock<T>(table: &Mutex<T>) -> MutexGuard<'_, T> {
    table.lock().unwrap_or_else(PoisonError::into_inner)
}

fn taken(ino: InodeId) -> VfsError {
    VfsError::internal(format!("inode number {ino} was handed out twice"))
}

/// Owns the entry of one node.
pub(super) struct Registration {
    states: Weak<InodeStates>,
    ino: InodeId,
}

impl Kept<'_> {
    /// Keeps the time of the symlink `ino`, if no tree has it, for each of its
    /// names: after a restart each is a symlink of its own.
    fn symlink(&self, ino: InodeId, state: &SymlinkState) -> VfsResult<()> {
        let (Some(overlay), Some(times)) = (self.states.overlay(), self.states.times()) else {
            return Ok(());
        };
        let Some((place, target, time)) = state.new_to_record()? else {
            return Ok(());
        };
        let mut paths = overlay.classifier().ignored_paths(ino.into());
        if paths.is_empty() {
            // Not ignored, so it has only the one.
            paths.extend(self.states.path_of(&place));
        }
        self.states.test_point("time:new-symlink");
        for path in &paths {
            times.put_new_symlink(path, &target, time);
        }
        if !paths.is_empty() && !state.new_recorded(&place, time)? {
            // It has another time by now, or is gone.
            for path in &paths {
                times.forget_new(path);
            }
        }
        Ok(())
    }

    /// Keeps the time that `ino` shows, if it is a symlink, for its new name at
    /// `path`. To be called once the name is listed: whoever stores another
    /// time later knows the name.
    pub(super) fn linked(&self, ino: InodeId, path: &str) -> VfsResult<()> {
        let (Some(Node::Symlink(state)), Some(times)) =
            (self.states.node(ino), self.states.times())
        else {
            return Ok(());
        };
        let mut shown = state.new_shown()?;
        while let Some((target, time)) = shown {
            times.put_new_symlink(path, &target, time);
            let now = state.new_shown()?;
            if now.as_ref().is_some_and(|(_, now)| *now == time) {
                return Ok(());
            }
            times.forget_new(path);
            shown = now;
        }
        Ok(())
    }

    /// Keeps the mode and the time of the directory `ino`, if no tree has it
    /// and it is not ignored.
    fn directory(&self, ino: InodeId, state: &DirectoryState) -> VfsResult<()> {
        match self.states.path_of_new(ino) {
            Some(path) => self.directory_at(&path, state),
            None => Ok(()),
        }
    }

    fn directory_at(&self, path: &str, state: &DirectoryState) -> VfsResult<()> {
        let (Some(kept), Some(times)) = (state.new_to_record()?, self.states.times()) else {
            return Ok(());
        };
        if let Some(overlay) = self.states.overlay() {
            overlay.test_point("mode:taken");
        }
        times.put_new_directory(path, kept);
        if !state.new_recorded(kept)? {
            // A change came in between, and the time may be from before it.
            self.mode(path, state.mode()?);
            state.time_forgotten()?;
        }
        Ok(())
    }

    /// Keeps the mode of the new directory `path`, whose time is not known any
    /// more or not yet.
    pub(super) fn mode(&self, path: &str, mode: u16) {
        if let Some(times) = self.states.times() {
            times.put_new_directory(path, NewDirectory { mode, time: None });
        }
    }

    /// Keeps the mode of the directory `ino`, which was just made.
    pub(super) fn made(&self, ino: InodeId, mode: u16) {
        if let Some(path) = self.states.path_of_new(ino) {
            self.mode(&path, mode);
        }
    }

    /// Keeps the modes of the directory `ino` and of those in it, which were
    /// ignored until a rename.
    pub(super) fn directories_from(&self, ino: InodeId) -> VfsResult<()> {
        let mut left = vec![ino];
        while let Some(ino) = left.pop() {
            let Some(Node::Directory(state)) = self.states.node(ino) else {
                continue;
            };
            let Some(directories) = state.new_directories()? else {
                continue;
            };
            left.extend(directories);
            // Those below count as ignored until somebody looks again.
            let dir = INodeNo::from(ino);
            let overlay = self.states.overlay();
            // The kernel may go on showing the time without asking.
            if let Some(path) = overlay.and_then(|overlay| overlay.classifier().dir_path(dir)) {
                self.directory_at(&path, &state)?;
            }
        }
        Ok(())
    }

    /// Forgets what is kept at `path` and below it: its name has changed.
    pub(super) fn forget_tree(&self, path: &str) {
        if let Some(times) = self.states.times() {
            times.forget_new_tree(path);
        }
    }

    /// Takes what is kept at `path` and below it. Without [`Self::put`], a
    /// restart shows the mode 0755 there.
    pub(super) fn take(&self, path: &str) -> Option<NewEntries> {
        let entries = self.states.times()?.new_entries_at(path);
        self.forget_tree(path);
        Some(entries)
    }

    /// Keeps what was taken at `path` or at another one, which has it now.
    pub(super) fn put(&self, path: &str, entries: Option<&NewEntries>) {
        if let (Some(times), Some(entries)) = (self.states.times(), entries) {
            times.put_new_entries(path, entries);
        }
    }
}

impl Registration {
    pub(super) fn ino(&self) -> InodeId {
        self.ino
    }

    /// The table, unless the workspace is gone.
    pub(super) fn states(&self) -> Option<Arc<InodeStates>> {
        self.states.upgrade()
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(states) = self.states.upgrade() {
            let mut entries = states.entries();
            entries.remove(&self.ino);
            give_back_room(&mut entries);
        }
    }
}

/// A node with a number that is not in the store yet. Dropping it gives up the
/// number and leaves nothing behind.
#[must_use = "a staged node that is not published is undone"]
pub struct StagedNode<'a> {
    states: &'a InodeStates,
    parent: InodeId,
    node: Node,
    registration: Registration,
}

impl StagedNode<'_> {
    /// Puts the node into the store, owned by `owner`, and returns its number.
    /// The caller then adds its name to the parent.
    pub fn publish(self, owner: &UserContext) -> InodeId {
        let Self {
            states,
            parent,
            node,
            registration,
        } = self;
        let ino = registration.ino;
        let weak_node = node.downgrade();
        let (kind, file_type) = match node {
            Node::File(state) => (
                InodeKind::File {
                    backend: Box::new(FileBinding::new(state, registration)),
                    open_count: 0,
                },
                FileType::RegularFile,
            ),
            Node::Symlink(state) => (
                InodeKind::Symlink {
                    backend: Box::new(SymlinkBinding::new(state, registration)),
                },
                FileType::Symlink,
            ),
            Node::Directory(state) => (
                InodeKind::Directory {
                    backend: Box::new(DirectoryBinding::new(state, registration, *owner)),
                },
                FileType::Directory,
            ),
        };
        states
            .store
            .store_inode(Inode::new(owner, ino, vec![parent], kind, file_type));
        // Held until the entry is written: the backend ends the entry, so it
        // must not go first.
        if let Some(inode) = states.store.get_inode(ino) {
            let entry = Entry::Published {
                inode: Arc::downgrade(&inode),
                node: weak_node,
            };
            states.entries().insert(ino, entry);
        }
        ino
    }
}
