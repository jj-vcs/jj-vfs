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

use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs::core_vfs::clock::Clock;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::types::FileType;

use super::super::restore::tests::with_a_file_left;
use super::super::test_support::*;
use super::super::*;
use super::*;
use crate::cas::FileId;
use crate::cas::SymlinkId;
use crate::cas::TreeEntry;
use crate::cas::TreeEntryKind;
use crate::clean_times::CleanTimes;
use crate::fake_cas::Rpc;

fn size(result: VfsResult<AttrResult>) -> u64 {
    result.unwrap().attr.size
}

fn found(result: VfsResult<LookupResult>) -> (InodeId, u64) {
    match result.unwrap() {
        LookupResult::Found(entry) => (entry.attr.ino, entry.attr.size),
        LookupResult::NotFound { .. } => panic!("the name is not there"),
    }
}

fn symlink(f: &Fixture, name: &str, target: &str, inline: bool) -> TreeSymlink {
    TreeSymlink {
        symlink_id: f.daemon.fake.insert_symlink(target),
        origin_path: name.to_owned(),
        target: inline.then(|| target.to_owned()),
    }
}

#[test]
fn what_the_tree_entry_says_is_answered_at_once() {
    let f = fixture();
    let file = f.add_file(f.tree_file("f", b"hello", true));
    let link = f.add_symlink(symlink(&f, "l", "f", true));
    let (ws, op) = (&f.workspace, &f.op);
    assert_eq!(
        found(ready(ws.lookup(op, InodeId::ROOT, "f".as_ref()))),
        (file, 5)
    );
    assert_eq!(
        found(ready(ws.lookup(op, InodeId::ROOT, "l".as_ref()))),
        (link, 1)
    );
    assert_eq!(size(ready(ws.getattr(op, file))), 5);
    assert_eq!(ready(ws.readlink(op, link)).unwrap(), "f");
    let attr = ready(ws.getattr(op, link)).unwrap().attr;
    assert_eq!(
        (attr.size, attr.perm, attr.kind),
        (1, 0o777, FileType::Symlink)
    );
    let inode = f.store.get_inode(link).unwrap();
    assert_eq!(inode.lock().unwrap().file_type, FileType::Symlink);
    let absent = ready(ws.lookup(op, InodeId::ROOT, "absent".as_ref()));
    assert!(matches!(absent, Ok(LookupResult::NotFound { .. })));
    assert!(f.daemon.fake.call_log().is_empty());
}

#[test]
fn an_unknown_size_is_asked_for_once_and_by_the_pending_part_alone() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"hello", false));
    let (ws, op) = (&f.workspace, &f.op);
    // Given up twice, by each operation that needs the size.
    drop(pending(ws.getattr(op, ino)));
    drop(pending(ws.lookup(op, InodeId::ROOT, "f".as_ref())));
    assert!(f.daemon.fake.call_log().is_empty());

    let lookup = pending(ws.lookup(op, InodeId::ROOT, "f".as_ref()));
    let getattr = pending(ws.getattr(op, ino));
    assert_eq!(found(lookup.run()), (ino, 5));
    // What another one fetched meanwhile is not fetched again.
    assert_eq!(size(getattr.run()), 5);
    assert_eq!(size(ready(ws.getattr(op, ino))), 5);
    assert_eq!(f.daemon.fake.calls().stat_file, 1);
    let call = &f.daemon.fake.call_log()[0];
    assert_eq!(call.repo_path.as_deref(), Some("f"));
}

#[test]
fn an_unknown_target_is_fetched_for_readlink_too() {
    let f = fixture();
    let one = f.add_symlink(symlink(&f, "one", "../target", false));
    let two = f.add_symlink(symlink(&f, "two", "elsewhere", false));
    let (ws, op) = (&f.workspace, &f.op);
    drop(pending(ws.readlink(op, one)));
    // No `getattr` came first.
    assert_eq!(pending(ws.readlink(op, one)).run().unwrap(), "../target");
    assert_eq!(size(ready(ws.getattr(op, one))), 9);
    assert_eq!(size(pending(ws.getattr(op, two)).run()), 9);
    assert_eq!(ready(ws.readlink(op, two)).unwrap(), "elsewhere");
    assert_eq!(f.daemon.fake.calls().read_symlink, 2);
}

/// A name that the parent lists is never answered with `ENOENT`, and the next
/// call asks again.
#[test]
fn a_failed_fetch_is_eio_with_its_cause_in_the_kind() {
    let f = fixture();
    let file = f.add_file(f.tree_file("f", b"hello", false));
    let link = f.add_symlink(symlink(&f, "l", "f", false));
    let (ws, op) = (&f.workspace, &f.op);
    let check = |kind: VfsErrorKind| {
        let failed = [
            pending(ws.getattr(op, file)).run().map(drop),
            pending(ws.lookup(op, InodeId::ROOT, "f".as_ref()))
                .run()
                .map(drop),
            pending(ws.getattr(op, link)).run().map(drop),
            pending(ws.lookup(op, InodeId::ROOT, "l".as_ref()))
                .run()
                .map(drop),
            pending(ws.readlink(op, link)).run().map(drop),
        ];
        for result in failed {
            let error = result.unwrap_err();
            assert_eq!((error.kind(), error.errno()), (kind, libc::EIO));
        }
    };
    for error in [
        VfsError::unavailable("away"),
        VfsError::deadline_exceeded("late").with_errno(libc::EIO),
    ] {
        f.daemon.fake.inject_error(Rpc::StatFile, error.clone());
        f.daemon.fake.inject_error(Rpc::ReadSymlink, error.clone());
        check(error.kind());
    }
    f.daemon.fake.clear_error(Rpc::StatFile);
    f.daemon.fake.clear_error(Rpc::ReadSymlink);
    assert_eq!(size(pending(ws.getattr(op, file)).run()), 5);
    assert_eq!(pending(ws.readlink(op, link)).run().unwrap(), "f");
}

#[test]
fn an_object_that_the_store_lacks_is_eio() {
    let f = fixture();
    let file = f.add_file(TreeFile {
        file_id: FileId::new(b"gone".to_vec()),
        ..f.tree_file("f", b"", false)
    });
    let link = f.add_symlink(TreeSymlink {
        symlink_id: SymlinkId::new(b"gone".to_vec()),
        ..symlink(&f, "l", "", false)
    });
    let (ws, op) = (&f.workspace, &f.op);
    for result in [
        pending(ws.getattr(op, file)).run().map(drop),
        pending(ws.lookup(op, InodeId::ROOT, "f".as_ref()))
            .run()
            .map(drop),
        pending(ws.readlink(op, link)).run().map(drop),
        pending(ws.lookup(op, InodeId::ROOT, "l".as_ref()))
            .run()
            .map(drop),
    ] {
        let error = result.unwrap_err();
        assert_eq!(
            (error.kind(), error.errno()),
            (VfsErrorKind::DataLoss, libc::EIO)
        );
    }
    // An inode that does not exist is the core's to refuse, at once.
    let nobody = ready(ws.getattr(op, InodeId::new(999))).unwrap_err();
    assert_eq!(nobody.errno(), libc::ENOENT);
}

/// The size that jj-daemon answered with is one of the old content.
#[test]
fn a_size_fetched_for_replaced_content_is_never_shown() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"old", false));
    let state = f.states.file(ino).unwrap();
    let new = f.tree_file("f", b"longer", false);
    let calls = Arc::new(AtomicU64::new(0));
    f.daemon.meanwhile({
        let calls = calls.clone();
        move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                state.replace(new.clone());
            }
        }
    });
    let getattr = pending(f.workspace.getattr(&f.op, ino));
    assert_eq!(size(getattr.run()), 6);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// Nor is a failure to fetch it.
#[test]
fn a_failure_for_replaced_content_is_dropped() {
    let f = fixture();
    let gone = TreeFile {
        file_id: FileId::new(b"gone".to_vec()),
        ..f.tree_file("f", b"", false)
    };
    let ino = f.add_file(gone);
    let state = f.states.file(ino).unwrap();
    let new = f.tree_file("f", b"longer", true);
    f.daemon.meanwhile(move || state.replace(new.clone()));
    let getattr = pending(f.workspace.getattr(&f.op, ino));
    assert_eq!(size(getattr.run()), 6);
}

#[test]
fn content_that_is_always_replaced_ends_the_operation() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"0", false));
    let state = f.states.file(ino).unwrap();
    let next = f.tree_file("f", b"1", false);
    f.daemon.meanwhile(move || state.replace(next.clone()));
    let error = pending(f.workspace.getattr(&f.op, ino)).run().unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    assert_eq!(f.daemon.fake.calls().stat_file, TRIES as u64);

    f.daemon.nothing_meanwhile();
    assert_eq!(size(pending(f.workspace.getattr(&f.op, ino)).run()), 1);
}

/// More than any limit on fetches could let through at a time.
#[test]
fn a_stuck_fetch_delays_no_size_and_no_target() {
    let f = fixture();
    let hold = f.daemon.hold(|_, path| path.starts_with("stuck"));
    let stuck: Vec<_> = (0..100)
        .map(|n| {
            let name = format!("stuck{n}");
            if n % 2 == 0 {
                let ino = f.add_file(f.tree_file(&name, b"hello", false));
                let getattr = start(pending(f.workspace.getattr(&f.op, ino)));
                (Some(getattr), None)
            } else {
                let ino = f.add_symlink(symlink(&f, &name, "hello", false));
                let readlink = start(pending(f.workspace.readlink(&f.op, ino)));
                (None, Some(readlink))
            }
        })
        .collect();
    hold.wait_for(30);

    let file = f.add_file(f.tree_file("file", b"hello", false));
    let link = f.add_symlink(symlink(&f, "link", "file", false));
    let getattr = start(pending(f.workspace.getattr(&f.op, file)));
    let readlink = start(pending(f.workspace.readlink(&f.op, link)));
    assert_eq!(size(soon(&getattr)), 5);
    assert_eq!(soon(&readlink).unwrap(), "file");

    drop(hold);
    for (getattr, readlink) in stuck {
        if let Some(getattr) = getattr {
            assert_eq!(size(soon(&getattr)), 5);
        }
        if let Some(readlink) = readlink {
            assert_eq!(soon(&readlink).unwrap(), "hello");
        }
    }
}

/// Moves on by a second with each look.
struct Ticking(AtomicU64);

impl Clock for Ticking {
    fn now(&self) -> SystemTime {
        let seconds = self.0.fetch_add(1, Ordering::SeqCst);
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }
}

/// One run of jjfsd on the state directory `dir`, whose clock starts at
/// `start` seconds.
fn run_at(dir: &tempfile::TempDir, start: u64) -> Fixture {
    let times = Arc::new(CleanTimes::open(dir.path()));
    fixture_with(Arc::new(Ticking(AtomicU64::new(start))), Some(times))
}

fn mtime(result: VfsResult<AttrResult>) -> u64 {
    let mtime = result.unwrap().attr.mtime;
    let age = mtime.duration_since(SystemTime::UNIX_EPOCH);
    age.unwrap().as_secs()
}

#[test]
fn a_node_shows_the_same_time_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let nodes = |f: &Fixture| {
        let file = f.add_file(f.tree_file("f", b"hello", true));
        (file, f.add_symlink(symlink(f, "l", "f", true)))
    };
    let f = run_at(&dir, 100);
    let (file, link) = nodes(&f);
    assert_eq!(mtime(ready(f.workspace.getattr(&f.op, file))), 100);
    // A lookup shows a time too.
    let found = ready(f.workspace.lookup(&f.op, InodeId::ROOT, "l".as_ref()));
    let Ok(LookupResult::Found(entry)) = found else {
        panic!("the symlink is not there");
    };
    let at = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    assert_eq!((entry.attr.ino, entry.attr.mtime), (link, at(101)));
    drop(f);

    let f = run_at(&dir, 500);
    let (file, link) = nodes(&f);
    assert_eq!(mtime(ready(f.workspace.getattr(&f.op, file))), 100);
    assert_eq!(mtime(ready(f.workspace.getattr(&f.op, link))), 101);
}

/// Other content or another executable bit is a change that a build tool has to
/// see.
#[test]
fn a_time_is_only_kept_for_the_same_content() {
    let dir = tempfile::tempdir().unwrap();
    let times = CleanTimes::open(dir.path());
    let at = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    // As the legacy backends store them.
    let ids = fixture();
    let old = ids.tree_file("f", b"old", true).file_id;
    times.put("same", &old, false, at(1));
    times.put("other content", &old, false, at(2));
    times.put("made executable", &old, false, at(3));
    drop(times);

    let f = run_at(&dir, 100);
    let same = f.add_file(f.tree_file("same", b"old", true));
    let changed = f.add_file(f.tree_file("other content", b"new", true));
    let tool = f.add_file(TreeFile {
        executable: true,
        ..f.tree_file("made executable", b"old", true)
    });
    assert_eq!(mtime(ready(f.workspace.getattr(&f.op, same))), 1);
    assert_eq!(mtime(ready(f.workspace.getattr(&f.op, changed))), 100);
    assert_eq!(mtime(ready(f.workspace.getattr(&f.op, tool))), 101);
}

/// Also when another request has made it and is about to store it.
#[test]
fn a_time_that_was_shown_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let f = run_at(&dir, 100);
    let ino = f.add_file(f.tree_file("f", b"hello", true));
    f.file_getattr(ino);
    let state = f.states.file(ino).unwrap();
    let (tree, time) = state.time_to_record().unwrap().unwrap();
    let shown = ready(f.workspace.getattr(&f.op, ino)).unwrap().attr.mtime;
    assert_eq!(shown, time);
    let stored = CleanTimes::open(dir.path());
    assert_eq!(stored.get("f", &tree.file_id, false), Some(shown));
}

/// So that `make` sees the change, also after a restart.
#[test]
fn replaced_content_shows_a_new_time() {
    let dir = tempfile::tempdir().unwrap();
    let f = run_at(&dir, 100);
    let ino = f.add_file(f.tree_file("f", b"old", true));
    let shown = || mtime(ready(f.workspace.getattr(&f.op, ino)));
    assert_eq!((shown(), shown()), (100, 100));
    let new = f.tree_file("f", b"new", true);
    f.states.file(ino).unwrap().replace(new.clone());
    assert_eq!((shown(), shown()), (101, 101));
    let f = run_at(&dir, 200);
    let ino = f.add_file(new);
    assert_eq!(mtime(ready(f.workspace.getattr(&f.op, ino))), 101);
}

#[test]
fn a_time_is_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let f = run_at(&dir, 100);
    let ino = f.add_file(f.tree_file("f", b"hello", true));
    for _ in 0..3 {
        ready(f.workspace.getattr(&f.op, ino)).unwrap();
    }
    let state = f.states.file(ino).unwrap();
    assert!(state.time_to_record().unwrap().is_none());
    let stored = std::fs::read_to_string(dir.path().join(crate::clean_times::FILE_NAME));
    assert_eq!(stored.unwrap().lines().count(), 1);
}

#[test]
fn a_cancel_ends_the_wait_for_a_size_and_a_target() {
    let f = fixture();
    let hold = f.daemon.hold(|_, _| true);
    let file = f.add_file(f.tree_file("f", b"hello", false));
    let link = f.add_symlink(symlink(&f, "l", "f", false));
    let getattr = start(pending(f.workspace.getattr(&f.op, file)));
    let readlink = start(pending(f.workspace.readlink(&f.op, link)));
    hold.wait_for(2);
    cancel_ends(&f, &getattr);
    // Once more changes nothing.
    cancel_ends(&f, &readlink);
    drop(hold);

    // Whatever comes later fails too, without a call, and is not remembered.
    let calls = f.daemon.fake.call_log().len();
    for _ in 0..2 {
        assert_cancelled(pending(f.workspace.getattr(&f.op, file)).run());
        assert_cancelled(pending(f.workspace.readlink(&f.op, link)).run());
    }
    assert_eq!(f.daemon.fake.call_log().len(), calls);
}

/// Another operation got what this one lacks. It is still too late for it.
#[test]
fn a_pending_answer_that_runs_after_the_cancel_fails_whatever_is_here() {
    let f = fixture();
    let file = f.add_file(f.tree_file("f", b"hello", false));
    let late = pending(f.workspace.getattr(&f.op, file));
    assert_eq!(size(pending(f.workspace.getattr(&f.op, file)).run()), 5);
    f.workspace.cancel_pending();
    assert_cancelled(late.run());
}

/// Another request brings the size or the target while the first one still
/// waits for its own call. A cancel ends that one all the same.
#[test]
fn a_cancel_ends_a_fetch_whose_result_another_request_has_brought() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"hello", false));
    let hold = first_only(&f);
    let waits = start(pending(f.workspace.getattr(&f.op, ino)));
    hold.wait_for(1);
    assert_eq!(size(pending(f.workspace.getattr(&f.op, ino)).run()), 5);
    cancel_ends(&f, &waits);

    let f = fixture();
    let ino = f.add_symlink(symlink(&f, "l", "f", false));
    let hold = first_only(&f);
    let waits = start(pending(f.workspace.readlink(&f.op, ino)));
    hold.wait_for(1);
    assert_eq!(
        pending(f.workspace.readlink(&f.op, ino)).run().unwrap(),
        "f"
    );
    cancel_ends(&f, &waits);
}

/// Holds the first call only.
fn first_only(f: &Fixture) -> Hold {
    first_calls(f, 1)
}

/// Holds the first `count` calls only.
fn first_calls(f: &Fixture, count: usize) -> Hold {
    let calls = AtomicUsize::new(0);
    f.daemon
        .hold(move |_, _| calls.fetch_add(1, Ordering::SeqCst) < count)
}

fn read(f: &Fixture, ino: InodeId) -> Pending<Vec<u8>> {
    let flags = OpenFlags::new(libc::O_RDONLY);
    let fh = f.workspace.open(&f.op, ino, flags).unwrap().fh;
    pending(f.workspace.read(&f.op, ino, fh, 0, 100))
}

/// The end of a session cancels what it asked for. Another transport still
/// waits for its answers.
#[test]
fn a_cancel_of_one_answer_leaves_the_others_running() {
    let f = fixture();
    let [one, two] = ["one", "two"].map(|name| f.add_file(f.tree_file(name, b"hello", true)));
    let hold = f.daemon.hold(|_, _| true);
    let (one, two) = (read(&f, one), read(&f, two));
    let cancel = one.canceller();
    let (one, two) = (start(one), start(two));
    hold.wait_for(2);
    cancel();
    assert_cancelled(soon(&one));
    assert!(two.recv_timeout(Duration::from_millis(100)).is_err());
    drop(hold);
    assert_eq!(soon(&two).unwrap(), b"hello");
}

#[test]
fn an_answer_that_was_cancelled_before_it_runs_asks_for_nothing() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"hello", true));
    let late = read(&f, ino);
    late.canceller()();
    assert_cancelled(late.run());
    assert!(f.daemon.fake.call_log().is_empty());
    assert_eq!(read(&f, ino).run().unwrap(), b"hello");
}

/// Several wait for one fetch, and the one that makes it is cancelled. The next
/// one fetches again, and its answer is no failure.
#[test]
fn a_cancelled_fetch_hands_over_to_the_next_that_waits() {
    fn check<T: Send + PartialEq + std::fmt::Debug + 'static>(
        f: &Fixture,
        ask: impl Fn() -> Pending<T>,
        expected: T,
    ) {
        let hold = first_only(f);
        let first = ask();
        let cancel = first.canceller();
        let first = start(first);
        hold.wait_for(1);
        let next = start(ask());
        assert!(next.recv_timeout(Duration::from_millis(100)).is_err());
        cancel();
        assert_cancelled(soon(&first));
        assert_eq!(soon(&next).unwrap(), expected);
        // The one that was given up, and the one after it.
        assert_eq!(f.daemon.fake.call_log().len(), 2);
    }

    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"hello", true));
    check(&f, || read(&f, ino), b"hello".to_vec());

    let f = tree_fixture(|_| Vec::new());
    let list = || {
        let flags = OpenFlags::new(libc::O_RDONLY);
        let opened = f.workspace.opendir(&f.op, InodeId::ROOT, flags);
        pending(opened)
    };
    let hold = first_only(&f);
    let first = list();
    let cancel = first.canceller();
    let first = start(first);
    hold.wait_for(1);
    let next = start(list());
    cancel();
    assert_cancelled(soon(&first));
    soon(&next).unwrap();
}

/// A checkout replaces what is fetched. Who waits does not wait for the old
/// answer, and gets the new content, not an error.
#[test]
fn a_fetch_ends_when_its_content_is_replaced() {
    for sized in [true, false] {
        let f = fixture();
        let ino = f.add_file(f.tree_file("f", b"old", sized));
        // One of them fetches the content, but each asks for a missing size.
        let calls = if sized { 1 } else { 2 };
        let hold = first_calls(&f, calls);
        let waits = (0..2).map(|_| start(read(&f, ino))).collect::<Vec<_>>();
        hold.wait_for(calls);
        let Some(Node::File(state)) = f.states.node(ino) else {
            panic!("no file");
        };
        state.replace(f.tree_file("f", b"new bytes", sized));
        for read in &waits {
            assert_eq!(soon(read).unwrap(), b"new bytes");
        }
        // Still held: nothing waited for it.
        drop(hold);
    }
}

#[test]
fn a_listing_ends_when_its_tree_is_replaced() {
    let f = tree_fixture(|_| Vec::new());
    let hold = first_only(&f);
    let op = f.op;
    let looked = f.workspace.lookup(&op, InodeId::ROOT, "new".as_ref());
    let looked = start(pending(looked));
    hold.wait_for(1);
    let Some(Node::Directory(root)) = f.states.node(InodeId::ROOT) else {
        panic!("no directory");
    };
    let fake = &f.daemon.fake;
    let entry = TreeEntry {
        name: "new".to_owned(),
        kind: TreeEntryKind::File {
            file_id: fake.insert_file(b"new"),
            executable: false,
            size: Some(3),
        },
    };
    root.replace(TreeDirectory {
        tree_id: fake.insert_tree(vec![entry]),
        origin_path: String::new(),
    });
    assert_eq!(found(soon(&looked)).1, 3);
    drop(hold);
}

/// jjfsd's own work, as at the start and later when it settles at the stop.
#[test]
fn work_of_no_session_goes_on_after_the_end_of_one() {
    let f = tree_fixture(|_| Vec::new());
    let hold = f.daemon.hold(|_, _| true);
    let flags = OpenFlags::new(libc::O_RDONLY);
    let of_session = pending(f.workspace.opendir(&f.op, InodeId::ROOT, flags));
    let cancel = of_session.canceller();
    let (workspace, op) = (f.workspace.clone(), f.op);
    let own = aside(move || workspace.list(&op, ""));
    hold.wait_for(1);
    let of_session = start(of_session);
    cancel();
    assert_cancelled(soon(&of_session));
    assert!(own.recv_timeout(Duration::from_millis(100)).is_err());
    drop(hold);
    own.recv_timeout(SOON).unwrap().unwrap();
}

/// Runs `call` on a thread of its own.
fn aside<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || sender.send(call()));
    receiver
}

/// Waits until `count` requests wait for a shared guard.
fn until_waiting(ws: &Workspace, count: usize) {
    let start = Instant::now();
    while ws.guard.waiting().0 != count {
        assert!(start.elapsed() < SOON, "{:?} wait", ws.guard.waiting());
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn every_request_waits_for_a_change_that_takes_several_steps() {
    let f = fixture();
    let file = f.add_file(f.tree_file("f", b"", true));
    let link = f.add_symlink(symlink(&f, "l", "f", true));
    let (root, op) = (InodeId::ROOT, f.op);
    let flags = OpenFlags::new(libc::O_RDONLY);
    let opened = |ws: &Workspace| ws.open(&op, file, flags).unwrap().fh;
    let (one, other) = (opened(&f.workspace), opened(&f.workspace));
    type Request = Box<dyn FnOnce(&Arc<Workspace>) -> bool + Send>;
    let requests: Vec<(&str, Request)> = vec![
        (
            "lookup",
            Box::new(move |ws| ready(ws.lookup(&op, root, "f".as_ref())).is_ok()),
        ),
        (
            "getattr",
            Box::new(move |ws| ready(ws.getattr(&op, file)).is_ok()),
        ),
        (
            "readlink",
            Box::new(move |ws| ready(ws.readlink(&op, link)).is_ok()),
        ),
        (
            "open",
            Box::new(move |ws| ws.open(&op, file, flags).is_ok()),
        ),
        (
            "read",
            Box::new(move |ws| ready(ws.read(&op, file, one, 0, 1)).is_ok()),
        ),
        (
            "release",
            Box::new(move |ws| ws.release(&op, file, other).is_ok()),
        ),
        (
            "opendir",
            Box::new(move |ws| ready(ws.opendir(&op, root, flags)).is_ok()),
        ),
        (
            "readdir",
            Box::new(move |ws| ready(ws.readdir(&op, root, DIRECTORY_HANDLE, 0, 9)).is_ok()),
        ),
        (
            "releasedir",
            Box::new(move |ws| ws.releasedir(&op, root, DIRECTORY_HANDLE).is_ok()),
        ),
    ];
    for (name, request) in requests {
        let change = f.workspace.guard.exclusive();
        let ws = Arc::clone(&f.workspace);
        let answer = aside(move || request(&ws));
        until_waiting(&f.workspace, 1);
        assert!(answer.try_recv().is_err(), "{name}");
        drop(change);
        assert!(answer.recv_timeout(SOON).unwrap(), "{name}");
    }
}

/// The guard is free while jj-daemon is asked, for whatever it is asked.
#[test]
fn a_change_does_not_wait_for_what_a_request_fetches() {
    let f = tree_fixture(|_| Vec::new());
    let unsized_file = f
        .states
        .stage_file(InodeId::ROOT, f.tree_file("s", b"size", false));
    let unsized_file = unsized_file.unwrap().publish(&f.op.user);
    let file = f
        .states
        .stage_file(InodeId::ROOT, f.tree_file("f", b"bytes", true));
    let file = file.unwrap().publish(&f.op.user);
    let link = symlink(&f, "l", "target", false);
    let link = f.states.stage_symlink(InodeId::ROOT, link).unwrap();
    let link = link.publish(&f.op.user);
    let (ws, op) = (&f.workspace, &f.op);
    let fh = ws
        .open(op, file, OpenFlags::new(libc::O_RDONLY))
        .unwrap()
        .fh;

    let hold = f.daemon.hold(|_, _| true);
    let size = start(pending(ws.getattr(op, unsized_file)));
    let target = start(pending(ws.readlink(op, link)));
    let listing = start(pending(ws.lookup(op, InodeId::ROOT, "x".as_ref())));
    let content = start(pending(ws.read(op, file, fh, 0, 5)));
    hold.wait_for(4);
    let change = {
        let ws = Arc::clone(ws);
        aside(move || drop(ws.guard.exclusive()))
    };
    change.recv_timeout(SOON).expect("the change waits");
    drop(hold);
    assert_eq!(self::size(soon(&size)), 4);
    assert_eq!(soon(&target).unwrap(), "target");
    assert!(matches!(soon(&listing), Ok(LookupResult::NotFound { .. })));
    assert_eq!(soon(&content).unwrap(), b"bytes");
}

/// What comes back takes several steps, in more than one directory.
#[test]
fn what_an_earlier_jjfsd_left_comes_back_while_nobody_looks() {
    let (_dir, overlay) = with_a_file_left();
    let f = changed_fixture(&overlay, |_| Vec::new());
    let found = pending(f.workspace.lookup(&f.op, InodeId::ROOT, "left".as_ref()));
    let look = f.workspace.guard.shared();
    let found = start(found);
    let since = Instant::now();
    while f.workspace.guard.waiting().1 != 1 {
        assert!(since.elapsed() < SOON, "it does not wait");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(overlay.has_restored_pending());
    drop(look);
    assert!(matches!(soon(&found), Ok(LookupResult::Found(_))));
}

/// Only a change can leave something half done.
#[test]
fn a_panic_in_a_read_ends_no_changes() {
    let f = fixture();
    let ws = &f.workspace;
    let panicked = |call: &dyn Fn()| {
        let call = std::panic::AssertUnwindSafe(call);
        assert!(std::panic::catch_unwind(call).is_err());
    };
    panicked(&|| ws.shared(|_core| panic!("on purpose")));
    ws.change(|_core| Ok(())).unwrap();
    panicked(&|| drop(ws.change(|_core| -> VfsResult<()> { panic!("on purpose") })));
    let refused = ws.change(|_core| Ok(())).unwrap_err();
    assert_eq!(refused.errno(), libc::EROFS);
    ws.shared(|_core| ());
}

/// The node goes right after its backend said what it lacks. A name is still
/// in the directory, so it gets another inode. A number has none any more.
#[test]
fn a_node_that_leaves_the_store_meanwhile_is_no_error_of_the_disk() {
    let f = tree_fixture(|fake| {
        let entry = |name: &str| TreeEntry {
            name: name.to_owned(),
            kind: TreeEntryKind::File {
                file_id: fake.insert_file(name.as_bytes()),
                executable: false,
                size: None,
            },
        };
        vec![entry("by name"), entry("by number")]
    });
    let (ws, op) = (&f.workspace, &f.op);
    let leaves_once = || {
        let (store, left) = (f.store.clone(), Mutex::new(Vec::new()));
        let left = Arc::new(left);
        let seen = left.clone();
        ws.seam.set(move |ino| {
            let mut left = left.lock().unwrap();
            if ino != InodeId::ROOT && left.is_empty() {
                store.remove_inode(ino).unwrap();
                left.push(ino);
            }
        });
        seen
    };

    let left = leaves_once();
    let (ino, size) = found(pending(ws.lookup(op, InodeId::ROOT, "by name".as_ref())).run());
    assert_eq!(size, 7);
    assert_eq!(left.lock().unwrap().len(), 1);
    assert_ne!(left.lock().unwrap()[0], ino);

    ws.seam.set(|_| {});
    let lookup = ws.lookup(op, InodeId::ROOT, "by number".as_ref());
    let (ino, _) = found(pending(lookup).run());
    // Another node whose size is not known, so that `getattr` lacks it.
    let state = f.states.file(ino).unwrap();
    let mut tree = state.tree_file().unwrap();
    tree.size = None;
    state.replace(tree);
    drop(state);
    let left = leaves_once();
    let gone = ready(ws.getattr(op, ino)).unwrap_err();
    assert_eq!(gone.errno(), libc::ENOENT);
    assert_eq!(*left.lock().unwrap(), [ino]);
}

#[test]
fn a_directory_that_jjfsd_lists_for_itself_leaves_memory() {
    let f = tree_fixture(|fake| {
        let below = |entries| TreeEntryKind::Tree {
            tree_id: fake.insert_tree(entries),
        };
        let entry = |name: &str, kind| TreeEntry {
            name: name.to_owned(),
            kind,
        };
        vec![entry("dir", below(vec![entry("deep", below(Vec::new()))]))]
    });
    let dir = found(pending(f.workspace.lookup(&f.op, InodeId::ROOT, "dir".as_ref())).run()).0;
    f.workspace.list(&f.op, "dir/deep").unwrap();
    assert!(f.workspace.uses.is_used(dir));
    f.workspace.forgotten(dir, 1);
    assert!(!f.workspace.uses.is_used(dir));
    f.workspace.list(&f.op, "dir/missing").unwrap();
    assert!(!f.workspace.uses.is_used(dir));
}

/// A stat of the file, or of its directory, does not wait for the fetch.
#[test]
fn a_held_fetch_leaves_the_inode_and_its_parent_unlocked() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"hello", false));
    let hold = f.daemon.hold(|_, path| path == "f");
    let unlocked = |ino: InodeId| f.store.get_inode(ino).unwrap().try_lock().is_ok();
    let getattr = start(pending(f.workspace.getattr(&f.op, ino)));
    hold.wait_for(1);
    // Before the lookup, which would wait for the lock.
    assert!(
        unlocked(ino) && unlocked(InodeId::ROOT),
        "a getattr's fetch holds a lock"
    );
    let lookup = f.workspace.lookup(&f.op, InodeId::ROOT, "f".as_ref());
    let lookup = start(pending(lookup));
    hold.wait_for(1);
    assert!(
        unlocked(ino) && unlocked(InodeId::ROOT),
        "a lookup's fetch holds a lock"
    );
    drop(hold);
    assert_eq!(size(soon(&getattr)), 5);
    assert_eq!(found(soon(&lookup)), (ino, 5));
}
