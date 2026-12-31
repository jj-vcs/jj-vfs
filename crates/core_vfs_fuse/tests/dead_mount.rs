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

//! What is left of a mount whose connection the kernel aborted: nothing of
//! ours, and everything of others.
//!
//! These tests also run among the unit tests of the crate, where it does not
//! see the IDs of Linux 6.8 (see `own_mount.rs`).

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

pub(crate) mod common;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use common::FlatFs;
use common::MountPoint;
use common::PATIENCE;
use common::User;
use common::abort;
use common::abort_connection;
use common::can_mount;
use common::config;
use common::fusermount;
use common::mount_entry;
use common::read_direct;
use core_vfs_fuse::Detached;
use core_vfs_fuse::Session;
use core_vfs_fuse::TransportError;

/// The numbers of a mount go to the next one, wherever that is. So each test
/// runs alone, or it would find the mounts of another. nextest runs each test
/// in its own process, so `.config/nextest.toml` runs each test of the
/// unit-test copy with no other test beside it.
pub(crate) fn alone() -> MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Mount ID and device number.
fn numbers(path: &Path) -> (String, String) {
    let entry = mount_entry(path).unwrap();
    let fields: Vec<_> = entry.split(' ').collect();
    (fields[0].to_owned(), fields[2].to_owned())
}

fn mount(at: &MountPoint) -> (Arc<FlatFs>, Session) {
    let fs = Arc::new(FlatFs::new(at.owner, ["file".to_owned()]).uncached());
    let session = fs.mount(at, &config(1));
    // Not before the kernel and the session agreed on the protocol.
    assert_eq!(read_direct(&at.path.join("file")).unwrap(), b"hello");
    (fs, session)
}

/// Ends a session in some way, but fails the test instead of waiting forever.
fn end(
    session: Session,
    how: impl FnOnce(Session) -> Result<(), TransportError> + Send + 'static,
) -> Result<(), TransportError> {
    let (done, ended) = mpsc::channel();
    thread::spawn(move || done.send(how(session)));
    ended.recv_timeout(PATIENCE).unwrap()
}

#[test]
fn an_aborted_connection_leaves_no_mount() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    type End = fn(Session) -> Result<(), TransportError>;
    let ends: [(&str, End); 3] = [
        ("unmount", Session::unmount),
        ("join", Session::join),
        ("drop", |session| {
            drop(session);
            Ok(())
        }),
    ];
    for (name, how) in ends {
        let at = MountPoint::new();
        let (_fs, session) = mount(&at);
        abort_connection(&at.path);
        end(session, how).unwrap();
        assert_eq!(mount_entry(&at.path), None, "{name}");
        assert_eq!(fs::read_dir(&at.path).unwrap().count(), 0, "{name}");
    }
}

#[test]
fn an_unmount_from_outside_after_an_abort_is_no_error() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    let at = MountPoint::new();
    let (_fs, session) = mount(&at);
    abort_connection(&at.path);
    fusermount("-uz", &at.path);
    end(session, Session::unmount).unwrap();
}

/// The kernel gives a new mount the numbers of one that is gone.
#[test]
fn a_mount_of_someone_else_at_the_same_place_stays() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    let at = MountPoint::new();
    let (_first, session) = mount(&at);
    let before = numbers(&at.path);
    abort_connection(&at.path);
    fusermount("-uz", &at.path);
    let (_second, other) = mount(&at);
    let after = numbers(&at.path);
    eprintln!("mount ID and device: {before:?}, then {after:?}");

    end(session, Session::unmount).unwrap();
    assert_eq!(numbers(&at.path), after);
    assert_eq!(read_direct(&at.path.join("file")).unwrap(), b"hello");
    end(other, Session::unmount).unwrap();
    assert_eq!(mount_entry(&at.path), None);
}

#[test]
fn a_process_inside_does_not_keep_a_dead_mount() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    let at = MountPoint::new();
    let (_fs, session) = mount(&at);
    let _inside = User::inside(&at.path);
    abort_connection(&at.path);
    end(session, Session::unmount).unwrap();
    assert_eq!(mount_entry(&at.path), None);
}

/// Runs one of these tests as root of a new user and mount namespace. What it
/// mounts there stays there.
fn in_a_namespace(test: &str) {
    let unshare = |program: &OsStr| {
        let mut command = Command::new("unshare");
        command.args(["--user", "--map-root-user", "--mount"]);
        // The namespace gets a copy of every mount on the machine. As a slave
        // it lets go of one that is unmounted outside. A private copy would
        // keep the connection of a file system that somebody else stops
        // meanwhile.
        command.args(["--propagation", "slave", "--"]);
        command.arg(program);
        command
    };
    let allowed = unshare(OsStr::new("true")).status();
    if !allowed.is_ok_and(|status| status.success()) {
        assert!(
            std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"),
            "JJ_VFS_REQUIRE_E2E=1 but {test} cannot run: neither root nor allowed to make a user \
             namespace"
        );
        eprintln!("skipping {test}: neither root nor allowed to make a user namespace");
        return;
    }
    // The name of the crate is not part of the name of a test.
    let module = module_path!()
        .split_once("::")
        .map_or("", |(_, module)| module);
    let name = format!("{module}::{test}");
    let ran = unshare(std::env::current_exe().unwrap().as_os_str())
        .args(["--exact", name.trim_start_matches("::"), "--nocapture"])
        .env("IN_A_NAMESPACE", "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stdout) + String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success() && said.contains("1 passed"), "{said}");
}

/// Our own unmount is proof enough that the mount is gone.
#[test]
fn a_clean_unmount_without_proc_is_no_error() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    let at = MountPoint::new();
    if at.owner.0 != 0 {
        return in_a_namespace("a_clean_unmount_without_proc_is_no_error");
    }
    if std::env::var_os("IN_A_NAMESPACE").is_none() {
        // The next step would hide `/proc` from the whole machine.
        eprintln!("skipping: this needs a mount namespace of its own");
        return;
    }
    let (_fs, session) = mount(&at);
    let hidden = Command::new("mount")
        .args(["-t", "tmpfs", "none", "/proc"])
        .status()
        .unwrap();
    assert!(hidden.success());
    end(session, Session::unmount).unwrap();
    assert_eq!(fs::read_dir(&at.path).unwrap().count(), 0);
}

/// Whoever mounted over ours has to go first, and the caller has to know.
/// `fusermount3` refuses to mount on a FUSE file system, so this takes root, or
/// a namespace of its own.
#[test]
fn a_dead_mount_that_cannot_be_removed_is_reported() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    let at = MountPoint::new();
    if at.owner.0 != 0 {
        return in_a_namespace("a_dead_mount_that_cannot_be_removed_is_reported");
    }
    let (_below, session) = mount(&at);
    let below = mount_entry(&at.path).unwrap();
    let connection = fs::metadata(&at.path).unwrap().dev();
    let (_above, other) = mount(&at);
    abort(connection);
    let error = end(session, Session::unmount).unwrap_err();
    assert!(
        matches!(&error, TransportError::LeftBehind { path, .. } if *path == at.path),
        "{error}"
    );
    assert!(error.to_string().contains(at.path.to_str().unwrap()));
    assert_eq!(read_direct(&at.path.join("file")).unwrap(), b"hello");
    end(other, Session::unmount).unwrap();
    assert_eq!(mount_entry(&at.path), Some(below));
    fusermount("-uz", &at.path);
}

/// The path that the session knows leads nowhere then.
#[test]
fn a_dead_mount_that_moved_is_reported() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    let at = MountPoint::new();
    let parent = at.path.join("..").canonicalize().unwrap();
    let (_fs, session) = mount(&at);
    abort_connection(&at.path);
    let moved = parent.with_extension("moved");
    fs::rename(&parent, &moved).unwrap();
    let error = end(session, Session::unmount).unwrap_err();
    fs::rename(&moved, &parent).unwrap();
    assert!(
        matches!(&error, TransportError::LeftBehind { .. }),
        "{error}"
    );
    fusermount("-uz", &at.path);
}

/// Someone detached our mount while it was in use, and mounted another in its
/// place. Ours still has to be waited for, and theirs is none of our business.
#[test]
fn a_stop_leaves_a_mount_that_replaced_a_live_one() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    let ends: [fn(Session); 2] = [|session| session.unmount().unwrap(), drop];
    for how in ends {
        let at = MountPoint::new();
        let (_first, session) = mount(&at);
        let user = User::inside(&at.path);
        fusermount("-uz", &at.path);
        let (_second, other) = mount(&at);
        let theirs = mount_entry(&at.path);
        let stop = thread::spawn(move || how(session));
        thread::sleep(Duration::from_millis(200));
        assert_eq!(mount_entry(&at.path), theirs);
        assert!(!stop.is_finished());
        drop(user);
        stop.join().unwrap();
        assert_eq!(mount_entry(&at.path), theirs);
        assert_eq!(read_direct(&at.path.join("file")).unwrap(), b"hello");
        end(other, Session::unmount).unwrap();
    }
}

/// The first half of a stop does not wait for programs. It says that the mount
/// is gone, and the second half leaves alone whatever took its place.
#[test]
fn a_detach_says_that_the_mount_is_gone_while_it_is_in_use() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    let at = MountPoint::new();
    let (_first, mut session) = mount(&at);
    let user = User::inside(&at.path);
    let (done, detached) = mpsc::channel();
    thread::spawn(move || {
        let gone = session.detach();
        done.send((gone, session)).unwrap();
    });
    let (gone, mut session) = detached.recv_timeout(PATIENCE).unwrap();
    assert_eq!(gone.unwrap(), Detached::Gone);
    assert_eq!(mount_entry(&at.path), None);

    let (_second, other) = mount(&at);
    let theirs = mount_entry(&at.path);
    assert_eq!(session.detach().unwrap(), Detached::Gone, "still");
    drop(user);
    end(session, Session::join).unwrap();
    assert_eq!(mount_entry(&at.path), theirs);
    assert_eq!(read_direct(&at.path.join("file")).unwrap(), b"hello");
    end(other, Session::unmount).unwrap();
}

/// Ours is in the tree, but at a place that nobody can look at. While it lives
/// its numbers are ours alone, so it is not taken for gone, nor waited for.
#[test]
fn a_live_mount_that_cannot_be_looked_at_is_not_gone() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    let at = MountPoint::new();
    if at.owner.0 != 0 {
        return in_a_namespace("a_live_mount_that_cannot_be_looked_at_is_not_gone");
    }
    let parent = at.path.join("..").canonicalize().unwrap();
    let moved = parent.with_extension("moved");
    let empty = MountPoint::new();
    let (_fs, mut session) = mount(&at);
    fs::rename(&parent, &moved).unwrap();
    let cover = Command::new("mount")
        .arg("--bind")
        .args([&empty.path, &moved])
        .status();
    assert!(cover.unwrap().success());
    let hidden = session.detach();
    let uncovered = Command::new("umount").arg(&moved).status();
    assert!(uncovered.unwrap().success());
    fs::rename(&moved, &parent).unwrap();
    assert!(
        matches!(&hidden, Err(TransportError::LeftBehind { .. })),
        "{hidden:?}"
    );
    // The session goes on, and one that can be seen can be unmounted.
    assert_eq!(read_direct(&at.path.join("file")).unwrap(), b"hello");
    assert_eq!(session.detach().unwrap(), Detached::Gone);
    end(session, Session::join).unwrap();
    assert_eq!(mount_entry(&at.path), None);
}

/// Stops a session whose mount is gone, and whose numbers went to a mount of
/// someone else at another path. `parent_mode` is that of the directory there.
fn stop_after_the_numbers_went_elsewhere(parent_mode: u32) {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    // Every wait for the end of a connection, in all rounds together.
    let deadline = Instant::now() + PATIENCE;
    // Other programs mount, too, and may get the numbers first.
    for _ in 0..50 {
        let (at, theirs) = (MountPoint::new(), MountPoint::new());
        let (_first, session) = mount(&at);
        let before = numbers(&at.path);
        // The numbers are free once the kernel has let go of the connection,
        // which may wait for a program that looks at the mount. Its entry
        // here goes then. Another connection may get the same number, but
        // its entry is a new one, with another inode.
        let minor = before.1.split(':').nth(1).unwrap();
        let connection = format!("/sys/fs/fuse/connections/{minor}");
        let ours = match fs::metadata(&connection) {
            Ok(entry) => entry.ino(),
            Err(error) => panic!("{connection}: {error}: is fusectl mounted?"),
        };
        fusermount("-uz", &at.path);
        // Gone, or another connection's entry; any other error fails.
        let gone = || match fs::metadata(&connection) {
            Ok(entry) => entry.ino() != ours,
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => panic!("{connection}: {error}"),
        };
        while !gone() {
            assert!(
                Instant::now() < deadline,
                "waited in vain for the end of a connection"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let (_second, other) = mount(&theirs);
        let reused = numbers(&theirs.path) == before;
        let parent = theirs.path.parent().unwrap();
        let set = |mode| fs::set_permissions(parent, fs::Permissions::from_mode(mode)).unwrap();
        set(parent_mode);
        let ended = end(session, Session::unmount);
        set(0o700);
        // If theirs did not get the numbers, a mount of another program may
        // have them. If that one is dead, ours may hide behind it, and the
        // stop rightly says so (see `own_mount.rs`). Only a round in which
        // theirs got them is the case under test.
        if reused {
            ended.unwrap();
        } else {
            assert!(
                matches!(ended, Ok(()) | Err(TransportError::LeftBehind { .. })),
                "{ended:?}"
            );
        }
        assert!(mount_entry(&theirs.path).is_some(), "theirs is gone");
        end(other, Session::unmount).unwrap();
        if reused {
            return;
        }
    }
    panic!("the kernel never gave the numbers to the next mount");
}

/// Our mount is gone, and its numbers went to one at a path that we may not
/// look at, such as another user's. Nothing of ours is left behind.
#[test]
fn a_hidden_mount_of_someone_else_with_our_old_numbers_is_no_error() {
    stop_after_the_numbers_went_elsewhere(0o000);
}

#[test]
fn a_mount_of_someone_else_elsewhere_with_our_old_numbers_is_no_error() {
    stop_after_the_numbers_went_elsewhere(0o700);
}

/// Someone unmounts at the same moment. The mount is gone, so that is no
/// error, and the program that still uses it is waited for all the same.
#[test]
fn a_stop_that_loses_the_race_against_an_unmount_from_outside_still_waits() {
    if !can_mount() {
        return;
    }
    let _alone = alone();
    for round in 0..150 {
        let at = MountPoint::new();
        let (_fs, session) = mount(&at);
        let user = User::of(&at.path.join("file"));
        let path = at.path.clone();
        let outside = thread::spawn(move || {
            thread::sleep(Duration::from_micros(round * 40));
            Command::new("fusermount3")
                .arg("-uz")
                .arg(path)
                .stderr(Stdio::null())
                .status()
        });
        let (done, ended) = mpsc::channel();
        thread::spawn(move || done.send(session.unmount().map_err(|error| error.to_string())));
        let early = ended.recv_timeout(Duration::from_millis(60));
        outside.join().unwrap().unwrap();
        drop(user);
        assert_eq!(mount_entry(&at.path), None);
        assert_eq!(early, Err(mpsc::RecvTimeoutError::Timeout), "round {round}");
        ended.recv_timeout(PATIENCE).unwrap().unwrap();
    }
}
