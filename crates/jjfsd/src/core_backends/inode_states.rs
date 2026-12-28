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
//! * **Two steps.** A staged node has a number and an entry and is in no store:
//!   no lookup finds it, and dropping it undoes everything. Publishing cannot
//!   fail. Give the inode a name only after that.
//! * **Locking.** The table's lock covers one map access. The store can drop an
//!   inode under a shard lock, and that takes this lock, so nothing here may
//!   call the store, or drop an inode, while holding it.

use std::collections::HashMap;
use std::collections::hash_map::Entry as MapEntry;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::inode_store::InodeStore;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::user_context::UserContext;

use super::file::FileBinding;
use super::file::FileState;
use super::file::TreeFile;
use super::symlink::SymlinkBinding;
use super::symlink::SymlinkState;
use super::symlink::TreeSymlink;
use crate::clean_times::CleanTimes;

#[cfg(test)]
mod tests;

/// The typed states of the nodes in one inode store.
pub struct InodeStates {
    store: Arc<InodeStore>,
    /// The times that nodes showed before a restart.
    times: Option<Arc<CleanTimes>>,
    entries: Mutex<HashMap<InodeId, Entry>>,
}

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
}

enum WeakNode {
    File(Weak<FileState>),
    Symlink(Weak<SymlinkState>),
}

impl Node {
    fn downgrade(&self) -> WeakNode {
        match self {
            Self::File(state) => WeakNode::File(Arc::downgrade(state)),
            Self::Symlink(state) => WeakNode::Symlink(Arc::downgrade(state)),
        }
    }
}

impl WeakNode {
    fn upgrade(&self) -> Option<Node> {
        match self {
            Self::File(state) => state.upgrade().map(Node::File),
            Self::Symlink(state) => state.upgrade().map(Node::Symlink),
        }
    }
}

impl InodeStates {
    /// The states of the nodes that will be in `store`. Without `times`, each
    /// node shows a new time after a restart.
    pub fn new(store: Arc<InodeStore>, times: Option<Arc<CleanTimes>>) -> Arc<Self> {
        Arc::new(Self {
            store,
            times,
            entries: Mutex::default(),
        })
    }

    /// The state of the file inode `ino`; `None` if the store has no such
    /// inode, or one that is not a file of jjfsd's.
    pub fn file(&self, ino: InodeId) -> Option<Arc<FileState>> {
        match self.node(ino)? {
            Node::File(state) => Some(state),
            Node::Symlink(_) => None,
        }
    }

    /// The state of the inode `ino`; `None` if the store has no such inode, or
    /// one that is not jjfsd's.
    pub(super) fn node(&self, ino: InodeId) -> Option<Node> {
        let current = self.store.get_inode(ino)?;
        let entries = self.entries();
        let node = match entries.get(&ino) {
            Some(Entry::Published { inode, node })
                if std::ptr::eq(inode.as_ptr(), Arc::as_ptr(&current)) =>
            {
                node.upgrade()
            }
            _ => None,
        };
        // Before `current`: if that is the last reference by now, dropping it
        // takes the lock.
        drop(entries);
        node
    }

    /// Makes a new file below `parent`; see [`StagedNode`].
    pub fn stage_file(
        self: &Arc<Self>,
        parent: InodeId,
        file: TreeFile,
    ) -> VfsResult<StagedNode<'_>> {
        let time = self
            .times
            .as_ref()
            .and_then(|times| times.get(&file.origin_path, &file.file_id, file.executable));
        self.stage(parent, Node::File(Arc::new(FileState::new(file, time))))
    }

    /// Makes a new symlink below `parent`; see [`StagedNode`].
    pub fn stage_symlink(
        self: &Arc<Self>,
        parent: InodeId,
        symlink: TreeSymlink,
    ) -> VfsResult<StagedNode<'_>> {
        let time = self
            .times
            .as_ref()
            .and_then(|times| times.get_symlink(&symlink.origin_path, &symlink.symlink_id));
        self.stage(
            parent,
            Node::Symlink(Arc::new(SymlinkState::new(symlink, time))),
        )
    }

    /// Stores the time that `ino` shows, if it is a new one, so that it shows
    /// the same after a restart. When this returns, it is stored, whoever did
    /// it: two requests may both store it. Appends to a file, so call it with
    /// no lock held. A time that is lost costs a rebuild, never a write.
    pub(super) fn record_time(&self, ino: InodeId) -> VfsResult<()> {
        let Some(times) = &self.times else {
            return Ok(());
        };
        match self.node(ino) {
            Some(Node::File(state)) => {
                if let Some((file, time)) = state.time_to_record()? {
                    times.put(&file.origin_path, &file.file_id, file.executable, time);
                    state.time_recorded(time)?;
                }
            }
            Some(Node::Symlink(state)) => {
                if let Some((symlink, time)) = state.time_to_record()? {
                    times.put_symlink(&symlink.origin_path, &symlink.symlink_id, time);
                    state.time_recorded(time)?;
                }
            }
            None => {}
        }
        Ok(())
    }

    /// Takes a number for `node`. Fails if the store's allocator hands out a
    /// number that is reserved or in use: publishing under it would replace an
    /// inode, with whatever it holds.
    fn stage(self: &Arc<Self>, parent: InodeId, node: Node) -> VfsResult<StagedNode<'_>> {
        let ino = self.store.next_inode_id(parent);
        let reserved = ino == InodeId::INVALID || ino == InodeId::ROOT;
        if reserved || self.store.get_inode(ino).is_some() {
            return Err(taken(ino));
        }
        Ok(StagedNode {
            registration: self.register(ino)?,
            states: self,
            parent,
            node,
        })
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

    /// Every change under the lock is one map operation, so a poisoned lock
    /// guards a whole map.
    fn entries(&self) -> MutexGuard<'_, HashMap<InodeId, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn taken(ino: InodeId) -> VfsError {
    VfsError::internal(format!("inode number {ino} was handed out twice"))
}

/// Owns the entry of one node.
pub(super) struct Registration {
    states: Weak<InodeStates>,
    ino: InodeId,
}

impl Registration {
    pub(super) fn ino(&self) -> InodeId {
        self.ino
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(states) = self.states.upgrade() {
            states.entries().remove(&self.ino);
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
