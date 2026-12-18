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

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::FileBackend;
use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::backends::OpenResult;
use crate::core_vfs::backends::OpendirResult;
use crate::core_vfs::backends::ReaddirCallback;
use crate::core_vfs::backends::SymlinkBackend;
use crate::core_vfs::clock::Clock;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::fs_observer::BackendMut;
use crate::core_vfs::fs_observer::FsEvent;
use crate::core_vfs::fs_observer::FsEventKind;
use crate::core_vfs::fs_observer::FsObserver;
use crate::core_vfs::fs_observer::GraphChange;
use crate::core_vfs::fs_observer::InodeTimes;
use crate::core_vfs::fs_observer::OpKind;
use crate::core_vfs::fs_observer::PendingOp;
use crate::core_vfs::fs_observer::RenameDestination;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::inode_id_allocator::InodeIdAllocator;
use crate::core_vfs::op_context::OpOrigin;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::user_context::UserContext;

pub struct FixedClock(pub SystemTime);

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

/// A clock that only moves when the test advances it.
pub struct ManualClock(Mutex<SystemTime>);

impl ManualClock {
    pub fn new(start: SystemTime) -> Self {
        Self(Mutex::new(start))
    }

    /// Moves the clock forward by `by` and returns the new time.
    pub fn advance(&self, by: Duration) -> SystemTime {
        let mut now = self.0.lock().unwrap();
        *now += by;
        *now
    }
}

impl Clock for ManualClock {
    fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }
}

pub struct SplitPartitionAllocator;

impl InodeIdAllocator for SplitPartitionAllocator {
    fn next_inode_id(&self, _parent: InodeId) -> InodeId {
        InodeId::new(2)
    }

    fn same_partition(&self, a: InodeId, b: InodeId) -> bool {
        a == b
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct RecordedReaddirCall {
    pub user_context: UserContext,
    pub fh: FileHandle,
    pub parent_ino: InodeId,
    pub offset: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RecordedReleasedirCall {
    pub user_context: UserContext,
    pub fh: FileHandle,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RecordedFallocateCall {
    pub fh: FileDescriptor,
    pub offset: u64,
    pub length: u64,
    pub mode: i32,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ObservedEvent {
    Created {
        parent_ino: InodeId,
        parent_path: Option<PathBuf>,
        parent_mtime: SystemTime,
        name: OsString,
        child_ino: InodeId,
        child_kind: FileType,
        symlink_target: Option<OsString>,
    },
    Lookup {
        parent: InodeId,
        parent_path: Option<PathBuf>,
        name: OsString,
        child_ino: Option<InodeId>,
    },
    Getattr {
        ino: InodeId,
        path: Option<PathBuf>,
    },
    AttrChanged {
        ino: InodeId,
        path: Option<PathBuf>,
    },
    Opendir {
        ino: InodeId,
        path: Option<PathBuf>,
    },
    Readlink {
        ino: InodeId,
        path: Option<PathBuf>,
    },
    Open {
        ino: InodeId,
        flags: OpenFlags,
        fh: FileHandle,
        path: Option<PathBuf>,
    },
    Release {
        ino: InodeId,
        fh: FileHandle,
        path: Option<PathBuf>,
        open_count: u32,
    },
    Removed {
        parent_ino: InodeId,
        parent_path: Option<PathBuf>,
        name: OsString,
        child_ino: InodeId,
        child_kind: FileType,
        last_link: bool,
    },
    Renamed {
        from_ino: InodeId,
        from_path: Option<PathBuf>,
        from_name: OsString,
        to_ino: InodeId,
        to_path: Option<PathBuf>,
        to_name: OsString,
        moved_ino: InodeId,
        destination: RenameDestination,
    },
    Linked {
        parent_ino: InodeId,
        parent_path: Option<PathBuf>,
        name: OsString,
        inode: InodeId,
    },
    Fsync {
        inode: InodeId,
        datasync: bool,
    },
    InodeGraphChanged {
        changes: Vec<ObservedGraphChange>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ObservedBackendKind {
    File,
    Dir,
    Symlink,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ObservedGraphChange {
    InodeUpserted {
        ino: InodeId,
    },
    EntryUpserted {
        dir: InodeId,
        dir_times: InodeTimes,
        name: OsString,
        child: InodeId,
    },
    BackendUpdated {
        ino: InodeId,
        backend_kind: ObservedBackendKind,
    },
}

pub struct RecordingObserver {
    request_paths: bool,
    events: Arc<Mutex<Vec<ObservedEvent>>>,
}

impl RecordingObserver {
    pub fn new(request_paths: bool) -> (Self, Arc<Mutex<Vec<ObservedEvent>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let observer = Self {
            request_paths,
            events: Arc::clone(&events),
        };
        (observer, events)
    }
}

impl FsObserver for RecordingObserver {
    fn needs_paths(&self, _op: &PendingOp<'_>) -> bool {
        self.request_paths
    }

    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        let recorded = match &mut event.kind {
            FsEventKind::Created {
                parent,
                name,
                child,
                symlink_target,
            } => ObservedEvent::Created {
                parent_ino: parent.ino,
                parent_path: parent.path.map(PathBuf::from),
                parent_mtime: parent.attr.mtime,
                name: (*name).to_os_string(),
                child_ino: child.ino(),
                child_kind: child.kind(),
                symlink_target: symlink_target.map(OsStr::to_os_string),
            },
            FsEventKind::Lookup {
                parent,
                parent_path,
                name,
                child,
            } => ObservedEvent::Lookup {
                parent: *parent,
                parent_path: parent_path.map(PathBuf::from),
                name: (*name).to_os_string(),
                child_ino: child.as_ref().map(|c| c.ino()),
            },
            FsEventKind::Getattr { inode, .. } => ObservedEvent::Getattr {
                ino: inode.ino(),
                path: inode.path().map(PathBuf::from),
            },
            FsEventKind::AttrChanged { inode } => ObservedEvent::AttrChanged {
                ino: inode.ino(),
                path: inode.path().map(PathBuf::from),
            },
            FsEventKind::Opendir { inode } => ObservedEvent::Opendir {
                ino: inode.ino(),
                path: inode.path().map(PathBuf::from),
            },
            FsEventKind::Readlink { inode, path } => ObservedEvent::Readlink {
                ino: *inode,
                path: path.map(PathBuf::from),
            },
            FsEventKind::Open { inode, flags, fh } => ObservedEvent::Open {
                ino: inode.ino(),
                flags: *flags,
                fh: *fh,
                path: inode.path().map(PathBuf::from),
            },
            FsEventKind::Release { inode, fh } => ObservedEvent::Release {
                ino: inode.ino(),
                fh: *fh,
                path: inode.path().map(PathBuf::from),
                open_count: inode.open_count(),
            },
            FsEventKind::Removed {
                parent,
                name,
                child,
                last_link,
            } => ObservedEvent::Removed {
                parent_ino: parent.ino,
                parent_path: parent.path.map(PathBuf::from),
                name: (*name).to_os_string(),
                child_ino: child.ino(),
                child_kind: child.kind(),
                last_link: *last_link,
            },
            FsEventKind::Renamed {
                from,
                from_name,
                to,
                to_name,
                moved,
                destination,
            } => ObservedEvent::Renamed {
                from_ino: from.ino,
                from_path: from.path.map(PathBuf::from),
                from_name: (*from_name).to_os_string(),
                to_ino: to.ino,
                to_path: to.path.map(PathBuf::from),
                to_name: (*to_name).to_os_string(),
                moved_ino: moved.ino(),
                destination: *destination,
            },
            FsEventKind::Linked {
                parent,
                name,
                inode,
            } => ObservedEvent::Linked {
                parent_ino: parent.ino,
                parent_path: parent.path.map(PathBuf::from),
                name: (*name).to_os_string(),
                inode: inode.ino(),
            },
            FsEventKind::Fsync { inode, datasync } => ObservedEvent::Fsync {
                inode: *inode,
                datasync: *datasync,
            },
            FsEventKind::InodeGraphChanged { changes } => ObservedEvent::InodeGraphChanged {
                changes: changes
                    .iter_mut()
                    .map(|change| match change {
                        GraphChange::InodeUpserted(inode) => {
                            ObservedGraphChange::InodeUpserted { ino: inode.ino() }
                        }
                        GraphChange::EntryUpserted {
                            dir,
                            dir_times,
                            name,
                            child,
                        } => ObservedGraphChange::EntryUpserted {
                            dir: *dir,
                            dir_times: *dir_times,
                            name: (*name).to_os_string(),
                            child: *child,
                        },
                        GraphChange::BackendUpdated { ino, backend } => {
                            let backend_kind = match backend {
                                BackendMut::File(_) => ObservedBackendKind::File,
                                BackendMut::Dir(_) => ObservedBackendKind::Dir,
                                BackendMut::Symlink(_) => ObservedBackendKind::Symlink,
                            };
                            ObservedGraphChange::BackendUpdated {
                                ino: *ino,
                                backend_kind,
                            }
                        }
                    })
                    .collect(),
            },
        };
        self.events.lock().unwrap().push(recorded);
        Ok(())
    }
}

#[derive(Default)]
pub struct OriginRecordingObserver {
    pending_ops: Arc<Mutex<Vec<(OpKind, OpOrigin)>>>,
    event_origins: Arc<Mutex<Vec<OpOrigin>>>,
}

impl OriginRecordingObserver {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_ops_tracker(&self) -> Arc<Mutex<Vec<(OpKind, OpOrigin)>>> {
        Arc::clone(&self.pending_ops)
    }

    pub fn event_origins_tracker(&self) -> Arc<Mutex<Vec<OpOrigin>>> {
        Arc::clone(&self.event_origins)
    }
}

impl FsObserver for OriginRecordingObserver {
    fn needs_paths(&self, op: &PendingOp<'_>) -> bool {
        self.pending_ops.lock().unwrap().push((op.kind, op.origin));
        false
    }

    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        self.event_origins.lock().unwrap().push(event.origin);
        Ok(())
    }
}

pub struct FailingObserver {
    errno: i32,
}

impl FailingObserver {
    pub fn with_errno(errno: i32) -> Self {
        Self { errno }
    }
}

impl FsObserver for FailingObserver {
    fn on_event(&self, _event: &mut FsEvent<'_>) -> VfsResult<()> {
        Err(VfsError::from_errno(self.errno))
    }
}

pub struct StubDirectoryBackend {
    entries: Vec<(InodeId, u64, FileType, OsString)>,
    recorded: Arc<Mutex<Vec<RecordedReaddirCall>>>,
    released: Arc<Mutex<Vec<RecordedReleasedirCall>>>,
    origins: Arc<Mutex<Vec<(&'static str, OpOrigin)>>>,
    attr: BackendAttr,
    xattrs: BTreeMap<OsString, VfsResult<Vec<u8>>>,
}

impl StubDirectoryBackend {
    pub fn with_entries(entries: Vec<(InodeId, u64, FileType, OsString)>) -> Self {
        Self::with_entries_and_recorded(entries, Arc::new(Mutex::new(Vec::new())))
    }

    pub fn with_entries_and_recorded(
        entries: Vec<(InodeId, u64, FileType, OsString)>,
        recorded: Arc<Mutex<Vec<RecordedReaddirCall>>>,
    ) -> Self {
        let initial_ts = UNIX_EPOCH + Duration::from_secs(10);
        Self {
            entries,
            recorded,
            released: Arc::new(Mutex::new(Vec::new())),
            origins: Arc::new(Mutex::new(Vec::new())),
            attr: BackendAttr {
                size: 0,
                blksize: 4096,
                atime: initial_ts,
                mtime: initial_ts,
                ctime: initial_ts,
                perm: 0o755,
                kind: FileType::Directory,
            },
            xattrs: BTreeMap::new(),
        }
    }

    pub fn with_released(released: Arc<Mutex<Vec<RecordedReleasedirCall>>>) -> Self {
        Self {
            released,
            ..Self::with_entries(vec![])
        }
    }

    pub fn origins_tracker(&self) -> Arc<Mutex<Vec<(&'static str, OpOrigin)>>> {
        Arc::clone(&self.origins)
    }

    pub fn with_xattr(mut self, name: impl Into<OsString>, value: Vec<u8>) -> Self {
        self.xattrs.insert(name.into(), Ok(value));
        self
    }

    #[allow(dead_code)]
    pub fn with_xattr_error(mut self, name: impl Into<OsString>, err: VfsError) -> Self {
        self.xattrs.insert(name.into(), Err(err));
        self
    }
}

impl DirectoryBackend for StubDirectoryBackend {
    fn getxattr(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<Vec<u8>> {
        self.origins
            .lock()
            .unwrap()
            .push(("getxattr", context.origin));
        self.xattrs
            .get(name)
            .cloned()
            .unwrap_or_else(|| Err(VfsError::from_errno(libc::ENODATA)))
    }

    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool> {
        self.origins
            .lock()
            .unwrap()
            .push(("is_empty", context.origin));
        Ok(self
            .entries
            .iter()
            .all(|(_, _, _, name)| name == "." || name == ".."))
    }

    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>> {
        self.origins
            .lock()
            .unwrap()
            .push(("lookup", context.origin));
        Ok(self
            .entries
            .iter()
            .find(|(_, _, _, entry_name)| entry_name.as_os_str() == name)
            .map(|(ino, _, _, _)| *ino))
    }

    fn find_name_by_inode(
        &mut self,
        context: &FsContext<'_>,
        child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        self.origins
            .lock()
            .unwrap()
            .push(("find_name_by_inode", context.origin));
        Ok(self
            .entries
            .iter()
            .find(|(ino, _, _, _)| *ino == child)
            .map(|(_, _, _, name)| name.clone()))
    }

    fn opendir(&mut self, context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.origins
            .lock()
            .unwrap()
            .push(("opendir", context.origin));
        Ok(OpendirResult {
            directory_handle: FileHandle::new(42),
            can_cache: true,
        })
    }

    fn releasedir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
    ) -> VfsResult<()> {
        self.origins
            .lock()
            .unwrap()
            .push(("releasedir", context.origin));
        self.released.lock().unwrap().push(RecordedReleasedirCall {
            user_context: context.user_context,
            fh: directory_handle,
        });
        Ok(())
    }

    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        parent_ino: InodeId,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.origins
            .lock()
            .unwrap()
            .push(("readdir", context.origin));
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
        context: &FsContext<'_>,
        name: OsString,
        inode_id: InodeId,
        file_type: FileType,
    ) -> VfsResult<()> {
        self.origins
            .lock()
            .unwrap()
            .push(("add_child", context.origin));
        self.entries
            .push((inode_id, self.entries.len() as u64 + 1, file_type, name));
        Ok(())
    }

    fn remove_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<Option<InodeId>> {
        self.origins
            .lock()
            .unwrap()
            .push(("remove_child", context.origin));
        let Some(pos) = self
            .entries
            .iter()
            .position(|(_, _, _, entry_name)| entry_name.as_os_str() == name)
        else {
            return Ok(None);
        };
        let (ino, _, _, _) = self.entries.remove(pos);
        Ok(Some(ino))
    }

    fn mknod(&mut self, context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId> {
        self.origins.lock().unwrap().push(("mknod", context.origin));
        let child_ino = context.inode_store.next_inode_id(InodeId::ROOT);
        let (mut child_backend, _) = StubFileBackend::new(0);
        child_backend.attr.perm = (mode & 0o777) as u16;
        context.inode_store.store_inode(Inode::new(
            &context.user_context,
            child_ino,
            vec![],
            InodeKind::File {
                backend: Box::new(child_backend),
                open_count: 0,
            },
            FileType::RegularFile,
        ));
        self.entries.push((
            child_ino,
            self.entries.len() as u64 + 1,
            FileType::RegularFile,
            name.to_os_string(),
        ));
        Ok(child_ino)
    }

    fn mkdir(&mut self, context: &FsContext<'_>, name: &OsStr, mode: u32) -> VfsResult<InodeId> {
        self.origins.lock().unwrap().push(("mkdir", context.origin));
        let child_ino = context.inode_store.next_inode_id(InodeId::ROOT);
        let mut child_backend = StubDirectoryBackend::with_entries(vec![]);
        child_backend.attr.perm = (mode & 0o777) as u16;
        context.inode_store.store_inode(Inode::new(
            &context.user_context,
            child_ino,
            vec![],
            InodeKind::Directory {
                backend: Box::new(child_backend),
            },
            FileType::Directory,
        ));
        self.entries.push((
            child_ino,
            self.entries.len() as u64 + 1,
            FileType::Directory,
            name.to_os_string(),
        ));
        Ok(child_ino)
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.origins
            .lock()
            .unwrap()
            .push(("getattr", context.origin));
        Ok(self.attr)
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        self.origins
            .lock()
            .unwrap()
            .push(("setattr", context.origin));
        if let Some(size) = size {
            self.attr.size = size;
        }
        if let Some(atime) = atime {
            self.attr.atime = atime;
        }
        if let Some(mtime) = mtime {
            self.attr.mtime = mtime;
        }
        if let Some(ctime) = ctime {
            self.attr.ctime = ctime;
        }
        if let Some(perm) = perm {
            self.attr.perm = perm;
        }
        Ok(self.attr)
    }

    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        link_name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<InodeId> {
        self.origins
            .lock()
            .unwrap()
            .push(("symlink", context.origin));
        let child_ino = context.inode_store.next_inode_id(InodeId::ROOT);
        context.inode_store.store_inode(Inode::new(
            &context.user_context,
            child_ino,
            vec![],
            InodeKind::Symlink {
                backend: Box::new(StubSymlinkBackend::new(target)),
            },
            FileType::Symlink,
        ));
        self.entries.push((
            child_ino,
            self.entries.len() as u64 + 1,
            FileType::Symlink,
            link_name.to_os_string(),
        ));
        Ok(child_ino)
    }
}

pub struct StubFileBackend {
    attr: BackendAttr,
    data: Arc<Mutex<Vec<u8>>>,
    open_result: OpenResult,
    recorded_fh: Arc<Mutex<Vec<Option<FileDescriptor>>>>,
    released: Arc<Mutex<Vec<FileDescriptor>>>,
    fallocates: Arc<Mutex<Vec<RecordedFallocateCall>>>,
    origins: Arc<Mutex<Vec<(&'static str, OpOrigin)>>>,
    xattrs: BTreeMap<OsString, VfsResult<Vec<u8>>>,
}

impl StubFileBackend {
    pub fn with_data(bytes: Vec<u8>) -> Self {
        let initial_ts = UNIX_EPOCH + Duration::from_secs(10);
        let size = bytes.len() as u64;
        Self {
            attr: BackendAttr {
                size,
                blksize: 4096,
                atime: initial_ts,
                mtime: initial_ts,
                ctime: initial_ts,
                perm: 0o644,
                kind: FileType::RegularFile,
            },
            data: Arc::new(Mutex::new(bytes)),
            open_result: OpenResult {
                fd: FileDescriptor::Stateless,
                can_cache: true,
            },
            recorded_fh: Arc::new(Mutex::new(Vec::new())),
            released: Arc::new(Mutex::new(Vec::new())),
            fallocates: Arc::new(Mutex::new(Vec::new())),
            origins: Arc::new(Mutex::new(Vec::new())),
            xattrs: BTreeMap::new(),
        }
    }

    pub fn data_tracker(&self) -> Arc<Mutex<Vec<u8>>> {
        Arc::clone(&self.data)
    }

    pub fn recorded_fh_tracker(&self) -> Arc<Mutex<Vec<Option<FileDescriptor>>>> {
        Arc::clone(&self.recorded_fh)
    }

    pub fn new(size: u64) -> (Self, Arc<Mutex<Vec<Option<FileDescriptor>>>>) {
        let backend = Self::with_data(vec![0; size as usize]);
        let recorded_fh = backend.recorded_fh_tracker();
        (backend, recorded_fh)
    }

    pub fn set_open_result(&mut self, open_result: OpenResult) {
        self.open_result = open_result;
    }

    pub fn released_tracker(&self) -> Arc<Mutex<Vec<FileDescriptor>>> {
        Arc::clone(&self.released)
    }

    pub fn fallocates_tracker(&self) -> Arc<Mutex<Vec<RecordedFallocateCall>>> {
        Arc::clone(&self.fallocates)
    }

    pub fn origins_tracker(&self) -> Arc<Mutex<Vec<(&'static str, OpOrigin)>>> {
        Arc::clone(&self.origins)
    }

    pub fn with_xattr(mut self, name: impl Into<OsString>, value: Vec<u8>) -> Self {
        self.xattrs.insert(name.into(), Ok(value));
        self
    }

    pub fn with_xattr_error(mut self, name: impl Into<OsString>, err: VfsError) -> Self {
        self.xattrs.insert(name.into(), Err(err));
        self
    }
}

impl FileBackend for StubFileBackend {
    fn getxattr(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<Vec<u8>> {
        self.origins
            .lock()
            .unwrap()
            .push(("getxattr", context.origin));
        self.xattrs
            .get(name)
            .cloned()
            .unwrap_or_else(|| Err(VfsError::from_errno(libc::ENODATA)))
    }

    fn read(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        self.origins.lock().unwrap().push(("read", context.origin));
        self.recorded_fh.lock().unwrap().push(fh);
        let data = self.data.lock().unwrap();
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        if start >= data.len() {
            return Ok(0);
        }
        let count = (data.len() - start).min(buffer.len());
        buffer[..count].copy_from_slice(&data[start..start + count]);
        Ok(count)
    }

    fn write(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        self.origins.lock().unwrap().push(("write", context.origin));
        self.recorded_fh.lock().unwrap().push(fh);
        let mut contents = self.data.lock().unwrap();
        let Ok(start) = usize::try_from(offset) else {
            return Err(VfsError::from_errno(libc::EINVAL));
        };
        let end = start
            .checked_add(data.len())
            .ok_or_else(|| VfsError::from_errno(libc::EINVAL))?;
        if end > contents.len() {
            contents.resize(end, 0);
            self.attr.size = contents.len() as u64;
        }
        contents[start..end].copy_from_slice(data);
        Ok(data.len() as u32)
    }

    fn open(&mut self, context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpenResult> {
        self.origins.lock().unwrap().push(("open", context.origin));
        Ok(self.open_result.clone())
    }

    fn release(
        &mut self,
        context: &FsContext<'_>,
        file_descriptor: FileDescriptor,
    ) -> VfsResult<()> {
        self.origins
            .lock()
            .unwrap()
            .push(("release", context.origin));
        self.released.lock().unwrap().push(file_descriptor);
        Ok(())
    }

    fn fallocate(
        &mut self,
        context: &FsContext<'_>,
        fh: FileDescriptor,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> VfsResult<()> {
        self.origins
            .lock()
            .unwrap()
            .push(("fallocate", context.origin));
        self.fallocates.lock().unwrap().push(RecordedFallocateCall {
            fh,
            offset,
            length,
            mode,
        });
        Ok(())
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.origins
            .lock()
            .unwrap()
            .push(("getattr", context.origin));
        Ok(self.attr)
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        fh: Option<FileDescriptor>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        self.origins
            .lock()
            .unwrap()
            .push(("setattr", context.origin));
        self.recorded_fh.lock().unwrap().push(fh);
        if let Some(size) = size {
            self.attr.size = size;
        }
        if let Some(atime) = atime {
            self.attr.atime = atime;
        }
        if let Some(mtime) = mtime {
            self.attr.mtime = mtime;
        }
        if let Some(ctime) = ctime {
            self.attr.ctime = ctime;
        }
        if let Some(perm) = perm {
            self.attr.perm = perm;
        }
        Ok(self.attr)
    }
}

pub struct StubSymlinkBackend {
    pub target: OsString,
    xattrs: BTreeMap<OsString, VfsResult<Vec<u8>>>,
}

impl StubSymlinkBackend {
    pub fn new(target: impl Into<OsString>) -> Self {
        Self {
            target: target.into(),
            xattrs: BTreeMap::new(),
        }
    }

    pub fn with_xattr(mut self, name: impl Into<OsString>, value: Vec<u8>) -> Self {
        self.xattrs.insert(name.into(), Ok(value));
        self
    }
}

impl SymlinkBackend for StubSymlinkBackend {
    fn getxattr(&mut self, _context: &FsContext<'_>, name: &OsStr) -> VfsResult<Vec<u8>> {
        self.xattrs
            .get(name)
            .cloned()
            .unwrap_or_else(|| Err(VfsError::from_errno(libc::ENODATA)))
    }

    fn readlink(&self) -> VfsResult<OsString> {
        Ok(self.target.clone())
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let ts = UNIX_EPOCH + Duration::from_secs(10);
        Ok(BackendAttr {
            size: self.target.len() as u64,
            blksize: 4096,
            atime: ts,
            mtime: ts,
            ctime: ts,
            perm: 0o777,
            kind: FileType::Symlink,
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
