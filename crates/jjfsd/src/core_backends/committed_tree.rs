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
//! Opens a committed tree as a [`Workspace`], alone or with the changes that a
//! state directory has.
//!
//! * **For every transport.** The FUSE binary and a caller without a mount open
//!   a tree with the same function, so they read it the same way.
//! * **One tree for its whole life.** Nothing replaces the root later.
//! * **The root shows 1970** as its time until a stored one says something
//!   else, as with the legacy backends. A start must not make it look changed.
//! * **Descriptors:** large files stay open up to a share of the process's
//!   limit, as for the legacy backends. Raise the limit first (see
//!   [`crate::overlay::raise_open_file_limit`]).

use std::sync::Arc;
use std::time::SystemTime;

use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::extensions::Extensions;
use core_vfs::core_vfs::fs_observer::FsObservers;
use core_vfs::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use core_vfs::core_vfs::inode_store::InodeStore;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs::core_vfs::vfs_core::VfsCore;

use super::InodeStates;
use super::ObjectSource;
use super::TreeDirectory;
use super::Workspace;
use super::inode_states::Node;
use crate::cas::CasClient;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::clean_times::CleanTimes;
use crate::content::HoldSlots;
use crate::marker_tree::MarkerConfig;
use crate::overlay::Overlay;
use crate::overlay::default_max_held_files;

/// A committed tree to serve.
pub struct CommittedTree {
    pub cas: Arc<dyn CasClient>,
    pub workspace: WorkspaceRef,
    pub root: TreeId,
    /// Shows a `.jj` directory that leads `jj` to jj-daemon.
    pub marker: Option<MarkerConfig>,
    /// The times that files showed before. Without it they show the time of
    /// their first use.
    pub times: Option<Arc<CleanTimes>>,
    /// Who owns every file.
    pub owner: UserContext,
}

impl CommittedTree {
    /// Fetches nothing. `runtime` runs the calls to jj-daemon and must outlive
    /// the last answer.
    pub fn open(self, runtime: &tokio::runtime::Handle) -> VfsResult<Arc<Workspace>> {
        let store = Arc::new(InodeStore::new(SequentialInodeIdAllocator::new()));
        let states = InodeStates::new(store.clone(), self.times.clone());
        self.open_with(states, store, runtime)
    }

    /// The same with what an earlier jjfsd left in `overlay`, whose times it
    /// shows instead of `times`. It announces nothing: see
    /// [`Workspace::announce_what_was_left`]. Call [`Workspace::restore_links`]
    /// before serving it.
    pub fn open_with_changes(
        self,
        overlay: Arc<Overlay>,
        runtime: &tokio::runtime::Handle,
    ) -> VfsResult<Arc<Workspace>> {
        let store = Arc::new(InodeStore::new(SequentialInodeIdAllocator::new()));
        overlay.classifier().ignore_reserved_names();
        let states = InodeStates::with_changes(store.clone(), overlay.clone(), self.owner);
        self.open_with(states, store, runtime)
    }

    fn open_with(
        self,
        states: Arc<InodeStates>,
        store: Arc<InodeStore>,
        runtime: &tokio::runtime::Handle,
    ) -> VfsResult<Arc<Workspace>> {
        let core = VfsCore::new(
            runtime.clone(),
            Arc::new(RealClock),
            store,
            Arc::new(Extensions::empty()),
            Arc::new(FsObservers::empty()),
        );
        states.publish_root(
            TreeDirectory {
                tree_id: self.root,
                origin_path: String::new(),
            },
            self.marker.as_ref(),
            &self.owner,
        )?;
        if let Some(Node::Directory(root)) = states.node(InodeId::ROOT) {
            // At the very first start only, and stored at once: if a later one
            // finds no time, the root has changed since somebody looked.
            if states.times().is_none_or(CleanTimes::is_new) {
                root.show_at_first(SystemTime::UNIX_EPOCH)?;
                states.record_time(InodeId::ROOT)?;
            }
        }
        let slots = HoldSlots::new(default_max_held_files());
        let source = ObjectSource::new(self.cas, self.workspace, slots, runtime.clone());
        Ok(Workspace::new(core, states, source))
    }
}
