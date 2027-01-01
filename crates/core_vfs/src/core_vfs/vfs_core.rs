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

//! Transport-agnostic core virtual filesystem state.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::backends::OpenResult;
use crate::core_vfs::backends::OpendirResult;
use crate::core_vfs::backends::ReaddirCallback;
use crate::core_vfs::clock::Clock;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::error::VfsResultExt;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::fs_observer::FsEvent;
use crate::core_vfs::fs_observer::FsEventKind;
use crate::core_vfs::fs_observer::FsObservers;
use crate::core_vfs::fs_observer::InodeSnapshot;
use crate::core_vfs::fs_observer::LockedInode;
use crate::core_vfs::fs_observer::OpKind;
use crate::core_vfs::fs_observer::PendingOp;
use crate::core_vfs::fs_observer::RenameDestination;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::locking::LockedParentChild;
use crate::core_vfs::locking::LockedRenameTopology;
use crate::core_vfs::locking::lock_for_link;
use crate::core_vfs::locking::lock_for_remove_entry;
use crate::core_vfs::locking::lock_for_rename;
use crate::core_vfs::logical_file_handles::LogicalFileHandles;
use crate::core_vfs::op_context::OpContext;
use crate::core_vfs::types::FileAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::types::RenameFlags;
use crate::core_vfs::types::TimeOrNow;

/// Directory entry attributes together with transport-layer caching policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EntryResult {
    /// Attributes of the resolved or created inode.
    pub attr: FileAttr,
    /// Whether the transport layer may cache the entry's attributes.
    pub can_cache_attr: bool,
    /// Whether the transport layer may cache the directory entry name
    /// mapping.
    pub can_cache_name: bool,
}

/// Outcome of a directory entry lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LookupResult {
    /// Entry exists in the parent directory.
    Found(EntryResult),
    /// Entry does not exist in the parent directory (negative lookup).
    NotFound {
        /// Whether the transport layer may cache the negative lookup result.
        can_cache: bool,
    },
}

/// Inode attributes together with transport-layer caching policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AttrResult {
    /// Attributes of the inode.
    pub attr: FileAttr,
    /// Whether the transport layer may cache these attributes.
    pub can_cache: bool,
}

/// Result returned by [`VfsCore::open`], pairing the assigned logical handle
/// with its backing file descriptor and caching policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenOutcome {
    /// Logical file handle assigned for subsequent operations on this open
    /// file.
    pub fh: FileHandle,
    /// Backing file descriptor returned by the underlying
    /// [`crate::core_vfs::backends::FileBackend`].
    pub fd: FileDescriptor,
    /// Whether the transport layer may cache this file's contents.
    pub can_cache: bool,
}

/// Parent attributes, moved inode, and destination outcome captured while
/// renaming under inode locks.
struct RenameOutcome<'a> {
    src_parent_attr: FileAttr,
    tgt_parent_attr: FileAttr,
    moved: &'a mut Inode,
    destination: RenameDestination,
}

/// Transport-agnostic core virtual filesystem state.
///
/// Owns or shares the runtime, clock, in-memory [`InodeStore`],
/// [`LogicalFileHandles`], immutable [`Extensions`], and registered
/// [`FsObservers`] needed to execute filesystem operations over inode backends.
/// Transport policy (such as FUSE cache TTLs or passthrough) and
/// consumer-specific state live in wrappers composed around `VfsCore`.
pub struct VfsCore {
    runtime: tokio::runtime::Handle,
    clock: Arc<dyn Clock>,
    inode_store: Arc<InodeStore>,
    logical_file_handles: LogicalFileHandles,
    extensions: Arc<Extensions>,
    observers: Arc<FsObservers>,
}

impl VfsCore {
    /// Creates a new [`VfsCore`] from its shared dependencies.
    pub fn new(
        runtime: tokio::runtime::Handle,
        clock: Arc<dyn Clock>,
        inode_store: Arc<InodeStore>,
        extensions: Arc<Extensions>,
        observers: Arc<FsObservers>,
    ) -> Self {
        Self {
            runtime,
            clock,
            inode_store,
            logical_file_handles: LogicalFileHandles::new(),
            extensions,
            observers,
        }
    }

    /// Looks up child `name` in directory `parent`, returning a
    /// [`LookupResult`] indicating whether the entry was found or absent
    /// and how the transport layer may cache the result.
    ///
    /// Resolves `parent`'s path before acquiring inode locks if any observer
    /// requests paths for [`OpKind::Lookup`], then notifies observers with
    /// [`FsEventKind::Lookup`].
    pub fn lookup(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> VfsResult<LookupResult> {
        let parent_path = self.resolve_path_if_needed(op, OpKind::Lookup, parent, None);

        let Some(parent_inode_arc) = self.inode_store.get_inode(parent) else {
            return Err(VfsError::not_found());
        };

        let mut parent_inode = parent_inode_arc.lock().unwrap();
        let backend = parent_inode.try_as_dir_mut()?;
        let context = self.create_context(op);
        let inode_id = backend.lookup(&context, name)?;
        drop(parent_inode);

        let Some(child_ino) = inode_id else {
            let _ = self.notify(
                op,
                FsEventKind::Lookup {
                    parent,
                    parent_path: parent_path.as_deref(),
                    name,
                    child: None,
                },
            );
            return Ok(LookupResult::NotFound { can_cache: true });
        };

        let Some(child_arc) = self.inode_store.get_inode(child_ino) else {
            return Err(VfsError::from_errno(libc::EIO));
        };
        let mut child_guard = child_arc.lock().unwrap();
        let attr = child_guard.getattr(&context)?;

        let _ = self.notify(
            op,
            FsEventKind::Lookup {
                parent,
                parent_path: parent_path.as_deref(),
                name,
                child: Some(LockedInode::with_attr(
                    &mut child_guard,
                    &context,
                    attr,
                    None,
                )),
            },
        );

        Ok(LookupResult::Found(EntryResult {
            attr,
            can_cache_attr: true,
            can_cache_name: true,
        }))
    }

    /// Returns attributes for `ino` together with [`AttrResult`] indicating how
    /// the transport layer may cache them.
    ///
    /// Resolves `ino`'s path before acquiring the inode lock if any observer
    /// requests paths for [`OpKind::Getattr`], then notifies observers with
    /// [`FsEventKind::Getattr`].
    pub fn getattr(&self, op: &OpContext, ino: InodeId) -> VfsResult<AttrResult> {
        let path = self.resolve_path_if_needed(op, OpKind::Getattr, ino, None);

        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode_arc.lock().unwrap();
        let context = self.create_context(op);
        let attr = inode.getattr(&context)?;

        let _ = self.notify(
            op,
            FsEventKind::Getattr {
                inode: LockedInode::with_attr(&mut inode, &context, attr, path.as_deref()),
                attr: &attr,
            },
        );

        Ok(AttrResult {
            attr,
            can_cache: true,
        })
    }

    /// Updates attributes on `ino`, notifies [`FsEventKind::AttrChanged`]
    /// observers, and returns [`AttrResult`] indicating how the transport layer
    /// may cache the updated attributes.
    #[allow(clippy::too_many_arguments)]
    pub fn setattr(
        &self,
        op: &OpContext,
        ino: InodeId,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
    ) -> VfsResult<AttrResult> {
        let context = self.create_context(op);
        let path = self.resolve_path_if_needed(op, OpKind::Setattr, ino, None);

        let now = self.clock.now();
        let atime_update = atime.map(|t| t.resolve(now));
        let mtime_update = mtime.map(|t| t.resolve(now));

        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mode_update = mode.map(|mode| (mode & 0o777) as u16);

        let mut inode = inode_arc.lock().unwrap();

        // Ignore `fh` for non-file inodes since only files track open handles
        // here.
        let file_descriptor = if matches!(inode.inode_kind, InodeKind::File { .. }) {
            match fh {
                Some(fh) => Some(
                    self.logical_file_handles
                        .get_physical_fd_from_logical_fh(fh)
                        .ok_or_else(|| VfsError::from_errno(libc::EBADF))?,
                ),
                None => None,
            }
        } else {
            None
        };

        let attr = inode.setattr(
            &context,
            file_descriptor,
            uid,
            gid,
            size,
            atime_update,
            mtime_update,
            ctime,
            mode_update,
        )?;

        let _ = self.notify(
            op,
            FsEventKind::AttrChanged {
                inode: LockedInode::with_attr(&mut inode, &context, attr, path.as_deref()),
            },
        );

        Ok(AttrResult {
            attr,
            can_cache: true,
        })
    }

    /// Creates a file node named `name` inside `parent` with POSIX `mode`,
    /// notifies [`FsEventKind::Created`] observers, and returns an
    /// [`EntryResult`].
    ///
    /// Resolves `parent`'s path before acquiring inode locks if any observer
    /// requests paths for [`OpKind::Mknod`]. Drops `parent`'s lock before
    /// locking the newly created child to read its attributes and notify
    /// observers.
    pub fn mknod(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
    ) -> VfsResult<EntryResult> {
        self.create_child(
            op,
            OpKind::Mknod,
            parent,
            name,
            None,
            |dir, ctx, child_name| dir.mknod(ctx, child_name, mode),
        )
    }

    /// Creates a subdirectory named `name` inside `parent` with POSIX `mode`,
    /// notifies [`FsEventKind::Created`] observers, and returns an
    /// [`EntryResult`].
    ///
    /// Resolves `parent`'s path before acquiring inode locks if any observer
    /// requests paths for [`OpKind::Mkdir`]. Drops `parent`'s lock before
    /// locking the newly created child to read its attributes and notify
    /// observers.
    pub fn mkdir(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
    ) -> VfsResult<EntryResult> {
        self.create_child(
            op,
            OpKind::Mkdir,
            parent,
            name,
            None,
            |dir, ctx, child_name| dir.mkdir(ctx, child_name, mode),
        )
    }

    /// Creates a symbolic link named `link_name` inside `parent` pointing to
    /// `target`, notifies [`FsEventKind::Created`] observers with
    /// `symlink_target`, and returns an [`EntryResult`].
    ///
    /// Resolves `parent`'s path before acquiring inode locks if any observer
    /// requests paths for [`OpKind::Symlink`]. Returns `EEXIST` if `link_name`
    /// already exists in `parent`.
    pub fn symlink(
        &self,
        op: &OpContext,
        parent: InodeId,
        link_name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<EntryResult> {
        self.create_child(
            op,
            OpKind::Symlink,
            parent,
            link_name,
            Some(target),
            |dir, ctx, name| {
                if dir.lookup(ctx, name)?.is_some() {
                    return Err(VfsError::from_errno(libc::EEXIST));
                }
                dir.symlink(ctx, name, target)
            },
        )
    }

    /// Removes entry `name` from directory `parent` and notifies
    /// [`FsEventKind::Removed`] observers.
    ///
    /// Resolves `parent`'s path before acquiring inode locks if any observer
    /// requests paths for [`OpKind::Unlink`]. Returns `EISDIR` if `name` refers
    /// to a directory.
    pub fn unlink(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> VfsResult<()> {
        self.remove_entry(op, OpKind::Unlink, parent, name, |_ctx, child| {
            if child.is_dir() {
                return Err(VfsError::from_errno(libc::EISDIR));
            }
            Ok(())
        })
    }

    /// Removes empty subdirectory `name` from directory `parent` and notifies
    /// [`FsEventKind::Removed`] observers.
    ///
    /// Resolves `parent`'s path before acquiring inode locks if any observer
    /// requests paths for [`OpKind::Rmdir`]. Returns `ENOTDIR` if `name` is not
    /// a directory, or `ENOTEMPTY` if the subdirectory is non-empty.
    pub fn rmdir(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> VfsResult<()> {
        self.remove_entry(op, OpKind::Rmdir, parent, name, |ctx, child| {
            let target_dir = child.try_as_dir_mut()?;
            if !target_dir.is_empty(ctx)? {
                return Err(VfsError::from_errno(libc::ENOTEMPTY));
            }
            Ok(())
        })
    }

    /// Renames `parent/name` to `newparent/newname` according to `flags` and
    /// notifies [`FsEventKind::Renamed`] observers.
    ///
    /// Resolves source and target parent directory paths before acquiring
    /// ordered rename locks if any observer requests paths for
    /// [`OpKind::Rename`].
    ///
    /// # Errors
    ///
    /// - `EXDEV` if `parent` and `newparent` belong to different partitions.
    /// - `ENOENT` if either parent or the source entry is missing, or if
    ///   `RenameFlags::EXCHANGE` is set with a missing target.
    /// - `ENOTDIR` if either parent is not a directory, or if a directory would
    ///   replace a non-directory.
    /// - `EISDIR` if a non-directory would replace a directory.
    /// - `ENOTEMPTY` if the directory to replace is not empty. The kernel
    ///   leaves this check to the filesystem.
    /// - `EEXIST` if `RenameFlags::NOREPLACE` is set and the target exists,
    ///   including another name of the source inode.
    /// - `EINVAL` for `.` entries, moving a directory directly into itself, or
    ///   exchanging an entry with its own parent. Moving an entry onto its own
    ///   parent is `EEXIST` with `RenameFlags::NOREPLACE`, else `ENOTEMPTY`.
    ///
    /// TODO: Enforce the remaining POSIX `rename` checks:
    /// - reject moving a directory into a deeper descendant (`EINVAL`, which
    ///   would create a detached parent cycle; `IntoSelf` only catches the
    ///   direct-child case),
    /// - reject combining `RenameFlags::NOREPLACE` with `RenameFlags::EXCHANGE`
    ///   (`EINVAL`).
    ///
    /// Both are enforced by the OS VFS layer for mounted callers
    /// today, but not for direct callers.
    pub fn rename(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        newparent: InodeId,
        newname: &OsStr,
        flags: RenameFlags,
    ) -> VfsResult<()> {
        if !self.inode_store.same_partition(parent, newparent) {
            return Err(VfsError::from_errno(libc::EXDEV));
        }

        let src_dir_path = self.resolve_path_if_needed(op, OpKind::Rename, parent, None);
        let dst_dir_path = if parent == newparent {
            src_dir_path.clone()
        } else if src_dir_path.is_some() {
            self.resolve_path_if_needed(op, OpKind::Rename, newparent, None)
        } else {
            None
        };

        // TODO: notice that operations like `add_child` and `remove_child` can
        // return an error, breaking atomicity of the rename operation. It
        // should be fine for now since the only thing that can fail here is a
        // lazy materialization, which we expect to have already happened. It
        // would still be nice to avoid breaking atomicity more robustly.
        let context = self.create_context(op);
        let mut topology = lock_for_rename(&context, parent, name, newparent, newname)?;

        let is_exchange = flags.contains(RenameFlags::EXCHANGE);
        let is_no_replace = flags.contains(RenameFlags::NOREPLACE);

        let outcome = match &mut topology {
            LockedRenameTopology::SameDirectory(LockedParentChild {
                parent: p,
                child: src_child,
            }) => {
                if is_exchange {
                    return Err(VfsError::not_found());
                }

                let dir = p.try_as_dir_mut()?;
                dir.remove_child(&context, name)?;
                dir.add_child(
                    &context,
                    newname.to_owned(),
                    src_child.id,
                    src_child.file_type,
                )?;
                let parent_attr = self.set_ctime_mtime(&context, p, TimeOrNow::Now)?;
                RenameOutcome {
                    src_parent_attr: parent_attr,
                    tgt_parent_attr: parent_attr,
                    moved: src_child,
                    destination: RenameDestination::Vacant,
                }
            }

            LockedRenameTopology::SameDirectoryOverwrite {
                parent: p,
                src_child,
                tgt_child,
            } => {
                if is_no_replace {
                    return Err(VfsError::from_errno(libc::EEXIST));
                }
                if !is_exchange {
                    check_replaceable(&context, src_child, tgt_child)?;
                }

                let dir = p.try_as_dir_mut()?;
                dir.remove_child(&context, name)?;
                dir.remove_child(&context, newname)?;
                dir.add_child(
                    &context,
                    newname.to_owned(),
                    src_child.id,
                    src_child.file_type,
                )?;

                if is_exchange {
                    dir.add_child(&context, name.to_owned(), tgt_child.id, tgt_child.file_type)?;
                } else {
                    tgt_child.add_remove_parent(None, Some(newparent));
                }
                let destination = if is_exchange {
                    RenameDestination::Exchanged { ino: tgt_child.id }
                } else {
                    RenameDestination::Overwritten {
                        ino: tgt_child.id,
                        was_last_link: tgt_child.parents.is_empty(),
                    }
                };
                let parent_attr = self.set_ctime_mtime(&context, p, TimeOrNow::Now)?;
                RenameOutcome {
                    src_parent_attr: parent_attr,
                    tgt_parent_attr: parent_attr,
                    moved: src_child,
                    destination,
                }
            }

            LockedRenameTopology::Distinct {
                src_parent,
                tgt_parent,
                src_child,
            } => {
                if is_exchange {
                    return Err(VfsError::not_found());
                }

                let src_dir = src_parent.try_as_dir_mut()?;
                let tgt_dir = tgt_parent.try_as_dir_mut()?;

                src_dir.remove_child(&context, name)?;
                tgt_dir.add_child(
                    &context,
                    newname.to_owned(),
                    src_child.id,
                    src_child.file_type,
                )?;
                src_child.add_remove_parent(Some(newparent), Some(parent));

                let now = self.clock.now();
                let src_parent_attr =
                    self.set_ctime_mtime(&context, src_parent, TimeOrNow::SpecificTime(now))?;
                let tgt_parent_attr =
                    self.set_ctime_mtime(&context, tgt_parent, TimeOrNow::SpecificTime(now))?;
                RenameOutcome {
                    src_parent_attr,
                    tgt_parent_attr,
                    moved: src_child,
                    destination: RenameDestination::Vacant,
                }
            }

            LockedRenameTopology::DistinctOverwrite {
                src_parent,
                tgt_parent,
                src_child,
                tgt_child,
            } => {
                if is_no_replace {
                    return Err(VfsError::from_errno(libc::EEXIST));
                }
                if !is_exchange {
                    check_replaceable(&context, src_child, tgt_child)?;
                }

                let src_dir = src_parent.try_as_dir_mut()?;
                let tgt_dir = tgt_parent.try_as_dir_mut()?;

                src_dir.remove_child(&context, name)?;
                tgt_dir.remove_child(&context, newname)?;
                tgt_dir.add_child(
                    &context,
                    newname.to_owned(),
                    src_child.id,
                    src_child.file_type,
                )?;

                src_child.add_remove_parent(Some(newparent), Some(parent));

                if is_exchange {
                    src_dir.add_child(
                        &context,
                        name.to_owned(),
                        tgt_child.id,
                        tgt_child.file_type,
                    )?;
                    tgt_child.add_remove_parent(Some(parent), Some(newparent));
                } else {
                    tgt_child.add_remove_parent(None, Some(newparent));
                }
                let destination = if is_exchange {
                    RenameDestination::Exchanged { ino: tgt_child.id }
                } else {
                    RenameDestination::Overwritten {
                        ino: tgt_child.id,
                        was_last_link: tgt_child.parents.is_empty(),
                    }
                };
                let now = self.clock.now();
                let src_parent_attr =
                    self.set_ctime_mtime(&context, src_parent, TimeOrNow::SpecificTime(now))?;
                let tgt_parent_attr =
                    self.set_ctime_mtime(&context, tgt_parent, TimeOrNow::SpecificTime(now))?;
                RenameOutcome {
                    src_parent_attr,
                    tgt_parent_attr,
                    moved: src_child,
                    destination,
                }
            }

            LockedRenameTopology::NoOp {
                src_parent,
                tgt_parent,
                child,
            } => {
                if is_no_replace {
                    return Err(VfsError::from_errno(libc::EEXIST));
                }
                let src_parent_attr = src_parent.getattr(&context)?;
                let tgt_parent_attr = tgt_parent
                    .as_mut()
                    .map(|tgt| tgt.getattr(&context))
                    .transpose()?
                    .unwrap_or(src_parent_attr);
                RenameOutcome {
                    src_parent_attr,
                    tgt_parent_attr,
                    moved: child,
                    destination: RenameDestination::NoOp,
                }
            }

            LockedRenameTopology::IntoSelf { .. } => {
                return Err(VfsError::from_errno(libc::EINVAL));
            }

            // As Linux.
            LockedRenameTopology::RenameToParent { .. } => {
                return Err(VfsError::from_errno(if is_no_replace {
                    libc::EEXIST
                } else if is_exchange {
                    libc::EINVAL
                } else {
                    libc::ENOTEMPTY
                }));
            }
        };

        let from = InodeSnapshot {
            ino: parent,
            attr: outcome.src_parent_attr,
            path: src_dir_path.as_deref(),
        };
        let to = InodeSnapshot {
            ino: newparent,
            attr: outcome.tgt_parent_attr,
            path: dst_dir_path.as_deref(),
        };
        let _ = self.notify(
            op,
            FsEventKind::Renamed {
                from: &from,
                from_name: name,
                to: &to,
                to_name: newname,
                moved: LockedInode::new(outcome.moved, &context, None),
                destination: outcome.destination,
            },
        );

        Ok(())
    }

    /// Creates a hard link `newparent/newname` pointing to existing inode `ino`
    /// and notifies [`FsEventKind::Linked`] observers before returning an
    /// [`EntryResult`].
    ///
    /// Resolves `newparent`'s path before acquiring inode locks if any observer
    /// requests paths for [`OpKind::Link`].
    ///
    /// # Errors
    ///
    /// - `EXDEV` if `ino` and `newparent` belong to different partitions.
    /// - `ENOENT` if `ino` or `newparent` does not exist.
    /// - `ENOTDIR` if `newparent` is not a directory.
    /// - `EEXIST` if `newname` already exists in `newparent`.
    /// - `EPERM` if `ino` is a directory.
    pub fn link(
        &self,
        op: &OpContext,
        ino: InodeId,
        newparent: InodeId,
        newname: &OsStr,
    ) -> VfsResult<EntryResult> {
        if !self.inode_store.same_partition(ino, newparent) {
            return Err(VfsError::from_errno(libc::EXDEV));
        }

        let parent_path = self.resolve_path_if_needed(op, OpKind::Link, newparent, None);

        let context = self.create_context(op);
        let mut topology = lock_for_link(&context, ino, newparent)?;

        let parent_dir = topology.parent.try_as_dir_mut()?;
        if parent_dir.lookup(&context, newname)?.is_some() {
            return Err(VfsError::already_exists(format!(
                "Entry '{}' already exists",
                newname.to_string_lossy()
            )));
        }
        if topology.child.is_dir() {
            return Err(VfsError::from_errno(libc::EPERM));
        }

        parent_dir.add_child(&context, newname.to_owned(), ino, topology.child.file_type)?;
        topology.child.add_remove_parent(Some(newparent), None);
        let parent_attr = self.set_ctime_mtime(&context, &mut topology.parent, TimeOrNow::Now)?;

        let parent_snap = InodeSnapshot {
            ino: newparent,
            attr: parent_attr,
            path: parent_path.as_deref(),
        };
        // Notify before `getattr` so a `getattr` failure after mutating the
        // tree cannot leave memory and observers out of sync.
        let _ = self.notify(
            op,
            FsEventKind::Linked {
                parent: &parent_snap,
                name: newname,
                inode: LockedInode::new(&mut topology.child, &context, None),
            },
        );
        let attr = topology.child.getattr(&context)?;

        Ok(EntryResult {
            attr,
            can_cache_attr: true,
            can_cache_name: true,
        })
    }

    /// Opens file `ino` with `flags`, assigns a logical file handle, increments
    /// `open_count`, and notifies [`FsEventKind::Open`] observers before
    /// returning [`OpenOutcome`].
    pub fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<OpenOutcome> {
        let path = self.resolve_path_if_needed(op, OpKind::Open, ino, None);

        let Some(inode) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode.lock().unwrap();
        let context = self.create_context(op);
        let (logical_fh, physical_fd, can_cache) = {
            let InodeKind::File {
                backend,
                open_count,
            } = &mut inode.inode_kind
            else {
                return Err(VfsError::from_errno(libc::EISDIR));
            };

            let OpenResult {
                fd: physical_fd,
                can_cache,
            } = backend.open(&context, flags)?;

            if let FileDescriptor::NativeHandle(h) = physical_fd
                && h.as_u64() == 0
            {
                // Native handle should never be 0, otherwise it will be
                // interpreted stateless.
                let _ = backend.release(&context, FileDescriptor::NativeHandle(h));
                return Err(VfsError::from_errno(libc::EINVAL));
            }

            let logical_fh = self.logical_file_handles.next_logical_file_handle_id();
            self.logical_file_handles
                .add_mapping_from_logical_fh_to_physical_fd(logical_fh, physical_fd.clone());

            *open_count = open_count.saturating_add(1);

            (logical_fh, physical_fd, can_cache)
        };

        // Notify observers before returning so the transport cannot reply and
        // receive a fast `release` before an observer registers handle state.
        let _ = self.notify(
            op,
            FsEventKind::Open {
                inode: LockedInode::new(&mut inode, &context, path.as_deref()),
                flags,
                fh: logical_fh,
            },
        );

        Ok(OpenOutcome {
            fh: logical_fh,
            fd: physical_fd,
            can_cache,
        })
    }

    /// Reads up to `size` bytes from file `ino` starting at `offset` via
    /// logical handle `fh`.
    pub fn read(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> VfsResult<Vec<u8>> {
        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let offset = offset as i64;
        let mut inode = inode_arc.lock().unwrap();

        let context = self.create_context(op);
        match &mut inode.inode_kind {
            InodeKind::File { backend, .. } => {
                let Some(file_descriptor) = self
                    .logical_file_handles
                    .get_physical_fd_from_logical_fh(fh)
                else {
                    return Err(VfsError::from_errno(libc::EINVAL));
                };
                let mut buffer = vec![0; size as usize];
                let bytes_read =
                    backend.read(&context, Some(file_descriptor), offset, &mut buffer)?;
                buffer.truncate(bytes_read);
                Ok(buffer)
            }
            InodeKind::Directory { .. } => Err(VfsError::from_errno(libc::EISDIR)),
            _ => Err(VfsError::from_errno(libc::EINVAL)),
        }
    }

    /// Writes `data` to file `ino` starting at `offset` via logical handle
    /// `fh`, returning the byte count written.
    pub fn write(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let Ok(offset) = i64::try_from(offset) else {
            return Err(VfsError::from_errno(libc::EINVAL));
        };

        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode_arc.lock().unwrap();
        let context = self.create_context(op);
        match &mut inode.inode_kind {
            InodeKind::File { backend, .. } => {
                let Some(file_descriptor) = self
                    .logical_file_handles
                    .get_physical_fd_from_logical_fh(fh)
                else {
                    return Err(VfsError::from_errno(libc::EINVAL));
                };
                backend.write(&context, Some(file_descriptor), offset, data)
            }
            _ => Err(VfsError::from_errno(libc::EINVAL)),
        }
    }

    /// Releases logical handle `fh` on file `ino`, decrements `open_count`,
    /// closes the backing descriptor, and notifies [`FsEventKind::Release`]
    /// observers.
    pub fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        let path = self.resolve_path_if_needed(op, OpKind::Release, ino, Some(fh));

        let Some(inode) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode.lock().unwrap();
        let context = self.create_context(op);
        {
            let InodeKind::File {
                backend,
                open_count,
            } = &mut inode.inode_kind
            else {
                return Err(VfsError::from_errno(libc::EISDIR));
            };

            let Some(file_descriptor) = self.logical_file_handles.remove_mapping_for_logical_fh(fh)
            else {
                return Err(VfsError::from_errno(libc::EINVAL));
            };
            *open_count = open_count.saturating_sub(1);
            backend
                .release(&context, file_descriptor)
                .context("failed to release backing file")?;
        }

        let _ = self.notify(
            op,
            FsEventKind::Release {
                inode: LockedInode::new(&mut inode, &context, path.as_deref()),
                fh,
            },
        );

        Ok(())
    }

    /// Manipulates allocated disk space for file `ino` over `[offset,
    /// offset + length)` via logical handle `fh`.
    pub fn fallocate(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> VfsResult<()> {
        let Some(file_descriptor) = self
            .logical_file_handles
            .get_physical_fd_from_logical_fh(fh)
        else {
            return Err(VfsError::from_errno(libc::EINVAL));
        };

        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode_arc.lock().unwrap();
        let InodeKind::File { backend, .. } = &mut inode.inode_kind else {
            return Err(VfsError::from_errno(libc::EISDIR));
        };

        let context = self.create_context(op);
        backend.fallocate(&context, file_descriptor, offset, length, mode)
    }

    /// Opens directory `ino` with `flags` and notifies [`FsEventKind::Opendir`]
    /// observers.
    pub fn opendir(
        &self,
        op: &OpContext,
        ino: InodeId,
        flags: OpenFlags,
    ) -> VfsResult<OpendirResult> {
        let path = self.resolve_path_if_needed(op, OpKind::Opendir, ino, None);

        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode_arc.lock().unwrap();
        let context = self.create_context(op);
        let opendir_result = inode.try_as_dir_mut()?.opendir(&context, flags)?;

        let _ = self.notify(
            op,
            FsEventKind::Opendir {
                inode: LockedInode::new(&mut inode, &context, path.as_deref()),
            },
        );

        Ok(opendir_result)
    }

    /// Streams directory entries for `ino` starting at `offset` into `reply`.
    ///
    /// `op` carries the caller's [`crate::core_vfs::user_context::UserContext`]
    /// and [`crate::core_vfs::op_context::OpOrigin`] for future observer
    /// coordination (such as echo suppression or cache invalidation filtering).
    ///
    /// Returns `NotFound` (`ENOENT`) if `ino` does not exist, or `ENOTDIR` if
    /// `ino` is not a directory.
    pub fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode_arc.lock().unwrap();
        let parent_ino = inode.parents.first().copied().unwrap_or(InodeId::INVALID);
        let backend = inode.try_as_dir_mut()?;
        let context = self.create_context(op);
        backend.readdir(&context, fh, parent_ino, offset, reply)
    }

    /// Releases an open directory handle `fh` on `ino`.
    pub fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode_arc.lock().unwrap();
        let backend = inode.try_as_dir_mut()?;
        let context = self.create_context(op);
        backend.releasedir(&context, fh)
    }

    /// Reads the target of symbolic link `ino` and notifies
    /// [`FsEventKind::Readlink`] observers after releasing the inode lock.
    pub fn readlink(&self, op: &OpContext, ino: InodeId) -> VfsResult<OsString> {
        let path = self.resolve_path_if_needed(op, OpKind::Readlink, ino, None);

        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let inode = inode_arc.lock().unwrap();
        let InodeKind::Symlink { backend } = &inode.inode_kind else {
            return Err(VfsError::invalid_argument("inode is not a symlink"));
        };

        let target = backend.readlink()?;
        drop(inode);

        let _ = self.notify(
            op,
            FsEventKind::Readlink {
                inode: ino,
                path: path.as_deref(),
            },
        );

        Ok(target)
    }

    /// Returns the value of extended attribute `name` for `ino`.
    ///
    /// Does not emit an observer event.
    ///
    /// # Errors
    ///
    /// - `NotFound` (`ENOENT`) if `ino` does not exist.
    /// - `ENODATA` if the attribute is not present or unsupported.
    /// - Any error returned by the underlying backend's `getxattr`.
    pub fn getxattr(&self, op: &OpContext, ino: InodeId, name: &OsStr) -> VfsResult<Vec<u8>> {
        let Some(inode_arc) = self.inode_store.get_inode(ino) else {
            return Err(VfsError::not_found());
        };

        let mut inode = inode_arc.lock().unwrap();
        let context = self.create_context(op);
        inode.getxattr(&context, name)
    }

    /// Flushes observer state for directory `ino`, propagating the first
    /// observer error back to the caller.
    ///
    /// Delegates directly to [`Self::fsync`], so observers cannot distinguish
    /// `fsyncdir` from `fsync`. See [`Self::fsync`] for the full contract.
    pub fn fsyncdir(&self, op: &OpContext, ino: InodeId, datasync: bool) -> VfsResult<()> {
        self.fsync(op, ino, datasync)
    }

    /// Dispatches [`FsEventKind::Fsync`] to registered observers and propagates
    /// the first observer error back to the caller.
    ///
    /// This only notifies observers and never calls into the file backend, so
    /// backing file data is not flushed here. It does not check whether `ino`
    /// exists, succeeds immediately as a no-op when no observers are
    /// registered, and is shared verbatim by [`Self::fsyncdir`] (observers
    /// cannot distinguish `fsync` from `fsyncdir`).
    pub fn fsync(&self, op: &OpContext, ino: InodeId, datasync: bool) -> VfsResult<()> {
        self.notify(
            op,
            FsEventKind::Fsync {
                inode: ino,
                datasync,
            },
        )
    }

    /// Resolves all absolute paths from [`InodeId::ROOT`] to `ino` by walking
    /// parent links.
    pub fn get_full_paths(&self, op: &OpContext, ino: InodeId) -> VfsResult<Vec<PathBuf>> {
        if ino == InodeId::ROOT {
            return Ok(vec![PathBuf::from("/")]);
        }

        let context = self.create_context(op);
        let mut final_paths = Vec::new();
        let mut worklist = vec![(ino, Vec::<OsString>::new(), 0)];

        while let Some((current_ino, mut components, depth)) = worklist.pop() {
            if depth > 1024 {
                return Err(VfsError::invalid_argument(
                    "Max directory depth exceeded during path lookup",
                ));
            }

            if current_ino == InodeId::ROOT {
                components.reverse();
                let mut path = PathBuf::from("/");
                for comp in components {
                    path.push(comp);
                }
                final_paths.push(path);
                continue;
            }

            let inode_arc = self
                .inode_store
                .get_inode(current_ino)
                .ok_or_else(VfsError::not_found)?;

            let parents = {
                let inode = inode_arc.lock().unwrap();
                inode.parents.clone()
            };

            if parents.is_empty() {
                continue;
            }

            let parents_len = parents.len();
            for (i, parent_ino) in parents.into_iter().enumerate() {
                let parent_arc = self
                    .inode_store
                    .get_inode(parent_ino)
                    .ok_or_else(VfsError::not_found)?;

                let name = {
                    let mut parent_inode = parent_arc.lock().unwrap();
                    let parent_dir = parent_inode.try_as_dir_mut()?;
                    parent_dir.find_name_by_inode(&context, current_ino)?
                };

                if let Some(name) = name {
                    let mut new_components = if i == parents_len - 1 {
                        std::mem::take(&mut components)
                    } else {
                        components.clone()
                    };
                    new_components.push(name);
                    worklist.push((parent_ino, new_components, depth + 1));
                } else {
                    return Err(VfsError::not_found_with_message(format!(
                        "Child inode {current_ino} not found in parent {parent_ino}"
                    )));
                }
            }
        }

        Ok(final_paths)
    }

    /// Resolves a primary path for `ino` if any registered [`FsObserver`]
    /// requests paths for `kind`.
    ///
    /// Queries [`FsObservers::needs_paths`] and walks parent links when
    /// needed; callers must invoke this before acquiring any inode locks.
    pub fn resolve_path_if_needed(
        &self,
        op: &OpContext,
        kind: OpKind,
        ino: InodeId,
        fh: Option<FileHandle>,
    ) -> Option<PathBuf> {
        if !self.observers.needs_paths(&PendingOp {
            caller: &op.user,
            origin: op.origin,
            kind,
            fh,
        }) {
            return None;
        }
        let path = match self.get_full_paths(op, ino) {
            Ok(paths) => paths
                .into_iter()
                .next()
                .unwrap_or_else(|| PathBuf::from("/")),
            Err(e) => {
                log::error!("Failed to resolve path for ino {ino}: {e}");
                PathBuf::from("/")
            }
        };
        Some(path)
    }

    /// Builds a per-operation [`FsContext`] from `op`.
    pub fn create_context(&self, op: &OpContext) -> FsContext<'_> {
        FsContext {
            user_context: op.user,
            origin: op.origin,
            inode_store: self.inode_store.as_ref(),
            clock: self.clock.as_ref(),
            extensions: self.extensions.as_ref(),
            rt: &self.runtime,
        }
    }

    fn notify<'a>(&self, op: &'a OpContext, kind: FsEventKind<'a>) -> VfsResult<()> {
        self.observers.notify(&mut FsEvent {
            caller: &op.user,
            origin: op.origin,
            kind,
        })
    }

    fn create_child<F>(
        &self,
        op: &OpContext,
        op_kind: OpKind,
        parent: InodeId,
        name: &OsStr,
        symlink_target: Option<&OsStr>,
        create: F,
    ) -> VfsResult<EntryResult>
    where
        F: FnOnce(&mut dyn DirectoryBackend, &FsContext<'_>, &OsStr) -> VfsResult<InodeId>,
    {
        let parent_path = self.resolve_path_if_needed(op, op_kind, parent, None);

        let parent_inode_arc = self
            .inode_store
            .get_inode(parent)
            .ok_or_else(VfsError::not_found)?;
        let mut parent_inode = parent_inode_arc.lock().unwrap();
        let is_detached = parent != InodeId::ROOT && parent_inode.parents.is_empty();
        let directory_backend = parent_inode.try_as_dir_mut()?;
        // A rename or `rmdir` removed the directory after the caller found it.
        // TODO: refuse `link` and `rename` into such a directory too.
        if is_detached {
            return Err(VfsError::not_found());
        }

        let context = self.create_context(op);
        let new_inode_id = create(directory_backend, &context, name)?;

        let parent_attr = self.set_ctime_mtime(&context, &mut parent_inode, TimeOrNow::Now)?;
        let parent_snap = InodeSnapshot {
            ino: parent,
            attr: parent_attr,
            path: parent_path.as_deref(),
        };
        drop(parent_inode);

        let child_arc = self
            .inode_store
            .get_inode(new_inode_id)
            .ok_or_else(|| VfsError::from_errno(libc::EIO))?;
        let mut child_guard = child_arc.lock().unwrap();
        let attr = child_guard.getattr(&context)?;

        let _ = self.notify(
            op,
            FsEventKind::Created {
                parent: &parent_snap,
                name,
                child: LockedInode::with_attr(&mut child_guard, &context, attr, None),
                symlink_target,
            },
        );

        Ok(EntryResult {
            attr,
            can_cache_attr: true,
            can_cache_name: true,
        })
    }

    fn remove_entry<F>(
        &self,
        op: &OpContext,
        op_kind: OpKind,
        parent: InodeId,
        name: &OsStr,
        validate_child: F,
    ) -> VfsResult<()>
    where
        F: FnOnce(&FsContext<'_>, &mut Inode) -> VfsResult<()>,
    {
        let parent_path = self.resolve_path_if_needed(op, op_kind, parent, None);

        let context = self.create_context(op);
        let mut topology = lock_for_remove_entry(&context, parent, name)?;

        validate_child(&context, &mut topology.child)?;

        let parent_dir = topology.parent.try_as_dir_mut()?;
        parent_dir.remove_child(&context, name)?;
        topology.child.add_remove_parent(None, Some(parent));
        let parent_attr = self.set_ctime_mtime(&context, &mut topology.parent, TimeOrNow::Now)?;

        let last_link = topology.child.parents.is_empty();
        // TODO: Evict unreferenced inodes from `inode_store` once `last_link`
        // is true and no open handles or kernel lookup references remain.
        let parent_snap = InodeSnapshot {
            ino: parent,
            attr: parent_attr,
            path: parent_path.as_deref(),
        };
        let _ = self.notify(
            op,
            FsEventKind::Removed {
                parent: &parent_snap,
                name,
                child: LockedInode::new(&mut topology.child, &context, None),
                last_link,
            },
        );

        Ok(())
    }

    fn set_ctime_mtime(
        &self,
        context: &FsContext<'_>,
        inode: &mut Inode,
        time_or_now: TimeOrNow,
    ) -> VfsResult<FileAttr> {
        let new_time = time_or_now.resolve(self.clock.now());
        inode.setattr(
            context,
            None,
            None,
            None,
            None,
            None,
            Some(new_time),
            Some(new_time),
            None,
        )
    }
}

/// Checks that `source` may replace `target` in a rename without `EXCHANGE`.
/// Runs before the rename changes anything, so an error leaves the tree as it
/// was. The caller holds both inode locks; `is_empty` may load the listing of
/// a directory backend that has not loaded it yet.
fn check_replaceable(context: &FsContext<'_>, source: &Inode, target: &mut Inode) -> VfsResult<()> {
    let errno = match (source.is_dir(), target.is_dir()) {
        (false, true) => libc::EISDIR,
        (true, false) => libc::ENOTDIR,
        (true, true) if !target.try_as_dir_mut()?.is_empty(context)? => libc::ENOTEMPTY,
        _ => return Ok(()),
    };
    Err(VfsError::from_errno(errno))
}
