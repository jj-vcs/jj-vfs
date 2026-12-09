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

//! A directory of the workspace tree. Owner: package A5, then A6.
//!
//! A `HydratingDirectoryBackend` whose not-hydrated state is the origin
//! `repo_path` and the `TreeId` (the workspace comes from the context's
//! extensions), and whose hydrator reads the tree with `CasClient::read_tree`
//! (all pages) into a `VirtualDirectory`: files become `JjFile`, symlinks
//! `JjSymlink`, and subtrees not-hydrated `JjDirectory`s, each recording its
//! origin path (the directory's path plus the entry name). It numbers them
//! with the `InodeAllocator` from the context's extensions; vfs_core
//! registers them, owned by the mount owner, on their first lookup.
//!
//! Once hydrated, the directory is core's plain `VirtualDirectory`: it keeps
//! no tree id, origin path, removed names or generation, and clean files and
//! symlinks carry no generation either. Package A6 records entry changes in
//! the overlay's side table, keyed by inode, not in the nodes (see
//! `overlay`). Contract note: the [`JjDirectory`] alias is provisional for
//! A6, which may change it.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;

use core_vfs::backends::DirectoryBackend;
use core_vfs::backends::FileBackend;
use core_vfs::backends::NewChild;
use core_vfs::backends::SymlinkBackend;
use core_vfs::error::VfsError;
use core_vfs::error::VfsResult;
use core_vfs::extensions::ExtensionsBuilder;
use core_vfs::fs_context::FsContext;
use core_vfs::hydrating_directory_backend::HydrateFuture;
use core_vfs::hydrating_directory_backend::HydratingDirectoryBackend;
use core_vfs::hydrating_directory_backend::Hydrator;
use core_vfs::inode_store::InodeAllocator;
use core_vfs::types::BackendAttr;
use core_vfs::types::FileType;
use core_vfs::types::INodeNo;
use core_vfs::virtual_dir::ChildFactory;
use core_vfs::virtual_dir::VirtualDirectory;

use crate::backends::jj_file::JjFile;
use crate::backends::jj_symlink::JjSymlink;
use crate::cas::CasClient;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::marker::MARKER_NAME;
use crate::marker::MarkerConfig;
use crate::marker::marker_directory;

/// What an unhydrated directory remembers: where its tree is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JjNotHydrated {
    /// The directory's path in the committed tree, passed to `read_tree`.
    pub origin_path: String,
    pub tree_id: TreeId,
}

/// Reads the tree into a `VirtualDirectory`. It takes the `CasClient` and
/// the `WorkspaceRef` from the context's extensions (see `cas`). A named
/// type, so the snapshot walk can downcast to [`JjDirectory`].
#[derive(Clone, Copy, Debug, Default)]
pub struct JjHydrator;

impl Hydrator<JjNotHydrated, VirtualDirectory> for JjHydrator {
    fn hydrate<'a>(
        self,
        context: &'a FsContext<'a>,
        state: JjNotHydrated,
    ) -> HydrateFuture<'a, VirtualDirectory> {
        Box::pin(async move {
            let cas = Arc::clone(context.extensions.require::<Arc<dyn CasClient>>()?);
            let workspace = context.extensions.require::<WorkspaceRef>()?;
            let allocator = context.extensions.require::<InodeAllocator>()?;
            let now = context.clock.now();
            let attr = BackendAttr {
                atime: now,
                mtime: now,
                ctime: now,
                perm: DIRECTORY_PERM,
                kind: FileType::Directory,
                ..BackendAttr::default_for_file()
            };
            let mut directory = VirtualDirectory::new(attr, Arc::new(JjChildFactory));
            let at_root = state.origin_path.is_empty();
            if at_root && let Some(config) = context.extensions.get::<MarkerConfig>() {
                directory.insert_new_child(
                    OsString::from(MARKER_NAME),
                    allocator.next_for_workspace(None),
                    FileType::Directory,
                    NewChild::Directory(Box::new(marker_directory(config))),
                )?;
            }
            let mut page_token = String::new();
            loop {
                let page = cas
                    .read_tree(
                        workspace,
                        &state.origin_path,
                        &state.tree_id,
                        &page_token,
                        0,
                    )
                    .await?;
                for entry in page.entries {
                    if at_root && entry.name == MARKER_NAME {
                        // The name is reserved for the marker.
                        continue;
                    }
                    let origin_path = join_path(&state.origin_path, &entry.name);
                    let (kind, child) = match entry.kind {
                        TreeEntryKind::Tree { tree_id } => {
                            let not_hydrated = JjNotHydrated {
                                origin_path,
                                tree_id,
                            };
                            let child: Box<dyn DirectoryBackend> =
                                Box::new(JjDirectory::new(not_hydrated, attr, JjHydrator));
                            (FileType::Directory, NewChild::Directory(child))
                        }
                        TreeEntryKind::File {
                            file_id,
                            executable,
                            size,
                        } => {
                            let file = JjFile::clean(file_id, origin_path, executable, size);
                            (FileType::RegularFile, NewChild::File(Box::new(file)))
                        }
                        TreeEntryKind::Symlink { symlink_id, target } => {
                            let symlink = JjSymlink::clean(symlink_id, origin_path, target);
                            (FileType::Symlink, NewChild::Symlink(Box::new(symlink)))
                        }
                    };
                    directory.insert_new_child(
                        OsString::from(entry.name),
                        allocator.next_for_workspace(None),
                        kind,
                        child,
                    )?;
                }
                match page.next_page_token {
                    Some(token) if !token.is_empty() => page_token = token,
                    _ => break,
                }
            }
            Ok(directory)
        })
    }
}

/// The root directory of a workspace whose tree is `tree_id`. With a
/// [`MarkerConfig`] in the extensions, its hydrated form also holds `.jj`.
pub fn root_directory(tree_id: TreeId) -> JjDirectory {
    let attr = BackendAttr {
        perm: DIRECTORY_PERM,
        kind: FileType::Directory,
        ..BackendAttr::default_for_file()
    };
    JjDirectory::new(
        JjNotHydrated {
            origin_path: String::new(),
            tree_id,
        },
        attr,
        JjHydrator,
    )
}

/// The extensions every jjfsd backend needs: the client, the served workspace
/// and, to get the `.jj` marker, its configuration. `VfsCore` adds the inode
/// allocator.
pub fn root_extensions(
    cas: Arc<dyn CasClient>,
    workspace: WorkspaceRef,
    marker: Option<MarkerConfig>,
) -> ExtensionsBuilder {
    let mut builder = ExtensionsBuilder::new();
    builder.insert(cas).insert(workspace);
    if let Some(marker) = marker {
        builder.insert(marker);
    }
    builder
}

/// Permission bits of every directory read from the tree.
const DIRECTORY_PERM: u16 = 0o755;

/// The path of the entry `name` of the directory at `directory`.
fn join_path(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
    }
}

/// Makes the nodes created under a hydrated directory. Package A6 replaces
/// the failures with writable files, local symlinks and plain directories;
/// until then the mount is read-only.
#[derive(Clone, Copy, Debug, Default)]
pub struct JjChildFactory;

impl ChildFactory for JjChildFactory {
    fn new_file(
        &self,
        _context: &FsContext<'_>,
        _ino: INodeNo,
        _name: &OsStr,
        _kind: FileType,
        _perm: u16,
        _rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        Err(VfsError::unimplemented("A6: creating files"))
    }

    fn new_directory(
        &self,
        _context: &FsContext<'_>,
        _ino: INodeNo,
        _name: &OsStr,
        _perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        Err(VfsError::unimplemented("A6: creating directories"))
    }

    fn new_symlink(
        &self,
        _context: &FsContext<'_>,
        _ino: INodeNo,
        _name: &OsStr,
        _target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        Err(VfsError::unimplemented("A6: creating symlinks"))
    }
}

/// A directory of the workspace tree, as the snapshot walk downcasts it.
pub type JjDirectory = HydratingDirectoryBackend<JjNotHydrated, VirtualDirectory, JjHydrator>;
