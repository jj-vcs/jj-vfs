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

use jjfsd_proto::v1alpha::ChangedEntry;
use jjfsd_proto::v1alpha::changed_entry::Kind;
use rustix::fs::AtFlags;
use rustix::fs::CWD;
use rustix::fs::FileType;
use rustix::fs::Mode;
use rustix::fs::StatxFlags;

use crate::checkouts::checkout;
use crate::checkouts::start_which;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::lent::is_lent;
use crate::lent::lending;
use crate::lent::may_lend;
use crate::snapshots::attached;
use crate::snapshots::snapshot;
use crate::state_directory::lost_bytes;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::connection_setting;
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

/// Row S7. An editor saves by a rename. A kill comes before any snapshot has
/// taken that, and again after one has. The default has the committed file at
/// the old name by then, so it is asked once.
#[test]
fn a_save_by_rename_below_a_directory_moved_to_an_ignored_name_is_a_change_only_with_ours() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new()
        .file(".gitignore", "*.env\n")
        .file("src/lib.rs", "lib");
    for which in BOTH {
        let mut server = Server::new(&tree);
        let place = Place::new();
        let at = |name: &str| place.mount().join(name);
        let mut jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        fs::rename(at("src"), at("g.env")).unwrap();
        snapshot(&server, &mut session).unwrap();
        fs::write(at("g.env/tmp"), "saved").unwrap();
        fs::rename(at("g.env/tmp"), at("g.env/lib.rs")).unwrap();
        if which == Which::Legacy {
            let entries = snapshot(&server, &mut session).unwrap().entries;
            let is_deleted = |entry: &ChangedEntry| {
                entry.repo_path == "g.env/lib.rs" && matches!(entry.kind, Some(Kind::Deleted(_)))
            };
            assert!(entries.iter().any(is_deleted), "{entries:?}");
            assert_eq!(fs::read(at("g.env/lib.rs")).unwrap(), b"saved");
            kill(jjfsd);
            continue;
        }
        for _ in 0..2 {
            kill(jjfsd);
            jjfsd = start_which(which, &place, &server);
            session = attached(&mut server);
            assert_eq!(fs::read(at("g.env/lib.rs")).unwrap(), b"saved");
            let entries = snapshot(&server, &mut session).unwrap().entries;
            let is_file = |entry: &ChangedEntry| {
                entry.repo_path == "g.env/lib.rs" && matches!(entry.kind, Some(Kind::File(_)))
            };
            assert!(entries.len() == 1 && is_file(&entries[0]), "{entries:?}");
        }
        kill(jjfsd);
    }
}

/// Row S7, for the editors that move the old file to a backup and create a new
/// one: Vim, which deletes the backup then, and Emacs, which keeps it. A kill
/// comes after none of the steps, or after one. The start then finds the commit
/// from before the snapshot, or the one that jj-daemon made of it.
#[test]
fn a_save_with_a_backup_in_a_directory_moved_to_an_ignored_name_is_a_change_only_with_ours() {
    if !can_mount() {
        return;
    }
    let tree_with = |name: &str| {
        Tree::new()
            .file(".gitignore", "*.env\n")
            .file(&format!("{name}/lib.rs"), "lib")
    };
    let vim: [fn(&Path); 3] = [
        |dir| fs::rename(dir.join("lib.rs"), dir.join("lib.rs~")).unwrap(),
        |dir| fs::write(dir.join("lib.rs"), "saved").unwrap(),
        // A restart brings no backup back that is as in the tree.
        |dir| match fs::remove_file(dir.join("lib.rs~")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            removed => removed.unwrap(),
        },
    ];
    let is_file = |entry: &ChangedEntry| {
        entry.repo_path == "g.env/lib.rs" && matches!(entry.kind, Some(Kind::File(_)))
    };
    let is_deleted = |entry: &ChangedEntry| {
        entry.repo_path == "g.env/lib.rs" && matches!(entry.kind, Some(Kind::Deleted(_)))
    };
    let of_backup = |entry: &ChangedEntry| entry.repo_path == "g.env/lib.rs~";

    // The legacy jjfsd drops the file, so what a kill does to it says nothing.
    let mut cases = vec![(Which::Legacy, 3, 0, "src")];
    for steps in [3, 2] {
        for killed_after in 0..=steps {
            for tree in ["src", "g.env"] {
                // The old commit does not have the name.
                if (killed_after, tree) != (1, "src") {
                    cases.push((Which::CoreVfs, steps, killed_after, tree));
                }
            }
        }
    }
    for (which, steps, killed_after, tree) in cases {
        let what = format!("{which:?}, {steps} steps, killed after {killed_after}, {tree}");
        let mut server = Server::new(&tree_with("src"));
        let place = Place::new();
        let at = |name: &str| place.mount().join(name);
        let mut jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        fs::rename(at("src"), at("g.env")).unwrap();
        snapshot(&server, &mut session).unwrap();
        let next = tree_with(tree).load(&server.daemon.fake);
        for (n, step) in vim[..steps].iter().enumerate() {
            step(&at("g.env"));
            if n + 1 == killed_after {
                kill(jjfsd);
                server.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = next.clone();
                jjfsd = start_which(which, &place, &server);
                session = attached(&mut server);
            }
        }
        assert_eq!(fs::read(at("g.env/lib.rs")).unwrap(), b"saved", "{what}");
        let entries = snapshot(&server, &mut session).unwrap().entries;
        assert!(!entries.iter().any(of_backup), "{what}: {entries:?}");
        if which == Which::Legacy {
            assert!(entries.iter().any(is_deleted), "{what}: {entries:?}");
            assert!(!entries.iter().any(is_file), "{what}: {entries:?}");
            kill(jjfsd);
            continue;
        }
        assert!(entries.iter().any(is_file), "{what}: {entries:?}");
        kill(jjfsd);
        server.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = next;
        jjfsd = start_which(which, &place, &server);
        session = attached(&mut server);
        assert_eq!(fs::read(at("g.env/lib.rs")).unwrap(), b"saved", "{what}");
        let entries = snapshot(&server, &mut session).unwrap().entries;
        assert!(
            entries.len() == 1 && is_file(&entries[0]),
            "{what}: {entries:?}"
        );
        kill(jjfsd);
    }
}

/// Row S7: the name is free once a snapshot has reported that its file is gone.
#[test]
fn an_ignored_file_after_a_reported_deletion_stays_out_of_the_commit() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new()
        .file(".gitignore", "*.env\n")
        .file("src/lib.rs", "lib");
    for removed in ["g.env/lib.rs", "g.env"] {
        for moves in [false, true] {
            let what = format!("{removed}, moves: {moves}");
            let mut server = Server::new(&tree);
            let place = Place::new();
            let at = |name: &str| place.mount().join(name);
            let mut jjfsd = start_which(Which::CoreVfs, &place, &server);
            let mut session = attached(&mut server);
            fs::rename(at("src"), at("g.env")).unwrap();
            snapshot(&server, &mut session).unwrap();
            fs::remove_file(at("g.env/lib.rs")).unwrap();
            if removed == "g.env" {
                fs::remove_dir(at("g.env")).unwrap();
            }
            snapshot(&server, &mut session).unwrap();
            fs::create_dir_all(at("g.env")).unwrap();
            if moves {
                fs::write(at("s.env"), "secret").unwrap();
                fs::rename(at("s.env"), at("g.env/lib.rs")).unwrap();
            } else {
                fs::write(at("g.env/lib.rs"), "secret").unwrap();
            }
            for _ in 0..2 {
                let entries = snapshot(&server, &mut session).unwrap().entries;
                let is_uploaded = entries.iter().any(|entry| {
                    entry.repo_path.starts_with("g.env/")
                        && !matches!(entry.kind, Some(Kind::Deleted(_)))
                });
                assert!(!is_uploaded, "{what}: {entries:?}");
                kill(jjfsd);
                jjfsd = start_which(Which::CoreVfs, &place, &server);
                session = attached(&mut server);
                assert_eq!(fs::read(at("g.env/lib.rs")).unwrap(), b"secret", "{what}");
            }
            kill(jjfsd);
        }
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
        let content = fs::read(at("t.env"));
        let lost = lost_bytes(&place.state());
        let lost: Vec<_> = lost.iter().map(|path| fs::read(path).unwrap()).collect();
        match which {
            Which::Legacy => {
                assert_eq!(content.unwrap_err().kind(), io::ErrorKind::NotFound);
                assert_eq!(lost, [b"new"]);
            }
            Which::CoreVfs => {
                assert_eq!(content.unwrap(), b"new");
                assert!(!lost.contains(&b"new".to_vec()), "{lost:?}");
            }
        }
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

/// Row A1. The new jjfsd shows the ctime of the file's own copy of the bytes
/// once it has forgotten the old one: no program can set a ctime.
#[test]
fn a_restart_moves_only_the_ctime_of_a_file_renamed_to_an_ignored_name() {
    if !can_mount() {
        return;
    }
    for which in BOTH {
        let mut server = Server::new(&workspace_tree());
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        let at = |name: &str| place.mount().join(name);
        let before = times(&at("a.txt"));
        // The clock of the disk is coarse, here and below.
        std::thread::sleep(Duration::from_millis(100));
        fs::rename(at("a.txt"), at("a.env")).unwrap();
        snapshot(&server, &mut session).unwrap();
        let taken = times(&at("a.env"));
        let moved = [0, 1].map(|time| taken[time] > before[time]);
        assert_eq!(moved, [which == Which::Legacy; 2], "{which:?}");

        kill(jjfsd);
        std::thread::sleep(Duration::from_millis(100));
        let jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        let started = times(&at("a.env"));
        let moved = [0, 1].map(|time| started[time] > taken[time]);
        assert_eq!(moved, [false, which == Which::CoreVfs], "{which:?}");
        assert!(started[1] > before[1], "{which:?}");
        snapshot(&server, &mut session).unwrap();
        assert_eq!(times(&at("a.env")), started, "{which:?}");
        kill(jjfsd);
    }
}

/// The same on both. The upload reads the bytes through a further link to them.
#[test]
fn each_snapshot_moves_the_ctime_and_atime_of_a_file_that_is_no_longer_ignored() {
    if can_mount() {
        snapshots_of_a_file_that_is_no_longer_ignored_move("off", [false, true, true]);
    }
}

/// Nor its modification time, the same on both.
#[test]
fn no_snapshot_moves_the_ctime_and_atime_of_such_a_file_that_was_lent() {
    if !can_mount() {
        return;
    }
    if !may_lend() {
        eprintln!("the kernel allows no passthrough here; nothing to check");
        return;
    }
    snapshots_of_a_file_that_is_no_longer_ignored_move("on", [false; 3]);
}

/// Whether each snapshot moves the times of modification, change and access.
/// `passthrough` is what both are told about it. With `on` the kernel has to
/// allow it.
fn snapshots_of_a_file_that_is_no_longer_ignored_move(passthrough: &str, expected: [bool; 3]) {
    for which in BOTH {
        let mut server = Server::new(&workspace_tree());
        let place = Place::new();
        let mut command = match which {
            Which::Legacy => place.command(which, &server),
            Which::CoreVfs => lending(&place, &server),
        };
        command.env("JJFSD_PASSTHROUGH", passthrough);
        let jjfsd = place.start_command(which, &mut command);
        let mut session = attached(&mut server);
        let at = |name: &str| place.mount().join(name);
        if passthrough == "on" {
            fs::write(at("probe.env"), [b'p'; 4096]).unwrap();
            assert!(is_lent(&jjfsd, &at("probe.env")), "{which:?}");
        }
        fs::write(at("a.env"), "text").unwrap();
        let shown = || {
            let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_FORCE_SYNC;
            let it = rustix::fs::statx(CWD, at("a.env"), flags, StatxFlags::BASIC_STATS).unwrap();
            [it.stx_mtime, it.stx_ctime, it.stx_atime].map(|time| (time.tv_sec, time.tv_nsec))
        };
        let mut last = shown();
        for (is_ignored, moves) in [(true, [false; 3]), (false, expected), (false, expected)] {
            if !is_ignored && at(".gitignore").exists() {
                fs::remove_file(at(".gitignore")).unwrap();
                assert_eq!(shown(), last, "{which:?}");
            }
            // The clock of the disk is coarse.
            std::thread::sleep(Duration::from_millis(100));
            snapshot(&server, &mut session).unwrap();
            let now = shown();
            let moved = [0, 1, 2].map(|time| now[time] != last[time]);
            assert_eq!(moved, moves, "{which:?}, ignored: {is_ignored}");
            last = now;
        }
        kill(jjfsd);
    }
}

/// Row A1. A name that is ignored only for a while. After a kill, the default
/// jjfsd has the file in `lost-*`, as in row C1.
#[test]
fn a_file_with_a_normal_name_again_moves_with_snapshots_only_with_the_default_until_a_restart() {
    if !can_mount() {
        return;
    }
    for which in BOTH {
        let mut server = Server::new(&workspace_tree());
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        let at = |name: &str| place.mount().join(name);
        fs::rename(at("a.txt"), at("a.env")).unwrap();
        snapshot(&server, &mut session).unwrap();
        fs::rename(at("a.env"), at("b.txt")).unwrap();

        let shown = || {
            let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_FORCE_SYNC;
            let it = rustix::fs::statx(CWD, at("b.txt"), flags, StatxFlags::BASIC_STATS).unwrap();
            [it.stx_mtime, it.stx_ctime, it.stx_atime].map(|time| (time.tv_sec, time.tv_nsec))
        };
        let moved_by_a_snapshot = |server: &Server, session: &mut _| {
            let before = shown();
            // The clock of the disk is coarse.
            std::thread::sleep(Duration::from_millis(100));
            snapshot(server, session).unwrap();
            let after = shown();
            [0, 1, 2].map(|time| after[time] != before[time])
        };
        let is_default = which == Which::Legacy;
        for _ in 0..2 {
            let moved = moved_by_a_snapshot(&server, &mut session);
            assert_eq!(moved, [false, is_default, is_default], "{which:?}");
        }

        let before = shown();
        kill(jjfsd);
        let jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        if is_default {
            assert!(fs::symlink_metadata(at("b.txt")).is_err());
        } else {
            assert_eq!(shown()[0], before[0]);
            for _ in 0..2 {
                let moved = moved_by_a_snapshot(&server, &mut session);
                assert_eq!(moved, [false, true, true], "after a restart");
            }
        }
        kill(jjfsd);
    }
}

/// Row R8.
#[test]
fn ours_lets_the_kernel_send_more_in_the_background() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let limits = BOTH.map(|which| {
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        // The kernel answers after the first request.
        fs::metadata(place.mount().join("a.txt")).unwrap();
        let limit = connection_setting(&place.mount(), "max_background");
        kill(jjfsd);
        limit.trim().parse::<u16>().unwrap()
    });
    assert_eq!(limits, [64, 512]);
}
