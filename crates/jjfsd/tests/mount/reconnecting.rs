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

//! What a writable mount does when the stream to jj-daemon breaks and comes
//! back. The tests of the default jjfsd in `as_jjfsd` have the long outages,
//! and [`crate::snapshots`] and [`crate::checkouts`] the breaks during a
//! request.

use std::fs;
use std::os::fd::AsRawFd as _;
use std::path::PathBuf;
use std::time::Duration;

use jjfsd_proto::v1alpha::ControlAttach;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;

use crate::checkouts::checkout;
use crate::checkouts::with_changes;
use crate::fixture::Tree;
use crate::grpc_common::Session;
use crate::grpc_common::SettingsReply;
use crate::jjfsd_guard::Jjfsd;
use crate::snapshots::attached;
use crate::snapshots::excluding;
use crate::snapshots::reported;
use crate::snapshots::snapshot;
use crate::stopping::SOON;
use crate::stopping::until_detached;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::exit_within;
use crate::subject::mounted_source;
use crate::subject::stop_and_hear_of;
use crate::subject::stop_with;
use crate::writable::attach_announces;
use crate::writable::command;
use crate::writable::start;
use crate::writing::kill;

/// The change was announced to the jj-daemon that went, and undone since.
#[test]
fn a_write_after_a_break_is_announced_although_the_last_one_was_undone() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let ours = start(&place, &server);
    server.runtime.block_on(async {
        let mut session = server.daemon.next_session().await;
        assert!(!attach_announces(&mut session).await);
        fs::write(place.mount().join("new.txt"), "new").unwrap();
        let announced = session.next().await.msg;
        let is_announced = matches!(announced, Some(FromJjfsd::WorkspaceDirty(_)));
        assert!(is_announced, "{announced:?}");
        fs::remove_file(place.mount().join("new.txt")).unwrap();
        session.break_stream();
        let mut session = server.daemon.next_session().await;
        assert!(!attach_announces(&mut session).await, "nothing has changed");
        fs::write(place.mount().join("a.txt"), "edited").unwrap();
        // Not the end of the stream either.
        let announced = session.next_within(Duration::from_secs(10)).await.msg;
        let is_announced = matches!(announced, Some(FromJjfsd::WorkspaceDirty(_)));
        assert!(is_announced, "the write was not announced: {announced:?}");
    });
    stop_and_hear_of(Left::Changes, &place, ours);
}

/// How jj-daemon comes back so that no snapshot is possible any more.
#[derive(Clone, Copy, Debug)]
enum Useless {
    /// With another version of jj-lib.
    AnotherVersion,
    /// It does not serve the workspace.
    Refuses,
}

impl Useless {
    const ALL: [Self; 2] = [Self::AnotherVersion, Self::Refuses];

    fn comes_back(self, server: &mut Server) {
        let fake = &server.daemon.fake;
        match self {
            Self::AnotherVersion => {
                let other = SettingsReply::version("0.0.1");
                *fake.settings_default.lock().unwrap() = Some(other);
            }
            Self::Refuses => {
                let refuse = Some(tonic::Code::FailedPrecondition);
                *fake.control_fail.lock().unwrap() = refuse;
            }
        }
        attached(server).break_stream();
    }
}

/// Starts on what an earlier run left: ignored files, and `more`, which may be
/// one of them.
fn start_again(server: &mut Server, more: &str) -> (Place, Jjfsd) {
    let place = Place::new();
    let ours = start(&place, server);
    fs::write(place.mount().join("build.log"), "built").unwrap();
    fs::write(place.mount().join(more), "left").unwrap();
    kill(ours);
    attached(server);
    let ours = start(&place, server);
    (place, ours)
}

/// As the default jjfsd does. No snapshot can come any more, and it would wait
/// for one without end.
#[test]
fn it_ends_without_a_jj_daemon_if_only_ignored_files_were_left() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new().file(".gitignore", "*.log\n");
    for useless in Useless::ALL {
        let mut server = Server::new(&tree);
        let (place, mut ours) = start_again(&mut server, "more.log");
        // The look at what was left is quick, but in the background.
        std::thread::sleep(Duration::from_secs(1));
        useless.comes_back(&mut server);
        let status = exit_within(&mut ours, SOON);
        assert_eq!(status.code(), Some(1), "{useless:?}: {}", place.log());
        assert_eq!(mounted_source(&place.mount()), None);
        let place_of = |name: &str| place.mount().join(name);
        *server.daemon.fake.settings_default.lock().unwrap() = None;
        *server.daemon.fake.control_fail.lock().unwrap() = None;
        let ours = start(&place, &server);
        assert_eq!(fs::read_to_string(place_of("build.log")).unwrap(), "built");
        assert_eq!(fs::read_to_string(place_of("more.log")).unwrap(), "left");
        kill(ours);
    }
}

#[test]
fn it_stays_without_a_jj_daemon_if_a_change_was_left() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new().file(".gitignore", "*.log\n");
    for useless in Useless::ALL {
        let mut server = Server::new(&tree);
        let (place, mut ours) = start_again(&mut server, "new.txt");
        useless.comes_back(&mut server);
        std::thread::sleep(Duration::from_secs(4));
        assert!(ours.try_wait().unwrap().is_none(), "{useless:?}");
        let left = fs::read_to_string(place.mount().join("new.txt"));
        assert_eq!(left.unwrap(), "left", "{useless:?}");
        // Nobody has counted them, only looked whether there is one.
        stop_and_hear_of(Left::Unchecked, &place, ours);
    }
}

/// A program is in the mount when jjfsd decides to end, and writes and
/// removes a file after that.
#[test]
fn a_write_after_it_decided_to_end_is_refused_or_told_of() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new()
        .file(".gitignore", "*.log\n")
        .file("a.txt", "alpha");
    for useless in Useless::ALL {
        let mut server = Server::new(&tree);
        let (place, mut ours) = start_again(&mut server, "more.log");
        std::thread::sleep(Duration::from_secs(1));
        let dir = fs::File::open(place.mount()).unwrap();
        useless.comes_back(&mut server);
        until_detached(&place);
        let inside = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        let written = fs::write(inside.join("late.txt"), "late");
        let removed = fs::remove_file(inside.join("a.txt"));
        drop(dir);
        let status = exit_within(&mut ours, SOON);
        let log = place.log();
        match useless {
            Useless::AnotherVersion => {
                for refused in [written, removed] {
                    let errno = refused.unwrap_err().raw_os_error();
                    assert_eq!(errno, Some(libc::EROFS));
                }
                assert_eq!(status.code(), Some(1), "{log}");
            }
            Useless::Refuses => {
                written.unwrap();
                removed.unwrap();
                assert_eq!(status.code(), Some(3), "{log}");
                let named =
                    log.contains("Renames and deletions of files that jj has may be undone");
                assert!(named, "{log}");
                *server.daemon.fake.control_fail.lock().unwrap() = None;
                let ours = start(&place, &server);
                let late = fs::read_to_string(place.mount().join("late.txt"));
                assert_eq!(late.unwrap(), "late");
                kill(ours);
            }
        }
    }
}

async fn attach(session: &mut Session) -> ControlAttach {
    match session.next().await.msg {
        Some(FromJjfsd::Attach(attach)) => attach,
        other => panic!("no attach: {other:?}"),
    }
}

/// Waits for the announcement of a change, and returns whether it says that
/// jjfsd is stopping.
async fn announced(session: &mut Session) -> bool {
    match session.next().await.msg {
        Some(FromJjfsd::WorkspaceDirty(dirty)) => dirty.stopping,
        other => panic!("no announcement: {other:?}"),
    }
}

/// jj-daemon has the snapshot, but the stream breaks before the checkout that
/// follows. A write comes in between. jj-daemon goes on with the checkout on
/// the new stream if the attach shows that jjfsd still has all it reported.
#[test]
fn a_checkout_can_follow_a_snapshot_on_the_next_stream() {
    if !can_mount() {
        return;
    }
    let base = Tree::new().file("a.txt", "alpha").file("b.txt", "beta");
    let mut server = Server::new(&base);
    let root = base.load(&server.daemon.fake);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let first = server.runtime.block_on(attach(&mut session));
    assert_eq!(first.root_tree_id, root);
    fs::write(place.mount().join("a.txt"), "edited").unwrap();
    let result = snapshot(&server, &mut session).unwrap();
    assert_eq!(reported(&server, &result).len(), 1);

    session.break_stream();
    fs::write(place.mount().join("b.txt"), "later").unwrap();
    let mut session = server.runtime.block_on(server.daemon.next_session());
    let again = server.runtime.block_on(attach(&mut session));
    assert_eq!(again, first);
    assert_eq!(again.capabilities, ["checkout.keep_paths"]);
    assert!(!server.runtime.block_on(announced(&mut session)));

    let next = with_changes(&server, &base, &result).load(&server.daemon.fake);
    let keep_after = Some(result.snapshot_gen);
    checkout(&server, &mut session, &next, keep_after, &[]).unwrap();
    let text = |name: &str| fs::read_to_string(place.mount().join(name)).unwrap();
    assert_eq!(text("a.txt"), "edited");
    assert_eq!(text("b.txt"), "later");
    let result = snapshot(&server, &mut session).unwrap();
    assert_eq!(result.base_root_tree_id, next);
    let left = reported(&server, &result);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left["b.txt"].0, "later");
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// There was nothing to save at the signal, so the stop waits only for a
/// program that uses the unmounted files. That one writes after jj-daemon went.
#[test]
fn a_write_during_a_stop_is_saved_if_jj_daemon_comes_back() {
    if !can_mount() {
        return;
    }
    let base = Tree::new().file("a.txt", "alpha");
    for comes_back in [true, false] {
        let mut server = Server::new(&base);
        let place = Place::new();
        let mut command = command(&place, &server);
        command.args(["--shutdown-wait", "20"]);
        let mut ours = place.start_command(Which::CoreVfs, &mut command);
        attached(&mut server);
        let dir = fs::File::open(place.mount()).unwrap();
        ours.sigterm();
        until_detached(&place);
        server.daemon.stop();
        let late = format!("/proc/self/fd/{}/late.txt", dir.as_raw_fd());
        if !comes_back {
            // Until it has noticed.
            std::thread::sleep(Duration::from_secs(1));
            fs::write(late, "late").unwrap();
            drop(dir);
            let status = exit_within(&mut ours, SOON);
            let log = place.log();
            assert_eq!(status.code(), Some(3), "{log}");
            let said = log.matches("unmounting with 1 change ").count();
            assert_eq!(said, 1, "{log}");
            server.daemon.restart();
            let ours = start(&place, &server);
            let late = fs::read_to_string(place.mount().join("late.txt"));
            assert_eq!(late.unwrap(), "late");
            kill(ours);
            continue;
        }
        server.daemon.restart();
        let mut session = server.runtime.block_on(server.daemon.next_session());
        server.runtime.block_on(attach(&mut session));
        fs::write(late, "late").unwrap();
        assert!(server.runtime.block_on(announced(&mut session)));
        drop(dir);
        let result = snapshot(&server, &mut session).unwrap();
        assert_eq!(reported(&server, &result)["late.txt"].0, "late");
        let next = with_changes(&server, &base, &result).load(&server.daemon.fake);
        let keep_after = Some(result.snapshot_gen);
        checkout(&server, &mut session, &next, keep_after, &[]).unwrap();
        let status = exit_within(&mut ours, SOON);
        assert_eq!(status.code(), Some(0), "{}", place.log());
    }
}

/// While jj-daemon was away, the user changed the excludes, which alone ignored
/// a new file. The default jjfsd announces nothing then.
#[test]
fn a_file_that_new_excludes_do_not_ignore_is_announced() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let settings = |server: &Server, rules: &str| {
        *server.daemon.fake.settings_default.lock().unwrap() = Some(excluding(rules));
    };
    settings(&server, "my.*\n");
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    server.runtime.block_on(attach(&mut session));
    fs::write(place.mount().join("my.secret"), "key").unwrap();
    let silent = server
        .runtime
        .block_on(async { session.silent_for(Duration::from_secs(1)).await });
    assert!(silent, "an ignored file");

    settings(&server, "*.other\n");
    session.break_stream();
    let mut session = server.runtime.block_on(server.daemon.next_session());
    server.runtime.block_on(attach(&mut session));
    server.runtime.block_on(announced(&mut session));
    let result = snapshot(&server, &mut session).unwrap();
    assert_eq!(reported(&server, &result)["my.secret"].0, "key");
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}
