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

//! [`JjDirectory`]: a workspace directory that records its own entry
//! changes. Owner: package A6.
//!
//! * It wraps either a `HydratingDirectoryBackend` over the tree it was read
//!   from, or, for a directory created locally, a bare `VirtualDirectory`, and
//!   forwards every call. The snapshot walk and checkout downcast to this one
//!   type.
//! * Core's backend methods never learn their own inode number, so the "removed
//!   names" of a directory cannot live in a side table keyed by inode. They
//!   live here: per changed name, the generation of its last change and what
//!   the base tree had under it ([`EntryChange`]). A name without a change
//!   still names its base entry (whose node may itself be dirty).
//! * The base is the tree the directory was read from or last checked out to
//!   ([`JjDirectory::base`]); a local directory has none. The kinds of the base
//!   entries are read from the hydrated directory before its first change.
//! * Every successful `mknod`, `mkdir`, `symlink`, `add_child` and
//!   `remove_child` records one change and takes one generation; vfs_core's
//!   rollbacks are recorded too, which can only add an entry whose content
//!   equals the base. A removed inode is queued as an overlay orphan.
//! * Names must be UTF-8 (the protocol's paths are), else `EINVAL`. `.jj` at
//!   the root is the marker's: no change may name it (`EPERM`).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs::backends::DirectoryBackend;
use core_vfs::backends::FileBackend;
use core_vfs::backends::LookupResult;
use core_vfs::backends::OpendirResult;
use core_vfs::backends::ReaddirCallback;
use core_vfs::backends::SymlinkBackend;
use core_vfs::error::VfsError;
use core_vfs::error::VfsResult;
use core_vfs::fs_context::FsContext;
use core_vfs::hydrating_directory_backend::HydratingDirectoryBackend;
use core_vfs::types::BackendAttr;
use core_vfs::types::FileHandle;
use core_vfs::types::FileType;
use core_vfs::types::INodeNo;
use core_vfs::types::OpenFlags;
use core_vfs::virtual_dir::VirtualDirectory;

use super::JjChildFactory;
use super::JjHydrator;
use super::JjNotHydrated;
use crate::marker::MARKER_NAME;
use crate::overlay::Overlay;

type TreeBackend = HydratingDirectoryBackend<JjNotHydrated, VirtualDirectory, JjHydrator>;

/// One changed name of a directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryChange {
    /// The workspace generation of the last change to this name.
    pub generation: u64,
    /// What the base tree has under this name; `None` if nothing.
    pub base_kind: Option<FileType>,
}

enum Inner {
    Tree(TreeBackend),
    Local(VirtualDirectory),
}

/// A directory of the workspace: read from a tree, or created locally.
pub struct JjDirectory {
    inner: Inner,
    base: Option<JjNotHydrated>,
    /// Kinds of the base tree's entries; `None` until needed.
    base_kinds: Option<BTreeMap<OsString, FileType>>,
    changes: BTreeMap<OsString, EntryChange>,
}

/// Fails unless `name` can be a protocol path component.
pub(crate) fn utf8_name(name: &OsStr) -> VfsResult<&str> {
    name.to_str().ok_or_else(|| {
        VfsError::invalid_argument(format!(
            "jj paths are UTF-8; {} is not",
            name.to_string_lossy()
        ))
    })
}

impl JjDirectory {
    /// A directory read lazily from `state`'s tree.
    pub fn new(state: JjNotHydrated, not_hydrated_attr: BackendAttr, hydrator: JjHydrator) -> Self {
        Self {
            base: Some(state.clone()),
            inner: Inner::Tree(TreeBackend::new(state, not_hydrated_attr, hydrator)),
            base_kinds: None,
            changes: BTreeMap::new(),
        }
    }

    /// An empty directory created locally.
    pub fn local(attr: BackendAttr) -> Self {
        Self {
            inner: Inner::Local(VirtualDirectory::new(attr, Arc::new(JjChildFactory))),
            base: None,
            base_kinds: Some(BTreeMap::new()),
            changes: BTreeMap::new(),
        }
    }

    /// Whether the entries are in memory: a hydrated tree or a local
    /// directory. Never hydrates.
    pub fn is_hydrated(&self) -> bool {
        match &self.inner {
            Inner::Tree(tree) => tree.is_hydrated(),
            Inner::Local(_) => true,
        }
    }

    /// The tree not read yet, if any. Never hydrates.
    pub fn not_hydrated(&self) -> Option<&JjNotHydrated> {
        match &self.inner {
            Inner::Tree(tree) => tree.not_hydrated(),
            Inner::Local(_) => None,
        }
    }

    /// The entries, if in memory. Never hydrates.
    pub fn hydrated(&self) -> Option<&VirtualDirectory> {
        match &self.inner {
            Inner::Tree(tree) => tree.hydrated(),
            Inner::Local(directory) => Some(directory),
        }
    }

    /// Mutable form of [`Self::hydrated`]. Changes made through it are not
    /// recorded: only checkout uses it.
    pub fn hydrated_mut(&mut self) -> Option<&mut VirtualDirectory> {
        match &mut self.inner {
            Inner::Tree(tree) => tree.hydrated_mut(),
            Inner::Local(directory) => Some(directory),
        }
    }

    /// Hydrates if needed and returns the entries.
    pub fn ensure_hydrated(&mut self, context: &FsContext<'_>) -> VfsResult<&mut VirtualDirectory> {
        match &mut self.inner {
            Inner::Tree(tree) => tree.ensure_hydrated(context),
            Inner::Local(directory) => Ok(directory),
        }
    }

    /// The tree the entries are relative to; `None` for a local directory.
    pub fn base(&self) -> Option<&JjNotHydrated> {
        self.base.as_ref()
    }

    /// Every changed name since the base, sorted by name.
    pub fn changes(&self) -> &BTreeMap<OsString, EntryChange> {
        &self.changes
    }

    /// Turns the directory into an unread copy of `state`'s tree, dropping
    /// every entry and change. For checkout, on a directory not hydrated or
    /// wholly replaced.
    pub fn reset_to_tree(&mut self, state: JjNotHydrated, attr: BackendAttr) {
        *self = Self::new(state, attr, JjHydrator);
    }

    /// Sets a new base and the changes relative to it, after checkout merged
    /// the entries. `base_kinds` lists the new base's entries.
    pub fn rebase(
        &mut self,
        base: Option<JjNotHydrated>,
        base_kinds: BTreeMap<OsString, FileType>,
        changes: BTreeMap<OsString, EntryChange>,
    ) {
        self.base = base;
        self.base_kinds = Some(base_kinds);
        self.changes = changes;
    }

    fn backend(&mut self) -> &mut dyn DirectoryBackend {
        match &mut self.inner {
            Inner::Tree(tree) => tree,
            Inner::Local(directory) => directory,
        }
    }

    fn is_root(&self) -> bool {
        self.base
            .as_ref()
            .is_some_and(|base| base.origin_path.is_empty())
    }

    /// Checks `name`, hydrates, and returns the overlay and what the base has
    /// under `name`, before a change.
    fn before_change(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<(Arc<Overlay>, Option<FileType>)> {
        utf8_name(name)?;
        if self.is_root() && name == MARKER_NAME {
            return Err(
                VfsError::permission_denied("the .jj marker is read-only").with_errno(libc::EPERM)
            );
        }
        let overlay = context.extensions.require::<Arc<Overlay>>()?.clone();
        let capture = self.base_kinds.is_none();
        let directory = self.ensure_hydrated(context)?;
        if capture {
            let kinds = directory
                .entries()
                .into_iter()
                .map(|(name, _, kind)| (name, kind))
                .collect();
            self.base_kinds = Some(kinds);
        }
        let base_kind = match self.changes.get(name) {
            Some(change) => change.base_kind,
            None => self
                .base_kinds
                .as_ref()
                .and_then(|kinds| kinds.get(name).copied()),
        };
        Ok((overlay, base_kind))
    }

    fn record(&mut self, overlay: &Overlay, name: &OsStr, base_kind: Option<FileType>) {
        let generation = overlay.record_mutation();
        self.changes.insert(
            name.to_owned(),
            EntryChange {
                generation,
                base_kind,
            },
        );
    }
}

impl DirectoryBackend for JjDirectory {
    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool> {
        self.backend().is_empty(context)
    }

    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        self.backend().lookup(context, name)
    }

    fn find_name_by_inode(&mut self, context: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString> {
        self.backend().find_name_by_inode(context, ino)
    }

    fn get_children_count(&mut self, context: &FsContext<'_>) -> VfsResult<u64> {
        self.backend().get_children_count(context)
    }

    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        let (overlay, base_kind) = self.before_change(context, name)?;
        self.backend().add_child(context, name, ino, kind)?;
        self.record(&overlay, name, base_kind);
        Ok(())
    }

    fn remove_child(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        let (overlay, base_kind) = self.before_change(context, name)?;
        let ino = self.backend().remove_child(context, name)?;
        self.record(&overlay, name, base_kind);
        overlay.add_orphan(ino);
        Ok(ino)
    }

    fn opendir(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.backend().opendir(context, flags)
    }

    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.backend()
            .readdir(context, directory_handle, offset, callback)
    }

    fn releasedir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
    ) -> VfsResult<()> {
        self.backend().releasedir(context, directory_handle)
    }

    fn mknod(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        let (overlay, base_kind) = self.before_change(context, name)?;
        let file = self.backend().mknod(context, name, ino, kind, perm, rdev)?;
        self.record(&overlay, name, base_kind);
        Ok(file)
    }

    fn mkdir(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        let (overlay, base_kind) = self.before_change(context, name)?;
        let directory = self.backend().mkdir(context, name, ino, perm)?;
        self.record(&overlay, name, base_kind);
        Ok(directory)
    }

    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        let (overlay, base_kind) = self.before_change(context, name)?;
        let symlink = self.backend().symlink(context, name, ino, target)?;
        self.record(&overlay, name, base_kind);
        Ok(symlink)
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.backend().getattr(context)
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
        self.backend()
            .setattr(context, size, atime, mtime, ctime, perm)
    }

    fn get_digest(&mut self, context: &FsContext<'_>) -> VfsResult<String> {
        self.backend().get_digest(context)
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}
