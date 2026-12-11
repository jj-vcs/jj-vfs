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

//! Contract tests of the inode layer that every package relies on: inode
//! number allocation, kernel attributes, and the locking functions over the
//! store-wide lock (registration of handed-over children, rename cycles).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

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
use core_vfs_reimpl::inode_store::InodeAllocator;
use core_vfs_reimpl::inode_store::InodeStore;
use core_vfs_reimpl::locking::LockedRenameTopology;
use core_vfs_reimpl::locking::acquire_locks_once;
use core_vfs_reimpl::locking::lock_all;
use core_vfs_reimpl::locking::lock_for_lookup;
use core_vfs_reimpl::locking::lock_for_remove_entry;
use core_vfs_reimpl::locking::lock_for_rename;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::types::WorkspaceId;
use core_vfs_reimpl::types::encode_inode;
use core_vfs_reimpl::user_context::UserContext;

// ---------------------------------------------------------------------------
// Test backends
// ---------------------------------------------------------------------------

/// A directory whose entries are fixed up front. A child added with
/// `with_new_child` is handed over on its first lookup, like a hydrated one.
#[derive(Default)]
struct TestDir {
    entries: HashMap<OsString, (INodeNo, Option<NewChild>)>,
}

impl TestDir {
    fn with_new_child(mut self, name: &str, ino: u64, child: NewChild) -> Self {
        self.entries
            .insert(name.into(), (INodeNo::new(ino), Some(child)));
        self
    }
}

fn dir_attr() -> BackendAttr {
    BackendAttr {
        kind: FileType::Directory,
        perm: 0o755,
        ..BackendAttr::default_for_file()
    }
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
        Ok(dir_attr())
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

/// Another user who happens to trigger the first lookup.
const CALLER: UserContext = UserContext {
    uid: 4242,
    gid: 4242,
    pid: Some(7),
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
            user_context: CALLER,
            clock: &RealClock,
            extensions: &self.extensions,
            rt: self.runtime.handle(),
        }
    }
}

fn ino(n: u64) -> INodeNo {
    INodeNo::new(n)
}

fn dir(child: TestDir) -> NewChild {
    NewChild::Directory(Box::new(child))
}

/// root(1) / a(2) / b(3) / c(4) / d(5), plus root / x(6) a directory and
/// root / l(7) a symlink. Every child is handed over on its first lookup.
fn store() -> InodeStore {
    let d = TestDir::default();
    let c = TestDir::default().with_new_child("d", 5, dir(d));
    let b = TestDir::default().with_new_child("c", 4, dir(c));
    let a = TestDir::default().with_new_child("b", 3, dir(b));
    let root = TestDir::default()
        .with_new_child("a", 2, dir(a))
        .with_new_child("x", 6, dir(TestDir::default()))
        .with_new_child("l", 7, NewChild::Symlink(Box::new(TestLink)));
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

/// Looks up `path` from the root, registering every inode on the way.
fn walk(store: &InodeStore, fixture: &Fixture, path: &[&str]) -> INodeNo {
    let mut current = INodeNo::ROOT;
    for name in path {
        let (child, _locked) =
            lock_for_lookup(store, &fixture.context(), current, OsStr::new(name)).unwrap();
        current = child;
    }
    current
}

// ---------------------------------------------------------------------------
// InodeAllocator
// ---------------------------------------------------------------------------

#[test]
fn allocator_starts_after_the_root_and_counts_up() {
    let allocator = InodeAllocator::new();
    assert_eq!(allocator.next_for_workspace(None), ino(2));
    assert_eq!(allocator.next_for_workspace(None), ino(3));
    let shared = allocator.clone();
    assert_eq!(shared.next_for_parent(INodeNo::ROOT), ino(4));
    assert_eq!(allocator.next_for_workspace(None), ino(5));
}

#[test]
fn allocator_keeps_the_parents_workspace() {
    let allocator = InodeAllocator::new();
    let ws = WorkspaceId::new(9).unwrap();
    assert_eq!(
        allocator.next_for_workspace(Some(ws)),
        encode_inode(Some(ws), 2)
    );
    let parent = encode_inode(Some(ws), 2);
    assert_eq!(allocator.next_for_parent(parent), encode_inode(Some(ws), 3));
}

#[test]
fn allocator_only_moves_forward() {
    let allocator = InodeAllocator::new();
    allocator.set_next_local(100);
    assert_eq!(allocator.next_for_workspace(None), ino(100));
    allocator.set_next_local(50);
    assert_eq!(allocator.next_for_workspace(None), ino(101));
}

#[test]
fn allocator_is_safe_across_threads() {
    let allocator = InodeAllocator::new();
    let mut handles = Vec::new();
    for _ in 0..4 {
        let allocator = allocator.clone();
        handles.push(std::thread::spawn(move || {
            (0..1000)
                .map(|_| allocator.next_for_workspace(None))
                .collect::<Vec<_>>()
        }));
    }
    let mut all: Vec<INodeNo> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), 4000);
}

// ---------------------------------------------------------------------------
// Attributes
// ---------------------------------------------------------------------------

#[test]
fn directories_report_nlink_one_and_files_count_their_parents() {
    let fixture = Fixture::new();
    let store = store();
    let a = walk(&store, &fixture, &["a"]);
    let link = walk(&store, &fixture, &["l"]);
    let locked = lock_all(&store).unwrap();
    for directory in [INodeNo::ROOT, a] {
        let attr = locked
            .get(directory)
            .unwrap()
            .backend_attr_to_attr(&dir_attr());
        assert_eq!(attr.nlink, 1, "directory {directory}");
        assert_eq!(attr.kind, FileType::Directory);
    }
    let link_attr = BackendAttr {
        kind: FileType::Symlink,
        size: 1025,
        mtime: UNIX_EPOCH,
        ..BackendAttr::default_for_file()
    };
    let attr = locked.get(link).unwrap().backend_attr_to_attr(&link_attr);
    assert_eq!(attr.ino, link);
    assert_eq!(attr.nlink, 1);
    assert_eq!(attr.size, 1025);
    assert_eq!(attr.blocks, 3);
    assert_eq!((attr.uid, attr.gid), (OWNER.uid, OWNER.gid));
}

// ---------------------------------------------------------------------------
// Locking functions
// ---------------------------------------------------------------------------

#[test]
fn lookup_registers_a_handed_over_child_owned_by_the_mount_owner() {
    let fixture = Fixture::new();
    let store = store();
    let (child, locked) =
        lock_for_lookup(&store, &fixture.context(), INodeNo::ROOT, OsStr::new("a")).unwrap();
    assert_eq!(child, ino(2));
    let inode = locked.get(child).unwrap();
    assert_eq!(inode.parents, vec![INodeNo::ROOT]);
    // Not the caller's uid: the child existed before anyone looked it up.
    assert_eq!((inode.uid, inode.gid), (OWNER.uid, OWNER.gid));
    assert!(matches!(inode.kind, InodeKind::Directory { .. }));
    drop(locked);
    // The second lookup finds the registered inode.
    let (again, locked) =
        lock_for_lookup(&store, &fixture.context(), INodeNo::ROOT, OsStr::new("a")).unwrap();
    assert_eq!(again, child);
    assert_eq!(locked.get(child).unwrap().parents, vec![INodeNo::ROOT]);
}

#[test]
fn lookup_errors() {
    let fixture = Fixture::new();
    let store = store();
    let error = lock_for_lookup(
        &store,
        &fixture.context(),
        INodeNo::ROOT,
        OsStr::new("nope"),
    )
    .err()
    .unwrap();
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
    let link = walk(&store, &fixture, &["l"]);
    let error = lock_for_lookup(&store, &fixture.context(), link, OsStr::new("x"))
        .err()
        .unwrap();
    assert_eq!(error.errno(), libc::ENOTDIR);
    let error = lock_for_lookup(&store, &fixture.context(), ino(999), OsStr::new("x"))
        .err()
        .unwrap();
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
}

#[test]
fn remove_entry_registers_and_locks_the_child() {
    let fixture = Fixture::new();
    let store = store();
    let locked =
        lock_for_remove_entry(&store, &fixture.context(), INodeNo::ROOT, OsStr::new("x")).unwrap();
    assert_eq!((locked.parent, locked.child), (INodeNo::ROOT, ino(6)));
    let inode = locked.inodes.get(ino(6)).unwrap();
    assert_eq!(inode.parents, vec![INodeNo::ROOT]);
    assert_eq!(inode.uid, OWNER.uid);
}

#[test]
fn rename_registers_children_and_classifies() {
    let fixture = Fixture::new();
    let store = store();
    let locked = lock_for_rename(
        &store,
        &fixture.context(),
        INodeNo::ROOT,
        OsStr::new("x"),
        INodeNo::ROOT,
        OsStr::new("a"),
    )
    .unwrap();
    assert_eq!(
        locked.topology,
        LockedRenameTopology::SameDirectoryOverwrite {
            parent: INodeNo::ROOT,
            src_child: ino(6),
            tgt_child: ino(2),
        }
    );
    assert_eq!(locked.inodes.get(ino(2)).unwrap().uid, OWNER.uid);
    drop(locked);

    let a = walk(&store, &fixture, &["a"]);
    let locked = lock_for_rename(
        &store,
        &fixture.context(),
        INodeNo::ROOT,
        OsStr::new("x"),
        a,
        OsStr::new("new"),
    )
    .unwrap();
    assert_eq!(
        locked.topology,
        LockedRenameTopology::Distinct {
            src_parent: INodeNo::ROOT,
            tgt_parent: a,
            src_child: ino(6),
        }
    );
}

#[test]
fn rename_of_a_missing_source_is_not_found() {
    let fixture = Fixture::new();
    let store = store();
    let error = lock_for_rename(
        &store,
        &fixture.context(),
        INodeNo::ROOT,
        OsStr::new("nope"),
        INodeNo::ROOT,
        OsStr::new("x"),
    )
    .err()
    .unwrap();
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
}

#[test]
fn rename_into_its_own_subtree_is_einval_at_any_depth() {
    let fixture = Fixture::new();
    let store = store();
    // mv a a/b/c/d/e
    let d = walk(&store, &fixture, &["a", "b", "c", "d"]);
    let error = lock_for_rename(
        &store,
        &fixture.context(),
        INodeNo::ROOT,
        OsStr::new("a"),
        d,
        OsStr::new("e"),
    )
    .err()
    .unwrap();
    assert_eq!(error.errno(), libc::EINVAL);
    // mv a a/e: the direct case.
    let a = walk(&store, &fixture, &["a"]);
    let error = lock_for_rename(
        &store,
        &fixture.context(),
        INodeNo::ROOT,
        OsStr::new("a"),
        a,
        OsStr::new("e"),
    )
    .err()
    .unwrap();
    assert_eq!(error.errno(), libc::EINVAL);
}

#[test]
fn is_ancestor_follows_parent_links() {
    let fixture = Fixture::new();
    let store = store();
    let d = walk(&store, &fixture, &["a", "b", "c", "d"]);
    let x = walk(&store, &fixture, &["x"]);
    let locked = lock_all(&store).unwrap();
    assert!(locked.is_ancestor(INodeNo::ROOT, d).unwrap());
    assert!(locked.is_ancestor(ino(2), d).unwrap());
    assert!(locked.is_ancestor(d, d).unwrap());
    assert!(!locked.is_ancestor(d, ino(2)).unwrap());
    assert!(!locked.is_ancestor(x, d).unwrap());
}

#[test]
fn locked_views_only_reach_what_they_locked() {
    let fixture = Fixture::new();
    let store = store();
    let a = walk(&store, &fixture, &["a"]);
    let mut locked = acquire_locks_once(&store, &[a, INodeNo::ROOT, a]).unwrap();
    assert!(locked.get(a).is_ok());
    assert_eq!(
        locked.get(ino(6)).err().unwrap().kind(),
        VfsErrorKind::Internal
    );
    assert!(locked.get_disjoint_mut([a, INodeNo::ROOT]).is_ok());
    assert_eq!(
        locked.get_disjoint_mut([a, a]).err().unwrap().kind(),
        VfsErrorKind::Internal
    );
    drop(locked);
    let error = acquire_locks_once(&store, &[ino(999)]).err().unwrap();
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
}

#[test]
fn inserting_a_taken_number_fails() {
    let store = store();
    let mut locked = lock_all(&store).unwrap();
    let duplicate = Inode::new(
        INodeNo::ROOT,
        None,
        &OWNER,
        InodeKind::Symlink {
            backend: Box::new(TestLink),
        },
    );
    assert_eq!(
        locked.insert(duplicate).err().unwrap().kind(),
        VfsErrorKind::AlreadyExists
    );
    assert_eq!(store.owner(), OWNER);
}
