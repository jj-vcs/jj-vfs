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

//! The root directory of a mount, by the names of the default dispatcher.

pub use default_dispatcher::backends::ReaddirCallback;

pub mod jj_file {
    pub use real_jjfsd::backends::jj_file::*;
}

pub mod jj_directory {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::sync::Arc;

    use core_vfs::core_vfs::op_context::OpContext;
    use core_vfs::core_vfs::types::InodeId;
    use core_vfs::core_vfs::types::OpenFlags;
    pub use real_jjfsd::backends::jj_directory::root_extensions;

    use crate::cas::TreeId;
    use crate::client::Client;
    use crate::core_backends::Workspace;
    use crate::error::VfsResult;
    use crate::fs_context::FsContext;
    use crate::types::BackendAttr;
    use crate::types::FileType;
    use crate::vfs_core::only_in_the_default_one;
    use crate::vfs_core::tree_of;
    use crate::vfs_core::wait;

    pub struct JjHydrator;

    pub struct JjNotHydrated {
        pub origin_path: String,
        pub tree_id: TreeId,
    }

    /// Says which tree a mount starts on.
    pub struct JjDirectory {
        pub(crate) tree_id: TreeId,
        opened: Option<(Arc<Client>, Arc<Workspace>)>,
        changes: BTreeMap<OsString, Change>,
    }

    pub struct Listing(Vec<(OsString, InodeId)>);

    impl Listing {
        pub fn entries(self) -> Vec<(OsString, InodeId)> {
            self.0
        }
    }

    pub struct Change {
        pub base_kind: Option<FileType>,
    }

    impl JjDirectory {
        pub fn new(state: JjNotHydrated, _: BackendAttr, _: JjHydrator) -> Self {
            assert_eq!(state.origin_path, "", "only a root is made by hand");
            root_directory(state.tree_id)
        }

        /// Lists the directory, on a workspace of its own. The client that
        /// answers is the one of this call.
        pub fn ensure_hydrated(&mut self, context: &FsContext<'_>) -> VfsResult<Listing> {
            let owner = context.user_context;
            let mut tree = tree_of(self.tree_id.clone(), owner, context.extensions);
            let now = tree.cas.clone();
            let (client, workspace) = match &self.opened {
                Some(opened) => opened.clone(),
                None => {
                    let client = Client::new(now.clone());
                    tree.cas = client.clone();
                    let workspace = tree.open(context.rt)?;
                    self.opened.insert((client, workspace)).clone()
                }
            };
            let _client = client.replaced_by(now);
            let op = OpContext::new(owner);
            let flags = OpenFlags::new(libc::O_RDONLY);
            let fh = wait(workspace.opendir(&op, InodeId::ROOT, flags))?.directory_handle;
            let listed = wait(workspace.readdir(&op, InodeId::ROOT, fh, 0, usize::MAX));
            workspace.releasedir(&op, InodeId::ROOT, fh)?;
            let listed = listed?.into_iter();
            Ok(Listing(listed.map(|it| (it.name, it.ino)).collect()))
        }

        /// The directory of a mount, with what its workspace counts as changed.
        pub(crate) fn with_changes(changes: Vec<(OsString, Option<FileType>)>) -> Self {
            let changes = changes.into_iter();
            Self {
                changes: changes
                    .map(|(name, base_kind)| (name, Change { base_kind }))
                    .collect(),
                ..root_directory(TreeId::new(Vec::new()))
            }
        }

        pub fn changes(&self) -> &BTreeMap<OsString, Change> {
            &self.changes
        }
    }

    pub fn root_directory(tree_id: TreeId) -> JjDirectory {
        JjDirectory {
            tree_id,
            opened: None,
            changes: BTreeMap::new(),
        }
    }

    /// Ends a failure that never began.
    pub fn fail_add_child(fail: bool) {
        if fail {
            only_in_the_default_one("fail_add_child")
        }
    }

    pub fn fail_nth_add_child(nth: i64) {
        if nth >= 0 {
            only_in_the_default_one("fail_nth_add_child")
        }
    }

    pub fn fail_nth_move_removal(nth: i64) {
        if nth >= 0 {
            only_in_the_default_one("fail_nth_move_removal")
        }
    }

    pub fn fail_symlink_backend(fail: bool) {
        if fail {
            only_in_the_default_one("fail_symlink_backend")
        }
    }
}
