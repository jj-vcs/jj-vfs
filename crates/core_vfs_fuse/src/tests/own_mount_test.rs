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
use std::fs::File;
use std::io;
use std::os::fd::AsFd as _;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use super::Connection;
use super::MountId;
use super::OwnMount;
use super::Ran;
use super::helpers;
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
    let mounts: String = lines
        .iter()
        .map(|path| format!("132 42 0:95 / {path} rw - fuse x rw\n"))
        .collect();
    let ours = OwnMount {
        path: "/ours".into(),
        id: OURS,
        // Not asked: these numbers tell mounts apart.
        connection: connection().1,
    };
    ours.is_hidden(mounts.as_bytes(), top, |path| {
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
