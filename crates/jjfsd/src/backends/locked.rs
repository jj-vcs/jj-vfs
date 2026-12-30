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

//! [`Nodes`] over the store of `core_vfs_reimpl`, with every inode locked.
//!
//! * Core hands out its nodes as `dyn` backends. The ones of a workspace are
//!   jjfsd's own, reached with `as_any_mut`.
//! * Reads that miss (a tree, a rule file, the target of a link, the content of
//!   a clean file) ask jj-daemon and wait, under the store lock, like a
//!   hydration does. [`Overlay::may_fetch`] can refuse them.
//! * A child that a hydrated directory has not handed to vfs_core yet is not in
//!   the store ([`register_child`]).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::ops::DerefMut;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::inode::Inode;
use core_vfs_reimpl::inode::InodeKind;
use core_vfs_reimpl::inode_store::InodeAllocator;
use core_vfs_reimpl::locking::LockedInodes;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

use super::jj_directory::JjDirectory;
use super::jj_directory::JjHydrator;
use super::jj_directory::JjNotHydrated;
use super::jj_file::JjFile;
use super::jj_symlink::JjSymlink;
use super::jj_symlink::JjSymlinkState;
use crate::cas::FileId;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::checkout::TreeEntries;
use crate::checkout::kind_of;
use crate::classify::clean_reader;
use crate::local_file::LocalFile;
use crate::name_rules::ChangeTable;
use crate::name_rules::EntryChange;
use crate::nodes::DirectoryNode;
use crate::nodes::MergeNodes;
use crate::nodes::Nodes;
use crate::nodes::Reach;
use crate::nodes::Reachable;
use crate::nodes::SplitCopy;
use crate::overlay::Overlay;
use crate::overlay::TreeListing;
use crate::overlay_index::Persist;

/// The nodes of a locked store.
pub(crate) struct LockedNodes<'l, 'a, 'c> {
    locked: &'l mut LockedInodes<'a>,
    context: &'c FsContext<'c>,
    owner: UserContext,
}

impl<'l, 'a, 'c> LockedNodes<'l, 'a, 'c> {
    pub(crate) fn new(
        locked: &'l mut LockedInodes<'a>,
        context: &'c FsContext<'c>,
        owner: UserContext,
    ) -> Self {
        Self {
            locked,
            context,
            owner,
        }
    }

    fn jj_file(&mut self, ino: INodeNo) -> VfsResult<Option<&mut JjFile>> {
        Ok(match &mut self.locked.get_mut(ino)?.kind {
            InodeKind::File { backend, .. } => backend
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<JjFile>()),
            _ => None,
        })
    }

    fn jj_symlink(&mut self, ino: INodeNo) -> VfsResult<Option<&mut JjSymlink>> {
        Ok(match &mut self.locked.get_mut(ino)?.kind {
            InodeKind::Symlink { backend } => backend
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<JjSymlink>()),
            _ => None,
        })
    }
}

impl Nodes for LockedNodes<'_, '_, '_> {
    fn directory(&mut self, ino: INodeNo) -> VfsResult<Option<DirectoryNode>> {
        let Some(directory) = jj_directory(self.locked, ino)? else {
            return Ok(None);
        };
        if let Some(state) = directory.not_hydrated() {
            return Ok(Some(DirectoryNode::Unread(state.clone())));
        }
        let base = directory.base().cloned();
        Ok(if directory.read_failed() {
            base.map(DirectoryNode::Failed)
        } else {
            Some(DirectoryNode::Read(base))
        })
    }

    fn children(&mut self, ino: INodeNo) -> VfsResult<Vec<(OsString, INodeNo, FileType)>> {
        let directory = jj_directory(self.locked, ino)?;
        Ok(directory
            .and_then(|directory| directory.hydrated())
            .map(VirtualDirectory::entries)
            .unwrap_or_default())
    }

    fn changes(&mut self, ino: INodeNo) -> VfsResult<Option<impl DerefMut<Target = ChangeTable>>> {
        Ok(jj_directory(self.locked, ino)?.map(JjDirectory::table_mut))
    }

    fn file(&mut self, ino: INodeNo) -> VfsResult<Option<impl DerefMut<Target = LocalFile>>> {
        Ok(self.jj_file(ino)?.map(JjFile::local_mut))
    }

    fn symlink(
        &mut self,
        ino: INodeNo,
    ) -> VfsResult<Option<impl DerefMut<Target = JjSymlinkState>>> {
        Ok(self.jj_symlink(ino)?.map(JjSymlink::state_mut))
    }

    fn load_target(&mut self, ino: INodeNo) -> VfsResult<()> {
        let context = self.context;
        if let Some(symlink) = self.jj_symlink(ino)? {
            // Loads a target the tree did not inline (one `ReadSymlink`).
            SymlinkBackend::getattr(symlink, context)?;
        }
        Ok(())
    }

    fn is_known(&self, ino: INodeNo) -> bool {
        self.locked.get(ino).is_ok()
    }

    fn register(&mut self, parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<()> {
        register_child(self.locked, self.context, &self.owner, parent, name, ino)
    }

    fn reach(&mut self, parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<bool> {
        if self.is_known(ino) {
            return Ok(true);
        }
        // Its directory may be one that an earlier hydration made from the
        // index, which nothing registered either: register the chain from
        // the root by path.
        if !self.is_known(parent)
            && let Some(overlay) = self.context.extensions.get::<Arc<Overlay>>()
            && let Some(path) = overlay.classifier().dir_path(parent)
        {
            register_path(self.locked, self.context, &self.owner, &path)?;
        }
        Ok(self.register(parent, name, ino).is_ok() && self.is_known(ino))
    }

    fn demote_clean_file(&mut self, ino: INodeNo, target: PathBuf) -> VfsResult<Option<Persist>> {
        let context = self.context;
        let overlay = context.extensions.require::<Arc<Overlay>>()?;
        match self.jj_file(ino)? {
            Some(file) => file.demote_clean_to_overlay(context, overlay, target, ino),
            None => Ok(None),
        }
    }

    fn split_off(
        &mut self,
        ino: INodeNo,
        parent: INodeNo,
        name: &OsStr,
        copy: SplitCopy,
        generation: u64,
    ) -> VfsResult<bool> {
        let child = match copy {
            SplitCopy::File(file) => NewChild::File(Box::new(JjFile::with(*file))),
            SplitCopy::Symlink(state) => NewChild::Symlink(Box::new(JjSymlink::with(state))),
        };
        let new = self
            .context
            .extensions
            .require::<InodeAllocator>()?
            .next_for_workspace(None);
        let directory = jj_directory(self.locked, parent)?
            .ok_or_else(|| VfsError::internal("not a workspace directory"))?;
        directory.replace_split(name, ino, new, child, generation)?;
        self.register(parent, name, new)?;
        self.locked
            .get_mut(ino)?
            .add_remove_parent(None, Some(parent))?;
        Ok(false)
    }

    fn listing(&self, path: &str, tree_id: &TreeId) -> Option<Arc<TreeListing>> {
        let overlay = self.context.extensions.get::<Arc<Overlay>>()?;
        overlay.tree_listing(self.context, path, tree_id)
    }

    fn rule_file(&self, file_id: &FileId, origin_path: &str) -> Option<Vec<u8>> {
        clean_reader(self.context)(file_id, origin_path)
    }
}

impl Reachable for LockedInodes<'_> {
    fn reach_of(&self, ino: INodeNo) -> Option<Reach> {
        let inode = self.get(ino).ok()?;
        Some(Reach {
            named: !inode.parents.is_empty(),
            open: matches!(&inode.kind, InodeKind::File { open_count, .. } if *open_count > 0),
        })
    }

    fn detach(&mut self, ino: INodeNo, parent: INodeNo) {
        if let Ok(inode) = self.get_mut(ino) {
            let _ = inode.add_remove_parent(None, Some(parent));
        }
    }

    fn unreached_file(&mut self, ino: INodeNo) -> Option<impl DerefMut<Target = LocalFile>> {
        match &mut self.get_mut(ino).ok()?.kind {
            InodeKind::File { backend, .. } => backend
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<JjFile>())
                .map(JjFile::local_mut),
            _ => None,
        }
    }
}

impl LockedNodes<'_, '_, '_> {
    fn merged(&mut self, ino: INodeNo) -> VfsResult<&mut JjDirectory> {
        jj_directory(self.locked, ino)?
            .ok_or_else(|| VfsError::internal(format!("inode {ino} is not a JjDirectory")))
    }

    fn merged_entries(&mut self, ino: INodeNo) -> VfsResult<&mut VirtualDirectory> {
        self.merged(ino)?
            .hydrated_mut()
            .ok_or_else(|| VfsError::internal("merging an unread directory"))
    }

    fn merged_file(&mut self, ino: INodeNo) -> VfsResult<&mut JjFile> {
        self.jj_file(ino)?
            .ok_or_else(|| VfsError::internal(format!("inode {ino} is not a JjFile")))
    }

    fn overlay(&self) -> VfsResult<&'_ Arc<Overlay>> {
        self.context.extensions.require::<Arc<Overlay>>()
    }
}

impl MergeNodes for LockedNodes<'_, '_, '_> {
    fn reset_to_tree(&mut self, ino: INodeNo, path: &str, tree_id: &TreeId) -> VfsResult<()> {
        let context = self.context;
        let directory = self.merged(ino)?;
        let mut attr = directory.unread_attr();
        // An unread directory's listing is not known: a new tree may
        // have changed it, so its mtime moves forward, and the new
        // time is what a restart must show again.
        let moved = directory
            .base()
            .is_none_or(|base| base.tree_id != *tree_id || base.origin_path != path);
        if moved {
            let now = context.clock.now();
            attr.mtime = now;
            attr.ctime = now;
            let overlay = context.extensions.require::<Arc<Overlay>>()?;
            overlay.clean_times().put_directory(path, tree_id, now);
        }
        directory.reset_to_tree(
            JjNotHydrated {
                origin_path: path.to_owned(),
                tree_id: tree_id.clone(),
            },
            attr,
        );
        Ok(())
    }

    fn forget_failure(&mut self, ino: INodeNo) -> VfsResult<()> {
        if let Some(directory) = jj_directory(self.locked, ino)? {
            directory.forget_failure();
        }
        Ok(())
    }

    fn misses_entries(&mut self, ino: INodeNo) -> VfsResult<bool> {
        Ok(self.merged(ino)?.misses_entries())
    }

    fn capture_base(&mut self, ino: INodeNo) -> VfsResult<()> {
        let overlay = Arc::clone(self.overlay()?);
        self.merged(ino)?.capture_base_kinds(overlay.classifier());
        Ok(())
    }

    fn rebase(
        &mut self,
        ino: INodeNo,
        base: Option<JjNotHydrated>,
        entries: &TreeEntries,
        changes: BTreeMap<OsString, EntryChange>,
    ) -> VfsResult<Vec<(OsString, INodeNo)>> {
        let kinds = entries.iter();
        let kinds = kinds.map(|(name, entry)| (name.into(), kind_of(entry)));
        let kinds = kinds.collect();
        Ok(self.merged(ino)?.rebase(base, kinds, changes))
    }

    fn settle_times(
        &mut self,
        ino: INodeNo,
        path: &str,
        new_tree: Option<&TreeId>,
        listing_changed: bool,
    ) -> VfsResult<()> {
        let context = self.context;
        let overlay = context.extensions.require::<Arc<Overlay>>()?;
        self.merged(ino)?
            .settle_times(context, overlay, path, new_tree, listing_changed);
        Ok(())
    }

    fn remove_entry(&mut self, parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<()> {
        let context = self.context;
        DirectoryBackend::remove_child(self.merged_entries(parent)?, context, name)?;
        self.locked
            .get_mut(ino)?
            .add_remove_parent(None, Some(parent))
    }

    fn insert_entry(
        &mut self,
        parent: INodeNo,
        name: &OsStr,
        path: &str,
        entry: &TreeEntryKind,
    ) -> VfsResult<()> {
        let context = self.context;
        let ino = context
            .extensions
            .require::<InodeAllocator>()?
            .next_for_workspace(None);
        let (kind, child) = new_node(context, path, entry);
        self.merged_entries(parent)?
            .insert_new_child(name.to_owned(), ino, kind, child)
    }

    fn copy_for_overlay(&mut self, ino: INodeNo, dest: &Path) -> VfsResult<()> {
        let context = self.context;
        self.merged_file(ino)?.copy_for_overlay(context, dest)
    }

    fn become_overlay(&mut self, ino: INodeNo, data: PathBuf) -> VfsResult<u16> {
        let context = self.context;
        let overlay = context.extensions.require::<Arc<Overlay>>()?;
        Ok(self
            .merged_file(ino)?
            .become_overlay(context, overlay, data, ino))
    }

    fn retire(
        &mut self,
        ino: INodeNo,
        file_id: FileId,
        origin_path: String,
        executable: bool,
        size: Option<u64>,
    ) -> VfsResult<()> {
        self.merged_file(ino)?
            .retire(file_id, origin_path, executable, size);
        Ok(())
    }

    fn is_open(&self, ino: INodeNo) -> VfsResult<bool> {
        Ok(matches!(
            &self.locked.get(ino)?.kind,
            InodeKind::File { open_count, .. } if *open_count > 0
        ))
    }
}

fn directory_attr(context: &FsContext<'_>) -> BackendAttr {
    let now = context.clock.now();
    BackendAttr {
        atime: now,
        mtime: now,
        ctime: now,
        perm: 0o755,
        kind: FileType::Directory,
        ..BackendAttr::default_for_file()
    }
}

/// The backend of a new tree entry at `path`.
fn new_node(context: &FsContext<'_>, path: &str, entry: &TreeEntryKind) -> (FileType, NewChild) {
    match entry.clone() {
        TreeEntryKind::File {
            file_id,
            executable,
            size,
        } => {
            let mut file = JjFile::clean(file_id, path.to_owned(), executable, size);
            if let Some(overlay) = context.extensions.get::<Arc<Overlay>>() {
                file.adopt_mode(overlay.modes());
            }
            (FileType::RegularFile, NewChild::File(Box::new(file)))
        }
        TreeEntryKind::Symlink { symlink_id, target } => (
            FileType::Symlink,
            NewChild::Symlink(Box::new(JjSymlink::clean(
                symlink_id,
                path.to_owned(),
                target,
            ))),
        ),
        TreeEntryKind::Tree { tree_id } => (
            FileType::Directory,
            NewChild::Directory(Box::new(JjDirectory::new(
                JjNotHydrated {
                    origin_path: path.to_owned(),
                    tree_id,
                },
                directory_attr(context),
                JjHydrator,
            ))),
        ),
    }
}

/// The `JjDirectory` at `ino`; `None` if the node is some other directory
/// (the `.jj` marker).
pub(crate) fn jj_directory<'i>(
    locked: &'i mut LockedInodes<'_>,
    ino: INodeNo,
) -> VfsResult<Option<&'i mut JjDirectory>> {
    match &mut locked.get_mut(ino)?.kind {
        InodeKind::Directory { backend } => Ok(backend
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<JjDirectory>())),
        _ => Err(VfsError::internal(format!(
            "inode {ino} is not a directory"
        ))),
    }
}

/// Makes sure the child `name -> ino` of `parent` is in the store, taking it
/// over from the directory if it never was handed to vfs_core.
pub(crate) fn register_child(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: &UserContext,
    parent: INodeNo,
    name: &OsStr,
    ino: INodeNo,
) -> VfsResult<()> {
    if locked.get(ino).is_ok() {
        return Ok(());
    }
    let InodeKind::Directory { backend } = &mut locked.get_mut(parent)?.kind else {
        return Err(VfsError::internal(format!(
            "inode {parent} is not a directory"
        )));
    };
    let looked_up = backend.lookup(context, name)?;
    if looked_up.ino != ino {
        return Err(VfsError::internal(format!(
            "entry {} of {parent} moved under the store lock",
            name.to_string_lossy()
        )));
    }
    if let Some(child) = looked_up.new_child {
        locked.insert(Inode::new(ino, Some(parent), owner, child.into()))?;
    }
    Ok(())
}

/// Hydrates and registers every directory from the root down to the
/// directory at mount path `path`, and returns its inode; `None` when one on
/// the way cannot be read or is not a directory.
pub(crate) fn register_path(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: &UserContext,
    path: &str,
) -> VfsResult<Option<INodeNo>> {
    let mut ino = INodeNo::ROOT;
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    loop {
        let Some(directory) = jj_directory(locked, ino)? else {
            return Ok(None);
        };
        // A call through the directory adds the entries the index holds
        // in it (hydrating it first) and reports its `.gitignore`.
        if DirectoryBackend::is_empty(directory, context).is_err() {
            return Ok(None);
        }
        let Some(part) = parts.next() else {
            return Ok(Some(ino));
        };
        let name = OsString::from(part);
        let Some((child, FileType::Directory)) = jj_directory(locked, ino)?
            .and_then(|directory| directory.hydrated())
            .and_then(|hydrated| hydrated.entry(&name))
        else {
            return Ok(None);
        };
        if register_child(locked, context, owner, ino, &name, child).is_err() {
            return Ok(None);
        }
        ino = child;
    }
}
