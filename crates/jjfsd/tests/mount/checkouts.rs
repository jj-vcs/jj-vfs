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

//! Checkouts on a writable mount: what they show, that no write is lost
//! when something goes wrong while one runs, and what happens to who uses a
//! file that is replaced.

use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use jjfsd_proto::v1alpha::CheckoutRequest;
use jjfsd_proto::v1alpha::ControlError;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::SnapshotResult;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;

use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::grpc_common::Session;
use crate::naming::until_bytes_files;
use crate::remote::RemoteDaemon;
use crate::snapshots::PATIENCE;
use crate::snapshots::attached;
use crate::snapshots::reported;
use crate::snapshots::reported_lines;
use crate::snapshots::snapshot;
use crate::state_directory::lost;
use crate::state_directory::lost_bytes;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::QUICK_STOP;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::both_as_recorded;
use crate::subject::can_mount;
use crate::subject::end_default;
use crate::subject::end_with;
use crate::subject::freeze;
use crate::subject::quoted;
use crate::subject::stop;
use crate::subject::stop_and_hear_of;
use crate::subject::stop_with;
use crate::subject::within;
use crate::writable::command;
use crate::writable::shown;
use crate::writable::start;
use crate::writing::kill;
use crate::writing::open_to_write;

/// Asks for a checkout and waits for the answer. As with jj-daemon, the tree is
/// the one of the workspace once it is applied.
pub fn checkout(
    server: &Server,
    session: &mut Session,
    root: &[u8],
    keep_after: Option<u64>,
    keep_paths: &[&str],
) -> Result<(), ControlError> {
    ask(session, root, keep_after, keep_paths);
    answer(server, session)?;
    applied(server, root);
    Ok(())
}

fn applied(server: &Server, root: &[u8]) {
    server.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = root.to_vec();
}

pub fn ask(session: &Session, root: &[u8], keep_after: Option<u64>, keep_paths: &[&str]) {
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 7,
            root_tree_id: root.to_vec(),
            keep_entries_after_gen: keep_after,
            keep_paths: keep_paths.iter().map(|path| (*path).to_owned()).collect(),
            ..Default::default()
        })),
        ..Default::default()
    });
}

pub fn answer(server: &Server, session: &mut Session) -> Result<(), ControlError> {
    server.runtime.block_on(async {
        loop {
            match session.next_within(PATIENCE).await.msg {
                Some(FromJjfsd::CheckoutDone(_)) => return Ok(()),
                Some(FromJjfsd::Error(error)) => return Err(error),
                Some(FromJjfsd::Attach(_) | FromJjfsd::WorkspaceDirty(_)) => {}
                other => panic!("no answer to a checkout: {other:?}"),
            }
        }
    })
}

/// `tree` with what a snapshot reported: the commit that jj-daemon makes of it.
pub fn with_changes(server: &Server, tree: &Tree, result: &SnapshotResult) -> Tree {
    let mut tree = tree.clone();
    for (path, (bytes, executable)) in reported(server, result) {
        tree = tree.without(&path);
        if let Some(target) = bytes.strip_prefix("-> ") {
            tree = tree.symlink(&path, target);
            continue;
        }
        tree = match (bytes.as_str(), executable) {
            ("(deleted)", _) => tree,
            (_, true) => tree.executable(&path, bytes),
            (_, false) => tree.file(&path, bytes),
        };
    }
    tree
}

#[track_caller]
pub fn end_which(which: Which, jjfsd: crate::jjfsd_guard::Jjfsd) {
    match which {
        Which::Legacy => end_default(jjfsd),
        Which::CoreVfs => stop(jjfsd),
    }
}

/// What each step of a session showed.
pub type Steps = Vec<(&'static str, String)>;

/// Runs `session` with both, and compares each step with the recording `name`.
pub fn as_recorded(name: &str, session: fn(Which) -> Steps) -> Steps {
    let (ours, legacy) = std::thread::scope(|scope| {
        let ours = scope.spawn(|| session(Which::CoreVfs));
        let legacy = scope.spawn(|| session(Which::Legacy));
        (ours.join().unwrap(), legacy.join().unwrap())
    });
    let [default, now] = [&legacy, &ours].map(|steps| {
        let steps = steps.iter();
        let steps = steps.map(|(step, seen)| format!("# {step}\n{seen}\n"));
        steps.collect::<String>()
    });
    both_as_recorded(name, &default, &now);
    ours
}

/// Every path below the mount, a line for each.
pub fn lines(server: &Server, place: &Place) -> String {
    let names = shown(place).into_iter();
    // The socket is another one in each run.
    let socket = format!("{:?}", server.daemon.socket);
    let lines = names.map(|(name, mode, links, bytes)| {
        let bytes = quoted(&bytes).replace(&socket, "(socket)");
        format!("{name} {mode:o} {links} {bytes}\n")
    });
    lines.collect()
}

/// All that is on the mount, and what the next snapshot reports.
pub fn seen(server: &Server, session: &mut Session, place: &Place) -> String {
    let result = snapshot(server, session).unwrap();
    lines(server, place) + &reported_lines(&reported(server, &result))
}

/// Changes, snapshots and checkouts. Returns what was seen after each step.
fn a_session_of_work(which: Which) -> Steps {
    let base = workspace_tree()
        .file("kind", "a file")
        .file("tree/x", "x")
        .file("deep/er/f", "deep")
        .file("untracked", "to keep")
        .symlink("link", "a.txt");
    let mut server = Server::new(&base);
    let place = Place::new();
    let jjfsd = place.start_quick(which, &server);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    let mut steps = Vec::new();

    // Some of it was looked at, and one file is open.
    let open = File::options().read(true).write(true).open(at("a.txt"));
    let open = open.unwrap();
    let mut before = String::new();
    (&open).read_to_string(&mut before).unwrap();
    fs::read(at("deep/er/f")).unwrap();
    fs::write(at("src/lib.rs"), "one").unwrap();
    fs::write(at("made"), "made").unwrap();
    fs::remove_file(at("tree/x")).unwrap();
    let root = base.load(&server.daemon.fake);
    let refused = checkout(&server, &mut session, &root, None, &[]).unwrap_err();
    steps.push(("refused", format!("{:?}", refused.code())));

    let first = snapshot(&server, &mut session).unwrap();
    let committed = with_changes(&server, &base, &first);
    fs::write(at("src/lib.rs"), "two").unwrap();
    fs::write(at("later"), "later").unwrap();
    let root = committed.load(&server.daemon.fake);
    checkout(&server, &mut session, &root, Some(first.snapshot_gen), &[]).unwrap();
    steps.push(("after the commit", seen(&server, &mut session, &place)));

    let second = snapshot(&server, &mut session).unwrap();
    let committed = with_changes(&server, &committed, &second);
    let other = committed
        .without("kind")
        .file("kind/now", "a directory")
        .without("tree")
        .without("link")
        .symlink("link", "src/lib.rs")
        .without("a.txt")
        .executable("a.txt", "ALPHA, longer")
        .without("deep")
        .without("untracked")
        .file("new/dir/f", "new");
    let root = other.load(&server.daemon.fake);
    let keep = Some(second.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &["untracked"]).unwrap();
    let mut now = [0; 13];
    let length = open.read_at(&mut now, 0).unwrap();
    steps.push(("open", String::from_utf8_lossy(&now[..length]).into_owned()));
    steps.push(("another commit", seen(&server, &mut session, &place)));

    // The program with the open file goes on with the new content.
    open.write_all_at(b"!", 0).unwrap();
    drop(open);
    steps.push(("written after it", seen(&server, &mut session, &place)));
    let third = snapshot(&server, &mut session).unwrap();
    let last = with_changes(&server, &other, &third);
    let root = last.load(&server.daemon.fake);
    let keep = Some(third.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    end_which(which, jjfsd);
    let jjfsd = place.start_quick(which, &server);
    let mut session = attached(&mut server);
    steps.push(("after a restart", seen(&server, &mut session, &place)));
    let root = base.load(&server.daemon.fake);
    checkout(&server, &mut session, &root, None, &[]).unwrap();
    steps.push(("back", seen(&server, &mut session, &place)));
    end_which(which, jjfsd);
    steps
}

#[test]
fn checkouts_show_the_same_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let ours = as_recorded("checkouts", a_session_of_work);
    assert_eq!(ours[2], ("open", "ALPHA, longer".to_owned()));
    assert!(ours[4].1.contains("!LPHA, longer"), "{}", ours[4].1);
}

/// Renames after a snapshot, which its checkout must keep: of changed, new and
/// unchanged files, over another one, of a symlink and of a directory.
fn a_session_of_renames(which: Which) -> Steps {
    let base = workspace_tree().file("deep/er/f", "deep");
    let mut server = Server::new(&base);
    let place = Place::new();
    let jjfsd = place.start_quick(which, &server);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    let rename = |from: &str, to: &str| fs::rename(at(from), at(to)).unwrap();
    let mut steps = Vec::new();
    fs::write(at("src/lib.rs"), "one").unwrap();
    for name in ["made", "over"] {
        fs::write(at(name), name).unwrap();
    }
    std::os::unix::fs::symlink("a.txt", at("pointer")).unwrap();
    let first = snapshot(&server, &mut session).unwrap();

    rename("src/lib.rs", "moved.rs");
    rename("made", "src/made");
    rename("over", "a.txt");
    rename("pointer", "src/pointer");
    rename("deep", "shallow");
    fs::write(at("shallow/er/f"), "changed").unwrap();
    steps.push(("renamed", seen(&server, &mut session, &place)));
    let committed = with_changes(&server, &base, &first);
    let root = committed.load(&server.daemon.fake);
    checkout(&server, &mut session, &root, Some(first.snapshot_gen), &[]).unwrap();
    steps.push(("after the commit", seen(&server, &mut session, &place)));

    let root = base.load(&server.daemon.fake);
    let refused = checkout(&server, &mut session, &root, None, &[]).unwrap_err();
    steps.push(("refused", format!("{:?}", refused.code())));
    // The renames are committed too, and go.
    let taken = snapshot(&server, &mut session).unwrap();
    let keep = Some(taken.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    steps.push(("back", seen(&server, &mut session, &place)));
    end_which(which, jjfsd);
    steps
}

#[test]
fn checkouts_after_renames_show_the_same_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let ours = as_recorded("checkouts-after-renames", a_session_of_renames);
    assert!(ours[1].1.contains("\"moved.rs\""), "{}", ours[1].1);
}

/// Each writer counts up in a file of its own while `jj` commits all the time.
#[test]
fn writes_during_snapshots_and_checkouts_are_never_lost() {
    if !can_mount() {
        return;
    }
    const WRITERS: usize = 9;
    let names: Vec<_> = (0..WRITERS).map(|n| format!("d{n}/f")).collect();
    let mut tree = names
        .iter()
        .fold(Tree::new(), |tree, name| tree.file(name, "00000000"));
    let mut server = Server::new(&tree);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let written: Arc<Vec<AtomicU64>> = Arc::new((0..WRITERS).map(|_| 0.into()).collect());
    let over = Arc::new(AtomicBool::new(false));
    let count_in = |bytes: &[u8]| -> u64 { std::str::from_utf8(bytes).unwrap().parse().unwrap() };
    let writers: Vec<_> = (0..WRITERS)
        .map(|n| {
            let path = place.mount().join(&names[n]);
            let (written, over) = (written.clone(), over.clone());
            std::thread::spawn(move || {
                // A third keeps the file open all the time, and a third saves
                // as editors do: a new file takes the place of the old one.
                let kept = (n % 3 == 0).then(|| open_to_write(&path).unwrap());
                let saves = (n % 3 == 1).then(|| path.with_extension("new"));
                for count in 1.. {
                    if over.load(Ordering::SeqCst) {
                        break;
                    }
                    let bytes = format!("{count:08}");
                    match (&kept, &saves) {
                        (Some(kept), _) => kept.write_all_at(bytes.as_bytes(), 0).unwrap(),
                        (None, Some(new)) => {
                            fs::write(new, bytes).unwrap();
                            fs::rename(new, &path).unwrap();
                        }
                        (None, None) => {
                            let file = open_to_write(&path).unwrap();
                            file.write_all_at(bytes.as_bytes(), 0).unwrap();
                        }
                    }
                    written[n].store(count, Ordering::SeqCst);
                    // Read back from the mount: nothing older may come.
                    let seen = fs::read(&path).unwrap();
                    assert_eq!(seen, format!("{count:08}").as_bytes(), "writer {n}");
                }
            })
        })
        .collect();
    let mut slowest = Duration::ZERO;
    let rounds = 30;
    let begun = Instant::now();
    // More if a writer is slow, so that each has written during many.
    let slow = || written.iter().any(|n| n.load(Ordering::SeqCst) <= rounds);
    let mut round = 0;
    while round < rounds || (slow() && begun.elapsed() < PATIENCE) {
        round += 1;
        let result = snapshot(&server, &mut session).unwrap();
        tree = with_changes(&server, &tree, &result);
        let root = tree.load(&server.daemon.fake);
        let asked = Instant::now();
        let keep = Some(result.snapshot_gen);
        let done = checkout(&server, &mut session, &root, keep, &[]);
        done.unwrap_or_else(|error| panic!("round {round}: {error:?}"));
        slowest = slowest.max(asked.elapsed());
    }
    over.store(true, Ordering::SeqCst);
    for writer in writers {
        writer.join().unwrap();
    }
    let last: Vec<_> = written.iter().map(|n| n.load(Ordering::SeqCst)).collect();
    eprintln!("MEASURED {last:?} writes during {round} checkouts, the slowest took {slowest:?}");
    assert!(last.iter().all(|count| *count > rounds), "{last:?}");
    let on_the_mount = |place: &Place| -> Vec<u64> {
        let read = |name: &String| count_in(&fs::read(place.mount().join(name)).unwrap());
        names.iter().map(read).collect()
    };
    assert_eq!(on_the_mount(&place), last);
    kill(ours);
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    assert_eq!(on_the_mount(&place), last);
    let result = snapshot(&server, &mut session).unwrap();
    let all = with_changes(&server, &tree, &result);
    let root = all.load(&server.daemon.fake);
    let keep = Some(result.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    assert_eq!(on_the_mount(&place), last);
    assert!(snapshot(&server, &mut session).unwrap().entries.is_empty());
    stop(ours);
}

/// Frozen and killed while jj-daemon holds a tree back, and killed at any other
/// time. What no snapshot has seen is there each time.
#[test]
fn a_jjfsd_that_is_frozen_or_killed_during_a_checkout_loses_nothing() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&workspace_tree());
    let place = Place::new();
    let mut ours = start(&place, &server);
    let mut session = attached(&mut server);
    let path = place.mount().join("a.txt");
    let trees: Vec<_> = (0..20)
        .map(|n| {
            let tree = workspace_tree().file("n", format!("{n}"));
            tree.without("src").file("src/lib.rs", format!("lib {n}"))
        })
        .collect();
    let n_shown = |place: &Place| fs::read_to_string(place.mount().join("src/lib.rs")).unwrap();
    fs::write(&path, "0").unwrap();
    n_shown(&place);

    let root = trees[0].load(&server.daemon.fake);
    let held = server.daemon.fake.tree_reply.arm();
    ask(&session, &root, Some(0), &[]);
    let release = held.recv_timeout(PATIENCE).unwrap();
    // The mount goes on.
    fs::write(&path, "meanwhile").unwrap();
    let process = Pid::from_child(&ours);
    freeze(process);
    drop(release);
    std::thread::sleep(Duration::from_millis(300));
    kill_process(process, Signal::CONT).unwrap();
    answer(&server, &mut session).unwrap();
    applied(&server, &root);
    assert_eq!(n_shown(&place), "lib 0");
    assert_eq!(fs::read_to_string(&path).unwrap(), "meanwhile");

    let mut moved = 0;
    for (n, tree) in trees.iter().enumerate().skip(1) {
        let root = tree.load(&server.daemon.fake);
        fs::write(&path, format!("change {n}")).unwrap();
        let held = (n == 1).then(|| server.daemon.fake.tree_reply.arm());
        ask(&session, &root, Some(0), &[]);
        let release = held.map(|held| held.recv_timeout(PATIENCE).unwrap());
        // From before it began to after it ended.
        std::thread::sleep(Duration::from_micros(700 * n as u64));
        kill(ours);
        drop(release);
        // jj-daemon has either tree: it does not know how the checkout ended.
        if n % 2 == 0 {
            applied(&server, &root);
            moved = n;
        }
        ours = start(&place, &server);
        session = attached(&mut server);
        assert_eq!(n_shown(&place), format!("lib {moved}"), "{n}");
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("change {n}"));
        let result = snapshot(&server, &mut session).unwrap();
        let files = reported(&server, &result);
        assert_eq!(files["a.txt"].0, format!("change {n}"));
        assert_eq!(files.len(), 1, "{files:?}");
    }
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// A checkout that keeps an unread file needs its content.
#[test]
fn a_jj_daemon_that_is_killed_or_frozen_during_a_checkout_costs_nothing() {
    if !can_mount() {
        return;
    }
    let mut daemon = RemoteDaemon::start(Some(Duration::ZERO));
    let place = Place::new();
    let mut command = place.writable_command_to(&daemon.socket(), &place.state());
    command.args(QUICK_STOP);
    let ours = place.start_command(Which::CoreVfs, &mut command);
    let (path, big) = (place.mount().join("a.txt"), place.mount().join("big-0"));
    fs::write(&path, "one").unwrap();

    daemon.ask_to_drop_big_0(Duration::from_millis(20));
    daemon.wait_until_it_sends_big_0();
    daemon.kill();
    fs::write(&path, "two").unwrap();
    daemon.start_again();
    // Nothing has changed, but for what was written.
    assert_eq!(fs::metadata(&big).unwrap().len(), crate::remote::BIG as u64);
    daemon.ask();
    let after = daemon.answer();
    assert_eq!(after, r#"{"a.txt": ("two", false)}"#);

    daemon.ask_to_drop_big_0(Duration::from_millis(20));
    daemon.wait_until_it_sends_big_0();
    daemon.freeze();
    let (write, file) = (Instant::now(), path.clone());
    let (written, _) = within(PATIENCE, move || fs::write(file, "three"));
    written.unwrap();
    let write = write.elapsed();
    std::thread::sleep(Duration::from_secs(3));
    daemon.thaw();
    assert_eq!(daemon.answer(), "checked out");
    eprintln!("MEASURED a write with jj-daemon frozen during a checkout: {write:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "three");
    assert!(fs::read(&big).unwrap() == crate::remote::big(0));
    daemon.ask();
    let after = daemon.answer();
    assert!(after.contains(r#""a.txt": ("three", false)"#), "{after}");
    stop_with(Left::Changes, &place, &mut command, ours);
}

/// Reads and a write of replaced files wait for a jj-daemon that sends nothing.
/// They end, the checkout is answered, and everything else goes on meanwhile.
#[test]
fn requests_that_wait_for_replaced_content_hold_a_checkout_up_only_so_long() {
    if !can_mount() {
        return;
    }
    const READERS: usize = 6;
    let limit = Duration::from_secs(2);
    let (mut old, mut new) = (Tree::new(), Tree::new());
    for n in 0..READERS {
        old = old.file(&format!("f{n}"), format!("old {n}"));
        new = new.file(&format!("f{n}"), format!("new {n}"));
    }
    old = old.file("written", "old text").file("zz", "z old");
    new = new.file("written", "new text").file("zz", "z new");
    let mut server = Server::new(&old);
    let root = new.load(&server.daemon.fake);
    let place = Place::new();
    let mut command = place.quick_command(Which::CoreVfs, &server);
    command.arg("--reads-may-hold-a-checkout=2");
    let ours = place.start_command(Which::CoreVfs, &mut command);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    let zz = File::open(at("zz")).unwrap();
    let mut seen = [0; 5];
    zz.read_exact_at(&mut seen, 0).unwrap();
    let fake = server.daemon.fake.clone();
    *fake.read_stall_after.lock().unwrap() = Some(0);
    let (done, ended) = mpsc::channel();
    for n in 0..READERS {
        let (path, done) = (at(&format!("f{n}")), done.clone());
        std::thread::spawn(move || done.send(fs::read(path).map(drop)));
    }
    let written = at("written");
    std::thread::spawn(move || {
        let file = open_to_write(written)?;
        let result = file.write_all_at(b"LOST", 0);
        done.send(result).ok();
        std::io::Result::Ok(())
    });
    let deadline = Instant::now() + PATIENCE;
    let calls = || {
        let seen = fake.seen();
        seen.iter()
            .filter(|call| call.starts_with("read_file"))
            .count()
    };
    while calls() < READERS + 2 {
        assert!(Instant::now() < deadline, "{:?}", fake.seen());
        std::thread::sleep(Duration::from_millis(10));
    }
    let asked = Instant::now();
    ask(&session, &root, None, &[]);
    // The kernel hears of the others first, so they show the new tree long
    // before the answer.
    let (names, _) = within(PATIENCE, {
        let mount = place.mount();
        move || fs::read_dir(mount).unwrap().count()
    });
    assert!(names >= READERS + 2);
    answer(&server, &mut session).unwrap();
    let took = asked.elapsed();
    applied(&server, &root);
    eprintln!("MEASURED a checkout with {READERS} reads and a write in the way: {took:?}");
    assert!(took >= limit, "{took:?}");
    // Not the 10 s after which a silent jj-daemon ends them.
    assert!(took < limit + Duration::from_secs(6), "{took:?}");
    for _ in 0..=READERS {
        let error = ended.recv_timeout(PATIENCE).unwrap().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }
    let log = place.log();
    for name in ["\"f0\"", "\"f5\"", "\"written\""] {
        let named = |line: &str| line.contains("held up a checkout") && line.contains(name);
        assert!(log.lines().any(named), "{name} in {log}");
    }
    *fake.read_stall_after.lock().unwrap() = None;
    // The errors stand for a second.
    std::thread::sleep(Duration::from_millis(1200));
    zz.read_exact_at(&mut seen, 0).unwrap();
    assert_eq!(&seen, b"z new");
    for n in 0..READERS {
        let text = fs::read_to_string(at(&format!("f{n}"))).unwrap();
        assert_eq!(text, format!("new {n}"));
    }
    assert_eq!(fs::read_to_string(at("written")).unwrap(), "new text");
    assert!(snapshot(&server, &mut session).unwrap().entries.is_empty());
    let file = open_to_write(at("written")).unwrap();
    file.write_all_at(b"KEPT", 0).unwrap();
    let after = snapshot(&server, &mut session).unwrap();
    assert_eq!(reported(&server, &after)["written"].0, "KEPTtext");
    // The end waits for whoever has a file open.
    drop((zz, file));
    stop_with(Left::Changes, &place, &mut command, ours);
}

/// Runs in a mount namespace of its own, where the state directory is on a disk
/// of 1 MiB. `$1` is that directory, `$2` the mount, `$3` where it meets the
/// test, the rest starts jjfsd.
const FULL_DISK: &str = r#"
set -u
state=$1; mount=$2; meet=$3; shift 3
fail() { echo "FAILED: $*"; kill -9 $pid; exit 1; }
meet() {
    touch "$meet/$1"
    for _ in $(seq 900); do [ -e "$meet/$1-done" ] && return; sleep 0.1; done
    fail "the test does not go on after $1"
}
mkdir -p "$state"; mount -t tmpfs -o size=1m tmpfs "$state" || exit 77
"$@" & pid=$!
for _ in $(seq 300); do mountpoint -q "$mount" && break; sleep 0.1; done
mountpoint -q "$mount" || fail "no mount"
printf new > "$mount/a.txt" || fail "a write with room"
dd if=/dev/zero bs=4k count=1000 of="$mount/src/lib.rs" conv=notrunc 2> "$meet/dd" && fail "it is not full"
grep -q "No space left" "$meet/dd" || fail "$(cat "$meet/dd")"
meet full
[ "$(cat "$mount/a.txt")" = new ] || fail "a.txt after the refused checkout"
[ "$(head -c 4 "$mount/kept")" = KEPT ] || fail "the file to keep after the refused checkout"
meet refused
[ "$(cat "$mount/a.txt")" = new ] || fail "a.txt after the checkout"
[ "$(cat "$mount/other")" = other ] || fail "the new file"
kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"
echo DONE
"#;

/// To keep a file it needs a copy, for which there is no room. Without that it
/// works, and gives room.
#[test]
fn a_full_disk_refuses_a_checkout_that_needs_room_and_loses_nothing() {
    if !can_mount() {
        return;
    }
    let mut kept = b"KEPT".to_vec();
    kept.resize(300 << 10, b'.');
    let base = workspace_tree().file("kept", kept);
    let mut server = Server::new(&base);
    let place = Place::new();
    let meet = tempfile::tempdir().unwrap();
    let jjfsd = command(&place, &server);
    let mut namespace = Command::new("unshare");
    namespace
        .args([
            "-rm",
            "--propagation",
            "slave",
            "bash",
            "-c",
            FULL_DISK,
            "-",
        ])
        .args([place.state(), place.mount(), meet.path().to_owned()])
        .arg(jjfsd.get_program())
        .args(jjfsd.get_args())
        .env("RUST_LOG", "info");
    let script = std::thread::spawn(move || within(PATIENCE * 2, move || namespace.output()));
    let wait_for = |step: &str| -> bool {
        while !meet.path().join(step).exists() {
            if script.is_finished() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    };
    let go_on = |step: &str| fs::write(meet.path().join(format!("{step}-done")), "").unwrap();
    if !wait_for("full") {
        let output = script.join().unwrap().0.unwrap();
        eprintln!("skipped, or failed: {output:?}");
        assert!(std::env::var_os("JJ_VFS_REQUIRE_E2E").is_none());
        return;
    }
    let mut session = attached(&mut server);
    let taken = snapshot(&server, &mut session).unwrap();
    let committed = with_changes(&server, &base, &taken);
    let next = committed.without("kept").file("other", "other");
    let root = next.load(&server.daemon.fake);
    let keep = Some(taken.snapshot_gen);
    let refused = checkout(&server, &mut session, &root, keep, &["kept"]).unwrap_err();
    eprintln!("a checkout on a full disk: {}", refused.message);
    let again = snapshot(&server, &mut session).unwrap();
    assert_eq!(reported(&server, &again), reported(&server, &taken));
    go_on("full");
    assert!(wait_for("refused"), "{:?}", script.join().unwrap().0);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    assert!(snapshot(&server, &mut session).unwrap().entries.is_empty());
    go_on("refused");
    let output = script.join().unwrap().0.unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("DONE"), "{output:?}");
}

/// Of an entry that another tree replaces nothing old is seen, not in a file
/// that is open either.
#[test]
fn an_open_file_shows_the_new_content_and_a_removed_one_the_old() {
    if !can_mount() {
        return;
    }
    let base = workspace_tree().file("dir/gone", "gone");
    let mut server = Server::new(&base);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let open = |name: &str| {
        let options = File::options()
            .read(true)
            .write(true)
            .open(place.mount().join(name));
        options.unwrap()
    };
    let text = |file: &File| -> String {
        let mut bytes = [0; 100];
        let length = file.read_at(&mut bytes, 0).unwrap();
        String::from_utf8_lossy(&bytes[..length]).into_owned()
    };
    let (changed, gone) = (open("a.txt"), open("dir/gone"));
    assert_eq!(
        (text(&changed), text(&gone)),
        ("alpha".into(), "gone".into())
    );
    let next = base
        .without("dir")
        .without("a.txt")
        .file("a.txt", "another alpha");
    let root = next.load(&server.daemon.fake);
    checkout(&server, &mut session, &root, None, &[]).unwrap();
    assert_eq!(text(&changed), "another alpha");
    assert_eq!(changed.metadata().unwrap().len(), 13);
    assert_eq!(text(&gone), "gone");
    assert!(!place.mount().join("dir").exists());
    // Written on, it does not come back.
    gone.write_all_at(b"GONE", 0).unwrap();
    changed.write_all_at(b"ANOTHER", 0).unwrap();
    assert_eq!(text(&gone), "GONE");
    let result = snapshot(&server, &mut session).unwrap();
    let files = reported(&server, &result);
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files["a.txt"].0, "ANOTHER alpha");
    drop(gone);
    kill(ours);
    let ours = start(&place, &server);
    let names = |path: &Path| fs::read_dir(path).unwrap().count();
    assert!(
        !place.mount().join("dir").exists(),
        "{}",
        names(&place.mount())
    );
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// jj-daemon commits something else than what the snapshot took, as after a `jj
/// restore`. Who has the file open sees the one or the other, never a mix.
#[test]
fn a_changed_file_gets_other_content_while_programs_read_it() {
    if !can_mount() {
        return;
    }
    const LENGTH: usize = 100_000;
    let base = workspace_tree().file("big", vec![b'o'; LENGTH]);
    let mut server = Server::new(&base);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let path = place.mount().join("big");
    let mut options = File::options();
    let file = options.read(true).write(true).open(&path).unwrap();
    let read = || -> Vec<u8> {
        let mut bytes = vec![0; 2 * LENGTH];
        let length = file.read_at(&mut bytes, 0).unwrap();
        bytes.truncate(length);
        bytes
    };
    for round in 0..5 {
        let mine = vec![b'0' + round; LENGTH];
        file.write_all_at(&mine, 0).unwrap();
        let taken = snapshot(&server, &mut session).unwrap();
        assert_eq!(taken.entries.len(), 1, "{taken:?}");
        let other = vec![b'a' + round; LENGTH / 2];
        let next = base.clone().without("big").file("big", other.clone());
        let root = next.load(&server.daemon.fake);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    let mut page = [0; 4096];
                    file.read_exact_at(&mut page, 0).unwrap();
                    assert!(page == mine[..4096] || page == other[..4096]);
                }
            });
            let keep = Some(taken.snapshot_gen);
            let changed = checkout(&server, &mut session, &root, keep, &[]);
            done.store(true, Ordering::SeqCst);
            changed.unwrap();
            reader.join().unwrap();
        });
        assert!(read() == other, "round {round}");
        assert!(fs::read(&path).unwrap() == other, "round {round}");
        let taken = snapshot(&server, &mut session).unwrap();
        assert!(taken.entries.is_empty(), "{taken:?}");
        file.set_len(LENGTH as u64).unwrap();
    }
    drop(file);
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// With a stop only what somebody still needs is set aside. These files were
/// removed for good, one by a program and two by a checkout.
#[test]
fn the_bytes_of_what_a_checkout_removed_are_deleted() {
    if !can_mount() {
        return;
    }
    let base = workspace_tree();
    let mut server = Server::new(&base);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    for name in ["temporary", "closed", "open"] {
        fs::write(at(name), name).unwrap();
    }
    fs::remove_file(at("temporary")).unwrap();
    let taken = snapshot(&server, &mut session).unwrap();
    let mut open = File::open(at("open")).unwrap();
    let root = base.load(&server.daemon.fake);
    let keep = Some(taken.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    assert!(!at("closed").exists() && !at("open").exists());
    until_bytes_files(&place, 1);
    let mut text = String::new();
    open.read_to_string(&mut text).unwrap();
    assert_eq!(text, "open");
    drop(open);
    until_bytes_files(&place, 0);
    stop(ours);
    let ours = start(&place, &server);
    assert!(lost(&place.state()).is_empty());
    stop(ours);
}

/// The kernel guesses where an append goes from the size it knows, and keeps
/// each page that it fills there.
#[test]
fn an_append_after_a_checkout_is_read_back_where_it_is() {
    if !can_mount() {
        return;
    }
    const PAGE: usize = 4096;
    let base = Tree::new().file("f", vec![b'o'; PAGE]);
    let mut server = Server::new(&base);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let path = place.mount().join("f");
    let mut options = File::options();
    let mut file = options.read(true).append(true).open(&path).unwrap();
    let read = |file: &File| -> Vec<u8> {
        let mut bytes = vec![0; 4 * PAGE];
        let length = file.read_at(&mut bytes, 0).unwrap();
        bytes.truncate(length);
        bytes
    };
    assert_eq!(read(&file), vec![b'o'; PAGE]);
    let root = Tree::new().file("f", vec![b'n'; 2 * PAGE]);
    let root = root.load(&server.daemon.fake);
    checkout(&server, &mut session, &root, None, &[]).unwrap();
    // No stat in between, which would tell the kernel the size.
    file.write_all(&[b'+'; PAGE]).unwrap();
    let mut expected = vec![b'n'; 2 * PAGE];
    expected.extend([b'+'; PAGE]);
    // The kernel hears of it from another thread.
    let deadline = Instant::now() + Duration::from_secs(10);
    while read(&file) != expected && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        read(&file) == expected,
        "the kernel shows an append elsewhere"
    );
    assert!(fs::read(&path).unwrap() == expected);
    drop(file);
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// A read of `a.txt` that waits for jj-daemon, and a checkout that waits for
/// that read. A write that is done meanwhile must be there afterwards.
struct HeldUp {
    server: Server,
    place: Place,
    ours: crate::jjfsd_guard::Jjfsd,
    session: Session,
    root: Vec<u8>,
    read: mpsc::Receiver<std::io::Result<String>>,
}

fn shows_the_name_new(dir: &Path) -> bool {
    let mut entries = fs::read_dir(dir).unwrap();
    entries.any(|entry| entry.unwrap().file_name() == "new")
}

fn held_up() -> HeldUp {
    let base = Tree::new().file("a.txt", "alpha").file("b.txt", "beta");
    let mut server = Server::new(&base);
    let next = Tree::new().file("a.txt", "another").file("b.txt", "beta");
    let next = next.file("new", "");
    let root = next.load(&server.daemon.fake);
    let place = Place::new();
    // The limit is the 30 s of the program.
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    fs::read(place.mount().join("b.txt")).unwrap();
    let fake = server.daemon.fake.clone();
    *fake.read_stall_after.lock().unwrap() = Some(0);
    let (done, read) = mpsc::channel();
    let path = place.mount().join("a.txt");
    std::thread::spawn(move || done.send(fs::read_to_string(path)));
    let deadline = Instant::now() + PATIENCE;
    let waits = |call: &String| call.starts_with("read_file") && call.contains("a.txt");
    while !fake.seen().iter().any(waits) {
        assert!(Instant::now() < deadline, "{:?}", fake.seen());
        std::thread::sleep(Duration::from_millis(10));
    }
    ask(&session, &root, None, &[]);
    let answered = server.runtime.block_on(async {
        let answer = async {
            loop {
                match session.next_within(PATIENCE).await.msg {
                    Some(FromJjfsd::Attach(_) | FromJjfsd::WorkspaceDirty(_)) => {}
                    answer => return answer,
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(1), answer).await
    });
    assert!(answered.is_err(), "{answered:?}");
    // A write before the new tree is there would be a change that refuses this
    // checkout.
    while !shows_the_name_new(&place.mount()) {
        assert!(Instant::now() < deadline, "the new tree does not come");
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(place.mount().join("b.txt"), "meanwhile").unwrap();
    HeldUp {
        server,
        place,
        ours,
        session,
        root,
        read,
    }
}

/// jj-daemon gives the checkout up long before the limit. It learns from the
/// next stream, which must not wait for the read, that the tree is the new one.
#[test]
fn a_new_stream_does_not_wait_for_a_checkout_that_is_held_up() {
    if !can_mount() {
        return;
    }
    let mut held = held_up();
    held.session.break_stream();
    let broken = Instant::now();
    let runtime = held.server.runtime.handle().clone();
    let sessions = &mut held.server.daemon.sessions;
    let mut session = runtime.block_on(async {
        let next = tokio::time::timeout(PATIENCE, sessions.recv());
        next.await.unwrap().unwrap()
    });
    let attach = runtime.block_on(session.next_within(PATIENCE));
    let took = broken.elapsed();
    let Some(FromJjfsd::Attach(attach)) = attach.msg else {
        panic!("no attach: {attach:?}");
    };
    assert_eq!(attach.root_tree_id, held.root);
    eprintln!("MEASURED the attach after a stream broke in a checkout: {took:?}");
    // The read ends by itself after the 10 s that jj-daemon may be silent.
    assert!(took < Duration::from_secs(6), "{took:?}");
    held.read.try_recv().unwrap_err();
    applied(&held.server, &held.root);
    let result = snapshot(&held.server, &mut session).unwrap();
    let files = reported(&held.server, &result);
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files["b.txt"].0, "meanwhile");
    *held.server.daemon.fake.read_stall_after.lock().unwrap() = None;
    drop(held.read.recv_timeout(PATIENCE).unwrap());
    let path = held.place.mount().join("a.txt");
    let deadline = Instant::now() + PATIENCE;
    while fs::read_to_string(&path).ok().as_deref() != Some("another") {
        assert!(Instant::now() < deadline, "the new content does not come");
        std::thread::sleep(Duration::from_millis(100));
    }
    stop_with(
        Left::Changes,
        &held.place,
        &mut command(&held.place, &held.server),
        held.ours,
    );
}

/// The mount goes away while the kernel still has something to forget. There is
/// nobody left who could see old content then.
#[test]
fn an_unmount_during_a_checkout_that_is_held_up_ends_and_loses_nothing() {
    if !can_mount() {
        return;
    }
    let mut held = held_up();
    let asked = Instant::now();
    let unmounted = Command::new("fusermount3")
        .arg("-uz")
        .arg(held.place.mount())
        .status();
    assert!(unmounted.unwrap().success());
    let ended = within(PATIENCE, move || held.ours.wait()).0.unwrap();
    eprintln!(
        "MEASURED an unmount in a checkout: {:?}, {ended}",
        asked.elapsed()
    );
    held.read.recv_timeout(PATIENCE).unwrap().unwrap_err();
    *held.server.daemon.fake.read_stall_after.lock().unwrap() = None;
    applied(&held.server, &held.root);
    let ours = start(&held.place, &held.server);
    let mut session = attached(&mut held.server);
    let text = |name: &str| fs::read_to_string(held.place.mount().join(name)).unwrap();
    assert_eq!(text("a.txt"), "another");
    assert_eq!(text("b.txt"), "meanwhile");
    let result = snapshot(&held.server, &mut session).unwrap();
    assert_eq!(reported(&held.server, &result)["b.txt"].0, "meanwhile");
    stop_with(
        Left::Changes,
        &held.place,
        &mut command(&held.place, &held.server),
        ours,
    );
}

/// A lookup, a read, a write and a `mkdir` in a directory that a checkout
/// changes, while jj-daemon answers none of them. The kernel holds the lock of
/// the directory for the lookup, and the `mkdir` and the checkout wait for
/// that.
#[test]
fn requests_in_a_directory_that_a_checkout_changes_all_end_and_so_does_that() {
    if !can_mount() {
        return;
    }
    let base = Tree::new()
        .symlink("dir/link", "old target")
        .file("dir/read", "old")
        .file("dir/written", "old")
        .file("dir/gone", "gone");
    let next = Tree::new()
        .symlink("dir/link", "new target")
        .file("dir/read", "new")
        .file("dir/written", "new")
        .file("dir/added", "added");
    let mut server = Server::new(&base);
    let root = next.load(&server.daemon.fake);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let dir = place.mount().join("dir");
    // So that the opens below need no answer.
    for name in ["read", "written", "gone"] {
        fs::metadata(dir.join(name)).unwrap();
    }
    let fake = server.daemon.fake.clone();
    *fake.read_stall_after.lock().unwrap() = Some(0);
    *fake.hang_read_symlink.lock().unwrap() = true;
    let (done, ended) = mpsc::channel();
    let request = |name: &'static str, call: Box<dyn FnOnce() + Send>| {
        let done = done.clone();
        std::thread::spawn(move || {
            call();
            done.send(name).unwrap();
        });
    };
    let at = |name: &str| dir.join(name);
    let (link, read, written, made) = (at("link"), at("read"), at("written"), at("made"));
    // What each gets is for other tests.
    request("lookup", Box::new(move || drop(fs::symlink_metadata(link))));
    request("read", Box::new(move || drop(fs::read(read))));
    request(
        "write",
        Box::new(move || drop(open_to_write(written).map(|file| file.write_all_at(b"W", 0)))),
    );
    let deadline = Instant::now() + PATIENCE;
    let waits = |call: &str| fake.seen().iter().any(|seen| seen.starts_with(call));
    while !waits("read_symlink") || !waits("read_file") {
        assert!(Instant::now() < deadline, "{:?}", fake.seen());
        std::thread::sleep(Duration::from_millis(10));
    }
    request("mkdir", Box::new(move || fs::create_dir(made).unwrap()));
    std::thread::sleep(Duration::from_millis(200));
    // No request has reported its end before the checkout is asked for.
    let waits = matches!(ended.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(waits, "a request ended before the checkout");
    let asked = Instant::now();
    ask(&session, &root, Some(0), &[]);
    let mut names: Vec<_> = (0..4)
        .map(|_| ended.recv_timeout(PATIENCE * 2).unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["lookup", "mkdir", "read", "write"]);
    // The answer has a deadline of its own here.
    answer(&server, &mut session).unwrap();
    let took = asked.elapsed();
    eprintln!("MEASURED a checkout with requests in its directory: {took:?}");
    assert!(took < Duration::from_secs(30), "{took:?}");
    applied(&server, &root);
    *fake.read_stall_after.lock().unwrap() = None;
    *fake.hang_read_symlink.lock().unwrap() = false;
    // The errors stand for a second.
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(fs::read_link(at("link")).unwrap(), Path::new("new target"));
    assert_eq!(fs::read_to_string(at("read")).unwrap(), "new");
    assert_eq!(fs::read_to_string(at("added")).unwrap(), "added");
    assert!(!at("gone").exists());
    assert!(at("made").is_dir());
    // An empty directory is no change.
    stop(ours);
}

#[test]
fn a_stop_during_a_checkout_that_is_held_up_ends_and_loses_nothing() {
    if !can_mount() {
        return;
    }
    let mut held = held_up();
    let asked = Instant::now();
    stop_and_hear_of(Left::Unfinished, &held.place, held.ours);
    eprintln!("MEASURED a stop in a checkout: {:?}", asked.elapsed());
    held.read.recv_timeout(PATIENCE).unwrap().unwrap_err();
    *held.server.daemon.fake.read_stall_after.lock().unwrap() = None;
    applied(&held.server, &held.root);
    let ours = start(&held.place, &held.server);
    let mut session = attached(&mut held.server);
    let text = |name: &str| fs::read_to_string(held.place.mount().join(name)).unwrap();
    assert_eq!(text("a.txt"), "another");
    assert_eq!(text("b.txt"), "meanwhile");
    let result = snapshot(&held.server, &mut session).unwrap();
    let files = reported(&held.server, &result);
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files["b.txt"].0, "meanwhile");
    stop_with(
        Left::Changes,
        &held.place,
        &mut command(&held.place, &held.server),
        ours,
    );
}

/// The snapshot reports it as deleted alone, and the checkout of that commit
/// and a kill leave it with its bytes.
#[test]
fn a_file_renamed_to_an_ignored_name_leaves_the_commit_and_stays_on_both() {
    if !can_mount() {
        return;
    }
    for which in [Which::Legacy, Which::CoreVfs] {
        let tree = Tree::new()
            .file(".gitignore", "*.log\n")
            .file("read.txt", "read")
            .file("unread.txt", "unread")
            .file("dir/edited.txt", "old");
        let mut server = Server::new(&tree);
        let place = Place::new();
        let jjfsd = place.start_quick(which, &server);
        let mut session = attached(&mut server);
        let at = |path: &str| place.mount().join(path);
        assert_eq!(fs::read(at("read.txt")).unwrap(), b"read");
        fs::write(at("dir/edited.txt"), "edited").unwrap();
        for name in ["read", "unread", "dir/edited"] {
            fs::rename(at(&format!("{name}.txt")), at(&format!("{name}.log"))).unwrap();
        }
        let result = snapshot(&server, &mut session).unwrap();
        let reported = reported(&server, &result);
        let paths = reported.iter().map(|(path, (what, _))| (&**path, &**what));
        let paths: Vec<_> = paths.collect();
        let gone = ["dir/edited.txt", "read.txt", "unread.txt"];
        assert_eq!(paths, gone.map(|path| (path, "(deleted)")), "{which:?}");
        let root = with_changes(&server, &tree, &result).load(&server.daemon.fake);
        let keep = Some(result.snapshot_gen);
        checkout(&server, &mut session, &root, keep, &[]).unwrap();
        let all_there = |when: &str| {
            for (path, content) in [
                ("read.log", "read"),
                ("unread.log", "unread"),
                ("dir/edited.log", "edited"),
            ] {
                let found = fs::read_to_string(at(path)).ok();
                assert_eq!(found.as_deref(), Some(content), "{which:?}, {when}: {path}");
            }
        };
        all_there("after the checkout");
        kill(jjfsd);
        let jjfsd = place.start_quick(which, &server);
        all_there("after a kill");
        end_with(Left::Unchecked, which, &place, &server, jjfsd);
    }
}

/// Empty directories and ignored files do not hide a file of the commit. If
/// they did, the next snapshot would delete it.
#[test]
fn a_committed_file_takes_the_place_of_a_directory_with_nothing_new_in_it() {
    if !can_mount() {
        return;
    }
    type Case = (&'static str, fn(&Path));
    let cases: [Case; 3] = [
        ("an empty directory", |new| {
            fs::create_dir_all(new.join("sub")).unwrap();
        }),
        ("a committed file and an empty directory", |new| {
            fs::create_dir_all(new.join("sub")).unwrap();
            fs::write(new.join("f"), "in a commit").unwrap();
        }),
        ("a committed file and an ignored one", |new| {
            fs::create_dir(new).unwrap();
            fs::write(new.join("f"), "in a commit").unwrap();
            fs::write(new.join("x.o"), "ignored").unwrap();
        }),
    ];
    for which in [Which::Legacy, Which::CoreVfs] {
        for (what, fill) in cases {
            let base = Tree::new().file(".gitignore", "*.o\n");
            let mut server = Server::new(&base);
            let place = Place::new();
            let jjfsd = place.start_quick(which, &server);
            let mut session = attached(&mut server);
            let new = place.mount().join("new");
            fill(&new);
            let taken = snapshot(&server, &mut session).unwrap();
            // The kernel knows the name as a directory.
            assert!(new.is_dir());

            let root = base.file("new", "committed").load(&server.daemon.fake);
            checkout(&server, &mut session, &root, Some(taken.snapshot_gen), &[]).unwrap();
            assert_eq!(
                fs::read_to_string(&new).map_err(|error| error.kind()),
                Ok("committed".to_owned()),
                "{which:?}, {what}"
            );
            let next = snapshot(&server, &mut session).unwrap();
            assert_eq!(next.entries, [], "{which:?}, {what}");
            let set_aside = lost_bytes(&place.state());
            let set_aside = (set_aside.iter()).any(|path| fs::read(path).unwrap() == b"ignored");
            assert_eq!(
                set_aside,
                what.ends_with("an ignored one"),
                "{which:?}, {what}"
            );
            end_which(which, jjfsd);
        }
    }
}

/// The directory had an ignored one in it. What is left of that in the index
/// must not come between a restart and the file.
#[test]
fn a_file_where_an_ignored_directory_was_is_back_after_a_restart() {
    if !can_mount() {
        return;
    }
    let base = Tree::new().file(".gitignore", "*.log\n");
    for (is_edited, is_renamed) in [(true, false), (false, true), (true, true)] {
        let what = format!("edited: {is_edited}, renamed: {is_renamed}");
        let mut server = Server::new(&base.clone().file("deep/x", "x"));
        let place = Place::new();
        let mount = place.mount();
        let jjfsd = place.start_quick(Which::CoreVfs, &server);
        let mut session = attached(&mut server);
        fs::create_dir(mount.join("deep/ignored.log")).unwrap();
        let taken = snapshot(&server, &mut session).unwrap();
        let root = base.clone().file("deep", "now a file");
        let root = root.load(&server.daemon.fake);
        checkout(&server, &mut session, &root, Some(taken.snapshot_gen), &[]).unwrap();
        let (deep, other) = (mount.join("deep"), mount.join("other"));
        if is_edited {
            fs::write(&deep, "precious").unwrap();
        }
        if is_renamed {
            fs::rename(&deep, &other).unwrap();
        }
        drop(session);
        kill(jjfsd);

        let jjfsd = place.start_quick(Which::CoreVfs, &server);
        let mut session = attached(&mut server);
        let taken = snapshot(&server, &mut session);
        let taken = taken.unwrap_or_else(|error| panic!("{what}: {error:?}"));
        assert_eq!(taken.entries.len(), usize::from(is_edited), "{what}");
        let read = |path: &Path| fs::read_to_string(path).map_err(|error| error.kind());
        let gone = Err(std::io::ErrorKind::NotFound);
        let expected = match (is_edited, is_renamed) {
            (true, false) => ["precious", ""],
            // As the tree has it, it is back at its old name.
            (false, _) => ["now a file", ""],
            (true, true) => ["now a file", "precious"],
        };
        let expected = expected.map(|bytes| match bytes {
            "" => gone.clone(),
            bytes => Ok(bytes.to_owned()),
        });
        assert_eq!([read(&deep), read(&other)], expected, "{what}");
        drop(session);
        kill(jjfsd);
    }
}
