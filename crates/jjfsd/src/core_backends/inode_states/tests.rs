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

use std::ffi::OsStr;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::InMemoryDirectoryBackend;
use core_vfs::core_vfs::backends::StaticFile;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::fs_observer::FsObservers;
use core_vfs::core_vfs::inode_id_allocator::InodeIdAllocator;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::test_fs_context::TestFsContext;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::VfsCore;

use super::*;
use crate::cas::FileId;

mod stored_times;

/// Hands out what a test sets next, then counts up. With `states` set, it
/// fails if the core is called under the table's lock.
struct Numbers {
    next: Arc<AtomicU64>,
    states: Arc<OnceLock<Weak<InodeStates>>>,
}

impl InodeIdAllocator for Numbers {
    fn next_inode_id(&self, _parent: InodeId) -> InodeId {
        if let Some(states) = self.states.get().and_then(Weak::upgrade) {
            assert!(
                states.entries.try_lock().is_ok(),
                "the core runs under the lock"
            );
        }
        InodeId::new(self.next.fetch_add(1, Ordering::SeqCst))
    }
}

/// A core with an empty root directory and the states of its nodes.
struct Fixture {
    core: VfsCore,
    store: Arc<InodeStore>,
    states: Arc<InodeStates>,
    op: OpContext,
    next: Arc<AtomicU64>,
    /// See [`Numbers`]. Only for a test with one thread: another one may take
    /// the lock at any time.
    watched: Arc<OnceLock<Weak<InodeStates>>>,
}

fn fixture() -> Fixture {
    let next = Arc::new(AtomicU64::new(2));
    let seen = Arc::new(OnceLock::new());
    let ctx = TestFsContext::new().with_allocator(Numbers {
        next: next.clone(),
        states: seen.clone(),
    });
    let (store, op) = (ctx.inode_store().clone(), ctx.op_context());
    let root = InMemoryDirectoryBackend::new(InodeId::ROOT, 0o755, SystemTime::UNIX_EPOCH);
    store.store_inode(Inode::new(
        &op.user,
        InodeId::ROOT,
        Vec::new(),
        InodeKind::Directory {
            backend: Box::new(root),
        },
        FileType::Directory,
    ));
    let core = VfsCore::new(
        ctx.runtime().clone(),
        ctx.clock().clone(),
        store.clone(),
        ctx.extensions().clone(),
        Arc::new(FsObservers::empty()),
    );
    let states = InodeStates::new(store.clone(), None);
    Fixture {
        core,
        store,
        states,
        op,
        next,
        watched: seen,
    }
}

fn tree_file(name: &str) -> TreeFile {
    TreeFile {
        file_id: FileId::new(name.as_bytes().to_vec()),
        origin_path: name.to_owned(),
        executable: false,
        size: Some(3),
    }
}

impl Fixture {
    fn stage(&self, name: &str) -> VfsResult<StagedNode<'_>> {
        self.states.stage_file(InodeId::ROOT, tree_file(name))
    }

    /// A published file with the name `name` in the root.
    fn add(&self, name: &str) -> InodeId {
        let ino = self.stage(name).unwrap().publish(&self.op.user);
        let root = self.store.get_inode(InodeId::ROOT).unwrap();
        let context = self.core.create_context(&self.op);
        root.lock()
            .unwrap()
            .try_as_dir_mut()
            .unwrap()
            .add_child(&context, name.into(), ino, FileType::RegularFile)
            .unwrap();
        ino
    }

    fn lookup(&self, name: &str) -> Option<InodeId> {
        let found = self
            .core
            .lookup(&self.op, InodeId::ROOT, OsStr::new(name))
            .unwrap();
        match found {
            LookupResult::Found(entry) => Some(entry.attr.ino),
            LookupResult::NotFound { .. } => None,
        }
    }

    /// The origin path of the state that `ino` leads to.
    fn origin(&self, ino: InodeId) -> Option<String> {
        let state = self.states.file(ino)?;
        Some(state.tree_file().unwrap().origin_path)
    }

    fn entries(&self) -> usize {
        self.states.entries().len()
    }
}

#[test]
fn every_name_and_handle_of_a_file_leads_to_one_state() {
    let f = fixture();
    let ino = f.add("a");
    let state = f.states.file(ino).unwrap();
    let root = InodeId::ROOT;
    f.core.link(&f.op, ino, root, "b".as_ref()).unwrap();
    let open = || {
        let opened = f.core.open(&f.op, ino, OpenFlags::new(libc::O_RDONLY));
        opened.unwrap().fh
    };
    let (one, two) = (open(), open());
    assert_ne!(one, two);
    for name in ["a", "b"] {
        let found = f.lookup(name).unwrap();
        assert_eq!(found, ino);
        assert!(Arc::ptr_eq(&f.states.file(found).unwrap(), &state));
    }
    assert_eq!(f.entries(), 1);

    // The origin is where the content comes from, whatever names are left.
    f.core.unlink(&f.op, root, "a".as_ref()).unwrap();
    assert_eq!(f.origin(f.lookup("b").unwrap()).unwrap(), "a");
    // Without a name the inode is still in the store, for its open handles.
    f.core.unlink(&f.op, root, "b".as_ref()).unwrap();
    f.core.release(&f.op, ino, one).unwrap();
    assert!(Arc::ptr_eq(&f.states.file(ino).unwrap(), &state));
}

#[test]
fn a_staged_file_is_found_by_nobody_and_leaves_nothing_behind() {
    let f = fixture();
    let staged = f.stage("a").unwrap();
    let ino = staged.registration.ino;
    let Node::File(state) = &staged.node else {
        panic!("a file was staged");
    };
    let state = Arc::downgrade(state);
    assert!(f.states.file(ino).is_none());
    assert!(f.store.get_inode(ino).is_none());
    assert_eq!(f.entries(), 1);
    drop(staged);
    assert_eq!(f.entries(), 0);
    assert!(state.upgrade().is_none());

    // The number can be used again, and publishing makes the file visible.
    f.next.store(ino.as_u64(), Ordering::SeqCst);
    assert_eq!(f.add("b"), ino);
    assert_eq!(f.origin(ino).unwrap(), "b");
}

#[test]
fn the_core_is_never_called_under_the_lock_of_the_table() {
    let f = fixture();
    f.watched.set(Arc::downgrade(&f.states)).unwrap();
    let ino = f.add("a");
    assert_eq!(f.origin(ino).unwrap(), "a");
    // The store drops the backend of a replaced inode under its shard lock,
    // which takes the lock of the table.
    f.store.store_inode(foreign_inode(&f, ino));
    assert_eq!(f.entries(), 0);
}

/// A number that is in use fails the new file and leaves the old one alone.
#[test]
fn a_number_that_is_taken_is_refused() {
    let f = fixture();
    let published = f.add("published");
    let staged = f.stage("staged").unwrap();
    // An inode that did not come through the table.
    let foreign = InodeId::new(100);
    f.store.store_inode(foreign_inode(&f, foreign));
    let before = f.store.get_inode(foreign).unwrap();
    for ino in [
        published,
        staged.registration.ino,
        foreign,
        InodeId::ROOT,
        InodeId::INVALID,
    ] {
        f.next.store(ino.as_u64(), Ordering::SeqCst);
        let refused = f.stage("new").err().unwrap();
        assert_eq!(refused.kind(), VfsErrorKind::Internal, "{ino}");
        assert_eq!(refused.errno(), libc::EIO, "{ino}");
    }
    assert_eq!(f.entries(), 2);
    assert_eq!(f.origin(published).unwrap(), "published");
    assert!(Arc::ptr_eq(&f.store.get_inode(foreign).unwrap(), &before));
    let staged = staged.publish(&f.op.user);
    assert_eq!(f.origin(staged).unwrap(), "staged");
}

fn foreign_inode(f: &Fixture, ino: InodeId) -> Inode {
    Inode::new(
        &f.op.user,
        ino,
        vec![InodeId::ROOT],
        InodeKind::File {
            backend: Box::new(StaticFile::new(b"static".to_vec())),
            open_count: 0,
        },
        FileType::RegularFile,
    )
}

/// An inode that left the store is no member, even while someone holds it. Its
/// number stays taken for that long.
#[test]
fn an_evicted_inode_is_forgotten_and_its_number_can_come_back() {
    let f = fixture();
    let ino = f.add("old");
    let old_state = f.states.file(ino).unwrap();
    let held = f.store.remove_inode(ino).unwrap();
    assert!(f.states.file(ino).is_none());
    f.next.store(ino.as_u64(), Ordering::SeqCst);
    assert!(f.stage("new").is_err());
    drop(held);
    assert_eq!(f.entries(), 0);

    f.next.store(ino.as_u64(), Ordering::SeqCst);
    let new = f.stage("new").unwrap().publish(&f.op.user);
    assert_eq!(new, ino);
    assert_eq!(f.origin(ino).unwrap(), "new");
    // A borrowed state of the old inode changes nothing for the new one.
    assert_eq!(old_state.tree_file().unwrap().origin_path, "old");
    drop(old_state);
    assert_eq!(f.origin(ino).unwrap(), "new");
}

/// The store, not the table, says which inode a number means.
#[test]
fn an_inode_replaced_in_the_store_is_no_longer_found() {
    let f = fixture();
    let ino = f.add("a");
    let old = f.store.get_inode(ino).unwrap();
    f.store.store_inode(foreign_inode(&f, ino));
    assert!(f.states.file(ino).is_none());
    drop(old);
    assert_eq!(f.entries(), 0);
}

/// Files that come, are found and go on several threads: the table ends empty
/// and nobody waits forever.
#[test]
fn the_table_stays_as_large_as_the_set_of_files() {
    const THREADS: usize = 4;
    const ROUNDS: usize = 500;
    const KEPT: usize = 8;
    let f = Arc::new(fixture());
    let (done, finished) = std::sync::mpsc::channel();
    for thread in 0..THREADS {
        let (f, done) = (f.clone(), done.clone());
        std::thread::spawn(move || {
            let mut live = std::collections::VecDeque::new();
            for round in 0..ROUNDS {
                let name = format!("{thread}-{round}");
                let ino = f.stage(&name).unwrap().publish(&f.op.user);
                assert_eq!(f.origin(ino).unwrap(), name);
                live.push_back(ino);
                // Some staged files are given up.
                drop(f.stage("given up").unwrap());
                if live.len() > KEPT {
                    let ino = live.pop_front().unwrap();
                    f.store.remove_inode(ino).unwrap();
                    assert!(f.states.file(ino).is_none());
                }
                // Each thread has its files and one staged at most.
                assert!(f.entries() <= THREADS * (KEPT + 2));
            }
            for ino in live {
                f.store.remove_inode(ino).unwrap();
            }
            done.send(()).unwrap();
        });
    }
    drop(done);
    for _ in 0..THREADS {
        finished.recv_timeout(Duration::from_secs(60)).unwrap();
    }
    assert_eq!(f.entries(), 0);
}

/// Neither the table nor a backend keeps the other alive.
#[test]
fn the_store_and_the_table_do_not_hold_each_other() {
    let f = fixture();
    let ino = f.add("a");
    let states = Arc::downgrade(&f.states);
    let inode = f.store.get_inode(ino).unwrap();
    let state = Arc::downgrade(&f.states.file(ino).unwrap());
    drop(f);
    assert!(states.upgrade().is_none());
    // The backend outlives the table and goes without it.
    assert!(state.upgrade().is_some());
    drop(inode);
    assert!(state.upgrade().is_none());
}

#[test]
fn what_is_not_fetched_is_an_error_of_its_own_and_never_a_short_read() {
    let f = fixture();
    let ino = f.add("a");
    let flags = OpenFlags::new(libc::O_RDONLY);
    let fh = f.core.open(&f.op, ino, flags).unwrap().fh;
    for (offset, size) in [(0, 1), (2, 10)] {
        let error = f.core.read(&f.op, ino, fh, offset, size).unwrap_err();
        assert_eq!(error.kind(), VfsErrorKind::Aborted);
        assert_eq!(error.errno(), libc::EIO);
    }
    for (offset, size) in [(0, 0), (3, 1), (4, 1)] {
        assert_eq!(f.core.read(&f.op, ino, fh, offset, size).unwrap(), b"");
    }

    let unsized_file = TreeFile {
        size: None,
        ..tree_file("b")
    };
    let staged = f.states.stage_file(InodeId::ROOT, unsized_file).unwrap();
    let ino = staged.publish(&f.op.user);
    let error = f.core.getattr(&f.op, ino).unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::Aborted);
}

#[test]
fn a_file_shows_its_tree_entry_and_refuses_changes() {
    let f = fixture();
    for (name, executable, perm) in [("plain", false, 0o644), ("tool", true, 0o755)] {
        let file = TreeFile {
            executable,
            ..tree_file(name)
        };
        let staged = f.states.stage_file(InodeId::ROOT, file).unwrap();
        let ino = staged.publish(&f.op.user);
        let attr = f.core.getattr(&f.op, ino).unwrap().attr;
        assert_eq!((attr.size, attr.perm, attr.nlink), (3, perm, 1));
        // The time does not move between two calls.
        assert_eq!(f.core.getattr(&f.op, ino).unwrap().attr, attr);
        for flags in [libc::O_WRONLY, libc::O_RDWR, libc::O_RDONLY | libc::O_TRUNC] {
            let opened = f.core.open(&f.op, ino, OpenFlags::new(flags));
            assert_eq!(opened.unwrap_err().errno(), libc::EROFS);
        }
        let fh = f.core.open(&f.op, ino, OpenFlags::new(libc::O_RDONLY));
        let fh = fh.unwrap().fh;
        let written = f.core.write(&f.op, ino, fh, 0, b"x");
        assert_eq!(written.unwrap_err().errno(), libc::EROFS);
    }
}
