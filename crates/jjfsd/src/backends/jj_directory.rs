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

//! A directory of the workspace tree. Owner: package A5, then A6.
//!
//! A `HydratingDirectoryBackend` whose not-hydrated state is the origin
//! `repo_path` and the `TreeId` (the workspace comes from the context's
//! extensions), and whose hydrator reads the tree with `CasClient::read_tree`
//! (all pages) into a `VirtualDirectory`: files become `JjFile`, symlinks
//! `JjSymlink`, and subtrees not-hydrated `JjDirectory`s, each recording its
//! origin path (the directory's path plus the entry name). It numbers them
//! with the `InodeAllocator` from the context's extensions; vfs_core
//! registers them, owned by the mount owner, on their first lookup.
//!
//! Once hydrated, the directory is core's plain `VirtualDirectory`: it keeps
//! no tree id, origin path, removed names or generation, and clean files and
//! symlinks carry no generation either. Package A6 records entry changes in
//! the overlay's side table, keyed by inode, not in the nodes (see
//! `overlay`). Contract note: the [`JjDirectory`] alias is provisional for
//! A6, which may change it.

use core_vfs::fs_context::FsContext;
use core_vfs::hydrating_directory_backend::HydrateFuture;
use core_vfs::hydrating_directory_backend::HydratingDirectoryBackend;
use core_vfs::hydrating_directory_backend::Hydrator;
use core_vfs::virtual_dir::VirtualDirectory;

use crate::cas::TreeId;

/// What an unhydrated directory remembers: where its tree is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JjNotHydrated {
    /// The directory's path in the committed tree, passed to `read_tree`.
    pub origin_path: String,
    pub tree_id: TreeId,
}

/// Reads the tree into a `VirtualDirectory`. It takes the `CasClient` and
/// the `WorkspaceRef` from the context's extensions (see `cas`). A named
/// type, so the snapshot walk can downcast to [`JjDirectory`].
#[derive(Clone, Copy, Debug, Default)]
pub struct JjHydrator;

impl Hydrator<JjNotHydrated, VirtualDirectory> for JjHydrator {
    fn hydrate<'a>(
        self,
        context: &'a FsContext<'a>,
        state: JjNotHydrated,
    ) -> HydrateFuture<'a, VirtualDirectory> {
        let _ = (context, state);
        todo!("A5: JjHydrator")
    }
}

/// A directory of the workspace tree, as the snapshot walk downcasts it.
pub type JjDirectory = HydratingDirectoryBackend<JjNotHydrated, VirtualDirectory, JjHydrator>;
