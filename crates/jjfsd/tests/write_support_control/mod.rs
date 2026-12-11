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

//! The `Control` handler of a [`Mount`] and shorthands for snapshot
//! entries, for the snapshot and checkout tests.

#![allow(dead_code)]

use std::sync::Arc;

use core_vfs_reimpl::clock::RealClock;
use jjfsd::cas::CasClient;
use jjfsd::cas::TreeId;
use jjfsd::fake_cas::FakeCas;

use crate::write_support::Env;
use crate::write_support::extensions;
use crate::write_support::owner;
use crate::write_support::workspace;
use crate::write_support_dirs::Mount;

impl Mount {
    /// A mount whose root also holds A5's `.jj` marker.
    pub fn with_marker(
        cas: Arc<FakeCas>,
        root_tree_id: TreeId,
        marker: jjfsd::marker::MarkerConfig,
    ) -> Self {
        let env = Env::new(cas.clone(), root_tree_id.clone());
        let fs = Arc::new(core_vfs_reimpl::vfs_core::VfsCore::new(
            Box::new(jjfsd::backends::jj_directory::root_directory(root_tree_id)),
            owner(),
            extensions(&cas, &env.overlay).with(marker),
            Arc::new(RealClock),
            env.rt.handle().clone(),
        ));
        Self { env, fs }
    }
}

impl Mount {
    /// The `Control` handler of this mount, uploading through the mount's
    /// `FakeCas`.
    pub fn handler(&self) -> jjfsd::checkout::JjControlHandler {
        self.handler_with(self.env.cas.clone())
    }

    /// The `Control` handler, uploading through `client`.
    pub fn handler_with(&self, client: Arc<dyn CasClient>) -> jjfsd::checkout::JjControlHandler {
        jjfsd::checkout::JjControlHandler::new(
            self.fs.clone(),
            self.env.overlay.clone(),
            client,
            workspace(),
        )
    }
}

/// Shorthands for expected snapshot entries.
pub mod entry {
    use jjfsd::cas::FileId;
    use jjfsd::cas::TreeId;
    use jjfsd::control::ChangedEntry;
    use jjfsd::control::ChangedEntryKind;

    pub fn file(path: &str, file_id: FileId) -> ChangedEntry {
        ChangedEntry {
            repo_path: path.to_owned(),
            kind: ChangedEntryKind::File {
                file_id,
                executable: false,
            },
        }
    }

    pub fn tree(path: &str, tree_id: TreeId) -> ChangedEntry {
        ChangedEntry {
            repo_path: path.to_owned(),
            kind: ChangedEntryKind::Tree { tree_id },
        }
    }

    pub fn symlink(path: &str, target: &str) -> ChangedEntry {
        ChangedEntry {
            repo_path: path.to_owned(),
            kind: ChangedEntryKind::Symlink {
                target: target.to_owned(),
            },
        }
    }

    pub fn deleted(path: &str) -> ChangedEntry {
        ChangedEntry {
            repo_path: path.to_owned(),
            kind: ChangedEntryKind::Deleted,
        }
    }
}
