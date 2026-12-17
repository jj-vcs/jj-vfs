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
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::UNIX_EPOCH;

use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::backends::OpenResult;
use crate::core_vfs::backends::StaticFile;
use crate::core_vfs::clock::Clock;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::extensions::ExtensionsBuilder;
use crate::core_vfs::fs_observer::FsObservers;
use crate::core_vfs::fs_observer::OpKind;
use crate::core_vfs::fs_observer::RenameDestination;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::op_context::OpContext;
use crate::core_vfs::op_context::OpOrigin;
use crate::core_vfs::tests::support::vfs_stubs::FailingObserver;
use crate::core_vfs::tests::support::vfs_stubs::FixedClock;
use crate::core_vfs::tests::support::vfs_stubs::ObservedEvent;
use crate::core_vfs::tests::support::vfs_stubs::OriginRecordingObserver;
use crate::core_vfs::tests::support::vfs_stubs::RecordedFallocateCall;
use crate::core_vfs::tests::support::vfs_stubs::RecordedReaddirCall;
use crate::core_vfs::tests::support::vfs_stubs::RecordedReleasedirCall;
use crate::core_vfs::tests::support::vfs_stubs::RecordingObserver;
use crate::core_vfs::tests::support::vfs_stubs::SplitPartitionAllocator;
use crate::core_vfs::tests::support::vfs_stubs::StubDirectoryBackend;
use crate::core_vfs::tests::support::vfs_stubs::StubFileBackend;
use crate::core_vfs::tests::support::vfs_stubs::StubSymlinkBackend;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::types::RenameFlags;
use crate::core_vfs::types::TimeOrNow;
use crate::core_vfs::user_context::UserContext;
use crate::core_vfs::vfs_core::LookupResult;
use crate::core_vfs::vfs_core::VfsCore;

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
        Arc::new(FsObservers::empty()),
    );

    let user = UserContext::with_pid(1000, 1000, 12345);
    let origin = OpOrigin::next();
    let ctx = core.create_context(&OpContext::with_origin(user, origin));
    assert_eq!(ctx.user_context, user);
    assert_eq!(ctx.origin, origin);
    assert!(std::ptr::eq(ctx.inode_store, inode_store.as_ref()));
    assert_eq!(ctx.clock.now(), now);
    assert_eq!(ctx.extensions.get::<u32>(), Some(&42));
    assert_eq!(ctx.block_on(async { 7u32 }), 7);

    let anon_ctx = core.create_context(&OpContext::new(user));
    assert_eq!(anon_ctx.origin, OpOrigin::ANONYMOUS);
}

fn make_test_core() -> (tokio::runtime::Runtime, Arc<InodeStore>, VfsCore) {
    make_test_core_with_observers(Arc::new(FsObservers::empty()))
}

fn make_test_core_with_observers(
    observers: Arc<FsObservers>,
) -> (tokio::runtime::Runtime, Arc<InodeStore>, VfsCore) {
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
        observers,
    );
    (rt, inode_store, core)
}

fn store_dir(
    inode_store: &InodeStore,
    user: &UserContext,
    ino: InodeId,
    parents: Vec<InodeId>,
    entries: Vec<(InodeId, u64, FileType, OsString)>,
) {
    inode_store.store_inode(Inode::new(
        user,
        ino,
        parents,
        InodeKind::Directory {
            backend: Box::new(StubDirectoryBackend::with_entries(entries)),
        },
        FileType::Directory,
    ));
}

fn file_open_count(inode_store: &InodeStore, ino: InodeId) -> u32 {
    let inode_arc = inode_store.get_inode(ino).unwrap();
    let inode = inode_arc.lock().unwrap();
    match &inode.inode_kind {
        InodeKind::File { open_count, .. } => *open_count,
        _ => panic!("expected file inode"),
    }
}

fn store_file(inode_store: &InodeStore, user: &UserContext, ino: InodeId, parents: Vec<InodeId>) {
    inode_store.store_inode(Inode::new(
        user,
        ino,
        parents,
        InodeKind::File {
            backend: Box::new(StaticFile::new(Vec::new())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));
}

fn inode_parents(inode_store: &InodeStore, ino: InodeId) -> Vec<InodeId> {
    inode_store
        .get_inode(ino)
        .unwrap()
        .lock()
        .unwrap()
        .parents
        .clone()
}

fn dir_child(
    core: &VfsCore,
    inode_store: &InodeStore,
    user: UserContext,
    dir_ino: InodeId,
    name: &OsStr,
) -> Option<InodeId> {
    let ctx = core.create_context(&OpContext::new(user));
    let arc = inode_store.get_inode(dir_ino).unwrap();
    let mut dir = arc.lock().unwrap();
    dir.try_as_dir_mut().unwrap().lookup(&ctx, name).unwrap()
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
            backend: Box::new(StubDirectoryBackend::with_entries_and_recorded(
                vec![
                    (dir_ino, 1, FileType::Directory, OsString::from(".")),
                    (InodeId::ROOT, 2, FileType::Directory, OsString::from("..")),
                    (child_ino, 3, FileType::RegularFile, OsString::from("a.txt")),
                ],
                Arc::clone(&recorded),
            )),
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
            backend: Box::new(StubDirectoryBackend::with_entries_and_recorded(
                vec![],
                Arc::clone(&recorded),
            )),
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

#[test]
fn lookup_existing_child_returns_attr_and_notifies_without_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let child_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(child_ino, 1, FileType::RegularFile, OsString::from("a.txt"))],
    );
    inode_store.store_inode(Inode::new(
        &user,
        child_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"hello".to_vec())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    let res = core
        .lookup(&OpContext::new(user), InodeId::ROOT, OsStr::new("a.txt"))
        .unwrap();

    let LookupResult::Found(entry) = res else {
        panic!("expected LookupResult::Found, got {res:?}");
    };
    assert!(entry.can_cache_attr);
    assert!(entry.can_cache_name);
    assert_eq!(entry.attr.ino, child_ino);
    assert_eq!(entry.attr.size, 5);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Lookup {
            parent: InodeId::ROOT,
            parent_path: None,
            name: OsString::from("a.txt"),
            child_ino: Some(child_ino),
        }]
    );
}

#[test]
fn lookup_existing_child_with_paths_resolves_parent_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let dir_ino = InodeId::new(10);
    let child_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(dir_ino, 1, FileType::Directory, OsString::from("dir"))],
    );
    store_dir(
        &inode_store,
        &user,
        dir_ino,
        vec![InodeId::ROOT],
        vec![(child_ino, 1, FileType::RegularFile, OsString::from("a.txt"))],
    );
    inode_store.store_inode(Inode::new(
        &user,
        child_ino,
        vec![dir_ino],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"hi".to_vec())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    let res = core
        .lookup(&OpContext::new(user), dir_ino, OsStr::new("a.txt"))
        .unwrap();

    let LookupResult::Found(entry) = res else {
        panic!("expected LookupResult::Found, got {res:?}");
    };
    assert!(entry.can_cache_attr);
    assert!(entry.can_cache_name);
    assert_eq!(entry.attr.ino, child_ino);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Lookup {
            parent: dir_ino,
            parent_path: Some(PathBuf::from("/dir")),
            name: OsString::from("a.txt"),
            child_ino: Some(child_ino),
        }]
    );
}

#[test]
fn lookup_missing_child_returns_not_found_and_notifies_negative() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    store_dir(&inode_store, &user, InodeId::ROOT, vec![], vec![]);

    let res = core
        .lookup(&OpContext::new(user), InodeId::ROOT, OsStr::new("missing"))
        .unwrap();

    assert_eq!(res, LookupResult::NotFound { can_cache: true });
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Lookup {
            parent: InodeId::ROOT,
            parent_path: None,
            name: OsString::from("missing"),
            child_ino: None,
        }]
    );
}

#[test]
fn lookup_missing_parent_returns_not_found() {
    let (_rt, _inode_store, core) = make_test_core();
    let op = OpContext::new(UserContext::new(1000, 1000));

    let err = core
        .lookup(&op, InodeId::new(999), OsStr::new("a.txt"))
        .unwrap_err();

    assert_eq!(err.kind(), VfsErrorKind::NotFound);
    assert_eq!(err.errno(), libc::ENOENT);
}

#[test]
fn getattr_existing_inode_returns_attr_and_notifies_with_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let file_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(file_ino, 1, FileType::RegularFile, OsString::from("f.txt"))],
    );
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"abc".to_vec())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    let res = core.getattr(&OpContext::new(user), file_ino).unwrap();

    assert_eq!(res.attr.ino, file_ino);
    assert_eq!(res.attr.size, 3);
    assert!(res.can_cache);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Getattr {
            ino: file_ino,
            path: Some(PathBuf::from("/f.txt")),
        }]
    );
}

#[test]
fn getattr_missing_inode_returns_not_found() {
    let (_rt, _inode_store, core) = make_test_core();
    let op = OpContext::new(UserContext::new(1000, 1000));

    let err = core.getattr(&op, InodeId::new(999)).unwrap_err();

    assert_eq!(err.kind(), VfsErrorKind::NotFound);
    assert_eq!(err.errno(), libc::ENOENT);
}

#[test]
fn opendir_directory_returns_result_and_notifies_with_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let dir_ino = InodeId::new(10);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(dir_ino, 1, FileType::Directory, OsString::from("dir"))],
    );
    store_dir(&inode_store, &user, dir_ino, vec![InodeId::ROOT], vec![]);

    let res = core
        .opendir(&OpContext::new(user), dir_ino, OpenFlags::new(0))
        .unwrap();

    assert_eq!(res.directory_handle, FileHandle::new(42));
    assert!(res.can_cache);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Opendir {
            ino: dir_ino,
            path: Some(PathBuf::from("/dir")),
        }]
    );
}

#[test]
fn opendir_file_inode_returns_not_a_directory() {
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

    let err = core
        .opendir(&OpContext::new(user), file_ino, OpenFlags::new(0))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
}

#[test]
fn readlink_symlink_returns_target_and_notifies_with_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let link_ino = InodeId::new(30);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(link_ino, 1, FileType::Symlink, OsString::from("lnk"))],
    );
    inode_store.store_inode(Inode::new(
        &user,
        link_ino,
        vec![InodeId::ROOT],
        InodeKind::Symlink {
            backend: Box::new(StubSymlinkBackend::new("../target")),
        },
        FileType::Symlink,
    ));

    let target = core.readlink(&OpContext::new(user), link_ino).unwrap();

    assert_eq!(target, OsString::from("../target"));
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Readlink {
            ino: link_ino,
            path: Some(PathBuf::from("/lnk")),
        }]
    );
}

#[test]
fn readlink_non_symlink_returns_invalid_argument() {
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

    let err = core.readlink(&OpContext::new(user), file_ino).unwrap_err();

    assert_eq!(err.kind(), VfsErrorKind::InvalidArgument);
    assert_eq!(err.errno(), libc::EINVAL);
}

#[test]
fn get_full_paths_nested_inode_returns_resolved_path() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let dir_ino = InodeId::new(10);
    let file_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(dir_ino, 1, FileType::Directory, OsString::from("dir"))],
    );
    store_dir(
        &inode_store,
        &user,
        dir_ino,
        vec![InodeId::ROOT],
        vec![(file_ino, 1, FileType::RegularFile, OsString::from("f.txt"))],
    );
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![dir_ino],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"hi".to_vec())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    let paths = core
        .get_full_paths(&OpContext::new(user), file_ino)
        .unwrap();

    assert_eq!(paths, vec![PathBuf::from("/dir/f.txt")]);
}

#[test]
fn get_full_paths_root_inode_returns_slash() {
    let (_rt, _inode_store, core) = make_test_core();
    let op = OpContext::new(UserContext::new(1000, 1000));

    let paths = core.get_full_paths(&op, InodeId::ROOT).unwrap();

    assert_eq!(paths, vec![PathBuf::from("/")]);
}

#[test]
fn get_full_paths_missing_inode_returns_not_found() {
    let (_rt, _inode_store, core) = make_test_core();
    let op = OpContext::new(UserContext::new(1000, 1000));

    let err = core.get_full_paths(&op, InodeId::new(999)).unwrap_err();

    assert_eq!(err.kind(), VfsErrorKind::NotFound);
    assert_eq!(err.errno(), libc::ENOENT);
}

#[test]
fn setattr_file_updates_attrs_and_notifies_with_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let dir_ino = InodeId::new(10);
    let file_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(dir_ino, 1, FileType::Directory, OsString::from("dir"))],
    );
    store_dir(
        &inode_store,
        &user,
        dir_ino,
        vec![InodeId::ROOT],
        vec![(file_ino, 1, FileType::RegularFile, OsString::from("f.txt"))],
    );
    let (mut backend, recorded_fh) = StubFileBackend::new(10);
    backend.set_open_result(OpenResult {
        fd: FileDescriptor::NativeHandle(FileHandle::new(77)),
        can_cache: true,
    });
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![dir_ino],
        InodeKind::File {
            backend: Box::new(backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));
    let logical_fh = core
        .open(
            &OpContext::new(user),
            file_ino,
            OpenFlags::new(libc::O_RDWR),
        )
        .unwrap()
        .fh;
    events.lock().unwrap().clear();

    let res = core
        .setattr(
            &OpContext::new(user),
            file_ino,
            Some(0o100600),
            Some(2000),
            Some(3000),
            Some(25),
            Some(TimeOrNow::Now),
            Some(TimeOrNow::SpecificTime(
                UNIX_EPOCH + Duration::from_secs(50),
            )),
            Some(UNIX_EPOCH + Duration::from_secs(60)),
            Some(logical_fh),
        )
        .unwrap();

    assert!(res.can_cache);
    assert_eq!(res.attr.ino, file_ino);
    assert_eq!(res.attr.size, 25);
    assert_eq!(res.attr.perm, 0o600);
    assert_eq!(res.attr.uid, 2000);
    assert_eq!(res.attr.gid, 3000);
    assert_eq!(res.attr.atime, UNIX_EPOCH);
    assert_eq!(res.attr.mtime, UNIX_EPOCH + Duration::from_secs(50));
    assert_eq!(res.attr.ctime, UNIX_EPOCH + Duration::from_secs(60));
    assert_eq!(
        *recorded_fh.lock().unwrap(),
        vec![Some(FileDescriptor::NativeHandle(FileHandle::new(77)))]
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::AttrChanged {
            ino: file_ino,
            path: Some(PathBuf::from("/dir/f.txt")),
        }]
    );
}

#[test]
fn setattr_directory_ignores_fh_and_updates_attrs() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    store_dir(&inode_store, &user, InodeId::ROOT, vec![], vec![]);

    let res = core
        .setattr(
            &OpContext::new(user),
            InodeId::ROOT,
            Some(0o700),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(FileHandle::new(999)),
        )
        .unwrap();

    assert!(res.can_cache);
    assert_eq!(res.attr.ino, InodeId::ROOT);
    assert_eq!(res.attr.perm, 0o700);
}

#[test]
fn setattr_file_with_unknown_fh_returns_badf() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let file_ino = InodeId::new(11);
    let (backend, _recorded_fh) = StubFileBackend::new(10);
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    let err = core
        .setattr(
            &OpContext::new(user),
            file_ino,
            None,
            None,
            None,
            Some(5),
            None,
            None,
            None,
            Some(FileHandle::new(999)),
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::EBADF);
}

#[test]
fn mkdir_valid_parent_creates_dir_updates_parent_times_and_notifies_with_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let parent_ino = InodeId::new(10);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(parent_ino, 1, FileType::Directory, OsString::from("parent"))],
    );
    store_dir(&inode_store, &user, parent_ino, vec![InodeId::ROOT], vec![]);

    let entry = core
        .mkdir(&OpContext::new(user), parent_ino, OsStr::new("sub"), 0o750)
        .unwrap();

    assert!(entry.can_cache_attr);
    assert!(entry.can_cache_name);
    assert_eq!(entry.attr.kind, FileType::Directory);
    assert_eq!(entry.attr.perm, 0o750);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Created {
            parent_ino,
            parent_path: Some(PathBuf::from("/parent")),
            parent_mtime: UNIX_EPOCH,
            name: OsString::from("sub"),
            child_ino: entry.attr.ino,
            child_kind: FileType::Directory,
            symlink_target: None,
        }]
    );
}

#[test]
fn mkdir_missing_parent_returns_not_found() {
    let (_rt, _inode_store, core) = make_test_core();
    let op = OpContext::new(UserContext::new(1000, 1000));

    let err = core
        .mkdir(&op, InodeId::new(999), OsStr::new("sub"), 0o755)
        .unwrap_err();

    assert_eq!(err.kind(), VfsErrorKind::NotFound);
    assert_eq!(err.errno(), libc::ENOENT);
}

#[test]
fn releasedir_directory_calls_backend_with_context_and_fh() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::with_pid(1000, 1000, 4242);
    let released = Arc::new(Mutex::new(Vec::new()));
    inode_store.store_inode(Inode::new(
        &user,
        InodeId::ROOT,
        vec![],
        InodeKind::Directory {
            backend: Box::new(StubDirectoryBackend::with_released(Arc::clone(&released))),
        },
        FileType::Directory,
    ));

    core.releasedir(&OpContext::new(user), InodeId::ROOT, FileHandle::new(77))
        .unwrap();

    assert_eq!(
        *released.lock().unwrap(),
        vec![RecordedReleasedirCall {
            user_context: user,
            fh: FileHandle::new(77),
        }]
    );
}

#[test]
fn releasedir_file_inode_returns_not_a_directory() {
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

    let err = core
        .releasedir(&OpContext::new(user), file_ino, FileHandle::new(77))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
}

#[test]
fn mknod_valid_parent_creates_file_updates_parent_times_and_notifies_with_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let parent_ino = InodeId::new(10);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(parent_ino, 1, FileType::Directory, OsString::from("parent"))],
    );
    store_dir(&inode_store, &user, parent_ino, vec![InodeId::ROOT], vec![]);

    let entry = core
        .mknod(
            &OpContext::new(user),
            parent_ino,
            OsStr::new("file.txt"),
            0o640,
        )
        .unwrap();

    assert!(entry.can_cache_attr);
    assert!(entry.can_cache_name);
    assert_eq!(entry.attr.kind, FileType::RegularFile);
    assert_eq!(entry.attr.perm, 0o640);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Created {
            parent_ino,
            parent_path: Some(PathBuf::from("/parent")),
            parent_mtime: UNIX_EPOCH,
            name: OsString::from("file.txt"),
            child_ino: entry.attr.ino,
            child_kind: FileType::RegularFile,
            symlink_target: None,
        }]
    );
}

#[test]
fn mknod_missing_parent_returns_not_found() {
    let (_rt, _inode_store, core) = make_test_core();
    let op = OpContext::new(UserContext::new(1000, 1000));

    let err = core
        .mknod(&op, InodeId::new(999), OsStr::new("file.txt"), 0o644)
        .unwrap_err();

    assert_eq!(err.kind(), VfsErrorKind::NotFound);
    assert_eq!(err.errno(), libc::ENOENT);
}

#[test]
fn unlink_file_removes_child_updates_parent_times_and_notifies_last_link() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let parent_ino = InodeId::new(10);
    let child_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(parent_ino, 1, FileType::Directory, OsString::from("parent"))],
    );
    store_dir(
        &inode_store,
        &user,
        parent_ino,
        vec![InodeId::ROOT],
        vec![(child_ino, 1, FileType::RegularFile, OsString::from("f.txt"))],
    );
    inode_store.store_inode(Inode::new(
        &user,
        child_ino,
        vec![parent_ino],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"hi".to_vec())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    core.unlink(&OpContext::new(user), parent_ino, OsStr::new("f.txt"))
        .unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Removed {
            parent_ino,
            parent_path: Some(PathBuf::from("/parent")),
            name: OsString::from("f.txt"),
            child_ino,
            child_kind: FileType::RegularFile,
            last_link: true,
        }]
    );
    assert_eq!(
        core.lookup(&OpContext::new(user), parent_ino, OsStr::new("f.txt"))
            .unwrap(),
        LookupResult::NotFound { can_cache: true }
    );
    assert_eq!(
        core.getattr(&OpContext::new(user), parent_ino)
            .unwrap()
            .attr
            .mtime,
        UNIX_EPOCH
    );
}

#[test]
fn unlink_hardlinked_file_notifies_not_last_link() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let child_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(child_ino, 1, FileType::RegularFile, OsString::from("f.txt"))],
    );
    inode_store.store_inode(Inode::new(
        &user,
        child_ino,
        vec![InodeId::ROOT, InodeId::new(12)],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"hi".to_vec())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    core.unlink(&OpContext::new(user), InodeId::ROOT, OsStr::new("f.txt"))
        .unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Removed {
            parent_ino: InodeId::ROOT,
            parent_path: None,
            name: OsString::from("f.txt"),
            child_ino,
            child_kind: FileType::RegularFile,
            last_link: false,
        }]
    );
}

#[test]
fn unlink_directory_returns_is_dir() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let dir_ino = InodeId::new(10);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(dir_ino, 1, FileType::Directory, OsString::from("sub"))],
    );
    store_dir(&inode_store, &user, dir_ino, vec![InodeId::ROOT], vec![]);

    let err = core
        .unlink(&OpContext::new(user), InodeId::ROOT, OsStr::new("sub"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::EISDIR);
}

#[test]
fn open_file_assigns_logical_fh_updates_open_count_and_notifies_with_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let file_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(file_ino, 1, FileType::RegularFile, OsString::from("f.txt"))],
    );
    let (mut backend, _) = StubFileBackend::new(4);
    let expected_fd = FileDescriptor::NativeHandle(FileHandle::new(55));
    backend.set_open_result(OpenResult {
        fd: expected_fd.clone(),
        can_cache: false,
    });
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));
    let flags = OpenFlags::new(libc::O_RDWR);

    let outcome = core.open(&OpContext::new(user), file_ino, flags).unwrap();

    assert_eq!(outcome.fd, expected_fd);
    assert!(!outcome.can_cache);
    assert_ne!(outcome.fh, FileHandle::new(0));
    assert_eq!(file_open_count(&inode_store, file_ino), 1);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Open {
            ino: file_ino,
            flags,
            fh: outcome.fh,
            path: Some(PathBuf::from("/f.txt")),
        }]
    );
}

#[test]
fn open_native_handle_zero_releases_and_returns_invalid_argument() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let file_ino = InodeId::new(11);
    let (mut backend, _) = StubFileBackend::new(4);
    let zero_fd = FileDescriptor::NativeHandle(FileHandle::new(0));
    backend.set_open_result(OpenResult {
        fd: zero_fd.clone(),
        can_cache: true,
    });
    let released = backend.released_tracker();
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    let err = core
        .open(&OpContext::new(user), file_ino, OpenFlags::new(0))
        .unwrap_err();

    assert_eq!(err.errno(), libc::EINVAL);
    assert_eq!(*released.lock().unwrap(), vec![zero_fd]);
    assert_eq!(file_open_count(&inode_store, file_ino), 0);
    assert!(events.lock().unwrap().is_empty());
}

#[test]
fn open_directory_returns_is_dir() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    store_dir(&inode_store, &user, InodeId::ROOT, vec![], vec![]);

    let err = core
        .open(&OpContext::new(user), InodeId::ROOT, OpenFlags::new(0))
        .unwrap_err();

    assert_eq!(err.errno(), libc::EISDIR);
}

#[test]
fn read_open_file_returns_bytes_and_forwards_physical_fd() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let file_ino = InodeId::new(11);
    let mut backend = StubFileBackend::with_data(b"abcdef".to_vec());
    let recorded_fh = backend.recorded_fh_tracker();
    let physical_fd = FileDescriptor::NativeHandle(FileHandle::new(77));
    backend.set_open_result(OpenResult {
        fd: physical_fd.clone(),
        can_cache: true,
    });
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));
    let logical_fh = core
        .open(
            &OpContext::new(user),
            file_ino,
            OpenFlags::new(libc::O_RDONLY),
        )
        .unwrap()
        .fh;

    let bytes = core
        .read(&OpContext::new(user), file_ino, logical_fh, 2, 3)
        .unwrap();

    assert_eq!(bytes, b"cde");
    assert_eq!(*recorded_fh.lock().unwrap(), vec![Some(physical_fd)]);
}

#[test]
fn read_unknown_fh_returns_invalid_argument() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let file_ino = InodeId::new(11);
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"abc".to_vec())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    let err = core
        .read(&OpContext::new(user), file_ino, FileHandle::new(999), 0, 3)
        .unwrap_err();

    assert_eq!(err.errno(), libc::EINVAL);
}

#[test]
fn write_open_file_writes_bytes_and_forwards_physical_fd() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let file_ino = InodeId::new(11);
    let mut backend = StubFileBackend::with_data(b"a000".to_vec());
    let data = backend.data_tracker();
    let recorded_fh = backend.recorded_fh_tracker();
    let physical_fd = FileDescriptor::NativeHandle(FileHandle::new(78));
    backend.set_open_result(OpenResult {
        fd: physical_fd.clone(),
        can_cache: true,
    });
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));
    let logical_fh = core
        .open(
            &OpContext::new(user),
            file_ino,
            OpenFlags::new(libc::O_RDWR),
        )
        .unwrap()
        .fh;

    let written = core
        .write(&OpContext::new(user), file_ino, logical_fh, 1, b"XYZ")
        .unwrap();

    assert_eq!(written, 3);
    assert_eq!(*data.lock().unwrap(), b"aXYZ");
    assert_eq!(*recorded_fh.lock().unwrap(), vec![Some(physical_fd)]);
}

#[test]
fn write_offset_overflow_returns_invalid_argument() {
    let (_rt, _inode_store, core) = make_test_core();
    let op = OpContext::new(UserContext::new(1000, 1000));

    let err = core
        .write(&op, InodeId::new(11), FileHandle::new(1), u64::MAX, b"x")
        .unwrap_err();

    assert_eq!(err.errno(), libc::EINVAL);
}

#[test]
fn release_open_file_removes_mapping_releases_backend_and_notifies_with_path() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let file_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(file_ino, 1, FileType::RegularFile, OsString::from("f.txt"))],
    );
    let (mut backend, _) = StubFileBackend::new(0);
    let released = backend.released_tracker();
    let physical_fd = FileDescriptor::NativeHandle(FileHandle::new(79));
    backend.set_open_result(OpenResult {
        fd: physical_fd.clone(),
        can_cache: true,
    });
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));
    let logical_fh = core
        .open(
            &OpContext::new(user),
            file_ino,
            OpenFlags::new(libc::O_RDWR),
        )
        .unwrap()
        .fh;
    events.lock().unwrap().clear();

    core.release(&OpContext::new(user), file_ino, logical_fh)
        .unwrap();

    assert_eq!(
        core.release(&OpContext::new(user), file_ino, logical_fh)
            .unwrap_err()
            .errno(),
        libc::EINVAL
    );
    assert_eq!(*released.lock().unwrap(), vec![physical_fd]);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Release {
            ino: file_ino,
            fh: logical_fh,
            path: Some(PathBuf::from("/f.txt")),
            open_count: 0,
        }]
    );
}

#[test]
fn release_unknown_fh_returns_invalid_argument() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let file_ino = InodeId::new(11);
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"abc".to_vec())),
            open_count: 1,
        },
        FileType::RegularFile,
    ));

    let err = core
        .release(&OpContext::new(user), file_ino, FileHandle::new(999))
        .unwrap_err();

    assert_eq!(err.errno(), libc::EINVAL);
}

#[test]
fn fallocate_open_file_forwards_physical_fd_and_args() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let file_ino = InodeId::new(11);
    let (mut backend, _) = StubFileBackend::new(0);
    let fallocates = backend.fallocates_tracker();
    let physical_fd = FileDescriptor::NativeHandle(FileHandle::new(88));
    backend.set_open_result(OpenResult {
        fd: physical_fd.clone(),
        can_cache: true,
    });
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));
    let logical_fh = core
        .open(
            &OpContext::new(user),
            file_ino,
            OpenFlags::new(libc::O_RDWR),
        )
        .unwrap()
        .fh;

    core.fallocate(&OpContext::new(user), file_ino, logical_fh, 10, 64, 1)
        .unwrap();

    assert_eq!(
        *fallocates.lock().unwrap(),
        vec![RecordedFallocateCall {
            fh: physical_fd,
            offset: 10,
            length: 64,
            mode: 1,
        }]
    );
}

#[test]
fn fallocate_unknown_fh_returns_invalid_argument() {
    let (_rt, _inode_store, core) = make_test_core();
    let op = OpContext::new(UserContext::new(1000, 1000));

    let err = core
        .fallocate(&op, InodeId::new(11), FileHandle::new(999), 0, 16, 0)
        .unwrap_err();

    assert_eq!(err.errno(), libc::EINVAL);
}

#[test]
fn symlink_creates_entry_and_notifies_with_target() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let parent_ino = InodeId::new(10);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(parent_ino, 1, FileType::Directory, OsString::from("parent"))],
    );
    store_dir(&inode_store, &user, parent_ino, vec![InodeId::ROOT], vec![]);

    let entry = core
        .symlink(
            &OpContext::new(user),
            parent_ino,
            OsStr::new("lnk"),
            OsStr::new("../target"),
        )
        .unwrap();

    assert!(entry.can_cache_attr);
    assert!(entry.can_cache_name);
    assert_eq!(entry.attr.kind, FileType::Symlink);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Created {
            parent_ino,
            parent_path: Some(PathBuf::from("/parent")),
            parent_mtime: UNIX_EPOCH,
            name: OsString::from("lnk"),
            child_ino: entry.attr.ino,
            child_kind: FileType::Symlink,
            symlink_target: Some(OsString::from("../target")),
        }]
    );
}

#[test]
fn symlink_existing_name_returns_eexist() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let existing_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(
            existing_ino,
            1,
            FileType::RegularFile,
            OsString::from("lnk"),
        )],
    );

    let err = core
        .symlink(
            &OpContext::new(user),
            InodeId::ROOT,
            OsStr::new("lnk"),
            OsStr::new("../target"),
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::EEXIST);
}

#[test]
fn rmdir_empty_directory_removes_and_notifies() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let parent_ino = InodeId::new(10);
    let sub_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(parent_ino, 1, FileType::Directory, OsString::from("parent"))],
    );
    store_dir(
        &inode_store,
        &user,
        parent_ino,
        vec![InodeId::ROOT],
        vec![(sub_ino, 1, FileType::Directory, OsString::from("sub"))],
    );
    store_dir(&inode_store, &user, sub_ino, vec![parent_ino], vec![]);

    core.rmdir(&OpContext::new(user), parent_ino, OsStr::new("sub"))
        .unwrap();

    assert_eq!(
        dir_child(&core, &inode_store, user, parent_ino, OsStr::new("sub")),
        None
    );
    assert!(inode_parents(&inode_store, sub_ino).is_empty());
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Removed {
            parent_ino,
            parent_path: Some(PathBuf::from("/parent")),
            name: OsString::from("sub"),
            child_ino: sub_ino,
            child_kind: FileType::Directory,
            last_link: true,
        }]
    );
}

#[test]
fn rmdir_nonempty_directory_returns_enotempty() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let sub_ino = InodeId::new(11);
    let child_ino = InodeId::new(12);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(sub_ino, 1, FileType::Directory, OsString::from("sub"))],
    );
    store_dir(
        &inode_store,
        &user,
        sub_ino,
        vec![InodeId::ROOT],
        vec![(child_ino, 1, FileType::RegularFile, OsString::from("f"))],
    );

    let err = core
        .rmdir(&OpContext::new(user), InodeId::ROOT, OsStr::new("sub"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTEMPTY);
    assert!(events.lock().unwrap().is_empty());
}

#[test]
fn rmdir_on_file_returns_enotdir() {
    let user = UserContext::new(1000, 1000);
    let op = OpContext::new(user);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    store_dir(&inode_store, &user, InodeId::ROOT, vec![], vec![]);
    let created = core
        .mknod(&op, InodeId::ROOT, OsStr::new("file"), 0o644)
        .unwrap();
    events.lock().unwrap().clear();

    let err = core
        .rmdir(&op, InodeId::ROOT, OsStr::new("file"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
    assert!(events.lock().unwrap().is_empty());
    assert!(matches!(
        core.lookup(&op, InodeId::ROOT, OsStr::new("file")).unwrap(),
        LookupResult::Found(entry) if entry.attr.ino == created.attr.ino
    ));
}

#[test]
fn rename_same_directory_moves_entry_and_notifies() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let parent_ino = InodeId::new(10);
    let file_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(parent_ino, 1, FileType::Directory, OsString::from("dir"))],
    );
    store_dir(
        &inode_store,
        &user,
        parent_ino,
        vec![InodeId::ROOT],
        vec![(file_ino, 1, FileType::RegularFile, OsString::from("old"))],
    );
    store_file(&inode_store, &user, file_ino, vec![parent_ino]);

    core.rename(
        &OpContext::new(user),
        parent_ino,
        OsStr::new("old"),
        parent_ino,
        OsStr::new("new"),
        RenameFlags::empty(),
    )
    .unwrap();

    assert_eq!(
        dir_child(&core, &inode_store, user, parent_ino, OsStr::new("old")),
        None
    );
    assert_eq!(
        dir_child(&core, &inode_store, user, parent_ino, OsStr::new("new")),
        Some(file_ino)
    );
    assert_eq!(inode_parents(&inode_store, file_ino), vec![parent_ino]);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Renamed {
            from_ino: parent_ino,
            from_path: Some(PathBuf::from("/dir")),
            from_name: OsString::from("old"),
            to_ino: parent_ino,
            to_path: Some(PathBuf::from("/dir")),
            to_name: OsString::from("new"),
            moved_ino: file_ino,
            destination: RenameDestination::Vacant,
        }]
    );
}

#[test]
fn rename_cross_directory_updates_parents_and_notifies() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let src_dir = InodeId::new(10);
    let dst_dir = InodeId::new(11);
    let sub_dir = InodeId::new(12);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![
            (src_dir, 1, FileType::Directory, OsString::from("src")),
            (dst_dir, 2, FileType::Directory, OsString::from("dst")),
        ],
    );
    store_dir(
        &inode_store,
        &user,
        src_dir,
        vec![InodeId::ROOT],
        vec![(sub_dir, 1, FileType::Directory, OsString::from("sub"))],
    );
    store_dir(&inode_store, &user, dst_dir, vec![InodeId::ROOT], vec![]);
    store_dir(&inode_store, &user, sub_dir, vec![src_dir], vec![]);

    core.rename(
        &OpContext::new(user),
        src_dir,
        OsStr::new("sub"),
        dst_dir,
        OsStr::new("moved"),
        RenameFlags::empty(),
    )
    .unwrap();

    assert_eq!(
        dir_child(&core, &inode_store, user, src_dir, OsStr::new("sub")),
        None
    );
    assert_eq!(
        dir_child(&core, &inode_store, user, dst_dir, OsStr::new("moved")),
        Some(sub_dir)
    );
    assert_eq!(inode_parents(&inode_store, sub_dir), vec![dst_dir]);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Renamed {
            from_ino: src_dir,
            from_path: Some(PathBuf::from("/src")),
            from_name: OsString::from("sub"),
            to_ino: dst_dir,
            to_path: Some(PathBuf::from("/dst")),
            to_name: OsString::from("moved"),
            moved_ino: sub_dir,
            destination: RenameDestination::Vacant,
        }]
    );
}

#[test]
fn rename_overwrite_replaces_target_and_notifies() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let src_ino = InodeId::new(11);
    let tgt_ino = InodeId::new(12);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![
            (src_ino, 1, FileType::RegularFile, OsString::from("src")),
            (tgt_ino, 2, FileType::RegularFile, OsString::from("tgt")),
        ],
    );
    store_file(&inode_store, &user, src_ino, vec![InodeId::ROOT]);
    store_file(&inode_store, &user, tgt_ino, vec![InodeId::ROOT]);

    core.rename(
        &OpContext::new(user),
        InodeId::ROOT,
        OsStr::new("src"),
        InodeId::ROOT,
        OsStr::new("tgt"),
        RenameFlags::empty(),
    )
    .unwrap();

    assert_eq!(
        dir_child(&core, &inode_store, user, InodeId::ROOT, OsStr::new("src")),
        None
    );
    assert_eq!(
        dir_child(&core, &inode_store, user, InodeId::ROOT, OsStr::new("tgt")),
        Some(src_ino)
    );
    assert!(inode_parents(&inode_store, tgt_ino).is_empty());
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Renamed {
            from_ino: InodeId::ROOT,
            from_path: None,
            from_name: OsString::from("src"),
            to_ino: InodeId::ROOT,
            to_path: None,
            to_name: OsString::from("tgt"),
            moved_ino: src_ino,
            destination: RenameDestination::Overwritten {
                ino: tgt_ino,
                was_last_link: true,
            },
        }]
    );
}

#[test]
fn rename_exchange_swaps_entries_and_notifies() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let src_dir = InodeId::new(10);
    let dst_dir = InodeId::new(11);
    let file_a = InodeId::new(12);
    let file_b = InodeId::new(13);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![
            (src_dir, 1, FileType::Directory, OsString::from("src")),
            (dst_dir, 2, FileType::Directory, OsString::from("dst")),
        ],
    );
    store_dir(
        &inode_store,
        &user,
        src_dir,
        vec![InodeId::ROOT],
        vec![(file_a, 1, FileType::RegularFile, OsString::from("a"))],
    );
    store_dir(
        &inode_store,
        &user,
        dst_dir,
        vec![InodeId::ROOT],
        vec![(file_b, 1, FileType::RegularFile, OsString::from("b"))],
    );
    store_file(&inode_store, &user, file_a, vec![src_dir]);
    store_file(&inode_store, &user, file_b, vec![dst_dir]);

    core.rename(
        &OpContext::new(user),
        src_dir,
        OsStr::new("a"),
        dst_dir,
        OsStr::new("b"),
        RenameFlags::EXCHANGE,
    )
    .unwrap();

    assert_eq!(
        dir_child(&core, &inode_store, user, src_dir, OsStr::new("a")),
        Some(file_b)
    );
    assert_eq!(
        dir_child(&core, &inode_store, user, dst_dir, OsStr::new("b")),
        Some(file_a)
    );
    assert_eq!(inode_parents(&inode_store, file_a), vec![dst_dir]);
    assert_eq!(inode_parents(&inode_store, file_b), vec![src_dir]);
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Renamed {
            from_ino: src_dir,
            from_path: None,
            from_name: OsString::from("a"),
            to_ino: dst_dir,
            to_path: None,
            to_name: OsString::from("b"),
            moved_ino: file_a,
            destination: RenameDestination::Exchanged { ino: file_b },
        }]
    );
}

#[test]
fn rename_noop_notifies_with_noop() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let file_ino = InodeId::new(11);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(file_ino, 1, FileType::RegularFile, OsString::from("f"))],
    );
    store_file(&inode_store, &user, file_ino, vec![InodeId::ROOT]);

    core.rename(
        &OpContext::new(user),
        InodeId::ROOT,
        OsStr::new("f"),
        InodeId::ROOT,
        OsStr::new("f"),
        RenameFlags::empty(),
    )
    .unwrap();

    assert_eq!(
        dir_child(&core, &inode_store, user, InodeId::ROOT, OsStr::new("f")),
        Some(file_ino)
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Renamed {
            from_ino: InodeId::ROOT,
            from_path: None,
            from_name: OsString::from("f"),
            to_ino: InodeId::ROOT,
            to_path: None,
            to_name: OsString::from("f"),
            moved_ino: file_ino,
            destination: RenameDestination::NoOp,
        }]
    );
}

#[test]
fn rename_noreplace_existing_target_returns_eexist() {
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let src_ino = InodeId::new(11);
    let tgt_ino = InodeId::new(12);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![
            (src_ino, 1, FileType::RegularFile, OsString::from("src")),
            (tgt_ino, 2, FileType::RegularFile, OsString::from("tgt")),
        ],
    );
    store_file(&inode_store, &user, src_ino, vec![InodeId::ROOT]);
    store_file(&inode_store, &user, tgt_ino, vec![InodeId::ROOT]);

    let err = core
        .rename(
            &OpContext::new(user),
            InodeId::ROOT,
            OsStr::new("src"),
            InodeId::ROOT,
            OsStr::new("tgt"),
            RenameFlags::NOREPLACE,
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::EEXIST);
}

#[test]
fn rename_cross_partition_returns_exdev() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = Arc::new(InodeStore::new(SplitPartitionAllocator));
    let core = VfsCore::new(
        rt.handle().clone(),
        Arc::new(FixedClock(UNIX_EPOCH)),
        inode_store,
        Arc::new(Extensions::empty()),
        Arc::new(FsObservers::empty()),
    );
    let op = OpContext::new(UserContext::new(1000, 1000));

    let err = core
        .rename(
            &op,
            InodeId::new(10),
            OsStr::new("a"),
            InodeId::new(11),
            OsStr::new("b"),
            RenameFlags::empty(),
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::EXDEV);
}

#[test]
fn link_file_adds_entry_updates_parents_and_notifies() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(true);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let src_dir = InodeId::new(10);
    let dst_dir = InodeId::new(11);
    let file_ino = InodeId::new(12);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![
            (src_dir, 1, FileType::Directory, OsString::from("src")),
            (dst_dir, 2, FileType::Directory, OsString::from("dst")),
        ],
    );
    store_dir(
        &inode_store,
        &user,
        src_dir,
        vec![InodeId::ROOT],
        vec![(file_ino, 1, FileType::RegularFile, OsString::from("orig"))],
    );
    store_dir(&inode_store, &user, dst_dir, vec![InodeId::ROOT], vec![]);
    store_file(&inode_store, &user, file_ino, vec![src_dir]);

    let entry = core
        .link(&OpContext::new(user), file_ino, dst_dir, OsStr::new("hard"))
        .unwrap();

    assert!(entry.can_cache_attr);
    assert!(entry.can_cache_name);
    assert_eq!(entry.attr.ino, file_ino);
    assert_eq!(entry.attr.nlink, 2);
    assert_eq!(
        dir_child(&core, &inode_store, user, dst_dir, OsStr::new("hard")),
        Some(file_ino)
    );
    assert_eq!(
        inode_parents(&inode_store, file_ino),
        vec![src_dir, dst_dir]
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Linked {
            parent_ino: dst_dir,
            parent_path: Some(PathBuf::from("/dst")),
            name: OsString::from("hard"),
            inode: file_ino,
        }]
    );
}

#[test]
fn link_directory_returns_eperm() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, inode_store, core) = make_test_core_with_observers(observers);
    let sub_dir = InodeId::new(10);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(sub_dir, 1, FileType::Directory, OsString::from("sub"))],
    );
    store_dir(&inode_store, &user, sub_dir, vec![InodeId::ROOT], vec![]);

    let err = core
        .link(
            &OpContext::new(user),
            sub_dir,
            InodeId::ROOT,
            OsStr::new("sub_link"),
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::EPERM);
    assert!(events.lock().unwrap().is_empty());
}

#[test]
fn link_cross_partition_returns_exdev() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = Arc::new(InodeStore::new(SplitPartitionAllocator));
    let core = VfsCore::new(
        rt.handle().clone(),
        Arc::new(FixedClock(UNIX_EPOCH)),
        inode_store,
        Arc::new(Extensions::empty()),
        Arc::new(FsObservers::empty()),
    );
    let op = OpContext::new(UserContext::new(1000, 1000));

    let err = core
        .link(&op, InodeId::new(10), InodeId::new(11), OsStr::new("hard"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::EXDEV);
}

#[test]
fn fsync_notifies_observers() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, _inode_store, core) = make_test_core_with_observers(observers);
    let file_ino = InodeId::new(11);

    core.fsync(&OpContext::new(user), file_ino, true).unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Fsync {
            inode: file_ino,
            datasync: true,
        }]
    );
}

#[test]
fn fsync_observer_error_propagates() {
    let user = UserContext::new(1000, 1000);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(
        FailingObserver::with_errno(libc::EIO),
    )]));
    let (_rt, _inode_store, core) = make_test_core_with_observers(observers);

    let err = core
        .fsync(&OpContext::new(user), InodeId::new(11), false)
        .unwrap_err();

    assert_eq!(err.errno(), libc::EIO);
}

#[test]
fn fsyncdir_notifies_observers() {
    let user = UserContext::new(1000, 1000);
    let (observer, events) = RecordingObserver::new(false);
    let observers = Arc::new(FsObservers::new(vec![Arc::new(observer)]));
    let (_rt, _inode_store, core) = make_test_core_with_observers(observers);
    let dir_ino = InodeId::new(10);

    core.fsyncdir(&OpContext::new(user), dir_ino, false)
        .unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::Fsync {
            inode: dir_ino,
            datasync: false,
        }]
    );
}

#[test]
fn vfs_core_propagates_origin_to_directory_backend() {
    // Arrange
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let origin_a = OpOrigin::next();
    let origin_b = OpOrigin::next();
    let op_a = OpContext::with_origin(user, origin_a);
    let op_b = OpContext::with_origin(user, origin_b);
    let file_ino = InodeId::new(10);
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StubFileBackend::with_data(Vec::new())),
            open_count: 0,
        },
        FileType::RegularFile,
    ));
    let root_backend = StubDirectoryBackend::with_entries(vec![(
        file_ino,
        1,
        FileType::RegularFile,
        OsString::from("seeded.txt"),
    )]);
    let origins = root_backend.origins_tracker();
    inode_store.store_inode(Inode::new(
        &user,
        InodeId::ROOT,
        vec![],
        InodeKind::Directory {
            backend: Box::new(root_backend),
        },
        FileType::Directory,
    ));

    // Act
    let _ = core
        .lookup(&op_a, InodeId::ROOT, OsStr::new("seeded.txt"))
        .unwrap();
    let _ = core.get_full_paths(&op_a, file_ino).unwrap();
    let _ = core
        .mknod(&op_a, InodeId::ROOT, OsStr::new("created.txt"), 0o644)
        .unwrap();
    let opendir = core
        .opendir(&op_a, InodeId::ROOT, OpenFlags::new(0))
        .unwrap();
    core.readdir(
        &op_a,
        InodeId::ROOT,
        opendir.directory_handle,
        0,
        &mut |_, _, _, _| false,
    )
    .unwrap();
    core.releasedir(&op_a, InodeId::ROOT, opendir.directory_handle)
        .unwrap();
    core.rename(
        &op_b,
        InodeId::ROOT,
        OsStr::new("seeded.txt"),
        InodeId::ROOT,
        OsStr::new("renamed.txt"),
        RenameFlags::empty(),
    )
    .unwrap();
    let _ = core
        .link(&op_b, file_ino, InodeId::ROOT, OsStr::new("linked.txt"))
        .unwrap();
    core.unlink(&op_b, InodeId::ROOT, OsStr::new("linked.txt"))
        .unwrap();

    // Assert
    let recorded = origins.lock().unwrap();
    let a_ops: Vec<&str> = recorded
        .iter()
        .filter(|(_, o)| *o == origin_a)
        .map(|(name, _)| *name)
        .collect();
    let b_ops: Vec<&str> = recorded
        .iter()
        .filter(|(_, o)| *o == origin_b)
        .map(|(name, _)| *name)
        .collect();
    assert_eq!(a_ops.len() + b_ops.len(), recorded.len());
    assert!(a_ops.contains(&"lookup"));
    assert!(a_ops.contains(&"find_name_by_inode"));
    assert!(a_ops.contains(&"mknod"));
    assert!(a_ops.contains(&"opendir"));
    assert!(a_ops.contains(&"readdir"));
    assert!(a_ops.contains(&"releasedir"));
    assert!(b_ops.contains(&"remove_child"));
    assert!(b_ops.contains(&"add_child"));
    assert!(b_ops.contains(&"setattr"));
}

#[test]
fn vfs_core_propagates_origin_to_file_backend() {
    // Arrange
    let (_rt, inode_store, core) = make_test_core();
    let user = UserContext::new(1000, 1000);
    let origin = OpOrigin::next();
    let op = OpContext::with_origin(user, origin);
    let file_ino = InodeId::new(10);
    let file_backend = StubFileBackend::with_data(b"hello".to_vec());
    let origins = file_backend.origins_tracker();
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(file_backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    // Act
    let _ = core.getattr(&op, file_ino).unwrap();
    let open = core.open(&op, file_ino, OpenFlags::new(0)).unwrap();
    let _ = core.write(&op, file_ino, open.fh, 0, b"world").unwrap();
    let _ = core.read(&op, file_ino, open.fh, 0, 5).unwrap();
    core.fallocate(&op, file_ino, open.fh, 0, 16, 0).unwrap();
    let _ = core
        .setattr(
            &op,
            file_ino,
            Some(0o600),
            None,
            None,
            None,
            None,
            None,
            None,
            Some(open.fh),
        )
        .unwrap();
    core.release(&op, file_ino, open.fh).unwrap();

    // Assert
    let recorded = origins.lock().unwrap();
    assert_eq!(
        *recorded,
        vec![
            ("getattr", origin),
            ("open", origin),
            ("write", origin),
            ("read", origin),
            ("fallocate", origin),
            ("setattr", origin),
            ("release", origin),
        ]
    );
}

#[test]
fn getxattr_returns_enoent_for_missing_inode() {
    let (_rt, _inode_store, core) = make_test_core();
    let op = OpContext::new(UserContext::new(0, 0));

    let err = core
        .getxattr(&op, InodeId::new(999), OsStr::new("user.test"))
        .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::NotFound);
    assert_eq!(err.errno(), libc::ENOENT);
}

#[test]
fn getxattr_dispatches_to_backends_propagates_origin_and_skips_observers() {
    let (observer, events) = RecordingObserver::new(true);
    let (_rt, inode_store, core) =
        make_test_core_with_observers(Arc::new(FsObservers::new(vec![Arc::new(observer)])));
    let user = UserContext::new(1000, 1000);
    let origin = OpOrigin::next();
    let op = OpContext::with_origin(user, origin);

    let file_ino = InodeId::new(10);
    let file_backend = StubFileBackend::with_data(Vec::new())
        .with_xattr("user.file", b"file-val".to_vec())
        .with_xattr_error("user.err", VfsError::from_errno(libc::EIO));
    let file_origins = file_backend.origins_tracker();
    inode_store.store_inode(Inode::new(
        &user,
        file_ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(file_backend),
            open_count: 0,
        },
        FileType::RegularFile,
    ));

    let dir_ino = InodeId::new(11);
    let dir_backend =
        StubDirectoryBackend::with_entries(vec![]).with_xattr("user.dir", b"dir-val".to_vec());
    let dir_origins = dir_backend.origins_tracker();
    inode_store.store_inode(Inode::new(
        &user,
        dir_ino,
        vec![InodeId::ROOT],
        InodeKind::Directory {
            backend: Box::new(dir_backend),
        },
        FileType::Directory,
    ));

    let symlink_ino = InodeId::new(12);
    inode_store.store_inode(Inode::new(
        &user,
        symlink_ino,
        vec![InodeId::ROOT],
        InodeKind::Symlink {
            backend: Box::new(
                StubSymlinkBackend::new("target").with_xattr("user.link", b"link-val".to_vec()),
            ),
        },
        FileType::Symlink,
    ));

    assert_eq!(
        core.getxattr(&op, file_ino, OsStr::new("user.file"))
            .unwrap(),
        b"file-val"
    );
    assert_eq!(
        core.getxattr(&op, file_ino, OsStr::new("user.err"))
            .unwrap_err()
            .errno(),
        libc::EIO
    );
    assert_eq!(
        core.getxattr(&op, file_ino, OsStr::new("user.absent"))
            .unwrap_err()
            .errno(),
        libc::ENODATA
    );
    assert_eq!(
        core.getxattr(&op, dir_ino, OsStr::new("user.dir")).unwrap(),
        b"dir-val"
    );
    assert_eq!(
        core.getxattr(&op, symlink_ino, OsStr::new("user.link"))
            .unwrap(),
        b"link-val"
    );
    assert_eq!(
        *file_origins.lock().unwrap(),
        vec![
            ("getxattr", origin),
            ("getxattr", origin),
            ("getxattr", origin),
        ]
    );
    assert_eq!(*dir_origins.lock().unwrap(), vec![("getxattr", origin)]);
    assert!(events.lock().unwrap().is_empty());
}

#[test]
fn vfs_core_forwards_origin_on_read_ops_and_needs_paths() {
    let observer = OriginRecordingObserver::new();
    let pending_origins = observer.pending_ops_tracker();
    let event_origins = observer.event_origins_tracker();
    let (_rt, inode_store, core) =
        make_test_core_with_observers(Arc::new(FsObservers::new(vec![Arc::new(observer)])));
    let user = UserContext::new(1000, 1000);
    let origin_a = OpOrigin::next();
    let origin_b = OpOrigin::next();
    let op_a = OpContext::with_origin(user, origin_a);
    let op_b = OpContext::with_origin(user, origin_b);

    let file_ino = InodeId::new(10);
    let link_ino = InodeId::new(11);
    store_file(&inode_store, &user, file_ino, vec![InodeId::ROOT]);
    inode_store.store_inode(Inode::new(
        &user,
        link_ino,
        vec![InodeId::ROOT],
        InodeKind::Symlink {
            backend: Box::new(StubSymlinkBackend::new("/target")),
        },
        FileType::Symlink,
    ));
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![
            (file_ino, 1, FileType::RegularFile, OsString::from("f.txt")),
            (link_ino, 2, FileType::Symlink, OsString::from("sym")),
        ],
    );

    let _ = core
        .lookup(&op_a, InodeId::ROOT, OsStr::new("f.txt"))
        .unwrap();
    let _ = core
        .lookup(&op_b, InodeId::ROOT, OsStr::new("missing"))
        .unwrap();
    let _ = core.getattr(&op_a, file_ino).unwrap();
    let _ = core
        .opendir(&op_b, InodeId::ROOT, OpenFlags::new(0))
        .unwrap();
    let _ = core.readlink(&op_a, link_ino).unwrap();

    assert_eq!(
        *pending_origins.lock().unwrap(),
        vec![
            (OpKind::Lookup, origin_a),
            (OpKind::Lookup, origin_b),
            (OpKind::Getattr, origin_a),
            (OpKind::Opendir, origin_b),
            (OpKind::Readlink, origin_a),
        ]
    );
    assert_eq!(
        *event_origins.lock().unwrap(),
        vec![origin_a, origin_b, origin_a, origin_b, origin_a]
    );
}

#[test]
fn vfs_core_forwards_origin_on_mutation_ops_and_needs_paths() {
    let observer = OriginRecordingObserver::new();
    let pending_origins = observer.pending_ops_tracker();
    let event_origins = observer.event_origins_tracker();
    let (_rt, inode_store, core) =
        make_test_core_with_observers(Arc::new(FsObservers::new(vec![Arc::new(observer)])));
    let user = UserContext::new(1000, 1000);
    let origin_a = OpOrigin::next();
    let origin_b = OpOrigin::next();
    let op_a = OpContext::with_origin(user, origin_a);
    let op_b = OpContext::with_origin(user, origin_b);

    store_dir(&inode_store, &user, InodeId::ROOT, vec![], vec![]);

    let file_ino = core
        .mknod(&op_a, InodeId::ROOT, OsStr::new("a.txt"), 0o644)
        .unwrap()
        .attr
        .ino;
    let _ = core
        .mkdir(&op_b, InodeId::ROOT, OsStr::new("dir"), 0o755)
        .unwrap();
    let _ = core
        .symlink(&op_a, InodeId::ROOT, OsStr::new("sym"), OsStr::new("a.txt"))
        .unwrap();
    let _ = core
        .setattr(
            &op_b,
            file_ino,
            Some(0o600),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let _ = core
        .link(&op_a, file_ino, InodeId::ROOT, OsStr::new("hard.txt"))
        .unwrap();
    core.rename(
        &op_b,
        InodeId::ROOT,
        OsStr::new("hard.txt"),
        InodeId::ROOT,
        OsStr::new("moved.txt"),
        RenameFlags::empty(),
    )
    .unwrap();
    core.unlink(&op_a, InodeId::ROOT, OsStr::new("moved.txt"))
        .unwrap();
    core.rmdir(&op_b, InodeId::ROOT, OsStr::new("dir")).unwrap();

    assert_eq!(
        *pending_origins.lock().unwrap(),
        vec![
            (OpKind::Mknod, origin_a),
            (OpKind::Mkdir, origin_b),
            (OpKind::Symlink, origin_a),
            (OpKind::Setattr, origin_b),
            (OpKind::Link, origin_a),
            (OpKind::Rename, origin_b),
            (OpKind::Unlink, origin_a),
            (OpKind::Rmdir, origin_b),
        ]
    );
    assert_eq!(
        *event_origins.lock().unwrap(),
        vec![
            origin_a, origin_b, origin_a, origin_b, origin_a, origin_b, origin_a, origin_b,
        ]
    );
}

#[test]
fn vfs_core_forwards_origin_on_handle_and_fsync_ops() {
    let observer = OriginRecordingObserver::new();
    let pending_origins = observer.pending_ops_tracker();
    let event_origins = observer.event_origins_tracker();
    let (_rt, inode_store, core) =
        make_test_core_with_observers(Arc::new(FsObservers::new(vec![Arc::new(observer)])));
    let user = UserContext::new(1000, 1000);
    let origin_a = OpOrigin::next();
    let origin_b = OpOrigin::next();
    let op_a = OpContext::with_origin(user, origin_a);
    let op_b = OpContext::with_origin(user, origin_b);

    let file_ino = InodeId::new(10);
    store_file(&inode_store, &user, file_ino, vec![InodeId::ROOT]);
    store_dir(
        &inode_store,
        &user,
        InodeId::ROOT,
        vec![],
        vec![(file_ino, 1, FileType::RegularFile, OsString::from("f.txt"))],
    );

    let open = core.open(&op_a, file_ino, OpenFlags::new(0)).unwrap();
    core.fsync(&op_b, file_ino, false).unwrap();
    core.fsyncdir(&op_a, InodeId::ROOT, true).unwrap();
    core.release(&op_b, file_ino, open.fh).unwrap();

    assert_eq!(
        *pending_origins.lock().unwrap(),
        vec![(OpKind::Open, origin_a), (OpKind::Release, origin_b)]
    );
    assert_eq!(
        *event_origins.lock().unwrap(),
        vec![origin_a, origin_b, origin_a, origin_b]
    );
}
