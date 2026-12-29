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

//! The concrete [`Filesystem`] (README, "vfs_core"). Owner: package A3.
//!
//! `VfsCore` owns the [`InodeStore`] and the handle tables and dispatches
//! every call to the store and the node backends:
//!
//! * rename by [`LockedRenameTopology`] through `lock_for_rename`, with
//!   `RENAME_NOREPLACE` and `RENAME_EXCHANGE`; unlink and rmdir through
//!   `lock_for_remove_entry`; `link` through `lock_for_link`, where the new
//!   parent's backend decides (`DirectoryBackend::link_child`, `EPERM` by
//!   default) and vfs_core adds the parent link, so `nlink` counts names;
//! * parent links (`Inode::add_remove_parent`) kept consistent with the
//!   directories' entries, which the backends do not do themselves;
//! * errnos that `VfsErrorKind` maps lossily (`ENOTDIR`, `EISDIR`, `ENOTEMPTY`)
//!   built with `VfsError::with_errno`;
//! * kernel invalidations sent only after the store lock is released.
//!
//! **Release runs on the last close.** Every open gets its own kernel
//! handle, but a file backend's `release` runs once per inode: when the last
//! open handle of that inode closes, with that last handle's descriptor
//! (README, `PassthroughData`: `open_count`). That is enough while every
//! backend returns `FileDescriptor::Stateless`. A backend that hands each
//! open its own descriptor would never see the earlier ones released. A
//! backend that offers a backing file (`FileBackend::backing_file`) relies on
//! this the other way round: the kernel writes to that file until the inode's
//! last handle is released, so its `release` is the moment nothing can write
//! behind its back any more.
//!
//! **Two handle tables.** Files and directories each get a
//! `LogicalFileHandles` table (README: `next_directory_handle_id`); a
//! directory's entry stores the backend's directory handle as
//! `FileDescriptor::NativeHandle`.
//!
//! It registers its [`InodeAllocator`] in the [`Extensions`] it hands to
//! backends, so hydrators can number the children they create.
//!
//! [`Filesystem`]: crate::filesystem::Filesystem
//! [`LockedRenameTopology`]: crate::locking::LockedRenameTopology
//! [`InodeAllocator`]: crate::inode_store::InodeAllocator
//! [`Extensions`]: crate::extensions::Extensions

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::backends::DirectoryBackend;
use crate::backends::FileBackend;
use crate::backends::FileDescriptor;
use crate::backends::NewChild;
use crate::backends::OpenResult;
use crate::backends::OpendirResult;
use crate::backends::ReaddirCallback;
use crate::clock::Clock;
use crate::error::VfsError;
use crate::error::VfsErrorKind;
use crate::error::VfsResult;
use crate::extensions::Extensions;
use crate::extensions::ExtensionsBuilder;
use crate::filesystem::BackingFile;
use crate::filesystem::FileAttr;
use crate::filesystem::Filesystem;
use crate::filesystem::InvalidationNotifier;
use crate::filesystem::OffersBackingFiles;
use crate::filesystem::Opened;
use crate::filesystem::SetAttrRequest;
use crate::filesystem::StatFs;
use crate::filesystem::link_not_permitted;
use crate::fs_context::FsContext;
use crate::inode::Inode;
use crate::inode::InodeKind;
use crate::inode_store::InodeStore;
use crate::locking::LockedInodes;
use crate::locking::LockedRemoveEntry;
use crate::locking::LockedRename;
use crate::locking::LockedRenameTopology;
use crate::locking::lock_for_link;
use crate::locking::lock_for_lookup;
use crate::locking::lock_for_remove_entry;
use crate::locking::lock_for_rename;
use crate::locking::lock_inode;
use crate::logical_file_handles::LogicalFileHandles;
use crate::types::FileHandle;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::types::OpenFlags;
use crate::types::RenameFlags;
use crate::user_context::UserContext;

/// The filesystem over one inode store.
pub struct VfsCore {
    store: InodeStore,
    extensions: Extensions,
    clock: Arc<dyn Clock>,
    rt: tokio::runtime::Handle,
    /// Kernel file handles of open files.
    file_handles: LogicalFileHandles,
    /// Kernel file handles of open directories, mapped to the backend's
    /// directory handle as `FileDescriptor::NativeHandle`.
    directory_handles: LogicalFileHandles,
    notifier: RwLock<Option<Arc<dyn InvalidationNotifier>>>,
    /// `lookup` calls so far, so tests can tell a kernel-cached entry from
    /// one the kernel asked for again.
    lookups: AtomicU64,
}

impl VfsCore {
    /// A filesystem whose root directory is `root`, owned by `owner`.
    /// `extensions` carries the product's injections (for jjfsd, its
    /// `CasClient`); `VfsCore` adds its inode allocator before building it.
    /// `rt` must be a multi-thread runtime (see `FsContext::block_on`).
    pub fn new(
        root: Box<dyn DirectoryBackend>,
        owner: UserContext,
        extensions: ExtensionsBuilder,
        clock: Arc<dyn Clock>,
        rt: tokio::runtime::Handle,
    ) -> Self {
        let root = Inode::new(
            INodeNo::ROOT,
            None,
            &owner,
            InodeKind::Directory { backend: root },
        );
        let store = InodeStore::new(root, owner);
        let extensions = extensions.with(store.allocator().clone()).build();
        Self {
            store,
            extensions,
            clock,
            rt,
            file_handles: LogicalFileHandles::new(),
            directory_handles: LogicalFileHandles::new(),
            notifier: RwLock::new(None),
            lookups: AtomicU64::new(0),
        }
    }

    /// How many `lookup` calls reached this filesystem, for tests that
    /// check what the kernel answered from its own cache.
    #[doc(hidden)]
    pub fn lookup_count(&self) -> u64 {
        self.lookups.load(Ordering::Relaxed)
    }

    /// The inode store, for jjfsd's snapshot walk and checkout.
    pub fn store(&self) -> &InodeStore {
        &self.store
    }

    /// Creates the entry `name` in `parent` through `make`, which gets the
    /// parent's backend and the new inode number, and registers the new
    /// inode, owned by the caller. Returns the new inode number.
    fn create_child(
        &self,
        context: &FsContext<'_>,
        locked: &mut LockedInodes<'_>,
        parent: INodeNo,
        name: &OsStr,
        make: impl FnOnce(&mut Box<dyn DirectoryBackend>, INodeNo) -> VfsResult<NewChild>,
    ) -> VfsResult<INodeNo> {
        check_name(name)?;
        let ino = self.store.next_inode_id(parent);
        let child = make(directory(locked, parent)?, ino)?;
        let inode = Inode::new(ino, Some(parent), &context.user_context, child.into());
        if let Err(error) = locked.insert(inode) {
            remove_entry_quietly(context, locked, parent, name);
            return Err(error);
        }
        Ok(ino)
    }

    /// Undoes `create_child` for an inode the kernel has not seen.
    fn undo_create_child(
        &self,
        context: &FsContext<'_>,
        locked: &mut LockedInodes<'_>,
        parent: INodeNo,
        name: &OsStr,
        ino: INodeNo,
    ) {
        remove_entry_quietly(context, locked, parent, name);
        locked.remove_inode(ino);
    }

    /// The kernel-facing attributes of a new entry, counting the kernel's
    /// lookup that an entry reply implies.
    fn reply_entry(
        &self,
        context: &FsContext<'_>,
        locked: &mut LockedInodes<'_>,
        ino: INodeNo,
    ) -> VfsResult<FileAttr> {
        let inode = locked.get_mut(ino)?;
        let attr = attr_of(context, inode)?;
        inode.add_lookup(1);
        Ok(attr)
    }

    /// `mknod` under a lock the caller holds. Returns the new inode number.
    #[allow(clippy::too_many_arguments)]
    fn mknod_locked(
        &self,
        context: &FsContext<'_>,
        locked: &mut LockedInodes<'_>,
        parent: INodeNo,
        name: &OsStr,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<INodeNo> {
        if matches!(kind, FileType::Directory | FileType::Symlink) {
            return Err(VfsError::invalid_argument(
                "mknod creates neither directories nor symlinks",
            ));
        }
        self.create_child(context, locked, parent, name, |backend, ino| {
            Ok(NewChild::File(
                backend.mknod(context, name, ino, kind, perm, rdev)?,
            ))
        })
    }

    /// `open` under a lock the caller holds.
    fn open_locked(
        &self,
        context: &FsContext<'_>,
        locked: &mut LockedInodes<'_>,
        ino: INodeNo,
        flags: OpenFlags,
    ) -> VfsResult<Opened> {
        match &mut locked.get_mut(ino)?.kind {
            InodeKind::File {
                backend,
                open_count,
                ..
            } => {
                let OpenResult { fd, can_cache } = backend.open(context, flags)?;
                *open_count = open_count.saturating_add(1);
                Ok(Opened {
                    fh: self.file_handles.insert(fd),
                    can_cache,
                })
            }
            kind => Err(not_a_file(kind)),
        }
    }

    /// Closes one open of `ino` whose handle the caller has already taken
    /// out of `file_handles`. The backend's `release` runs only when this
    /// was the inode's last open handle (see the module docs).
    fn release_locked(
        &self,
        context: &FsContext<'_>,
        locked: &mut LockedInodes<'_>,
        ino: INodeNo,
        fd: FileDescriptor,
    ) -> VfsResult<()> {
        match &mut locked.get_mut(ino)?.kind {
            InodeKind::File {
                backend,
                open_count,
                ..
            } => {
                *open_count = open_count.saturating_sub(1);
                if *open_count == 0 {
                    backend.release(context, fd)?;
                }
            }
            kind => return Err(not_a_file(kind)),
        }
        notify_if_gone(context, locked, ino);
        Ok(())
    }

    /// Hands the kernel an entry for a file just opened as `opened`. If the
    /// attributes cannot be read, the open is closed again, backend release
    /// included, so no handle is left behind.
    fn reply_opened_entry(
        &self,
        context: &FsContext<'_>,
        locked: &mut LockedInodes<'_>,
        ino: INodeNo,
        opened: Opened,
    ) -> VfsResult<(FileAttr, Opened)> {
        match self.reply_entry(context, locked, ino) {
            Ok(attr) => Ok((attr, opened)),
            Err(error) => {
                if let Some(fd) = self.file_handles.remove(opened.fh)
                    && let Err(release_error) = self.release_locked(context, locked, ino, fd)
                {
                    tracing::error!(
                        ino = %ino,
                        error = %release_error,
                        "failed to release a file opened by a failed create"
                    );
                }
                Err(error)
            }
        }
    }

    fn file_descriptor(&self, fh: FileHandle) -> VfsResult<FileDescriptor> {
        self.file_handles.get(fh).ok_or_else(|| bad_handle(fh))
    }

    fn directory_handle(&self, fh: FileHandle) -> VfsResult<FileHandle> {
        match self.directory_handles.get(fh) {
            Some(FileDescriptor::NativeHandle(handle)) => Ok(handle),
            _ => Err(bad_handle(fh)),
        }
    }
}

// ---------------------------------------------------------------------------
// Errors that `VfsErrorKind` maps lossily
// ---------------------------------------------------------------------------

fn not_a_directory() -> VfsError {
    VfsError::invalid_argument("not a directory").with_errno(libc::ENOTDIR)
}

fn is_a_directory() -> VfsError {
    VfsError::invalid_argument("is a directory").with_errno(libc::EISDIR)
}

fn directory_not_empty() -> VfsError {
    VfsError::failed_precondition("directory not empty").with_errno(libc::ENOTEMPTY)
}

fn bad_handle(fh: FileHandle) -> VfsError {
    VfsError::invalid_argument(format!("file handle {fh} is not open")).with_errno(libc::EBADF)
}

/// The backend of the locked file `ino`.
fn file_backend<'l>(
    locked: &'l mut LockedInodes<'_>,
    ino: INodeNo,
) -> VfsResult<&'l mut Box<dyn FileBackend>> {
    match &mut locked.get_mut(ino)?.kind {
        InodeKind::File { backend, .. } => Ok(backend),
        kind => Err(not_a_file(kind)),
    }
}

/// The error for a file operation on something that is not a regular file.
fn not_a_file(kind: &InodeKind) -> VfsError {
    match kind {
        InodeKind::Directory { .. } => is_a_directory(),
        InodeKind::Symlink { .. } => {
            VfsError::invalid_argument("is a symlink").with_errno(libc::ELOOP)
        }
        InodeKind::File { .. } => VfsError::internal("not_a_file called for a file"),
    }
}

fn to_i64_offset(offset: u64) -> VfsResult<i64> {
    i64::try_from(offset).map_err(|error| {
        VfsError::invalid_argument(format!("offset {offset} is too large")).with_source(error)
    })
}

// ---------------------------------------------------------------------------
// Inode helpers
// ---------------------------------------------------------------------------

fn is_directory(inode: &Inode) -> bool {
    matches!(inode.kind, InodeKind::Directory { .. })
}

/// The directory backend of a locked inode, or `ENOTDIR`.
fn directory<'i>(
    locked: &'i mut LockedInodes<'_>,
    ino: INodeNo,
) -> VfsResult<&'i mut Box<dyn DirectoryBackend>> {
    match &mut locked.get_mut(ino)?.kind {
        InodeKind::Directory { backend } => Ok(backend),
        _ => Err(not_a_directory()),
    }
}

/// The kernel-facing attributes of an inode.
fn attr_of(context: &FsContext<'_>, inode: &mut Inode) -> VfsResult<FileAttr> {
    let backend_attr = match &mut inode.kind {
        InodeKind::Directory { backend } => backend.getattr(context)?,
        InodeKind::File { backend, .. } => backend.getattr(context)?,
        InodeKind::Symlink { backend } => backend.getattr(context)?,
    };
    Ok(inode.backend_attr_to_attr(&backend_attr))
}

/// The file type a directory entry for this inode carries.
fn entry_kind(context: &FsContext<'_>, inode: &mut Inode) -> VfsResult<FileType> {
    match &mut inode.kind {
        InodeKind::Directory { .. } => Ok(FileType::Directory),
        InodeKind::Symlink { .. } => Ok(FileType::Symlink),
        InodeKind::File { backend, .. } => Ok(backend.getattr(context)?.kind),
    }
}

/// Rollback step: removes the entry `name` from `parent`, logging failure.
fn remove_entry_quietly(
    context: &FsContext<'_>,
    locked: &mut LockedInodes<'_>,
    parent: INodeNo,
    name: &OsStr,
) {
    let result = directory(locked, parent).and_then(|dir| dir.remove_child(context, name));
    if let Err(error) = result {
        tracing::error!(
            parent = %parent,
            name = %name.to_string_lossy(),
            error = %error,
            "rollback failed to remove an entry"
        );
    }
}

/// Rollback step of a rename: removes the entry `name` from `parent`, whose
/// inode the same rollback puts back elsewhere, logging failure.
fn remove_moved_entry_quietly(
    context: &FsContext<'_>,
    locked: &mut LockedInodes<'_>,
    parent: INodeNo,
    name: &OsStr,
) {
    let result = directory(locked, parent).and_then(|dir| dir.remove_child_to_move(context, name));
    if let Err(error) = result {
        tracing::error!(
            parent = %parent,
            name = %name.to_string_lossy(),
            error = %error,
            "rollback failed to remove an entry"
        );
    }
}

/// Rollback step: puts the entry `name -> ino` back into `parent`, logging
/// failure.
fn restore_entry(
    context: &FsContext<'_>,
    locked: &mut LockedInodes<'_>,
    parent: INodeNo,
    name: &OsStr,
    ino: INodeNo,
    kind: FileType,
) {
    let result =
        directory(locked, parent).and_then(|dir| dir.restore_child(context, name, ino, kind));
    if let Err(error) = result {
        tracing::error!(
            parent = %parent,
            name = %name.to_string_lossy(),
            ino = %ino,
            error = %error,
            "rollback failed to restore an entry"
        );
    }
}

/// Removes the entry `name` (naming `child`) from `parent` and the matching
/// parent link of `child`.
fn remove_entry(
    context: &FsContext<'_>,
    locked: &mut LockedInodes<'_>,
    parent: INodeNo,
    name: &OsStr,
    child: INodeNo,
) -> VfsResult<()> {
    let kind = entry_kind(context, locked.get_mut(child)?)?;
    let removed = directory(locked, parent)?.remove_child(context, name)?;
    if removed != child {
        restore_entry(context, locked, parent, name, removed, kind);
        return Err(VfsError::internal(format!(
            "entry changed under the store lock: expected inode {child}, removed {removed}"
        )));
    }
    if let Err(error) = locked.get_mut(child)?.add_remove_parent(None, Some(parent)) {
        restore_entry(context, locked, parent, name, child, kind);
        return Err(error);
    }
    notify_if_gone(context, locked, child);
    Ok(())
}

/// Tells a file that has no name and no open handle left that it is gone
/// ([`crate::backends::FileBackend::gone`]); does nothing for any other inode.
fn notify_if_gone(context: &FsContext<'_>, locked: &mut LockedInodes<'_>, ino: INodeNo) {
    let Ok(inode) = locked.get_mut(ino) else {
        return;
    };
    if !inode.parents.is_empty() {
        return;
    }
    if let InodeKind::File {
        backend,
        open_count: 0,
        ..
    } = &mut inode.kind
    {
        backend.gone(context);
    }
}

/// Tells a file that a rename moved it
/// ([`crate::backends::FileBackend::moved`]); does nothing for any other inode.
fn notify_moved(context: &FsContext<'_>, locked: &mut LockedInodes<'_>, ino: INodeNo) {
    if let Ok(inode) = locked.get_mut(ino)
        && let InodeKind::File { backend, .. } = &mut inode.kind
    {
        backend.moved(context);
    }
}

/// Asks the directory `parent` whether `child` may take the name `name`
/// there (`DirectoryBackend::check_move_in`), before a rename removes
/// anything.
fn check_move_in(
    context: &FsContext<'_>,
    locked: &mut LockedInodes<'_>,
    (parent, name): (INodeNo, &OsStr),
    child: INodeNo,
) -> VfsResult<()> {
    let kind = entry_kind(context, locked.get_mut(child)?)?;
    directory(locked, parent)?.check_move_in(context, name, child, kind)
}

/// Moves the entry `src_name -> src_child` to `tgt_parent/tgt_name`, which
/// does not exist.
fn rename_move(
    context: &FsContext<'_>,
    locked: &mut LockedInodes<'_>,
    (src_parent, src_name, src_child): (INodeNo, &OsStr, INodeNo),
    (tgt_parent, tgt_name): (INodeNo, &OsStr),
) -> VfsResult<()> {
    let kind = entry_kind(context, locked.get_mut(src_child)?)?;
    directory(locked, src_parent)?.remove_child_to_move(context, src_name)?;
    if let Err(error) = directory(locked, tgt_parent)
        .and_then(|dir| dir.add_child(context, tgt_name, src_child, kind))
    {
        restore_entry(context, locked, src_parent, src_name, src_child, kind);
        return Err(error);
    }
    if src_parent != tgt_parent {
        locked
            .get_mut(src_child)?
            .add_remove_parent(Some(tgt_parent), Some(src_parent))?;
    }
    notify_moved(context, locked, src_child);
    Ok(())
}

/// Moves `src_name -> src_child` over the existing `tgt_name -> tgt_child`,
/// whose types the caller has checked.
fn rename_overwrite(
    context: &FsContext<'_>,
    locked: &mut LockedInodes<'_>,
    (src_parent, src_name, src_child): (INodeNo, &OsStr, INodeNo),
    (tgt_parent, tgt_name, tgt_child): (INodeNo, &OsStr, INodeNo),
) -> VfsResult<()> {
    let src_kind = entry_kind(context, locked.get_mut(src_child)?)?;
    let tgt_kind = entry_kind(context, locked.get_mut(tgt_child)?)?;
    directory(locked, tgt_parent)?
        .remove_child_to_replace(context, tgt_name, src_child, src_kind)?;
    if let Err(error) =
        directory(locked, src_parent).and_then(|dir| dir.remove_child_to_move(context, src_name))
    {
        restore_entry(context, locked, tgt_parent, tgt_name, tgt_child, tgt_kind);
        return Err(error);
    }
    if let Err(error) = directory(locked, tgt_parent)
        .and_then(|dir| dir.add_child(context, tgt_name, src_child, src_kind))
    {
        restore_entry(context, locked, src_parent, src_name, src_child, src_kind);
        restore_entry(context, locked, tgt_parent, tgt_name, tgt_child, tgt_kind);
        return Err(error);
    }
    locked
        .get_mut(tgt_child)?
        .add_remove_parent(None, Some(tgt_parent))?;
    if src_parent != tgt_parent {
        locked
            .get_mut(src_child)?
            .add_remove_parent(Some(tgt_parent), Some(src_parent))?;
    }
    notify_if_gone(context, locked, tgt_child);
    notify_moved(context, locked, src_child);
    Ok(())
}

/// Swaps the entries `src_name -> src_child` and `tgt_name -> tgt_child`
/// (`RENAME_EXCHANGE`).
fn rename_exchange(
    context: &FsContext<'_>,
    locked: &mut LockedInodes<'_>,
    (src_parent, src_name, src_child): (INodeNo, &OsStr, INodeNo),
    (tgt_parent, tgt_name, tgt_child): (INodeNo, &OsStr, INodeNo),
) -> VfsResult<()> {
    let src_kind = entry_kind(context, locked.get_mut(src_child)?)?;
    let tgt_kind = entry_kind(context, locked.get_mut(tgt_child)?)?;
    directory(locked, src_parent)?.remove_child_to_move(context, src_name)?;
    if let Err(error) =
        directory(locked, tgt_parent).and_then(|dir| dir.remove_child_to_move(context, tgt_name))
    {
        restore_entry(context, locked, src_parent, src_name, src_child, src_kind);
        return Err(error);
    }
    if let Err(error) = directory(locked, src_parent)
        .and_then(|dir| dir.add_child(context, src_name, tgt_child, tgt_kind))
    {
        restore_entry(context, locked, src_parent, src_name, src_child, src_kind);
        restore_entry(context, locked, tgt_parent, tgt_name, tgt_child, tgt_kind);
        return Err(error);
    }
    if let Err(error) = directory(locked, tgt_parent)
        .and_then(|dir| dir.add_child(context, tgt_name, src_child, src_kind))
    {
        remove_moved_entry_quietly(context, locked, src_parent, src_name);
        restore_entry(context, locked, src_parent, src_name, src_child, src_kind);
        restore_entry(context, locked, tgt_parent, tgt_name, tgt_child, tgt_kind);
        return Err(error);
    }
    if src_parent != tgt_parent {
        locked
            .get_mut(src_child)?
            .add_remove_parent(Some(tgt_parent), Some(src_parent))?;
        locked
            .get_mut(tgt_child)?
            .add_remove_parent(Some(src_parent), Some(tgt_parent))?;
    }
    notify_moved(context, locked, src_child);
    notify_moved(context, locked, tgt_child);
    Ok(())
}

/// Longest name a directory entry may have, as on Linux (`NAME_MAX`).
const NAME_MAX: usize = 255;

/// Fails with `ENAMETOOLONG` for a name longer than [`NAME_MAX`] bytes.
fn check_name(name: &OsStr) -> VfsResult<()> {
    if name.len() > NAME_MAX {
        return Err(VfsError::invalid_argument(format!(
            "name of {} bytes is longer than {NAME_MAX}",
            name.len()
        ))
        .with_errno(libc::ENAMETOOLONG));
    }
    Ok(())
}

/// Permission bits of a new node: `mode` without the file type, less
/// `umask`.
fn new_perm(mode: u32, umask: u32) -> u16 {
    // Masked to 12 bits, so the cast is lossless.
    (mode & !umask & 0o7777) as u16
}

impl Filesystem for VfsCore {
    fn init(&self) -> VfsResult<()> {
        Ok(())
    }

    fn lookup(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<FileAttr> {
        self.lookups.fetch_add(1, Ordering::Relaxed);
        check_name(name)?;
        let context = self.create_context(user);
        let (child, mut locked) = lock_for_lookup(&self.store, &context, parent, name)?;
        self.reply_entry(&context, &mut locked, child)
    }

    fn forget(&self, ino: INodeNo, nlookup: u64) {
        let result = lock_inode(&self.store, ino).and_then(|mut locked| {
            locked.get_mut(ino)?.forget_lookup(nlookup);
            Ok(())
        });
        if let Err(error) = result {
            tracing::debug!(ino = %ino, error = %error, "forget of an unknown inode");
        }
    }

    fn getattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        _fh: Option<FileHandle>,
    ) -> VfsResult<FileAttr> {
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        attr_of(&context, locked.get_mut(ino)?)
    }

    fn statfs(&self, _user: UserContext, _ino: INodeNo) -> VfsResult<StatFs> {
        // Nothing limits the in-memory overlay; report plenty of room so
        // that tools which check free space before writing do not refuse.
        const BLOCKS: u64 = 1 << 30;
        const FILES: u64 = 1 << 32;
        Ok(StatFs {
            blocks: BLOCKS,
            bfree: BLOCKS,
            bavail: BLOCKS,
            files: FILES,
            ffree: FILES,
            bsize: 4096,
            namelen: 255,
            frsize: 4096,
        })
    }

    fn setattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: Option<FileHandle>,
        changes: SetAttrRequest,
    ) -> VfsResult<FileAttr> {
        let SetAttrRequest {
            perm,
            uid,
            gid,
            size,
            atime,
            mtime,
            ctime,
        } = changes;
        // A change of owner changes the status, which the backend cannot
        // see.
        let ctime = ctime.or_else(|| (uid.is_some() || gid.is_some()).then(|| self.clock.now()));
        let fd = fh.and_then(|fh| self.file_handles.get(fh));
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        let inode = locked.get_mut(ino)?;
        let backend_attr = match &mut inode.kind {
            InodeKind::Directory { backend } => {
                if size.is_some() {
                    return Err(is_a_directory());
                }
                backend.setattr(&context, None, atime, mtime, ctime, perm)?
            }
            InodeKind::File { backend, .. } => {
                backend.setattr(&context, fd, size, atime, mtime, ctime, perm)?
            }
            InodeKind::Symlink { backend } => {
                backend.setattr(&context, size, atime, mtime, ctime, perm)?
            }
        };
        if let Some(uid) = uid {
            inode.uid = uid;
        }
        if let Some(gid) = gid {
            inode.gid = gid;
        }
        Ok(inode.backend_attr_to_attr(&backend_attr))
    }

    fn mknod(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        rdev: u32,
    ) -> VfsResult<FileAttr> {
        let kind = FileType::try_from_mode(mode).ok_or_else(|| {
            VfsError::invalid_argument(format!("unknown file type in mode {mode:o}"))
        })?;
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, parent)?;
        let ino = self.mknod_locked(
            &context,
            &mut locked,
            parent,
            name,
            kind,
            new_perm(mode, umask),
            rdev,
        )?;
        self.reply_entry(&context, &mut locked, ino)
    }

    fn mkdir(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
    ) -> VfsResult<FileAttr> {
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, parent)?;
        let perm = new_perm(mode, umask);
        let ino = self.create_child(&context, &mut locked, parent, name, |backend, ino| {
            Ok(NewChild::Directory(
                backend.mkdir(&context, name, ino, perm)?,
            ))
        })?;
        self.reply_entry(&context, &mut locked, ino)
    }

    fn symlink(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<FileAttr> {
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, parent)?;
        let ino = self.create_child(&context, &mut locked, parent, name, |backend, ino| {
            Ok(NewChild::Symlink(
                backend.symlink(&context, name, ino, target)?,
            ))
        })?;
        self.reply_entry(&context, &mut locked, ino)
    }

    fn unlink(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        let context = self.create_context(user);
        let LockedRemoveEntry {
            parent,
            child,
            mut inodes,
        } = lock_for_remove_entry(&self.store, &context, parent, name)?;
        if is_directory(inodes.get(child)?) {
            return Err(is_a_directory());
        }
        // An open file keeps its inode and handles; only the entry goes.
        remove_entry(&context, &mut inodes, parent, name, child)
    }

    fn rmdir(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        let context = self.create_context(user);
        let LockedRemoveEntry {
            parent,
            child,
            mut inodes,
        } = lock_for_remove_entry(&self.store, &context, parent, name)?;
        if !directory(&mut inodes, child)?.is_empty(&context)? {
            return Err(directory_not_empty());
        }
        remove_entry(&context, &mut inodes, parent, name, child)
    }

    fn rename(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> VfsResult<()> {
        check_name(new_name)?;
        let noreplace = flags.contains(RenameFlags::NOREPLACE);
        let exchange = flags.contains(RenameFlags::EXCHANGE);
        let known = RenameFlags::NOREPLACE.bits() | RenameFlags::EXCHANGE.bits();
        if flags.bits() & !known != 0 || (noreplace && exchange) {
            return Err(VfsError::invalid_argument(format!(
                "unsupported rename flags {:#x}",
                flags.bits()
            )));
        }
        let context = self.create_context(user);
        let LockedRename {
            topology,
            inodes: mut locked,
        } = lock_for_rename(&self.store, &context, parent, name, new_parent, new_name)?;
        use LockedRenameTopology::*;
        let (src_parent, src_child, tgt_parent, tgt_child) = match topology {
            SameDirectory { parent, src_child } => (parent, src_child, parent, None),
            NoOp { parent, child } => (parent, child, parent, Some(child)),
            SameDirectoryOverwrite {
                parent,
                src_child,
                tgt_child,
            } => (parent, src_child, parent, Some(tgt_child)),
            Distinct {
                src_parent,
                tgt_parent,
                src_child,
            } => (src_parent, src_child, tgt_parent, None),
            DistinctOverwrite {
                src_parent,
                tgt_parent,
                src_child,
                tgt_child,
            } => (src_parent, src_child, tgt_parent, Some(tgt_child)),
            // `lock_for_rename` rejects it first; kept for completeness.
            IntoSelf { .. } => {
                return Err(VfsError::invalid_argument(
                    "cannot move a directory into itself",
                ));
            }
            // The target is the source's parent: the type and emptiness
            // checks of an overwrite below fail it with `EISDIR` or
            // `ENOTEMPTY`, and an exchange with `EINVAL`.
            RenameToParent {
                src_parent,
                tgt_parent,
                src_child,
            } => (src_parent, src_child, tgt_parent, Some(src_parent)),
        };
        let src = (src_parent, name, src_child);
        let Some(tgt_child) = tgt_child else {
            if exchange {
                return Err(VfsError::not_found_with_message(
                    "RENAME_EXCHANGE needs an existing target",
                ));
            }
            check_move_in(&context, &mut locked, (tgt_parent, new_name), src_child)?;
            return rename_move(&context, &mut locked, src, (tgt_parent, new_name));
        };
        if noreplace {
            return Err(VfsError::already_exists("the rename target exists"));
        }
        if tgt_child == src_child {
            // Two names of one inode: POSIX says do nothing.
            return Ok(());
        }
        let tgt = (tgt_parent, new_name, tgt_child);
        if exchange {
            // `lock_for_rename` checked that the source does not move below
            // itself; the target moves to the source's parent.
            if locked.is_ancestor(tgt_child, src_parent)? {
                return Err(VfsError::invalid_argument(
                    "cannot exchange a directory with one of its descendants",
                ));
            }
            check_move_in(&context, &mut locked, (tgt_parent, new_name), src_child)?;
            check_move_in(&context, &mut locked, (src_parent, name), tgt_child)?;
            return rename_exchange(&context, &mut locked, src, tgt);
        }
        match (
            is_directory(locked.get(src_child)?),
            is_directory(locked.get(tgt_child)?),
        ) {
            (true, false) => return Err(not_a_directory()),
            (false, true) => return Err(is_a_directory()),
            (true, true) => {
                if !directory(&mut locked, tgt_child)?.is_empty(&context)? {
                    return Err(directory_not_empty());
                }
            }
            (false, false) => {}
        }
        check_move_in(&context, &mut locked, (tgt_parent, new_name), src_child)?;
        rename_overwrite(&context, &mut locked, src, tgt)
    }

    /// A further name `new_parent/new_name` for the file or symlink `ino`,
    /// if the new parent's backend accepts it (`link_child`); a directory is
    /// refused with `EPERM`, as on Linux. The reply hands the kernel the
    /// inode again, so it counts one lookup.
    fn link(
        &self,
        user: UserContext,
        ino: INodeNo,
        new_parent: INodeNo,
        new_name: &OsStr,
    ) -> VfsResult<FileAttr> {
        check_name(new_name)?;
        let context = self.create_context(user);
        let mut locked = lock_for_link(&self.store, ino, new_parent)?;
        if is_directory(locked.get(ino)?) {
            return Err(link_not_permitted());
        }
        let kind = entry_kind(&context, locked.get_mut(ino)?)?;
        directory(&mut locked, new_parent)?.link_child(&context, new_name, ino, kind)?;
        // Adding a parent link alone cannot fail.
        locked
            .get_mut(ino)?
            .add_remove_parent(Some(new_parent), None)?;
        self.reply_entry(&context, &mut locked, ino)
    }

    fn open(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened> {
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        self.open_locked(&context, &mut locked, ino, flags)
    }

    fn supports_passthrough(&self) -> bool {
        self.extensions.get::<OffersBackingFiles>().is_some()
    }

    fn backing_file(
        &self,
        user: UserContext,
        ino: INodeNo,
        flags: OpenFlags,
    ) -> Option<BackingFile> {
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino).ok()?;
        match &mut locked.get_mut(ino).ok()?.kind {
            InodeKind::File { backend, .. } => backend.backing_file(&context, flags),
            _ => None,
        }
    }

    fn backing_file_unused(&self, user: UserContext, ino: INodeNo) {
        let context = self.create_context(user);
        let Ok(mut locked) = lock_inode(&self.store, ino) else {
            return;
        };
        if let Ok(inode) = locked.get_mut(ino)
            && let InodeKind::File { backend, .. } = &mut inode.kind
        {
            backend.backing_file_unused(&context);
        }
    }

    fn create(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: OpenFlags,
    ) -> VfsResult<(FileAttr, Opened)> {
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, parent)?;
        let created = self.mknod_locked(
            &context,
            &mut locked,
            parent,
            name,
            FileType::RegularFile,
            new_perm(mode, umask),
            0,
        );
        let ino = match created {
            Ok(ino) => ino,
            // POSIX: `open(O_CREAT)` without `O_EXCL` opens an existing
            // file. The kernel sends `create` only for a name it believes
            // absent, so this is rare (a negative entry that went stale).
            // The lookup takes the lock again: `lock_for_lookup` cannot run
            // under a lock already held, so the entry may change in between,
            // which then fails like any other lookup.
            Err(error)
                if error.kind() == VfsErrorKind::AlreadyExists && !flags.contains(libc::O_EXCL) =>
            {
                drop(locked);
                let (child, mut locked) = lock_for_lookup(&self.store, &context, parent, name)?;
                let opened = self.open_locked(&context, &mut locked, child, flags)?;
                return self.reply_opened_entry(&context, &mut locked, child, opened);
            }
            Err(error) => return Err(error),
        };
        // One lock for both steps, so nobody sees the file between them; on
        // failure the kernel never learns the inode, so it can go again.
        let result = self
            .open_locked(&context, &mut locked, ino, flags)
            .and_then(|opened| self.reply_opened_entry(&context, &mut locked, ino, opened));
        if result.is_err() {
            self.undo_create_child(&context, &mut locked, parent, name, ino);
        }
        result
    }

    fn read(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> VfsResult<Vec<u8>> {
        let fd = self.file_descriptor(fh)?;
        let offset = to_i64_offset(offset)?;
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        let mut buffer = vec![0; size as usize];
        let mut filled = 0;
        // A backend may return fewer bytes than asked before the end of the
        // file; the kernel takes a short read as the end.
        while filled < buffer.len() {
            let position = offset.saturating_add(filled as i64);
            let rest = &mut buffer[filled..];
            let mut served = None;
            // Only before the first byte: a reply never mixes bytes copied
            // before the lock was dropped with a file changed meanwhile.
            let fetch = match filled {
                0 => file_backend(&mut locked, ino)?.read_fetch(&context, position, rest.len()),
                _ => None,
            };
            if let Some(fetch) = fetch {
                // Other requests go on while the fetch waits (see `locking`).
                drop(locked);
                let fetched = fetch.run(&context);
                locked = lock_inode(&self.store, ino)?;
                // Defensive: the kernel sends no release for a handle with a
                // read in flight. If one came, keep nothing (`EBADF`).
                self.file_descriptor(fh)?;
                served = file_backend(&mut locked, ino)?
                    .read_fetched(&context, fetched, position, rest)?;
            }
            let n = match served {
                Some(n) => n,
                None => file_backend(&mut locked, ino)?.read(
                    &context,
                    Some(fd.clone()),
                    position,
                    rest,
                )?,
            };
            if n == 0 {
                break;
            }
            filled = (filled + n).min(buffer.len());
        }
        buffer.truncate(filled);
        Ok(buffer)
    }

    fn write(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let fd = self.file_descriptor(fh)?;
        let offset = to_i64_offset(offset)?;
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        match &mut locked.get_mut(ino)?.kind {
            InodeKind::File { backend, .. } => backend.write(&context, Some(fd), offset, data),
            kind => Err(not_a_file(kind)),
        }
    }

    fn append(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let fd = self.file_descriptor(fh)?;
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        let (written, end) = match &mut locked.get_mut(ino)?.kind {
            InodeKind::File { backend, .. } => {
                // The size and the write under one lock: nothing can change
                // the end of file in between.
                let end = backend.getattr(&context)?.size;
                let written = backend.write(&context, Some(fd), to_i64_offset(end)?, data)?;
                (written, end)
            }
            kind => return Err(not_a_file(kind)),
        };
        drop(locked);
        if end != offset
            && let Some(notifier) = self.notifier()
        {
            // The kernel put the bytes at `offset` in its page cache and
            // size. Drop both, after this write's reply: the kernel holds
            // the written pages locked until then, so an invalidation from
            // inside the callback could wait for itself.
            self.rt.spawn_blocking(move || {
                if let Err(error) = notifier.inval_inode(ino, 0, -1) {
                    tracing::debug!("inval_inode {ino} after a moved append: {error}");
                }
            });
        }
        Ok(written)
    }

    fn fsync(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
    ) -> VfsResult<()> {
        let fd = self.file_descriptor(fh)?;
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        match &mut locked.get_mut(ino)?.kind {
            InodeKind::File { backend, .. } => backend.fsync(&context, fd, datasync),
            kind => Err(not_a_file(kind)),
        }
    }

    fn release(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()> {
        let fd = self.file_handles.remove(fh).ok_or_else(|| bad_handle(fh))?;
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        self.release_locked(&context, &mut locked, ino, fd)
    }

    fn opendir(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened> {
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        // The backend's `can_cache` is ignored: listings change on checkout,
        // and the kernel's directory cache is not invalidated yet.
        let OpendirResult {
            directory_handle,
            can_cache: _,
        } = directory(&mut locked, ino)?.opendir(&context, flags)?;
        let fh = self
            .directory_handles
            .insert(FileDescriptor::NativeHandle(directory_handle));
        Ok(Opened {
            fh,
            can_cache: false,
        })
    }

    fn readdir(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        let directory_handle = self.directory_handle(fh)?;
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        let inode = locked.get_mut(ino)?;
        // The root, and a removed directory that is still open, name
        // themselves as `..`.
        let dotdot = inode.parents.first().copied().unwrap_or(ino);
        let InodeKind::Directory { backend } = &mut inode.kind else {
            return Err(not_a_directory());
        };
        if offset < 1 && callback(ino, 1, FileType::Directory, OsStr::new(".")) {
            return Ok(());
        }
        if offset < 2 && callback(dotdot, 2, FileType::Directory, OsStr::new("..")) {
            return Ok(());
        }
        backend.readdir(&context, directory_handle, offset.max(2), callback)
    }

    fn releasedir(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()> {
        let directory_handle = self.directory_handle(fh)?;
        self.directory_handles.remove(fh);
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        directory(&mut locked, ino)?.releasedir(&context, directory_handle)
    }

    fn fsyncdir(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
    ) -> VfsResult<()> {
        let directory_handle = self.directory_handle(fh)?;
        let context = self.create_context(user);
        let sync = {
            let mut locked = lock_inode(&self.store, ino)?;
            directory(&mut locked, ino)?.fsyncdir(&context, directory_handle, datasync)?
        };
        // With no lock held, so that others can use the directory meanwhile.
        sync.map_or(Ok(()), |sync| sync())
    }

    fn readlink(&self, _user: UserContext, ino: INodeNo) -> VfsResult<OsString> {
        let locked = lock_inode(&self.store, ino)?;
        match &locked.get(ino)?.kind {
            InodeKind::Symlink { backend } => backend.readlink(),
            _ => Err(VfsError::invalid_argument("not a symlink")),
        }
    }

    fn fallocate(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> VfsResult<()> {
        let fd = self.file_descriptor(fh)?;
        let context = self.create_context(user);
        let mut locked = lock_inode(&self.store, ino)?;
        match &mut locked.get_mut(ino)?.kind {
            InodeKind::File { backend, .. } => {
                backend.fallocate(&context, fd, offset, length, mode)
            }
            kind => Err(not_a_file(kind)),
        }
    }

    fn set_notifier(&self, notifier: Arc<dyn InvalidationNotifier>) {
        *self
            .notifier
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(notifier);
    }

    fn notifier(&self) -> Option<Arc<dyn InvalidationNotifier>> {
        self.notifier
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn notify_inval_entry(&self, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        match self.notifier() {
            Some(notifier) => notifier.inval_entry(parent, name),
            None => Ok(()),
        }
    }

    fn notify_inval_inode(&self, ino: INodeNo) -> VfsResult<()> {
        match self.notifier() {
            // Attributes and the whole page cache.
            Some(notifier) => notifier.inval_inode(ino, 0, -1),
            None => Ok(()),
        }
    }

    fn rt(&self) -> &tokio::runtime::Handle {
        &self.rt
    }

    fn create_context(&self, user: UserContext) -> FsContext<'_> {
        FsContext {
            user_context: user,
            clock: self.clock.as_ref(),
            extensions: &self.extensions,
            rt: &self.rt,
        }
    }
}
