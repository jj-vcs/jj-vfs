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

//! The part of a snapshot that works on the inode store of `core_vfs_reimpl`:
//! locking it, restoring what the overlay index holds, and handing its nodes
//! to the walk in [`crate::snapshot`].

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::locking::LockedInodes;
use core_vfs_reimpl::locking::lock_all;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::vfs_core::VfsCore;

use super::locked::LockedNodes;
use super::locked::jj_directory;
use super::locked::register_child;
use super::locked::register_path;
use crate::cas::CasClient;
use crate::cas::WorkspaceRef;
use crate::control::ControlFailure;
use crate::control::SnapshotOutcome;
use crate::overlay::Overlay;
use crate::overlay::StoreWalk;
use crate::overlay::WalkGuard;
use crate::snapshot::ChangesLeft;
use crate::snapshot::count_and_record;
use crate::snapshot::join_path;
use crate::snapshot::reclassify;
use crate::snapshot::take;
use crate::snapshot::walk;

/// When a rule file changed, makes every `.gitignore` node report its bytes
/// to the classifier (one renamed into place, or added by a checkout, has not
/// yet), then re-evaluates the overlay entries. Entries whose rules are still
/// unknown stay hidden, and the re-evaluation stays pending.
pub(crate) fn prepare_classes(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: UserContext,
) -> VfsResult<()> {
    let Some(overlay) = context.extensions.get::<Arc<Overlay>>() else {
        return Ok(());
    };
    overlay.settle_detached(locked);
    if overlay.has_link_work() {
        restore_links(locked, context, &owner, overlay);
    }
    let classifier = overlay.classifier();
    if !classifier.reclassify_pending() {
        return Ok(());
    }
    if overlay.has_restored_pending() {
        restore_everywhere(locked, context, &owner, overlay)?;
        // Those hydrations may have deferred names of linked files.
        if overlay.has_link_work() {
            restore_links(locked, context, &owner, overlay);
        }
    }
    reclassify(&mut LockedNodes::new(locked, context, owner), overlay)
}

/// Makes every entry the overlay index holds that no hydration has made yet,
/// by hydrating and registering the directories on the way to it: the walk
/// skips a directory nobody read, and the rules a restart came up with may no
/// longer ignore an entry there, which must then reach this snapshot. A
/// directory that cannot be read keeps its entries pending, hidden, for a later
/// snapshot.
fn restore_everywhere(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: &UserContext,
    overlay: &Overlay,
) -> VfsResult<()> {
    // Every directory on the way to each pending entry is registered too,
    // also those an earlier hydration made from the index: a promoted entry
    // can only be reported where its parent is in the store.
    for path in overlay.restored_dirs() {
        register_path(locked, context, owner, &path)?;
    }
    Ok(())
}

/// Whether the directory at mount path `path` is gone: a directory on the
/// way was read and has no directory of that name (unlike one that cannot
/// be read).
fn path_is_gone(locked: &mut LockedInodes<'_>, context: &FsContext<'_>, path: &str) -> bool {
    let mut ino = INodeNo::ROOT;
    for part in path.split('/').filter(|part| !part.is_empty()) {
        let Ok(Some(directory)) = jj_directory(locked, ino) else {
            return false;
        };
        if core_vfs_reimpl::backends::DirectoryBackend::is_empty(directory, context).is_err() {
            return false;
        }
        let entry = jj_directory(locked, ino)
            .ok()
            .flatten()
            .and_then(|directory| directory.hydrated())
            .and_then(|hydrated| hydrated.entry(OsStr::new(part)));
        match entry {
            Some((child, FileType::Directory)) if locked.get(child).is_ok() => ino = child,
            Some((_, FileType::Directory)) => return false,
            _ => return true,
        }
    }
    false
}

/// Links again, after a restart, the names of each file that several
/// records of the overlay index name the bytes file of (hard links): it
/// hydrates their directories, whose hydration makes the inode at the first
/// name it meets and defers the others (`Overlay::defer_link`), then gives
/// that inode each deferred name, with its parent link. Runs at the start,
/// before the mount serves anything, and at each snapshot while names wait
/// (a directory that could not be read). A name whose place is taken
/// leaves the index (the bytes stay with the file's other names); one whose
/// file did not come back becomes that file, from its record.
pub(crate) fn restore_links(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: &UserContext,
    overlay: &Overlay,
) {
    let _busy = overlay.index_busy();
    let mut unread = Vec::new();
    for path in overlay.take_link_dirs() {
        if !matches!(register_path(locked, context, owner, &path), Ok(Some(_))) {
            unread.push(path);
        }
    }
    if !unread.is_empty() {
        tracing::warn!(
            "cannot read {} directories ({unread:?}) to restore the hard links of ignored files \
             there; their names stay hidden until a snapshot can read them",
            unread.len()
        );
    }
    let classifier = overlay.classifier();
    for (dir_path, name, entry) in overlay.take_deferred_links() {
        let path = join_path(&dir_path, &name);
        let Ok(Some(dir)) = register_path(locked, context, owner, &dir_path) else {
            if path_is_gone(locked, context, &dir_path) {
                // Its directory is gone (a checkout removed it): the name
                // cannot come back; its bytes go to `lost-` if no other
                // name of the file has them.
                tracing::warn!("{path} cannot come back: its directory is gone");
                overlay.lose_waiting(&path, &entry);
                continue;
            }
            // Hidden, with its record, until a later snapshot can read it.
            overlay.defer_link(&dir_path, name, entry);
            continue;
        };
        let file_name = OsString::from(&name);
        let target = overlay.link_inode(&entry).and_then(|ino| {
            let (parent, first) = classifier.first_name(ino)?;
            // The inode's own directory may be one a hydration made from the
            // index and nothing looked up yet.
            let parent_path = classifier.dir_path(parent)?;
            let parent = register_path(locked, context, owner, &parent_path).ok()??;
            register_child(locked, context, owner, parent, &first, ino).ok()?;
            Some(ino)
        });
        let Ok(Some(directory)) = jj_directory(locked, dir) else {
            overlay.defer_link(&dir_path, name, entry);
            continue;
        };
        match target {
            Some(ino) => {
                let kind = FileType::RegularFile;
                match directory.link_restored(context, &file_name, ino, kind) {
                    Ok(()) => {
                        if let Ok(inode) = locked.get_mut(ino) {
                            let _ = inode.add_remove_parent(Some(dir), None);
                        }
                        classifier.restore_link(ino, dir, file_name);
                        // The file has one more name: the kernel's cached
                        // link count is stale.
                        overlay.queue_attribute_change(ino);
                    }
                    Err(error) => {
                        tracing::warn!(
                            "{path} is not linked again ({error}); its bytes stay with the file's \
                             other names"
                        );
                        // Only this name's own record: one another entry
                        // wrote at the path since stays.
                        classifier.forget_record(&path, &entry);
                    }
                }
            }
            None => {
                if let Err(error) = directory.restore_file(context, &file_name, &entry) {
                    tracing::warn!("{path} cannot come back ({error})");
                    overlay.lose_waiting(&path, &entry);
                }
            }
        }
    }
}

/// [`restore_links`] at the start of jjfsd over `fs`, before it mounts.
pub fn restore_hard_links(fs: &VfsCore) -> VfsResult<()> {
    let owner = fs.store().owner();
    let context = fs.create_context(owner);
    let Some(overlay) = context.extensions.get::<Arc<Overlay>>().cloned() else {
        return Ok(());
    };
    if !overlay.has_link_work() {
        return Ok(());
    }
    let mut locked = lock_all(fs.store())?;
    restore_links(&mut locked, &context, &owner, &overlay);
    Ok(())
}

/// Whether a snapshot would report anything. Empty local directories do not
/// count. Like a snapshot's walk, this dry run moves into the overlay the
/// dirty entries that are untracked and ignored where they are (see
/// `Walk::demote`).
pub(crate) fn has_changes(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: UserContext,
) -> VfsResult<bool> {
    let reads = context
        .extensions
        .get::<Arc<Overlay>>()
        .map(|overlay| overlay.begin_walk(StoreWalk::Snapshot));
    prepare_classes(locked, context, owner)?;
    let overlay = context.extensions.get::<Arc<Overlay>>();
    let nodes = &mut LockedNodes::new(locked, context, owner);
    let found = walk(nodes, overlay.map(AsRef::as_ref), false)?;
    reads.as_ref().map_or(Ok(()), WalkGuard::check)?;
    Ok(!found.entries.is_empty())
}

/// [`count_and_record`] over the locked store.
pub(crate) fn count_and_record_changes(
    locked: &mut LockedInodes<'_>,
    context: &FsContext<'_>,
    owner: UserContext,
    overlay: &Overlay,
) -> VfsResult<ChangesLeft> {
    count_and_record(&mut LockedNodes::new(locked, context, owner), overlay)
}

fn internal(error: VfsError) -> ControlFailure {
    ControlFailure::Internal(error.to_string())
}

/// Takes a snapshot of the workspace served by `fs` (see
/// [`crate::snapshot`]). Once a stop has given up on jj-daemon
/// ([`Overlay::close_fetching`]), one that needs something jjfsd has not read
/// fails as a whole: it never reports a file in doubt as a change.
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
    let taken = {
        let mut locked = lock_all(fs.store()).map_err(internal)?;
        let reads = overlay.begin_walk(StoreWalk::Snapshot);
        prepare_classes(&mut locked, &context, owner).map_err(internal)?;
        // Most refusals come from there: fail before the walk makes a pin.
        if let Err(error) = reads.check() {
            overlay.keep_announced();
            return Err(internal(error));
        }
        let start = overlay.begin_snapshot();
        overlay.clean_orphans(&mut locked);
        // Under the store lock, so no create, rename or hydration races it.
        overlay.compact_index();
        let mut nodes = LockedNodes::new(&mut locked, &context, owner);
        take(&mut nodes, overlay, start, |_| reads.check())
            .inspect_err(|_| {
                // The walk cleared `dirty_announced`; the changes are still
                // there, so jj-daemon must hear about them again, unless the
                // next snapshot would fail as well.
                if reads.refused() {
                    overlay.keep_announced();
                } else {
                    overlay.reannounce();
                }
            })
            .map_err(internal)?
    };
    // After the store lock, as it waits for the disk.
    taken.write_manifest(overlay);
    let uploaded = context.block_on(taken.upload(cas, workspace));
    taken.finish(overlay, uploaded).map_err(internal)
}
