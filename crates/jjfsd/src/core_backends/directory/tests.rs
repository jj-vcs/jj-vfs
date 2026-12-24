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

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use core_vfs::core_vfs::clock::Clock;
use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileAttr;
use core_vfs::core_vfs::vfs_core::LookupResult;

use super::super::test_support::*;
use super::super::workspace::LARGE_READS;
use super::super::*;
use super::*;
use crate::cas::TreePage;
use crate::cas::WorkspaceRef;
use crate::clean_times::CleanTimes;
use crate::control::DirtySignal;
use crate::fake_cas::FakeCas;
use crate::fake_cas::Rpc;
use crate::marker_tree::MarkerConfig;

mod changed_names;
mod fetch;
mod kept_modes;

const ROOT: InodeId = InodeId::ROOT;
const PAST_FAILURE_HOLD: Duration = FAILURE_HOLD.saturating_add(Duration::from_millis(100));

fn file(fake: &FakeCas, name: &str) -> TreeEntry {
    let content = name.as_bytes();
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: fake.insert_file(content),
            executable: false,
            size: Some(content.len() as u64),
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

fn files(fake: &FakeCas) -> Vec<TreeEntry> {
    ["a", "b", "c", "d"].map(|name| file(fake, name)).into()
}

fn page(entries: Vec<TreeEntry>, next: &str) -> VfsResult<TreePage> {
    Ok(TreePage {
        entries,
        next_page_token: Some(next.to_owned()),
        skipped: 0,
    })
}

fn wait<T>(reply: Reply<T>) -> VfsResult<T> {
    match reply {
        Reply::Ready(result) => result,
        Reply::Pending(pending) => pending.run(),
    }
}

impl Fixture {
    fn look(&self, parent: InodeId, name: &str) -> Reply<LookupResult> {
        self.workspace.lookup(&self.op, parent, name.as_ref())
    }

    fn find(&self, parent: InodeId, name: &str) -> VfsResult<Option<FileAttr>> {
        Ok(match wait(self.look(parent, name))? {
            LookupResult::Found(entry) => Some(entry.attr),
            LookupResult::NotFound { .. } => None,
        })
    }

    fn ino(&self, parent: InodeId, name: &str) -> InodeId {
        self.find(parent, name).unwrap().unwrap().ino
    }

    fn open_directory(&self, ino: InodeId) -> Reply<OpendirResult> {
        let flags = OpenFlags::new(libc::O_RDONLY);
        self.workspace.opendir(&self.op, ino, flags)
    }

    fn entries_from(
        &self,
        ino: InodeId,
        offset: u64,
        limit: usize,
    ) -> VfsResult<Vec<DirectoryEntry>> {
        let fh = FileHandle::new(0);
        wait(self.workspace.readdir(&self.op, ino, fh, offset, limit))
    }

    fn list(&self, ino: InodeId) -> Vec<DirectoryEntry> {
        self.entries_from(ino, 0, usize::MAX).unwrap()
    }

    fn names(&self, ino: InodeId) -> Vec<String> {
        let entries = self.list(ino).into_iter().skip(2);
        entries.map(|e| e.name.into_string().unwrap()).collect()
    }

    fn time(&self, ino: InodeId) -> SystemTime {
        wait(self.workspace.getattr(&self.op, ino))
            .unwrap()
            .attr
            .mtime
    }

    /// The paths of the trees that were read, a page each.
    fn trees_read(&self) -> Vec<String> {
        let log = self.daemon.fake.call_log().into_iter();
        let trees = log.filter(|call| call.rpc == Rpc::ReadTree);
        trees.map(|call| call.repo_path.unwrap()).collect()
    }

    fn state(&self, ino: InodeId) -> Arc<DirectoryState> {
        match self.states.node(ino) {
            Some(super::super::inode_states::Node::Directory(state)) => state,
            _ => panic!("not a directory"),
        }
    }
}

/// A listing makes no inode. The number it shows is the one a lookup gives
/// later, and is taken from the start.
#[test]
fn a_listing_reserves_numbers_and_makes_no_inodes() {
    let f = tree_fixture(|fake| (0..5000).map(|n| file(fake, &n.to_string())).collect());
    let listed = f.list(ROOT);
    assert_eq!(listed.len(), 5002);
    assert_eq!(f.states.taken(), 5001);
    for entry in &listed[2..] {
        assert!(f.store.get_inode(entry.ino).is_none());
    }
    for entry in [&listed[2], &listed[4000]] {
        let name = entry.name.to_str().unwrap();
        for _ in 0..2 {
            let attr = f.find(ROOT, name).unwrap().unwrap();
            assert_eq!((attr.ino, attr.size), (entry.ino, name.len() as u64));
        }
        assert!(f.store.get_inode(entry.ino).is_some());
    }
    assert!(f.store.get_inode(listed[3].ino).is_none());
    assert_eq!(f.list(ROOT), listed);
    assert_eq!(f.states.taken(), 5001);
    assert_eq!(f.trees_read().len(), 1);
    // The numbers go with the directory.
    let kept = [listed[2].ino, listed[4000].ino];
    f.store.remove_inode(ROOT).unwrap();
    assert_eq!(f.states.taken(), kept.len());
}

#[test]
fn only_the_tree_that_is_asked_for_is_read() {
    let f = tree_fixture(|fake| {
        let deep = tree(fake, "deep", vec![file(fake, "x")]);
        vec![tree(fake, "sub", vec![deep]), file(fake, "z")]
    });
    ready(f.workspace.getattr(&f.op, ROOT)).unwrap();
    assert!(f.trees_read().is_empty());
    drop(pending(f.look(ROOT, "sub")));
    drop(pending(f.open_directory(ROOT)));
    assert!(f.trees_read().is_empty());
    assert_eq!(f.states.taken(), 1);

    let sub = f.ino(ROOT, "sub");
    let attr = ready(f.workspace.getattr(&f.op, sub)).unwrap().attr;
    assert_eq!((attr.kind, attr.perm), (FileType::Directory, 0o755));
    let kinds: Vec<_> = f.list(ROOT)[2..].iter().map(|entry| entry.kind).collect();
    assert_eq!(kinds, [FileType::Directory, FileType::RegularFile]);
    assert_eq!(f.trees_read(), [""]);
    let deep = f.ino(sub, "deep");
    assert_eq!(f.trees_read(), ["", "sub"]);
    let x = f.ino(deep, "x");
    assert_eq!(f.trees_read(), ["", "sub", "sub/deep"]);
    let origin = f.states.file(x).unwrap().tree_file().unwrap().origin_path;
    assert_eq!(origin, "sub/deep/x");
}

#[test]
fn the_dot_entries_lead_to_the_directory_and_its_parent() {
    let f = tree_fixture(|fake| {
        let deep = tree(fake, "deep", vec![]);
        vec![tree(fake, "sub", vec![deep])]
    });
    let sub = f.ino(ROOT, "sub");
    let deep = f.ino(sub, "deep");
    for (ino, parent) in [(ROOT, ROOT), (sub, ROOT), (deep, sub)] {
        let dots: Vec<_> = f.list(ino).into_iter().take(2).collect();
        let dots: Vec<_> = dots
            .iter()
            .map(|e| (e.ino, e.name.to_str().unwrap()))
            .collect();
        assert_eq!(dots, [(ino, "."), (parent, "..")]);
    }
    let name = f.with_directory(sub, |sub, context| sub.find_name_by_inode(context, deep));
    assert_eq!(name.unwrap().unwrap(), "deep");
}

#[test]
fn an_empty_directory_is_read_once() {
    let f = tree_fixture(|_| vec![]);
    ready(wait_then(&f, f.open_directory(ROOT))).unwrap();
    assert_eq!(f.list(ROOT).len(), 2);
    assert!(f.find(ROOT, "a").unwrap().is_none());
    assert!(
        f.with_directory(ROOT, |root, context| root.is_empty(context))
            .unwrap()
    );
    assert_eq!(f.trees_read().len(), 1);
}

/// Runs `opened`, after which the directory opens at once.
fn wait_then(f: &Fixture, opened: Reply<OpendirResult>) -> Reply<OpendirResult> {
    pending(opened).run().unwrap();
    f.open_directory(ROOT)
}

#[test]
fn a_listing_goes_on_from_any_offset() {
    let f = tree_fixture(files);
    let all = f.list(ROOT);
    assert_eq!(f.names(ROOT), ["a", "b", "c", "d"]);
    for limit in 1..=all.len() {
        let (mut offset, mut pieces) = (0, Vec::new());
        loop {
            let piece = f.entries_from(ROOT, offset, limit).unwrap();
            assert!(piece.len() <= limit);
            let Some(last) = piece.last() else { break };
            offset = last.offset;
            pieces.extend(piece);
            // Inodes made in between move nothing.
            f.ino(ROOT, "c");
        }
        assert_eq!(pieces, all, "{limit} at a time");
    }
    assert!(f.entries_from(ROOT, u64::MAX, 10).unwrap().is_empty());
}

/// A page that fails takes back the pages before it. Every kind of failure
/// stands for a second and is then tried again, a missing object too.
#[test]
fn a_failed_page_shows_nothing_and_is_tried_again() {
    for error in [
        VfsError::unavailable("away"),
        VfsError::data_loss("no such tree"),
    ] {
        let kind = error.kind();
        let f = tree_fixture(files);
        let first = files(&f.daemon.fake);
        f.daemon
            .answer_trees(Some(Box::new(move |token| match token {
                "" => page(first[..2].to_vec(), "2"),
                _ => Err(error.clone()),
            })));
        let failed = pending(f.look(ROOT, "a")).run().map(drop);
        let calls = f.trees_read().len();
        assert_eq!(calls, 2);
        for result in [
            failed,
            ready(f.look(ROOT, "a")).map(drop),
            ready(f.look(ROOT, "absent")).map(drop),
            ready(f.open_directory(ROOT)).map(drop),
            f.entries_from(ROOT, 0, 10).map(drop),
        ] {
            let error = result.unwrap_err();
            assert_eq!((error.kind(), error.errno()), (kind, libc::EIO));
        }
        // A stat needs no tree.
        ready(f.workspace.getattr(&f.op, ROOT)).unwrap();
        assert_eq!(f.trees_read().len(), calls);
        assert_eq!(f.states.taken(), 1);

        f.daemon.answer_trees(None);
        std::thread::sleep(PAST_FAILURE_HOLD);
        assert_eq!(f.names(ROOT), ["a", "b", "c", "d"]);
        assert_eq!(f.states.taken(), 5);
    }
}

/// Numbers that were taken before the error go back.
#[test]
fn a_tree_that_lists_a_name_twice_is_refused_whole() {
    let f = tree_fixture(files);
    let (a, b) = (file(&f.daemon.fake, "a"), file(&f.daemon.fake, "b"));
    let twice = vec![a.clone(), b, a];
    f.daemon
        .answer_trees(Some(Box::new(move |_| page(twice.clone(), ""))));
    assert_eq!(f.find(ROOT, "a").unwrap_err().errno(), libc::EIO);
    assert_eq!(f.states.taken(), 1);
}

#[test]
fn a_listing_that_is_cut_off_is_never_taken_for_a_whole_one() {
    let f = tree_fixture(files);
    let first = files(&f.daemon.fake)[..1].to_vec();
    f.daemon
        .answer_trees(Some(Box::new(move |_| page(first.clone(), "again"))));
    // Not `Ok(None)`: the name may be on a page that did not come.
    assert_eq!(f.find(ROOT, "d").unwrap_err().errno(), libc::EIO);
    assert_eq!(f.states.taken(), 1);
    f.daemon.answer_trees(None);
    std::thread::sleep(PAST_FAILURE_HOLD);
    assert!(f.find(ROOT, "d").unwrap().is_some());
}

#[test]
fn a_cancelled_read_does_not_stand() {
    let f = tree_fixture(files);
    let stopped = VfsError::cancelled("stopped").with_errno(libc::EIO);
    f.daemon.fake.inject_error(Rpc::ReadTree, stopped);
    let look = pending(f.look(ROOT, "a"));
    // A name waits for the whole tree, as a listing does.
    assert_eq!(look.kind(), PendingKind::Listing);
    look.run().map(drop).unwrap_err();
    f.daemon.fake.clear_error(Rpc::ReadTree);
    assert!(pending(f.look(ROOT, "a")).run().is_ok());
}

/// The first lookups of a program with many threads.
#[test]
fn many_first_lookups_read_the_tree_once() {
    for fails in [false, true] {
        let f = Arc::new(tree_fixture(files));
        if fails {
            let away = VfsError::unavailable("away");
            f.daemon.fake.inject_error(Rpc::ReadTree, away);
        }
        let late = pending(f.look(ROOT, "a"));
        let hold = f.daemon.hold(|rpc, _| rpc == Rpc::ReadTree);
        let looks: Vec<_> = (0..16).map(|_| start(pending(f.look(ROOT, "a")))).collect();
        hold.wait_for(1);
        std::thread::sleep(Duration::from_millis(100));
        drop(hold);
        for look in &looks {
            let error = soon(look).map(drop).err();
            assert_eq!(
                error.map(|e| e.kind()),
                fails.then_some(VfsErrorKind::Unavailable)
            );
        }
        // Nor does an answer that runs late read it again.
        assert_eq!(late.run().is_err(), fails);
        assert_eq!(f.trees_read().len(), 1);
        // The root and its entries, each once.
        assert_eq!(f.states.taken(), if fails { 1 } else { 5 });
    }
}

/// jj-daemon cancels the read, or it panics. The next request reads the tree.
#[test]
fn a_read_that_ends_without_an_answer_fails_nobody_else() {
    for panics in [false, true] {
        let f = Arc::new(tree_fixture(files));
        if !panics {
            let stopped = VfsError::cancelled("stopped");
            f.daemon.fake.inject_error(Rpc::ReadTree, stopped);
        }
        let (weak, first) = (Arc::downgrade(&f), AtomicBool::new(true));
        f.daemon.meanwhile(move || {
            if first.swap(false, Ordering::SeqCst) {
                assert!(!panics, "on purpose");
                let f = weak.upgrade().unwrap();
                f.daemon.fake.clear_error(Rpc::ReadTree);
            }
        });
        let hold = f.daemon.hold(|rpc, _| rpc == Rpc::ReadTree);
        let looks: Vec<_> = (0..4).map(|_| start(pending(f.look(ROOT, "a")))).collect();
        hold.wait_for(1);
        drop(hold);
        // A lookup that panicked gives no answer at all.
        let ended = looks.iter().map(|look| look.recv_timeout(SOON));
        let served = ended.filter(|end| matches!(end, Ok(Ok(_)))).count();
        assert_eq!(served, 3);
        assert_eq!(f.trees_read().len(), 2);
        assert_eq!(f.states.taken(), 5);
    }
}

/// A tree that was replaced holds up no request for the new one.
#[test]
fn a_tree_that_was_replaced_holds_up_no_lookup() {
    let f = tree_fixture(files);
    let hold = f.daemon.hold(|rpc, _| rpc == Rpc::ReadTree);
    let old = start(pending(f.look(ROOT, "a")));
    hold.wait_for(1);
    // Later calls are not held.
    let _none = f.daemon.hold(|_, _| false);
    f.state(ROOT).replace(TreeDirectory {
        tree_id: f.daemon.fake.insert_tree(vec![file(&f.daemon.fake, "new")]),
        origin_path: String::new(),
    });
    // The old request may have read the new tree already.
    let new = answer_soon(f.look(ROOT, "new")).unwrap();
    assert!(matches!(new, LookupResult::Found(_)));
    drop(hold);
    let old = soon(&old).unwrap();
    assert!(matches!(old, LookupResult::NotFound { .. }));
}

/// Lookups that waited for the old tree do not read the new one beside the
/// request that does.
#[test]
fn a_replaced_tree_is_read_once_too() {
    let f = tree_fixture(files);
    let old = f.daemon.hold(|rpc, _| rpc == Rpc::ReadTree);
    let mut looks: Vec<_> = (0..3)
        .map(|_| start(pending(f.look(ROOT, "new"))))
        .collect();
    old.wait_for(1);
    std::thread::sleep(Duration::from_millis(100));
    // Before the replacement, which may wake one of them.
    let new = f.daemon.hold(|rpc, _| rpc == Rpc::ReadTree);
    f.state(ROOT).replace(TreeDirectory {
        tree_id: f.daemon.fake.insert_tree(vec![file(&f.daemon.fake, "new")]),
        origin_path: String::new(),
    });
    looks.push(start(pending(f.look(ROOT, "new"))));
    new.wait_for(1);
    drop(old);
    assert!(new.none_for(Duration::from_millis(200)));
    drop(new);
    for look in &looks {
        assert!(matches!(soon(look).unwrap(), LookupResult::Found(_)));
    }
    assert_eq!(f.trees_read().len(), 2);
}

#[test]
fn concurrent_lookups_get_one_inode() {
    let f = Arc::new(tree_fixture(files));
    let threads: Vec<_> = (0..16)
        .map(|_| {
            let f = f.clone();
            std::thread::spawn(move || ["a", "b", "c", "d"].map(|name| f.ino(ROOT, name)))
        })
        .collect();
    let found: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let listed: Vec<_> = f.list(ROOT)[2..].iter().map(|entry| entry.ino).collect();
    for inos in found {
        assert_eq!(inos.to_vec(), listed);
    }
    assert_eq!(f.states.taken(), 5);
}

/// An inode that left the store is made again, of every kind and as often as it
/// leaves.
#[test]
fn an_evicted_child_is_found_again() {
    let f = tree_fixture(|fake| {
        let link = TreeEntryKind::Symlink {
            symlink_id: fake.insert_symlink("a"),
            target: Some("a".to_owned()),
        };
        let link = TreeEntry {
            name: "link".to_owned(),
            kind: link,
        };
        vec![file(fake, "a"), tree(fake, "dir", vec![]), link]
    });
    for name in ["a", "dir", "link"] {
        let first = f.ino(ROOT, name);
        let taken = f.states.taken();
        let mut old = first;
        for _ in 0..2 {
            drop(f.store.remove_inode(old).unwrap());
            let new = f.ino(ROOT, name);
            assert_ne!(new, old, "{name}");
            assert_eq!(f.ino(ROOT, name), new);
            assert!(f.states.node(new).is_some());
            assert!(f.list(ROOT).iter().any(|entry| entry.ino == new));
            assert_eq!(f.states.taken(), taken);
            old = new;
        }
    }
    assert_eq!(f.trees_read().len(), 1);
}

/// Neither the entries of a replaced tree nor its failure show.
#[test]
fn a_tree_replaced_during_the_read_is_dropped() {
    for fails in [false, true] {
        let f = tree_fixture(files);
        let new = TreeDirectory {
            tree_id: f.daemon.fake.insert_tree(vec![file(&f.daemon.fake, "new")]),
            origin_path: String::new(),
        };
        if fails {
            let away = VfsError::unavailable("away");
            f.daemon
                .answer_trees(Some(Box::new(move |_| Err(away.clone()))));
        }
        let before = f.time(ROOT);
        let (state, daemon) = (f.state(ROOT), Arc::downgrade(&f.daemon));
        let first = AtomicBool::new(true);
        f.daemon.meanwhile(move || {
            if first.swap(false, Ordering::SeqCst) {
                daemon.upgrade().unwrap().answer_trees(None);
                state.replace(new.clone());
            }
        });
        let old = pending(f.look(ROOT, "a")).run().unwrap();
        assert!(matches!(old, LookupResult::NotFound { .. }));
        assert_eq!(f.names(ROOT), ["new"]);
        assert_eq!(f.states.taken(), 2);
        assert!(f.time(ROOT) > before);
    }
}

/// The one handle there is needs no `opendir`. Any other, and any inode that is
/// no directory, is refused.
#[test]
fn a_directory_takes_its_own_handle_only() {
    let marker = MarkerConfig {
        daemon_socket: "/run/jj/daemon.sock".into(),
        workspace: WorkspaceRef::new("repo", "ws"),
    };
    let f = tree_fixture_with(Arc::new(RealClock), None, Some(&marker), files);
    let (ws, op) = (&f.workspace, &f.op);
    // The first request of all.
    let listed = pending(ws.readdir(op, ROOT, DIRECTORY_HANDLE, 0, 100)).run();
    assert_eq!(listed.unwrap().len(), 7);
    let errno = |result: VfsResult<()>| result.err().map(|error| error.errno());
    let (jj, a) = (f.ino(ROOT, MARKER_NAME), f.ino(ROOT, "a"));
    let file = ws.open(op, a, OpenFlags::new(libc::O_RDONLY)).unwrap().fh;
    for (ino, fh, expected) in [
        (ROOT, DIRECTORY_HANDLE, None),
        (jj, DIRECTORY_HANDLE, None),
        (ROOT, FileHandle::new(1), Some(libc::EBADF)),
        (jj, FileHandle::new(1), Some(libc::EBADF)),
        (a, DIRECTORY_HANDLE, Some(libc::ENOTDIR)),
        (a, file, Some(libc::EBADF)),
    ] {
        let read = ready(ws.readdir(op, ino, fh, 0, 100)).map(drop);
        assert_eq!(errno(read), expected, "readdir {ino} {fh:?}");
        let released = ws.releasedir(op, ino, fh);
        assert_eq!(errno(released), expected, "releasedir {ino} {fh:?}");
    }
    assert_eq!(
        wait(f.open_directory(ROOT)).unwrap().directory_handle,
        DIRECTORY_HANDLE
    );
}

/// Whoever looks first, the nodes belong to the owner of the workspace.
#[test]
fn a_node_belongs_to_the_owner_of_the_root() {
    let f = tree_fixture(|fake| vec![tree(fake, "sub", vec![file(fake, "x")])]);
    let other = OpContext::new(UserContext::new(0, 0));
    let mut parent = ROOT;
    for name in ["sub", "x"] {
        let found = wait(f.workspace.lookup(&other, parent, name.as_ref()));
        let Ok(LookupResult::Found(entry)) = found else {
            panic!("{name} is there");
        };
        assert_eq!((entry.attr.uid, entry.attr.gid), (1000, 1000));
        parent = entry.attr.ino;
    }
}

/// The same object under two names is two files, each read by its own path.
#[test]
fn two_names_of_one_object_are_two_inodes() {
    let f = tree_fixture(|fake| {
        let a = file(fake, "a");
        let kind = a.kind.clone();
        vec![
            a,
            TreeEntry {
                name: "b".to_owned(),
                kind,
            },
        ]
    });
    let (a, b) = (f.ino(ROOT, "a"), f.ino(ROOT, "b"));
    assert_ne!(a, b);
    for (ino, path) in [(a, "a"), (b, "b")] {
        let tree = f.states.file(ino).unwrap().tree_file().unwrap();
        assert_eq!(tree.origin_path, path);
    }
}

#[test]
fn a_directory_refuses_changes() {
    let f = tree_fixture(files);
    let a = f.ino(ROOT, "a");
    f.with_directory(ROOT, |root, context| {
        let (a_name, new): (&OsStr, &OsStr) = ("a".as_ref(), "new".as_ref());
        for refused in [
            root.add_child(context, new.into(), a, FileType::RegularFile),
            root.remove_child(context, a_name).map(drop),
            root.mknod(context, new, FileType::RegularFile.to_mode(0o644))
                .map(drop),
            root.mkdir(context, new, 0o755).map(drop),
            root.symlink(context, new, a_name).map(drop),
            root.setattr(context, None, None, None, None, Some(0))
                .map(drop),
        ] {
            assert_eq!(refused.unwrap_err().errno(), libc::EROFS);
        }
        assert_eq!(root.get_children_count(context).unwrap(), 4);
    });
    assert_eq!(f.names(ROOT), ["a", "b", "c", "d"]);
}

#[test]
fn a_directory_shows_the_same_time_after_a_restart() {
    /// Moves on by a second with each look.
    struct Ticking(AtomicU64);
    impl Clock for Ticking {
        fn now(&self) -> SystemTime {
            let seconds = self.0.fetch_add(1, Ordering::SeqCst);
            SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let run = |start| {
        let times = Arc::new(CleanTimes::open(dir.path()));
        let clock = Arc::new(Ticking(AtomicU64::new(start)));
        let f = tree_fixture_with(clock, Some(times), None, |fake| {
            vec![tree(fake, "sub", files(fake))]
        });
        let root = ready(f.workspace.getattr(&f.op, ROOT)).unwrap().attr;
        let sub = f.find(ROOT, "sub").unwrap().unwrap();
        (root.mtime, sub.mtime)
    };
    let before = run(100);
    assert_ne!(before.0, before.1);
    assert_eq!(run(500), before);
}

/// Path lookup goes on while more large files are stuck than may fetch.
#[test]
fn a_stuck_large_file_delays_no_listing() {
    let content = vec![1; crate::content::HANDOFF_MIN_BYTES as usize + 1];
    let f = tree_fixture(|fake| {
        let large = |n: usize| TreeEntry {
            name: format!("large{n}"),
            kind: TreeEntryKind::File {
                file_id: fake.insert_file(&content),
                executable: false,
                size: Some(content.len() as u64),
            },
        };
        let sub = tree(fake, "sub", vec![file(fake, "x")]);
        (0..100).map(large).chain([sub]).collect()
    });
    f.slots.set_max(0);
    let hold = f.daemon.hold(|_, path| path.starts_with("large"));
    let reads: Vec<_> = (0..100)
        .map(|n| {
            let ino = f.ino(ROOT, &format!("large{n}"));
            let flags = OpenFlags::new(libc::O_RDONLY);
            let fh = f.workspace.open(&f.op, ino, flags).unwrap().fh;
            start(pending(f.workspace.read(&f.op, ino, fh, 0, 10)))
        })
        .collect();
    hold.wait_for(LARGE_READS);

    let sub = f.ino(ROOT, "sub");
    let found = soon(&start(pending(f.look(sub, "x")))).unwrap();
    assert!(matches!(found, LookupResult::Found(_)));

    drop(hold);
    for read in reads {
        assert_eq!(soon(&read).unwrap(), [1; 10]);
    }
}

/// Not even one that somebody else made.
#[test]
fn a_root_is_never_replaced() {
    let f = fixture();
    let before = f.store.get_inode(ROOT).unwrap();
    let tree = TreeDirectory {
        tree_id: f.daemon.fake.insert_tree(vec![]),
        origin_path: String::new(),
    };
    let error = f.states.publish_root(tree, None, &f.op.user).unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    assert!(Arc::ptr_eq(&before, &f.store.get_inode(ROOT).unwrap()));
    assert_eq!(f.states.taken(), 0);
}

#[test]
fn a_cancel_ends_a_listing_and_leaves_the_directory_cold() {
    let f = tree_fixture(files);
    let hold = f.daemon.hold(|_, _| true);
    let opendir = pending(f.open_directory(ROOT));
    assert_eq!(opendir.kind(), PendingKind::Listing);
    let opendir = start(opendir);
    hold.wait_for(1);
    cancel_ends(&f, &opendir);
    // Nor does a failure stand.
    assert!(f.state(ROOT).needs_listing().unwrap());
    assert_eq!(f.states.taken(), 1);
}

/// A name that was missing for a while is a new file for `make`.
#[test]
fn a_name_that_comes_back_does_not_show_its_old_time() {
    struct Fixed(u64);
    impl Clock for Fixed {
        fn now(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH + Duration::from_secs(self.0)
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let run = |now, names: &[&str]| {
        let times = Arc::new(CleanTimes::open(dir.path()));
        let f = tree_fixture_with(Arc::new(Fixed(now)), Some(times), None, |fake| {
            let below = names.iter().map(|name| file(fake, name)).collect();
            vec![tree(fake, "d", below)]
        });
        let d = f.ino(ROOT, "d");
        let shown = names.iter().map(|name| {
            let mtime = f.find(d, name).unwrap().unwrap().mtime;
            mtime.duration_since(SystemTime::UNIX_EPOCH).unwrap()
        });
        shown.map(|time| time.as_secs()).collect::<Vec<_>>()
    };
    assert_eq!(run(100, &["a", "b"]), [100, 100]);
    assert_eq!(run(200, &["a"]), [100]);
    assert_eq!(run(300, &["a", "b"]), [100, 300]);
}

/// Its lock is not poisoned, so a snapshot has to ask.
#[test]
fn a_directory_whose_change_panicked_says_so() {
    let state = tempfile::tempdir().unwrap();
    let (signal, _announced) = DirtySignal::new();
    let overlay = Overlay::new(state.path(), TreeId::new(vec![1]), signal).unwrap();
    let overlay = Arc::new(overlay);
    let f = changed_fixture(&overlay, files);
    let directory = f.state(ROOT);
    let create = |name: &str| {
        let flags = OpenFlags::new(libc::O_RDWR | libc::O_CREAT);
        let made = f.workspace.create(&f.op, ROOT, name.as_ref(), 0o644, flags);
        wait(made).map(drop)
    };
    create("good").unwrap();
    directory.check_whole().unwrap();
    overlay.set_test_hook(Some(Arc::new(|point| {
        assert!(point != "create:listed", "on purpose");
    })));
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt().with_writer(log.reopen().unwrap());
    crate::telemetry::with_test_subscriber(subscriber.finish(), || {
        assert_eq!(create("bad").unwrap_err().errno(), libc::EIO);
    });
    let log = std::fs::read_to_string(log.path()).unwrap();
    assert!(log.contains("a change of a name in it panicked"), "{log}");
    assert!(log.contains("every further one is refused"), "{log}");
    overlay.set_test_hook(None);
    assert!(f.states.changes_ended());
    assert_eq!(directory.check_whole().unwrap_err().errno(), libc::EIO);
    assert_eq!(f.names(ROOT), ["a", "b", "c", "d", "good", "bad"]);
}

/// Each says something that another read of the tree would not.
#[test]
fn a_directory_with_more_than_its_tree_is_not_made_again() {
    let tree = TreeDirectory {
        tree_id: TreeId::new(vec![1]),
        origin_path: "dir".to_owned(),
    };
    let made_again = |change: &dyn Fn(&mut Inner)| {
        let state = DirectoryState::new(tree.clone(), None);
        change(&mut state.lock().unwrap());
        state.made_again_from().unwrap()
    };
    assert_eq!(made_again(&|_| {}), Some(tree.clone()));
    let changes: [&dyn Fn(&mut Inner); 6] = [
        &|inner| inner.listing = Listing::Broken,
        &|inner| inner.half_changed = true,
        &|inner| inner.unlinked = true,
        &|inner| inner.mode = 0o700,
        &|inner| inner.times = Some(Times::all(SystemTime::UNIX_EPOCH)),
        &|inner| inner.tree = None,
    ];
    for change in changes {
        assert_eq!(made_again(change), None);
    }
}

/// While a tree is read, another lookup in the directory waits outside the
/// core. A stat of the directory, its name in the parent and the marker answer
/// at once.
#[test]
fn a_stuck_listing_holds_no_inode_lock() {
    let marker = MarkerConfig {
        daemon_socket: "/run/jj/daemon.sock".into(),
        workspace: WorkspaceRef::new("repo", "ws"),
    };
    let f = tree_fixture_with(Arc::new(RealClock), None, Some(&marker), |fake| {
        vec![tree(fake, "sub", files(fake))]
    });
    let f = Arc::new(f);
    let sub = f.ino(ROOT, "sub");
    let hold = (f.daemon).hold(|rpc, path| rpc == Rpc::ReadTree && path == "sub");
    let first = start(pending(f.look(sub, "a")));
    hold.wait_for(1);
    let (sent, answered) = std::sync::mpsc::channel();
    let asking = Arc::clone(&f);
    // On a thread of its own: with a lock held it would never end.
    std::thread::spawn(move || {
        let f = asking;
        let more = pending(f.look(sub, "b"));
        let attr = ready(f.workspace.getattr(&f.op, sub)).map(|a| a.attr.ino);
        let name = f.find(ROOT, "sub").map(|a| a.map(|a| a.ino));
        let marker = f.find(ROOT, MARKER_NAME).map(|a| a.is_some());
        sent.send((more, attr, name, marker)).unwrap();
    });
    let (more, attr, name, marker) = answered
        .recv_timeout(Duration::from_secs(20))
        .expect("a request waited for the stuck tree under an inode lock");
    assert_eq!(attr.unwrap(), sub);
    assert_eq!(name.unwrap(), Some(sub));
    assert!(marker.unwrap());
    let more = start(more);
    drop(hold);
    assert!(matches!(soon(&first).unwrap(), LookupResult::Found(_)));
    assert!(matches!(soon(&more).unwrap(), LookupResult::Found(_)));
    assert_eq!(f.trees_read(), ["", "sub"]);
}

/// A listing can have very many names.
#[test]
fn a_listing_has_each_name_once_in_memory() {
    let mut children = Children::default();
    for (n, name) in ["one", "two"].into_iter().enumerate() {
        children.add(
            name.to_owned(),
            InodeId::new(n as u64 + 2),
            FileType::RegularFile,
        );
    }
    for (name, offset) in &children.offsets {
        let child = &children.entries[offset];
        assert_eq!(name[..], child.name[..]);
        assert_eq!(name.as_ptr(), child.name.as_ptr(), "{name} is copied");
    }
}
