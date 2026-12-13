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

//! The snapshot walk (C-A, "Snapshot semantics"). Owner: package A6.
//!
//! * Walks the overlay from the root. The paths of the changed entries come
//!   from the walk (the current mount paths), not from the backends, whose
//!   recorded path is only their origin path for reads (see `cas`).
//! * Reaches jjfsd's own backends behind core_vfs_reimpl's `dyn` traits with
//!   `as_any_mut`, and skips a `JjDirectory` that is not hydrated: an
//!   unhydrated subtree has no changes. Locally created directories are
//!   `JjDirectory`s too, without a base tree.
//! * Directory changes come from each `JjDirectory`'s changed names (the
//!   generation of the last change and what the base had there): core's
//!   backends never learn their inode number, so a side table keyed by inode
//!   could not be kept up to date. A name without a change still names its base
//!   entry, whose node the walk visits for dirty files below it.
//! * A child the hydrated directory has not handed to vfs_core yet is clean;
//!   the walk registers it in the store only when it must report it.
//! * Skips the walk, and the store lock, when no mutation happened since a
//!   checkout retired everything (`Overlay::begin_clean_snapshot`): a clean `jj
//!   status` then costs nothing however many inodes are loaded. Orphans wait
//!   for the next walk or checkout then.
//! * Holds `lock_all` only for the walk. It collects what it needs (the
//!   entries, the dirty staging files) and uploads the dirty files with
//!   `WriteFile` after releasing the lock, up to [`PARALLEL_UPLOADS`] at once:
//!   each upload reads its own pin, so neither the lock nor the order matters.
//!   Contract note: provisional, part of the I/O-under-the-lock decision.
//! * Returns the changed entries in walk order, `snapshot_gen` (the `gen`
//!   counter at the start of the walk) and `base_root_tree_id` (the root the
//!   walk started from). Follows the proto's rules: no ignore filtering, no
//!   empty directories, and a renamed directory is `Deleted` at the old path
//!   plus its entries at the new path. A directory with a base tree (read from
//!   a tree, hydrated or not) is reported as `Tree` with that base, followed by
//!   its changes, which the proto allows ("a Tree entry at `a` followed by a
//!   File entry at `a/x`"); a local directory is reported entry by entry, after
//!   a `Deleted` when its base had something at its path.
//! * On any failure (walk or upload) it deletes the pins it made and announces
//!   the workspace dirty again, since the walk had cleared the flag.
//! * Clears nothing; `checkout` retires entries. Deletes the staging files of
//!   closed orphans while it holds the lock.
//! * Replaces the overlay's manifest (see `manifest`) when it finds changes,
//!   under the lock, so a crash before their checkout leaves their paths.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;

use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::inode::Inode;
use core_vfs_reimpl::inode::InodeKind;
use core_vfs_reimpl::locking::LockedInodes;
use core_vfs_reimpl::locking::lock_all;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::vfs_core::VfsCore;
use futures::StreamExt as _;

use crate::backends::jj_directory::JjDirectory;
use crate::backends::jj_file::JjFile;
use crate::backends::jj_symlink::JjSymlink;
use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::WorkspaceRef;
use crate::control::ChangedEntry;
use crate::control::ChangedEntryKind;
use crate::control::ControlFailure;
use crate::control::SnapshotOutcome;
use crate::marker::MARKER_NAME;
use crate::overlay::Overlay;

/// How many `WriteFile` calls a snapshot runs at once.
pub const PARALLEL_UPLOADS: usize = 8;

/// How many bytes the uploads running at once may hold together. A larger
/// file goes up alone.
pub const PARALLEL_UPLOAD_BYTES: u64 = 64 << 20;

/// `repo_path` of the entry `name` of the directory at `directory`.
pub(crate) fn join_path(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        name.to_owned()
    } else {
        format!("{directory}/{name}")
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
    name: &OsString,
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

/// The entries of the hydrated directory at `ino` with its changed names,
/// or `None` if there is nothing to walk.
#[allow(clippy::type_complexity)]
fn directory_state(
    locked: &mut LockedInodes<'_>,
    ino: INodeNo,
) -> VfsResult<
    Option<(
        BTreeMap<OsString, (INodeNo, FileType)>,
        BTreeMap<OsString, crate::backends::jj_directory::EntryChange>,
    )>,
> {
    let Some(directory) = jj_directory(locked, ino)? else {
        return Ok(None);
    };
    let Some(hydrated) = directory.hydrated() else {
        return Ok(None);
    };
    let entries = hydrated
        .entries()
        .into_iter()
        .map(|(name, ino, kind)| (name, (ino, kind)))
        .collect();
    Ok(Some((entries, directory.changes().clone())))
}

/// A dirty file to upload after the walk.
struct Upload {
    index: usize,
    pin: PathBuf,
    repo_path: String,
    ino: INodeNo,
    /// The file's generation when it was pinned.
    generation: u64,
    /// The pin's length, for the upload budget.
    size: u64,
}

/// The snapshot walk over the locked store.
struct Walk<'l, 'a, 'c> {
    locked: &'l mut LockedInodes<'a>,
    context: &'c FsContext<'c>,
    owner: UserContext,
    /// Pins dirty files when set; a dry run (`has_dirty_entries`) does not.
    overlay: Option<&'c Overlay>,
    entries: Vec<ChangedEntry>,
    uploads: Vec<Upload>,
    /// By entry index, the staging file of each dirty file, for the
    /// manifest.
    staging: Vec<(usize, PathBuf)>,
}

impl Walk<'_, '_, '_> {
    /// Reports the changes below the directory `ino`, whose own entry is
    /// unchanged (or already reported as `Tree` of its base).
    fn changes_in(&mut self, ino: INodeNo, path: &str) -> VfsResult<()> {
        let Some((entries, changes)) = directory_state(self.locked, ino)? else {
            return Ok(());
        };
        let names: BTreeSet<&OsString> = entries.keys().chain(changes.keys()).collect();
        for name in names {
            if path.is_empty() && name == MARKER_NAME {
                continue;
            }
            let child_path = join_path(path, &name.to_string_lossy());
            let current = entries.get(name).copied();
            match (changes.get(name), current) {
                (Some(change), None) => {
                    if change.base_kind.is_some() {
                        self.push(child_path, ChangedEntryKind::Deleted);
                    }
                }
                (Some(change), Some((child, kind))) => {
                    self.register(ino, name, child)?;
                    self.whole(child, kind, child_path, change.base_kind.is_some())?;
                }
                (None, Some((child, kind))) => {
                    if self.locked.get(child).is_err() {
                        // Never handed to vfs_core, so never changed.
                        continue;
                    }
                    self.unchanged(child, kind, child_path)?;
                }
                (None, None) => {}
            }
        }
        Ok(())
    }

    /// A node under a name the base also has: report only what changed
    /// inside it.
    fn unchanged(&mut self, ino: INodeNo, kind: FileType, path: String) -> VfsResult<()> {
        match kind {
            FileType::Directory => self.changes_in(ino, &path),
            FileType::RegularFile => {
                if self.file(ino)?.is_some_and(|file| file.is_dirty()) {
                    self.report_file(ino, path)?;
                }
                Ok(())
            }
            FileType::Symlink => {
                if self.symlink(ino)?.is_some_and(|symlink| symlink.is_dirty()) {
                    self.report_symlink(ino, path)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// A node under a changed name: report all of it, replacing whatever the
    /// base had at `path`.
    fn whole(
        &mut self,
        ino: INodeNo,
        kind: FileType,
        path: String,
        base_had: bool,
    ) -> VfsResult<()> {
        match kind {
            FileType::RegularFile => self.report_file(ino, path),
            FileType::Symlink => self.report_symlink(ino, path),
            FileType::Directory => {
                let Some(directory) = jj_directory(self.locked, ino)? else {
                    return Ok(());
                };
                if let Some(state) = directory.not_hydrated() {
                    let tree_id = state.tree_id.clone();
                    self.push(path, ChangedEntryKind::Tree { tree_id });
                    return Ok(());
                }
                if let Some(base) = directory.base() {
                    let tree_id = base.tree_id.clone();
                    self.push(path.clone(), ChangedEntryKind::Tree { tree_id });
                    return self.changes_in(ino, &path);
                }
                if base_had {
                    self.push(path.clone(), ChangedEntryKind::Deleted);
                }
                let Some((entries, _)) = directory_state(self.locked, ino)? else {
                    return Ok(());
                };
                for (name, (child, kind)) in entries {
                    self.register(ino, &name, child)?;
                    let child_path = join_path(&path, &name.to_string_lossy());
                    self.whole(child, kind, child_path, false)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn register(&mut self, parent: INodeNo, name: &OsString, ino: INodeNo) -> VfsResult<()> {
        register_child(self.locked, self.context, &self.owner, parent, name, ino)
    }

    fn file(&mut self, ino: INodeNo) -> VfsResult<Option<&mut JjFile>> {
        Ok(match &mut self.locked.get_mut(ino)?.kind {
            InodeKind::File { backend, .. } => backend
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<JjFile>()),
            _ => None,
        })
    }

    fn symlink(&mut self, ino: INodeNo) -> VfsResult<Option<&mut JjSymlink>> {
        Ok(match &mut self.locked.get_mut(ino)?.kind {
            InodeKind::Symlink { backend } => backend
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<JjSymlink>()),
            _ => None,
        })
    }

    fn report_file(&mut self, ino: INodeNo, path: String) -> VfsResult<()> {
        let overlay = self.overlay;
        let Some(file) = self.file(ino)? else {
            return Ok(());
        };
        let executable = file.executable();
        if let crate::backends::jj_file::JjFileState::Clean { file_id, .. } = file.state() {
            let file_id = file_id.clone();
            self.push(
                path,
                ChangedEntryKind::File {
                    file_id,
                    executable,
                },
            );
            return Ok(());
        }
        let generation = file.generation().unwrap_or_default();
        let staging = match file.state() {
            crate::backends::jj_file::JjFileState::Dirty { staging, .. } => Some(staging.clone()),
            crate::backends::jj_file::JjFileState::Clean { .. } => None,
        };
        let pin = match overlay {
            Some(overlay) => file.pin_for_upload(overlay)?,
            None => None,
        };
        let index = self.entries.len();
        if let Some(staging) = staging {
            self.staging.push((index, staging));
        }
        if let Some(pin) = pin {
            let size = std::fs::metadata(&pin).map_or(0, |metadata| metadata.len());
            self.uploads.push(Upload {
                index,
                pin,
                repo_path: path.clone(),
                ino,
                generation,
                size,
            });
        }
        // The id is filled in after the upload.
        self.push(
            path,
            ChangedEntryKind::File {
                file_id: FileId::new(Vec::new()),
                executable,
            },
        );
        Ok(())
    }

    fn report_symlink(&mut self, ino: INodeNo, path: String) -> VfsResult<()> {
        let context = self.context;
        let Some(symlink) = self.symlink(ino)? else {
            return Ok(());
        };
        if symlink.target().is_none() {
            // Loads a target the tree did not inline (one `ReadSymlink`).
            core_vfs_reimpl::backends::SymlinkBackend::getattr(symlink, context)?;
        }
        let target = symlink
            .target()
            .ok_or_else(|| VfsError::internal("symlink target not loaded"))?
            .to_owned();
        self.push(path, ChangedEntryKind::Symlink { target });
        Ok(())
    }

    fn push(&mut self, repo_path: String, kind: ChangedEntryKind) {
        self.entries.push(ChangedEntry { repo_path, kind });
    }
}

/// What a walk found: the changed entries, the pins to upload and the
/// staging files of the dirty files.
struct Found {
    entries: Vec<ChangedEntry>,
    uploads: Vec<Upload>,
    staging: Vec<(usize, PathBuf)>,
}

impl Found {
    /// The manifest's text for these changes, on `root_tree_id` at
    /// `generation`.
    fn manifest(&self, root_tree_id: &crate::cas::TreeId, generation: u64) -> String {
        let staging: Vec<(usize, &std::path::Path)> = self
            .staging
            .iter()
            .map(|(index, path)| (*index, path.as_path()))
            .collect();
        crate::manifest::render(root_tree_id, generation, &self.entries, &staging)
    }
}

/// Walks the whole workspace under the locked store. With `overlay`, pins
/// every dirty file for an upload; without, it is a dry run whose dirty
/// files carry an empty id.
fn walk(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: UserContext,
    overlay: Option<&Overlay>,
) -> VfsResult<Found> {
    let mut walk = Walk {
        locked,
        context,
        owner,
        overlay,
        entries: Vec::new(),
        uploads: Vec::new(),
        staging: Vec::new(),
    };
    if let Err(error) = walk.changes_in(INodeNo::ROOT, "") {
        delete_pins(&walk.uploads);
        return Err(error);
    }
    Ok(Found {
        entries: walk.entries,
        uploads: walk.uploads,
        staging: walk.staging,
    })
}

fn delete_pins(uploads: &[Upload]) {
    for upload in uploads {
        if let Err(error) = std::fs::remove_file(&upload.pin)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("cannot delete pin {}: {error}", upload.pin.display());
        }
    }
}

/// Whether a snapshot would report anything. Empty local directories do not
/// count.
pub(crate) fn has_changes(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: UserContext,
) -> VfsResult<bool> {
    Ok(!walk(locked, context, owner, None)?.entries.is_empty())
}

/// How many entries a snapshot would report, after writing them to the
/// manifest when there are any: for a stop that leaves them behind.
pub(crate) fn count_and_record_changes(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: UserContext,
    overlay: &Overlay,
) -> VfsResult<usize> {
    let found = walk(locked, context, owner, None)?;
    if !found.entries.is_empty() {
        overlay
            .write_manifest(&found.manifest(&overlay.root_tree_id(), overlay.current_generation()));
    }
    Ok(found.entries.len())
}

fn internal(error: VfsError) -> ControlFailure {
    ControlFailure::Internal(error.to_string())
}

/// Uploads every pin, at most [`PARALLEL_UPLOADS`] at once and holding at
/// most [`PARALLEL_UPLOAD_BYTES`] together; a larger file goes up alone.
/// Each upload's answer deadline assumes jj-daemon stores its bytes at a
/// minimum rate (`cas_grpc::ANSWER_BYTES_PER_SECOND`), and uploads running
/// together share that rate, so only small ones may share it. The first
/// failure drops the uploads still running: their objects may stay in
/// jj-daemon's store, unreferenced.
async fn upload_all<'u>(
    uploads: &'u [Upload],
    cas: &dyn CasClient,
    workspace: &WorkspaceRef,
) -> VfsResult<Vec<(&'u Upload, FileId)>> {
    let upload_one = |upload: &'u Upload| async move {
        let result = async {
            let mut content = tokio::fs::File::open(&upload.pin).await?;
            // The length of the file just opened, not the walk's: the upload
            // announces it, and fails if the content no longer matches it.
            let length = content.metadata().await?.len();
            cas.write_file(workspace, &upload.repo_path, Some(length), &mut content)
                .await
        }
        .await;
        (upload, result)
    };
    let mut running = futures::stream::FuturesUnordered::new();
    let mut bytes = 0;
    let mut done = Vec::with_capacity(uploads.len());
    for upload in uploads {
        while !running.is_empty()
            && (running.len() >= PARALLEL_UPLOADS || bytes + upload.size > PARALLEL_UPLOAD_BYTES)
        {
            let Some((finished, result)) = running.next().await else {
                break;
            };
            let finished: &Upload = finished;
            bytes -= finished.size;
            done.push((finished, result?));
        }
        bytes += upload.size;
        running.push(upload_one(upload));
    }
    while let Some((finished, result)) = running.next().await {
        done.push((finished, result?));
    }
    Ok(done)
}

/// Takes a snapshot of the workspace served by `fs` (see the module
/// documentation).
pub fn snapshot(
    fs: &VfsCore,
    overlay: &Overlay,
    cas: &dyn CasClient,
    workspace: &WorkspaceRef,
) -> Result<SnapshotOutcome, ControlFailure> {
    if let Some(start) = overlay.begin_clean_snapshot() {
        return Ok(SnapshotOutcome {
            snapshot_gen: start.snapshot_gen,
            base_root_tree_id: start.base_root_tree_id,
            entries: Vec::new(),
        });
    }
    let owner = fs.store().owner();
    let context = fs.create_context(owner);
    let (start, mut entries, uploads, manifest) = {
        let mut locked = lock_all(fs.store()).map_err(internal)?;
        let start = overlay.begin_snapshot();
        overlay.clean_orphans(&mut locked);
        match walk(&mut locked, &context, owner, Some(overlay)) {
            Ok(found) => {
                let manifest = if found.entries.is_empty() {
                    overlay.mark_clean(start.snapshot_gen);
                    None
                } else {
                    Some(found.manifest(&start.base_root_tree_id, start.snapshot_gen))
                };
                (start, found.entries, found.uploads, manifest)
            }
            Err(error) => {
                // The walk cleared `dirty_announced`; the changes are still
                // there, so jj-daemon must hear about them again.
                overlay.reannounce();
                return Err(internal(error));
            }
        }
    };
    // Before the uploads, so a crash while they run still leaves the paths;
    // after the store lock, as it waits for the disk.
    if let Some(manifest) = manifest {
        overlay.write_manifest(&manifest);
    }
    let result = context.block_on(upload_all(&uploads, cas, workspace));
    let result = result.map(|uploaded| {
        for (upload, file_id) in uploaded {
            overlay.note_upload(upload.ino, upload.generation, file_id.clone());
            if let ChangedEntryKind::File { file_id: id, .. } = &mut entries[upload.index].kind {
                *id = file_id;
            }
        }
    });
    // Deleting a pin also tells its file that the next write needs no copy.
    delete_pins(&uploads);
    if let Err(error) = result {
        overlay.reannounce();
        return Err(internal(error));
    }
    Ok(SnapshotOutcome {
        snapshot_gen: start.snapshot_gen,
        base_root_tree_id: start.base_root_tree_id,
        entries,
    })
}
