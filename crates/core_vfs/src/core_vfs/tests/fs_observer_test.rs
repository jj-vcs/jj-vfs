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
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::FileBackend;
use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::backends::OpendirResult;
use crate::core_vfs::backends::ReaddirCallback;
use crate::core_vfs::backends::SymlinkBackend;
use crate::core_vfs::clock::RealClock;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::fs_observer::BackendMut;
use crate::core_vfs::fs_observer::FsEvent;
use crate::core_vfs::fs_observer::FsEventKind;
use crate::core_vfs::fs_observer::FsObserver;
use crate::core_vfs::fs_observer::FsObservers;
use crate::core_vfs::fs_observer::GraphChange;
use crate::core_vfs::fs_observer::InodeSnapshot;
use crate::core_vfs::fs_observer::InodeTimes;
use crate::core_vfs::fs_observer::LockedInode;
use crate::core_vfs::fs_observer::OpKind;
use crate::core_vfs::fs_observer::PendingOp;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::op_context::OpOrigin;
use crate::core_vfs::tests::support::vfs_stubs::ObservedBackendKind;
use crate::core_vfs::tests::support::vfs_stubs::ObservedEvent;
use crate::core_vfs::tests::support::vfs_stubs::ObservedGraphChange;
use crate::core_vfs::tests::support::vfs_stubs::OriginRecordingObserver;
use crate::core_vfs::tests::support::vfs_stubs::RecordingObserver as StubRecordingObserver;
use crate::core_vfs::tests::support::vfs_stubs::StubDirectoryBackend as SupportStubDirectoryBackend;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::user_context::UserContext;

struct StubFileBackend;

impl FileBackend for StubFileBackend {
    fn read(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _offset: i64,
        _buffer: &mut [u8],
    ) -> VfsResult<usize> {
        unimplemented!()
    }

    fn write(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _offset: i64,
        _data: &[u8],
    ) -> VfsResult<u32> {
        unimplemented!()
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        unimplemented!()
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        unimplemented!()
    }
}

struct StubDirectoryBackend;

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
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
        _parent_ino: InodeId,
        _offset: u64,
        _reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        unimplemented!()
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

struct StubSymlinkBackend {
    target: OsString,
}

impl SymlinkBackend for StubSymlinkBackend {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok(self.target.clone())
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(BackendAttr {
            size: self.target.len() as u64,
            blksize: 0,
            atime: SystemTime::UNIX_EPOCH,
            mtime: SystemTime::UNIX_EPOCH,
            ctime: SystemTime::UNIX_EPOCH,
            kind: FileType::Symlink,
            perm: 0o777,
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
        Err(VfsError::from_errno(libc::EPERM))
    }
}

struct RecordingObserver {
    id: &'static str,
    wants_paths: bool,
    error_kind: Option<VfsErrorKind>,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

impl FsObserver for RecordingObserver {
    fn needs_paths(&self, _op: &PendingOp<'_>) -> bool {
        self.wants_paths
    }

    fn on_event(&self, _event: &mut FsEvent<'_>) -> VfsResult<()> {
        self.calls.lock().unwrap().push(self.id);
        match self.error_kind {
            Some(kind) => Err(VfsError::new(kind, self.id)),
            None => Ok(()),
        }
    }
}

struct DefaultNeedsPathsObserver;

impl FsObserver for DefaultNeedsPathsObserver {
    fn on_event(&self, _event: &mut FsEvent<'_>) -> VfsResult<()> {
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ObservedCreated {
    parent_ino: InodeId,
    parent_path: Option<String>,
    name: String,
    child_ino: InodeId,
    child_kind: FileType,
    symlink_target: Option<OsString>,
}

struct InspectingCreatedObserver {
    seen: Arc<Mutex<Option<ObservedCreated>>>,
}

impl FsObserver for InspectingCreatedObserver {
    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        let FsEventKind::Created {
            parent,
            name,
            child,
            symlink_target,
        } = &event.kind
        else {
            return Ok(());
        };
        *self.seen.lock().unwrap() = Some(ObservedCreated {
            parent_ino: parent.ino,
            parent_path: parent.path.map(|p| p.to_string_lossy().into_owned()),
            name: name.to_string_lossy().into_owned(),
            child_ino: child.ino(),
            child_kind: child.kind(),
            symlink_target: symlink_target.map(OsStr::to_os_string),
        });
        Ok(())
    }
}

fn make_context<'a>(
    inode_store: &'a InodeStore,
    clock: &'a RealClock,
    extensions: &'a Extensions,
    rt: &'a tokio::runtime::Handle,
) -> FsContext<'a> {
    FsContext {
        user_context: UserContext::new(1000, 1000),
        origin: OpOrigin::ANONYMOUS,
        inode_store,
        clock,
        extensions,
        rt,
    }
}

fn make_parent_snapshot(path: Option<&Path>) -> InodeSnapshot<'_> {
    let now = SystemTime::UNIX_EPOCH;
    InodeSnapshot {
        ino: InodeId::ROOT,
        attr: FileAttr {
            ino: InodeId::ROOT,
            size: 0,
            blocks: 0,
            atime: now,
            mtime: now,
            ctime: now,
            crtime: now,
            kind: FileType::Directory,
            perm: 0o755,
            nlink: 2,
            uid: 0,
            gid: 0,
            rdev: 0,
            flags: 0,
            blksize: 4096,
        },
        path,
    }
}

fn make_file_inode(ino: InodeId, uid: u32, gid: u32) -> Inode {
    Inode::new(
        &UserContext::new(uid, gid),
        ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StubFileBackend),
            open_count: 0,
        },
        FileType::RegularFile,
    )
}

#[test]
fn empty_observers_is_empty() {
    assert!(FsObservers::empty().is_empty());
}

#[test]
fn non_empty_observers_is_not_empty() {
    let observers = FsObservers::new(vec![Arc::new(DefaultNeedsPathsObserver)]);
    assert!(!observers.is_empty());
}

#[test]
fn default_needs_paths_returns_false() {
    let caller = UserContext::new(0, 0);
    let op = PendingOp {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: OpKind::Mknod,
        fh: None,
    };
    assert!(!DefaultNeedsPathsObserver.needs_paths(&op));
}

#[test]
fn empty_observers_needs_paths_returns_false() {
    let caller = UserContext::new(0, 0);
    let op = PendingOp {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: OpKind::Mknod,
        fh: None,
    };
    assert!(!FsObservers::empty().needs_paths(&op));
}

#[test]
fn empty_observers_notify_returns_ok() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let caller = UserContext::new(0, 0);
    let parent = make_parent_snapshot(None);
    let mut inode = make_file_inode(InodeId::new(7), 0, 0);
    let mut event = FsEvent {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: FsEventKind::Created {
            parent: &parent,
            name: OsStr::new("file.txt"),
            child: LockedInode::new(&mut inode, &context, None),
            symlink_target: None,
        },
    };
    assert!(FsObservers::empty().notify(&mut event).is_ok());
}

#[test]
fn needs_paths_returns_true_when_any_observer_requests_paths() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observers = FsObservers::new(vec![
        Arc::new(RecordingObserver {
            id: "first",
            wants_paths: false,
            error_kind: None,
            calls: Arc::clone(&calls),
        }),
        Arc::new(RecordingObserver {
            id: "second",
            wants_paths: true,
            error_kind: None,
            calls,
        }),
    ]);
    let caller = UserContext::new(0, 0);
    let op = PendingOp {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: OpKind::Mknod,
        fh: None,
    };
    assert!(observers.needs_paths(&op));
}

#[test]
fn needs_paths_returns_false_when_no_observer_requests_paths() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observers = FsObservers::new(vec![
        Arc::new(RecordingObserver {
            id: "first",
            wants_paths: false,
            error_kind: None,
            calls: Arc::clone(&calls),
        }),
        Arc::new(RecordingObserver {
            id: "second",
            wants_paths: false,
            error_kind: None,
            calls,
        }),
    ]);
    let caller = UserContext::new(0, 0);
    let op = PendingOp {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: OpKind::Mknod,
        fh: None,
    };
    assert!(!observers.needs_paths(&op));
}

#[test]
fn notify_invokes_observers_in_registration_order() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observers = FsObservers::new(vec![
        Arc::new(RecordingObserver {
            id: "first",
            wants_paths: false,
            error_kind: None,
            calls: Arc::clone(&calls),
        }),
        Arc::new(RecordingObserver {
            id: "second",
            wants_paths: false,
            error_kind: None,
            calls: Arc::clone(&calls),
        }),
    ]);
    let caller = UserContext::new(0, 0);
    let parent = make_parent_snapshot(None);
    let mut inode = make_file_inode(InodeId::new(7), 0, 0);
    let mut event = FsEvent {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: FsEventKind::Created {
            parent: &parent,
            name: OsStr::new("file.txt"),
            child: LockedInode::new(&mut inode, &context, None),
            symlink_target: None,
        },
    };

    observers.notify(&mut event).unwrap();

    assert_eq!(*calls.lock().unwrap(), vec!["first", "second"]);
}

#[test]
fn notify_continues_after_error_and_returns_first_error() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observers = FsObservers::new(vec![
        Arc::new(RecordingObserver {
            id: "first_err",
            wants_paths: false,
            error_kind: Some(VfsErrorKind::Internal),
            calls: Arc::clone(&calls),
        }),
        Arc::new(RecordingObserver {
            id: "ok_middle",
            wants_paths: false,
            error_kind: None,
            calls: Arc::clone(&calls),
        }),
        Arc::new(RecordingObserver {
            id: "second_err",
            wants_paths: false,
            error_kind: Some(VfsErrorKind::PermissionDenied),
            calls: Arc::clone(&calls),
        }),
    ]);
    let caller = UserContext::new(0, 0);
    let parent = make_parent_snapshot(None);
    let mut inode = make_file_inode(InodeId::new(7), 0, 0);
    let mut event = FsEvent {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: FsEventKind::Created {
            parent: &parent,
            name: OsStr::new("file.txt"),
            child: LockedInode::new(&mut inode, &context, None),
            symlink_target: None,
        },
    };

    let err = observers.notify(&mut event).unwrap_err();

    assert_eq!(
        *calls.lock().unwrap(),
        vec!["first_err", "ok_middle", "second_err"]
    );
    assert_eq!(err.kind(), VfsErrorKind::Internal);
}

#[test]
fn created_event_exposes_parent_snapshot_and_child_locked_inode() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let seen = Arc::new(Mutex::new(None));
    let observers = FsObservers::new(vec![Arc::new(InspectingCreatedObserver {
        seen: Arc::clone(&seen),
    })]);
    let caller = UserContext::new(1000, 1000);
    let parent = make_parent_snapshot(Some(Path::new("/ws/src")));
    let mut inode = make_file_inode(InodeId::new(42), 1000, 1000);
    let mut event = FsEvent {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: FsEventKind::Created {
            parent: &parent,
            name: OsStr::new("main.rs"),
            child: LockedInode::new(&mut inode, &context, None),
            symlink_target: None,
        },
    };

    observers.notify(&mut event).unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        Some(ObservedCreated {
            parent_ino: InodeId::ROOT,
            parent_path: Some("/ws/src".to_string()),
            name: "main.rs".to_string(),
            child_ino: InodeId::new(42),
            child_kind: FileType::RegularFile,
            symlink_target: None,
        })
    );
}

#[test]
fn locked_inode_file_exposes_metadata_and_backend() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let mut inode = make_file_inode(InodeId::new(20), 1001, 1002);

    let mut locked = LockedInode::new(&mut inode, &context, None);

    assert_eq!(locked.ino(), InodeId::new(20));
    assert_eq!(locked.kind(), FileType::RegularFile);
    assert_eq!(locked.uid(), 1001);
    assert_eq!(locked.gid(), 1002);
    assert!(matches!(locked.backend(), BackendMut::File(_)));
}

#[test]
fn locked_inode_directory_exposes_backend() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let mut inode = Inode::new(
        &UserContext::new(0, 0),
        InodeId::new(10),
        vec![InodeId::new(1)],
        InodeKind::Directory {
            backend: Box::new(StubDirectoryBackend),
        },
        FileType::Directory,
    );

    let mut locked = LockedInode::new(&mut inode, &context, None);

    assert_eq!(locked.ino(), InodeId::new(10));
    assert_eq!(locked.kind(), FileType::Directory);
    assert!(matches!(locked.backend(), BackendMut::Dir(_)));
}

#[test]
fn locked_inode_symlink_exposes_attr_and_backend() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let mut inode = Inode::new(
        &UserContext::new(500, 600),
        InodeId::new(42),
        vec![InodeId::new(1)],
        InodeKind::Symlink {
            backend: Box::new(StubSymlinkBackend {
                target: "/dest".into(),
            }),
        },
        FileType::Symlink,
    );

    let mut locked = LockedInode::new(&mut inode, &context, None);
    let attr = locked.attr().unwrap();

    assert_eq!(attr.ino, InodeId::new(42));
    assert_eq!(attr.kind, FileType::Symlink);
    assert_eq!(attr.size, 5);
    assert_eq!(attr.perm, 0o777);
    assert!(matches!(locked.backend(), BackendMut::Symlink(_)));
}

struct CountingAttrSymlinkBackend {
    getattr_calls: Arc<AtomicUsize>,
}

impl SymlinkBackend for CountingAttrSymlinkBackend {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok(OsString::from("/dest"))
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.getattr_calls.fetch_add(1, Ordering::SeqCst);
        Ok(BackendAttr {
            size: 5,
            blksize: 0,
            atime: SystemTime::UNIX_EPOCH,
            mtime: SystemTime::UNIX_EPOCH,
            ctime: SystemTime::UNIX_EPOCH,
            kind: FileType::Symlink,
            perm: 0o777,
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
        unimplemented!()
    }
}

#[test]
fn locked_inode_with_attr_returns_cached_attr_without_calling_backend_getattr() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let getattr_calls = Arc::new(AtomicUsize::new(0));
    let mut inode = Inode::new(
        &UserContext::new(500, 600),
        InodeId::new(43),
        vec![InodeId::ROOT],
        InodeKind::Symlink {
            backend: Box::new(CountingAttrSymlinkBackend {
                getattr_calls: Arc::clone(&getattr_calls),
            }),
        },
        FileType::Symlink,
    );
    let precomputed = FileAttr {
        ino: InodeId::new(43),
        size: 5,
        blocks: 1,
        atime: SystemTime::UNIX_EPOCH,
        mtime: SystemTime::UNIX_EPOCH,
        ctime: SystemTime::UNIX_EPOCH,
        crtime: SystemTime::UNIX_EPOCH,
        kind: FileType::Symlink,
        perm: 0o777,
        nlink: 1,
        uid: 500,
        gid: 600,
        rdev: 0,
        flags: 0,
        blksize: 4096,
    };

    let mut locked = LockedInode::with_attr(
        &mut inode,
        &context,
        precomputed,
        Some(Path::new("/src/precomputed.rs")),
    );
    let attr = locked.attr().unwrap();

    assert_eq!(attr, precomputed);
    assert_eq!(locked.path(), Some(Path::new("/src/precomputed.rs")));
    assert_eq!(getattr_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn locked_inode_new_caches_attr_across_repeated_calls() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let getattr_calls = Arc::new(AtomicUsize::new(0));
    let mut inode = Inode::new(
        &UserContext::new(500, 600),
        InodeId::new(44),
        vec![InodeId::ROOT],
        InodeKind::Symlink {
            backend: Box::new(CountingAttrSymlinkBackend {
                getattr_calls: Arc::clone(&getattr_calls),
            }),
        },
        FileType::Symlink,
    );

    let mut locked = LockedInode::new(&mut inode, &context, None);
    let first = locked.attr().unwrap();
    let second = locked.attr().unwrap();

    assert_eq!(first, second);
    assert_eq!(getattr_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn locked_inode_new_exposes_path_and_context_across_backend_borrow() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let mut inode = make_file_inode(InodeId::new(45), 1000, 1000);

    let mut locked = LockedInode::new(&mut inode, &context, Some(Path::new("/src/lib.rs")));
    let path = locked.path().expect("path must be present");
    let ctx = locked.context();
    assert!(matches!(locked.backend(), BackendMut::File(_)));
    assert_eq!(path, Path::new("/src/lib.rs"));
    assert_eq!(ctx.user_context.uid, 1000);
}

#[test]
fn open_count_file_inode_returns_open_handle_count() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let mut inode = Inode::new(
        &UserContext::new(0, 0),
        InodeId::new(46),
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StubFileBackend),
            open_count: 3,
        },
        FileType::RegularFile,
    );

    let locked = LockedInode::new(&mut inode, &context, None);

    assert_eq!(locked.open_count(), 3);
}

#[test]
fn open_count_directory_inode_returns_zero() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let mut inode = Inode::new(
        &UserContext::new(0, 0),
        InodeId::new(47),
        vec![InodeId::ROOT],
        InodeKind::Directory {
            backend: Box::new(StubDirectoryBackend),
        },
        FileType::Directory,
    );

    let locked = LockedInode::new(&mut inode, &context, None);

    assert_eq!(locked.open_count(), 0);
}

#[test]
fn created_symlink_event_exposes_target_and_symlink_inode() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let seen = Arc::new(Mutex::new(None));
    let observers = FsObservers::new(vec![Arc::new(InspectingCreatedObserver {
        seen: Arc::clone(&seen),
    })]);
    let caller = UserContext::new(1000, 1000);
    let parent = make_parent_snapshot(Some(Path::new("/ws/src")));
    let mut inode = Inode::new(
        &caller,
        InodeId::new(49),
        vec![InodeId::ROOT],
        InodeKind::Symlink {
            backend: Box::new(StubSymlinkBackend {
                target: OsString::from("../target"),
            }),
        },
        FileType::Symlink,
    );
    let mut event = FsEvent {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: FsEventKind::Created {
            parent: &parent,
            name: OsStr::new("sym"),
            child: LockedInode::new(&mut inode, &context, None),
            symlink_target: Some(OsStr::new("../target")),
        },
    };

    observers.notify(&mut event).unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        Some(ObservedCreated {
            parent_ino: InodeId::ROOT,
            parent_path: Some("/ws/src".to_string()),
            name: "sym".to_string(),
            child_ino: InodeId::new(49),
            child_kind: FileType::Symlink,
            symlink_target: Some(OsString::from("../target")),
        })
    );
}

struct SymlinkNeedsPathsObserver;

impl FsObserver for SymlinkNeedsPathsObserver {
    fn needs_paths(&self, op: &PendingOp<'_>) -> bool {
        op.kind == OpKind::Symlink
    }

    fn on_event(&self, _event: &mut FsEvent<'_>) -> VfsResult<()> {
        Ok(())
    }
}

#[test]
fn needs_paths_passes_symlink_op_kind() {
    let observers = FsObservers::new(vec![Arc::new(SymlinkNeedsPathsObserver)]);
    let caller = UserContext::new(0, 0);

    assert!(observers.needs_paths(&PendingOp {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: OpKind::Symlink,
        fh: None,
    }));
    assert!(!observers.needs_paths(&PendingOp {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: OpKind::Mknod,
        fh: None,
    }));
}

#[derive(Debug, PartialEq, Eq)]
struct ObservedLinked {
    parent_ino: InodeId,
    parent_path: Option<String>,
    name: String,
    child_ino: InodeId,
}

struct InspectingLinkedObserver {
    seen: Arc<Mutex<Option<ObservedLinked>>>,
}

impl FsObserver for InspectingLinkedObserver {
    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        if let FsEventKind::Linked {
            parent,
            name,
            inode,
        } = &mut event.kind
        {
            *self.seen.lock().unwrap() = Some(ObservedLinked {
                parent_ino: parent.ino,
                parent_path: parent.path.map(|p| p.to_string_lossy().into_owned()),
                name: name.to_string_lossy().into_owned(),
                child_ino: inode.ino(),
            });
        }
        Ok(())
    }
}

#[test]
fn linked_event_exposes_parent_and_locked_child() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let seen = Arc::new(Mutex::new(None));
    let observers = FsObservers::new(vec![Arc::new(InspectingLinkedObserver {
        seen: Arc::clone(&seen),
    })]);
    let caller = UserContext::new(1000, 1000);
    let parent = make_parent_snapshot(Some(Path::new("/ws/dir")));
    let mut inode = Inode::new(
        &caller,
        InodeId::new(51),
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StubFileBackend),
            open_count: 0,
        },
        FileType::RegularFile,
    );
    let mut event = FsEvent {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: FsEventKind::Linked {
            parent: &parent,
            name: OsStr::new("hardlink"),
            inode: LockedInode::new(&mut inode, &context, None),
        },
    };

    observers.notify(&mut event).unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        Some(ObservedLinked {
            parent_ino: InodeId::ROOT,
            parent_path: Some("/ws/dir".to_string()),
            name: "hardlink".to_string(),
            child_ino: InodeId::new(51),
        })
    );
}

struct InspectingFsyncObserver {
    seen: Arc<Mutex<Vec<(InodeId, bool)>>>,
}

impl FsObserver for InspectingFsyncObserver {
    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        if let FsEventKind::Fsync { inode, datasync } = event.kind {
            self.seen.lock().unwrap().push((inode, datasync));
        }
        Ok(())
    }
}

#[test]
fn fsync_event_exposes_inode_and_datasync() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observers = FsObservers::new(vec![Arc::new(InspectingFsyncObserver {
        seen: Arc::clone(&seen),
    })]);
    let caller = UserContext::new(1000, 1000);
    let mut event = FsEvent {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: FsEventKind::Fsync {
            inode: InodeId::new(52),
            datasync: true,
        },
    };

    observers.notify(&mut event).unwrap();

    assert_eq!(*seen.lock().unwrap(), vec![(InodeId::new(52), true)]);
}

struct RecordingNeedsPathsObserver {
    kinds: Arc<Mutex<Vec<OpKind>>>,
}

impl FsObserver for RecordingNeedsPathsObserver {
    fn needs_paths(&self, op: &PendingOp<'_>) -> bool {
        self.kinds.lock().unwrap().push(op.kind);
        false
    }

    fn on_event(&self, _event: &mut FsEvent<'_>) -> VfsResult<()> {
        Ok(())
    }
}

#[test]
fn needs_paths_passes_link_and_fsync_op_kinds() {
    let kinds = Arc::new(Mutex::new(Vec::new()));
    let observers = FsObservers::new(vec![Arc::new(RecordingNeedsPathsObserver {
        kinds: Arc::clone(&kinds),
    })]);
    let caller = UserContext::new(0, 0);

    assert!(!observers.needs_paths(&PendingOp {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: OpKind::Link,
        fh: None,
    }));
    assert!(!observers.needs_paths(&PendingOp {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: OpKind::Fsync,
        fh: None,
    }));

    assert_eq!(*kinds.lock().unwrap(), vec![OpKind::Link, OpKind::Fsync]);
}

#[test]
fn inode_times_from_attr_extracts_nanoseconds() {
    use crate::core_vfs::types::system_time_from_nanos;

    let attr = FileAttr {
        atime: system_time_from_nanos(100),
        mtime: system_time_from_nanos(200),
        ctime: system_time_from_nanos(300),
        ..FileAttr::zero()
    };

    let times = InodeTimes::from_attr(&attr);

    assert_eq!(
        times,
        InodeTimes {
            atime_ns: 100,
            mtime_ns: 200,
            ctime_ns: 300,
        }
    );
}

#[test]
fn inode_times_from_persisted_metadata_handles_some_and_none() {
    assert_eq!(
        InodeTimes::from_persisted_metadata(Some((0o100644, 11, 22, 33))),
        InodeTimes {
            atime_ns: 11,
            mtime_ns: 22,
            ctime_ns: 33,
        }
    );
    assert_eq!(
        InodeTimes::from_persisted_metadata(None),
        InodeTimes::default()
    );
}

#[test]
fn inode_graph_changed_exposes_changes_in_order() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let inode_store = InodeStore::new(SequentialInodeIdAllocator::new());
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = make_context(&inode_store, &clock, &extensions, rt.handle());
    let (observer, events) = StubRecordingObserver::new(false);
    let observers = FsObservers::new(vec![Arc::new(observer)]);
    let caller = UserContext::new(1000, 1000);
    let mut child = make_file_inode(InodeId::new(71), 0, 0);
    let mut dir_backend = SupportStubDirectoryBackend::with_entries(vec![]);
    let mut changes = [
        GraphChange::InodeUpserted(LockedInode::new(&mut child, &context, None)),
        GraphChange::EntryUpserted {
            dir: InodeId::ROOT,
            dir_times: InodeTimes {
                atime_ns: 10,
                mtime_ns: 20,
                ctime_ns: 30,
            },
            name: OsStr::new("child.txt"),
            child: InodeId::new(71),
        },
        GraphChange::BackendUpdated {
            ino: InodeId::ROOT,
            backend: BackendMut::Dir(&mut dir_backend),
        },
    ];
    let mut event = FsEvent {
        caller: &caller,
        origin: OpOrigin::ANONYMOUS,
        kind: FsEventKind::InodeGraphChanged {
            changes: &mut changes,
        },
    };

    observers.notify(&mut event).unwrap();

    assert_eq!(
        *events.lock().unwrap(),
        vec![ObservedEvent::InodeGraphChanged {
            changes: vec![
                ObservedGraphChange::InodeUpserted {
                    ino: InodeId::new(71),
                },
                ObservedGraphChange::EntryUpserted {
                    dir: InodeId::ROOT,
                    dir_times: InodeTimes {
                        atime_ns: 10,
                        mtime_ns: 20,
                        ctime_ns: 30,
                    },
                    name: OsString::from("child.txt"),
                    child: InodeId::new(71),
                },
                ObservedGraphChange::BackendUpdated {
                    ino: InodeId::ROOT,
                    backend_kind: ObservedBackendKind::Dir,
                },
            ],
        }]
    );
}

#[test]
fn needs_paths_forwards_pending_op_origin() {
    let observer = OriginRecordingObserver::new();
    let op_origins = observer.pending_ops_tracker();
    let observers = FsObservers::new(vec![Arc::new(observer)]);
    let caller = UserContext::new(0, 0);
    let origin = OpOrigin::next();

    let needs = observers.needs_paths(&PendingOp {
        caller: &caller,
        origin,
        kind: OpKind::Lookup,
        fh: None,
    });

    assert!(!needs);
    assert_eq!(*op_origins.lock().unwrap(), vec![(OpKind::Lookup, origin)]);
}

#[test]
fn notify_forwards_fs_event_origin() {
    let observer = OriginRecordingObserver::new();
    let event_origins = observer.event_origins_tracker();
    let observers = FsObservers::new(vec![Arc::new(observer)]);
    let caller = UserContext::new(1000, 1000);
    let origin = OpOrigin::next();
    let mut event = FsEvent {
        caller: &caller,
        origin,
        kind: FsEventKind::Fsync {
            inode: InodeId::new(52),
            datasync: false,
        },
    };

    observers.notify(&mut event).unwrap();

    assert_eq!(*event_origins.lock().unwrap(), vec![origin]);
}
