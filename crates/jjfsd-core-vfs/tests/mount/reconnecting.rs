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

use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;

use crate::fixture::Tree;
use crate::grpc_common::SettingsReply;
use crate::jjfsd_guard::Jjfsd;
use crate::snapshots::attached;
use crate::stopping::SOON;
use crate::stopping::until_detached;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::can_mount;
use crate::subject::exit_within;
use crate::subject::mounted_source;
use crate::subject::stop_and_hear_of;
use crate::writable::attach_announces;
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
        let silent = session.silent_for(Duration::from_secs(10)).await;
        assert!(!silent, "the write was not announced");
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
