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

//! The modes and times of new directories and symlinks after a restart. Their
//! names come back with the rest of the unsaved work, so these have to as well.
//! `clean-times` keeps them, as `new-directory:…` and `new-symlink:…`.

use std::collections::BTreeMap;
use std::fs;
use std::fs::DirBuilder;
use std::fs::Permissions;
use std::io::Write as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use jjfsd::clean_times::CleanTimes;
use rustix::fs::CWD;
use rustix::fs::RenameFlags;
use rustix::fs::renameat_with;

use crate::checkouts::checkout;
use crate::checkouts::start_which;
use crate::directory_times::end;
use crate::fixture::Tree;
use crate::snapshots::attached;
use crate::snapshots::snapshot;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::writing::kill;

const PAUSE: Duration = Duration::from_millis(20);

fn tree() -> Tree {
    Tree::new()
        .file(".gitignore", "*.log\n")
        .file("src/lib.rs", "in the tree")
}

/// A new directory with a file in it, without which it would not come back.
fn make(dir: &Path, mode: u32) {
    DirBuilder::new().mode(mode).create(dir).unwrap();
    fs::set_permissions(dir, Permissions::from_mode(mode)).unwrap();
    fs::write(dir.join("file"), "new").unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn time(path: &Path) -> SystemTime {
    fs::symlink_metadata(path).unwrap().modified().unwrap()
}

/// What `ls -l` shows of each.
fn seen(mount: &Path, names: &[&str]) -> Vec<(String, u32, SystemTime)> {
    let see = |name: &&str| {
        let path = mount.join(name);
        ((*name).to_owned(), mode(&path), time(&path))
    };
    names.iter().map(see).collect()
}

/// Runs `change` on a mount, looks at `names`, and expects to see the same
/// after two restarts, by a kill and by a stop.
#[track_caller]
fn stays(names: &[&str], change: impl Fn(&Path)) {
    let server = Server::new(&tree());
    for is_killed in [true, false] {
        let place = Place::new();
        let mount = place.mount();
        let mut jjfsd = start_which(Which::CoreVfs, &place, &server);
        change(&mount);
        let before = seen(&mount, names);
        for restart in 1..=2 {
            std::thread::sleep(PAUSE);
            end(Which::CoreVfs, jjfsd, is_killed);
            jjfsd = start_which(Which::CoreVfs, &place, &server);
            let after = seen(&mount, names);
            assert_eq!(after, before, "killed: {is_killed}, restart {restart}");
        }
        kill(jjfsd);
    }
}

#[test]
fn new_directories_and_symlinks_keep_mode_and_time_over_a_restart() {
    if !can_mount() {
        return;
    }
    let names = [
        "private",
        "private/deep",
        "src/open",
        "changed",
        "link",
        "src/link",
        "private/link",
    ];
    stays(&names, |mount| {
        make(&mount.join("private"), 0o700);
        make(&mount.join("private/deep"), 0o1750);
        make(&mount.join("src/open"), 0o755);
        make(&mount.join("changed"), 0o755);
        fs::set_permissions(mount.join("changed"), Permissions::from_mode(0o711)).unwrap();
        symlink("missing", mount.join("link")).unwrap();
        symlink("lib.rs", mount.join("src/link")).unwrap();
        symlink("file", mount.join("private/link")).unwrap();
        std::thread::sleep(PAUSE);
        for name in names {
            time(&mount.join(name));
        }
        // After a look, so what was stored is no longer right.
        std::thread::sleep(PAUSE);
        fs::write(mount.join("private/later"), "new").unwrap();
        fs::remove_file(mount.join("src/open/file")).unwrap();
        fs::write(mount.join("src/open/other"), "new").unwrap();
    });
}

#[test]
fn renamed_new_directories_and_symlinks_keep_mode_and_time() {
    if !can_mount() {
        return;
    }
    let names = [
        "moved",
        "moved/deep",
        "moved/link",
        "src/moved",
        "src/link",
        "one",
        "other",
        "was-ignored",
        "was-ignored/deep",
    ];
    stays(&names, |mount| {
        let at = |name: &str| mount.join(name);
        make(&at("private"), 0o700);
        make(&at("private/deep"), 0o750);
        symlink("file", at("private/link")).unwrap();
        make(&at("second"), 0o711);
        symlink("missing", at("link")).unwrap();
        make(&at("one"), 0o700);
        make(&at("other"), 0o701);
        make(&at("ignored.log"), 0o700);
        make(&at("ignored.log/deep"), 0o750);
        for name in [
            "private",
            "private/deep",
            "private/link",
            "second",
            "link",
            "one",
            "other",
        ] {
            time(&at(name));
        }
        std::thread::sleep(PAUSE);
        fs::rename(at("private"), at("moved")).unwrap();
        fs::rename(at("second"), at("src/moved")).unwrap();
        fs::rename(at("link"), at("src/link")).unwrap();
        fs::rename(at("ignored.log"), at("was-ignored")).unwrap();
        let (one, other) = (at("one"), at("other"));
        renameat_with(CWD, &one, CWD, &other, RenameFlags::EXCHANGE).unwrap();
        assert_eq!((mode(&one), mode(&other)), (0o701, 0o700));
    });
}

/// The kernel has nothing to ask between these changes and the kill.
#[test]
fn what_nobody_looked_at_keeps_its_mode_and_shows_no_old_time() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&tree());
    let place = Place::new();
    let mount = place.mount();
    let at = |name: &str| mount.join(name);
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    let new = |name: &str| {
        DirBuilder::new().mode(0o700).create(at(name)).unwrap();
        fs::write(at(name).join("file"), "new").unwrap();
    };
    new("made");
    new("changed");
    // Its time is stored now, and the change of the mode leaves it.
    time(&at("changed"));
    fs::set_permissions(at("changed"), Permissions::from_mode(0o711)).unwrap();
    new("seen");
    time(&at("seen"));
    std::thread::sleep(PAUSE);
    let changed = SystemTime::now();
    // It has as many entries as before.
    fs::rename(at("seen/file"), at("seen/other")).unwrap();
    kill(jjfsd);
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    let modes = ["made", "changed", "seen"].map(|name| mode(&at(name)));
    assert_eq!(modes, [0o700, 0o711, 0o700]);
    assert!(time(&at("seen")) >= changed);
    kill(jjfsd);
}

/// Its files are in a commit, and another one is checked out.
#[test]
fn nothing_is_kept_of_a_directory_that_a_checkout_took_away() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&tree());
    let place = Place::new();
    let mount = place.mount();
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    let mut session = attached(&mut server);
    let dir = mount.join("gone");
    make(&dir, 0o700);
    time(&dir);
    let result = snapshot(&server, &mut session).unwrap();
    let root = tree().file("more", "x").load(&server.daemon.fake);
    checkout(&server, &mut session, &root, Some(result.snapshot_gen), &[]).unwrap();
    assert!(!dir.exists());
    drop(session);
    kill(jjfsd);
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    kill(jjfsd);
    let text = fs::read_to_string(place.state().join("clean-times")).unwrap();
    let last = text.lines().rfind(|line| line.starts_with("gone\t"));
    assert!(last.is_none_or(|line| line.contains("\t-\t")), "{last:?}");
}

/// Another commit doesn't have the directory, which stays for the new file.
#[test]
fn a_directory_that_a_checkout_makes_a_new_one_keeps_its_mode() {
    if !can_mount() {
        return;
    }
    let with = tree().file("was-tracked/file", "tracked");
    let mut server = Server::new(&with);
    let place = Place::new();
    let mount = place.mount();
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    let mut session = attached(&mut server);
    let dir = mount.join("was-tracked");
    fs::write(dir.join("new"), "new").unwrap();
    fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
    let result = snapshot(&server, &mut session).unwrap();
    // What the snapshot took is in no commit that the checkout knows of.
    fs::write(dir.join("newer"), "newer").unwrap();
    let root = tree().load(&server.daemon.fake);
    checkout(&server, &mut session, &root, Some(result.snapshot_gen), &[]).unwrap();
    drop(session);
    // Nobody looks before the kill.
    kill(jjfsd);
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    assert_eq!(fs::read(dir.join("newer")).unwrap(), b"newer");
    assert!(!dir.join("file").exists());
    assert_eq!(mode(&dir), 0o700);
    kill(jjfsd);
}

/// The next one with the name is another one, also if nobody looks at it before
/// the kill.
#[test]
fn a_new_directory_does_not_get_what_was_kept_of_the_one_before() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&tree());
    for second in [0o755, 0o750] {
        for how in ["removed", "renamed", "replaced"] {
            for parent in ["", "src", "new"] {
                let what = format!("{second:o}, {how}, in {parent:?}");
                let place = Place::new();
                let mount = place.mount();
                let jjfsd = start_which(Which::CoreVfs, &place, &server);
                if parent == "new" {
                    make(&mount.join("new"), 0o755);
                }
                let dir = mount.join(parent).join("dir");
                let link = mount.join(parent).join("link");
                make(&dir, 0o700);
                make(&dir.join("deep"), 0o700);
                symlink("one", &link).unwrap();
                for path in [&dir, &dir.join("deep"), &link] {
                    time(path);
                }
                std::thread::sleep(PAUSE);
                let changed = SystemTime::now();
                match how {
                    "removed" => {
                        fs::remove_dir_all(&dir).unwrap();
                        fs::remove_file(&link).unwrap();
                    }
                    "renamed" => {
                        fs::rename(&dir, mount.join("elsewhere")).unwrap();
                        fs::rename(&link, mount.join("link-elsewhere")).unwrap();
                    }
                    _ => {}
                }
                if how == "replaced" {
                    fs::remove_dir_all(&dir).unwrap();
                    make(&mount.join("other"), second);
                    make(&mount.join("other/deep"), second);
                    fs::rename(mount.join("other"), &dir).unwrap();
                    symlink("one", mount.join("other-link")).unwrap();
                    fs::rename(mount.join("other-link"), &link).unwrap();
                } else {
                    make(&dir, second);
                    make(&dir.join("deep"), second);
                    symlink("one", &link).unwrap();
                }
                kill(jjfsd);
                let jjfsd = start_which(Which::CoreVfs, &place, &server);
                for path in [&dir, &dir.join("deep")] {
                    assert_eq!(mode(path), second, "{what}: {path:?}");
                    assert!(time(path) >= changed, "{what}: {path:?}");
                }
                assert!(time(&link) >= changed, "{what}: the symlink");
                kill(jjfsd);
            }
        }
    }
}

/// After a restart each name of an ignored symlink is one of its own.
#[test]
fn each_name_of_an_ignored_symlink_keeps_the_time() {
    if !can_mount() {
        return;
    }
    let names = ["seen-again.log", "linked-again.log", "src/both.log"];
    stays(&names, |mount| {
        let link = |from: &str, to: &str| fs::hard_link(mount.join(from), mount.join(to)).unwrap();
        // One that somebody looked at before it got its other name.
        symlink("missing", mount.join("seen.log")).unwrap();
        time(&mount.join("seen.log"));
        std::thread::sleep(PAUSE);
        link("seen.log", "seen-again.log");
        fs::remove_file(mount.join("seen.log")).unwrap();
        // One whose time changes once its first name is gone.
        symlink("missing", mount.join("linked.log")).unwrap();
        link("linked.log", "linked-again.log");
        time(&mount.join("linked-again.log"));
        fs::remove_file(mount.join("linked.log")).unwrap();
        std::thread::sleep(PAUSE);
        let touch = std::process::Command::new("touch")
            .arg("-h")
            .arg(mount.join("linked-again.log"))
            .status();
        assert!(touch.unwrap().success());
        // One that keeps both, in two directories.
        symlink("missing", mount.join("both.log")).unwrap();
        link("both.log", "src/both.log");
        std::thread::sleep(PAUSE);
    });
}

/// jj has no empty directories, so one is gone after a restart. That changes
/// the directory it was in, which then may not show its old time.
#[test]
fn a_directory_that_lost_an_empty_one_with_a_restart_shows_a_later_time() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&tree());
    let place = Place::new();
    let dir = place.mount().join("dir");
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    make(&dir, 0o700);
    fs::create_dir(dir.join("empty")).unwrap();
    time(&dir);
    std::thread::sleep(PAUSE);
    let stopped = SystemTime::now();
    kill(jjfsd);
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    assert!(!dir.join("empty").exists());
    assert!(time(&dir) >= stopped);
    assert_eq!(mode(&dir), 0o700);
    kill(jjfsd);
}

/// A checkout that keeps the changes settles the times of what it visits.
#[test]
fn a_checkout_that_keeps_new_entries_keeps_their_modes_and_times() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&tree());
    let place = Place::new();
    let mount = place.mount();
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    let mut session = attached(&mut server);
    let result = snapshot(&server, &mut session).unwrap();
    make(&mount.join("private"), 0o700);
    make(&mount.join("src/private"), 0o711);
    symlink("missing", mount.join("link")).unwrap();
    let names = ["private", "src/private", "link"];
    let before = seen(&mount, &names);
    let other = tree().file("src/more", "of the other commit");
    let root = other.load(&server.daemon.fake);
    checkout(&server, &mut session, &root, Some(result.snapshot_gen), &[]).unwrap();
    assert!(mount.join("src/more").exists());
    drop(session);
    kill(jjfsd);
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    assert_eq!(seen(&mount, &names), before);
    kill(jjfsd);
}

/// Whatever a name can have in it, and the longest target there can be.
#[test]
fn odd_names_and_long_targets_are_kept() {
    if !can_mount() {
        return;
    }
    let long = "l".repeat(255);
    let odd = "new\nline\ttab\\n\r é - /".replace('/', "");
    let names = [odd.as_str(), &long, "to-odd", "to-long"];
    stays(&names, |mount| {
        make(&mount.join(&odd), 0o700);
        make(&mount.join(&long), 0o701);
        symlink("a\nb\tc\\\r", mount.join("to-odd")).unwrap();
        symlink("t/".repeat(2047), mount.join("to-long")).unwrap();
        assert_eq!(
            fs::read_link(mount.join("to-long"))
                .unwrap()
                .as_os_str()
                .len(),
            4094
        );
    });
}

fn times_file(place: &Place) -> PathBuf {
    place.state().join("clean-times")
}

/// The last line of each new entry, by the beginning of its id.
fn lines_of_new(place: &Place) -> Vec<String> {
    let text = fs::read_to_string(times_file(place)).unwrap();
    let hex = |tag: &str| {
        tag.bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let tags = ["new-directory:", "new-symlink:"].map(|tag| format!("\t{}", hex(tag)));
    let is_new = |line: &&str| tags.iter().any(|tag| line.contains(tag.as_str()));
    let new = text.lines().filter(is_new);
    let last: BTreeMap<_, _> = new.map(|line| (line.split('\t').next(), line)).collect();
    last.into_values().map(str::to_owned).collect()
}

/// The overlay index has the mode of an ignored directory. A build renames one
/// at every run.
#[test]
fn a_directory_that_stays_ignored_gets_no_line() {
    if !can_mount() {
        return;
    }
    let tree = tree().file(".gitignore", "target/\n");
    let server = Server::new(&tree);
    let place = Place::new();
    let mount = place.mount();
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    let at = |name: &str| mount.join("target").join(name);
    fs::create_dir(mount.join("target")).unwrap();
    make(&at("working"), 0o700);
    make(&at("other"), 0o711);
    fs::rename(at("working"), at("done")).unwrap();
    let flags = rustix::fs::RenameFlags::EXCHANGE;
    let cwd = rustix::fs::CWD;
    rustix::fs::renameat_with(cwd, at("done"), cwd, at("other"), flags).unwrap();
    kill(jjfsd);
    assert_eq!(lines_of_new(&place), Vec::<String>::new());
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    assert_eq!((mode(&at("done")), mode(&at("other"))), (0o711, 0o700));
    kill(jjfsd);
}

/// The default jjfsd has no use for these lines. It keeps them when it writes
/// the file anew. If it makes such a directory again, ours must not find the
/// old one's mode there.
#[test]
fn the_default_jjfsd_takes_no_harm_from_what_is_kept_and_does_none() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&tree());
    let place = Place::new();
    let mount = place.mount();
    let dir = mount.join("private");
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    make(&dir, 0o700);
    symlink("missing", mount.join("link")).unwrap();
    symlink("missing", mount.join("link.log")).unwrap();
    let shown = [
        time(&dir),
        time(&mount.join("link.log")),
        time(&mount.join("src/lib.rs")),
    ];
    kill(jjfsd);
    let kept = lines_of_new(&place);
    assert_eq!(kept.len(), 3, "{kept:?}");

    // So many lines that the next one writes the file anew at its start.
    let mut file = fs::File::options()
        .append(true)
        .open(times_file(&place))
        .unwrap();
    file.write_all("gone\t-\n".repeat(5000).as_bytes()).unwrap();
    drop(file);
    let jjfsd = start_which(Which::Legacy, &place, &server);
    let text = fs::read_to_string(times_file(&place)).unwrap();
    assert!(text.lines().count() < 100, "it was not written anew");
    let mut left = lines_of_new(&place);
    left.sort();
    let mut expected = kept.clone();
    expected.sort();
    assert_eq!(left, expected);
    // It works as ever.
    assert_eq!(time(&mount.join("src/lib.rs")), shown[2]);
    assert_eq!(
        fs::read_link(mount.join("link.log")).unwrap(),
        Path::new("missing")
    );
    std::thread::sleep(PAUSE);
    let changed = SystemTime::now();
    // As no jj-daemon has told it the rules, it has not put the files aside.
    fs::remove_dir_all(&dir).unwrap();
    make(&dir, 0o755);
    fs::write(dir.join("ignored.log"), "ignored").unwrap();
    kill(jjfsd);

    // Ours brings the directory back that the default one has left.
    let jjfsd = start_which(Which::CoreVfs, &place, &server);
    assert_eq!(fs::read(dir.join("ignored.log")).unwrap(), b"ignored");
    assert_eq!(mode(&dir), 0o755);
    assert!(time(&dir) >= changed);
    kill(jjfsd);
}

/// An empty directory does not come back, and nor may what was kept of it, or
/// each restart would leave more behind.
#[test]
fn what_was_kept_of_a_directory_that_did_not_come_back_goes() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&tree());
    let place = Place::new();
    let mount = place.mount();
    let mut jjfsd = start_which(Which::CoreVfs, &place, &server);
    let empty = |path: &str| {
        let dir = mount.join(path);
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        time(&dir);
    };
    make(&mount.join("stays"), 0o711);
    for restart in 0..3 {
        let paths = ["empty", "empty/deep", "src/empty", "stays/empty"]
            .map(|path| path.replace("empty", &format!("empty-{restart}")));
        for path in &paths {
            empty(path);
        }
        kill(jjfsd);
        jjfsd = start_which(Which::CoreVfs, &place, &server);
        for dir in ["", "src", "stays"] {
            fs::read_dir(mount.join(dir)).unwrap().for_each(drop);
        }
        assert_eq!(mode(&mount.join("stays")), 0o711);
        let kept = CleanTimes::open_read_only(&place.state());
        for path in &paths {
            assert_eq!(kept.new_directory(path), None, "{path}");
        }
        assert!(kept.new_directory("stays").is_some());
    }
    kill(jjfsd);
}
