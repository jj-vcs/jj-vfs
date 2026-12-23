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

//! Differences between the two binaries that no other test shows on both. Each
//! has a row in `docs/jjfsd-differences.md`: one that goes from here goes from
//! there, too.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

use rustix::fs::AtFlags;
use rustix::fs::CWD;
use rustix::fs::FileType;
use rustix::fs::Mode;
use rustix::fs::StatxFlags;

use crate::checkouts::checkout;
use crate::checkouts::start_which;
use crate::fixture::workspace_tree;
use crate::snapshots::attached;
use crate::snapshots::snapshot;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::writing::kill;

const BOTH: [Which; 2] = [Which::Legacy, Which::CoreVfs];

/// Row A3. The default jjfsd makes the new directory with the checkout only if
/// its parent has been read before. The file in it has the time of the first
/// look on both.
#[test]
fn a_directory_that_a_checkout_brings_has_the_time_of_the_first_look() {
    if !can_mount() {
        return;
    }
    for which in BOTH {
        let mut server = Server::new(&workspace_tree());
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        assert!(fs::read_dir(place.mount()).unwrap().count() > 0);
        let next = workspace_tree().file("lib/new", "new");
        let root = next.load(&server.daemon.fake);
        checkout(&server, &mut session, &root, None, &[]).unwrap();
        // The clock of the disk is coarse, so there is time on both sides.
        std::thread::sleep(Duration::from_millis(100));
        let between = SystemTime::now();
        std::thread::sleep(Duration::from_millis(100));
        let time = |name: &str| fs::metadata(place.mount().join(name)).unwrap().modified();
        let first = time("lib").unwrap();
        assert_eq!(first > between, which == Which::CoreVfs, "{which:?}");
        assert!(time("lib/new").unwrap() > between, "{which:?}");
        assert_eq!(time("lib").unwrap(), first, "{which:?}");
        kill(jjfsd);
    }
}

fn make(path: &Path, kind: FileType) -> io::Result<()> {
    rustix::fs::mknodat(CWD, path, kind, Mode::RUSR | Mode::WUSR, 0).map_err(io::Error::from)
}

/// Row N4.
#[test]
fn neither_makes_a_fifo_or_a_socket_and_the_errors_differ() {
    if !can_mount() {
        return;
    }
    for (which, expected) in BOTH.into_iter().zip([libc::EPERM, libc::EOPNOTSUPP]) {
        let server = Server::new(&workspace_tree());
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        for kind in [FileType::Fifo, FileType::Socket] {
            let path = place.mount().join("special");
            let error = make(&path, kind).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(expected), "{which:?} {kind:?}");
            assert!(!path.exists(), "{which:?} {kind:?}");
        }
        kill(jjfsd);
    }
}

/// Row N5.
#[test]
fn neither_moves_a_directory_over_the_marker_and_the_errors_differ() {
    if !can_mount() {
        return;
    }
    for (which, expected) in BOTH.into_iter().zip([libc::ENOTEMPTY, libc::EPERM]) {
        let server = Server::new(&workspace_tree());
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        let at = |name: &str| place.mount().join(name);
        fs::create_dir(at("made")).unwrap();
        let error = fs::rename(at("made"), at(".jj")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(expected), "{which:?}");
        assert!(at("made").is_dir() && at(".jj/repo").is_dir(), "{which:?}");
        kill(jjfsd);
    }
}

/// Row A6.
#[test]
fn only_the_default_jjfsd_shows_the_marker_as_from_1970() {
    if !can_mount() {
        return;
    }
    for which in BOTH {
        let before = SystemTime::now() - Duration::from_secs(1);
        let server = Server::new(&workspace_tree());
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        let marker = place.mount().join(".jj");
        let shown = fs::metadata(&marker).unwrap();
        match which {
            Which::Legacy => assert_eq!((shown.mtime(), shown.ctime()), (0, 0)),
            Which::CoreVfs => assert!(shown.modified().unwrap() > before),
        }
        let below = fs::metadata(marker.join("repo")).unwrap();
        assert!(below.modified().unwrap() > before, "{which:?}");
        kill(jjfsd);
    }
}

/// Row C11.
#[test]
fn a_new_file_moved_over_an_ignored_one_is_there_after_a_kill_only_with_ours() {
    if !can_mount() {
        return;
    }
    for which in BOTH {
        let server = Server::new(&workspace_tree());
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        let at = |name: &str| place.mount().join(name);
        fs::write(at("t.env"), "old").unwrap();
        fs::write(at("v.txt"), "new").unwrap();
        fs::rename(at("v.txt"), at("t.env")).unwrap();
        kill(jjfsd);
        let jjfsd = start_which(which, &place, &server);
        let content = fs::read(at("t.env")).ok();
        let expected = (which == Which::CoreVfs).then(|| b"new".to_vec());
        assert_eq!(content, expected, "{which:?}");
        assert!(!at("v.txt").exists(), "{which:?}");
        kill(jjfsd);
    }
}

/// The modification time and the ctime, asked from jjfsd and not from what the
/// kernel keeps.
fn times(path: &Path) -> [(i64, u32); 2] {
    let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_FORCE_SYNC;
    let it = rustix::fs::statx(CWD, path, flags, StatxFlags::BASIC_STATS).unwrap();
    [it.stx_mtime, it.stx_ctime].map(|time| (time.tv_sec, time.tv_nsec))
}

/// Row A1. What was renamed to an ignored name, and which of its two times the
/// next snapshot of the default jjfsd moves forward. A rename alone moves none.
#[test]
fn a_snapshot_after_a_rename_to_an_ignored_name_moves_times_only_with_the_default() {
    if !can_mount() {
        return;
    }
    let cases = [
        ("a.txt", "as committed", [true, true]),
        ("empty", "new, never written", [true, true]),
        ("src/main.rs", "a mode not recorded", [true, false]),
        ("src/deep/x", "a mode recorded", [true, false]),
        ("src/lib.rs", "edited", [false, false]),
        ("written", "new", [false, false]),
        ("link", "a symlink as committed", [false, false]),
        ("made-link", "a new symlink", [false, false]),
        ("made", "a new directory", [false, false]),
    ];
    for which in BOTH {
        let mut server = Server::new(&workspace_tree());
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        let at = |name: &str| place.mount().join(name);
        fs::File::create_new(at("empty")).unwrap();
        let modes = [("src/main.rs", 0o600), ("src/deep/x", 0o755)];
        for (name, _) in modes {
            times(&at(name));
        }
        // The clock of the disk is coarse, here and below.
        std::thread::sleep(Duration::from_millis(100));
        for (name, mode) in modes {
            fs::set_permissions(at(name), fs::Permissions::from_mode(mode)).unwrap();
        }
        fs::write(at("src/lib.rs"), "edited").unwrap();
        fs::write(at("written"), "new").unwrap();
        symlink("a.txt", at("made-link")).unwrap();
        fs::create_dir(at("made")).unwrap();
        let before = cases.map(|(name, ..)| times(&at(name)));
        std::thread::sleep(Duration::from_millis(100));
        let renamed = |n: usize| at(&format!("{n}.env"));
        for (n, (name, ..)) in cases.iter().enumerate() {
            fs::rename(at(name), renamed(n)).unwrap();
        }
        let now: [_; 9] = std::array::from_fn(|n| times(&renamed(n)));
        assert_eq!(now, before, "{which:?}");
        std::thread::sleep(Duration::from_millis(100));
        snapshot(&server, &mut session).unwrap();
        for (n, (name, what, moves)) in cases.iter().enumerate() {
            let after = times(&renamed(n));
            let expected = moves.map(|moves| moves && which == Which::Legacy);
            let moved = [0, 1].map(|time| after[time] > before[n][time]);
            assert_eq!(moved, expected, "{which:?} {name} ({what})");
        }
        kill(jjfsd);
    }
}
