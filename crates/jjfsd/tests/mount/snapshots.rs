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

//! Snapshots of a writable mount: what they report, and that no write is
//! lost when something goes wrong while one runs.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use jjfsd_proto::v1alpha::ControlError;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::SnapshotRequest;
use jjfsd_proto::v1alpha::SnapshotResult;
use jjfsd_proto::v1alpha::changed_entry::Kind;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;
use rustix::fs::CWD;
use rustix::fs::RenameFlags;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;

use crate::checkouts::checkout;
use crate::checkouts::end_which;
use crate::checkouts::start_which;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::grpc_common::Session;
use crate::grpc_common::SettingsReply;
use crate::naming::change_names;
use crate::remote::RemoteDaemon;
use crate::state_directory::lost;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::both_as_recorded;
use crate::subject::can_mount;
use crate::subject::end_default;
use crate::subject::end_with;
use crate::subject::freeze;
use crate::subject::quoted;
use crate::subject::stop_with;
use crate::subject::within;
use crate::writable::command;
use crate::writable::start;
use crate::writing::change_files;
use crate::writing::kill;
use crate::writing::open_to_write;
use crate::writing::with_an_ignored_file;

/// For whatever is not under test here, on a busy machine.
pub const PATIENCE: Duration = Duration::from_secs(90);

/// The files of a snapshot, with their bytes and whether they are executable.
/// `(deleted)` stands for the bytes of a name that is gone.
type Reported = BTreeMap<String, (String, bool)>;

/// The stream of the jjfsd that started last.
pub fn attached(server: &mut Server) -> Session {
    let mut last = None;
    while let Ok(session) = server.daemon.sessions.try_recv() {
        last = Some(session);
    }
    last.expect("jjfsd has not attached")
}

/// Asks for a snapshot and waits for the answer.
pub fn snapshot(server: &Server, session: &mut Session) -> Result<SnapshotResult, ControlError> {
    ask(session);
    answer(server, session)
}

fn ask(session: &Session) {
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
            request_id: 7,
            workspace: None,
        })),
        ..Default::default()
    });
}

fn answer(server: &Server, session: &mut Session) -> Result<SnapshotResult, ControlError> {
    server.runtime.block_on(async {
        loop {
            match session.next_within(PATIENCE).await.msg {
                Some(FromJjfsd::SnapshotResult(result)) => return Ok(result),
                Some(FromJjfsd::Error(error)) => return Err(error),
                Some(FromJjfsd::Attach(_) | FromJjfsd::WorkspaceDirty(_)) => {}
                other => panic!("no answer to a snapshot: {other:?}"),
            }
        }
    })
}

pub fn reported(server: &Server, result: &SnapshotResult) -> Reported {
    let stored = server.daemon.fake.files.lock().unwrap();
    let file = |kind: &Option<Kind>| match kind {
        Some(Kind::File(file)) => {
            let bytes = String::from_utf8_lossy(&stored[&file.file_id]);
            (bytes.into_owned(), file.executable)
        }
        Some(Kind::Symlink(link)) => (format!("-> {}", link.target), false),
        Some(Kind::Tree(_)) => ("(tree)".to_owned(), false),
        Some(Kind::Deleted(_)) => ("(deleted)".to_owned(), false),
        other => panic!("no kind: {other:?}"),
    };
    let entries = result.entries.iter();
    entries
        .map(|entry| (entry.repo_path.clone(), file(&entry.kind)))
        .collect()
}

pub fn reported_lines(reported: &Reported) -> String {
    let lines = reported.iter();
    lines
        .map(|(name, (bytes, executable))| {
            let bytes = quoted(bytes.as_bytes());
            format!("reported: {name:?}: ({bytes}, {executable})\n")
        })
        .collect()
}

/// Waits until the snapshot has pinned what it uploads, in `place`.
fn wait_for_pins(place: &Place) {
    let pins = || {
        let directory = fs::read_dir(place.state()).unwrap();
        let mut pins = directory.filter_map(Result::ok).filter(|entry| {
            let name = entry.file_name();
            name.to_string_lossy().starts_with("pins")
        });
        pins.any(|dir| fs::read_dir(dir.path()).unwrap().next().is_some())
    };
    let deadline = Instant::now() + PATIENCE;
    while !pins() {
        assert!(Instant::now() < deadline, "no pins");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_snapshot_reports_the_same_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&workspace_tree());
    let mut seen = Vec::new();
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = with_an_ignored_file();
        let mut command = match which {
            Which::Legacy => place.command(which, &server),
            Which::CoreVfs => command(&place, &server),
        };
        let jjfsd = place.start_command(which, &mut command);
        let mut session = attached(&mut server);
        let before = snapshot(&server, &mut session).unwrap();
        assert_eq!(before.entries, [], "{which:?}");
        change_files(&place.mount());
        let result = snapshot(&server, &mut session).unwrap();
        // It clears nothing.
        let again = snapshot(&server, &mut session).unwrap();
        assert_eq!(again.entries, result.entries, "{which:?}");
        let root = workspace_tree().load(&server.daemon.fake);
        assert_eq!(result.base_root_tree_id, root, "{which:?}");
        seen.push(reported(&server, &result));
        end_with(Left::Changes, which, &place, &server, jjfsd);
    }
    let changed: Vec<_> = seen[1].keys().collect();
    assert_eq!(
        changed,
        ["a.txt", "src/deep/x", "src/lib.rs", "src/main.rs"]
    );
    let [default, ours] = [&seen[0], &seen[1]].map(reported_lines);
    both_as_recorded("snapshot-of-changed-files", &default, &ours);
}

/// Files made and removed in every way, also before a kill and a restart.
#[test]
fn names_that_come_and_go_are_reported_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&workspace_tree());
    let mut seen = Vec::new();
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = with_an_ignored_file();
        let mut command = match which {
            Which::Legacy => place.command(which, &server),
            Which::CoreVfs => command(&place, &server),
        };
        let jjfsd = place.start_command(which, &mut command);
        let mut session = attached(&mut server);
        change_names(&place.mount());
        let first = snapshot(&server, &mut session).unwrap();
        let first = reported(&server, &first);
        // A file that is made and is gone again leaves nothing to report.
        fs::write(place.mount().join("short"), "lived").unwrap();
        fs::remove_file(place.mount().join("short")).unwrap();
        // One comes back with other bytes.
        fs::remove_file(place.mount().join("new.txt")).unwrap();
        fs::write(place.mount().join("new.txt"), "newer").unwrap();
        let second = snapshot(&server, &mut session).unwrap();
        let second = reported(&server, &second);
        kill(jjfsd);
        let jjfsd = place.start_command(which, &mut command);
        let mut session = attached(&mut server);
        let after = snapshot(&server, &mut session).unwrap();
        let after = reported(&server, &after);
        end_with(Left::Changes, which, &place, &server, jjfsd);
        seen.push([first, second, after]);
    }
    let [first, second, after] = &seen[1];
    assert_eq!(first["new.txt"], ("new".to_owned(), false));
    assert_eq!(first["src/run"], (String::new(), true));
    assert_eq!(first["src/lib.rs"].0, "(deleted)");
    assert_eq!(first["link"].0, "(deleted)");
    assert_eq!(first["src/b.tmp"].0, "tmp");
    assert!(first.keys().all(|name| !name.starts_with("target/")));
    assert!(!second.contains_key("short"));
    assert_eq!(second["new.txt"].0, "newer");
    // The default one reports `.jj` below the root, too, which jj-daemon
    // refuses: the one made in `src`, and the copy of it.
    let accepted = |report: &Reported| {
        let mut report = report.clone();
        for refused in ["copy/.jj", "src/.jj"] {
            assert!(report.remove(refused).is_some(), "{refused}");
        }
        report
    };
    let text = |first: &Reported, second: &Reported| {
        let [first, second] = [first, second].map(reported_lines);
        format!("# first\n{first}# second\n{second}")
    };
    let default = text(&accepted(&seen[0][0]), &accepted(&seen[0][1]));
    both_as_recorded("snapshots-of-changed-names", &default, &text(first, second));
    // After a kill the default one has set aside what no checkout applied.
    // Here all is back but the removals, which have no record.
    let mut kept = second.clone();
    kept.retain(|_, (bytes, _)| bytes != "(deleted)");
    assert_eq!(after, &kept);
}

/// Settings whose excludes, those of the user, hold `rules`.
pub fn excluding(rules: &str) -> SettingsReply {
    SettingsReply::good(&[("excludes", rules)])
}

/// `my.secret` and the symlink `my.link` that the default jjfsd made, which
/// only the excludes of the user ignore.
fn with_a_secret(server: &Server) -> Place {
    *server.daemon.fake.settings_default.lock().unwrap() = Some(excluding("my.*\n"));
    crate::left_behind::left("excluded")
}

/// The rules of the tree do not ignore it, with a `.gitignore` or without one.
#[test]
fn what_the_excludes_ignore_is_not_reported_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let bare = Tree::new().file("a.txt", "alpha");
    for tree in [bare, workspace_tree()] {
        for which in [Which::Legacy, Which::CoreVfs] {
            let mut server = Server::new(&tree);
            let place = with_a_secret(&server);
            let mut command = match which {
                Which::Legacy => place.command(which, &server),
                Which::CoreVfs => command(&place, &server),
            };
            let jjfsd = place.start_command(which, &mut command);
            let mut session = attached(&mut server);
            fs::write(place.mount().join("a.txt"), "new").unwrap();
            for _ in 0..2 {
                let result = snapshot(&server, &mut session).unwrap();
                let expected = BTreeMap::from([("a.txt".to_owned(), ("new".to_owned(), false))]);
                assert_eq!(reported(&server, &result), expected, "{which:?}");
            }
            end_with(Left::Changes, which, &place, &server, jjfsd);
        }
    }
}

/// The excludes change while the mount runs, and it is killed after the
/// snapshot that follows.
#[test]
fn what_is_not_ignored_any_more_is_still_there_after_a_kill() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = with_a_secret(&server);
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let SettingsReply::Settings(settings) = excluding("*.other\n") else {
        panic!("no settings");
    };
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::Settings(settings)),
        ..Default::default()
    });
    let is_there = |when: &str| {
        let at = |name: &str| place.mount().join(name);
        assert_eq!(
            fs::read(at("my.secret")).ok().as_deref(),
            Some(&b"key"[..]),
            "{when}"
        );
        let target = fs::read_link(at("my.link")).ok();
        assert_eq!(target.as_deref(), Some(Path::new("nowhere")), "{when}");
    };
    snapshot(&server, &mut session).unwrap();
    is_there("after the snapshot");
    kill(ours);
    let ours = start(&place, &server);
    is_there("after the kill");
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

/// A directory of the tree gets an ignored name, and jj hears of it. It tracks
/// the files in it from then on, so an edit of one is a change. The kill comes
/// before any snapshot has taken that, and again after one has.
#[test]
fn an_edit_of_a_tracked_file_at_an_ignored_path_is_still_a_change_after_a_kill() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new()
        .file(".gitignore", "*.env\n")
        .file("src/deep/lib.rs", "lib");
    let mut server = Server::new(&tree);
    let place = Place::new();
    let at = |name: &str| place.mount().join(name);
    let mut ours = start(&place, &server);
    let mut session = attached(&mut server);
    fs::rename(at("src"), at("g.env")).unwrap();
    snapshot(&server, &mut session).unwrap();
    fs::write(at("g.env/deep/lib.rs"), "edited").unwrap();
    fs::write(at("g.env/new"), "new").unwrap();
    for _ in 0..2 {
        kill(ours);
        ours = start(&place, &server);
        session = attached(&mut server);
        assert_eq!(fs::read(at("g.env/deep/lib.rs")).unwrap(), b"edited");
        assert_eq!(fs::read(at("g.env/new")).unwrap(), b"new");
        let entries = snapshot(&server, &mut session).unwrap().entries;
        let paths: Vec<&str> = entries.iter().map(|entry| &*entry.repo_path).collect();
        assert_eq!(paths, ["g.env/deep/lib.rs"]);
    }
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// After a restart a name of the tree is a file again that was a directory,
/// with an ignored file in it. That file goes to `lost-*`, and nothing fails:
/// not the first snapshot, not one after it, and not a checkout.
#[test]
fn what_was_below_a_file_of_the_tree_holds_nothing_up_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new()
        .file(".gitignore", "*.env\n")
        .file("a.txt", "alpha")
        .file("src/main.rs", "main");
    let make: fn(&Path) = |mount| {
        fs::remove_file(mount.join("a.txt")).unwrap();
        fs::create_dir(mount.join("a.txt")).unwrap();
        fs::write(mount.join("a.txt/h.env"), "H").unwrap();
    };
    let exchange: fn(&Path) = |mount| {
        fs::write(mount.join("src/h.env"), "H").unwrap();
        let (file, dir) = (mount.join("a.txt"), mount.join("src"));
        rustix::fs::renameat_with(CWD, &file, CWD, &dir, RenameFlags::EXCHANGE).unwrap();
    };
    for which in [Which::Legacy, Which::CoreVfs] {
        for (how, change) in [("made", make), ("exchanged", exchange)] {
            for snapshots in [3, 0] {
                let case = format!("{which:?}, {how}, {snapshots} snapshots");
                let mut server = Server::new(&tree);
                let place = Place::new();
                let jjfsd = start_which(which, &place, &server);
                change(&place.mount());
                kill(jjfsd);
                let jjfsd = start_which(which, &place, &server);
                let mut session = attached(&mut server);
                let taken: Vec<_> = (0..snapshots)
                    .map(|_| match snapshot(&server, &mut session) {
                        Ok(result) => format!("{:?}", result.entries),
                        Err(error) => error.message,
                    })
                    .collect();
                assert_eq!(taken, vec!["[]"; snapshots], "{case}");
                let next = tree.clone().without("a.txt").file("a.txt", "beta");
                let root = next.load(&server.daemon.fake);
                let done = checkout(&server, &mut session, &root, None, &[]);
                done.unwrap_or_else(|e| panic!("{case}, checkout: {e:?}"));
                assert_eq!(fs::read(place.mount().join("a.txt")).unwrap(), b"beta");
                let [dir] = &lost(&place.state())[..] else {
                    panic!("{case}: not one lost-*");
                };
                let origins = fs::read_to_string(dir.join("origins")).unwrap();
                let (file, _) = origins.split_once('\t').unwrap();
                assert_eq!(origins, format!("{file}\tat\ta.txt/h.env\n"), "{case}");
                assert_eq!(fs::read(dir.join(file)).unwrap(), b"H", "{case}");
                end_which(which, jjfsd);
            }
        }
    }
}

/// What two snapshots report, one with `my.secret` ignored by the excludes of
/// the user alone, and one after those have changed.
fn with_excludes(which: Which, tree: &Tree) -> [Reported; 2] {
    let mut server = Server::new(tree);
    *server.daemon.fake.settings_default.lock().unwrap() = Some(excluding("*.secret\n"));
    let place = Place::new();
    let legacy = place.start(Which::Legacy, &server);
    fs::write(place.mount().join("my.secret"), "key").unwrap();
    end_default(legacy);
    let mut command = match which {
        Which::Legacy => place.command(which, &server),
        Which::CoreVfs => command(&place, &server),
    };
    let jjfsd = place.start_command(which, &mut command);
    let mut session = attached(&mut server);
    fs::write(place.mount().join("a.txt"), "new").unwrap();
    let first = snapshot(&server, &mut session).unwrap();
    let SettingsReply::Settings(settings) = excluding("*.other\n") else {
        panic!("no settings");
    };
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::Settings(settings)),
        ..Default::default()
    });
    let second = snapshot(&server, &mut session).unwrap();
    assert_eq!(fs::read(place.mount().join("my.secret")).unwrap(), b"key");
    let both = [first, second].map(|result| reported(&server, &result));
    end_with(Left::Changes, which, &place, &server, jjfsd);
    both
}

/// The rules of the tree do not ignore it, with a `.gitignore` or without one.
#[test]
fn a_snapshot_goes_by_the_excludes_of_the_user_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let bare = Tree::new().file("a.txt", "alpha");
    for (what, tree) in [("bare", bare), ("with rules", workspace_tree())] {
        let [first, second] = with_excludes(Which::CoreVfs, &tree);
        let changed = ("a.txt".to_owned(), ("new".to_owned(), false));
        let secret = ("my.secret".to_owned(), ("key".to_owned(), false));
        assert_eq!(first, BTreeMap::from([changed.clone()]), "{what}");
        assert_eq!(second, BTreeMap::from([changed, secret]), "{what}");
        let legacy = with_excludes(Which::Legacy, &tree);
        assert_eq!([first, second], legacy, "{what}");
    }
}

/// Each writer counts up in a file of its own. A snapshot has at least the
/// number that was written before it was asked for.
#[test]
fn writes_during_snapshots_are_in_this_one_or_the_next() {
    if !can_mount() {
        return;
    }
    const WRITERS: usize = 6;
    let names: Vec<_> = (0..WRITERS).map(|n| format!("d{n}/f")).collect();
    let tree = names
        .iter()
        .fold(Tree::new(), |tree, name| tree.file(name, "00000000"));
    let mut server = Server::new(&tree);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let written: Arc<Vec<AtomicU64>> = Arc::new((0..WRITERS).map(|_| 0.into()).collect());
    let over = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..WRITERS)
        .map(|n| {
            let path = place.mount().join(&names[n]);
            let (written, over) = (written.clone(), over.clone());
            std::thread::spawn(move || {
                for count in 1.. {
                    if over.load(Ordering::SeqCst) {
                        break;
                    }
                    let file = open_to_write(&path).unwrap();
                    let bytes = format!("{count:08}");
                    file.write_all_at(bytes.as_bytes(), 0).unwrap();
                    written[n].store(count, Ordering::SeqCst);
                }
            })
        })
        .collect();
    let counts = |server: &Server, result: &SnapshotResult| -> Vec<u64> {
        let reported = reported(server, result);
        let count = |name| {
            reported
                .get(name)
                .map_or(0, |(bytes, _)| bytes.parse().unwrap())
        };
        names.iter().map(count).collect()
    };
    let so_far = || -> Vec<u64> {
        let counts = written.iter();
        counts.map(|count| count.load(Ordering::SeqCst)).collect()
    };
    // A first write fetches the content of its file, which can take longer
    // than all the snapshots below on a busy machine: the writes have to
    // overlap the snapshots.
    let deadline = Instant::now() + Duration::from_secs(5);
    while so_far().contains(&0) {
        assert!(Instant::now() < deadline, "no first write: {:?}", so_far());
        std::thread::sleep(Duration::from_millis(1));
    }
    let first = so_far();
    let mut slowest = Duration::ZERO;
    for round in 0..40 {
        let before = so_far();
        let asked = Instant::now();
        let result = snapshot(&server, &mut session).unwrap();
        slowest = slowest.max(asked.elapsed());
        let seen = counts(&server, &result);
        let all = seen
            .iter()
            .zip(&before)
            .all(|(seen, before)| seen >= before);
        assert!(all, "round {round}: {seen:?} after {before:?}");
    }
    over.store(true, Ordering::SeqCst);
    for writer in writers {
        writer.join().unwrap();
    }
    let last = so_far();
    for (n, (first, last)) in first.iter().zip(&last).enumerate() {
        assert!(last > first, "{}: no write during the snapshots", names[n]);
    }
    assert!(last.iter().all(|count| *count > 40), "{last:?}");
    eprintln!("MEASURED {last:?} writes during 40 snapshots, the slowest took {slowest:?}");
    let result = snapshot(&server, &mut session).unwrap();
    assert_eq!(counts(&server, &result), last);
    kill(ours);
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let result = snapshot(&server, &mut session).unwrap();
    assert_eq!(counts(&server, &result), last);
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// Killed and frozen while jj-daemon has the bytes and has not answered.
#[test]
fn a_jjfsd_that_is_frozen_or_killed_during_a_snapshot_loses_nothing() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    fs::write(place.mount().join("a.txt"), "one").unwrap();

    let held = server.daemon.fake.write_reply.arm();
    ask(&session);
    let release = held.recv_timeout(PATIENCE).unwrap();
    // This one is for the next snapshot.
    fs::write(place.mount().join("src/lib.rs"), "two").unwrap();
    let process = Pid::from_child(&ours);
    freeze(process);
    drop(release);
    std::thread::sleep(Duration::from_millis(300));
    kill_process(process, Signal::CONT).unwrap();
    let result = answer(&server, &mut session).unwrap();
    let mut expected = BTreeMap::from([("a.txt".to_owned(), ("one".to_owned(), false))]);
    assert_eq!(reported(&server, &result), expected);

    expected.insert("src/lib.rs".to_owned(), ("two".to_owned(), false));
    let held = server.daemon.fake.write_reply.arm();
    ask(&session);
    let _release = held.recv_timeout(PATIENCE).unwrap();
    fs::write(place.mount().join("a.txt"), "three").unwrap();
    expected.insert("a.txt".to_owned(), ("three".to_owned(), false));
    kill(ours);
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let result = snapshot(&server, &mut session).unwrap();
    assert_eq!(reported(&server, &result), expected);
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

#[test]
fn a_jj_daemon_that_is_killed_or_frozen_during_a_snapshot_costs_nothing() {
    if !can_mount() {
        return;
    }
    let mut daemon = RemoteDaemon::slow_to_store(Duration::from_secs(2));
    let place = Place::new();
    let mut command = place.writable_command_to(&daemon.socket(), &place.state());
    let ours = place.start_command(Which::CoreVfs, &mut command);
    let path = place.mount().join("a.txt");
    fs::write(&path, "one").unwrap();

    daemon.ask();
    wait_for_pins(&place);
    daemon.freeze();
    // The mount goes on: this file is here.
    let (write, file) = (Instant::now(), path.clone());
    let (written, _) = within(PATIENCE, move || fs::write(file, "two"));
    written.unwrap();
    let write = write.elapsed();
    std::thread::sleep(Duration::from_secs(3));
    daemon.thaw();
    let first = daemon.answer();
    assert!(first.contains(r#""a.txt": ("one", false)"#), "{first}");
    daemon.ask();
    let second = daemon.answer();
    assert!(second.contains(r#""a.txt": ("two", false)"#), "{second}");

    daemon.ask();
    wait_for_pins(&place);
    daemon.kill();
    fs::write(&path, "three").unwrap();
    daemon.start_again();
    daemon.ask();
    let asked = Instant::now();
    let third = daemon.answer();
    assert!(third.contains(r#""a.txt": ("three", false)"#), "{third}");
    eprintln!(
        "MEASURED a write with jj-daemon frozen: {write:?}, a snapshot after it was killed: {:?}",
        asked.elapsed()
    );
    stop_with(Left::Changes, &place, &mut command, ours);
}

/// Runs in a mount namespace of its own, where the state directory is on a disk
/// of 1 MiB. `$1` is that directory, `$2` the mount, `$3` where it meets the
/// test, the rest starts jjfsd.
const FULL_DISK: &str = r#"
set -u
state=$1; mount=$2; meet=$3; shift 3
fail() { echo "FAILED: $*"; kill -9 $pid; exit 1; }
start() {
    "$@" & pid=$!
    for _ in $(seq 300); do mountpoint -q "$mount" && return; sleep 0.1; done
    fail "no mount"
}
meet() {
    touch "$meet/$1"
    for _ in $(seq 900); do [ -e "$meet/$1-done" ] && return; sleep 0.1; done
    fail "the test does not go on after $1"
}
mkdir -p "$state"; mount -t tmpfs -o size=1m tmpfs "$state" || exit 77
start "$@"
printf new > "$mount/a.txt" || fail "a write with room"
dd if=/dev/zero bs=4k count=1000 of="$mount/src/lib.rs" conv=notrunc 2> "$meet/dd" && fail "it is not full"
grep -q "No space left" "$meet/dd" || fail "$(cat "$meet/dd")"
meet full
kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"
start "$@"
meet again
stat -c %s "$mount/src/lib.rs" > "$meet/size"
kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"
echo DONE
"#;

#[test]
fn a_full_disk_loses_nothing_in_a_snapshot() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&workspace_tree());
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
    let mut lengths = Vec::new();
    for step in ["full", "again"] {
        while !meet.path().join(step).exists() {
            if script.is_finished() {
                let output = script.join().unwrap().0.unwrap();
                eprintln!("skipped, or failed before {step:?}: {output:?}");
                assert!(std::env::var_os("JJ_VFS_REQUIRE_E2E").is_none());
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut session = attached(&mut server);
        let result = snapshot(&server, &mut session);
        eprintln!(
            "with a full disk, {step}: {:?}",
            result.as_ref().map(|it| it.entries.len())
        );
        let files = reported(&server, &result.unwrap());
        assert_eq!(files["a.txt"].0, "new", "{step}");
        assert!(files["src/lib.rs"].0.bytes().all(|byte| byte == 0));
        lengths.push(files["src/lib.rs"].0.len().to_string());
        fs::write(meet.path().join(format!("{step}-done")), "").unwrap();
    }
    let output = script.join().unwrap().0.unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("DONE"), "{output:?}");
    let size = fs::read_to_string(meet.path().join("size")).unwrap();
    assert_eq!(lengths, [size.trim(), size.trim()]);
}
