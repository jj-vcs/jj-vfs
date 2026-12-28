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

//! What the legacy operations do for the transport beside answering requests.

use std::ffi::OsString;
use std::sync::Arc;

use core_vfs::core_vfs::op_context::OpContext;
use core_vfs_fuse::BackingFiles as _;

use super::FilesystemOperations;
use super::core_fh;
use super::inode_id;
use crate::clock::RealClock;
use crate::extensions::ExtensionsBuilder;
use crate::filesystem::Filesystem as _;
use crate::locking::lock_inode;
use crate::memory_nodes::MemoryChildFactory;
use crate::types::BackendAttr;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::types::OpenFlags;
use crate::user_context::UserContext;
use crate::vfs_core::VfsCore;
use crate::virtual_dir::VirtualDirectory;

/// The kernel got an error for the create, so it will never send the `forget`
/// nor the `release` that the core waits for.
#[test]
fn a_refused_create_gives_back_its_reference_and_its_handle() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();
    let user = UserContext::new(1000, 1000);
    let attr = BackendAttr {
        kind: FileType::Directory,
        perm: 0o755,
        ..BackendAttr::default_for_file()
    };
    let core = Arc::new(VfsCore::new(
        Box::new(VirtualDirectory::new(
            attr,
            Arc::new(MemoryChildFactory::new()),
        )),
        user,
        ExtensionsBuilder::new(),
        Arc::new(RealClock),
        rt.handle().clone(),
    ));
    let operations = FilesystemOperations {
        fs: core.clone(),
        passthrough: true,
    };
    for created in [true, false] {
        let name = OsString::from(format!("created-{created}"));
        let flags = OpenFlags::new(libc::O_RDWR);
        let (attr, opened) = core
            .create(user, INodeNo::ROOT, &name, 0o100644, 0, flags)
            .unwrap();
        let context = OpContext::new(user);
        operations.refused(&context, inode_id(attr.ino), core_fh(opened.fh), created);
        let references = lock_inode(core.store(), attr.ino)
            .unwrap()
            .get(attr.ino)
            .unwrap()
            .lookup_count;
        // An open that made nothing leaves the reference of the lookup alone.
        assert_eq!(references, u64::from(!created));
        core.read(user, attr.ino, opened.fh, 0, 1).unwrap_err();
    }
}
