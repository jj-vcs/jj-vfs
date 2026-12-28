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
//! Changes of files on a writable mount, and what is left of them when
//! something goes wrong: every write that was answered is there again, whoever
//! serves the state directory next.

use std::fs;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use rustix::process::Pid;
use rustix::process::Resource;
use rustix::process::Signal;
use rustix::process::kill_process;

use crate::checkouts::lines;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::jjfsd_guard::Jjfsd;
use crate::remote::RemoteDaemon;
use crate::remote::big;
use crate::state_directory::lost;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::both_as_recorded;
use crate::subject::can_mount;
use crate::subject::end_default;
use crate::subject::freeze;
use crate::subject::stop_with;
use crate::subject::within;
use crate::writable::command;
use crate::writable::shown;
use crate::writable::start;

/// Longer than any change may take that fails.
const FAILS_WITHIN: Duration = Duration::from_secs(60);

pub fn open_to_write(path: impl AsRef<Path>) -> io::Result<File> {
    File::options().write(true).open(path)
}

fn chmod(path: impl AsRef<Path>, mode: u32) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

/// `kill -9`. The guard removes the dead mount.
pub fn kill(mut jjfsd: Jjfsd) {
    jjfsd.kill().unwrap();
}

/// Changes files in every way there is.
pub fn change_files(mount: &Path) {
    let at = |name: &str| mount.join(name);
    let file = File::options().read(true).write(true).open(at("a.txt"));
    let mut file = file.unwrap();
    file.write_all_at(b"PH", 2).unwrap();
    file.write_all_at(b"far", 5000).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut read = Vec::new();
    file.read_to_end(&mut read).unwrap();
    assert_eq!((read.len(), &read[..5]), (5003, &b"alPHa"[..]));
    file.set_len(6).unwrap();
    file.write_all(b"end").unwrap();
    file.sync_data().unwrap();
    file.sync_all().unwrap();
    File::open(mount).unwrap().sync_all().unwrap();

    // Two handles see each other's bytes.
    let mut one = File::options().append(true).open(at("src/lib.rs")).unwrap();
    one.write_all(b" one").unwrap();
    let mut two = File::options().append(true).open(at("src/lib.rs")).unwrap();
    two.write_all(b" two").unwrap();
    one.write_all(b" three").unwrap();
    assert_eq!(fs::read(at("src/lib.rs")).unwrap(), b"lib one two three");

    fs::write(at("src/main.rs"), "all new").unwrap();
    chmod(at("src/main.rs"), 0o4755).unwrap();
    chmod(at("src/deep/x"), 0o755).unwrap();
    chmod(at(".gitignore"), 0o600).unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let times = fs::FileTimes::new().set_accessed(old).set_modified(old);
    open_to_write(at("src/deep/x"))
        .unwrap()
        .set_times(times)
        .unwrap();
    let stat = fs::metadata(at("src/deep/x")).unwrap();
    assert_eq!((stat.mtime(), stat.atime()), (1_000_000, 1_000_000));

    // Ignored files.
    fs::write(at("target/out"), "built again").unwrap();
    chmod(at("target/out"), 0o700).unwrap();
}

/// A tree with a place where the default jjfsd has made an ignored file.
pub fn with_an_ignored_file() -> Place {
    crate::left_behind::left("one-file")
}

#[test]
fn files_change_as_with_the_default_jjfsd_and_stay_after_a_kill() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = with_an_ignored_file();
    let legacy = place.start(Which::Legacy, &server);
    change_files(&place.mount());
    let default = lines(&server, &place);
    end_default(legacy);

    let place = with_an_ignored_file();
    let ours = start(&place, &server);
    change_files(&place.mount());
    let expected = shown(&place);
    both_as_recorded("files-that-change", &default, &lines(&server, &place));
    kill(ours);
    // The mode of a file that has not changed is only in memory, in both.
    let mut expected = expected;
    let rules = expected.iter_mut().find(|(name, ..)| name == ".gitignore");
    rules.unwrap().1 = libc::S_IFREG | 0o644;
    let ours = start(&place, &server);
    assert_eq!(shown(&place), expected);
    kill(ours);
    let legacy = place.start(Which::Legacy, &server);
    assert_eq!(shown(&place), expected);
    end_default(legacy);
    assert!(lost(&place.state()).is_empty());
}

/// The kernel asks for that itself.
#[test]
fn a_write_by_another_user_takes_the_setuid_bit_away() {
    if !can_mount() || rustix::process::geteuid().is_root() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let path = place.mount().join("a.txt");
    chmod(&path, 0o6777).unwrap();
    let mode = || fs::metadata(&path).unwrap().mode() & 0o7777;
    assert_eq!(mode(), 0o6777);
    open_to_write(&path).unwrap().write_all(b"x").unwrap();
    assert_eq!(mode(), 0o777);
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// The kernel writes such pages later, when the program is long gone.
#[test]
fn a_shared_mapping_writes_as_with_the_default_jjfsd() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let script = "import mmap, sys\nf = open(sys.argv[1], 'r+b')\nm = mmap.mmap(f.fileno(), \
                  0)\nm[0:2] = b'AL'\nm.close()\n";
    let mut results = Vec::new();
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = Place::new();
        let jjfsd = match which {
            Which::Legacy => place.start(which, &server),
            Which::CoreVfs => start(&place, &server),
        };
        let path = place.mount().join("a.txt");
        let mut mapped = Command::new("python3");
        let Ok(output) = mapped.args(["-c", script]).arg(&path).output() else {
            eprintln!("skipped: no python3");
            return;
        };
        let read = fs::read(&path).unwrap();
        results.push((output.status.success(), read));
        crate::subject::end_with(Left::Changes, which, &place, &server, jjfsd);
    }
    assert_eq!(results[0], results[1]);
    assert_eq!(results[1], (true, b"ALpha".to_vec()));
}

/// Each thread has a handle and some bytes of its own in the same two files,
/// one that has not changed yet and one that has. Others read, `chmod` and stat
/// them all the while. With several request threads, that is served in
/// parallel.
#[test]
fn changes_of_one_file_from_many_threads_keep_every_byte() {
    const THREADS: usize = 8;
    const WRITES: usize = 64;
    if !can_mount() {
        return;
    }
    let old = vec![b'.'; THREADS * WRITES * 8];
    let tree = Tree::new()
        .file("new", old.clone())
        .file("old", old.clone());
    let server = Server::new(&tree);
    for _ in 0..5 {
        let place = Place::new();
        let ours = start(&place, &server);
        let at = |name: &str| place.mount().join(name);
        open_to_write(at("old"))
            .unwrap()
            .set_len(old.len() as u64 - 1)
            .unwrap();
        let begin = std::sync::Barrier::new(THREADS + 1);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (begin, paths) = (&begin, [at("new"), at("old")]);
                scope.spawn(move || {
                    let files = paths.map(|path| open_to_write(path).unwrap());
                    begin.wait();
                    for write in 0..WRITES {
                        let place = (write * THREADS + thread) * 8;
                        let bytes = format!("{thread:03}-{write:03}\n");
                        for file in &files {
                            file.write_all_at(bytes.as_bytes(), place as u64).unwrap();
                        }
                    }
                });
            }
            begin.wait();
            for round in 0..100 {
                for name in ["new", "old"] {
                    chmod(at(name), if round % 2 == 0 { 0o755 } else { 0o644 }).unwrap();
                    let len = fs::read(at(name)).unwrap().len();
                    assert!(len >= old.len() - 1, "{name} was cut to {len}");
                    assert!(fs::metadata(at(name)).unwrap().len() >= len as u64);
                }
            }
        });
        let expected: Vec<u8> = (0..THREADS * WRITES)
            .flat_map(|n| format!("{:03}-{:03}\n", n % THREADS, n / THREADS).into_bytes())
            .collect();
        for name in ["new", "old"] {
            assert!(fs::read(at(name)).unwrap() == expected, "{name}");
        }
        let before = shown(&place);
        kill(ours);
        let ours = start(&place, &server);
        assert_eq!(shown(&place), before);
        kill(ours);
    }
}

/// Like the log of several processes: each thread opens the file itself. What
/// was answered is there after a kill, once and in the order of its writer.
#[test]
fn appends_of_many_writers_are_all_there_after_a_kill() {
    const WRITERS: usize = 8;
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let mut checked = 0;
    for round in 0..6 {
        let place = Place::new();
        let ours = start(&place, &server);
        let path = place.mount().join("a.txt");
        // The kill comes after every open, however slow the machine is.
        let opened = Arc::new(Barrier::new(WRITERS + 1));
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                let (path, opened) = (path.clone(), opened.clone());
                std::thread::spawn(move || {
                    let mut file = File::options().append(true).open(path).unwrap();
                    opened.wait();
                    // One write for each.
                    let line = |n| format!("{writer}-{n:06}\n").into_bytes();
                    (0..)
                        .take_while(|n| file.write_all(&line(*n)).is_ok())
                        .count()
                })
            })
            .collect();
        opened.wait();
        std::thread::sleep(Duration::from_millis(40 + round * 20));
        kill(ours);
        let answered = writers.into_iter().map(|writer| writer.join().unwrap());
        let answered: Vec<usize> = answered.collect();
        for which in [Which::CoreVfs, Which::Legacy] {
            let jjfsd = match which {
                Which::CoreVfs => start(&place, &server),
                Which::Legacy => place.start(which, &server),
            };
            let read = fs::read_to_string(&path).unwrap();
            let lines = read.strip_prefix("alpha").unwrap();
            // The kill can cut the last one, which nobody was told of.
            for (writer, answered) in answered.iter().enumerate() {
                let own = lines.lines().filter(|line| line.len() == 8);
                let own: Vec<_> = own
                    .filter(|line| line.starts_with(&format!("{writer}-")))
                    .collect();
                assert!(
                    own.len() >= *answered,
                    "{writer}: {} of {answered}",
                    own.len()
                );
                let expected = (0..own.len()).map(|n| format!("{writer}-{n:06}"));
                assert!(own.into_iter().eq(expected), "writer {writer}");
            }
            kill(jjfsd);
        }
        checked += answered.iter().sum::<usize>();
    }
    eprintln!("MEASURED {checked} answered appends were checked");
    assert!(checked > 0);
}

/// Writers that note each write once it is answered, and a kill in between.
#[test]
fn every_answered_write_is_there_after_a_kill() {
    const FILES: usize = 4;
    if !can_mount() {
        return;
    }
    let mut tree = Tree::new();
    for n in 0..FILES {
        tree = tree.file(&format!("f{n}"), vec![0xff; 4 << 10]);
    }
    let server = Server::new(&tree);
    let mut written_in_all = 0;
    for round in 0..12 {
        let place = Place::new();
        let ours = start(&place, &server);
        let answered: Vec<_> = (0..FILES).map(|_| Arc::new(AtomicU64::new(0))).collect();
        let writers: Vec<_> = answered
            .iter()
            .enumerate()
            .map(|(n, answered)| {
                let (path, answered) = (place.mount().join(format!("f{n}")), answered.clone());
                std::thread::spawn(move || {
                    let file = open_to_write(path)?;
                    for at in 0.. {
                        file.write_all_at(&u64::to_le_bytes(at), at * 8)?;
                        answered.store(at + 1, Ordering::SeqCst);
                    }
                    io::Result::Ok(())
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(5 + round * 10));
        kill(ours);
        for writer in writers {
            let error = writer.join().unwrap().unwrap_err();
            let gone = [libc::ENOTCONN, libc::ECONNABORTED, libc::EIO];
            assert!(gone.contains(&error.raw_os_error().unwrap()), "{error}");
        }
        // Both must find the same, in either order.
        for which in [round % 2, 1 - round % 2] {
            let jjfsd = match which {
                0 => start(&place, &server),
                _ => place.start(Which::Legacy, &server),
            };
            for (n, answered) in answered.iter().enumerate() {
                let bytes = fs::read(place.mount().join(format!("f{n}"))).unwrap();
                assert!(bytes.len() >= 4 << 10, "{n} was cut");
                let answered = answered.load(Ordering::SeqCst);
                written_in_all += answered;
                for at in 0..answered {
                    let here = &bytes[at as usize * 8..][..8];
                    assert_eq!(here, u64::to_le_bytes(at), "round {round}, file {n}, {at}");
                }
                // The rest is as in the tree, but for the write that was cut
                // off.
                let rest = bytes.get(answered as usize * 8 + 8..).unwrap_or_default();
                assert!(rest.iter().all(|byte| *byte == 0xff), "{n}");
            }
            kill(jjfsd);
        }
    }
    eprintln!(
        "MEASURED {} answered writes were checked",
        written_in_all / 2
    );
    assert!(written_in_all > 0);
}

fn command_on(daemon: &RemoteDaemon, place: &Place) -> Command {
    place.writable_command_to(&daemon.socket(), &place.state())
}

fn start_on(daemon: &RemoteDaemon, place: &Place) -> Jjfsd {
    place.start_command(Which::CoreVfs, &mut command_on(daemon, place))
}

#[test]
fn a_frozen_or_killed_daemon_fails_first_changes_only_and_changes_nothing() {
    if !can_mount() {
        return;
    }
    let mut daemon = RemoteDaemon::start(Some(Duration::from_millis(20)));
    let place = Place::new();
    let ours = start_on(&daemon, &place);
    let at = |name: &str| place.mount().join(name);
    open_to_write(at("a.txt")).unwrap().write_all(b"A").unwrap();
    for name in ["big-0", "big-1", "big-2"] {
        fs::metadata(at(name)).unwrap();
    }

    // Frozen in the middle of the content.
    let path = at("big-0");
    let write = std::thread::spawn(move || open_to_write(path).unwrap().write_all(b"new"));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!write.is_finished(), "jj-daemon was not slow");
    daemon.freeze();
    // What has its bytes here goes on, and so does what needs none.
    let (changed, emptied) = (at("a.txt"), at("big-1"));
    let (_, took) = within(Duration::from_secs(5), move || {
        let file = open_to_write(changed).unwrap();
        file.write_all_at(b"PHA!", 1).unwrap();
        fs::write(emptied, "short").unwrap();
    });
    eprintln!("MEASURED writes that need no jj-daemon while it is frozen: {took:?}");
    let (result, took) = within(FAILS_WITHIN, move || write.join().unwrap());
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO));
    eprintln!("MEASURED first write while jj-daemon is frozen: EIO after {took:?}");
    daemon.thaw();

    daemon.kill();
    let path = at("big-2");
    let (result, took) = within(FAILS_WITHIN, move || {
        open_to_write(path).unwrap().write_all(b"new")
    });
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO));
    eprintln!("MEASURED first write without jj-daemon: EIO after {took:?}");
    daemon.start_again();
    std::thread::sleep(Duration::from_millis(1100));
    let data = fs::read_dir(place.state().join("overlay/data")).unwrap();
    assert_eq!(data.count(), 2, "a change that failed has left bytes");
    assert!(fs::read(at("big-0")).unwrap() == big(0));
    open_to_write(at("big-2"))
        .unwrap()
        .write_all(b"new")
        .unwrap();
    let mut expected = big(2);
    expected[..3].copy_from_slice(b"new");
    kill(ours);

    let ours = start_on(&daemon, &place);
    assert!(fs::read(at("big-0")).unwrap() == big(0));
    assert_eq!(fs::read(at("big-1")).unwrap(), b"short");
    assert!(fs::read(at("big-2")).unwrap() == expected);
    assert_eq!(fs::read(at("a.txt")).unwrap(), b"APHA!");
    assert!(lost(&place.state()).is_empty());
    stop_with(
        Left::Changes,
        &place,
        &mut command_on(&daemon, &place),
        ours,
    );
}

/// A write only waits until jjfsd goes on.
#[test]
fn writes_wait_for_a_frozen_jjfsd() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let path = place.mount().join("a.txt");
    let file = open_to_write(&path).unwrap();
    file.write_all_at(b"0", 0).unwrap();
    let process = Pid::from_child(&ours);
    freeze(process);
    let write = std::thread::spawn(move || file.write_all_at(b"1", 1));
    std::thread::sleep(Duration::from_millis(300));
    assert!(!write.is_finished());
    kill_process(process, Signal::CONT).unwrap();
    write.join().unwrap().unwrap();
    kill(ours);
    let ours = start(&place, &server);
    assert_eq!(fs::read(&path).unwrap(), b"01pha");
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// The limit counts what is open already, so a low one refuses every new file.
#[test]
fn without_free_descriptors_changes_fail_and_change_nothing() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let at = |name: &str| place.mount().join(name);
    let changed = open_to_write(at("src/main.rs")).unwrap();
    changed.write_all_at(b"M", 0).unwrap();
    let before = shown(&place);
    let limit = |soft| {
        let mut limits = rustix::process::getrlimit(Resource::Nofile);
        limits.current = soft;
        rustix::process::prlimit(Some(Pid::from_child(&ours)), Resource::Nofile, limits).unwrap();
    };
    limit(Some(3));
    let refused = [
        changed.write_all_at(b"X", 0),
        changed.set_len(1),
        open_to_write(at("a.txt")).and_then(|file| file.write_all_at(b"X", 0)),
        open_to_write(at("src/lib.rs")).and_then(|file| file.set_len(0)),
        chmod(at("src/deep/x"), 0o755),
    ];
    limit(Some(1024));
    for (n, result) in refused.into_iter().enumerate() {
        let error = result.expect_err(&n.to_string());
        assert_eq!(error.raw_os_error(), Some(libc::EMFILE), "{n}: {error}");
    }
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(shown(&place), before);
    open_to_write(at("a.txt")).unwrap().write_all(b"A").unwrap();
    changed.write_all_at(b"N", 0).unwrap();
    let after = shown(&place);
    kill(ours);
    let ours = start(&place, &server);
    assert_eq!(shown(&place), after);
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// Runs in a mount namespace of its own, where the state directory is on a disk
/// of 1 MiB. `$1` is that directory, `$2` the mount, the rest starts jjfsd.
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
printf AL | dd of=a.txt conv=notrunc status=none || fail "a write with room"
# Until it is full, and then the last blocks one byte at a time.
dd if=/dev/zero bs=4k count=1000 of=src/lib.rs conv=notrunc 2> "$state/../dd" && fail "it is not full"
grep -q "No space left" "$state/../dd" || fail "$(cat "$state/../dd")"
kept=$(stat -c %s src/lib.rs)
[ "$(cat a.txt)" = ALpha ] || fail "a.txt changed"
# The first change of a file has no room for its content.
printf X | dd of=big conv=notrunc status=none 2> "$state/../dd" && fail "room for big"
grep -q "No space left" "$state/../dd" || fail "$(cat "$state/../dd")"
[ "$(sha256sum < big)" = "$BIG_SUM" ] || fail "big changed"
# What is there can still be written over.
printf ph | dd of=a.txt bs=1 seek=2 conv=notrunc status=none || fail "no write in place"
sum=$(sha256sum < src/lib.rs)
cd /; kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"

start "$@"
cd "$mount"
[ "$(cat a.txt)" = ALpha ] || fail "a.txt after the kill: $(cat a.txt)"
[ "$(stat -c %s src/lib.rs)" = "$kept" ] || fail "lib.rs has another size"
[ "$(sha256sum < src/lib.rs)" = "$sum" ] || fail "lib.rs has other bytes"
[ "$(sha256sum < big)" = "$BIG_SUM" ] || fail "big after the kill"
# With room again everything works.
: > src/lib.rs || fail "it cannot be emptied"
printf X | dd of=big conv=notrunc status=none || fail "no room for big"
cd /; kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"

start "$@"
cd "$mount"
[ "$(head -c 1 big)" = X ] || fail "the write to big is gone"
[ "$(stat -c %s big src/lib.rs | tr '\n' ' ')" = "300000 0 " ] || fail "sizes at the end"
ls "$state" | grep -q lost- && fail "something was set aside"
cd /; kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"
echo "DONE, lib.rs grew to $kept"
"#;

#[test]
fn a_full_disk_refuses_writes_and_loses_none() {
    if !can_mount() {
        return;
    }
    let content: Vec<u8> = (0..300_000_u32).map(|n| (n % 251) as u8).collect();
    let copy = tempfile::NamedTempFile::new().unwrap();
    fs::write(copy.path(), &content).unwrap();
    let mut sum = Command::new("sha256sum");
    let sum = sum.stdin(copy.reopen().unwrap()).output().unwrap();
    let sum = String::from_utf8(sum.stdout).unwrap();
    let server = Server::new(&workspace_tree().file("big", content));
    let place = Place::new();
    let jjfsd = command(&place, &server);
    let mut namespace = Command::new("unshare");
    namespace
        .args([
            "-rm",
            "--propagation",
            "slave",
            "bash",
            "-c",
            FULL_DISK,
            "-",
        ])
        .args([place.state(), place.mount()])
        .arg(jjfsd.get_program())
        .args(jjfsd.get_args())
        .env("BIG_SUM", sum.trim_end())
        .env("RUST_LOG", "info");
    let (output, _) = within(Duration::from_secs(120), move || namespace.output());
    let output = output.unwrap();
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
    eprintln!("{text}");
}

/// What `ls` shows of the time of the last change of a file, and of the last
/// change of its status.
fn times(path: &Path) -> (SystemTime, SystemTime) {
    let shown = fs::metadata(path).unwrap();
    let nanos = u32::try_from(shown.ctime_nsec()).unwrap();
    let changed = Duration::new(shown.ctime().try_into().unwrap(), nanos);
    (shown.modified().unwrap(), SystemTime::UNIX_EPOCH + changed)
}

/// A build runs again for a file with another time, and leaves out one whose
/// time went back. A restart changes no content, so it may change no time: not
/// of a file that the tree has too nor of a new one, after a clean stop nor
/// after a kill.
#[test]
fn a_restart_changes_the_time_of_no_changed_file() {
    if !can_mount() {
        return;
    }
    let whats = [
        "appended",
        "cut",
        "mode",
        "moved",
        "set",
        "set-later",
        "touched",
        "unlooked",
        "written",
    ];
    let tree = whats.iter().fold(Tree::new(), |tree, what| {
        tree.file(&format!("old-{what}"), "0123456789")
    });
    let server = Server::new(&tree);
    for is_killed in [true, false] {
        let place = Place::new();
        let mut ours = start(&place, &server);
        let at = |name: &str| place.mount().join(name);
        let mut names = vec!["new-empty".to_owned()];
        File::create(at("new-empty")).unwrap();
        for what in whats {
            fs::write(at(&format!("new-{what}")), "0123456789").unwrap();
            if what != "unlooked" {
                times(&at(&format!("old-{what}")));
            }
        }
        std::thread::sleep(Duration::from_millis(20));
        for kind in ["old", "new"] {
            let name = |what: &str| format!("{kind}-{what}");
            let path = |what: &str| at(&name(what));
            let set = |what: &str, time| {
                let times = fs::FileTimes::new().set_modified(time);
                open_to_write(path(what)).unwrap().set_times(times).unwrap();
            };
            for what in ["written", "moved", "set", "set-later", "touched"] {
                fs::write(path(what), "edited").unwrap();
            }
            let mut appended = File::options().append(true).open(path("appended")).unwrap();
            for _ in 0..3 {
                times(&path("appended"));
                appended.write_all(b"more").unwrap();
            }
            open_to_write(path("cut")).unwrap().set_len(3).unwrap();
            fs::rename(path("moved"), path("moved-to")).unwrap();
            for what in ["mode", "unlooked"] {
                chmod(path(what), 0o755).unwrap();
            }
            std::thread::sleep(Duration::from_millis(20));
            set(
                "set",
                SystemTime::UNIX_EPOCH + Duration::from_nanos(1_234_567_890),
            );
            set("set-later", SystemTime::now() + Duration::from_secs(1000));
            set("touched", SystemTime::now());
            names.extend(whats.map(|what| name(if what == "moved" { "moved-to" } else { what })));
        }
        let look = || {
            names
                .iter()
                .map(|name| times(&at(name)))
                .collect::<Vec<_>>()
        };
        let mut before = look();
        for restart in 1..=2 {
            std::thread::sleep(Duration::from_millis(20));
            if is_killed {
                kill(ours);
            } else {
                stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
            }
            ours = start(&place, &server);
            let after = look();
            for (name, (was, is)) in names.iter().zip(before.iter().zip(&after)) {
                let what = format!("{name} after restart {restart} (killed: {is_killed})");
                assert_eq!(is.0, was.0, "{what}");
                // Nothing keeps that one if jjfsd links or moves the bytes.
                assert!(is.1 >= was.1, "{what}: {:?} is before {:?}", is.1, was.1);
            }
            before = after;
        }
        kill(ours);
    }
}

/// The same without a pause anywhere, so with every way in which the ticks of
/// the kernel's clock can fall between a change, a look and the kill.
#[test]
fn a_time_seen_right_before_a_kill_is_shown_again() {
    const FILES: usize = 1500;
    if !can_mount() {
        return;
    }
    let tree = (0..FILES).fold(Tree::new(), |tree, n| tree.file(&format!("old{n}"), "old"));
    let server = Server::new(&tree);
    let place = Place::new();
    let ours = start(&place, &server);
    let at = |name: &str| place.mount().join(name);
    let mut seen = Vec::new();
    for n in 0..FILES {
        for name in [format!("old{n}"), format!("new{n}"), format!("empty{n}")] {
            // `fs::write` would cut the old one.
            let file = File::options().append(true).create(true).open(at(&name));
            let mut file = file.unwrap();
            if !name.starts_with("empty") {
                let first = file.metadata().unwrap().modified().unwrap();
                file.write_all(b"new").unwrap();
                let second = file.metadata().unwrap().modified().unwrap();
                assert!(second >= first, "{name}: {second:?} after {first:?}");
            }
            seen.push((times(&at(&name)), name));
        }
    }
    kill(ours);
    let ours = start(&place, &server);
    for (was, name) in seen {
        let is = times(&at(&name));
        assert_eq!(is.0, was.0, "{name}");
        assert!(is.1 >= was.1, "{name}: {:?} is before {:?}", is.1, was.1);
        let bytes: &[u8] = match &name[..3] {
            "old" => b"oldnew",
            "new" => b"new",
            _ => b"",
        };
        assert_eq!(fs::read(at(&name)).unwrap(), bytes, "{name}");
    }
    kill(ours);
}

/// The name of a file that was renamed and then touched is given to a new one.
/// After a restart that one shows its own time, and no other name's.
#[test]
fn a_restart_gives_no_file_the_time_of_what_had_its_name() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new()
        .file("by-write", "0123456789")
        .file("by-chmod", "0123456789")
        .file("by-rename", "0123456789")
        .symlink("link", "by-write");
    let server = Server::new(&tree);
    let place = Place::new();
    let ours = start(&place, &server);
    let at = |name: &str| place.mount().join(name);
    let names = ["by-write", "by-chmod", "by-rename", "link"];
    let pause = || std::thread::sleep(Duration::from_millis(20));
    for name in names {
        fs::symlink_metadata(at(name)).unwrap();
        fs::rename(at(name), at(&format!("{name}-2"))).unwrap();
        if name == "by-rename" {
            fs::write(at("other"), "the new one").unwrap();
            fs::rename(at("other"), at(name)).unwrap();
        } else {
            fs::write(at(name), "the new one").unwrap();
        }
    }
    pause();
    let touch = |name: &str| {
        let status = Command::new("touch").arg("-h").arg(at(name)).status();
        assert!(status.unwrap().success());
        fs::symlink_metadata(at(name)).unwrap().modified().unwrap()
    };
    let touched = names.map(|name| touch(&format!("{name}-2")));
    pause();
    for name in names {
        match name {
            "by-chmod" => chmod(at(name), 0o755).unwrap(),
            _ => fs::write(at(name), "the new one, edited").unwrap(),
        }
    }
    let before = names.map(|name| times(&at(name)).0);
    for (name, (before, touched)) in names.iter().zip(before.iter().zip(&touched)) {
        assert_ne!(before, touched, "{name}");
    }
    pause();
    kill(ours);
    let ours = start(&place, &server);
    assert_eq!(names.map(|name| times(&at(name)).0), before);
    kill(ours);
}

/// Both times are those of the change, however late somebody looks.
#[test]
fn the_first_look_at_a_change_is_no_change() {
    if !can_mount() {
        return;
    }
    let whats = ["written", "cut", "mode"];
    let tree = whats
        .iter()
        .fold(Tree::new(), |tree, what| tree.file(what, "0123456789"));
    let server = Server::new(&tree);
    let place = Place::new();
    let ours = start(&place, &server);
    let at = |name: &str| place.mount().join(name);
    let long = Duration::from_millis(200);
    for name in [&whats[..], &["new"]].concat() {
        let mut options = File::options();
        let file = options.write(true).create(true).truncate(false);
        let file = file.open(at(name));
        std::thread::sleep(long);
        let before = SystemTime::now();
        match name {
            "cut" => file.unwrap().set_len(3).unwrap(),
            "mode" => chmod(at(name), 0o755).unwrap(),
            _ => file.unwrap().write_all_at(b"edited", 0).unwrap(),
        }
        std::thread::sleep(2 * long);
        let (modified, changed) = times(&at(name));
        let is_of_the_change = |time| time > before - long && time < before + long;
        assert!(is_of_the_change(changed), "{name}: {changed:?}, {before:?}");
        if name != "mode" {
            assert!(is_of_the_change(modified), "{name}: {modified:?}");
        }
        assert_eq!(times(&at(name)), (modified, changed), "{name}");
    }
    kill(ours);
}

/// A write right after somebody saw the time of the one before. Nobody saw the
/// time of this one, so it may change with a restart, but not to before that.
#[test]
fn no_time_goes_back_behind_one_that_was_seen() {
    if !can_mount() {
        return;
    }
    let names: Vec<_> = (0..200).map(|number| format!("file-{number}")).collect();
    let tree = names.iter().step_by(2);
    let tree = tree.fold(Tree::new(), |tree, name| tree.file(name, "0123456789"));
    let server = Server::new(&tree);
    let place = Place::new();
    let ours = start(&place, &server);
    let at = |name: &str| place.mount().join(name);
    let mut seen = Vec::new();
    for (number, name) in names.iter().enumerate() {
        // Of the tree, also one that no write has changed yet.
        if number % 4 != 0 {
            fs::write(at(name), "changed").unwrap();
        }
        let file = open_to_write(at(name)).unwrap();
        seen.push(times(&at(name)));
        file.write_all_at(b"again", 0).unwrap();
    }
    kill(ours);
    let ours = start(&place, &server);
    for (name, seen) in names.iter().zip(seen) {
        let now = times(&at(name));
        assert!(now.0 > seen.0, "{name}: {:?} after {:?}", now.0, seen.0);
        assert!(now.1 >= seen.1, "{name}: {:?} after {:?}", now.1, seen.1);
    }
    kill(ours);
}
