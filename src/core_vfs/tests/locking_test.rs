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

use std::collections::HashMap;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Barrier;
use std::time::SystemTime;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::OpendirResult;
use crate::core_vfs::backends::ReaddirCallback;
use crate::core_vfs::backends::StaticFile;
use crate::core_vfs::clock::RealClock;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::extensions::Extensions;
use crate::core_vfs::fs_context::FsContext;
use crate::core_vfs::inode::Inode;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use crate::core_vfs::inode_store::InodeStore;
use crate::core_vfs::locking::LockedParentChild;
use crate::core_vfs::locking::LockedRenameTopology;
use crate::core_vfs::locking::MAX_LOCK_RETRIES;
use crate::core_vfs::locking::RenameGate;
use crate::core_vfs::locking::is_ancestor_or_self;
use crate::core_vfs::locking::lock_for_link;
use crate::core_vfs::locking::lock_for_remove_entry;
use crate::core_vfs::locking::lock_for_rename;
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::user_context::UserContext;

/// Minimal in-memory directory backend that supports scripted per-name lookup
/// outcomes (for testing retries and error propagation during `verify_child`).
struct ScriptedDir {
    entries: HashMap<OsString, InodeId>,
    scripted: HashMap<OsString, VecDeque<VfsResult<Option<InodeId>>>>,
}

impl ScriptedDir {
    fn new(entries: impl IntoIterator<Item = (&'static str, InodeId)>) -> Self {
        Self {
            entries: entries
                .into_iter()
                .map(|(k, v)| (OsString::from(k), v))
                .collect(),
            scripted: HashMap::new(),
        }
    }

    fn with_script(
        mut self,
        name: &str,
        responses: impl IntoIterator<Item = VfsResult<Option<InodeId>>>,
    ) -> Self {
        self.scripted
            .insert(OsString::from(name), responses.into_iter().collect());
        self
    }
}

impl DirectoryBackend for ScriptedDir {
    fn is_empty(&mut self, _context: &FsContext<'_>) -> VfsResult<bool> {
        Ok(self.entries.is_empty())
    }

    fn lookup(&mut self, _context: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>> {
        if let Some(queue) = self.scripted.get_mut(name)
            && let Some(next) = queue.pop_front()
        {
            return next;
        }
        Ok(self.entries.get(name).copied())
    }

    fn find_name_by_inode(
        &mut self,
        _context: &FsContext<'_>,
        _child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        unimplemented!()
    }

    fn opendir(&mut self, _context: &FsContext<'_>, _flags: OpenFlags) -> VfsResult<OpendirResult> {
        unimplemented!()
    }

    fn releasedir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
    ) -> VfsResult<()> {
        unimplemented!()
    }

    fn readdir(
        &mut self,
        _context: &FsContext<'_>,
        _directory_handle: FileHandle,
        _parent_ino: InodeId,
        _offset: u64,
        _reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        unimplemented!()
    }

    fn add_child(
        &mut self,
        _context: &FsContext<'_>,
        name: OsString,
        inode_id: InodeId,
        _file_type: FileType,
    ) -> VfsResult<()> {
        self.entries.insert(name, inode_id);
        Ok(())
    }

    fn remove_child(
        &mut self,
        _context: &FsContext<'_>,
        name: &OsStr,
    ) -> VfsResult<Option<InodeId>> {
        Ok(self.entries.remove(name))
    }

    fn mknod(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        unimplemented!()
    }

    fn mkdir(&mut self, _context: &FsContext<'_>, _name: &OsStr, _mode: u32) -> VfsResult<InodeId> {
        unimplemented!()
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        unimplemented!()
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        unimplemented!()
    }

    fn symlink(
        &mut self,
        _context: &FsContext<'_>,
        _link_name: &OsStr,
        _target: &OsStr,
    ) -> VfsResult<InodeId> {
        unimplemented!()
    }
}

struct LockingHarness {
    store: InodeStore,
    extensions: Extensions,
    clock: RealClock,
    rt: tokio::runtime::Runtime,
}

impl LockingHarness {
    fn new() -> Self {
        let store = InodeStore::new(SequentialInodeIdAllocator::starting_at(10));
        let extensions = Extensions::empty();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        Self {
            store,
            extensions,
            clock: RealClock,
            rt,
        }
    }

    fn ctx(&self) -> FsContext<'_> {
        FsContext {
            user_context: UserContext::new(0, 0),
            inode_store: &self.store,
            clock: &self.clock,
            extensions: &self.extensions,
            rt: self.rt.handle(),
        }
    }

    fn add_dir(&self, id: InodeId, dir: ScriptedDir) {
        self.store.store_inode(Inode::new(
            &UserContext::new(0, 0),
            id,
            vec![],
            InodeKind::Directory {
                backend: Box::new(dir),
            },
            FileType::Directory,
        ));
    }

    fn add_file(&self, id: InodeId) {
        self.store.store_inode(Inode::new(
            &UserContext::new(0, 0),
            id,
            vec![],
            InodeKind::File {
                backend: Box::new(StaticFile::new(vec![])),
                open_count: 0,
            },
            FileType::RegularFile,
        ));
    }
}

/// Adds a directory whose single parent is `parent` (the root has none).
fn add_dir_under(h: &LockingHarness, id: InodeId, parents: Vec<InodeId>) {
    h.store.store_inode(Inode::new(
        &UserContext::new(0, 0),
        id,
        parents,
        InodeKind::Directory {
            backend: Box::new(ScriptedDir::new([])),
        },
        FileType::Directory,
    ));
}

#[test]
fn is_ancestor_or_self_follows_parent_chain() {
    // root <- a <- b <- c, and root <- x.
    let h = LockingHarness::new();
    let a = InodeId::new(10);
    let b = InodeId::new(11);
    let c = InodeId::new(12);
    let x = InodeId::new(13);
    add_dir_under(&h, InodeId::ROOT, vec![]);
    add_dir_under(&h, a, vec![InodeId::ROOT]);
    add_dir_under(&h, b, vec![a]);
    add_dir_under(&h, c, vec![b]);
    add_dir_under(&h, x, vec![InodeId::ROOT]);
    let ctx = h.ctx();

    assert!(is_ancestor_or_self(&ctx, a, c).unwrap());
    assert!(is_ancestor_or_self(&ctx, InodeId::ROOT, c).unwrap());
    assert!(is_ancestor_or_self(&ctx, c, c).unwrap());
    assert!(!is_ancestor_or_self(&ctx, c, a).unwrap());
    assert!(!is_ancestor_or_self(&ctx, x, c).unwrap());
}

#[test]
fn is_ancestor_or_self_reports_eio_on_parent_cycle() {
    // A directory whose parent is itself: the walk never reaches the root.
    let h = LockingHarness::new();
    let a = InodeId::new(10);
    let x = InodeId::new(13);
    add_dir_under(&h, InodeId::ROOT, vec![]);
    add_dir_under(&h, a, vec![a]);
    add_dir_under(&h, x, vec![InodeId::ROOT]);
    let ctx = h.ctx();

    let err = is_ancestor_or_self(&ctx, x, a).err().unwrap();
    assert_eq!(err.errno(), libc::EIO);
}

#[test]
fn rename_gate_can_be_locked_again_after_release() {
    let gate = RenameGate::default();
    drop(gate.lock());
    drop(gate.lock());
}

#[test]
fn lock_for_rename_propagates_verify_child_lookup_errors() {
    let h = LockingHarness::new();
    let d1 = InodeId::new(1);
    let d2 = InodeId::new(2);
    let f = InodeId::new(3);

    // Target lookup returns Ok(None) during optimistic lookup, then Err(EIO)
    // during verify_child. Previously `.ok().flatten()` treated Err(EIO) as
    // None == None and silently succeeded.
    h.add_dir(d1, ScriptedDir::new([("f", f)]));
    h.add_dir(
        d2,
        ScriptedDir::new([]).with_script("dst", [Ok(None), Err(VfsError::from_errno(libc::EIO))]),
    );
    h.add_file(f);
    let ctx = h.ctx();

    let err = lock_for_rename(&ctx, d1, OsStr::new("f"), d2, OsStr::new("dst"))
        .err()
        .unwrap();
    assert_eq!(err.errno(), libc::EIO);

    // Source verify_child error (expected_child_id = Some(f)) also propagates
    // instead of retrying infinitely.
    let d3 = InodeId::new(4);
    h.add_dir(
        d3,
        ScriptedDir::new([]).with_script("f", [Ok(Some(f)), Err(VfsError::from_errno(libc::EIO))]),
    );
    let err = lock_for_rename(&ctx, d3, OsStr::new("f"), d1, OsStr::new("new"))
        .err()
        .unwrap();
    assert_eq!(err.errno(), libc::EIO);
}

#[test]
fn lock_for_rename_retries_on_concurrent_change() {
    let h = LockingHarness::new();
    let d1 = InodeId::new(1);
    let f1 = InodeId::new(2);
    let f2 = InodeId::new(3);

    h.add_dir(
        d1,
        ScriptedDir::new([("src", f2)]).with_script(
            "src",
            [Ok(Some(f1)), Ok(Some(f2)), Ok(Some(f2)), Ok(Some(f2))],
        ),
    );
    h.add_file(f1);
    h.add_file(f2);
    let ctx = h.ctx();

    let topo = lock_for_rename(&ctx, d1, OsStr::new("src"), d1, OsStr::new("dst")).unwrap();
    assert!(matches!(
        topo,
        LockedRenameTopology::SameDirectory(LockedParentChild { parent, child })
            if parent.id == d1 && child.id == f2
    ));
}

#[test]
fn lock_for_rename_gives_up_with_eagain_after_retry_cap() {
    let h = LockingHarness::new();
    let d1 = InodeId::new(1);
    let f1 = InodeId::new(2);
    let f2 = InodeId::new(3);

    // Each attempt makes two lookups of "src": the optimistic one returns f1
    // and the verify one returns f2, so every attempt is rejected. A cap of
    // MAX_LOCK_RETRIES attempts must end with EAGAIN, not an infinite loop.
    let script = (0..MAX_LOCK_RETRIES).flat_map(|_| [Ok(Some(f1)), Ok(Some(f2))]);
    h.add_dir(d1, ScriptedDir::new([]).with_script("src", script));
    h.add_file(f1);
    h.add_file(f2);
    let ctx = h.ctx();

    let err = lock_for_rename(&ctx, d1, OsStr::new("src"), d1, OsStr::new("dst"))
        .err()
        .unwrap();
    assert_eq!(err.errno(), libc::EAGAIN);
}

#[test]
fn lock_for_remove_entry_gives_up_with_eagain_after_retry_cap() {
    let h = LockingHarness::new();
    let dir = InodeId::new(1);
    let f1 = InodeId::new(2);
    let f2 = InodeId::new(3);

    let script = (0..MAX_LOCK_RETRIES).flat_map(|_| [Ok(Some(f1)), Ok(Some(f2))]);
    h.add_dir(dir, ScriptedDir::new([]).with_script("name", script));
    h.add_file(f1);
    h.add_file(f2);
    let ctx = h.ctx();

    let err = lock_for_remove_entry(&ctx, dir, OsStr::new("name"))
        .err()
        .unwrap();
    assert_eq!(err.errno(), libc::EAGAIN);
}

#[test]
fn lock_for_remove_entry_propagates_verify_child_error_and_retries() {
    let h = LockingHarness::new();
    let dir = InodeId::new(1);
    let f1 = InodeId::new(2);
    let f2 = InodeId::new(3);

    h.add_dir(
        dir,
        ScriptedDir::new([("f", f2)])
            .with_script(
                "retry",
                [Ok(Some(f1)), Ok(Some(f2)), Ok(Some(f2)), Ok(Some(f2))],
            )
            .with_script("err", [Ok(Some(f1)), Err(VfsError::from_errno(libc::EIO))]),
    );
    h.add_file(f1);
    h.add_file(f2);
    let ctx = h.ctx();

    let topo = lock_for_remove_entry(&ctx, dir, OsStr::new("retry")).unwrap();
    assert_eq!(topo.child.id, f2);
    drop(topo);

    let err = lock_for_remove_entry(&ctx, dir, OsStr::new("err"))
        .err()
        .unwrap();
    assert_eq!(err.errno(), libc::EIO);
}

#[test]
fn lock_for_rename_noop_same_dir_and_cross_dir_hardlinks() {
    let h = LockingHarness::new();
    let d1 = InodeId::new(1);
    let d2 = InodeId::new(2);
    let f = InodeId::new(3);

    h.add_dir(d1, ScriptedDir::new([("a", f), ("b", f)]));
    h.add_dir(d2, ScriptedDir::new([("c", f)]));
    h.add_file(f);
    let ctx = h.ctx();

    let topo = lock_for_rename(&ctx, d1, OsStr::new("a"), d1, OsStr::new("a")).unwrap();
    assert!(matches!(
        &topo,
        LockedRenameTopology::NoOp { src_parent, tgt_parent: None, child }
            if src_parent.id == d1 && child.id == f
    ));
    drop(topo);

    let topo = lock_for_rename(&ctx, d1, OsStr::new("a"), d1, OsStr::new("b")).unwrap();
    assert!(matches!(
        &topo,
        LockedRenameTopology::NoOp { src_parent, tgt_parent: None, child }
            if src_parent.id == d1 && child.id == f
    ));
    drop(topo);

    let mut topo = lock_for_rename(&ctx, d1, OsStr::new("a"), d2, OsStr::new("c")).unwrap();
    assert!(!topo.renames_directory());
    assert_eq!(topo.src_child_mut().unwrap().id, f);
    assert!(matches!(
        &topo,
        LockedRenameTopology::NoOp { src_parent, tgt_parent: Some(tp), child }
            if src_parent.id == d1 && tp.id == d2 && child.id == f
    ));
}

#[test]
fn lock_for_rename_all_320_aliasing_partitions_never_panic_or_leak_locks() {
    let all_ids = [
        InodeId::new(1),
        InodeId::new(2),
        InodeId::new(3),
        InodeId::new(4),
    ];
    let tgt_options = [
        None,
        Some(all_ids[0]),
        Some(all_ids[1]),
        Some(all_ids[2]),
        Some(all_ids[3]),
    ];

    for &sp in &all_ids {
        for &tp in &all_ids {
            for &sc in &all_ids {
                for &tc in &tgt_options {
                    let h = LockingHarness::new();
                    for &id in &all_ids {
                        let mut entries = Vec::new();
                        if id == sp {
                            entries.push(("src", sc));
                        }
                        if id == tp
                            && let Some(t) = tc
                        {
                            entries.push(("tgt", t));
                        }
                        h.add_dir(id, ScriptedDir::new(entries));
                    }
                    let ctx = h.ctx();

                    let res = lock_for_rename(&ctx, sp, OsStr::new("src"), tp, OsStr::new("tgt"));
                    if sc == sp || tc == Some(tp) {
                        let err = res
                            .err()
                            .expect("self-referencing entry must return EINVAL");
                        assert_eq!(err.errno(), libc::EINVAL);
                    } else {
                        let topo = res.expect("non-self-referencing partition must succeed");
                        let held_ids: Vec<InodeId> = match &topo {
                            LockedRenameTopology::SameDirectory(LockedParentChild {
                                parent,
                                child,
                            }) => vec![parent.id, child.id],
                            LockedRenameTopology::NoOp {
                                src_parent,
                                tgt_parent,
                                child,
                            } => {
                                let mut v = vec![src_parent.id, child.id];
                                if let Some(tp) = tgt_parent {
                                    v.push(tp.id);
                                }
                                v
                            }
                            LockedRenameTopology::SameDirectoryOverwrite {
                                parent,
                                src_child,
                                tgt_child,
                            } => vec![parent.id, src_child.id, tgt_child.id],
                            LockedRenameTopology::Distinct {
                                src_parent,
                                tgt_parent,
                                src_child,
                            } => vec![src_parent.id, tgt_parent.id, src_child.id],
                            LockedRenameTopology::DistinctOverwrite {
                                src_parent,
                                tgt_parent,
                                src_child,
                                tgt_child,
                            } => vec![src_parent.id, tgt_parent.id, src_child.id, tgt_child.id],
                            LockedRenameTopology::IntoSelf {
                                src_parent,
                                child_is_tgt_parent,
                            } => vec![src_parent.id, child_is_tgt_parent.id],
                            LockedRenameTopology::RenameToParent {
                                src_parent_is_tgt_child,
                                tgt_parent,
                                src_child,
                            } => vec![src_parent_is_tgt_child.id, tgt_parent.id, src_child.id],
                        };

                        // All returned guards must be pairwise distinct.
                        let mut sorted = held_ids.clone();
                        sorted.sort_unstable();
                        sorted.dedup();
                        assert_eq!(sorted.len(), held_ids.len());

                        // Exactly the returned inodes must be locked; no unused
                        // guard (e.g., target child in IntoSelf) may remain
                        // held.
                        for &id in &all_ids {
                            let arc = h.store.get_inode(id).unwrap();
                            let is_locked = arc.try_lock().is_none();
                            assert_eq!(
                                is_locked,
                                held_ids.contains(&id),
                                "lock state mismatch for id={id} in ({sp}, {tp}, {sc}, {})",
                                tc.map_or(0, InodeId::as_u64)
                            );
                        }
                        drop(topo);
                    }

                    // After drop (or Err), all inodes must be unlocked.
                    for &id in &all_ids {
                        assert!(h.store.get_inode(id).unwrap().try_lock().is_some());
                    }
                }
            }
        }
    }
}

#[test]
fn lock_for_link_all_pairs_never_panic_or_leak_locks() {
    let h = LockingHarness::new();
    let d1 = InodeId::new(1);
    let d2 = InodeId::new(2);
    let f1 = InodeId::new(3);
    let missing = InodeId::new(99);

    h.add_dir(d1, ScriptedDir::new([]));
    h.add_dir(d2, ScriptedDir::new([]));
    h.add_file(f1);
    let ctx = h.ctx();

    let present = [d1, d2, f1];
    let all = [d1, d2, f1, missing];
    for &ino in &all {
        for &newparent in &all {
            let res = lock_for_link(&ctx, ino, newparent);
            if ino == missing || newparent == missing {
                assert_eq!(res.err().unwrap().errno(), libc::ENOENT);
            } else if ino == newparent {
                let expected = if ino == f1 {
                    libc::ENOTDIR
                } else {
                    libc::EPERM
                };
                assert_eq!(res.err().unwrap().errno(), expected);
            } else {
                let topo = res.unwrap();
                assert_eq!((topo.parent.id, topo.child.id), (newparent, ino));
                for &id in &present {
                    let is_locked = h.store.get_inode(id).unwrap().try_lock().is_none();
                    assert_eq!(is_locked, id == ino || id == newparent);
                }
                drop(topo);
            }
            for &id in &present {
                assert!(h.store.get_inode(id).unwrap().try_lock().is_some());
            }
        }
    }
}

#[test]
fn lock_for_remove_entry_all_pairs_never_panic_or_leak_locks() {
    let d1 = InodeId::new(1);
    let d2 = InodeId::new(2);
    let f1 = InodeId::new(3);
    let present = [d1, d2, f1];

    for &parent in &[d1, d2] {
        for &target in &present {
            let h = LockingHarness::new();
            h.add_dir(
                d1,
                ScriptedDir::new(if parent == d1 {
                    vec![("entry", target)]
                } else {
                    vec![]
                }),
            );
            h.add_dir(
                d2,
                ScriptedDir::new(if parent == d2 {
                    vec![("entry", target)]
                } else {
                    vec![]
                }),
            );
            h.add_file(f1);
            let ctx = h.ctx();

            let res = lock_for_remove_entry(&ctx, parent, OsStr::new("entry"));
            if parent == target {
                assert_eq!(res.err().unwrap().errno(), libc::EINVAL);
            } else {
                let topo = res.unwrap();
                assert_eq!((topo.parent.id, topo.child.id), (parent, target));
                for &id in &present {
                    let is_locked = h.store.get_inode(id).unwrap().try_lock().is_none();
                    assert_eq!(is_locked, id == parent || id == target);
                }
                drop(topo);
            }
            for &id in &present {
                assert!(h.store.get_inode(id).unwrap().try_lock().is_some());
            }
        }
    }
}

#[test]
fn guards_keep_evicted_inodes_alive_across_partial_moves_and_drops() {
    let h = LockingHarness::new();
    let d1 = InodeId::new(1);
    let d2 = InodeId::new(2);
    let f1 = InodeId::new(3);
    let f2 = InodeId::new(4);
    let f3 = InodeId::new(5);

    h.add_dir(d1, ScriptedDir::new([("f2", f2), ("f3", f3)]));
    h.add_dir(d2, ScriptedDir::new([]));
    h.add_file(f1);
    h.add_file(f2);
    h.add_file(f3);
    let ctx = h.ctx();

    // Moving a single InodeLockGuard out of LockedParentChild and dropping its
    // sibling early must remain sound even after InodeStore drops its Arc.
    let mut link_child = lock_for_link(&ctx, f1, d1).unwrap().child;
    assert!(h.store.remove_inode(f1).is_some());
    link_child.add_remove_parent(Some(d1), None);
    assert_eq!(link_child.parents, vec![d1]);
    drop(link_child);

    let mut rm_child = lock_for_remove_entry(&ctx, d1, OsStr::new("f2"))
        .unwrap()
        .child;
    assert!(h.store.remove_inode(f2).is_some());
    rm_child.add_remove_parent(Some(d1), None);
    assert_eq!(rm_child.parents, vec![d1]);
    drop(rm_child);

    // Destructuring LockedRenameTopology and dropping parents early while
    // keeping src_child after eviction from InodeStore.
    let ren_topo = lock_for_rename(&ctx, d1, OsStr::new("f3"), d2, OsStr::new("dst")).unwrap();
    let LockedRenameTopology::Distinct {
        src_parent,
        tgt_parent,
        mut src_child,
    } = ren_topo
    else {
        panic!("expected Distinct topology");
    };
    drop(src_parent);
    drop(tgt_parent);
    assert!(h.store.remove_inode(f3).is_some());
    assert_eq!(src_child.id, f3);
    src_child.add_remove_parent(Some(d2), None);
    assert_eq!(src_child.parents, vec![d2]);
    drop(src_child);
}

#[test]
fn concurrent_locking_stress_no_deadlock_or_uaf() {
    // Interleaved IDs exercise both ascending and descending (parent, child)
    // lock-ordering paths concurrently.
    let d1 = InodeId::new(1);
    let f1 = InodeId::new(10);
    let d3 = InodeId::new(50);
    let f2 = InodeId::new(60);
    let d2 = InodeId::new(100);
    let f3 = InodeId::new(200);
    let ephemeral = InodeId::new(75);

    let h = LockingHarness::new();
    h.add_dir(d1, ScriptedDir::new([("a", f1), ("b", f2)]));
    h.add_dir(d2, ScriptedDir::new([("a", f3), ("b", f2)]));
    h.add_dir(d3, ScriptedDir::new([("h", f1), ("tmp", ephemeral)]));
    h.add_file(f1);
    h.add_file(f2);
    h.add_file(f3);
    h.add_file(ephemeral);

    const ITERS: usize = 200;
    let barrier = Barrier::new(8);

    std::thread::scope(|s| {
        // Threads 0..2: swap d1/a <-> d2/a under lock_for_rename.
        for _ in 0..2 {
            s.spawn(|| {
                let ctx = h.ctx();
                barrier.wait();
                for _ in 0..ITERS {
                    let mut topo =
                        lock_for_rename(&ctx, d1, OsStr::new("a"), d2, OsStr::new("a")).unwrap();
                    if let LockedRenameTopology::DistinctOverwrite {
                        src_parent,
                        tgt_parent,
                        src_child,
                        tgt_child,
                    } = &mut topo
                    {
                        let s_id = src_child.id;
                        let t_id = tgt_child.id;
                        src_parent
                            .try_as_dir_mut()
                            .unwrap()
                            .add_child(&ctx, OsString::from("a"), t_id, FileType::RegularFile)
                            .unwrap();
                        tgt_parent
                            .try_as_dir_mut()
                            .unwrap()
                            .add_child(&ctx, OsString::from("a"), s_id, FileType::RegularFile)
                            .unwrap();
                    }
                }
            });
        }

        // Threads 2..4: opposing direction d2/a <-> d1/a (AB-BA stress).
        for _ in 0..2 {
            s.spawn(|| {
                let ctx = h.ctx();
                barrier.wait();
                for _ in 0..ITERS {
                    let mut topo =
                        lock_for_rename(&ctx, d2, OsStr::new("a"), d1, OsStr::new("a")).unwrap();
                    if let LockedRenameTopology::DistinctOverwrite {
                        src_parent,
                        tgt_parent,
                        src_child,
                        tgt_child,
                    } = &mut topo
                    {
                        let s_id = src_child.id;
                        let t_id = tgt_child.id;
                        src_parent
                            .try_as_dir_mut()
                            .unwrap()
                            .add_child(&ctx, OsString::from("a"), t_id, FileType::RegularFile)
                            .unwrap();
                        tgt_parent
                            .try_as_dir_mut()
                            .unwrap()
                            .add_child(&ctx, OsString::from("a"), s_id, FileType::RegularFile)
                            .unwrap();
                    }
                }
            });
        }

        // Thread 4: oscillates between cross-dir hardlink NoOp and
        // DistinctOverwrite.
        s.spawn(|| {
            let ctx = h.ctx();
            barrier.wait();
            for _ in 0..ITERS {
                let topo = lock_for_rename(&ctx, d1, OsStr::new("a"), d3, OsStr::new("h")).unwrap();
                match &topo {
                    LockedRenameTopology::NoOp {
                        src_parent,
                        tgt_parent: Some(tp),
                        child,
                    } => assert_eq!((src_parent.id, tp.id, child.id), (d1, d3, f1)),
                    LockedRenameTopology::DistinctOverwrite {
                        src_parent,
                        tgt_parent,
                        src_child,
                        tgt_child,
                    } => {
                        assert_eq!(
                            (src_parent.id, tgt_parent.id, src_child.id, tgt_child.id),
                            (d1, d3, f3, f1)
                        );
                    }
                    _ => panic!("unexpected topology for d1/a -> d3/h"),
                }
            }
        });

        // Thread 5: lock_for_link in both ID orders.
        s.spawn(|| {
            let ctx = h.ctx();
            barrier.wait();
            for _ in 0..ITERS {
                let t1 = lock_for_link(&ctx, f2, d1).unwrap();
                assert_eq!((t1.parent.id, t1.child.id), (d1, f2));
                drop(t1);

                let t2 = lock_for_link(&ctx, f1, d2).unwrap();
                assert_eq!((t2.parent.id, t2.child.id), (d2, f1));
            }
        });

        // Thread 6: lock_for_remove_entry racing against concurrent eviction.
        s.spawn(|| {
            let ctx = h.ctx();
            barrier.wait();
            for _ in 0..ITERS {
                if let Ok(mut topo) = lock_for_remove_entry(&ctx, d3, OsStr::new("tmp")) {
                    topo.child.add_remove_parent(Some(d3), None);
                    topo.child.add_remove_parent(None, Some(d3));
                }
            }
        });

        // Thread 7: evicts and re-inserts `ephemeral` while Thread 6 locks it.
        s.spawn(|| {
            barrier.wait();
            for _ in 0..ITERS {
                let _ = h.store.remove_inode(ephemeral);
                h.add_file(ephemeral);
            }
        });
    });

    for id in [d1, d2, d3, f1, f2, f3] {
        assert!(h.store.get_inode(id).unwrap().try_lock().is_some());
    }
}
