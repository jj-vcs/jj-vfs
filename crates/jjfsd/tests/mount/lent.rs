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
//! Ignored files with FUSE passthrough, which the kernel then reads and writes
//! without jjfsd, so that jjfsd has to find out by itself what changed.
//!
//! The kernel allows it only to real root. Without that jjfsd serves the files
//! itself, and all that these tests say of them has to hold as well. Each run
//! checks which of the two it was: see [`may_lend`].

use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;

use crate::checkouts::checkout;
use crate::checkouts::with_changes;
use crate::fixture::workspace_tree;
use crate::grpc_common::SettingsReply;
use crate::jjfsd_guard::Jjfsd;
use crate::mapped::Mapping;
use crate::snapshots::attached;
use crate::snapshots::reported;
use crate::snapshots::snapshot;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::freeze;
use crate::writable::command;
use crate::writing::kill;

/// How long the kernel gets for a read that it answers alone.
const KERNEL_ONLY: Duration = Duration::from_secs(2);

/// Whether the kernel lets a jjfsd that this process starts use passthrough:
/// with `CAP_SYS_ADMIN` in the first user namespace.
pub fn may_lend() -> bool {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let effective = status.lines().find_map(|it| it.strip_prefix("CapEff:"));
    let effective = u64::from_str_radix(effective.unwrap().trim(), 16).unwrap();
    let users = fs::read_to_string("/proc/self/uid_map").unwrap();
    let is_first = users.split_whitespace().eq(["0", "0", "4294967295"]);
    is_first && effective & 1 << 21 != 0
}

pub fn lending(place: &Place, server: &Server) -> Command {
    let mut command = command(place, server);
    command.args(["--shutdown-wait", "1"]);
    command
}

fn start(place: &Place, server: &Server) -> Jjfsd {
    place.start_command(Which::CoreVfs, &mut lending(place, server))
}

/// Makes an ignored file.
fn make(place: &Place, name: &str, bytes: &[u8]) -> PathBuf {
    let target = place.mount().join("target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join(name), bytes).unwrap();
    target.join(name)
}

/// Whether the kernel reads the file at `path` while jjfsd is frozen.
pub fn is_lent(jjfsd: &Jjfsd, path: &Path) -> bool {
    /// `O_DIRECT` may want a buffer aligned to the block size.
    #[repr(C, align(4096))]
    struct Block([u8; 4096]);

    // Past the pages that the kernel keeps for the mount.
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)
        .unwrap();
    let process = Pid::from_raw(jjfsd.id().try_into().unwrap()).unwrap();
    freeze(process);
    let (done, read) = mpsc::channel();
    std::thread::spawn(move || {
        let mut block = Box::new(Block([0; 4096]));
        let _ = done.send(file.read_at(&mut block.0, 0).map(|_| ()));
    });
    let early = read.recv_timeout(KERNEL_ONLY);
    kill_process(process, Signal::CONT).unwrap();
    let is_lent = early.is_ok();
    let read = early.or_else(|_| read.recv_timeout(Duration::from_secs(60)));
    read.expect("jjfsd goes on").unwrap();
    is_lent
}

/// On unless somebody turns it off, and the log says what became of it.
/// `jjfsd-legacy` does the same.
#[test]
fn the_kernel_serves_ignored_files_unless_it_is_told_not_to() {
    const OFF: &[&str] = &["--no-passthrough"];
    if !can_mount() {
        return;
    }
    let cases = [
        (None, &[][..], true),
        (Some(""), &[], true),
        (Some("1"), &[], true),
        (Some("off"), &[], false),
        (Some("No"), &[], false),
        (None, OFF, false),
        (Some("on"), OFF, false),
    ];
    let check = |which: Which, variable: Option<&str>, options: &[&str], asks: bool| {
        let server = Server::new(&workspace_tree());
        let place = Place::new();
        let mut command = match which {
            Which::Legacy => place.command(which, &server),
            Which::CoreVfs => command(&place, &server),
        };
        command.args(options);
        if let Some(value) = variable {
            command.env("JJFSD_PASSTHROUGH", value);
        }
        let jjfsd = place.start_command(which, &mut command);
        let probe = make(&place, "probe", &[b'p'; 4096]);
        let what = format!("{which:?} {variable:?} {options:?}");
        assert_eq!(is_lent(&jjfsd, &probe), asks && may_lend(), "{what}");
        // Never those of the tree, whose writes jjfsd has to see.
        let tracked = place.mount().join("a.txt");
        fs::write(&tracked, [b't'; 4096]).unwrap();
        assert!(!is_lent(&jjfsd, &tracked), "{what}");
        // The user hears why it does not work.
        let log = place.log();
        let refused = log.contains("the kernel refused a passthrough backing file");
        assert_eq!(refused, asks && !may_lend(), "{what}: {log}");
        let is_off = log.contains("FUSE passthrough is off; jjfsd serves every read and write");
        assert_eq!(is_off, !asks, "{what}: {log}");
        kill(jjfsd);
    };
    // Most of the time is spent waiting for reads that nobody answers.
    std::thread::scope(|scope| {
        for (variable, options, asks) in cases {
            scope.spawn(move || {
                check(Which::Legacy, variable, options, asks);
                check(Which::CoreVfs, variable, options, asks);
            });
        }
    });
}

/// A bad value is refused even if the option makes it irrelevant, in the same
/// words by both.
#[test]
fn a_bad_value_of_the_variable_ends_the_start() {
    let place = Place::new();
    let socket = Path::new("/nonexistent/daemon.sock");
    for options in [&[][..], &["--no-passthrough"]] {
        let [legacy, ours] = [
            place.command_to(Which::Legacy, socket, &place.state()),
            place.writable_command_to(socket, &place.state()),
        ]
        .map(|mut command| {
            command.args(options).env("JJFSD_PASSTHROUGH", "perhaps");
            let output = crate::subject::output_of(&mut command);
            assert_eq!(output.status.code(), Some(2), "{command:?}");
            String::from_utf8(output.stderr).unwrap()
        });
        assert!(ours.contains("JJFSD_PASSTHROUGH"), "{ours}");
        assert_eq!(ours, legacy);
    }
}

/// A program that has the file open sees what another writes, and so does
/// whoever asks for the size.
#[test]
fn two_handles_see_the_same_bytes() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let path = make(&place, "out", b"");
    let mut both = File::options().read(true).write(true).open(&path).unwrap();
    let mut end = File::options().append(true).open(&path).unwrap();
    both.write_all(b"first").unwrap();
    end.write_all(b", second").unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), 13);
    both.set_len(5).unwrap();
    end.write_all(b"!").unwrap();
    both.seek(SeekFrom::Start(0)).unwrap();
    let mut seen = String::new();
    both.read_to_string(&mut seen).unwrap();
    assert_eq!(seen, "first!");
    drop((both, end));
    assert_eq!(fs::read(&path).unwrap(), b"first!");
    assert_eq!(fs::metadata(&path).unwrap().len(), 6);
    kill(ours);
}

/// The mapping lives longer than the handle, and with passthrough neither
/// jjfsd nor the FUSE side of the kernel hears of the store. The state
/// directory must not be on a tmpfs, which notes no time for a store through a
/// mapping.
#[test]
fn a_store_after_the_last_close_shows_in_the_bytes_and_in_the_time() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let path = make(&place, "out", b"old bytes");
    let mut mapping = Mapping::alone(&path);
    for text in ["1st", "2nd"] {
        fs::read(&path).unwrap();
        // The close is told late, and makes the kernel forget what it knows.
        std::thread::sleep(Duration::from_millis(200));
        // It would keep this for an hour.
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        mapping.store(text);
        // Without passthrough only this brings it to jjfsd.
        assert_eq!(mapping.ask("sync"), "synced");
        let after = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(after > before, "{text}: a build would miss the change");
        assert_eq!(fs::read(&path).unwrap(), format!("{text} bytes").as_bytes());
    }
    kill(ours);
}

/// The program outlives jjfsd, and its stores go on reaching the bytes file
/// around the next one, which may be told to leave passthrough off.
#[test]
fn a_store_through_a_mapping_older_than_a_restart_shows() {
    if !can_mount() {
        return;
    }
    if !may_lend() {
        eprintln!("without passthrough the mapping ends with jjfsd; nothing to check");
        return;
    }
    for options in [&[][..], &["--no-passthrough"]] {
        let server = Server::new(&workspace_tree());
        let place = Place::new();
        let ours = start(&place, &server);
        let path = make(&place, "out", b"old bytes");
        let mut mapping = Mapping::alone(&path);
        kill(ours);
        let mut again = lending(&place, &server);
        let ours = place.start_command(Which::CoreVfs, again.args(options));
        for text in ["1st", "2nd"] {
            // The kernel would keep the pages and this time for an hour.
            fs::read(&path).unwrap();
            let before = fs::metadata(&path).unwrap().modified().unwrap();
            std::thread::sleep(Duration::from_millis(20));
            mapping.store(text);
            assert_eq!(mapping.ask("sync"), "synced");
            let shown = fs::read(&path).unwrap();
            let shown = String::from_utf8_lossy(&shown);
            assert_eq!(shown, format!("{text} bytes"), "{options:?}");
            let after = fs::metadata(&path).unwrap().modified().unwrap();
            assert!(after > before, "{options:?}, {text}: {after:?}");
        }
        kill(ours);
    }
}

/// jj-daemon comes back with another version while a program has the file open.
/// jjfsd could not refuse what a new handle writes through the kernel.
#[test]
fn a_mount_that_becomes_read_only_opens_no_lent_file_for_writing() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    // A change that is left, so that jjfsd stays.
    fs::write(place.mount().join("new.txt"), "new").unwrap();
    let path = make(&place, "out", b"old bytes");
    let reader = File::open(&path).unwrap();
    let mut mapping = Mapping::alone(&path);
    let replies = &server.daemon.fake.settings_replies;
    let other = SettingsReply::version("0.0.1");
    replies.lock().unwrap().push_back(other);
    attached(&mut server).break_stream();
    let begun = Instant::now();
    while !place.log().contains("it is read-only now") {
        assert!(begun.elapsed() < Duration::from_secs(60), "{}", place.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    let open = || File::options().read(true).write(true).open(&path);
    if may_lend() {
        assert_eq!(open().unwrap_err().raw_os_error(), Some(libc::EROFS));
        // The mapping from before goes on, and everybody sees it.
        mapping.store("NEW");
        assert_eq!(fs::read(&path).unwrap(), b"NEW bytes");
        drop(reader);
        assert_eq!(fs::read(&path).unwrap(), b"NEW bytes");
        mapping.store("AGAIN");
        assert_eq!(fs::read(&path).unwrap(), b"AGAINytes");
    } else {
        let refused = open().unwrap().write_all(b"x").unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EROFS));
    }
    kill(ours);
}

/// The rules change while a program has the ignored file mapped, so that it
/// becomes a change, and the commit of it is checked out. What the program
/// stored after the snapshot is newer than the commit.
#[test]
fn a_store_after_the_snapshot_that_takes_the_file_outlives_the_checkout() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let path = make(&place, "out", b"old bytes");
    let mut mapping = Mapping::alone(&path);
    fs::write(place.mount().join(".gitignore"), "").unwrap();
    let taken = snapshot(&server, &mut session).unwrap();
    let seen = reported(&server, &taken);
    assert_eq!(
        seen.get("target/out").map(|it| &*it.0),
        Some("old bytes"),
        "{seen:?}"
    );

    mapping.store("NEW");
    let root = with_changes(&server, &workspace_tree(), &taken).load(&server.daemon.fake);
    let keep = Some(taken.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"NEW bytes");
    let after = snapshot(&server, &mut session).unwrap();
    assert_eq!(reported(&server, &after)["target/out"].0, "NEW bytes");
    kill(ours);
}

/// jjfsd never saw these writes, and has no time to look.
#[test]
fn what_the_kernel_wrote_is_there_after_a_kill() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let path = make(&place, "out", b"");
    let mut open = File::options().append(true).open(&path).unwrap();
    for _ in 0..1000 {
        open.write_all(b"0123456789").unwrap();
    }
    kill(ours);
    drop(open);
    let ours = start(&place, &server);
    assert_eq!(fs::read(&path).unwrap(), b"0123456789".repeat(1000));
    assert_eq!(is_lent(&ours, &path), may_lend());
    kill(ours);
}

/// The last name goes while a program writes: it goes on, and nothing of the
/// file shows again.
#[test]
fn a_file_that_is_removed_while_it_is_written_takes_the_writes() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let path = make(&place, "out", b"old");
    let mut open = File::options().read(true).append(true).open(&path).unwrap();
    fs::remove_file(&path).unwrap();
    open.write_all(b" and new").unwrap();
    make(&place, "out", b"another");
    open.seek(SeekFrom::Start(0)).unwrap();
    let mut seen = String::new();
    open.read_to_string(&mut seen).unwrap();
    assert_eq!(seen, "old and new");
    drop(open);
    assert_eq!(fs::read(&path).unwrap(), b"another");
    kill(ours);
}
