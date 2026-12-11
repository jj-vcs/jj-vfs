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

//! Tests of the inode store, the inode layer and the locking functions.
//! Owner: package A1. The contract tests in `contract_inodes.rs` belong to
//! the base stack; add package tests here.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::LookupResult;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::backends::OpendirResult;
use core_vfs_reimpl::backends::ReaddirCallback;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsErrorKind;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::extensions::Extensions;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::inode::Inode;
use core_vfs_reimpl::inode::InodeKind;
use core_vfs_reimpl::inode_store::InodeStore;
use core_vfs_reimpl::locking::LockedInodes;
use core_vfs_reimpl::locking::LockedRename;
use core_vfs_reimpl::locking::LockedRenameTopology;
use core_vfs_reimpl::locking::lock_all;
use core_vfs_reimpl::locking::lock_for_lookup;
use core_vfs_reimpl::locking::lock_for_remove_entry;
use core_vfs_reimpl::locking::lock_for_rename;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::user_context::UserContext;

// ---------------------------------------------------------------------------
// Test backends: a lookup-only directory and a symlink as the leaf
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TestDir {
    entries: HashMap<OsString, (INodeNo, Option<NewChild>)>,
}

impl TestDir {
    fn with(mut self, name: &str, ino: u64, child: NewChild) -> Self {
        self.entries
            .insert(name.into(), (INodeNo::new(ino), Some(child)));
        self
    }
}

fn dir(child: TestDir) -> NewChild {
    NewChild::Directory(Box::new(child))
}

fn leaf() -> NewChild {
    NewChild::Symlink(Box::new(TestLink))
}

impl DirectoryBackend for TestDir {
    fn is_empty(&mut self, _: &FsContext<'_>) -> VfsResult<bool> {
        Ok(self.entries.is_empty())
    }
    fn lookup(&mut self, _: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        let (ino, new_child) = self.entries.get_mut(name).ok_or_else(VfsError::not_found)?;
        Ok(LookupResult {
            ino: *ino,
            new_child: new_child.take(),
        })
    }
    fn find_name_by_inode(&mut self, _: &FsContext<'_>, _: INodeNo) -> VfsResult<OsString> {
        unimplemented!()
    }
    fn get_children_count(&mut self, _: &FsContext<'_>) -> VfsResult<u64> {
        Ok(self.entries.len() as u64)
    }
    fn add_child(
        &mut self,
        _: &FsContext<'_>,
        _: &OsStr,
        _: INodeNo,
        _: FileType,
    ) -> VfsResult<()> {
        unimplemented!()
    }
    fn remove_child(&mut self, _: &FsContext<'_>, _: &OsStr) -> VfsResult<INodeNo> {
        unimplemented!()
    }
    fn opendir(&mut self, _: &FsContext<'_>, _: OpenFlags) -> VfsResult<OpendirResult> {
        unimplemented!()
    }
    fn readdir(
        &mut self,
        _: &FsContext<'_>,
        _: FileHandle,
        _: u64,
        _: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        unimplemented!()
    }
    fn mknod(
        &mut self,
        _: &FsContext<'_>,
        _: &OsStr,
        _: INodeNo,
        _: FileType,
        _: u16,
        _: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        unimplemented!()
    }
    fn mkdir(
        &mut self,
        _: &FsContext<'_>,
        _: &OsStr,
        _: INodeNo,
        _: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        unimplemented!()
    }
    fn symlink(
        &mut self,
        _: &FsContext<'_>,
        _: &OsStr,
        _: INodeNo,
        _: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        unimplemented!()
    }
    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(BackendAttr {
            kind: FileType::Directory,
            perm: 0o755,
            ..BackendAttr::default_for_file()
        })
    }
    fn setattr(
        &mut self,
        _: &FsContext<'_>,
        _: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        unimplemented!()
    }
}

struct TestLink;

impl SymlinkBackend for TestLink {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok("target".into())
    }
    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(BackendAttr {
            kind: FileType::Symlink,
            ..BackendAttr::default_for_file()
        })
    }
    fn setattr(
        &mut self,
        _: &FsContext<'_>,
        _: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        unimplemented!()
    }
}

const OWNER: UserContext = UserContext {
    uid: 1000,
    gid: 100,
    pid: None,
};

struct Fixture {
    runtime: tokio::runtime::Runtime,
    extensions: Extensions,
}

impl Fixture {
    fn new() -> Self {
        Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .build()
                .unwrap(),
            extensions: Extensions::empty(),
        }
    }

    fn context(&self) -> FsContext<'_> {
        FsContext {
            user_context: OWNER,
            clock: &RealClock,
            extensions: &self.extensions,
            rt: self.runtime.handle(),
        }
    }
}

fn ino(n: u64) -> INodeNo {
    INodeNo::new(n)
}

const D1: u64 = 2;
const D2: u64 = 3;
const S1: u64 = 4;
const S2: u64 = 5;
const S3: u64 = 6;
const SUB: u64 = 7;

/// root(1) / d1(2) { s1(4), s2(5), sub(7) { } }, d2(3) { s3(6) }.
/// Children are handed over on their first lookup, with parent links set by
/// the locking functions. The test walks to every inode first.
fn store() -> InodeStore {
    let d1 = TestDir::default()
        .with("s1", S1, leaf())
        .with("s2", S2, leaf())
        .with("sub", SUB, dir(TestDir::default()));
    let d2 = TestDir::default().with("s3", S3, leaf());
    let root = TestDir::default()
        .with("d1", D1, dir(d1))
        .with("d2", D2, dir(d2));
    let root = Inode::new(
        INodeNo::ROOT,
        None,
        &OWNER,
        InodeKind::Directory {
            backend: Box::new(root),
        },
    );
    InodeStore::new(root, OWNER)
}

fn lookup(store: &InodeStore, fixture: &Fixture, parent: u64, name: &str) -> INodeNo {
    let (child, _locked) =
        lock_for_lookup(store, &fixture.context(), ino(parent), OsStr::new(name)).unwrap();
    child
}

fn populated() -> (Fixture, InodeStore) {
    let fixture = Fixture::new();
    let store = store();
    for (parent, name) in [
        (1, "d1"),
        (1, "d2"),
        (D1, "s1"),
        (D1, "s2"),
        (D1, "sub"),
        (D2, "s3"),
    ] {
        lookup(&store, &fixture, parent, name);
    }
    (fixture, store)
}

fn parents(store: &InodeStore, n: u64) -> Vec<INodeNo> {
    lock_all(store)
        .unwrap()
        .get(ino(n))
        .unwrap()
        .parents
        .clone()
}

fn count(store: &InodeStore, n: u64) -> u64 {
    lock_all(store).unwrap().get(ino(n)).unwrap().lookup_count
}

/// What vfs_core does to parent links for a rename, per topology (README,
/// `add_remove_parent` "during link, unlink, and rename").
fn apply_rename(rename: &mut LockedRename<'_>) {
    use LockedRenameTopology::*;
    let inodes: &mut LockedInodes<'_> = &mut rename.inodes;
    match rename.topology {
        SameDirectory { parent, src_child } => inodes
            .get_mut(src_child)
            .unwrap()
            .add_remove_parent(Some(parent), Some(parent))
            .unwrap(),
        NoOp { .. } => {}
        SameDirectoryOverwrite {
            parent,
            src_child,
            tgt_child,
        } => {
            inodes
                .get_mut(src_child)
                .unwrap()
                .add_remove_parent(Some(parent), Some(parent))
                .unwrap();
            inodes
                .get_mut(tgt_child)
                .unwrap()
                .add_remove_parent(None, Some(parent))
                .unwrap();
        }
        Distinct {
            src_parent,
            tgt_parent,
            src_child,
        } => inodes
            .get_mut(src_child)
            .unwrap()
            .add_remove_parent(Some(tgt_parent), Some(src_parent))
            .unwrap(),
        DistinctOverwrite {
            src_parent,
            tgt_parent,
            src_child,
            tgt_child,
        } => {
            inodes
                .get_mut(src_child)
                .unwrap()
                .add_remove_parent(Some(tgt_parent), Some(src_parent))
                .unwrap();
            inodes
                .get_mut(tgt_child)
                .unwrap()
                .add_remove_parent(None, Some(tgt_parent))
                .unwrap();
        }
        IntoSelf { .. } | RenameToParent { .. } => unreachable!("vfs_core rejects these"),
    }
}

fn rename(
    store: &InodeStore,
    fixture: &Fixture,
    (src_parent, src): (u64, &str),
    (tgt_parent, tgt): (u64, &str),
) -> LockedRenameTopology {
    let mut locked = lock_for_rename(
        store,
        &fixture.context(),
        ino(src_parent),
        OsStr::new(src),
        ino(tgt_parent),
        OsStr::new(tgt),
    )
    .unwrap();
    let topology = locked.topology;
    apply_rename(&mut locked);
    topology
}

// ---------------------------------------------------------------------------
// Inode::add_remove_parent
// ---------------------------------------------------------------------------

fn bare(parent: Option<u64>) -> Inode {
    Inode::new(
        ino(50),
        parent.map(ino),
        &OWNER,
        InodeKind::Symlink {
            backend: Box::new(TestLink),
        },
    )
}

#[test]
fn add_remove_parent_adds_removes_and_swaps() {
    let mut inode = bare(Some(2));
    inode.add_remove_parent(Some(ino(3)), None).unwrap();
    assert_eq!(inode.parents, vec![ino(2), ino(3)]);
    inode.add_remove_parent(Some(ino(4)), Some(ino(2))).unwrap();
    assert_eq!(inode.parents, vec![ino(3), ino(4)]);
    inode.add_remove_parent(None, Some(ino(3))).unwrap();
    inode.add_remove_parent(None, Some(ino(4))).unwrap();
    assert!(inode.parents.is_empty());
    inode.add_remove_parent(None, None).unwrap();
}

#[test]
fn duplicate_parents_are_counted_and_removed_one_at_a_time() {
    let mut inode = bare(Some(2));
    inode.add_remove_parent(Some(ino(2)), None).unwrap();
    assert_eq!(inode.parents, vec![ino(2), ino(2)]);
    let attr = inode.backend_attr_to_attr(&BackendAttr::default_for_file());
    assert_eq!(attr.nlink, 2);
    inode.add_remove_parent(None, Some(ino(2))).unwrap();
    assert_eq!(inode.parents, vec![ino(2)]);
    // Moving one of two entries within the same directory keeps both.
    inode.add_remove_parent(Some(ino(2)), None).unwrap();
    inode.add_remove_parent(Some(ino(2)), Some(ino(2))).unwrap();
    assert_eq!(inode.parents, vec![ino(2), ino(2)]);
}

#[test]
fn removing_an_unlinked_parent_fails_and_changes_nothing() {
    let mut inode = bare(Some(2));
    let error = inode
        .add_remove_parent(Some(ino(9)), Some(ino(3)))
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::Internal);
    assert_eq!(inode.parents, vec![ino(2)], "the add must not be applied");
}

// ---------------------------------------------------------------------------
// Rename topologies. `apply_rename` is a test-local model of what vfs_core
// does to the parent links; these tests check `add_remove_parent` and the
// inodes the locking functions hand over, not vfs_core. That links and
// directory entries stay consistent through real directories is A3's to test.
// ---------------------------------------------------------------------------

#[test]
fn rename_same_directory_overwrite() {
    let (fixture, store) = populated();
    let topology = rename(&store, &fixture, (D1, "s1"), (D1, "s2"));
    assert!(matches!(
        topology,
        LockedRenameTopology::SameDirectoryOverwrite { .. }
    ));
    assert_eq!(parents(&store, S1), vec![ino(D1)]);
    assert!(
        parents(&store, S2).is_empty(),
        "the overwritten file is unlinked"
    );
}

#[test]
fn rename_distinct() {
    let (fixture, store) = populated();
    let topology = rename(&store, &fixture, (D1, "s1"), (D2, "new"));
    assert!(matches!(topology, LockedRenameTopology::Distinct { .. }));
    assert_eq!(parents(&store, S1), vec![ino(D2)]);
}

#[test]
fn rename_distinct_moves_a_directory() {
    let (fixture, store) = populated();
    rename(&store, &fixture, (D1, "sub"), (D2, "sub"));
    assert_eq!(parents(&store, SUB), vec![ino(D2)]);
    // Cycle detection follows the updated link: d2 is no longer below d1's
    // child, and sub is now below d2.
    let locked = lock_all(&store).unwrap();
    assert!(locked.is_ancestor(ino(D2), ino(SUB)).unwrap());
    assert!(!locked.is_ancestor(ino(D1), ino(SUB)).unwrap());
}

#[test]
fn rename_distinct_overwrite() {
    let (fixture, store) = populated();
    let topology = rename(&store, &fixture, (D1, "s1"), (D2, "s3"));
    assert!(matches!(
        topology,
        LockedRenameTopology::DistinctOverwrite { .. }
    ));
    assert_eq!(parents(&store, S1), vec![ino(D2)]);
    assert!(parents(&store, S3).is_empty());
    assert_eq!(parents(&store, S2), vec![ino(D1)], "bystanders keep theirs");
}

#[test]
fn rename_into_self_is_rejected_and_changes_nothing() {
    let (fixture, store) = populated();
    let error = lock_for_rename(
        &store,
        &fixture.context(),
        INodeNo::ROOT,
        OsStr::new("d1"),
        ino(D1),
        OsStr::new("new"),
    )
    .err()
    .unwrap();
    assert_eq!(error.errno(), libc::EINVAL);
    assert_eq!(parents(&store, D1), vec![INodeNo::ROOT]);
    // The topology value itself is still classified.
    assert!(matches!(
        LockedRenameTopology::classify(INodeNo::ROOT, ino(D1), ino(D1), None),
        LockedRenameTopology::IntoSelf { .. }
    ));
}

#[test]
fn lock_for_rename_classifies_the_same_directory_cases() {
    // Classification only: no parent link moves for these two cases.
    let (fixture, store) = populated();
    for (target, expected_no_op) in [("new", false), ("s1", true)] {
        let locked = lock_for_rename(
            &store,
            &fixture.context(),
            ino(D1),
            OsStr::new("s1"),
            ino(D1),
            OsStr::new(target),
        )
        .unwrap();
        assert_eq!(
            matches!(locked.topology, LockedRenameTopology::NoOp { .. }),
            expected_no_op
        );
        assert_eq!(
            matches!(locked.topology, LockedRenameTopology::SameDirectory { .. }),
            !expected_no_op
        );
    }
    // `mv d1/sub d1` style: the target child is the source parent. vfs_core
    // rejects that case; here it is only classified.
    assert!(matches!(
        LockedRenameTopology::classify(ino(D1), ino(SUB), ino(D2), Some(ino(D1))),
        LockedRenameTopology::RenameToParent { .. }
    ));
}

#[test]
fn a_same_directory_rename_keeps_the_order_of_the_links() {
    let mut inode = bare(Some(2));
    inode.add_remove_parent(Some(ino(3)), None).unwrap();
    inode.add_remove_parent(Some(ino(2)), Some(ino(2))).unwrap();
    assert_eq!(inode.parents, vec![ino(2), ino(3)]);
}

#[test]
fn exchange_swaps_the_parents_of_two_inodes() {
    let (fixture, store) = populated();
    // Different directories: s1 (in d1) and s3 (in d2) trade places.
    let mut locked = lock_for_rename(
        &store,
        &fixture.context(),
        ino(D1),
        OsStr::new("s1"),
        ino(D2),
        OsStr::new("s3"),
    )
    .unwrap();
    let [s1, s3] = locked.inodes.get_disjoint_mut([ino(S1), ino(S3)]).unwrap();
    s1.add_remove_parent(Some(ino(D2)), Some(ino(D1))).unwrap();
    s3.add_remove_parent(Some(ino(D1)), Some(ino(D2))).unwrap();
    drop(locked);
    assert_eq!(parents(&store, S1), vec![ino(D2)]);
    assert_eq!(parents(&store, S3), vec![ino(D1)]);

    // Same directory: both links stay where they are.
    let (fixture, store) = populated();
    let mut locked = lock_for_rename(
        &store,
        &fixture.context(),
        ino(D1),
        OsStr::new("s1"),
        ino(D1),
        OsStr::new("s2"),
    )
    .unwrap();
    let [s1, s2] = locked.inodes.get_disjoint_mut([ino(S1), ino(S2)]).unwrap();
    s1.add_remove_parent(Some(ino(D1)), Some(ino(D1))).unwrap();
    s2.add_remove_parent(Some(ino(D1)), Some(ino(D1))).unwrap();
    drop(locked);
    assert_eq!(parents(&store, S1), vec![ino(D1)]);
    assert_eq!(parents(&store, S2), vec![ino(D1)]);
}

// ---------------------------------------------------------------------------
// unlink and rmdir
// ---------------------------------------------------------------------------

#[test]
fn unlink_drops_the_parent_link_and_nlink() {
    let (fixture, store) = populated();
    let mut entry =
        lock_for_remove_entry(&store, &fixture.context(), ino(D1), OsStr::new("s1")).unwrap();
    assert_eq!(entry.child, ino(S1));
    let (parent, child) = (entry.parent, entry.child);
    let inode = entry.inodes.get_mut(child).unwrap();
    inode.add_remove_parent(None, Some(parent)).unwrap();
    let attr = inode.backend_attr_to_attr(&BackendAttr::default_for_file());
    assert_eq!(attr.nlink, 0);
    drop(entry);
    assert!(parents(&store, S1).is_empty());
    assert_eq!(parents(&store, S2), vec![ino(D1)]);
}

#[test]
fn rmdir_drops_the_directorys_parent_link() {
    let (fixture, store) = populated();
    let mut entry =
        lock_for_remove_entry(&store, &fixture.context(), ino(D1), OsStr::new("sub")).unwrap();
    let (parent, child) = (entry.parent, entry.child);
    entry
        .inodes
        .get_mut(child)
        .unwrap()
        .add_remove_parent(None, Some(parent))
        .unwrap();
    drop(entry);
    assert!(parents(&store, SUB).is_empty());
    // A second removal is an internal error, not silent.
    let mut locked = lock_all(&store).unwrap();
    let error = locked
        .get_mut(ino(SUB))
        .unwrap()
        .add_remove_parent(None, Some(ino(D1)))
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::Internal);
}

// ---------------------------------------------------------------------------
// Lookup counts
// ---------------------------------------------------------------------------

#[test]
fn new_inodes_start_at_zero_and_lookups_accumulate() {
    let (_fixture, store) = populated();
    assert_eq!(count(&store, S1), 0);
    let mut locked = lock_all(&store).unwrap();
    let inode = locked.get_mut(ino(S1)).unwrap();
    inode.add_lookup(1);
    inode.add_lookup(2);
    assert_eq!(inode.lookup_count, 3);
}

#[test]
fn forget_decrements_and_never_evicts() {
    let (_fixture, store) = populated();
    let mut locked = lock_all(&store).unwrap();
    let inode = locked.get_mut(ino(S1)).unwrap();
    inode.add_lookup(5);
    assert_eq!(inode.forget_lookup(2), 3);
    assert_eq!(inode.forget_lookup(3), 0);
    assert!(locked.get(ino(S1)).is_ok(), "count zero keeps the inode");
}

#[test]
#[cfg_attr(debug_assertions, should_panic(expected = "forgotten 10 times"))]
fn forget_more_than_looked_up_saturates_at_zero_in_release() {
    let mut inode = bare(Some(2));
    inode.add_lookup(1);
    assert_eq!(inode.forget_lookup(10), 0);
    assert_eq!(inode.lookup_count, 0);
}

#[test]
fn batch_forget_is_a_sequence_of_forgets() {
    let (_fixture, store) = populated();
    {
        let mut locked = lock_all(&store).unwrap();
        for (n, lookups) in [(S1, 3), (S2, 1), (S3, 2)] {
            locked.get_mut(ino(n)).unwrap().add_lookup(lookups);
        }
        for (n, forgets) in [(S1, 2), (S2, 1), (S3, 1)] {
            locked.get_mut(ino(n)).unwrap().forget_lookup(forgets);
        }
    }
    assert_eq!(count(&store, S1), 1);
    assert_eq!(count(&store, S2), 0);
    assert_eq!(count(&store, S3), 1);
}

#[test]
fn concurrent_lookups_from_four_threads_count_consistently() {
    let (fixture, store) = populated();
    let store = Arc::new(store);
    let fixture = Arc::new(fixture);
    const PER_THREAD: u64 = 250;
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let (store, fixture) = (store.clone(), fixture.clone());
            std::thread::spawn(move || {
                for _ in 0..PER_THREAD {
                    let (child, mut locked) =
                        lock_for_lookup(&store, &fixture.context(), ino(D1), OsStr::new("s1"))
                            .unwrap();
                    locked.get_mut(child).unwrap().add_lookup(1);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(count(&store, S1), 4 * PER_THREAD);
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let store = store.clone();
            std::thread::spawn(move || {
                for _ in 0..PER_THREAD {
                    lock_all(&store)
                        .unwrap()
                        .get_mut(ino(S1))
                        .unwrap()
                        .forget_lookup(1);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(count(&store, S1), 0);
}
