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

//! Core filesystem observer trait, event payloads, and registry.

use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::FileBackend;
use crate::core_vfs::backends::SymlinkBackend;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::op_context::OpOrigin;
use crate::core_vfs::types::FileAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::types::nanos_from_system_time;
use crate::core_vfs::user_context::UserContext;

/// Observer of core filesystem events.
///
/// Implementations decide how to respond (e.g. auditing, journaling).
pub trait FsObserver: Send + Sync {
    /// Returns whether this observer needs full paths for an upcoming
    /// operation.
    ///
    /// Called synchronously before taking inode locks because resolving paths
    /// walks and locks ancestor directories (which would risk deadlock inside
    /// `on_event`). Querying upfront also lets the filesystem skip that
    /// ancestor walk when no observer needs paths.
    fn needs_paths(&self, _op: &PendingOp<'_>) -> bool {
        false
    }

    /// Called synchronously after each observed operation succeeds, before
    /// replying to the caller; ignore variants that are not of interest.
    ///
    /// Implementations must not call back into the filesystem. Relevant inode
    /// locks are held while observers run, so implementations must be cheap
    /// and must not acquire inode locks.
    ///
    /// [`FsObservers::notify`] logs each error and returns the first one;
    /// callers ignore errors unless a durability variant explicitly requires
    /// propagation.
    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()>;
}

/// Kind of upcoming filesystem operation passed to [`FsObserver::needs_paths`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Mknod,
    Mkdir,
    Lookup,
    Getattr,
    Opendir,
    Readlink,
    Setattr,
    Open,
    Release,
    Unlink,
    Rmdir,
    Rename,
    Symlink,
    Link,
    Fsync,
}

/// Metadata describing an upcoming filesystem operation, queried before
/// acquiring inode locks.
#[derive(Debug, Clone, Copy)]
pub struct PendingOp<'a> {
    pub caller: &'a UserContext,
    pub origin: OpOrigin,
    pub kind: OpKind,
    pub fh: Option<FileHandle>,
}

/// A filesystem event delivered synchronously to registered [`FsObserver`]s.
pub struct FsEvent<'a> {
    pub caller: &'a UserContext,
    pub origin: OpOrigin,
    pub kind: FsEventKind<'a>,
}

/// Payload for a filesystem event.
///
/// The inode an event is about is passed as a [`LockedInode`]; parent
/// directories are passed as [`InodeSnapshot`]s.
pub enum FsEventKind<'a> {
    /// Emitted after creating a new inode (via `mknod`, `mkdir`, or `symlink`)
    /// for consumers such as journaling.
    ///
    /// When `symlink_target` is `Some`, the new inode is a symlink pointing to
    /// that target.
    Created {
        parent: &'a InodeSnapshot<'a>,
        name: &'a OsStr,
        child: LockedInode<'a>,
        symlink_target: Option<&'a OsStr>,
    },
    /// Lookup of `name` inside `parent`; `child` is `None` for a negative
    /// lookup.
    Lookup {
        parent: InodeId,
        parent_path: Option<&'a Path>,
        name: &'a OsStr,
        child: Option<LockedInode<'a>>,
    },
    /// Emitted after reading an inode's attributes.
    Getattr {
        inode: LockedInode<'a>,
        attr: &'a FileAttr,
    },
    /// Emitted after opening a directory.
    Opendir { inode: LockedInode<'a> },
    /// Emitted after releasing the symlink inode lock (`inode` is an identifier
    /// only).
    Readlink {
        inode: InodeId,
        path: Option<&'a Path>,
    },
    /// Emitted after `setattr` changes an inode's attributes (mode, ownership,
    /// size, or timestamps).
    AttrChanged { inode: LockedInode<'a> },
    /// Emitted after opening a file, before replying to the caller.
    Open {
        inode: LockedInode<'a>,
        flags: OpenFlags,
        fh: FileHandle,
    },
    /// Emitted after releasing an open file handle while the inode lock is
    /// held.
    Release {
        inode: LockedInode<'a>,
        fh: FileHandle,
    },
    /// Emitted after removing an entry from `parent`, while parent and child
    /// locks are held.
    Removed {
        parent: &'a InodeSnapshot<'a>,
        name: &'a OsStr,
        child: LockedInode<'a>,
        last_link: bool,
    },
    /// Emitted after renaming an entry while participating locks are held.
    ///
    /// Also emitted for a no-op rename (source and destination refer to the
    /// same inode), with `destination: RenameDestination::NoOp`.
    Renamed {
        from: &'a InodeSnapshot<'a>,
        from_name: &'a OsStr,
        to: &'a InodeSnapshot<'a>,
        to_name: &'a OsStr,
        moved: LockedInode<'a>,
        destination: RenameDestination,
    },
    /// Emitted after linking an existing `inode` under `parent`/`name` while
    /// participating locks are held.
    Linked {
        parent: &'a InodeSnapshot<'a>,
        name: &'a OsStr,
        inode: LockedInode<'a>,
    },
    /// Emitted for `fsync` and `fsyncdir` to flush observer state to durable
    /// storage.
    ///
    /// Runs with no inode locks held and propagates errors returned by
    /// observers back to the caller.
    Fsync { inode: InodeId, datasync: bool },
    /// Emitted when the inode graph changes outside standard POSIX operations
    /// (such as file registration or directory hydration).
    ///
    /// Changes form a single atomic logical unit in slice order.
    InodeGraphChanged { changes: &'a mut [GraphChange<'a>] },
}

/// Timestamps of an inode in nanoseconds since `UNIX_EPOCH`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InodeTimes {
    pub atime_ns: u64,
    pub mtime_ns: u64,
    pub ctime_ns: u64,
}

impl InodeTimes {
    /// Extracts nanosecond timestamps from [`FileAttr`].
    pub fn from_attr(attr: &FileAttr) -> Self {
        Self {
            atime_ns: nanos_from_system_time(&attr.atime),
            mtime_ns: nanos_from_system_time(&attr.mtime),
            ctime_ns: nanos_from_system_time(&attr.ctime),
        }
    }

    /// Extracts nanosecond timestamps from backend persisted metadata.
    pub fn from_persisted_metadata(metadata: Option<(u32, u64, u64, u64)>) -> Self {
        match metadata {
            Some((_, atime_ns, mtime_ns, ctime_ns)) => Self {
                atime_ns,
                mtime_ns,
                ctime_ns,
            },
            None => Self::default(),
        }
    }
}

/// One change to the inode graph outside a standard POSIX operation, delivered
/// in application order inside [`FsEventKind::InodeGraphChanged`].
pub enum GraphChange<'a> {
    /// A newly created inode with its full initial state.
    InodeUpserted(LockedInode<'a>),
    /// Updated backend state of an existing inode (for example, a directory
    /// after hydration).
    BackendUpdated {
        ino: InodeId,
        backend: BackendMut<'a>,
    },
    /// A child entry added to directory `dir`; `dir_times` holds `dir`'s
    /// timestamps after the change.
    EntryUpserted {
        dir: InodeId,
        dir_times: InodeTimes,
        name: &'a OsStr,
        child: InodeId,
    },
}

/// What was at a rename destination and what happened to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameDestination {
    /// The destination entry did not exist.
    Vacant,
    /// The destination entry was overwritten; its inode lost that link.
    Overwritten { ino: InodeId, was_last_link: bool },
    /// Exchange rename: the destination inode moved to the source entry.
    Exchanged { ino: InodeId },
    /// Source and destination resolved to the same entry (no-op rename).
    NoOp,
}

/// Snapshot of an inode's state taken under its lock (used for parent
/// directories).
#[derive(Debug, Clone, Copy)]
pub struct InodeSnapshot<'a> {
    pub ino: InodeId,
    pub attr: FileAttr,
    pub path: Option<&'a Path>,
}

/// Mutable borrow of an inode's underlying backend trait object.
pub enum BackendMut<'a> {
    File(&'a mut dyn FileBackend),
    Dir(&'a mut dyn DirectoryBackend),
    Symlink(&'a mut dyn SymlinkBackend),
}

/// Lazy access to an inode held locked while observers run.
pub struct LockedInode<'a> {
    inode: &'a mut Inode,
    context: &'a FsContext<'a>,
    cached_attr: Option<FileAttr>,
    path: Option<&'a Path>,
}

impl<'a> LockedInode<'a> {
    /// Creates a view over a locked `inode`.
    pub fn new(
        inode: &'a mut Inode,
        context: &'a FsContext<'a>,
        path: Option<&'a Path>,
    ) -> LockedInode<'a> {
        Self {
            inode,
            context,
            cached_attr: None,
            path,
        }
    }

    /// Creates a view over `inode` pre-populated with its already-fetched
    /// `attr`, avoiding redundant `getattr` backend calls when the core
    /// filesystem already queried attributes.
    pub fn with_attr(
        inode: &'a mut Inode,
        context: &'a FsContext<'a>,
        attr: FileAttr,
        path: Option<&'a Path>,
    ) -> LockedInode<'a> {
        Self {
            inode,
            context,
            cached_attr: Some(attr),
            path,
        }
    }

    pub fn ino(&self) -> InodeId {
        self.inode.id
    }

    pub fn kind(&self) -> FileType {
        self.inode.file_type
    }

    pub fn path(&self) -> Option<&'a Path> {
        self.path
    }

    pub fn uid(&self) -> u32 {
        self.inode.uid
    }

    pub fn gid(&self) -> u32 {
        self.inode.gid
    }

    /// Returns the number of open handles for a file inode, or `0` for
    /// non-file inodes.
    pub fn open_count(&self) -> u32 {
        match &self.inode.inode_kind {
            InodeKind::File { open_count, .. } => *open_count,
            InodeKind::Directory { .. } | InodeKind::Symlink { .. } => 0,
        }
    }

    /// Returns the operation context for calling backend methods while
    /// `backend()` is borrowed.
    pub fn context(&self) -> &'a FsContext<'a> {
        self.context
    }

    /// Fetches full POSIX attributes from the backend, returning the cached
    /// copy if already supplied or previously computed.
    pub fn attr(&mut self) -> VfsResult<FileAttr> {
        if let Some(attr) = self.cached_attr {
            return Ok(attr);
        }
        let attr = self.inode.getattr(self.context)?;
        self.cached_attr = Some(attr);
        Ok(attr)
    }

    /// Returns a mutable reference to the inode's backend.
    pub fn backend(&mut self) -> BackendMut<'_> {
        match &mut self.inode.inode_kind {
            InodeKind::File { backend, .. } => BackendMut::File(backend.as_mut()),
            InodeKind::Directory { backend } => BackendMut::Dir(backend.as_mut()),
            InodeKind::Symlink { backend } => BackendMut::Symlink(backend.as_mut()),
        }
    }
}

/// Ordered registry of [`FsObserver`] implementations attached to a filesystem
/// instance.
#[derive(Default)]
pub struct FsObservers {
    observers: Vec<Arc<dyn FsObserver>>,
}

impl FsObservers {
    /// Creates an observer list invoked in `observers`' registration order.
    pub fn new(observers: Vec<Arc<dyn FsObserver>>) -> Self {
        Self { observers }
    }

    /// Creates an empty observer list.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns `true` if no observers are registered.
    pub fn is_empty(&self) -> bool {
        self.observers.is_empty()
    }

    /// Returns `true` if any registered observer needs paths for `op`.
    pub fn needs_paths(&self, op: &PendingOp<'_>) -> bool {
        self.observers.iter().any(|o| o.needs_paths(op))
    }

    /// Calls every observer in registration order, continuing even after an
    /// error so one failing observer cannot drop another's events. Logs each
    /// error and returns the first one.
    pub fn notify(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        let mut first_err: Option<VfsError> = None;
        for observer in &self.observers {
            if let Err(err) = observer.on_event(event) {
                log::error!("FsObserver failed: {err}");
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}
