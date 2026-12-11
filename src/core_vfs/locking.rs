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

//! Multi-inode ordered locking topologies for `rename`, `link`, `unlink`, and
//! `rmdir`.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::ops::DerefMut;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::types::InodeId;

/// Owns a `MutexGuard` together with the `Arc` keeping its `Mutex<Inode>`
/// alive.
#[must_use = "if unused the Mutex will immediately unlock"]
pub struct InodeLockGuard {
    // Why `MaybeUninit` instead of a bare `MutexGuard<'static, Inode>`:
    // `MutexGuard` holds a `&Mutex<Inode>` reference. Under Rust's aliasing
    // rules, passing a struct containing a reference by value into a function
    // (such as `std::mem::drop(guard)`) requires the pointed-to `Mutex`
    // (specifically its struct padding bytes outside `UnsafeCell`) to stay
    // allocated until that function returns. When `_arc` is the last strong
    // reference (for example, after `InodeStore::remove_inode`), `_arc` frees
    // the `Mutex` *inside* `drop` before `drop` returns, which is UB under
    // Miri/Stacked Borrows.
    //
    // Storing `guard` inside a `MaybeUninit` union opts out of that
    // function-entry validity requirement (the standard RFC 3336 polyfill),
    // while `Drop::drop` below unlocks `guard` before `_arc` drops.
    guard: MaybeUninit<MutexGuard<'static, Inode>>,
    _arc: Arc<Mutex<Inode>>,
}

impl InodeLockGuard {
    fn lock(arc: Arc<Mutex<Inode>>) -> Self {
        let ptr = Arc::as_ptr(&arc);
        // SAFETY:
        // - `arc` owns a strong reference to a heap-allocated `Mutex<Inode>` at
        //   a stable address, and `Arc::as_ptr` derives a raw pointer without
        //   creating a reference tied to the local `arc` binding.
        // - Moving `arc` into `Self._arc` copies its `NonNull` pointer without
        //   moving or invalidating the heap allocation.
        // - If `lock().expect(...)` panics on a poisoned mutex, `expect` drops
        //   the `PoisonError` (and its guard) and exits its frame before
        //   unwinding out to drop `arc`.
        // - `Drop::drop` drops `guard` before field drop glue drops `_arc`, and
        //   both fields are private so callers cannot separate them.
        #[allow(unsafe_code)]
        let guard = MaybeUninit::new(unsafe { &*ptr }.lock().expect("inode mutex poisoned"));
        Self { guard, _arc: arc }
    }
}

impl Deref for InodeLockGuard {
    type Target = Inode;

    fn deref(&self) -> &Inode {
        // SAFETY: `guard` is initialized in `InodeLockGuard::lock` and remains
        // initialized until `Drop::drop`.
        #[allow(unsafe_code)]
        unsafe {
            self.guard.assume_init_ref()
        }
    }
}

impl DerefMut for InodeLockGuard {
    fn deref_mut(&mut self) -> &mut Inode {
        // SAFETY: `guard` is initialized in `InodeLockGuard::lock` and remains
        // initialized until `Drop::drop`.
        #[allow(unsafe_code)]
        unsafe {
            self.guard.assume_init_mut()
        }
    }
}

impl Drop for InodeLockGuard {
    fn drop(&mut self) {
        // SAFETY: `guard` is initialized in `InodeLockGuard::lock` and dropped
        // exactly once here, before `_arc` is dropped by the compiler's field
        // drop glue.
        #[allow(unsafe_code)]
        unsafe {
            self.guard.assume_init_drop();
        }
    }
}

/// Locked parent directory and child/target inode, shared by `link`, `unlink`,
/// `rmdir`, and same-directory `rename` without overwrite.
pub struct LockedParentChild {
    /// Guaranteed to be a directory when returned by `lock_for_remove_entry`
    /// or `lock_for_rename`; callers of `lock_for_link` validate directory
    /// status via `try_as_dir_mut`.
    pub parent: InodeLockGuard,
    /// Child or target inode involved in the operation.
    pub child: InodeLockGuard,
}

/// The topology of the inodes involved in a rename operation.
pub enum LockedRenameTopology {
    /// Source and target parents are the same. Target does not exist.
    SameDirectory(LockedParentChild),
    /// Target exists and refers to the same inode as the source child (for
    /// example, `rename("a", "a")` or renaming between two hard links to the
    /// same file in the same or different directories).
    NoOp {
        /// Source parent directory (also target parent when `tgt_parent` is
        /// `None`).
        src_parent: InodeLockGuard,
        /// Target parent directory when renaming across directories.
        tgt_parent: Option<InodeLockGuard>,
        /// Existing entry matching both source and target.
        child: InodeLockGuard,
    },
    /// Source and target parents are the same. Target exists and is NOT the
    /// source child.
    SameDirectoryOverwrite {
        /// Guaranteed to be a directory.
        parent: InodeLockGuard,
        /// Source child being moved.
        src_child: InodeLockGuard,
        /// Existing target child being replaced.
        tgt_child: InodeLockGuard,
    },
    /// Source and target parents are different. Target does not exist.
    Distinct {
        /// Guaranteed to be a directory.
        src_parent: InodeLockGuard,
        /// Guaranteed to be a directory.
        tgt_parent: InodeLockGuard,
        /// Source child being moved.
        src_child: InodeLockGuard,
    },
    /// Source and target parents are different. Target exists and is distinct
    /// from the source child and parents.
    DistinctOverwrite {
        /// Guaranteed to be a directory.
        src_parent: InodeLockGuard,
        /// Guaranteed to be a directory.
        tgt_parent: InodeLockGuard,
        /// Source child being moved.
        src_child: InodeLockGuard,
        /// Existing target child being replaced.
        tgt_child: InodeLockGuard,
    },
    /// Source child is the target parent (for example, `mv a a/b`).
    IntoSelf {
        /// Source parent directory.
        src_parent: InodeLockGuard,
        /// Inode that is both the source child and the target parent.
        child_is_tgt_parent: InodeLockGuard,
    },
    /// Target child is the source parent (for example, `mv a/b a`).
    RenameToParent {
        /// Inode that is both the source parent and the target child.
        src_parent_is_tgt_child: InodeLockGuard,
        /// Target parent directory.
        tgt_parent: InodeLockGuard,
        /// Source child being moved.
        src_child: InodeLockGuard,
    },
}

impl LockedRenameTopology {
    /// Returns a mutable reference to the source child inode for standard
    /// rename topologies, or `None` for invalid aliasing cases (`IntoSelf`,
    /// `RenameToParent`).
    pub fn src_child_mut(&mut self) -> Option<&mut Inode> {
        match self {
            Self::SameDirectory(LockedParentChild { child, .. }) | Self::NoOp { child, .. } => {
                Some(child)
            }
            Self::SameDirectoryOverwrite { src_child, .. }
            | Self::Distinct { src_child, .. }
            | Self::DistinctOverwrite { src_child, .. } => Some(src_child),
            Self::IntoSelf { .. } | Self::RenameToParent { .. } => None,
        }
    }

    /// Returns `true` if the rename operation renames or overwrites any
    /// directory inode.
    pub fn renames_directory(&self) -> bool {
        match self {
            Self::SameDirectory(LockedParentChild { child, .. }) => child.is_dir(),
            Self::Distinct { src_child, .. } => src_child.is_dir(),
            Self::SameDirectoryOverwrite {
                src_child,
                tgt_child,
                ..
            }
            | Self::DistinctOverwrite {
                src_child,
                tgt_child,
                ..
            } => src_child.is_dir() || tgt_child.is_dir(),
            _ => false,
        }
    }
}

/// Acquires locks on up to 4 inodes in ascending [`InodeId`] order.
/// If any of the inodes do not exist, returns `NotFound`.
fn acquire_locks_once(
    context: &FsContext<'_>,
    ids: &[InodeId],
) -> VfsResult<HashMap<InodeId, InodeLockGuard>> {
    assert!(ids.len() <= 4, "acquire_locks_once supports at most 4 IDs");
    let mut sorted_ids = [InodeId::new(0); 4];
    sorted_ids[..ids.len()].copy_from_slice(ids);
    let sorted = &mut sorted_ids[..ids.len()];
    sorted.sort_unstable();

    let mut guards = HashMap::with_capacity(sorted.len());
    let mut prev = None;
    for &id in &*sorted {
        if prev == Some(id) {
            continue;
        }
        prev = Some(id);

        let arc = context
            .inode_store
            .get_inode(id)
            .ok_or_else(VfsError::not_found)?;
        guards.insert(id, InodeLockGuard::lock(arc));
    }

    Ok(guards)
}

/// Acquires all inodes involved in renaming `src_parent/src_name` to
/// `tgt_parent/tgt_name` in canonical [`InodeId`] order, retrying if the
/// directory entries change concurrently between lookup and lock acquisition.
pub fn lock_for_rename(
    context: &FsContext<'_>,
    src_parent: InodeId,
    src_name: &OsStr,
    tgt_parent: InodeId,
    tgt_name: &OsStr,
) -> VfsResult<LockedRenameTopology> {
    loop {
        // A. Optimistic Lookup
        let src_child_id = optimistic_lookup(context, src_parent, src_name)?.ok_or_else(|| {
            VfsError::not_found_with_message(format!(
                "{} not found in parent directory",
                src_name.to_string_lossy()
            ))
        })?;
        let tgt_child_id = optimistic_lookup(context, tgt_parent, tgt_name)?;

        // B. Acquire Locks
        let mut id_buf = [src_parent, tgt_parent, src_child_id, src_parent];
        let ids = match tgt_child_id {
            Some(id) => {
                id_buf[3] = id;
                &id_buf[..4]
            }
            None => &id_buf[..3],
        };

        let mut guards = acquire_locks_once(context, ids)?;

        // C. Double Check
        if !verify_child(
            context,
            src_parent,
            src_name,
            Some(src_child_id),
            &mut guards,
        )? {
            continue;
        }
        if !verify_child(context, tgt_parent, tgt_name, tgt_child_id, &mut guards)? {
            continue;
        }

        // Reject self-referencing directory entries (e.g., ".").
        if src_child_id == src_parent || tgt_child_id == Some(tgt_parent) {
            return Err(VfsError::from_errno(libc::EINVAL));
        }

        // D. Construct Result
        return Ok(match (src_parent == tgt_parent, tgt_child_id) {
            // --- 1. Same-Inode No-Op (same dir or cross-dir hard links) ---
            (_, Some(t_id)) if t_id == src_child_id => LockedRenameTopology::NoOp {
                src_parent: guards.remove(&src_parent).unwrap(),
                tgt_parent: (src_parent != tgt_parent).then(|| guards.remove(&tgt_parent).unwrap()),
                child: guards.remove(&src_child_id).unwrap(),
            },

            // --- 2. Same Directory Cases ---
            (true, Some(t_id)) => LockedRenameTopology::SameDirectoryOverwrite {
                parent: guards.remove(&src_parent).unwrap(),
                src_child: guards.remove(&src_child_id).unwrap(),
                tgt_child: guards.remove(&t_id).unwrap(),
            },
            (true, None) => LockedRenameTopology::SameDirectory(LockedParentChild {
                parent: guards.remove(&src_parent).unwrap(),
                child: guards.remove(&src_child_id).unwrap(),
            }),

            // --- 3. Distinct Directory (Aliasing) Cases ---
            (false, _) if src_child_id == tgt_parent => LockedRenameTopology::IntoSelf {
                src_parent: guards.remove(&src_parent).unwrap(),
                child_is_tgt_parent: guards.remove(&src_child_id).unwrap(),
            },
            (false, Some(t_id)) if t_id == src_parent => LockedRenameTopology::RenameToParent {
                src_parent_is_tgt_child: guards.remove(&src_parent).unwrap(),
                tgt_parent: guards.remove(&tgt_parent).unwrap(),
                src_child: guards.remove(&src_child_id).unwrap(),
            },

            // --- 4. Distinct Directory (Standard) Cases ---
            (false, Some(t_id)) => LockedRenameTopology::DistinctOverwrite {
                src_parent: guards.remove(&src_parent).unwrap(),
                tgt_parent: guards.remove(&tgt_parent).unwrap(),
                src_child: guards.remove(&src_child_id).unwrap(),
                tgt_child: guards.remove(&t_id).unwrap(),
            },
            (false, None) => LockedRenameTopology::Distinct {
                src_parent: guards.remove(&src_parent).unwrap(),
                tgt_parent: guards.remove(&tgt_parent).unwrap(),
                src_child: guards.remove(&src_child_id).unwrap(),
            },
        });
    }
}

/// Acquires `ino` and `newparent` in canonical [`InodeId`] order for a `link`
/// operation.
pub fn lock_for_link(
    context: &FsContext<'_>,
    ino: InodeId,
    newparent: InodeId,
) -> VfsResult<LockedParentChild> {
    if ino == newparent {
        let inode_arc = context
            .inode_store
            .get_inode(ino)
            .ok_or_else(VfsError::not_found)?;
        let inode = inode_arc.lock().expect("inode mutex poisoned");
        if !inode.is_dir() {
            return Err(VfsError::from_errno(libc::ENOTDIR));
        }
        return Err(VfsError::from_errno(libc::EPERM));
    }

    let mut guards = acquire_locks_once(context, &[ino, newparent])?;

    Ok(LockedParentChild {
        parent: guards.remove(&newparent).unwrap(),
        child: guards.remove(&ino).unwrap(),
    })
}

/// Acquires `parent` and its child `name` in canonical [`InodeId`] order for
/// `unlink` or `rmdir`, retrying if `name` changes concurrently.
pub fn lock_for_remove_entry(
    context: &FsContext<'_>,
    parent: InodeId,
    name: &OsStr,
) -> VfsResult<LockedParentChild> {
    loop {
        let target_id = optimistic_lookup(context, parent, name)?.ok_or_else(|| {
            VfsError::not_found_with_message(format!(
                "{} not found in parent directory",
                name.to_string_lossy()
            ))
        })?;

        let mut guards = acquire_locks_once(context, &[parent, target_id])?;

        if !verify_child(context, parent, name, Some(target_id), &mut guards)? {
            continue;
        }

        // Reject self-referencing directory entries (e.g., ".").
        if target_id == parent {
            return Err(VfsError::from_errno(libc::EINVAL));
        }

        return Ok(LockedParentChild {
            parent: guards.remove(&parent).unwrap(),
            child: guards.remove(&target_id).unwrap(),
        });
    }
}

fn optimistic_lookup(
    context: &FsContext<'_>,
    parent: InodeId,
    name: &OsStr,
) -> VfsResult<Option<InodeId>> {
    let parent_inode_arc = context
        .inode_store
        .get_inode(parent)
        .ok_or_else(VfsError::not_found)?;
    let mut parent_inode = parent_inode_arc.lock().expect("inode mutex poisoned");
    let backend = parent_inode.try_as_dir_mut()?;
    backend.lookup(context, name)
}

fn verify_child(
    context: &FsContext<'_>,
    parent_id: InodeId,
    name: &OsStr,
    expected_child_id: Option<InodeId>,
    guards: &mut HashMap<InodeId, InodeLockGuard>,
) -> VfsResult<bool> {
    let parent_inode = guards.get_mut(&parent_id).unwrap();
    let backend = parent_inode.try_as_dir_mut()?;
    let actual_child_id = backend.lookup(context, name)?;
    Ok(actual_child_id == expected_child_id)
}

/// Upper bound on the parent links [`is_ancestor_or_self`] follows before it
/// reports corruption. Keeps a corrupt parent cycle from looping forever.
const MAX_ANCESTOR_DEPTH: usize = 4096;

/// Filesystem-wide gate for renames that can change directory ancestry.
///
/// Serialises those renames, in the same role as the per-filesystem rename
/// lock in the Linux VFS (`s_vfs_rename_mutex`). A rename must hold the gate
/// while it runs [`is_ancestor_or_self`] and while it changes parent links,
/// so the tree cannot change shape during the ancestor walk.
#[derive(Default)]
pub struct RenameGate(Mutex<()>);

impl RenameGate {
    /// Blocks until the gate is free and returns a guard that releases it on
    /// drop.
    pub fn lock(&self) -> MutexGuard<'_, ()> {
        self.0.lock().expect("rename gate poisoned")
    }
}

/// Returns `true` if `ancestor` is `descendant` itself or one of its
/// ancestors, by following the first parent of each directory upward.
///
/// Used before renaming directory `ancestor` to a location under
/// `descendant`'s parent chain: that rename would detach the subtree and
/// create a cycle, so the caller must reject it with `EINVAL`.
///
/// The caller must hold the [`RenameGate`]. Each inode is locked only while
/// its parent is read, so this function holds no inode locks between steps.
/// Returns `EIO` if the walk exceeds [`MAX_ANCESTOR_DEPTH`] links, which
/// indicates a corrupt parent cycle.
pub fn is_ancestor_or_self(
    context: &FsContext<'_>,
    ancestor: InodeId,
    descendant: InodeId,
) -> VfsResult<bool> {
    let mut current = descendant;
    for _ in 0..MAX_ANCESTOR_DEPTH {
        if current == ancestor {
            return Ok(true);
        }
        if current == InodeId::ROOT {
            return Ok(false);
        }
        let inode_arc = context
            .inode_store
            .get_inode(current)
            .ok_or_else(VfsError::not_found)?;
        let inode = inode_arc.lock().expect("inode mutex poisoned");
        match inode.parents.first() {
            Some(&parent) => current = parent,
            None => return Ok(false),
        }
    }
    Err(VfsError::from_errno(libc::EIO))
}
