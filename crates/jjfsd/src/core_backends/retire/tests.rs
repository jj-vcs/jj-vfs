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

use std::collections::HashMap as Map;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::TimeOrNow;
use core_vfs::core_vfs::vfs_core::EntryResult;

use super::super::snapshot::tests::Files;
use super::super::test_support::*;
use super::super::*;
use super::*;
use crate::cas::TreeEntry;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::clean_times::CleanTimes;
use crate::control::DirtySignal;
use crate::fake_cas::FakeCas;
use crate::fake_cas::Rpc;
use crate::marker_tree::MarkerConfig;
use crate::overlay::Overlay;

const ROOT: InodeId = InodeId::ROOT;

fn sized(fake: &FakeCas, name: &str, size: bool) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: fake.insert_file(name.as_bytes()),
            executable: false,
            size: size.then_some(name.len() as u64),
        },
    }
}

fn file(fake: &FakeCas, name: &str) -> TreeEntry {
    sized(fake, name, true)
}

fn link(fake: &FakeCas, name: &str) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::Symlink {
            symlink_id: fake.insert_symlink("target"),
            target: None,
        },
    }
}

fn tree(fake: &FakeCas, name: &str, entries: Vec<TreeEntry>) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::Tree {
            tree_id: fake.insert_tree(entries),
        },
    }
}

/// A workspace that remembers times, as a real one does.
struct Tried {
    f: Fixture,
    _state_dir: tempfile::TempDir,
}

impl std::ops::Deref for Tried {
    type Target = Fixture;

    fn deref(&self) -> &Fixture {
        &self.f
    }
}

fn tried(entries: impl FnOnce(&FakeCas) -> Vec<TreeEntry>) -> Tried {
    let state_dir = tempfile::tempdir().unwrap();
    let times = Arc::new(CleanTimes::open(state_dir.path()));
    Tried {
        f: tree_fixture_with(Arc::new(RealClock), Some(times), None, entries),
        _state_dir: state_dir,
    }
}

fn wait<T>(reply: Reply<T>) -> VfsResult<T> {
    match reply {
        Reply::Ready(result) => result,
        Reply::Pending(pending) => pending.run(),
    }
}

fn look(f: &Fixture, parent: InodeId, name: &str) -> VfsResult<Option<EntryResult>> {
    let found = wait(f.workspace.lookup(&f.op, parent, name.as_ref()))?;
    Ok(match found {
        LookupResult::Found(entry) => Some(entry),
        LookupResult::NotFound { .. } => None,
    })
}

/// Looks up each part of `path` and keeps a reference to each. The last one.
fn walk(f: &Fixture, path: &str) -> InodeId {
    path.split('/').fold(ROOT, |dir, name| {
        look(f, dir, name).unwrap().unwrap().attr.ino
    })
}

fn list(f: &Fixture, ino: InodeId) -> Vec<DirectoryEntry> {
    let entries = f
        .workspace
        .readdir(&f.op, ino, FileHandle::new(0), 0, usize::MAX);
    wait(entries).unwrap().split_off(2)
}

/// Waits until the job has looked at all that was queued.
fn settle(f: &Fixture) {
    let start = Instant::now();
    while !f.workspace.uses.is_quiet() {
        assert!(start.elapsed() < SOON, "the job does not end");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn forget(f: &Fixture, inodes: impl IntoIterator<Item = InodeId>) {
    for ino in inodes {
        f.workspace.forgotten(ino, 1);
    }
    settle(f);
}

fn stays(f: &Fixture, ino: InodeId) -> bool {
    f.store.get_inode(ino).is_some()
}

fn trees_read(f: &Fixture) -> u64 {
    f.daemon.fake.calls().read_tree
}

fn read_only() -> OpenFlags {
    OpenFlags::new(libc::O_RDONLY)
}

#[test]
fn what_the_kernel_forgets_leaves_memory_and_comes_back_the_same() {
    let f = tried(|fake| {
        let dir = |n: usize| {
            let files = (0..20).map(|n| file(fake, &n.to_string())).collect();
            tree(fake, &format!("dir{n}"), vec![tree(fake, "deep", files)])
        };
        (0..10).map(dir).collect()
    });
    let mut seen = Map::new();
    let mut inodes = Vec::new();
    let mut see = |dir: InodeId, name: &str| {
        let entry = look(&f, dir, name).unwrap().unwrap();
        inodes.push(entry.attr.ino);
        entry.attr
    };
    for n in 0..10 {
        let dir = see(ROOT, &format!("dir{n}"));
        let deep = see(dir.ino, "deep");
        for name in 0..20 {
            seen.insert((n, name), see(deep.ino, &name.to_string()));
        }
    }
    let of_the_root = 11;
    assert_eq!(f.states.taken(), of_the_root + 10 * 21);
    assert!(inodes.iter().all(|ino| stays(&f, *ino)));
    let read = trees_read(&f);

    forget(&f, inodes.clone());
    assert!(!inodes.iter().any(|ino| stays(&f, *ino)));
    assert_eq!(f.states.taken(), of_the_root);

    for ((n, name), before) in seen {
        let ino = walk(&f, &format!("dir{n}/deep/{name}"));
        let after = wait(f.workspace.getattr(&f.op, ino)).unwrap().attr;
        assert_eq!((after.size, after.mtime), (before.size, before.mtime));
    }
    // A listing that went is read again.
    assert_eq!(trees_read(&f), read + 20);
}

#[test]
fn an_inode_keeps_its_number_while_its_directory_is_in_memory() {
    let f = tried(|fake| {
        let dir = vec![sized(fake, "file", false), link(fake, "link")];
        vec![tree(fake, "dir", dir)]
    });
    let dir = walk(&f, "dir");
    let (file, link) = (
        look(&f, dir, "file").unwrap().unwrap(),
        look(&f, dir, "link").unwrap().unwrap(),
    );
    let calls = f.daemon.fake.calls();
    forget(&f, [file.attr.ino, link.attr.ino]);
    assert!(!stays(&f, file.attr.ino) && !stays(&f, link.attr.ino));
    let listed: Vec<_> = list(&f, dir).into_iter().map(|entry| entry.ino).collect();
    assert_eq!(listed, [file.attr.ino, link.attr.ino]);
    assert_eq!(look(&f, dir, "file").unwrap(), Some(file));
    assert_eq!(look(&f, dir, "link").unwrap(), Some(link));
    // Nor are the size and the target fetched again.
    assert_eq!(f.daemon.fake.calls().stat_file, calls.stat_file);
    assert_eq!(f.daemon.fake.calls().read_symlink, calls.read_symlink);

    // No number is ever used for another file.
    let inodes = [file.attr.ino, link.attr.ino, dir];
    forget(&f, inodes);
    let again = [walk(&f, "dir/file"), walk(&f, "dir/link"), walk(&f, "dir")];
    assert_eq!(again[2], dir);
    assert!(!again[..2].iter().any(|ino| inodes.contains(ino)));
}

/// The answer was found and is not sent yet when the kernel forgets what it
/// had before.
#[test]
fn an_answer_on_its_way_keeps_the_inode() {
    let f = tried(|fake| vec![file(fake, "a")]);
    let ino = walk(&f, "a");
    let on_its_way = f.workspace.lookup(&f.op, ROOT, "a".as_ref());
    forget(&f, [ino]);
    assert!(stays(&f, ino));
    let LookupResult::Found(entry) = ready(on_its_way).unwrap() else {
        panic!("not there");
    };
    assert_eq!(entry.attr.ino, ino);
    ready(f.workspace.getattr(&f.op, ino)).unwrap();
    forget(&f, [ino]);
    assert!(!stays(&f, ino));
}

/// The last reference goes while a lookup waits for the size, and at the seam
/// between the backend that lacks it and the look for the node.
#[test]
fn a_lookup_that_waits_gives_the_entry_after_the_last_forget() {
    let f = tried(|fake| vec![sized(fake, "a", false)]);
    let first = walk(&f, "a");
    // Other content, whose size is not known, so that every lookup waits.
    let replace = |f: &Fixture, ino| {
        let state = f.states.file(ino).unwrap();
        let mut tree = state.tree_file().unwrap();
        tree.size = None;
        state.replace(tree);
    };
    replace(&f, first);
    let workspace = Arc::downgrade(&f.workspace);
    let forgotten = AtomicBool::new(false);
    f.workspace.seam.set(move |ino| {
        if !forgotten.swap(true, Ordering::SeqCst) {
            let workspace = workspace.upgrade().unwrap();
            workspace.forgotten(ino, 1);
            // The job may run on another thread. Here it has to be over.
            let start = Instant::now();
            while !workspace.uses.is_quiet() {
                assert!(start.elapsed() < SOON);
            }
        }
    });
    let hold = f.daemon.hold(|rpc, _| rpc == Rpc::StatFile);
    let before = f.daemon.fake.calls().stat_file;
    let lookup = start(pending(f.workspace.lookup(&f.op, ROOT, "a".as_ref())));
    hold.wait_for(1);
    settle(&f);
    assert!(stays(&f, first));
    drop(hold);
    let LookupResult::Found(entry) = soon(&lookup).unwrap() else {
        panic!("not there");
    };
    assert_eq!((entry.attr.ino, entry.attr.size), (first, 1));
    assert_eq!(f.daemon.fake.calls().stat_file, before + 1);
    forget(&f, [first]);
    assert!(!stays(&f, first));
}

fn until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < SOON, "{what}");
        std::thread::yield_now();
    }
}

/// Nothing else keeps the inode: it is as new, and could be made again.
#[test]
fn a_lookup_that_waits_keeps_a_new_inode_through_the_last_forget() {
    let f = tried(|fake| vec![sized(fake, "a", false)]);
    let ino = list(&f, ROOT)[0].ino;
    let hold = f.daemon.hold(|rpc, _| rpc == Rpc::StatFile);
    let lookup = start(pending(f.workspace.lookup(&f.op, ROOT, "a".as_ref())));
    hold.wait_for(1);
    f.workspace.uses.add(ino, |found| found.given += 1);
    forget(&f, [ino]);
    assert!(stays(&f, ino));
    drop(hold);
    let LookupResult::Found(entry) = soon(&lookup).unwrap() else {
        panic!("not there");
    };
    assert_eq!(entry.attr.ino, ino);
    assert_eq!(f.daemon.fake.calls().stat_file, 1, "it was asked for again");
    forget(&f, [ino]);
    assert!(!stays(&f, ino));
}

/// The lookup lacks nothing. It is stopped in the core, at the lock of the
/// inode, until the job for the last forget waits for its turn.
#[test]
fn a_lookup_in_the_core_keeps_the_inode_through_the_last_forget() {
    let f = Arc::new(tried(|fake| vec![file(fake, "a")]));
    // So that its time is stored, and nothing but a reference keeps it.
    let ino = walk(&f, "a");
    let inode = f.store.get_inode(ino).unwrap();
    let locked = inode.lock().unwrap();
    let (sender, found) = std::sync::mpsc::channel();
    let looks = Arc::clone(&f);
    std::thread::spawn(move || {
        let _ = sender.send(look(&looks, ROOT, "a"));
    });
    until("no lookup", || f.workspace.guard.readers() == 1);
    f.workspace.forgotten(ino, 1);
    until("no job", || f.workspace.guard.waiting().1 == 1);
    drop(locked);
    let entry = found.recv_timeout(SOON).unwrap().unwrap().unwrap();
    assert_eq!(entry.attr.ino, ino);
    settle(&f);
    assert!(stays(&f, ino));
    forget(&f, [ino]);
    assert!(!stays(&f, ino));
}

#[test]
fn a_lookup_that_fails_or_is_given_up_leaves_no_inode() {
    let f = tried(|fake| vec![sized(fake, "a", false), sized(fake, "b", false)]);
    list(&f, ROOT);
    let numbers: Vec<_> = list(&f, ROOT).iter().map(|entry| entry.ino).collect();
    let given_up = pending(f.workspace.lookup(&f.op, ROOT, "a".as_ref()));
    assert!(stays(&f, numbers[0]));
    drop(given_up);
    settle(&f);
    assert!(!stays(&f, numbers[0]));

    f.daemon
        .fake
        .inject_error(Rpc::StatFile, VfsError::eio("no"));
    look(&f, ROOT, "b").unwrap_err();
    settle(&f);
    assert!(!stays(&f, numbers[1]));
    f.daemon.fake.clear_error(Rpc::StatFile);
    assert_eq!(walk(&f, "b"), numbers[1]);
}

/// As for a program that was killed: the transport cancels the answer where it
/// waits.
#[test]
fn a_lookup_that_is_cancelled_where_it_waits_leaves_no_inode() {
    let f = tried(|fake| vec![sized(fake, "a", false)]);
    let ino = list(&f, ROOT)[0].ino;
    let hold = f.daemon.hold(|rpc, _| rpc == Rpc::StatFile);
    let answer = pending(f.workspace.lookup(&f.op, ROOT, "a".as_ref()));
    let cancel = answer.canceller();
    let lookup = start(answer);
    hold.wait_for(1);
    assert!(stays(&f, ino));
    cancel();
    let error = soon(&lookup).unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::Cancelled);
    settle(&f);
    assert!(!stays(&f, ino));
    drop(hold);
    assert_eq!(walk(&f, "a"), ino);
}

#[test]
fn an_open_file_is_read_after_its_name_was_forgotten() {
    let f = tried(|fake| vec![tree(fake, "dir", vec![file(fake, "text")])]);
    let (ws, op) = (&f.workspace, &f.op);
    let (dir, ino) = (walk(&f, "dir"), walk(&f, "dir/text"));
    let handles = [(); 2].map(|()| ws.open(op, ino, read_only()).unwrap().fh);
    // `walk` looked at the directory twice.
    forget(&f, [ino, dir, dir]);
    for fh in handles {
        assert!(stays(&f, ino) && stays(&f, dir));
        assert_eq!(wait(ws.read(op, ino, fh, 0, 10)).unwrap(), b"text");
        ws.release(op, ino, fh).unwrap();
        settle(&f);
    }
    assert!(!stays(&f, ino) && !stays(&f, dir));
}

#[test]
fn an_open_directory_stays_until_its_last_handle_is_closed() {
    let f = tried(|fake| vec![tree(fake, "dir", vec![file(fake, "a")])]);
    let (ws, op) = (&f.workspace, &f.op);
    let dir = walk(&f, "dir");
    let handles = [(); 2].map(|()| {
        let opened = wait(ws.opendir(op, dir, read_only()));
        opened.unwrap().directory_handle
    });
    forget(&f, [dir]);
    for fh in handles {
        assert!(stays(&f, dir));
        assert_eq!(list(&f, dir).len(), 1);
        ws.releasedir(op, dir, fh).unwrap();
        settle(&f);
    }
    assert!(!stays(&f, dir));
}

/// Requests can overtake each other, so the kernel's order does not count.
#[test]
fn a_directory_stays_until_the_last_inode_below_it_goes() {
    let f = tried(|fake| {
        let deep = tree(fake, "deep", vec![file(fake, "a"), file(fake, "b")]);
        vec![tree(fake, "dir", vec![deep])]
    });
    let dir = walk(&f, "dir");
    let deep = look(&f, dir, "deep").unwrap().unwrap().attr.ino;
    let [a, b] = ["a", "b"].map(|name| look(&f, deep, name).unwrap().unwrap().attr.ino);
    forget(&f, [dir]);
    forget(&f, [deep]);
    forget(&f, [a]);
    assert!(!stays(&f, a) && stays(&f, b) && stays(&f, deep) && stays(&f, dir));
    // Not a second node for the same directory.
    assert_eq!(walk(&f, "dir"), dir);
    forget(&f, [dir]);
    forget(&f, [b]);
    assert!(!stays(&f, b) && !stays(&f, deep) && !stays(&f, dir));
    assert_eq!(f.states.taken(), 2);
}

#[test]
fn a_wrong_count_ends_at_zero() {
    let f = tried(|fake| vec![file(fake, "a"), file(fake, "b")]);
    let ino = walk(&f, "a");
    // Numbers that nobody was given.
    forget(&f, [ROOT, InodeId::new(999)]);
    f.workspace.forgotten(ino, 5);
    f.workspace.forgotten(ino, u64::MAX);
    settle(&f);
    assert!(!stays(&f, ino) && stays(&f, ROOT));
    // The next reference counts from zero, not from below.
    assert_eq!(walk(&f, "a"), ino);
    assert_eq!(walk(&f, "a"), ino);
    forget(&f, [ino]);
    assert!(stays(&f, ino));
    forget(&f, [ino]);
    assert!(!stays(&f, ino));
}

/// A lookup came between the last forget and the job's turn.
#[test]
fn an_inode_that_is_used_again_before_its_turn_stays() {
    let f = tried(|fake| vec![file(fake, "a")]);
    let ino = walk(&f, "a");
    during_a_checkout(&f, &[ino], || {
        // What a lookup does, which has to wait here.
        f.workspace.uses.add(ino, |found| found.given += 1);
    });
    assert!(stays(&f, ino));
    forget(&f, [ino]);
    assert!(!stays(&f, ino));
}

/// What only memory has: the hook for changes, seen with what there is now.
#[test]
fn a_node_that_the_tree_cannot_make_again_stays() {
    // Without a place to store it, the time is only here.
    let f = tree_fixture(|fake| {
        let dir = tree(fake, "dir", vec![]);
        vec![file(fake, "a"), dir, link(fake, "link")]
    });
    let inodes = ["a", "dir", "link"].map(|name| walk(&f, name));
    forget(&f, inodes);
    assert!(inodes.iter().all(|ino| stays(&f, *ino)));

    // A name that the tree has was removed: only the listing knows.
    let f = tried(|fake| vec![tree(fake, "dir", vec![file(fake, "a"), file(fake, "b")])]);
    let dir = walk(&f, "dir");
    list(&f, dir);
    directory(&f, dir).remove_name("a");
    forget(&f, [dir]);
    assert!(stays(&f, dir));
    assert_eq!(look(&f, dir, "a").unwrap(), None);

    // A state that a panic left half-changed.
    let f = tried(|fake| vec![file(fake, "a")]);
    let ino = walk(&f, "a");
    f.states.file(ino).unwrap().poison();
    forget(&f, [ino]);
    assert!(stays(&f, ino));

    // An inode without a name, or with a second one.
    for parents in [vec![], vec![ROOT, ROOT]] {
        let f = tried(|fake| vec![file(fake, "a")]);
        let ino = walk(&f, "a");
        f.store.get_inode(ino).unwrap().lock().unwrap().parents = parents;
        forget(&f, [ino]);
        assert!(stays(&f, ino));
    }
}

/// The same with a state directory, so that it can be changed.
fn changeable(entries: impl FnOnce(&FakeCas) -> Vec<TreeEntry>) -> Tried {
    let state_dir = tempfile::tempdir().unwrap();
    let (signal, _announced) = DirtySignal::new();
    let overlay = Overlay::new(state_dir.path(), TreeId::new(vec![1]), signal).unwrap();
    Tried {
        f: changed_fixture(&Arc::new(overlay), entries),
        _state_dir: state_dir,
    }
}

fn set(f: &Fixture, ino: InodeId, changes: AttrChanges) {
    wait(f.workspace.setattr(&f.op, ino, None, changes)).unwrap();
}

/// Makes an empty file, or opens the one that is there, and closes it.
fn create(f: &Fixture, dir: InodeId, name: &str) -> InodeId {
    let flags = OpenFlags::new(libc::O_RDONLY | libc::O_CREAT);
    let made = f.workspace.create(&f.op, dir, name.as_ref(), 0o644, flags);
    let (entry, fh) = wait(made).unwrap();
    f.workspace.release(&f.op, entry.attr.ino, fh).unwrap();
    entry.attr.ino
}

#[test]
fn what_was_changed_stays_and_what_was_not_goes() {
    let day = SystemTime::UNIX_EPOCH + Duration::from_secs(86400);
    type Change<'a> = &'a dyn Fn(&Fixture, InodeId);
    let changes: [(&str, &str, Change<'_>); 7] = [
        ("content", "dir/a", &|f, ino| {
            let size = Some(0);
            let changes = AttrChanges {
                size,
                ..Default::default()
            };
            set(f, ino, changes);
        }),
        ("mode of a file", "dir/a", &|f, ino| {
            let perm = Some(0o600);
            let changes = AttrChanges {
                perm,
                ..Default::default()
            };
            set(f, ino, changes);
        }),
        ("time of a file", "dir/a", &|f, ino| {
            let mtime = Some(TimeOrNow::SpecificTime(day));
            let changes = AttrChanges {
                mtime,
                ..Default::default()
            };
            set(f, ino, changes);
        }),
        ("time of a symlink", "dir/link", &|f, ino| {
            let atime = Some(TimeOrNow::SpecificTime(day));
            let changes = AttrChanges {
                atime,
                ..Default::default()
            };
            set(f, ino, changes);
        }),
        ("mode of a directory", "dir", &|f, ino| {
            let perm = Some(0o700);
            let changes = AttrChanges {
                perm,
                ..Default::default()
            };
            set(f, ino, changes);
        }),
        ("removed file", "dir", &|f, ino| {
            wait(f.workspace.unlink(&f.op, ino, "a".as_ref())).unwrap();
        }),
        ("removed symlink", "dir", &|f, ino| {
            wait(f.workspace.unlink(&f.op, ino, "link".as_ref())).unwrap();
        }),
    ];
    for (what, path, change) in changes {
        let f = changeable(|fake| {
            let dir = vec![file(fake, "a"), file(fake, "b"), link(fake, "link")];
            vec![tree(fake, "dir", dir)]
        });
        let [dir, b, changed] = ["dir", "dir/b", path].map(|path| walk(&f, path));
        change(&f, changed);
        let before = wait(f.workspace.getattr(&f.op, changed)).unwrap().attr;
        let names = |f: &Fixture| list(f, dir).into_iter().map(|entry| entry.name);
        let listed: Vec<_> = names(&f).collect();
        // Each walk has looked it up.
        f.workspace.forgotten(dir, 3);
        forget(&f, [b, changed].into_iter().filter(|ino| *ino != dir));
        assert!(!f.workspace.uses.is_used(dir), "{what}");
        assert!(!stays(&f, b), "{what}");
        assert!(stays(&f, dir) && stays(&f, changed), "{what}");
        let after = wait(f.workspace.getattr(&f.op, changed)).unwrap().attr;
        assert_eq!(after, before, "{what}");
        assert!(names(&f).eq(listed), "{what}");
    }
}

#[test]
fn each_new_entry_gives_one_reference_and_stays_after_it() {
    let f = changeable(|fake| vec![tree(fake, "dir", vec![file(fake, "old")])]);
    let (ws, op, dir) = (&f.workspace, &f.op, walk(&f, "dir"));
    let entry = |made| {
        let entry: EntryResult = wait(made).unwrap();
        entry.attr.ino
    };
    let made = [
        create(&f, dir, "file"),
        entry(ws.mknod(op, dir, "node".as_ref(), S_IFREG | 0o644)),
        entry(ws.mkdir(op, dir, "below".as_ref(), 0o755)),
        entry(ws.symlink(op, dir, "link".as_ref(), "target".as_ref())),
    ];
    let old = create(&f, dir, "old");
    for ino in made.into_iter().chain([old]) {
        assert!(ws.uses.is_used(ino));
        forget(&f, [ino]);
        assert!(!ws.uses.is_used(ino));
        assert_eq!(stays(&f, ino), ino != old);
    }
    forget(&f, [dir]);
    let names = ["file", "node", "below", "link"];
    assert_eq!(names.map(|name| walk(&f, &format!("dir/{name}"))), made);
}

/// The file that says what is ignored has its number with the listing, whether
/// somebody looks at it or not.
#[test]
fn rules_that_left_memory_hold_and_can_be_changed() {
    let f = changeable(|fake| {
        let rules = TreeEntry {
            name: ".gitignore".to_owned(),
            ..sized(fake, "*.o", true)
        };
        vec![tree(fake, "dir", vec![rules])]
    });
    let dir = walk(&f, "dir");
    let empty = f.states.taken();
    list(&f, dir);
    assert_eq!(f.states.taken(), empty + 1);
    forget(&f, [dir]);
    assert!(!stays(&f, dir));
    assert_eq!(f.states.taken(), empty);

    let [dir, rules] = ["dir", "dir/.gitignore"].map(|path| walk(&f, path));
    forget(&f, [rules]);
    assert!(!stays(&f, rules));
    let overlay = f.states.overlay().unwrap();
    let is_ignored = |name| {
        let ino = create(&f, dir, name);
        overlay.classifier().is_ignored_node(ino.into())
    };
    assert!(is_ignored("1.o") && !is_ignored("1.tmp"));

    let rules = walk(&f, "dir/.gitignore");
    let flags = OpenFlags::new(libc::O_WRONLY);
    let fh = f.workspace.open(&f.op, rules, flags).unwrap().fh;
    let written = f.workspace.write(&f.op, rules, fh, 0, b"*.tmp", flags);
    assert_eq!(wait(written).unwrap(), 5);
    assert!(!is_ignored("2.o") && is_ignored("2.tmp"));
}

#[test]
fn the_marker_stays() {
    let dir = tempfile::tempdir().unwrap();
    let times = Arc::new(CleanTimes::open(dir.path()));
    let marker = MarkerConfig {
        daemon_socket: "/run/jj.sock".into(),
        workspace: crate::cas::WorkspaceRef::new("repo", "ws"),
    };
    let f = tree_fixture_with(Arc::new(RealClock), Some(times), Some(&marker), |fake| {
        vec![file(fake, "a")]
    });
    let taken = f.states.taken();
    let mut inodes = vec![walk(&f, ".jj")];
    let mut at = 0;
    while let Some(&dir) = inodes.get(at) {
        at += 1;
        if f.store.get_inode(dir).unwrap().lock().unwrap().is_dir() {
            for entry in list(&f, dir) {
                let name = entry.name.to_str().unwrap();
                inodes.push(look(&f, dir, name).unwrap().unwrap().attr.ino);
            }
        }
    }
    assert!(inodes.len() > 1);
    forget(&f, inodes.clone());
    assert!(inodes.iter().all(|ino| stays(&f, *ino)));
    assert_eq!(f.states.taken(), taken);
}

/// Queues `inodes` while the caller has the workspace for itself, as a checkout
/// has. The job looks at them after `checkout`.
fn during_a_checkout(f: &Fixture, inodes: &[InodeId], checkout: impl FnOnce()) {
    let alone = f.workspace.guard.exclusive();
    for ino in inodes {
        f.workspace.forgotten(*ino, 1);
    }
    let start = Instant::now();
    while f.workspace.guard.waiting().1 == 0 {
        assert!(start.elapsed() < SOON, "the job did not start");
        std::thread::sleep(Duration::from_millis(1));
    }
    checkout();
    drop(alone);
    settle(f);
}

fn directory(f: &Fixture, ino: InodeId) -> Arc<DirectoryState> {
    match f.states.node(ino) {
        Some(Node::Directory(state)) => state,
        _ => panic!("not a directory"),
    }
}

#[test]
fn a_file_that_a_checkout_changes_goes_only_if_its_directory_has_the_new_one() {
    for (listing_too, goes) in [(false, false), (true, true)] {
        let f = tried(|fake| vec![file(fake, "a"), file(fake, "b")]);
        let ino = walk(&f, "a");
        let new = f.daemon.fake.insert_file(b"new text");
        during_a_checkout(&f, &[ino], || {
            let state = f.states.file(ino).unwrap();
            let mut tree = state.tree_file().unwrap();
            (tree.file_id, tree.size) = (new.clone(), Some(8));
            state.replace(tree);
            if listing_too {
                let entry = TreeEntryKind::File {
                    file_id: new.clone(),
                    executable: false,
                    size: Some(8),
                };
                let root = f.daemon.fake.insert_tree(vec![]);
                directory(&f, ROOT).check_out(root, "a", Some(entry));
            }
        });
        assert_eq!(!stays(&f, ino), goes);
        // The new content in both cases, never what the old listing said.
        assert_eq!(look(&f, ROOT, "a").unwrap().unwrap().attr.size, 8);
        let fh = f.workspace.open(&f.op, ino, read_only()).unwrap().fh;
        let read = wait(f.workspace.read(&f.op, ino, fh, 0, 20));
        assert_eq!(read.unwrap(), b"new text");
    }
}

#[test]
fn a_file_whose_name_a_checkout_removes_never_comes_back() {
    let f = tried(|fake| vec![tree(fake, "dir", vec![file(fake, "a"), file(fake, "b")])]);
    let dir = walk(&f, "dir");
    let [a, b] = ["a", "b"].map(|name| look(&f, dir, name).unwrap().unwrap().attr.ino);
    during_a_checkout(&f, &[a, b], || {
        let new = f.daemon.fake.insert_tree(vec![file(&f.daemon.fake, "b")]);
        directory(&f, dir).check_out(new, "a", None);
    });
    assert_eq!(look(&f, dir, "a").unwrap(), None);
    assert_eq!(list(&f, dir).len(), 1);
    // It has a name no more, so nothing says that it could be made again.
    assert!(stays(&f, a) && !stays(&f, b));
}

#[test]
fn a_directory_that_a_checkout_replaces_is_made_from_the_new_tree() {
    for (listing_too, goes) in [(false, false), (true, true)] {
        let f = tried(|fake| vec![tree(fake, "dir", vec![file(fake, "old")])]);
        let dir = walk(&f, "dir");
        let fake = &f.daemon.fake;
        let new = fake.insert_tree(vec![file(fake, "new")]);
        during_a_checkout(&f, &[dir], || {
            directory(&f, dir).replace(TreeDirectory {
                tree_id: new.clone(),
                origin_path: "dir".to_owned(),
            });
            if listing_too {
                let entry = TreeEntryKind::Tree {
                    tree_id: new.clone(),
                };
                directory(&f, ROOT).check_out(fake.insert_tree(vec![]), "dir", Some(entry));
            }
        });
        assert_eq!(!stays(&f, dir), goes);
        assert_eq!(walk(&f, "dir"), dir);
        assert_eq!(list(&f, dir)[0].name, "new");
        assert_eq!(look(&f, dir, "old").unwrap(), None);
    }
}

/// Every request waits while a turn runs, so a large forget takes many.
#[test]
fn a_large_forget_is_done_in_short_turns() {
    const FILES: usize = 100_000;
    const DIRS: usize = 100;
    let f = tried(|fake| {
        let dir = |n: usize| {
            let files = (0..FILES / DIRS).map(|n| file(fake, &n.to_string()));
            tree(fake, &format!("dir{n}"), files.collect())
        };
        (0..DIRS).map(dir).collect()
    });
    let mut inodes = Vec::new();
    for n in 0..DIRS {
        let dir = walk(&f, &format!("dir{n}"));
        for name in 0..FILES / DIRS {
            let entry = look(&f, dir, &name.to_string()).unwrap().unwrap();
            inodes.push(entry.attr.ino);
        }
        inodes.push(dir);
    }
    let start = Instant::now();
    for ino in &inodes {
        f.workspace.forgotten(*ino, 1);
    }
    let told = start.elapsed();
    settle(&f);
    let all = start.elapsed();
    assert_eq!(f.states.taken(), DIRS + 1);
    let mut turns = f.workspace.turns.lock().unwrap().clone();
    turns.sort_unstable();
    assert!(turns.len() >= FILES / TURN, "{} turns", turns.len());
    let (median, longest) = (turns[turns.len() / 2], turns[turns.len() - 1]);
    eprintln!(
        "MEASURED {FILES} files in {DIRS} directories forgotten: told in {told:?}, gone after \
         {all:?}, {} turns under the guard, median {median:?}, longest {longest:?}",
        turns.len()
    );
}

/// The one turn that may exceed its bound.
#[test]
fn a_huge_directory_is_looked_at_once_when_it_is_empty() {
    const FILES: usize = 100_000;
    let f = tried(|fake| {
        let files = (0..FILES).map(|n| file(fake, &n.to_string()));
        vec![tree(fake, "dir", files.collect())]
    });
    let dir = walk(&f, "dir");
    let mut inodes = vec![dir];
    for name in 0..FILES {
        let entry = look(&f, dir, &name.to_string()).unwrap().unwrap();
        inodes.push(entry.attr.ino);
    }
    // The directory first, so that it is looked at after every turn.
    let start = Instant::now();
    forget(&f, inodes);
    let all = start.elapsed();
    assert_eq!(f.states.taken(), 2);
    let turns = f.workspace.turns.lock().unwrap();
    let longest = turns.iter().max().unwrap();
    eprintln!(
        "MEASURED one directory with {FILES} files forgotten: gone after {all:?}, {} turns under \
         the guard, longest {longest:?}",
        turns.len()
    );
}

/// The queue has each number once, however often its last use ends.
#[test]
fn the_queue_is_no_longer_than_there_are_inodes() {
    let f = tried(|fake| vec![file(fake, "a"), file(fake, "b")]);
    let inodes = ["a", "b"].map(|name| walk(&f, name));
    let alone = f.workspace.guard.exclusive();
    for _ in 0..1000 {
        for ino in inodes {
            f.workspace.uses.add(ino, |found| found.given += 1);
            f.workspace.forgotten(ino, 2);
        }
    }
    let table = f.workspace.uses.table();
    // The job may have one of them.
    assert!(table.queue.len() <= 2, "{}", table.queue.len());
    assert_eq!(table.queue.len(), table.queued.len());
    drop(table);
    drop(alone);
    settle(&f);
    assert!(!inodes.iter().any(|ino| stays(&f, *ino)));
}

/// Threads that look, read and forget as they like, over a small tree so that
/// they meet: every name is found each time, with its content.
#[test]
fn no_lookup_fails_while_others_forget() {
    const ROUNDS: usize = 3000;
    let f = Arc::new(tried(|fake| {
        let dir = |name: &str| {
            let files = vec![sized(fake, "x", false), file(fake, "y")];
            tree(fake, name, files)
        };
        vec![dir("one"), dir("two")]
    }));
    let done = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let (f, done) = (&f, &done);
            scope.spawn(move || {
                let (ws, op) = (&f.workspace, &f.op);
                for round in 0..ROUNDS {
                    let dir = walk(f, ["one", "two"][(thread + round) % 2]);
                    let name = ["x", "y"][round / 2 % 2];
                    let ino = look(f, dir, name).unwrap().unwrap().attr.ino;
                    if round % 3 == 0 {
                        let fh = ws.open(op, ino, read_only()).unwrap().fh;
                        ws.forgotten(ino, 1);
                        ws.forgotten(dir, 1);
                        let read = wait(ws.read(op, ino, fh, 0, 10)).unwrap();
                        assert_eq!(read, name.as_bytes());
                        ws.release(op, ino, fh).unwrap();
                    } else {
                        ws.forgotten(dir, 1);
                        ws.forgotten(ino, 1);
                    }
                }
                done.fetch_add(1, Ordering::SeqCst);
            });
        }
    });
    assert_eq!(done.load(Ordering::SeqCst), 8);
    settle(&f);
    assert_eq!(f.states.taken(), 3);
    assert!(f.workspace.uses.table().used.is_empty());
}

/// A checkout and a snapshot take names away without a request for each.
#[test]
fn what_lost_its_name_without_the_kernel_goes_when_told() {
    let f = changeable(|fake| vec![file(fake, "a")]);
    let made = [create(&f, ROOT, "one"), create(&f, ROOT, "two")];
    forget(&f, made);
    assert!(made.iter().all(|ino| stays(&f, *ino)), "they are changed");
    for name in ["one", "two"] {
        wait(f.workspace.unlink(&f.op, ROOT, name.as_ref())).unwrap();
    }
    let used = create(&f, ROOT, "used");
    wait(f.workspace.unlink(&f.op, ROOT, "used".as_ref())).unwrap();
    f.workspace.retire_removed();
    settle(&f);
    assert!(!made.iter().any(|ino| stays(&f, *ino)));
    assert!(stays(&f, used));
    forget(&f, [used]);
    assert!(!stays(&f, used));
}

/// The index is on disk, and then the directory of the bytes refuses the
/// deletion.
#[test]
fn bytes_that_could_not_be_deleted_go_at_the_next_snapshot() {
    use std::os::unix::fs::PermissionsExt as _;
    if rustix::process::geteuid().is_root() {
        return;
    }
    let f = changeable(|_| Vec::new());
    let overlay = f.states.overlay().unwrap();
    let data = overlay.state_dir().join("overlay/data");
    let files = || std::fs::read_dir(&data).unwrap().count();
    let allow = |mode| {
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for name in ["a", "b"] {
        let ino = create(&f, InodeId::ROOT, name);
        let flags = OpenFlags::new(libc::O_WRONLY);
        let fh = f.workspace.open(&f.op, ino, flags).unwrap().fh;
        let written = f.workspace.write(&f.op, ino, fh, 0, b"text", flags);
        wait(written).unwrap();
        f.workspace.release(&f.op, ino, fh).unwrap();
    }
    assert_eq!(files(), 2);
    allow(0o500);
    for name in ["a", "b"] {
        let ino = walk(&f, name);
        wait(f.workspace.unlink(&f.op, InodeId::ROOT, name.as_ref())).unwrap();
        forget(&f, [ino, ino]);
    }
    f.workspace.snapshot().unwrap();
    assert_eq!(files(), 2);
    // Nothing has changed since, so the next one does not walk.
    allow(0o700);
    f.workspace.snapshot().unwrap();
    assert_eq!(files(), 0);
}

/// A removed file with bytes that nobody uses any more, but that is not queued.
fn removed_file(f: &Fixture, name: &str) -> InodeId {
    let ino = create(f, ROOT, name);
    let flags = OpenFlags::new(libc::O_WRONLY);
    let fh = f.workspace.open(&f.op, ino, flags).unwrap().fh;
    wait(f.workspace.write(&f.op, ino, fh, 0, b"text", flags)).unwrap();
    f.workspace.release(&f.op, ino, fh).unwrap();
    settle(f);
    wait(f.workspace.unlink(&f.op, ROOT, name.as_ref())).unwrap();
    ino
}

/// As if the last sync ended a minute from now: only something else than the
/// time ends a pause that begins now.
fn pause_for_a_minute(f: &Fixture) {
    let mut table = f.workspace.uses.table();
    table.synced = Some(Instant::now() + Duration::from_secs(60));
}

fn bytes_files(f: &Fixture) -> usize {
    let data = f.states.overlay().unwrap().state_dir().join("overlay/data");
    std::fs::read_dir(data).unwrap().count()
}

/// Removes `count` files that the job then holds in one pause.
fn removed_in_a_pause(f: &Fixture, count: usize) {
    let gone: Vec<_> = (0..count)
        .map(|n| removed_file(f, &n.to_string()))
        .collect();
    pause_for_a_minute(f);
    for ino in gone {
        f.workspace.forgotten(ino, 1);
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(bytes_files(f), count, "there is no pause");
}

#[test]
fn the_removals_of_one_turn_share_one_sync() {
    let f = changeable(|_| Vec::new());
    let classifier = f.states.overlay().unwrap().classifier();
    removed_in_a_pause(&f, 10);
    let before = classifier.index_syncs_made();
    let start = Instant::now();
    // The turn that the job waits to make, on this thread.
    f.workspace.retire_some();
    assert_eq!(bytes_files(&f), 0);
    assert_eq!(classifier.index_syncs_made(), before + 1);
    // The next turn waits from this sync on.
    let synced = f.workspace.uses.table().synced.unwrap();
    assert!((start..=Instant::now()).contains(&synced));
    f.workspace.mount_gone();
    settle(&f);
}

#[test]
fn a_failed_sync_keeps_the_bytes_of_every_removal_that_shares_it() {
    let f = changeable(|_| Vec::new());
    let classifier = f.states.overlay().unwrap().classifier();
    removed_in_a_pause(&f, 10);
    classifier.before_index_sync(Box::new(|| Err(std::io::ErrorKind::Other.into())));
    let before = classifier.index_syncs_made();
    f.workspace.retire_some();
    assert_eq!(classifier.index_syncs_made(), before + 1);
    assert_eq!(bytes_files(&f), 10);
    // The next attempt, whose sync works, deletes them all.
    f.workspace.delete_bytes();
    assert_eq!(bytes_files(&f), 0);
    f.workspace.mount_gone();
    settle(&f);
}

/// Until the directory of the index is synced, a crash of the machine can
/// bring the index before a rewrite back, with the record of a removed file.
/// Its bytes must still be there then.
#[test]
fn bytes_stay_while_a_rewritten_index_may_not_keep_its_name() {
    for by_compaction in [true, false] {
        let f = changeable(|_| Vec::new());
        let ino = removed_file(&f, "a");
        assert_eq!(bytes_files(&f), 1);
        let overlay = f.states.overlay().unwrap();
        let classifier = overlay.classifier();
        let index = overlay.state_dir().join("overlay/index");
        let failed = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&failed);
        // All on this thread: the rewrite, and what `mount_gone` does.
        crate::overlay_index::at_directory_sync(Some(Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        })));
        let lines = || std::fs::read_to_string(&index).unwrap();
        if by_compaction {
            let before = lines();
            classifier.set_compaction_slack(0);
            overlay.compact_index();
            assert_ne!(lines(), before, "not rewritten");
        } else {
            // A failed sync: the next use rewrites the index, in the job.
            classifier.before_index_sync(Box::new(|| Err(std::io::ErrorKind::Other.into())));
            assert!(classifier.sync_index_apart().is_err());
        }
        f.workspace.mount_gone();
        crate::overlay_index::at_directory_sync(None);
        assert!(failed.load(Ordering::SeqCst) > 0, "nothing was rewritten");
        assert!(!stays(&f, ino), "not retired");
        assert_eq!(bytes_files(&f), 1, "by compaction: {by_compaction}");

        // Once the directory can be synced, they go. That is done once.
        let synced = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&synced);
        crate::overlay_index::at_directory_sync(Some(Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })));
        f.workspace.mount_gone();
        assert_eq!(bytes_files(&f), 0, "by compaction: {by_compaction}");
        removed_file(&f, "b");
        f.workspace.mount_gone();
        crate::overlay_index::at_directory_sync(None);
        assert_eq!(bytes_files(&f), 0, "by compaction: {by_compaction}");
        assert_eq!(synced.load(Ordering::SeqCst), 1, "{by_compaction}");
    }
}

/// The same if the start has rewritten the index: here, as an earlier jjfsd was
/// killed in the middle of a line.
#[test]
fn bytes_stay_while_the_index_of_the_start_may_not_keep_its_name() {
    use std::io::Write as _;

    let dir = tempfile::tempdir().unwrap();
    drop(Files::start(dir.path()));
    let index = dir.path().join("overlay/index");
    let mut index = std::fs::File::options().append(true).open(index).unwrap();
    index.write_all(b"set\thalf").unwrap();
    let fail = |fail: bool| {
        crate::overlay_index::at_directory_sync(fail.then(|| {
            let fails = || Err(std::io::Error::from_raw_os_error(libc::EIO));
            Box::new(fails) as Box<dyn FnMut() -> std::io::Result<()>>
        }));
    };
    fail(true);
    let files = Files::start(dir.path());
    removed_file(&files.f, "new");
    files.f.workspace.mount_gone();
    fail(false);
    assert_eq!(files.bytes_files(), 1);
    files.f.workspace.mount_gone();
    assert_eq!(files.bytes_files(), 0);
}

#[test]
fn a_turn_waits_only_for_a_sync_just_before_it() {
    let synced = Instant::now();
    let mut table = Table {
        queue: (0..TURN as u64 - 1).map(|n| InodeId::from(n + 2)).collect(),
        ..Table::default()
    };
    assert_eq!(table.pause_ends(), None, "nothing was synced yet");
    table.synced = Some(synced);
    assert_eq!(table.pause_ends(), Some(synced + PAUSE));
    table.queue.push_back(InodeId::from(1000));
    assert_eq!(table.pause_ends(), None, "enough for a turn");
    table.queue.pop_back();
    table.ending = true;
    assert_eq!(table.pause_ends(), None, "the end");
}

/// The queue must not grow for as long as a pause lasts.
#[test]
fn enough_for_a_turn_ends_a_pause() {
    let f = changeable(|_| Vec::new());
    let gone: Vec<_> = (0..TURN)
        .map(|n| removed_file(&f, &n.to_string()))
        .collect();
    let (last, others) = gone.split_last().unwrap();
    pause_for_a_minute(&f);
    for ino in others {
        f.workspace.forgotten(*ino, 1);
    }
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(bytes_files(&f), TURN, "there is no pause");
    f.workspace.forgotten(*last, 1);
    settle(&f);
    assert_eq!(bytes_files(&f), 0);
}

/// A stop of jjfsd waits for the end, and then for its threads.
#[test]
fn the_end_waits_for_no_pause() {
    let f = changeable(|_| Vec::new());
    let ino = removed_file(&f, "a");
    pause_for_a_minute(&f);
    f.workspace.forgotten(ino, 1);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(bytes_files(&f), 1, "there is no pause");
    f.workspace.mount_gone();
    assert_eq!(bytes_files(&f), 0);
    // The job, too, which waits for less than a minute.
    settle(&f);
}

/// Else the state directory stays locked for the next jjfsd.
#[test]
fn a_pause_does_not_keep_the_workspace() {
    let f = changeable(|_| Vec::new());
    let ino = removed_file(&f, "a");
    let before = Arc::strong_count(&f.workspace);
    pause_for_a_minute(&f);
    f.workspace.forgotten(ino, 1);
    std::thread::sleep(Duration::from_millis(50));
    assert!(!f.workspace.uses.is_quiet(), "there is no pause");
    assert_eq!(Arc::strong_count(&f.workspace), before);
    f.workspace.mount_gone();
    settle(&f);
}

/// The table of paths would grow with every directory ever visited.
#[test]
fn a_directory_that_leaves_memory_leaves_the_classifier_too() {
    let f = changeable(|fake| {
        let rules = sized(fake, ".gitignore", true);
        let deep = tree(fake, "deep", vec![file(fake, "a")]);
        vec![tree(fake, "dir", vec![rules, deep])]
    });
    let overlay = f.states.overlay().unwrap().clone();
    let known = |ino: InodeId| overlay.classifier().dir_path(ino.into());
    let (dir, deep) = (walk(&f, "dir"), walk(&f, "dir/deep"));
    assert_eq!(known(deep).as_deref(), Some("dir/deep"));
    f.workspace.forgotten(deep, 1);
    f.workspace.forgotten(dir, 2);
    settle(&f);
    assert!(!stays(&f, dir) && !stays(&f, deep));
    assert_eq!((known(dir), known(deep)), (None, None));
    // It has a path again, and changes below it find it.
    let deep = walk(&f, "dir/deep");
    assert_eq!(known(deep).as_deref(), Some("dir/deep"));
    create(&f, deep, "new");
}

/// A turn queues the directory of what it took out, after it has looked at the
/// queue for the last time. The end takes that one, too.
#[test]
fn the_end_takes_the_directory_of_the_last_file_too() {
    let f = changeable(|fake| vec![tree(fake, "dir", vec![file(fake, "a")])]);
    let dir = walk(&f, "dir");
    let a = walk(&f, "dir/a");
    // Not by a forget, which would start the job.
    f.workspace.uses.queue(a);
    f.workspace.mount_gone();
    assert!(!stays(&f, a));
    assert!(!stays(&f, dir), "the directory stays");
    assert!(f.workspace.uses.is_quiet());
}

/// The answer would have given a reference. The kernel gets an error, so it
/// never takes that one back.
#[test]
fn an_open_that_fails_after_the_lookup_leaves_no_inode() {
    let f = changeable(|fake| vec![tree(fake, "dir", vec![])]);
    // Its time is recorded, without which it would stay.
    let dir = walk(&f, "dir");
    forget(&f, [dir]);
    assert!(!stays(&f, dir));
    // The name is there already, and a directory cannot be opened as a file.
    let name = "dir".as_ref();
    let created = f.workspace.create(&f.op, ROOT, name, 0o644, read_only());
    assert_eq!(wait(created).unwrap_err().errno(), libc::EISDIR);
    settle(&f);
    let ino = list(&f, ROOT)[0].ino;
    assert!(!stays(&f, ino), "the inode is never let go");
}
