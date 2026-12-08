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

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::OpendirResult;
use crate::core_vfs::backends::ReaddirCallback;
use crate::core_vfs::backends::StaticFile;
use crate::core_vfs::clock::Clock;
use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::extensions::ExtensionsBuilder;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::op_context::OpContext;
use crate::core_vfs::op_context::OpOrigin;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::user_context::UserContext;
use crate::core_vfs::vfs_core::VfsCore;

struct FixedClock(SystemTime);

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn vfs_core_is_send_and_sync() {
    assert_send_sync::<VfsCore>();
}

#[test]
fn vfs_core_exposes_shared_dependencies_and_context() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(now));
    let inode_store = Arc::new(InodeStore::new(SequentialInodeIdAllocator::new()));

    let mut builder = ExtensionsBuilder::new();
    builder.insert::<u32>(42);
    let extensions = Arc::new(builder.build());

    let core = VfsCore::new(
        rt.handle().clone(),
        Arc::clone(&clock),
        Arc::clone(&inode_store),
        Arc::clone(&extensions),
    );

    let user = UserContext::with_pid(1000, 1000, 12345);
    let ctx = core.create_context(user);
    assert_eq!(ctx.user_context, user);
    assert!(std::ptr::eq(ctx.inode_store, inode_store.as_ref()));
    assert_eq!(ctx.clock.now(), now);
    assert_eq!(ctx.extensions.get::<u32>(), Some(&42));
    assert_eq!(ctx.block_on(async { 7u32 }), 7);
}

#[derive(Debug, PartialEq, Eq)]
struct RecordedReaddirCall {
    user_context: UserContext,
    fh: FileHandle,
    parent_ino: InodeId,
    offset: u64,
}

struct StubDirectoryBackend {
    entries: Vec<(InodeId, u64, FileType, OsString)>,
    recorded: Arc<Mutex<Vec<RecordedReaddirCall>>>,
}

impl DirectoryBackend for StubDirectoryBackend {
    fn is_empty(&mut self, _context: &FsContext<'_>) -> VfsResult<bool> {
        unimplemented!()
    }

    fn lookup(&mut self, _context: &FsContext<'_>, _name: &OsStr) -> VfsResult<Option<InodeId>> {
        unimplemented!()
    }

    fn find_name_by_inode(
        &mut self,
        _context: &FsContext<'_>,
        _child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        unimplemented!()
    }

    fn opendir(&mut self, _context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpendirResult> {
        unimplemented!()
    }

    fn releasedir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
    ) -> VfsResult<()> {
        unimplemented!()
    }

    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        parent_ino: InodeId,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.recorded.lock().unwrap().push(RecordedReaddirCall {
            user_context: context.user_context,
            fh: directory_handle,
            parent_ino,
            offset,
        });
        for (ino, next_offset, kind, name) in &self.entries {
            if *next_offset > offset && reply(*ino, *next_offset, *kind, name.as_os_str()) {
                break;
            }
        }
        Ok(())
    }

    fn add_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: OsString,
        _inode_id: InodeId,
        _file_type: FileType,
    ) -> VfsResult<()> {
        unimplemented!()
    }

    fn remove_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
    ) -> VfsResult<Option<InodeId>> {
        unimplemented!()
    }

    fn mknod(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        unimplemented!()
    }

    fn mkdir(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        unimplemented!()
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        unimplemented!()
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
        unimplemented!()
    }

    fn symlink(
        &mut self,
        _context: &FsContext<'_>,
        _link_name: &OsStr,
        _target: &OsStr,
    ) -> VfsResult<InodeId> {
        unimplemented!()
    }
}

fn make_test_core() -> (tokio::runtime::Runtime, Arc<InodeStore>, VfsCore) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let clock: Arc<dyn Clock> = Arc::new(FixedClock(UNIX_EPOCH));
    let inode_store = Arc::new(InodeStore::new(SequentialInodeIdAllocator::new()));
    let extensions = Arc::new(Extensions::empty());
    let core = VfsCore::new(
        rt.handle().clone(),
        clock,
        Arc::clone(&inode_store),
        extensions,
    );
    (rt, inode_store, core)
}

#[test]
fn readdir_streams_entries_and_passes_parent_and_context() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::with_pid(1000, 1000, 4242);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let dir_ino = InodeId::new(10);
    let child_ino = InodeId::new(11);
    inode_store.store_inode(Inode::new(
        &user,
        dir_ino,
        vec![InodeId::ROOT],
        InodeKind::Directory {
            backend: Box::new(StubDirectoryBackend {
                entries: vec![
                    (dir_ino, 1, FileType::Directory, OsString::from(".")),
                    (InodeId::ROOT, 2, FileType::Directory, OsString::from("..")),
                    (child_ino, 3, FileType::RegularFile, OsString::from("a.txt")),
                ],
                recorded: Arc::clone(&recorded),
            }),
        },
        FileType::Directory,
    ));

    let mut collected = Vec::new();
    let mut cb = |ino: InodeId, next_offset: u64, kind: FileType, name: &OsStr| -> bool {
        collected.push((ino, next_offset, kind, name.to_os_string()));
        false
    };
    let op = OpContext::with_origin(user, OpOrigin::next());
    core.readdir(&op, dir_ino, FileHandle::new(7), 2, &mut cb)
        .expect("readdir must succeed");

    assert_eq!(
        *recorded.lock().unwrap(),
        vec![RecordedReaddirCall {
            user_context: user,
            fh: FileHandle::new(7),
            parent_ino: InodeId::ROOT,
            offset: 2,
        }]
    );
    assert_eq!(
        collected,
        vec![(child_ino, 3, FileType::RegularFile, OsString::from("a.txt"))]
    );
}

#[test]
fn readdir_passes_invalid_parent_when_directory_has_no_parents() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(0, 0);
    let recorded = Arc::new(Mutex::new(Vec::new()));
    inode_store.store_inode(Inode::new(
        &user,
        InodeId::ROOT,
        vec![],
        InodeKind::Directory {
            backend: Box::new(StubDirectoryBackend {
                entries: vec![],
                recorded: Arc::clone(&recorded),
            }),
        },
        FileType::Directory,
    ));

    let mut cb =
        |_ino: InodeId, _next_offset: u64, _kind: FileType, _name: &OsStr| -> bool { false };
    let op = OpContext::new(user);
    core.readdir(&op, InodeId::ROOT, FileHandle::new(0), 0, &mut cb)
        .expect("readdir on root must succeed");

    assert_eq!(
        *recorded.lock().unwrap(),
        vec![RecordedReaddirCall {
            user_context: user,
            fh: FileHandle::new(0),
            parent_ino: InodeId::INVALID,
            offset: 0,
        }]
    );
}

#[test]
fn readdir_returns_not_found_for_missing_inode() {
    let (_rt, _inode_store, core) = make_test_core();
    let mut cb =
        |_ino: InodeId, _next_offset: u64, _kind: FileType, _name: &OsStr| -> bool { false };
    let op = OpContext::new(UserContext::new(1000, 1000));
    let err = core
        .readdir(&op, InodeId::new(999), FileHandle::new(0), 0, &mut cb)
        .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::NotFound);
    assert_eq!(err.errno(), libc::ENOENT);
}

#[test]
fn readdir_returns_not_a_directory_for_file_inode() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let file_ino = InodeId::new(20);
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"hello".to_vec())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    let mut cb =
        |_ino: InodeId, _next_offset: u64, _kind: FileType, _name: &OsStr| -> bool { false };
    let op = OpContext::new(user);
    let err = core
        .readdir(&op, file_ino, FileHandle::new(0), 0, &mut cb)
        .unwrap_err();
    assert_eq!(err.errno(), libc::ENOTDIR);
}
