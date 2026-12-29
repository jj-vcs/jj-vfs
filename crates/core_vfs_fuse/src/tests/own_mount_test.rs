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

//! Whether a mount is ours, from numbers that no kernel here gives.

use std::ffi::OsStr;
use std::fs;
use std::fs::File;
use std::io;
use std::os::fd::AsFd as _;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use rustix::fs::Mode;
use rustix::fs::OFlags;
use rustix::io::Errno;

use super::Abort;
use super::Connection;
use super::Look;
use super::MountId;
use super::OwnMount;
use super::Ran;
use super::UNIQUE_ID;
use super::Whereabouts;
use super::helpers;
use super::is_alone;
use super::places;
use super::run_one_helper;
use super::start_shell;

const OURS: MountId = MountId {
    id: 132,
    device: (0, 95),
    unique: Some(4_294_967_400),
};

#[test]
fn a_mount_that_got_our_old_numbers_is_not_ours() {
    let next = MountId {
        unique: Some(4_294_967_401),
        ..OURS
    };
    assert_eq!(next.is(&OURS), Some(false));
    assert_eq!(OURS.is(&OURS), Some(true));
}

/// Another mount comes to the path between two looks. What is found is one of
/// the two, and never the unique ID of one with the numbers of the other.
#[test]
fn a_mount_that_comes_during_the_look_is_not_mixed_with_ours() {
    let theirs = MountId {
        id: 133,
        device: (0, 96),
        unique: Some(4_294_967_401),
    };
    for comes_after in 0..6 {
        let mut looks = 0;
        let found = MountId::from_looks(|kind| {
            let there = if looks < comes_after { OURS } else { theirs };
            looks += 1;
            let reused = Some(there.id);
            Ok(Look {
                id: if kind == UNIQUE_ID {
                    there.unique
                } else {
                    reused
                },
                device: there.device,
            })
        })
        .unwrap();
        // Three looks at ours are enough.
        let expected = if comes_after < 3 { theirs } else { OURS };
        assert_eq!(found, expected, "after {comes_after} looks");
    }
}

/// The same if it was there before ours, too: ours shows only in the middle.
#[test]
fn a_mount_around_the_middle_look_is_not_mixed_with_ours() {
    let theirs = MountId {
        id: 133,
        device: (0, 96),
        unique: Some(4_294_967_401),
    };
    let mut looks = 0;
    let found = MountId::from_looks(|kind| {
        let there = if looks == 1 { OURS } else { theirs };
        looks += 1;
        Ok(Look {
            id: if kind == UNIQUE_ID {
                there.unique
            } else {
                Some(there.id)
            },
            device: there.device,
        })
    })
    .unwrap();
    assert!(found == OURS || found == theirs, "mixed: {found:?}");
}

#[test]
fn an_older_kernel_tells_only_mounts_with_other_numbers_apart() {
    let old = MountId {
        unique: None,
        ..OURS
    };
    assert_eq!(old.is(&old), None);
    assert_eq!(MountId { id: 133, ..old }.is(&old), Some(false));
    let device = (0, 96);
    assert_eq!(MountId { device, ..old }.is(&old), Some(false));
}

#[test]
fn a_mount_is_found_by_both_numbers_on_one_line() {
    let line = |id, device, path| format!("{id} 42 {device} / {path} rw shared:305 - fuse x rw\n");
    let mut mounts = line(133, "0:95", "/a") + &line(132, "0:96", "/b") + &line(42, "0:132", "/c");
    assert!(places(mounts.as_bytes(), &OURS).is_empty());
    mounts += &line(132, "0:95", r"/with\040blank\134040");
    assert_eq!(
        places(mounts.as_bytes(), &OURS),
        [Path::new(r"/with blank\040")]
    );
}

/// Counts as alive: only a dead FUSE connection reports an error.
fn connection() -> (Arc<OwnedFd>, Connection) {
    Connection::new(File::open("/dev/null").unwrap().as_fd()).unwrap()
}

#[test]
fn a_connection_ends_with_the_one_who_serves_it() {
    let (device, connection) = connection();
    assert!(connection.is_alive());
    assert_eq!(Arc::strong_count(&device), 1);
    drop(device);
    assert!(!connection.is_alive());
}

/// Whether our mount, made at `/ours`, is hidden: `lines` are the paths that
/// have its numbers, and `elsewhere` is what a look at another path says.
fn hidden(lines: &[&str], top: Option<MountId>, elsewhere: impl Fn() -> io::Result<bool>) -> bool {
    let (device, connection) = connection();
    drop(device);
    look_elsewhere(lines, top, connection, elsewhere) == Whereabouts::Hidden
}

fn look_elsewhere(
    lines: &[&str],
    top: Option<MountId>,
    connection: Connection,
    elsewhere: impl Fn() -> io::Result<bool>,
) -> Whereabouts {
    let mounts: String = lines
        .iter()
        .map(|path| format!("132 42 0:95 / {path} rw - fuse x rw\n"))
        .collect();
    let ours = OwnMount {
        path: "/ours".into(),
        id: OURS,
        connection,
    };
    ours.elsewhere(mounts.as_bytes(), top, |path| {
        assert_ne!(path, Path::new("/ours"), "that one is covered");
        elsewhere()
    })
}

#[test]
fn a_mount_is_hidden_by_another_at_its_path_or_by_a_move() {
    let above = Some(MountId { id: 133, ..OURS });
    let not_asked = || panic!("nothing to ask");
    assert!(hidden(&["/ours"], above, not_asked));
    assert!(!hidden(&[], above, not_asked));
    assert!(!hidden(&[], None, not_asked));
    for moved in [true, false] {
        assert_eq!(hidden(&["/a", "/b"], None, || Ok(moved)), moved);
        assert_eq!(hidden(&["/a", "/b"], above, || Ok(moved)), moved);
    }
}

/// The line is that of the mount on top then, and not ours below it.
#[test]
fn a_mount_that_got_our_number_at_our_path_does_not_hide_ours() {
    let next = MountId {
        unique: Some(4_294_967_401),
        ..OURS
    };
    assert!(!hidden(&["/ours"], Some(next), || panic!("nothing to ask")));
}

#[test]
fn a_mount_elsewhere_that_cannot_be_looked_at_is_not_ours() {
    for errno in [libc::EACCES, libc::ENOENT] {
        let elsewhere = || Err(io::Error::from_raw_os_error(errno));
        assert!(!hidden(&["/a"], None, elsewhere), "{errno}");
    }
}

/// Its numbers are ours alone while our connection lives. After that nobody can
/// tell whose it is, and that is not the same as gone.
#[test]
fn a_mount_elsewhere_that_cannot_be_looked_at_is_ours_or_unknown() {
    for errno in [libc::EACCES, libc::ENOENT] {
        let look = |lines: &[&str], connection| {
            let elsewhere = || Err(io::Error::from_raw_os_error(errno));
            look_elsewhere(lines, None, connection, elsewhere)
        };
        let (device, connection) = connection();
        assert_eq!(look(&["/a"], connection.clone()), Whereabouts::Hidden);
        assert_eq!(look(&[], connection.clone()), Whereabouts::Gone);
        drop(device);
        assert_eq!(look(&["/a"], connection.clone()), Whereabouts::Unknown);
        // It is known that this one is ours.
        assert_eq!(look(&["/a", "/ours"], connection), Whereabouts::Hidden);
    }
}

#[test]
fn the_unmount_helper_is_looked_for_where_fuser_looks() {
    let chosen = helpers(Some("/opt/fusermount3".into()));
    assert_eq!(chosen, [OsStr::new("/opt/fusermount3")]);
    let known = helpers(None);
    assert_eq!(known[..2], ["fusermount3", "fusermount"]);
    assert_eq!(known.len(), 8);
    assert!(known.contains(&"/bin/fusermount3".into()));
}

/// None of these commands unmounts anything. `false` tells whether it ran.
#[test]
fn a_helper_runs_only_for_our_mount_and_before_the_deadline() {
    let soon = Instant::now() + Duration::from_secs(10);
    let run =
        |name: &str, mount: &OwnMount, deadline| run_one_helper(OsStr::new(name), mount, deadline);
    let (_device, connection) = connection();
    let ours = OwnMount::new("/proc".into(), connection).unwrap();
    assert!(matches!(run("true", &ours, soon), Ok(Ran::Done)));
    let missing = run("/no/such/helper", &ours, soon);
    assert!(
        matches!(missing, Ok(Ran::NotThere)),
        "the next one is tried"
    );
    let no_program = run("/dev/null", &ours, soon);
    assert!(
        matches!(no_program, Ok(Ran::NotThere)),
        "what cannot be run is passed over, too"
    );
    let failed = run("false", &ours, soon).unwrap_err();
    assert_eq!(failed.kind(), io::ErrorKind::Other);

    let late = run("/no/such/helper", &ours, Instant::now()).unwrap_err();
    assert_eq!(late.kind(), io::ErrorKind::TimedOut);
    let gone = OwnMount {
        // No mount of this machine may have them, wherever it is.
        id: MountId {
            id: u64::MAX,
            device: (u32::MAX, u32::MAX),
            unique: None,
        },
        ..ours.clone()
    };
    run("false", &gone, soon).unwrap();
}

/// Not even for a moment: someone else's mount could be at the path.
#[test]
fn a_helper_that_comes_too_late_does_not_start() {
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("helper");
    // Written by another process. If this one had it open for writing, a child
    // of another test could keep it so, and nobody could run it.
    let written = Command::new("/bin/sh")
        .args([
            "-c",
            r#"printf '#!/bin/sh\n: > "$0.ran"\n' > "$0" && chmod +x "$0""#,
        ])
        .arg(&helper)
        .status()
        .unwrap();
    assert!(written.success());
    let ran = dir.path().join("helper.ran");
    let (_device, connection) = connection();
    let ours = OwnMount::new("/proc".into(), connection).unwrap();
    // The kill at the deadline can hide a start, but not all of them.
    for _ in 0..50 {
        let late = run_one_helper(helper.as_os_str(), &ours, Instant::now()).unwrap_err();
        assert_eq!(late.kind(), io::ErrorKind::TimedOut);
        assert!(!ran.exists(), "it ran after the deadline");
    }
    let soon = Instant::now() + Duration::from_secs(10);
    run_one_helper(helper.as_os_str(), &ours, soon).unwrap();
    assert!(
        ran.exists(),
        "it leaves no mark, so this test shows nothing"
    );
}

#[test]
fn a_missing_shell_is_named() {
    let shell = "/no/such/shell";
    let error = start_shell(shell, OsStr::new("true"), Path::new("/")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(error.to_string().contains(shell), "{error}");
}

#[test]
fn what_is_found_at_the_setup_is_ours_only_with_the_number_of_our_connection() {
    let mounts =
        || Ok(b"7 42 0:96 / /a rw - fuse x rw\n132 42 0:95 / /b rw - fuse x rw\n".to_vec());
    let not_asked = || panic!("nothing to look up");
    let ours = OURS.device;
    assert_eq!(OURS.or_ours(Some(ours), true, not_asked).unwrap(), OURS);
    // An older kernel does not say.
    assert_eq!(OURS.or_ours(None, true, not_asked).unwrap(), OURS);
    // Our number may be someone else's by now.
    let doubtful = MountId {
        unique: None,
        ..OURS
    };
    assert_eq!(
        OURS.or_ours(Some(ours), false, not_asked).unwrap(),
        doubtful
    );
    let theirs = MountId {
        id: 7,
        device: (0, 96),
        unique: Some(4_294_967_401),
    };
    assert_eq!(theirs.or_ours(Some(ours), true, mounts).unwrap(), doubtful);
    let gone = theirs.or_ours(Some((0, 97)), true, mounts).unwrap();
    assert_eq!(theirs.is(&gone), Some(false));
    assert!(places(&mounts().unwrap(), &gone).is_empty());
}

/// Never answers anything after the handshake.
struct Silent;

impl fuser::Filesystem for Silent {}

/// All looks go to the mount that was opened, whatever comes to its path
/// meanwhile. Without a descriptor they go to the path.
#[test]
fn a_mount_is_asked_through_the_descriptor_that_pins_it() {
    // A dead mount of this test may get the numbers those tests look for.
    let _alone = super::on_an_older_kernel::alone();
    let pin = |path: &Path| {
        let how = OFlags::PATH | OFlags::CLOEXEC;
        rustix::fs::open(path, how, Mode::empty())
    };
    if !Path::new("/dev/fuse").exists() {
        assert!(std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"));
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonicalize().unwrap();
    let below = MountId::at(&path).unwrap();
    let pinned = pin(&path);
    let _session = fuser::Session::new(Silent, &path, &fuser::Config::default()).unwrap();
    let above = MountId::at(&path).unwrap();
    assert_ne!(above, below);
    assert_eq!(MountId::of_pinned(&path, pinned).unwrap(), below);
    for none_free in [Errno::MFILE, Errno::NFILE] {
        let found = MountId::of_pinned(&path, Err(none_free)).unwrap();
        assert_eq!(found, above, "{none_free}");
    }
    let gone = MountId::of_pinned(&path, Err(Errno::NOENT)).unwrap_err();
    assert_eq!(gone.kind(), io::ErrorKind::NotFound);
}

/// Someone gets between our mount and the look at whose it is. A parent
/// directory that moves takes a mount along, so this needs no privileges.
#[test]
fn a_mount_that_took_the_place_of_ours_during_the_setup_is_not_ours() {
    // A dead mount of this test may get the numbers those tests look for.
    let _alone = super::on_an_older_kernel::alone();
    if !Path::new("/dev/fuse").exists() {
        assert!(std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"));
        return;
    }
    let mount = |path: &Path| {
        let session = fuser::Session::new(Silent, path, &fuser::Config::default()).unwrap();
        let (device, connection) = Connection::new(session.as_fd()).unwrap();
        (session, device, connection)
    };
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let (parent, moved) = (dir.join("parent"), dir.join("moved"));
    let path = parent.join("mnt");
    fs::create_dir_all(&path).unwrap();
    let (ours, _device, connection) = mount(&path);
    if connection.device_number().is_none() {
        eprintln!("skipping: this kernel does not name the connection of a descriptor");
        return;
    }
    // Keeps ours alive once it left the tree, and asks it nothing.
    let user = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(&path)
        .unwrap();
    fs::rename(&parent, &moved).unwrap();
    fs::create_dir_all(&path).unwrap();
    let theirs = mount(&path);

    let elsewhere = OwnMount::new(path.clone(), connection.clone()).unwrap();
    let hidden = elsewhere.is_on_top().unwrap_err();
    assert!(hidden.to_string().contains("covers it"), "{hidden}");

    unmount(&moved.join("mnt"));
    let gone = OwnMount::new(path.clone(), connection.clone()).unwrap();
    assert!(connection.is_alive());
    assert!(!gone.is_on_top().unwrap());

    drop(user);
    drop(theirs);
    drop(ours);
}

fn unmount(path: &Path) {
    let status = Command::new("fusermount3").arg("-uz").arg(path).status();
    assert!(status.unwrap().success());
}

/// Without the number of our connection, the one found at the path may be that
/// of a mount which came right after ours.
#[test]
fn only_a_mount_that_is_alone_at_its_path_is_aborted() {
    let ours = "42 29 0:95 / /ours rw - fuse x rw\n";
    let theirs = "43 42 0:96 / /ours rw - fuse x rw\n";
    let beside = "44 29 0:97 / /other rw - fuse x rw\n";
    let bound = "45 29 0:95 / /bound rw - fuse x rw\n";
    // The directory can be a mount point of its own, below ours.
    let disk = "41 29 259:3 /home/x /ours rw,relatime shared:1 - ext4 /dev/x rw\n";
    let memory = "41 29 0:50 / /ours rw - tmpfs fuse rw\n";
    let typed = "41 29 0:94 / /ours rw - fuse.x x rw\n";
    for (mounts, expected) in [
        (vec![ours], true),
        (vec![beside, ours], true),
        (vec![ours, bound], true),
        (vec![disk, ours], true),
        (vec![memory, ours], true),
        (vec![typed, ours], false),
        (vec![disk, ours, theirs], false),
        (vec![ours, theirs], false),
        (vec![theirs, ours], false),
        (vec![beside], false),
        (vec![], false),
    ] {
        let mounts = mounts.concat();
        let alone = is_alone(mounts.as_bytes(), (0, 95));
        assert_eq!(alone, expected, "{mounts}");
    }
    let (_device, connection) = connection();
    let uncertain = Abort {
        // No connection has it.
        number: u32::MAX,
        is_certain: false,
        connection,
    };
    assert!(uncertain.connection.is_alive());
    let refused = uncertain.abort().unwrap_err();
    assert!(refused.to_string().contains("several"), "{refused}");
    assert!(
        !uncertain
            .path()
            .display()
            .to_string()
            .contains(&u32::MAX.to_string())
    );
}
