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

//! Multi-inode locking for lookup, rename, link, unlink and rmdir (README,
//! "locking.rs").
//! Status: contract; change it only through Bogdan.
//!
//! # Locking rules
//!
//! * **One store-wide lock (C-C).** [`InodeStore`] has a single mutex. Every
//!   function here takes it and returns a [`LockedInodes`] view that only
//!   reaches the inodes the function locked. The README's names
//!   (`acquire_locks_once`, `lock_for_rename`, `lock_for_link`,
//!   `lock_for_remove_entry`) and its seven [`LockedRenameTopology`] cases are
//!   kept, so per-inode locks in ascending [`INodeNo`] order can replace the
//!   single mutex after the demo without changing callers.
//! * **Optimistic lookup.** With per-inode locks the README looks children up
//!   first and verifies them under the locks. With one lock the lookup happens
//!   under it, so no retry is needed.
//! * **Handed-over children.** [`lock_for_lookup`], [`lock_for_rename`] and
//!   [`lock_for_remove_entry`] call the parent's `DirectoryBackend::lookup`.
//!   When it hands over a child it created itself (`LookupResult::new_child`,
//!   for example after hydration), they insert that inode with the parent as
//!   its only parent link and the mount owner ([`InodeStore::owner`]) as its
//!   `uid` and `gid`, never the caller's: the child existed before anyone
//!   looked it up. Every other lookup in vfs_core must go through
//!   [`lock_for_lookup`] for the same reason.
//! * **Cycles.** [`lock_for_rename`] fails with `EINVAL` when the target parent
//!   is the source or lies below it (`mv a a/b/c/d`), checked with
//!   [`LockedInodes::is_ancestor`], which follows parent links of inodes
//!   outside the locked set. With per-inode locks that walk will need a
//!   store-wide rename lock.
//! * **Never nest.** Hold at most one [`LockedInodes`] per thread; the mutex is
//!   not reentrant.
//! * **I/O under the lock.** Contract note: provisional (decision pending with
//!   Bogdan). C-C's "I/O happens outside the store lock" is read as "nothing
//!   that waits on jj-daemon's command flow under the lock". So:
//!   - Outside the lock: a read's fetch that the file backend offers
//!     (`FileBackend::read_fetch`; in jjfsd, for a clean file whose size is
//!     known, the first request for jj-daemon's descriptor of a file larger
//!     than 512 KiB, during which jj-daemon may download the whole file (and
//!     the read's `ReadFile` if no usable descriptor comes), and a `ReadFile`
//!     outside its window and not served by that descriptor). `VfsCore::read`
//!     takes the lock to ask for the fetch, releases it while the fetch runs,
//!     and takes it again to hand the result to `FileBackend::read_fetched`;
//!     only for the first byte of a reply, so a reply never joins bytes from
//!     before and after a change. In between the inode may change in any way.
//!     `read` first checks that the handle is still open and fails with `EBADF`
//!     if not (defensive: the kernel sends no release for a handle with a read
//!     in flight). The backend then keeps the result only if the file is still
//!     what the fetch read (jjfsd: a `ReadFile` reply if the file is clean with
//!     the same file id, which names the content, the same size and the same
//!     origin path, since jj-daemon may answer by path, a failure only if no
//!     other read kept a descriptor or filled the window meanwhile; a
//!     descriptor if the file is clean with the same file id, size and origin
//!     path and no other read answered first, with a descriptor or with a kept
//!     `ReadFile` reply and none); otherwise it drops the result, an error
//!     included (a dropped descriptor closes and gives its overlay slot back),
//!     and `read` runs under the lock as below. The fetch itself holds no lock
//!     of the store and reaches no inode.
//!   - Allowed under the lock: a hydration (`ReadTree`) and the other reads of
//!     a clean file (in jjfsd, a `StatFile` the first time when its size is not
//!     known, jj-daemon's descriptor for a file larger than 512 KiB when the
//!     unlocked answer was dropped or the size was not known, and a `ReadFile`
//!     the backend did not offer as a fetch), done inside backend methods
//!     through `FsContext::block_on` (README, `HydratingDirectoryBackend`).
//!     jj-daemon's `VfsObjects` never waits on its workspace lock. Every call
//!     has a 10 s deadline, but for `ReadFile` it is an idle deadline that each
//!     chunk restarts, and for the descriptor one that each frame restarts:
//!     jj-daemon sends an empty chunk or a `pending` frame only while the
//!     download moves, so a download that stops fails within 10 s, and one that
//!     moves holds the lock until it ends, within jjfsd's `fetch_deadline` for
//!     the whole fetch (2 min plus 1 s per 64 KiB of the file, 1 h when its
//!     size is unknown), which ends a jj-daemon that keeps sending them without
//!     progress and also a real download slower than 64 KiB/s on average. The
//!     provisional decision above covers these calls.
//!   - Also allowed under the lock: a disk `fsync` for an application's `fsync`
//!     or `fdatasync` (`FileBackend::fsync`; jjfsd syncs a dirty file's staging
//!     file, the staging directory and, after the file's first change,
//!     `origins` and the state directory). It can take long for a large file on
//!     a slow disk, and the kernel sends one after each write to an `O_SYNC` or
//!     `O_DSYNC` file, and every other request of the mount waits for it,
//!     whatever the number of request threads. Moving it out of the lock needs
//!     the file opened under the lock, and the copy that replaces a staging
//!     file (`unpin`) synced whenever an `fsync` may be running, not only after
//!     one succeeded.
//!   - Never under the lock: the `Control` stream, snapshot uploads
//!     (`WriteFile`) and kernel invalidations (`InvalidationNotifier`). The
//!     snapshot holds [`lock_all`] only for its walk.
//!   - The FUSE adapter runs `AdapterConfig::n_threads` request threads (1 by
//!     default; jjfsd's `--fuse-threads`, 8 by default on Linux). With more
//!     than one, a read waiting on its fetch lets the others run. Every other
//!     locked step above holds the one lock for its whole duration, so its
//!     waits still serialize the mount.
//! * **Threads.** FUSE callbacks take the lock on fuser's threads. Tokio tasks
//!   (the `Control` stream) take it only inside `spawn_blocking`.

use std::ffi::OsStr;
use std::sync::MutexGuard;

use crate::backends::LookupResult;
use crate::error::VfsError;
use crate::error::VfsErrorKind;
use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::inode::Inode;
use crate::inode::InodeKind;
use crate::inode_store::InodeStore;
use crate::inode_store::StoreState;
use crate::types::INodeNo;
use crate::user_context::UserContext;

/// A view of the locked inodes. Dropping it releases the lock.
pub struct LockedInodes<'a> {
    state: MutexGuard<'a, StoreState>,
    owner: UserContext,
    /// Sorted and deduplicated. `None` means every inode (see [`lock_all`]).
    locked: Option<Vec<INodeNo>>,
}

impl<'a> LockedInodes<'a> {
    fn new(store: &'a InodeStore, locked: Option<Vec<INodeNo>>) -> VfsResult<Self> {
        Ok(Self {
            state: store.lock_state()?,
            owner: store.owner(),
            locked,
        })
    }

    fn check_locked(&self, ino: INodeNo) -> VfsResult<()> {
        match &self.locked {
            Some(locked) if locked.binary_search(&ino).is_err() => Err(VfsError::internal(
                format!("inode {ino} is not locked by this view"),
            )),
            _ => Ok(()),
        }
    }

    fn add_locked(&mut self, ino: INodeNo) {
        if let Some(locked) = &mut self.locked
            && let Err(position) = locked.binary_search(&ino)
        {
            locked.insert(position, ino);
        }
    }

    fn require(&self, ino: INodeNo) -> VfsResult<()> {
        if self.state.inodes.contains_key(&ino) {
            Ok(())
        } else {
            Err(VfsError::not_found_with_message(format!("no inode {ino}")))
        }
    }

    /// The inode numbers this view reaches; `None` for every inode.
    pub fn locked(&self) -> Option<&[INodeNo]> {
        self.locked.as_deref()
    }

    /// Returns a locked inode. Fails with `NotFound` if no such inode exists
    /// and with `Internal` if `ino` was not locked by this view.
    pub fn get(&self, ino: INodeNo) -> VfsResult<&Inode> {
        self.check_locked(ino)?;
        self.state
            .inodes
            .get(&ino)
            .ok_or_else(|| VfsError::not_found_with_message(format!("no inode {ino}")))
    }

    /// Mutable form of [`Self::get`].
    pub fn get_mut(&mut self, ino: INodeNo) -> VfsResult<&mut Inode> {
        self.check_locked(ino)?;
        self.state
            .inodes
            .get_mut(&ino)
            .ok_or_else(|| VfsError::not_found_with_message(format!("no inode {ino}")))
    }

    /// Several distinct locked inodes at once, for operations that change a
    /// parent and a child together. Fails with `Internal` on duplicates.
    pub fn get_disjoint_mut<const N: usize>(
        &mut self,
        inos: [INodeNo; N],
    ) -> VfsResult<[&mut Inode; N]> {
        for (i, ino) in inos.iter().enumerate() {
            self.check_locked(*ino)?;
            self.require(*ino)?;
            if inos[..i].contains(ino) {
                return Err(VfsError::internal(format!("inode {ino} requested twice")));
            }
        }
        // TODO(after demo): with per-inode locks, return guards instead of
        // borrowing from one map.
        let found = self.state.inodes.get_disjoint_mut(inos.each_ref());
        // Every inode was checked above, so none is missing.
        Ok(found.map(|inode| inode.expect("checked to exist")))
    }

    /// Inserts a newly created inode and adds it to this view. Fails with
    /// `AlreadyExists` if the number is taken.
    pub fn insert(&mut self, inode: Inode) -> VfsResult<()> {
        let ino = inode.id;
        if self.state.inodes.contains_key(&ino) {
            return Err(VfsError::already_exists(format!("inode {ino} exists")));
        }
        self.state.inodes.insert(ino, inode);
        self.add_locked(ino);
        Ok(())
    }

    /// Removes an inode. Only to roll back a creation that failed before the
    /// kernel saw the inode (README, `remove_inode`).
    pub fn remove_inode(&mut self, ino: INodeNo) -> Option<Inode> {
        if let Some(locked) = &mut self.locked {
            locked.retain(|locked| *locked != ino);
        }
        self.state.inodes.remove(&ino)
    }

    // TODO(after demo): with per-inode locks this walk reads unlocked inodes;
    // it will need a store-wide rename lock (as Linux's `s_vfs_rename_mutex`).
    /// Whether `ancestor` is `descendant` or lies above it, following the
    /// first parent link (directories have exactly one). Reads inodes
    /// outside the locked set. Fails with `NotFound` for an unknown inode.
    pub fn is_ancestor(&self, ancestor: INodeNo, descendant: INodeNo) -> VfsResult<bool> {
        let mut current = descendant;
        // A parent chain longer than the store is a corrupt cycle.
        for _ in 0..=self.state.inodes.len() {
            if current == ancestor {
                return Ok(true);
            }
            let inode =
                self.state.inodes.get(&current).ok_or_else(|| {
                    VfsError::not_found_with_message(format!("no inode {current}"))
                })?;
            match inode.parents.first() {
                Some(parent) => current = *parent,
                None => return Ok(false),
            }
        }
        Err(VfsError::internal("cycle in parent links"))
    }

    /// Looks `name` up in `parent`, registers a handed-over child as owned by
    /// the mount owner, and adds the child to this view.
    fn lookup_child(
        &mut self,
        context: &FsContext<'_>,
        parent: INodeNo,
        name: &OsStr,
    ) -> VfsResult<INodeNo> {
        let inode = self
            .state
            .inodes
            .get_mut(&parent)
            .ok_or_else(|| VfsError::not_found_with_message(format!("no inode {parent}")))?;
        let LookupResult { ino, new_child } = match &mut inode.kind {
            InodeKind::Directory { backend } => backend.lookup(context, name)?,
            _ => {
                return Err(VfsError::invalid_argument("not a directory").with_errno(libc::ENOTDIR));
            }
        };
        match new_child {
            Some(child) => {
                let inode = Inode::new(ino, Some(parent), &self.owner, child.into());
                self.insert(inode)?;
            }
            None => {
                // TODO(after demo): a directory that names an inode the store
                // lost is a bug; consider re-registering instead of failing.
                if !self.state.inodes.contains_key(&ino) {
                    return Err(VfsError::internal(format!(
                        "directory {parent} returned inode {ino}, which is not in the store"
                    )));
                }
                self.add_locked(ino);
            }
        }
        Ok(ino)
    }
}

/// The seven rename cases (README, "All 7 `LockedRenameTopology` cases").
/// Fields are inode numbers; the inodes themselves are reached through the
/// [`LockedInodes`] in [`LockedRename`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockedRenameTopology {
    /// Same parent; the target name does not exist.
    SameDirectory { parent: INodeNo, src_child: INodeNo },
    /// Same parent; the target is the source itself (`rename("a", "a")`).
    NoOp { parent: INodeNo, child: INodeNo },
    /// Same parent; the target is another inode.
    SameDirectoryOverwrite {
        parent: INodeNo,
        src_child: INodeNo,
        tgt_child: INodeNo,
    },
    /// Different parents; the target name does not exist.
    Distinct {
        src_parent: INodeNo,
        tgt_parent: INodeNo,
        src_child: INodeNo,
    },
    /// Different parents; the target exists and is not the source parent.
    DistinctOverwrite {
        src_parent: INodeNo,
        tgt_parent: INodeNo,
        src_child: INodeNo,
        tgt_child: INodeNo,
    },
    /// The target parent is the source child (`mv a a/b`). Kept for the
    /// README's list; [`lock_for_rename`] never returns it, because it fails
    /// every move into the source's own subtree with `EINVAL` first.
    IntoSelf {
        src_parent: INodeNo,
        src_child: INodeNo,
    },
    /// The target child is the source parent (`mv a/b a`). A plain rename
    /// fails with `ENOTEMPTY` (the target directory holds the source);
    /// `RENAME_EXCHANGE` fails with `EINVAL` (it would move `a` into its own
    /// child). vfs_core decides, with [`LockedInodes::is_ancestor`] for the
    /// exchange case in general.
    RenameToParent {
        src_parent: INodeNo,
        tgt_parent: INodeNo,
        src_child: INodeNo,
    },
}

impl LockedRenameTopology {
    /// Picks the case from the inodes involved. `tgt_child` is `None` when
    /// the target name does not exist. The cycle cases are checked first,
    /// then the same-parent cases.
    pub fn classify(
        src_parent: INodeNo,
        src_child: INodeNo,
        tgt_parent: INodeNo,
        tgt_child: Option<INodeNo>,
    ) -> Self {
        use LockedRenameTopology::*;
        if src_parent == tgt_parent {
            return match tgt_child {
                None => SameDirectory {
                    parent: src_parent,
                    src_child,
                },
                Some(tgt_child) if tgt_child == src_child => NoOp {
                    parent: src_parent,
                    child: src_child,
                },
                Some(tgt_child) => SameDirectoryOverwrite {
                    parent: src_parent,
                    src_child,
                    tgt_child,
                },
            };
        }
        if src_child == tgt_parent {
            return IntoSelf {
                src_parent,
                src_child,
            };
        }
        match tgt_child {
            Some(tgt_child) if tgt_child == src_parent => RenameToParent {
                src_parent,
                tgt_parent,
                src_child,
            },
            Some(tgt_child) => DistinctOverwrite {
                src_parent,
                tgt_parent,
                src_child,
                tgt_child,
            },
            None => Distinct {
                src_parent,
                tgt_parent,
                src_child,
            },
        }
    }

    /// The inodes this case locks, ascending and without duplicates: the
    /// canonical order the README's `acquire_locks_once` uses.
    pub fn inodes(&self) -> Vec<INodeNo> {
        use LockedRenameTopology::*;
        let mut inodes = match *self {
            SameDirectory { parent, src_child } => vec![parent, src_child],
            NoOp { parent, child } => vec![parent, child],
            SameDirectoryOverwrite {
                parent,
                src_child,
                tgt_child,
            } => vec![parent, src_child, tgt_child],
            Distinct {
                src_parent,
                tgt_parent,
                src_child,
            } => vec![src_parent, tgt_parent, src_child],
            DistinctOverwrite {
                src_parent,
                tgt_parent,
                src_child,
                tgt_child,
            } => vec![src_parent, tgt_parent, src_child, tgt_child],
            IntoSelf {
                src_parent,
                src_child,
            } => vec![src_parent, src_child],
            RenameToParent {
                src_parent,
                tgt_parent,
                src_child,
            } => vec![src_parent, tgt_parent, src_child],
        };
        inodes.sort_unstable();
        inodes.dedup();
        inodes
    }
}

/// The locks held for a rename and its case.
pub struct LockedRename<'a> {
    pub topology: LockedRenameTopology,
    pub inodes: LockedInodes<'a>,
}

/// The locks held for an unlink or rmdir.
pub struct LockedRemoveEntry<'a> {
    pub parent: INodeNo,
    pub child: INodeNo,
    pub inodes: LockedInodes<'a>,
}

/// Locks `inos` (sorted and deduplicated first). Fails with `NotFound` if
/// one does not exist.
pub fn acquire_locks_once<'a>(
    store: &'a InodeStore,
    inos: &[INodeNo],
) -> VfsResult<LockedInodes<'a>> {
    let mut sorted = inos.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let locked = LockedInodes::new(store, Some(sorted.clone()))?;
    for ino in sorted {
        locked.require(ino)?;
    }
    Ok(locked)
}

/// Locks one inode.
pub fn lock_inode(store: &InodeStore, ino: INodeNo) -> VfsResult<LockedInodes<'_>> {
    acquire_locks_once(store, &[ino])
}

/// Locks every inode, for the snapshot walk and checkout. README silent;
/// chosen by us. With per-inode locks this becomes an exclusive lock on the
/// whole store. Hold it only for the walk, never across uploads.
// TODO(after demo): a poisoned store lock fails every later call with
// `Internal`; decide whether jjfsd should unmount instead.
pub fn lock_all(store: &InodeStore) -> VfsResult<LockedInodes<'_>> {
    LockedInodes::new(store, None)
}

/// Locks `parent` and its child `name`, registering the child if the
/// directory hands it over. Fails with `NotFound` if `parent` or the child
/// does not exist, and with `ENOTDIR` if `parent` is not a directory.
/// README silent; chosen by us, so that every lookup registers children the
/// same way.
pub fn lock_for_lookup<'a>(
    store: &'a InodeStore,
    context: &FsContext<'_>,
    parent: INodeNo,
    name: &OsStr,
) -> VfsResult<(INodeNo, LockedInodes<'a>)> {
    let mut locked = acquire_locks_once(store, &[parent])?;
    let child = locked.lookup_child(context, parent, name)?;
    Ok((child, locked))
}

/// Locks the inodes of `rename(src_parent/src_name, tgt_parent/tgt_name)`
/// and classifies the case, registering handed-over children. Fails with
/// `NotFound` if the source does not exist, and with `EINVAL` if the target
/// parent is the source or lies below it, at any depth.
pub fn lock_for_rename<'a>(
    store: &'a InodeStore,
    context: &FsContext<'_>,
    src_parent: INodeNo,
    src_name: &OsStr,
    tgt_parent: INodeNo,
    tgt_name: &OsStr,
) -> VfsResult<LockedRename<'a>> {
    let mut locked = acquire_locks_once(store, &[src_parent, tgt_parent])?;
    let src_child = locked.lookup_child(context, src_parent, src_name)?;
    let tgt_child = match locked.lookup_child(context, tgt_parent, tgt_name) {
        Ok(child) => Some(child),
        Err(error) if error.kind() == VfsErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if locked.is_ancestor(src_child, tgt_parent)? {
        return Err(VfsError::invalid_argument(
            "cannot move a directory into its own subtree",
        ));
    }
    let topology = LockedRenameTopology::classify(src_parent, src_child, tgt_parent, tgt_child);
    Ok(LockedRename {
        topology,
        inodes: locked,
    })
}

/// Locks `ino` and `new_parent` for a hard link (README). Fails with
/// `NotFound` if either does not exist.
pub fn lock_for_link(
    store: &InodeStore,
    ino: INodeNo,
    new_parent: INodeNo,
) -> VfsResult<LockedInodes<'_>> {
    acquire_locks_once(store, &[ino, new_parent])
}

/// Locks `parent` and the child named `name`, for unlink and rmdir,
/// registering the child if the directory hands it over. Fails with
/// `NotFound` if there is no such child.
pub fn lock_for_remove_entry<'a>(
    store: &'a InodeStore,
    context: &FsContext<'_>,
    parent: INodeNo,
    name: &OsStr,
) -> VfsResult<LockedRemoveEntry<'a>> {
    let (child, inodes) = lock_for_lookup(store, context, parent, name)?;
    Ok(LockedRemoveEntry {
        parent,
        child,
        inodes,
    })
}
