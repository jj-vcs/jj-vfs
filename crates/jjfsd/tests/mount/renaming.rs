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

//! Renames as programs do them.

use std::fs;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use rustix::fs::AtFlags;
use rustix::fs::CWD;
use rustix::fs::RenameFlags;
use rustix::fs::StatxFlags;
use rustix::fs::renameat_with;
use rustix::fs::statx;

use crate::checkouts::lines;
use crate::checkouts::start_which;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::jjfsd_guard::Jjfsd;
use crate::naming::until_bytes_files;
use crate::snapshots::attached;
use crate::snapshots::snapshot;
use crate::state_directory::lost_bytes;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::answers;
use crate::subject::both_as_recorded;
use crate::subject::can_mount;
use crate::subject::contents;
use crate::subject::stop;
use crate::subject::stop_with;
use crate::writable::command;
use crate::writable::start;

fn kill(mut jjfsd: Jjfsd) {
    jjfsd.kill().unwrap();
}

/// What each attempt gave: an errno, or 0.
fn rename_all(mount: &Path) -> Vec<(String, i32)> {
    let at = |name: &str| mount.join(name);
    for dir in ["made", "made/in", "empty", "target/dir"] {
        fs::create_dir(at(dir)).unwrap();
    }
    for file in [
        "made/x",
        "made/in/y",
        "made/z.tmp",
        "target/dir/o",
        "new.txt",
    ] {
        fs::write(at(file), file).unwrap();
    }
    fs::write(at("src/lib.rs"), "edited").unwrap();
    let mut results = Vec::new();
    let mut mv = |from: &str, to: &str, flags: RenameFlags| {
        let number = |name: &str| fs::symlink_metadata(at(name)).map(|it| it.ino()).ok();
        let before = number(from);
        let done = renameat_with(CWD, at(from), CWD, at(to), flags).map_err(io::Error::from);
        if done.is_ok() {
            assert_eq!(number(to), before, "{from} -> {to}");
        }
        let errno = done.map_or_else(|error| error.raw_os_error().unwrap(), |()| 0);
        results.push((format!("{from} -> {to} {flags:?}"), errno));
    };
    let plain = RenameFlags::empty();
    for (from, to) in [
        ("new.txt", "made/new.txt"),
        ("made/new.txt", "a.txt"),
        ("src/lib.rs", "made/lib.rs"),
        ("made/lib.rs", "src/lib.rs"),
        ("made", "src/made"),
        ("src/made/in", "empty"),
        ("target/dir", "target/dir2"),
        ("target/dir2/o", "target/o"),
        ("target/o", "visible.txt"),
        ("target", "target2"),
        ("target2", "target"),
        ("empty", "target/dir2"),
        ("src/made", "src/made/below"),
        ("src/made", "target"),
        ("src", "a.txt"),
        ("a.txt", "src"),
        ("none", "a.txt"),
        ("src", "moved"),
        ("moved/made", "made"),
        ("a.txt", ".jj/x"),
        (".jj", "x"),
    ] {
        mv(from, to, plain);
    }
    mv("visible.txt", "a.txt", RenameFlags::NOREPLACE);
    mv("visible.txt", "free.txt", RenameFlags::NOREPLACE);
    for (from, to) in [
        ("free.txt", "made/z.tmp"),
        ("target", "made/in"),
        ("made/in", "target"),
        ("moved", "moved/lib.rs"),
        ("free.txt", "none"),
        ("made", ".jj"),
    ] {
        mv(from, to, RenameFlags::EXCHANGE);
    }
    results
}

#[test]
fn names_move_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let mut seen = Vec::new();
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = crate::writing::with_an_ignored_file();
        let begin = || match which {
            Which::Legacy => place.start(which, &server),
            Which::CoreVfs => start(&place, &server),
        };
        let jjfsd = begin();
        let results = rename_all(&place.mount());
        let now = answers(&results) + &lines(&server, &place);
        if which == Which::CoreVfs {
            kill(jjfsd);
            let jjfsd = begin();
            let after = contents(&place.mount());
            for (path, bytes) in [
                ("a.txt", &b"new.txt"[..]),
                ("moved/lib.rs", b"edited"),
                ("made/x", b"made/x"),
                ("free.txt", b"made/z.tmp"),
                ("made/z.tmp", b"target/dir/o"),
            ] {
                let found = after.get(&place.mount().join(path));
                assert_eq!(found.map(|(found, _)| &found[..]), Some(bytes), "{path}");
            }
            kill(jjfsd);
        } else {
            kill(jjfsd);
        }
        seen.push(now);
    }
    both_as_recorded("names-that-move", &seen[0], &seen[1]);
}

/// What each process of this user has open below `dir`, or as its directory.
fn open_below(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for process in fs::read_dir("/proc").unwrap().flatten() {
        let process = process.path();
        let open = fs::read_dir(process.join("fd")).into_iter().flatten();
        let mut links: Vec<_> = open.flatten().map(|it| it.path()).collect();
        links.extend(["cwd", "root", "exe"].map(|name| process.join(name)));
        for link in links {
            let to = fs::read_link(&link).unwrap_or_default();
            if to.starts_with(dir) {
                let program = fs::read_to_string(process.join("cmdline")).unwrap_or_default();
                found.push(format!("{link:?} -> {to:?} in {program:?}"));
            }
        }
    }
    found
}

/// Readers of a file that others replace get the old content or the new one.
#[test]
fn a_file_that_is_replaced_is_always_there_and_whole() {
    const READERS: usize = 6;
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let mut command = command(&place, &server);
    command.env("RUST_LOG", "info,jjfsd::core_backends::retire=debug");
    let ours = place.start_command(Which::CoreVfs, &mut command);
    for (to, end) in [("t.o", "o"), ("t.txt", "txt"), ("a.txt", "txt")] {
        let path = place.mount().join(to);
        fs::write(&path, "content 0").unwrap();
        let done = AtomicBool::new(false);
        let reads: usize = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..READERS)
                .map(|_| {
                    scope.spawn(|| {
                        let mut reads = 0;
                        while !done.load(Ordering::SeqCst) {
                            let bytes = fs::read(&path).unwrap_or_else(|error| {
                                panic!("{to} after {reads} reads: {error:?}")
                            });
                            assert!(bytes.starts_with(b"content "), "{to}: {bytes:?}");
                            reads += 1;
                        }
                        reads
                    })
                })
                .collect();
            let write = scope.spawn(|| {
                for n in 0..300 {
                    let next = place.mount().join(format!("next{n}.{end}"));
                    fs::write(&next, format!("content {n}")).unwrap();
                    fs::rename(&next, &path).unwrap();
                }
            });
            let written = write.join();
            done.store(true, Ordering::SeqCst);
            let reads = readers.into_iter().map(|reader| reader.join().unwrap());
            let reads = reads.sum();
            written.unwrap();
            reads
        });
        eprintln!("MEASURED {to}: {reads} reads while it was replaced 300 times");
        assert!(reads > 300);
        assert_eq!(fs::read(&path).unwrap(), b"content 299");
    }
    // Nobody has the replaced ones open any more.
    // A program that another test starts can hold them for a while: it has
    // every open file of this process until it has closed them, and that waits
    // for any mount that answers late. If they stay, this says who has what
    // open, and the log what jjfsd counts.
    let left = std::panic::catch_unwind(|| until_bytes_files(&place, 3));
    if left.is_err() {
        eprintln!("open below the mount: {:#?}", open_below(&place.mount()));
        stop(ours);
        panic!("replaced files stay, see the log:\n{}", place.log());
    }
    stop_with(Left::Changes, &place, &mut command, ours);
    let ours = start(&place, &server);
    assert!(lost_bytes(&place.state()).is_empty());
    stop_with(Left::Changes, &place, &mut command, ours);
}

/// As editors save: a new file next to it, synced, and renamed over it.
#[test]
fn a_save_is_the_old_content_or_the_new_one_after_a_kill() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    for round in 0..6 {
        let place = Place::new();
        let ours = start(&place, &server);
        let mount = place.mount();
        let names = ["a.txt", "src/lib.rs", "src/main.rs", "out.tmp"];
        let (first, has_saved) = std::sync::mpsc::channel();
        let saved: Vec<Option<usize>> = std::thread::scope(|scope| {
            let editors: Vec<_> = names
                .iter()
                .map(|name| {
                    let (path, first) = (mount.join(name), first.clone());
                    scope.spawn(move || {
                        let mut saved = None;
                        for n in 0.. {
                            let next = path.with_extension("next");
                            let save = fs::write(&next, format!("saved {n}"))
                                .and_then(|()| File::open(&next)?.sync_all())
                                .and_then(|()| fs::rename(&next, &path));
                            if save.is_err() {
                                break;
                            }
                            saved = Some(n);
                            if n == 0 {
                                first.send(()).unwrap();
                            }
                        }
                        saved
                    })
                })
                .collect();
            for _ in names {
                has_saved.recv_timeout(Duration::from_secs(20)).unwrap();
            }
            std::thread::sleep(Duration::from_millis(50 * round));
            kill(ours);
            editors.into_iter().map(|it| it.join().unwrap()).collect()
        });
        let ours = start(&place, &server);
        for (name, saved) in names.iter().zip(saved) {
            let saved = saved.expect("a save");
            let found = String::from_utf8(fs::read(mount.join(name)).unwrap()).unwrap();
            // The one that the kill met may have come through.
            let good = [format!("saved {saved}"), format!("saved {}", saved + 1)];
            assert!(good.contains(&found), "{name}: {found}, not {good:?}");
            eprintln!("MEASURED {name}: {saved} saves, then {found}");
        }
        stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
    }
}

/// A file that is not ignored, moved to an ignored name that is taken. No
/// snapshot has seen either of them, so only the index knows whose bytes are
/// whose.
#[test]
fn a_visible_file_over_an_ignored_one_is_there_after_a_kill() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file(".gitignore", "*.o\n"));
    let place = Place::new();
    let at = |name: &str| place.mount().join(name);
    let ours = start(&place, &server);
    fs::write(at("t.o"), "ignored").unwrap();
    fs::write(at("v.txt"), "visible").unwrap();
    fs::rename(at("v.txt"), at("t.o")).unwrap();
    kill(ours);

    let ours = start(&place, &server);
    assert_eq!(fs::read(at("t.o")).unwrap(), b"visible");
    assert!(!at("v.txt").exists());
    // The kill can come before the replaced bytes are deleted. They are all
    // that is set aside then.
    for path in lost_bytes(&place.state()) {
        assert_eq!(fs::read(&path).unwrap(), b"ignored", "{path:?}");
    }
    kill(ours);
}

/// The same, but surely in between: a path handle is a lookup without an open.
#[test]
fn a_replaced_file_that_was_looked_up_can_still_be_opened() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    for (name, next) in [("t.o", "n.o"), ("t.txt", "n.txt"), ("a.txt", "n.txt")] {
        let (path, next) = (place.mount().join(name), place.mount().join(next));
        fs::write(&path, "old").unwrap();
        let mut options = File::options();
        let options = options.read(true).custom_flags(libc::O_PATH);
        let found = options.open(&path).unwrap();
        fs::write(&next, "new").unwrap();
        fs::rename(&next, &path).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let again = format!("/proc/self/fd/{}", found.as_raw_fd());
        assert_eq!(fs::read(&again).unwrap(), b"old", "{name}");
        assert_eq!(fs::read(&path).unwrap(), b"new", "{name}");
    }
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// Maps two files, moves the first, puts another over the second, and stores
/// into both mappings before and after. Prints what each file has at the end.
/// A program of its own, so that the test needs no `mmap`.
const MAPS_AND_RENAMES: &str = r#"
import mmap, os, sys
os.chdir(sys.argv[1])
def mapped(name):
    with open(name, "wb") as file: file.write(b"." * 4096)
    fd = os.open(name, os.O_RDWR)
    return fd, mmap.mmap(fd, 4096)
for end in ["o", "txt"]:
    moved, moved_map = mapped("moved." + end)
    old, old_map = mapped("old." + end)
    with open("next." + end, "wb") as file: file.write(b"next")
    moved_map[0:6] = old_map[0:6] = b"BEFORE"
    os.rename("moved." + end, "src/moved." + end)
    os.rename("next." + end, "old." + end)
    moved_map[10:15] = old_map[10:15] = b"AFTER"
    moved_map.flush(); old_map.flush()
    os.fsync(moved); os.fsync(old)
    for data in [open("src/moved." + end, "rb").read(), os.pread(old, 4096, 0)]:
        assert data == b"BEFORE....AFTER" + b"." * 4081, data[:20]
    assert open("old." + end, "rb").read() == b"next"
print("done")
"#;

#[test]
fn what_is_stored_through_a_mapping_stays_with_the_renamed_file() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let mut program = Command::new("python3");
    let output = program.args(["-c", MAPS_AND_RENAMES]).arg(place.mount());
    let output = output.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    kill(ours);
    let ours = start(&place, &server);
    for end in ["o", "txt"] {
        let moved = fs::read(place.mount().join(format!("src/moved.{end}"))).unwrap();
        assert_eq!((moved.len(), &moved[..15]), (4096, &b"BEFORE....AFTER"[..]));
        let old = fs::read(place.mount().join(format!("old.{end}"))).unwrap();
        assert_eq!(old, b"next");
    }
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

/// As in the test of the writes: the state directory is on a disk of 1 MiB.
const FULL_DISK: &str = r#"
set -u
state=$1; mount=$2; shift 2
fail() { echo "FAILED: $*"; kill -9 $pid; exit 1; }
start() {
    "$@" & pid=$!
    for _ in $(seq 300); do mountpoint -q "$mount" && return; sleep 0.1; done
    fail "no mount"
}
mkdir -p "$state"; mount -t tmpfs -o size=1m tmpfs "$state" || exit 77
start "$@"
cd "$mount"
# The line of a rename to a long name is long, so that it does not fit into
# what is left of the last block when another one did not.
long=$(printf 'n%.0s' $(seq 200)); two=$(printf 't%.0s' $(seq 210)).o
echo one > one.o; echo two > "$two"; echo new > new.txt; mkdir dir; echo in > dir/in.txt
dd if=/dev/zero bs=4k count=1000 of=fill.o status=none 2> /dev/null && fail "it is not full"
# The index has room up to the end of its last block, and a reserve.
n=0
while mv one.o "$long.o" 2> "$state/../mv" && mv "$long.o" one.o 2> "$state/../mv"; do
    n=$((n + 1)); [ $n -lt 2000 ] || fail "never refused"
done
grep -q "No space left" "$state/../mv" || fail "$(cat "$state/../mv")"
[ -e one.o ] && from=one.o to=$long.o || from=$long.o to=one.o
check() {
    [ "$(cat "$from" "$two" new.txt dir/in.txt | tr '\n' ' ')" = "one two new in " ] || fail "$1"
    [ ! -e "$to" ] || fail "$1: both names"
}
check "after the refusal"
mv -T "$from" "$to" 2> /dev/null && fail "room after all"
mv -T "$from" "$two" 2> /dev/null && fail "room to replace"
check "after more refusals"
rm fill.o
for _ in $(seq 50); do mv "$from" "$to" 2> /dev/null && break; sleep 0.1; done
[ "$(cat "$to")" = one ] || fail "no rename with room"
mv "$to" "$two" || fail "no replacement with room"
mv dir moved || fail "no directory with room"
# Bytes whose record is gone already would go to lost-* at the next start. Three
# files are left.
for _ in $(seq 100); do [ $(ls "$state/overlay/data" | wc -l) -le 3 ] && break; sleep 0.1; done
cd /; kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"

start "$@"
cd "$mount"
[ "$(cat "$two" new.txt moved/in.txt | tr '\n' ' ')" = "one new in " ] || fail "after the kill"
[ ! -e "$from" ] && [ ! -e "$to" ] && [ ! -e dir ] || fail "an old name is back"
ls "$state" | grep -q lost- && fail "something was set aside"
cd /; kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"
echo "DONE, refused after $n rounds"
"#;

#[test]
fn a_full_disk_refuses_a_rename_and_both_names_stay() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let jjfsd = command(&place, &server);
    let mut namespace = Command::new("unshare");
    namespace
        .args([
            "-rm",
            "--propagation",
            "slave",
            "timeout",
            "100",
            "bash",
            "-c",
            FULL_DISK,
            "-",
        ])
        .args([place.state(), place.mount()])
        .arg(jjfsd.get_program())
        .args(jjfsd.get_args())
        .env("RUST_LOG", "info");
    let output = namespace.output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    if output.status.code() == Some(77) || (output.stdout.is_empty() && !output.status.success()) {
        eprintln!("skipped: no mount namespace: {output:?}");
        assert!(
            std::env::var_os("JJ_VFS_REQUIRE_E2E").is_none(),
            "{output:?}"
        );
        return;
    }
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("DONE"), "{text}\n{errors}");
    eprintln!("MEASURED {text}");
}

/// The mtime and the ctime, as jjfsd has them and not as the kernel knows them.
fn times(path: &Path) -> [(i64, u32); 2] {
    let flags = AtFlags::SYMLINK_NOFOLLOW | AtFlags::STATX_FORCE_SYNC;
    let found = statx(CWD, path, flags, StatxFlags::BASIC_STATS).unwrap();
    [found.stx_mtime, found.stx_ctime].map(|time| (time.tv_sec, time.tv_nsec))
}

/// Most Linux file systems give a renamed file a new ctime. Neither binary
/// does, and the next snapshot does it only to a file that had a visible name
/// meanwhile.
#[test]
fn what_is_ignored_keeps_its_times_over_a_rename_with_both() {
    if !can_mount() {
        return;
    }
    let (plain, exchange) = (RenameFlags::empty(), RenameFlags::EXCHANGE);
    for which in [Which::Legacy, Which::CoreVfs] {
        let mut server = Server::new(&workspace_tree());
        let place = Place::new();
        let at = |name: &str| place.mount().join(name);
        let jjfsd = start_which(which, &place, &server);
        let mut session = attached(&mut server);
        for dir in ["target", "target/sub"] {
            fs::create_dir(at(dir)).unwrap();
        }
        for n in 0..6 {
            fs::write(at(&format!("target/file{n}")), "text").unwrap();
            symlink("to", at(&format!("target/link{n}"))).unwrap();
            fs::create_dir(at(&format!("target/dir{n}"))).unwrap();
        }

        let mut last = Vec::new();
        let mut rename = |from: &str, to: &str, flags: RenameFlags| {
            let mut moved = vec![(from, to)];
            if flags == exchange {
                moved.push((to, from));
            }
            let before: Vec<_> = moved.iter().map(|(from, _)| times(&at(from))).collect();
            // More than the kernel's clock is coarse.
            std::thread::sleep(Duration::from_millis(30));
            renameat_with(CWD, at(from), CWD, at(to), flags).unwrap();
            for ((from, to), before) in moved.into_iter().zip(before) {
                assert_eq!(times(&at(to)), before, "{which:?}: {from} -> {to}");
                last.push((to.to_owned(), before));
            }
        };
        for kind in ["file", "link", "dir"] {
            let name = |n: usize| format!("target/{kind}{n}");
            rename(&name(0), &format!("target/{kind}"), plain);
            rename(&name(1), &format!("target/sub/{kind}"), plain);
            rename(&name(2), &name(3), plain);
            rename(&name(4), &name(5), exchange);
            rename(&format!("target/{kind}"), &format!("visible-{kind}"), plain);
            rename(&format!("visible-{kind}"), &name(0), plain);
        }

        std::thread::sleep(Duration::from_millis(30));
        snapshot(&server, &mut session).unwrap();
        // Of what was renamed twice, only the last name is there.
        last.retain(|(name, _)| fs::symlink_metadata(at(name)).is_ok());
        assert_eq!(last.len(), 3 * 5);
        for (name, before) in last {
            let now = times(&at(&name));
            assert_eq!(now[0], before[0], "{which:?}: {name}");
            let is_new = now[1] > before[1];
            assert_eq!(is_new, name == "target/file0", "{which:?}: {name}");
            assert!(is_new || now[1] == before[1], "{which:?}: {name}");
        }
        kill(jjfsd);
    }
}

/// `.jj` does not move, not even over a directory that is not empty, which
/// the kernel leaves to jjfsd.
#[test]
fn the_marker_does_not_move_over_a_directory_that_is_not_empty() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let jjfsd = start(&place, &server);
    let at = |name: &str| place.mount().join(name);
    fs::create_dir(at("full")).unwrap();
    fs::write(at("full/f"), b"f").unwrap();
    let error = fs::rename(at(".jj"), at("full")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    assert!(at(".jj/repo").is_dir() && at("full/f").is_file());
    kill(jjfsd);
}
