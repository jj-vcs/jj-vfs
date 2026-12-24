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
//! [`JjDirectory`] (in `writable`) wraps that `HydratingDirectoryBackend`,
//! or a bare `VirtualDirectory` for a directory created locally, and records
//! its own entry changes: per changed name, the generation of the last change
//! and what the base tree had there. Core's backend methods never learn their
//! inode number, so the overlay cannot keep them in a side table keyed by
//! inode. [`JjChildFactory`] makes the nodes created locally.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::extensions::ExtensionsBuilder;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::hydrating_directory_backend::HydrateFuture;
use core_vfs_reimpl::hydrating_directory_backend::Hydrator;
use core_vfs_reimpl::inode_store::InodeAllocator;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::virtual_dir::ChildFactory;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

use crate::backends::jj_file::JjFile;
use crate::backends::jj_symlink::JjSymlink;
use crate::cas::CasClient;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::classify::NextClass;
use crate::classify::OVERLAY_GENERATION;
use crate::classify::take_next_class;
use crate::marker::MARKER_NAME;
use crate::marker::MarkerConfig;
use crate::marker::marker_directory;
use crate::overlay::Overlay;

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
            let modes = context
                .extensions
                .get::<Arc<crate::overlay::Overlay>>()
                .map(|overlay| overlay.modes());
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
                    let (kind, child) = tree_child(entry.kind, origin_path, attr, modes);
                    directory.insert_new_child(
                        OsString::from(entry.name),
                        allocator.next_for_workspace(None),
                        kind,
                        child,
                    )?;
                }
                match page.next_page_token {
                    // A server that hands back the token it was given would
                    // make this loop forever.
                    Some(token) if !token.is_empty() && token == page_token => {
                        return Err(VfsError::internal(format!(
                            "ReadTree of {} repeated page token {token:?}",
                            state.origin_path
                        ))
                        .with_errno(libc::EIO));
                    }
                    Some(token) if !token.is_empty() => page_token = token,
                    _ => break,
                }
            }
            Ok(directory)
        })
    }
}

/// The node for the tree entry `kind` at `origin_path`; a file takes its
/// recorded mode from `modes`.
pub(crate) fn tree_child(
    kind: TreeEntryKind,
    origin_path: String,
    attr: BackendAttr,
    modes: Option<&crate::mode_store::ModeStore>,
) -> (FileType, NewChild) {
    match kind {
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
            let mut file = JjFile::clean(file_id, origin_path, executable, size);
            if let Some(modes) = modes {
                file.adopt_mode(modes);
            }
            (FileType::RegularFile, NewChild::File(Box::new(file)))
        }
        TreeEntryKind::Symlink { symlink_id, target } => {
            let symlink = JjSymlink::clean(symlink_id, origin_path, target);
            (FileType::Symlink, NewChild::Symlink(Box::new(symlink)))
        }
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
    // Overlay files are offered for FUSE passthrough (see `JjFile`).
    builder
        .insert(cas)
        .insert(workspace)
        .insert(core_vfs_reimpl::filesystem::OffersBackingFiles);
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

/// Makes the nodes created under a workspace directory (package A6): dirty
/// files whose staging file is created by their first write (so a creation
/// that core rolls back leaves nothing on disk), local symlinks and local
/// directories,
/// each taking one workspace generation. Only regular files, directories and
/// symlinks exist in jj trees; other node types fail with `EPERM`.
#[derive(Clone, Copy, Debug, Default)]
pub struct JjChildFactory;

impl ChildFactory for JjChildFactory {
    fn new_file(
        &self,
        context: &FsContext<'_>,
        ino: INodeNo,
        name: &OsStr,
        kind: FileType,
        perm: u16,
        _rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        writable::utf8_name(name)?;
        let class = take_next_class();
        if kind != FileType::RegularFile {
            return Err(VfsError::permission_denied(
                "jj trees hold only files, symlinks and directories",
            )
            .with_errno(libc::EPERM));
        }
        let overlay = context.extensions.require::<Arc<Overlay>>()?;
        if class == NextClass::Ignored {
            // The directory decided this entry is ignored: no generation and
            // no dirty signal, and the bytes go to the overlay directory.
            let path =
                crate::classify::take_next_path().unwrap_or_else(|| overlay.new_ignored_path());
            let mut file = JjFile::new_overlay(path, perm, ino);
            file.own_bytes_by(overlay.classifier_handle());
            return Ok(Box::new(file));
        }
        let staging = overlay.new_staging_path();
        let generation = overlay.record_mutation();
        overlay.note_staging_origin(
            &staging,
            crate::manifest::Origin::New(&name.to_string_lossy()),
        );
        Ok(Box::new(JjFile::new_empty(staging, generation, perm)))
    }

    fn new_directory(
        &self,
        context: &FsContext<'_>,
        _ino: INodeNo,
        name: &OsStr,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        writable::utf8_name(name)?;
        let now = context.clock.now();
        let attr = BackendAttr {
            atime: now,
            mtime: now,
            ctime: now,
            perm,
            kind: FileType::Directory,
            ..BackendAttr::default_for_file()
        };
        Ok(Box::new(JjDirectory::local(attr)))
    }

    fn new_symlink(
        &self,
        context: &FsContext<'_>,
        _ino: INodeNo,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        writable::utf8_name(name)?;
        let target = writable::utf8_name(target)?.to_owned();
        if take_next_class() == NextClass::Ignored {
            return Ok(Box::new(JjSymlink::local(target, OVERLAY_GENERATION)));
        }
        let overlay = context.extensions.require::<Arc<Overlay>>()?;
        let generation = overlay.record_mutation();
        Ok(Box::new(JjSymlink::local(target, generation)))
    }
}

mod writable;

pub use writable::EntryChange;
pub use writable::JjDirectory;
#[cfg(feature = "test-hooks")]
pub use writable::fail_add_child;
#[cfg(feature = "test-hooks")]
pub use writable::fail_nth_add_child;
#[cfg(feature = "test-hooks")]
pub use writable::fail_nth_move_removal;
#[cfg(feature = "test-hooks")]
pub use writable::fail_symlink_backend;
