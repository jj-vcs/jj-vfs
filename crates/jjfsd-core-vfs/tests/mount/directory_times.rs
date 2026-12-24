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

//! The time of a directory after a restart. A build script can ask cargo to
//! watch a directory, and it is not run again if the time is an old one.

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use rustix::fs::CWD;
use rustix::fs::RenameFlags;
use rustix::fs::renameat_with;

use crate::checkouts::checkout;
use crate::checkouts::start_which;
use crate::fixture::Tree;
use crate::jjfsd_guard::Jjfsd;
use crate::snapshots::attached;
use crate::snapshots::snapshot;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::end_default;
use crate::subject::exit_within;
use crate::writing::kill;

/// Longer than the clock needs to move on.
const PAUSE: Duration = Duration::from_millis(20);

/// The changes of ignored names, each in a directory that has its name.
const CHANGES: [&str; 11] = [
    "add", "symlink", "mkdir", "link", "delete", "rmdir", "rename", "replace", "exchange",
    "move-out", "move-in",
];

fn tree() -> Tree {
    let tree = Tree::new().file(".gitignore", "*.log\n");
    CHANGES.iter().fold(tree, |tree, dir| {
        tree.file(&format!("{dir}/tracked"), "in the tree")
    })
}

/// The modification time and the one of the last change of the status.
fn times(dir: &Path) -> (SystemTime, SystemTime) {
    let shown = fs::metadata(dir).unwrap();
    let nanos = u32::try_from(shown.ctime_nsec()).unwrap();
    let changed = Duration::new(shown.ctime().try_into().unwrap(), nanos);
    (shown.modified().unwrap(), UNIX_EPOCH + changed)
}

/// Ends it with a signal or with `kill -9`. Nothing looks at the mount, unlike
/// in [`crate::subject::stop_with`]: a look would store the times. What the
/// stop leaves behind is not what these tests are about.
pub fn end(which: Which, mut jjfsd: Jjfsd, is_killed: bool) {
    match which {
        _ if is_killed => kill(jjfsd),
        Which::Legacy => end_default(jjfsd),
        Which::CoreVfs => {
            jjfsd.sigterm();
            exit_within(&mut jjfsd, Duration::from_secs(20));
        }
    }
}

/// Puts the ignored files there that [`change`] needs.
fn prepare(mount: &Path) {
    for dir in CHANGES {
        fs::write(mount.join(dir).join("one.log"), "one").unwrap();
        fs::write(mount.join(dir).join("two.log"), "two").unwrap();
        fs::create_dir(mount.join(dir).join("dir.log")).unwrap();
    }
}

fn change(mount: &Path, what: &str) {
    let at = |name: &str| mount.join(what).join(name);
    let (one, two) = (at("one.log"), at("two.log"));
    match what {
        "add" => fs::write(at("new.log"), "new"),
        "symlink" => symlink("tracked", at("new.log")),
        "mkdir" => fs::create_dir(at("new.log")),
        "link" => fs::hard_link(one, at("new.log")),
        "delete" => fs::remove_file(one),
        "rmdir" => fs::remove_dir(at("dir.log")),
        "rename" => fs::rename(one, at("new.log")),
        "replace" => fs::rename(one, two),
        "exchange" => {
            renameat_with(CWD, one, CWD, two, RenameFlags::EXCHANGE).unwrap();
            Ok(())
        }
        // Changes the directory `move-in`, too.
        "move-out" => fs::rename(one, mount.join("move-in/new.log")),
        "move-in" => Ok(()),
        other => panic!("{other}"),
    }
    .unwrap();
}

/// Somebody looks at a directory, then an ignored name in it changes, and
/// nobody looks again before the restart. A snapshot has nothing to tell of
/// such a change, but whoever watches the directory has to notice it.
#[test]
fn no_directory_shows_a_time_from_before_a_change_of_an_ignored_name() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&tree());
    let mut wrong = String::new();
    for which in [Which::Legacy, Which::CoreVfs] {
        for is_killed in [true, false] {
            let place = Place::new();
            let mount = place.mount();
            let jjfsd = start_which(which, &place, &server);
            prepare(&mount);
            for dir in CHANGES {
                times(&mount.join(dir));
            }
            std::thread::sleep(PAUSE);
            let changed = SystemTime::now();
            for dir in CHANGES {
                change(&mount, dir);
            }
            end(which, jjfsd, is_killed);

            let jjfsd = start_which(which, &place, &server);
            let look = || CHANGES.map(|dir| times(&mount.join(dir)));
            let shown = look();
            for (dir, (modified, status)) in CHANGES.iter().zip(shown) {
                if modified < changed || status < changed {
                    let early = changed.duration_since(modified.min(status));
                    wrong += &format!("{which:?}, killed: {is_killed}, {dir}: {early:?} early\n");
                }
            }
            kill(jjfsd);
            if which == Which::Legacy {
                // It adds the further name of a file at each start as if it
                // were new, see `left_behind`.
                continue;
            }
            // Nothing changed, so a further restart changes no time.
            let jjfsd = start_which(which, &place, &server);
            for (dir, (before, after)) in CHANGES.iter().zip(shown.iter().zip(look())) {
                assert_eq!(before.0, after.0, "{which:?}, {dir}");
            }
            kill(jjfsd);
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// The root shows 1970 until something changes in it. That one must not come
/// back either.
#[test]
fn the_root_does_not_show_1970_again_after_a_change_in_it() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&tree());
    let mut wrong = String::new();
    for (which, name) in [
        (Which::Legacy, "new.log"),
        (Which::CoreVfs, "new.log"),
        // The default one puts it aside at the start.
        (Which::CoreVfs, "new"),
    ] {
        for is_killed in [true, false] {
            for is_deleted in [false, true] {
                let what = format!("{which:?}, {name}, killed: {is_killed}, gone: {is_deleted}");
                let place = Place::new();
                let mount = place.mount();
                kill(start_which(which, &place, &server));
                let jjfsd = start_which(which, &place, &server);
                assert_eq!(times(&mount).0, UNIX_EPOCH, "{what}");
                kill(jjfsd);
                let jjfsd = start_which(which, &place, &server);
                assert_eq!(times(&mount).0, UNIX_EPOCH, "{what}, once more");
                let changed = SystemTime::now();
                fs::write(mount.join(name), "new").unwrap();
                if is_deleted {
                    fs::remove_file(mount.join(name)).unwrap();
                }
                end(which, jjfsd, is_killed);
                let jjfsd = start_which(which, &place, &server);
                let shown = times(&mount).0;
                if shown < changed {
                    wrong += &format!("{what}: {shown:?}\n");
                }
                kill(jjfsd);
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// The stored time belongs to the tree that the root had. A build that watches
/// the root misses the new names with the default one.
#[test]
fn the_root_shows_1970_with_another_tree_after_a_restart_only_with_the_default() {
    if !can_mount() {
        return;
    }
    let old = Server::new(&tree());
    let new = Server::new(&tree().file("more", "in the new tree"));
    let look_with = |which, place: &Place, server: &Server| {
        let jjfsd = start_which(which, place, server);
        let time = times(&place.mount()).0;
        kill(jjfsd);
        time
    };
    let place = Place::new();
    for server in [&old, &new] {
        assert_eq!(look_with(Which::Legacy, &place, server), UNIX_EPOCH);
    }

    let place = Place::new();
    let look = |server| look_with(Which::CoreVfs, &place, server);
    assert_eq!(look(&old), UNIX_EPOCH);
    let changed = SystemTime::now();
    let shown = look(&new);
    assert!(shown >= changed, "{shown:?}");
    assert_eq!(look(&new), shown);
    // The old one is no longer what somebody saw last.
    assert!(look(&old) > shown);
}

/// An ignored entry, such as `target`, is in no commit, but it comes back, so
/// a commit of something else changes nothing in the root.
#[test]
fn the_root_keeps_its_time_over_a_commit_and_a_restart() {
    if !can_mount() {
        return;
    }
    let of = |content: &str| tree().file("src/main.rs", content);
    let next = Server::new(&of("new"));
    let show = |which, is_killed, looks_after: bool, change: &dyn Fn(&Path)| {
        let mut server = Server::new(&of("old"));
        let place = Place::new();
        let mount = place.mount();
        let jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        change(&mount);
        let seen = times(&mount).0;
        assert!(seen > UNIX_EPOCH);
        fs::write(mount.join("src/main.rs"), "new").unwrap();
        let taken = snapshot(&server, &mut session).unwrap().snapshot_gen;
        let root = of("new").load(&server.daemon.fake);
        checkout(&server, &mut session, &root, Some(taken), &[]).unwrap();
        if looks_after {
            assert_eq!(times(&mount).0, seen);
        }
        drop(session);
        end(which, jjfsd, is_killed);
        let jjfsd = start_which(which, &place, &next);
        let shown = times(&mount).0;
        kill(jjfsd);
        (seen, shown)
    };
    type Change<'a> = (&'a str, &'a dyn Fn(&Path));
    let changes: [Change<'_>; 3] = [
        ("directory", &|mount| {
            fs::create_dir(mount.join("target.log")).unwrap();
        }),
        ("file", &|mount| {
            fs::write(mount.join("x.log"), "x").unwrap();
        }),
        ("symlink", &|mount| {
            symlink("x", mount.join("link.log")).unwrap();
        }),
    ];
    let mut wrong = String::new();
    for (what, change) in changes {
        for (is_killed, looks_after) in [(true, true), (true, false), (false, true)] {
            let (seen, shown) = show(Which::CoreVfs, is_killed, looks_after, change);
            if shown != seen {
                wrong += &format!("{what}, {is_killed}, {looks_after}: {seen:?}, then {shown:?}\n");
            }
        }
        // The default one loses it with a directory only.
        let (seen, shown) = show(Which::Legacy, true, true, change);
        let expected = if what == "directory" {
            UNIX_EPOCH
        } else {
            seen
        };
        assert_eq!(shown, expected, "{what}");
    }
    assert!(wrong.is_empty(), "{wrong}");
    // Not ignored, and empty: it does not come back, which is a change.
    let empty = |mount: &Path| {
        fs::create_dir(mount.join("target.log")).unwrap();
        fs::create_dir(mount.join("empty")).unwrap();
    };
    let (seen, shown) = show(Which::CoreVfs, true, true, &empty);
    assert!(shown > seen);
}

/// The look between two changes stores a time again, and the second change has
/// to drop that one, too. The kill comes right after its answer.
#[test]
fn a_look_between_two_changes_brings_no_old_time_back() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&tree());
    let mut wrong = String::new();
    for which in [Which::Legacy, Which::CoreVfs] {
        for round in 0..10 {
            let place = Place::new();
            let mount = place.mount();
            let jjfsd = start_which(which, &place, &server);
            prepare(&mount);
            let dir = mount.join("add");
            let mut last = times(&dir).0;
            for number in 0..3 {
                std::thread::sleep(PAUSE);
                last = SystemTime::now();
                fs::write(dir.join(format!("{number}.log")), "new").unwrap();
                if number < 2 {
                    assert!(times(&dir).0 >= last, "{which:?}");
                }
            }
            kill(jjfsd);
            let jjfsd = start_which(which, &place, &server);
            let shown = times(&dir).0;
            if shown < last {
                let early = last.duration_since(shown);
                wrong += &format!("{which:?}, round {round}: {early:?} early\n");
            }
            kill(jjfsd);
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// What new files cost in the file with the times: a line for their directory
/// after each look, and nothing if nobody looks.
#[test]
fn only_a_look_makes_the_next_new_file_write_a_time() {
    if !can_mount() {
        return;
    }
    // With more of them the file is compacted, which removes lines.
    const FILES: usize = 300;
    let server = Server::new(&tree());
    for which in [Which::Legacy, Which::CoreVfs] {
        for looks in [true, false] {
            let place = Place::new();
            let mount = place.mount();
            let jjfsd = start_which(which, &place, &server);
            let dir = mount.join("add");
            times(&dir);
            let lines = || {
                let text = fs::read_to_string(place.state().join("clean-times")).unwrap();
                let of_the_directory = text.lines().filter(|line| line.starts_with("add\t"));
                (of_the_directory.count(), text.lines().count())
            };
            let before = lines();
            let start = Instant::now();
            for number in 0..FILES {
                fs::write(dir.join(format!("{number}.log")), "new").unwrap();
                if looks {
                    times(&dir);
                }
            }
            let took = start.elapsed();
            let after = lines();
            let (noted, all) = (after.0 - before.0, after.1 - before.1);
            eprintln!("{which:?}, looks: {looks}: {noted} of {all} lines, {took:?}");
            if which == Which::CoreVfs {
                // On a slow machine the kernel looks by itself now and then.
                let expected = if looks {
                    FILES..=2 * FILES
                } else {
                    1..=FILES / 20
                };
                assert!(expected.contains(&noted), "looks: {looks}, {noted} lines");
            }
            kill(jjfsd);
        }
    }
}
