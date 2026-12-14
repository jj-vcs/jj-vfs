// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::ffi::OsString;
use std::time::SystemTime;

use crate::core_vfs::backends::StaticFile;
use crate::core_vfs::backends::SymlinkBackend;
use crate::core_vfs::clock::RealClock;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::user_context::UserContext;

fn with_fs_context<R>(f: impl FnOnce(&FsContext<'_>) -> R) -> R {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("failed to build test runtime");
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let extensions = Extensions::empty();
    let ctx = FsContext {
        user_context: UserContext::new(1000, 2000),
        inode_store: &inode_store,
        clock: &RealClock,
        extensions: &extensions,
        rt: rt.handle(),
    };
    f(&ctx)
}

struct OkSymlinkBackend(BackendAttr);

impl SymlinkBackend for OkSymlinkBackend {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok(OsString::from("target"))
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.0)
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
        Ok(self.0)
    }
}

#[test]
fn setattr_error_preserves_uid_and_gid() {
    with_fs_context(|ctx| {
        let mut inode = Inode::new(
            &ctx.user_context,
            InodeId::new(10),
            vec![InodeId::ROOT],
            InodeKind::File {
                backend: Box::new(StaticFile::new(b"readonly".to_vec())),
                open_count: 0,
            },
            FileType::RegularFile,
        );

        let err = inode
            .setattr(ctx, None, Some(0), Some(0), None, None, None, None, None)
            .unwrap_err();
        assert_eq!(err.errno(), libc::EPERM);
        assert_eq!(inode.uid, 1000);
        assert_eq!(inode.gid, 2000);

        let attr = inode.getattr(ctx).expect("getattr must succeed");
        assert_eq!(attr.uid, 1000);
        assert_eq!(attr.gid, 2000);
    });
}

#[test]
fn setattr_success_updates_uid_and_gid() {
    with_fs_context(|ctx| {
        let mut inode = Inode::new(
            &ctx.user_context,
            InodeId::new(11),
            vec![InodeId::ROOT],
            InodeKind::Symlink {
                backend: Box::new(OkSymlinkBackend(BackendAttr {
                    kind: FileType::Symlink,
                    ..BackendAttr::default_for_file()
                })),
            },
            FileType::Symlink,
        );

        let attr = inode
            .setattr(
                ctx,
                None,
                Some(1001),
                Some(2001),
                None,
                None,
                None,
                None,
                None,
            )
            .expect("setattr must succeed");
        assert_eq!(attr.uid, 1001);
        assert_eq!(attr.gid, 2001);

        let attr = inode
            .setattr(ctx, None, Some(1002), None, None, None, None, None, None)
            .expect("uid-only setattr must succeed");
        assert_eq!(attr.uid, 1002);
        assert_eq!(attr.gid, 2001);

        let attr = inode
            .setattr(ctx, None, None, Some(2002), None, None, None, None, None)
            .expect("gid-only setattr must succeed");
        assert_eq!(attr.uid, 1002);
        assert_eq!(attr.gid, 2002);

        let final_attr = inode.getattr(ctx).expect("getattr must succeed");
        assert_eq!(final_attr.uid, 1002);
        assert_eq!(final_attr.gid, 2002);
    });
}
