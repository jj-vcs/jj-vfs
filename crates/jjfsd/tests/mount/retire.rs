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

//! The kernel forgets files that nobody uses, and jjfsd lets them go, too.
//!
//! * **How the kernel is made to forget:** each walk runs in a cgroup of its
//!   own, made for it by `systemd-run --user`, and then asks the kernel to
//!   reclaim what that group has (`memory.reclaim`). No other process is
//!   touched, and no right is needed. Where that is not possible these tests
//!   are skipped with a notice.
//! * **Memory** is `VmRSS` of the jjfsd process. It hardly falls when inodes
//!   go: the allocator keeps what is freed, and uses it for the next ones. So
//!   the test looks at what more files add.

use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::process::Command;
use std::process::Output;
use std::time::Duration;
use std::time::Instant;

use crate::fixture::Tree;
use crate::jjfsd_guard::Jjfsd;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::stop;
use crate::subject::stop_with;
use crate::subject::within;
use crate::writable;

/// Lists all below `$1` with every attribute. With `$2` it also reclaims.
const WALK: &str = r#"
own=/sys/fs/cgroup$(cut -d: -f3- /proc/self/cgroup)
[ -w "$own/memory.reclaim" ] || exit 77
ls -lR "$1" > /dev/null || exit 1
[ -z "$2" ] || echo 2G > "$own/memory.reclaim" 2> /dev/null
exit 0
"#;

/// Runs `script` with `dir` and `more` in a cgroup of its own.
fn in_a_cgroup(script: &str, dir: &Path, more: &str) -> Output {
    let mut command = Command::new("systemd-run");
    command
        .args(["--user", "--scope", "--quiet", "--collect"])
        // A laptop that is too hot needs half a minute.
        .args(["timeout", "100", "sh", "-c", script, "script"])
        .arg(dir)
        .arg(more);
    let (output, _) = within(Duration::from_secs(120), move || command.output());
    output.unwrap()
}

/// How long the walk took, or `None` if there is no cgroup for it.
fn walk(dir: &Path, reclaim: bool) -> Option<Duration> {
    let start = Instant::now();
    let output = in_a_cgroup(WALK, dir, if reclaim { "reclaim" } else { "" });
    match output.status.code() {
        Some(0) => Some(start.elapsed()),
        Some(77) => None,
        _ => panic!("{output:?}"),
    }
}

fn can_reclaim() -> bool {
    if !can_mount() {
        return false;
    }
    let options = fs::read_to_string("/proc/cmdline").unwrap_or_default();
    if options
        .split(['=', ',', ' ', '\n'])
        .any(|option| option == "nokmem")
    {
        eprintln!("SKIPPED: the kernel does not count what it knows of files in a cgroup");
        return false;
    }
    let empty = tempfile::tempdir().unwrap();
    let has_systemd = Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "true"])
        .output()
        .is_ok_and(|output| output.status.success());
    let can = has_systemd && walk(empty.path(), true).is_some();
    if !can {
        eprintln!("SKIPPED: no cgroup of our own to reclaim memory from");
    }
    can
}

/// Without the pages of the program itself, which the kernel can drop and read
/// again.
fn resident_kib(jjfsd: &Jjfsd) -> u64 {
    let status = fs::read_to_string(format!("/proc/{}/status", jjfsd.id())).unwrap();
    let line = status.lines().find(|line| line.starts_with("RssAnon:"));
    let kib = line.unwrap().split_whitespace().nth(1);
    kib.unwrap().parse().unwrap()
}

/// How many inodes the job says it has let go in all.
fn retired(place: &Place) -> usize {
    let log = place.log();
    let counts = log.lines().filter_map(|line| {
        let (_, count) = line.split_once("inodes left memory")?;
        // Between the name and the number there can be colors.
        let digits = count.rsplit(|c: char| !c.is_ascii_digit()).next()?;
        digits.parse::<usize>().ok()
    });
    counts.sum()
}

fn until_retired(place: &Place, count: usize) {
    let start = Instant::now();
    while retired(place) < count {
        let waited = start.elapsed();
        assert!(waited < Duration::from_secs(60), "{} left", retired(place));
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn start(place: &Place, server: &Server) -> Jjfsd {
    let mut command = place.command(Which::CoreVfs, server);
    command.env("RUST_LOG", "info,jjfsd=debug");
    place.start_command(Which::CoreVfs, &mut command)
}

/// Every round walks files that nobody has seen, as a crawler does. What stays
/// for a file is its time.
#[test]
fn a_crawl_does_not_fill_the_memory() {
    if !can_reclaim() {
        return;
    }
    const ROUNDS: usize = 6;
    const DIRS: usize = 50;
    const FILES: usize = 100;
    let mut tree = Tree::new();
    for round in 0..ROUNDS {
        for dir in 0..DIRS {
            for file in 0..FILES {
                tree = tree.file(&format!("{round}/dir{dir}/some-file-{file}"), "text");
            }
        }
    }
    let server = Server::new(&tree);
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let mut resident = vec![resident_kib(&jjfsd)];
    for round in 0..ROUNDS {
        let dir = place.mount().join(round.to_string());
        walk(&dir, true).unwrap();
        // Some can still be in use by the kernel.
        until_retired(&place, (round + 1) * DIRS * FILES * 9 / 10);
        resident.push(resident_kib(&jjfsd));
    }
    eprintln!(
        "MEASURED {ROUNDS} walks over {} new files each: {resident:?} KiB resident",
        DIRS * FILES
    );
    // The first round needs new room. Each later one gets what the one before
    // gave back, but for the times.
    let first = resident[1].saturating_sub(resident[0]);
    let later = resident[ROUNDS].saturating_sub(resident[1]);
    let kept_all = first * (ROUNDS as u64 - 1);
    assert!(
        later == 0 || later < kept_all / 2,
        "{later} KiB more, {first} at first"
    );
    stop(jjfsd);
}

#[test]
fn a_file_that_a_program_keeps_open_is_read_after_the_kernel_forgot_its_name() {
    if !can_reclaim() {
        return;
    }
    let mut tree = Tree::new().file("dir/open", "open text");
    for n in 0..1000 {
        tree = tree.file(&format!("dir/{n}"), "text");
    }
    let server = Server::new(&tree);
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let path = place.mount().join("dir/open");
    let mut open = fs::File::open(&path).unwrap();
    walk(&place.mount(), true).unwrap();
    until_retired(&place, 900);
    let mut text = String::new();
    open.read_to_string(&mut text).unwrap();
    assert_eq!(text, "open text");
    drop(open);
    // All that went is there again.
    walk(&place.mount(), false).unwrap();
    assert_eq!(fs::read(path).unwrap(), b"open text");
    assert_eq!(fs::read(place.mount().join("dir/7")).unwrap(), b"text");
    stop(jjfsd);
}

/// With other times, the next build after a `mv` compiles all of it once more.
#[test]
fn what_a_rename_moved_keeps_its_time_after_the_kernel_forgot_it() {
    if !can_reclaim() {
        return;
    }
    const FILES: usize = 300;
    const MOVE: &str = r#"
set -e
cd "$1"
ls -lR . > /dev/null
sleep 0.05
mv src moved
"#;
    const SHOW: &str = r#"
cd "$1"
stat -c '%n %y' moved moved/file moved/link moved/deep moved/deep/file || exit 1
ls -lR . > /dev/null
echo 2G > "/sys/fs/cgroup$(cut -d: -f3- /proc/self/cgroup)/memory.reclaim" 2> /dev/null
exit 0
"#;
    let mut tree = Tree::new()
        .file("src/file", "text")
        .symlink("src/link", "file")
        .file("src/deep/file", "text");
    for n in 0..FILES {
        tree = tree.file(&format!("src/{n}"), "text");
    }
    let server = Server::new(&tree);
    let place = Place::new();
    let mut command = writable::command(&place, &server);
    command.env("RUST_LOG", "info,jjfsd=debug");
    let jjfsd = place.start_command(Which::CoreVfs, &mut command);
    let run = |script: &str| {
        let output = in_a_cgroup(script, &place.mount(), "");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let first = run(&format!("({MOVE}) || exit 1\n{SHOW}"));
    until_retired(&place, FILES * 9 / 10);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(run(SHOW), first);
    crate::writing::kill(jjfsd);
}

/// With all that a program sees, and with the counts that the kernel has.
#[test]
fn what_was_changed_is_the_same_after_the_kernel_forgot_it() {
    if !can_reclaim() {
        return;
    }
    const FILES: usize = 500;
    // All in the cgroup: the kernel counts a file for who used it first.
    const CHANGE: &str = r#"
set -e
cd "$1/dir"
echo after > edited
rm gone
chmod 700 run
chmod 600 private
touch -d 2001-02-03 dated
mkdir new
for name in new/file new/file.o new/file.tmp; do
    echo "$name" > "$name"
    echo more >> "$name"
done
ln -s ../edited new/link
"#;
    const SHOW: &str = r#"
cd "$1"
ls -lAR --time-style=full-iso .
find . -type f | sort | xargs tail -n +1
echo 2G > "/sys/fs/cgroup$(cut -d: -f3- /proc/self/cgroup)/memory.reclaim" 2> /dev/null
exit 0
"#;
    let mut tree = Tree::new()
        .file(".gitignore", "*.o\n")
        .file("dir/.gitignore", "*.tmp\n")
        .file("dir/gone", "gone")
        .file("dir/edited", "before")
        .file("dir/run", "#!/bin/sh")
        .file("dir/private", "for me")
        .file("dir/dated", "old");
    for n in 0..FILES {
        tree = tree.file(&format!("dir/{n}"), "text");
    }
    let server = Server::new(&tree);
    let place = Place::new();
    let mut command = writable::command(&place, &server);
    command.env("RUST_LOG", "info,jjfsd=debug");
    let jjfsd = place.start_command(Which::CoreVfs, &mut command);

    let run = |script: &str| {
        let output = in_a_cgroup(script, &place.mount(), "");
        assert!(
            output.status.success() && output.stderr.is_empty(),
            "{output:?}"
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let before = run(&format!("({CHANGE}) || exit 1\n{SHOW}"));
    assert!(
        before.contains("after") && before.contains("new/file.tmp\nmore"),
        "{before}"
    );
    until_retired(&place, FILES * 9 / 10);
    assert_eq!(run(SHOW), before);
    stop_with(Left::Changes, &place, &mut command, jjfsd);
    let log = place.log();
    for wrong in ["forgotten too often", "that nobody uses"] {
        assert!(!log.contains(wrong), "{log}");
    }
}

/// Build tools compare the time of a directory. It stays as long as nothing in
/// the directory changes, for those that the tree has, new ones and ignored
/// ones. A restart may give the last two another time, once.
#[test]
fn the_time_of_a_directory_does_not_depend_on_who_forgot_it() {
    if !can_reclaim() {
        return;
    }
    const FILES: usize = 200;
    const MAKE: &str = r#"
set -e
cd "$1"
mkdir -p target/debug/deps new/deep
echo x > target/debug/x
echo x > new/deep/x
echo x > src/x
"#;
    const SHOW: &str = r#"
cd "$1"
stat -c '%n %y %z' . dir src src/deep target target/debug target/debug/deps new new/deep || exit 1
ls -lR . > /dev/null
echo 2G > "/sys/fs/cgroup$(cut -d: -f3- /proc/self/cgroup)/memory.reclaim" 2> /dev/null
exit 0
"#;
    let mut tree = Tree::new()
        .file(".gitignore", "target\n")
        .file("src/deep/file", "text");
    for n in 0..FILES {
        tree = tree.file(&format!("dir/{n}"), "text");
    }
    let server = Server::new(&tree);
    let place = Place::new();
    let mut command = writable::command(&place, &server);
    command.env("RUST_LOG", "info,jjfsd=debug");
    command.args(["--shutdown-wait", "1"]);
    let run = |script: &str| {
        let output = in_a_cgroup(script, &place.mount(), "");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
    run(MAKE);
    for start in 0..3 {
        let before = retired(&place);
        let first = run(SHOW);
        eprintln!("MEASURED start {start}:\n{first}");
        until_retired(&place, before + FILES * 9 / 10);
        for look in 0..3 {
            std::thread::sleep(Duration::from_millis(20));
            assert_eq!(run(SHOW), first, "start {start}, look {look}");
        }
        crate::writing::kill(jjfsd);
        jjfsd = place.start_command(Which::CoreVfs, &mut command);
    }
    crate::writing::kill(jjfsd);
}
