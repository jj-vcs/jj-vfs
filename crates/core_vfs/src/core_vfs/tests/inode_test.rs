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

use std::any::Any;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::time::SystemTime;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::OpendirResult;
use crate::core_vfs::backends::ReaddirCallback;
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
use crate::core_vfs::op_context::OpOrigin;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::user_context::UserContext;

fn with_fs_context<R>(f: impl FnOnce(&FsContext<'_>) -> R) -> R {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("failed to build test runtime");
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let extensions = Extensions::empty();
    let ctx = FsContext {
        user_context: UserContext::new(1000, 2000),
        origin: OpOrigin::ANONYMOUS,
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

struct DefaultDirBackend;

impl DirectoryBackend for DefaultDirBackend {
    fn is_empty(&mut self, _context: &FsContext<'_>) -> VfsResult<bool> {
        Ok(true)
    }

    fn lookup(&mut self, _context: &FsContext<'_>, _name: &OsStr) -> VfsResult<Option<InodeId>> {
        Ok(None)
    }

    fn find_name_by_inode(
        &mut self,
        _context: &FsContext<'_>,
        _child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        Ok(None)
    }

    fn opendir(&mut self, _context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpendirResult> {
        Ok(OpendirResult {
            directory_handle: FileHandle::new(1),
            can_cache: false,
        })
    }

    fn releasedir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
    ) -> VfsResult<()> {
        Ok(())
    }

    fn readdir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
        _parent_ino: InodeId,
        _offset: u64,
        _reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        Ok(())
    }

    fn add_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: OsString,
        _inode_id: InodeId,
        _file_type: FileType,
    ) -> VfsResult<()> {
        Ok(())
    }

    fn remove_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
    ) -> VfsResult<Option<InodeId>> {
        Ok(None)
    }

    fn mknod(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        Ok(InodeId::new(99))
    }

    fn mkdir(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        Ok(InodeId::new(99))
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(BackendAttr {
            kind: FileType::Directory,
            ..BackendAttr::default_for_file()
        })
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
        Ok(BackendAttr {
            kind: FileType::Directory,
            ..BackendAttr::default_for_file()
        })
    }

    fn symlink(
        &mut self,
        _context: &FsContext<'_>,
        _link_name: &OsStr,
        _target: &OsStr,
    ) -> VfsResult<InodeId> {
        Ok(InodeId::new(99))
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

#[test]
fn getxattr_defaults_to_enodata_across_inode_kinds() {
    with_fs_context(|ctx| {
        let name = OsStr::new("user.missing");
        let mut file = Inode::new(
            &ctx.user_context,
            InodeId::new(1),
            vec![InodeId::ROOT],
            InodeKind::File {
                backend: Box::new(StaticFile::new(Vec::new())),
                open_count: 0,
            },
            FileType::RegularFile,
        );
        let mut dir = Inode::new(
            &ctx.user_context,
            InodeId::new(2),
            vec![InodeId::ROOT],
            InodeKind::Directory {
                backend: Box::new(DefaultDirBackend),
            },
            FileType::Directory,
        );
        let mut symlink = Inode::new(
            &ctx.user_context,
            InodeId::new(3),
            vec![InodeId::ROOT],
            InodeKind::Symlink {
                backend: Box::new(OkSymlinkBackend(BackendAttr {
                    kind: FileType::Symlink,
                    ..BackendAttr::default_for_file()
                })),
            },
            FileType::Symlink,
        );

        assert_eq!(file.getxattr(ctx, name).unwrap_err().errno(), libc::ENODATA);
        assert_eq!(dir.getxattr(ctx, name).unwrap_err().errno(), libc::ENODATA);
        assert_eq!(
            symlink.getxattr(ctx, name).unwrap_err().errno(),
            libc::ENODATA
        );
    });
}

#[test]
fn directory_backend_upcasts_to_any_for_downcasting() {
    let mut boxed: Box<dyn DirectoryBackend> = Box::new(DefaultDirBackend);
    let as_any: &dyn Any = boxed.as_ref();
    assert!(as_any.downcast_ref::<DefaultDirBackend>().is_some());

    let as_any_mut: &mut dyn Any = boxed.as_mut();
    assert!(as_any_mut.downcast_mut::<DefaultDirBackend>().is_some());
}
