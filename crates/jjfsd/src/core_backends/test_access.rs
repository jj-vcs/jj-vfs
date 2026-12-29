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
//! What tests outside this crate read of a workspace, and cannot see through
//! its operations.

use std::ffi::OsString;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;

use super::inode_states::Node;
use super::workspace::Workspace;

impl Workspace {
    /// The names of the directory `ino` that it counts as changed, sorted, each
    /// with the kind of what the tree has there.
    pub fn changed_names(&self, ino: InodeId) -> VfsResult<Vec<(OsString, Option<FileType>)>> {
        let Some(Node::Directory(directory)) = self.states.node(ino) else {
            return Err(VfsError::not_found());
        };
        let table = directory.changed_names()?;
        let changes = table.changes().iter();
        Ok(changes
            .map(|(name, change)| (name.clone(), change.base_kind))
            .collect())
    }

    /// Whether nothing is left to take out of memory. No job takes hold of the
    /// workspace then until something is forgotten or closed.
    pub fn is_quiet(&self) -> bool {
        self.uses.is_quiet()
    }
}
