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
//! How a `--writable` mount stops where the default jjfsd stops in another way,
//! or not at all. What both do is in `as_jjfsd`.

use std::fs;
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdin;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use crate::checkouts;
use crate::checkouts::checkout;
use crate::fixture::Tree;
use crate::grpc_common::Session;
use crate::jjfsd_guard::Jjfsd;
use crate::snapshots::attached;
use crate::snapshots::reported;
use crate::snapshots::snapshot;
use crate::state_directory::lost;
use crate::state_directory::lost_bytes;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::exit_within;
use crate::subject::mounted_source;
use crate::writable::command;
use crate::writing::kill;

pub const SOON: Duration = Duration::from_secs(20);

/// Status 3: changes are left behind.
const CHANGES_LEFT: Option<i32> = Some(3);

fn start(place: &Place, server: &Server, wait: &str) -> Jjfsd {
    let mut command = command(place, server);
    command.args(["--shutdown-wait", wait]);
    place.start_command(Which::CoreVfs, &mut command)
}

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + SOON;
    while !done() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn until_detached(place: &Place) {
    until("the mount stays in the tree", || {
        mounted_source(&place.mount()).is_none()
    });
}

/// A program that maps `a.txt` and has no other handle of it. It stores
/// `MAPPED` when it is told to, and ends, without a sync, when it is told
/// again. Python, so that the test needs no `mmap`.
struct Mapping {
    program: Child,
    orders: ChildStdin,
}

impl Mapping {
    const SCRIPT: &str = "import mmap, os, sys
f = open(sys.argv[1], 'r+b')
m = mmap.mmap(f.fileno(), 0)
f.close()
assert m[0:5] == b'alpha'
print('.', end='', flush=True)
sys.stdin.readline()
m[0:6] = b'MAPPED'
print('.', end='', flush=True)
sys.stdin.readline()
os._exit(0)
";

    fn new(place: &Place) -> Self {
        let mut program = Command::new("python3")
            .args(["-c", Self::SCRIPT])
            .arg(place.mount().join("a.txt"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the tests need python3");
        let orders = program.stdin.take().unwrap();
        let mut mapping = Self { program, orders };
        mapping.heard();
        mapping
    }

    fn heard(&mut self) {
        let output = self.program.stdout.as_mut().unwrap();
        output.read_exact(&mut [0]).unwrap();
    }

    fn store(&mut self) {
        self.orders.write_all(b"\n").unwrap();
        self.heard();
    }

    fn end(mut self) {
        self.orders.write_all(b"\n").unwrap();
        assert!(self.program.wait().unwrap().success());
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

fn read(place: &Place, name: &str) -> String {
    fs::read_to_string(place.mount().join(name)).unwrap()
}

/// The kernel writes the pages back when the program lets go of them, and the
/// program hears of no error if nobody is there any more.
#[test]
fn what_is_stored_through_a_mapping_during_the_stop_is_there_at_the_next_start() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha, long"));
    let place = Place::new();
    let mut jjfsd = start(&place, &server, "1");
    let mut mapping = Mapping::new(&place);
    jjfsd.sigterm();
    until_detached(&place);
    mapping.store();
    // Longer than all that the option limits.
    std::thread::sleep(Duration::from_secs(5));
    assert!(jjfsd.try_wait().unwrap().is_none(), "{}", place.log());
    assert!(
        place.log().contains("programs still use"),
        "{}",
        place.log()
    );
    mapping.end();
    let status = exit_within(&mut jjfsd, SOON);
    assert_eq!(status.code(), CHANGES_LEFT, "{}", place.log());
    let jjfsd = start(&place, &server, "1");
    assert_eq!(read(&place, "a.txt"), "MAPPED long");
    kill(jjfsd);
}

/// The first wait for jj-daemon found nothing, and it is still there.
#[test]
fn what_is_stored_during_the_stop_is_committed_before_the_end() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha, long"));
    let place = Place::new();
    let mut jjfsd = start(&place, &server, "60");
    let mut session = attached(&mut server);
    let mut mapping = Mapping::new(&place);
    jjfsd.sigterm();
    until_detached(&place);
    assert!(!place.log().contains("waiting up to"), "{}", place.log());
    mapping.store();
    mapping.end();
    until("no wait for jj-daemon", || {
        place.log().contains("waiting up to")
    });
    let result = snapshot(&server, &mut session).unwrap();
    assert_eq!(reported(&server, &result)["a.txt"].0, "MAPPED long");
    let root = Tree::new().file("a.txt", "MAPPED long");
    let root = root.load(&server.daemon.fake);
    checkout(&server, &mut session, &root, Some(result.snapshot_gen), &[]).unwrap();
    let status = exit_within(&mut jjfsd, SOON);
    assert_eq!(status.code(), Some(0), "{}", place.log());
}

/// It ends the wait for the programs, and starts no other one. All that was
/// written, and not only stored, is there.
#[test]
fn a_second_signal_ends_a_stop_that_waits_for_a_program() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha, long"));
    let place = Place::new();
    let mut jjfsd = start(&place, &server, "60");
    let mapping = Mapping::new(&place);
    let dir = fs::File::open(place.mount()).unwrap();
    jjfsd.sigterm();
    until_detached(&place);
    let inside = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    fs::write(inside.join("late.txt"), "late").unwrap();
    std::thread::sleep(Duration::from_secs(1));
    assert!(jjfsd.try_wait().unwrap().is_none(), "{}", place.log());
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, SOON);
    assert_eq!(status.code(), CHANGES_LEFT, "{}", place.log());
    assert!(
        place.log().contains("unmounting with 1 change "),
        "{}",
        place.log()
    );
    drop((mapping, dir));
    let jjfsd = start(&place, &server, "1");
    assert_eq!(read(&place, "late.txt"), "late");
    kill(jjfsd);
}

/// The signal that ends the wait for jj-daemon ends the one for the programs,
/// too: whoever sent it wants jjfsd to go.
#[test]
fn a_second_signal_during_the_settle_does_not_wait_for_a_program() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha, long"));
    let place = Place::new();
    let mut jjfsd = start(&place, &server, "60");
    // It never asks for a snapshot.
    let session = attached(&mut server);
    let mapping = Mapping::new(&place);
    fs::write(place.mount().join("new.txt"), "new").unwrap();
    jjfsd.sigterm();
    until("no wait for jj-daemon", || {
        place.log().contains("waiting up to")
    });
    assert!(mounted_source(&place.mount()).is_some(), "{}", place.log());
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, SOON);
    assert_eq!(status.code(), CHANGES_LEFT, "{}", place.log());
    until_detached(&place);
    drop((mapping, session));
    let jjfsd = start(&place, &server, "1");
    assert_eq!(read(&place, "new.txt"), "new");
    kill(jjfsd);
}

/// Until somebody lists a directory, what an earlier jjfsd left there is only
/// in the index. And once jj-daemon knows of a change, it is still not recorded
/// before a checkout.
#[test]
fn changes_from_before_a_restart_are_not_forgotten_by_the_stop() {
    if !can_mount() {
        return;
    }
    for with_a_snapshot in [false, true] {
        let mut server = Server::new(&Tree::new().file("dir/a.txt", "alpha"));
        let place = Place::new();
        let jjfsd = start(&place, &server, "1");
        fs::write(place.mount().join("dir/a.txt"), "edited").unwrap();
        kill(jjfsd);
        let mut jjfsd = start(&place, &server, "1");
        let mut session = attached(&mut server);
        if with_a_snapshot {
            let result = snapshot(&server, &mut session).unwrap();
            assert_eq!(reported(&server, &result)["dir/a.txt"].0, "edited");
        }
        jjfsd.sigterm();
        let status = exit_within(&mut jjfsd, SOON);
        let log = place.log();
        assert_eq!(status.code(), CHANGES_LEFT, "{with_a_snapshot}: {log}");
        let count = if with_a_snapshot {
            "1 change "
        } else {
            "an unknown number"
        };
        let count = format!("unmounting with {count}");
        assert!(log.contains(&count), "{with_a_snapshot}: {log}");
        let jjfsd = start(&place, &server, "1");
        assert_eq!(read(&place, "dir/a.txt"), "edited");
        kill(jjfsd);
    }
}

/// A stop that has given up, and lives on because a program uses the mount.
struct GaveUp {
    server: Server,
    place: Place,
    jjfsd: Jjfsd,
    session: Session,
    program: fs::File,
}

impl GaveUp {
    /// `before` runs on the mount with the change, before the signal.
    fn new(before: impl FnOnce(&Server, &mut Session, &Place)) -> Self {
        let mut server = Server::new(&Tree::new().file("a.txt", "alpha"));
        let place = Place::new();
        let jjfsd = start(&place, &server, "1");
        let mut session = attached(&mut server);
        fs::write(place.mount().join("new.txt"), "new").unwrap();
        let program = fs::File::open(place.mount()).unwrap();
        before(&server, &mut session, &place);
        jjfsd.sigterm();
        until_detached(&place);
        Self {
            server,
            place,
            jjfsd,
            session,
            program,
        }
    }

    /// Nothing of the change has gone, and the stop has said so.
    fn ends_with_the_change(mut self) {
        drop(self.program);
        let status = exit_within(&mut self.jjfsd, SOON);
        let log = self.place.log();
        assert_eq!(status.code(), CHANGES_LEFT, "{log}");
        assert!(log.contains("unmounting with 1 change "), "{log}");
        // jj-daemon has not published the commit, so the tree is the old one.
        let logged = log.len();
        let jjfsd = start(&self.place, &self.server, "1");
        let log = self.place.log().split_off(logged);
        assert!(log.contains("are at their places again"), "{log}");
        assert!(!log.contains("lost-"), "{log}");
        assert_eq!(read(&self.place, "new.txt"), "new");
        assert_eq!(read(&self.place, "a.txt"), "alpha");
        assert!(lost_bytes(&self.place.state()).is_empty());
        let mut session = attached(&mut self.server);
        let result = snapshot(&self.server, &mut session).unwrap();
        assert_eq!(reported(&self.server, &result)["new.txt"].0, "new");
        kill(jjfsd);
    }
}

fn committed(server: &Server) -> Vec<u8> {
    let tree = Tree::new().file("a.txt", "alpha").file("new.txt", "new");
    tree.load(&server.daemon.fake)
}

/// Stops one that waits for its first settings, and returns its status.
fn stopped_before_the_settings(place: &Place, server: &mut Server) -> Option<i32> {
    use crate::grpc_common::SettingsReply;

    let replies = &server.daemon.fake.settings_replies;
    replies.lock().unwrap().push_back(SettingsReply::Never);
    let mut command = command(place, server);
    let mut jjfsd = Jjfsd::spawn(&mut command, &place.mount());
    // The stream stays open while this is there.
    let _session = server.runtime.block_on(server.daemon.next_session());
    jjfsd.sigterm();
    exit_within(&mut jjfsd, SOON).code()
}

/// Whoever deletes the state directory after a status of 0 loses nothing.
#[test]
fn a_stop_before_the_settings_tells_of_what_an_earlier_jjfsd_left() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let status = stopped_before_the_settings(&place, &mut server);
    assert_eq!(status, Some(0), "with nothing left: {}", place.log());

    let jjfsd = start(&place, &server, "1");
    server.runtime.block_on(server.daemon.next_session());
    fs::write(place.mount().join("new.txt"), "new").unwrap();
    kill(jjfsd);
    let logged = place.log().len();
    let status = stopped_before_the_settings(&place, &mut server);
    let log = place.log().split_off(logged);
    assert_eq!(status, CHANGES_LEFT, "{log}");
    let bytes = place.state().join("overlay/data");
    assert!(log.contains("unmounting with"), "{log}");
    assert!(log.contains(bytes.to_str().unwrap()), "{log}");

    let jjfsd = start(&place, &server, "1");
    assert_eq!(read(&place, "new.txt"), "new");
    kill(jjfsd);
}

/// The change is at jj-daemon then, but no commit that it publishes has it.
#[test]
fn a_snapshot_after_the_stop_gave_up_saves_nothing_and_loses_nothing() {
    if !can_mount() {
        return;
    }
    let mut stop = GaveUp::new(|_, _, _| {});
    let result = snapshot(&stop.server, &mut stop.session).unwrap();
    assert_eq!(reported(&stop.server, &result)["new.txt"].0, "new");
    let root = committed(&stop.server);
    let keep = Some(result.snapshot_gen);
    let refused = checkout(&stop.server, &mut stop.session, &root, keep, &[]).unwrap_err();
    assert!(refused.message.contains("shutting down"), "{refused:?}");
    stop.ends_with_the_change();
}

/// The checkout reads its trees when the stop gives up.
#[test]
fn a_checkout_that_waits_when_the_stop_gives_up_retires_nothing() {
    if !can_mount() {
        return;
    }
    let mut stop = GaveUp::new(|server, session, _| {
        let result = snapshot(server, session).unwrap();
        let root = committed(server);
        // The stop waits three times one second for a running request.
        *server.daemon.fake.read_tree_delay.lock().unwrap() = Duration::from_secs(8);
        checkouts::ask(session, &root, Some(result.snapshot_gen), &[]);
    });
    let refused = checkouts::answer(&stop.server, &mut stop.session).unwrap_err();
    assert!(refused.message.contains("shutting down"), "{refused:?}");
    *stop.server.daemon.fake.read_tree_delay.lock().unwrap() = Duration::ZERO;
    stop.ends_with_the_change();
}

/// Without a record, as after a crash in the middle of a change, or from a
/// default jjfsd.
#[test]
fn the_start_names_lost_files_only_if_there_are_any() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    kill(start(&place, &server, "1"));
    assert!(!place.log().contains("an earlier jjfsd"), "{}", place.log());
    fs::write(place.state().join("staging/77"), "precious").unwrap();
    let jjfsd = start(&place, &server, "1");
    let dirs = lost(&place.state());
    let [dir] = &dirs[..] else { panic!("{dirs:?}") };
    assert_eq!(fs::read(dir.join("staging/77")).unwrap(), b"precious");
    let log = place.log();
    let told = |line: &str| line.contains("WARN") && line.contains(dir.to_str().unwrap());
    assert!(log.lines().any(told), "{log}");
    assert!(!log.contains("are at their places again"), "{log}");
    kill(jjfsd);
}

/// Nobody looks for changes after the end of the wait, so a write that comes
/// then is refused, or counted. The writes come at different times after it.
#[test]
fn no_write_is_answered_and_not_told_of_after_a_stop_is_cut_short() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let (mut answered, mut refused) = (0, 0);
    for delay in 0..20 {
        let place = Place::new();
        let mut jjfsd = start(&place, &server, "1");
        let dir = fs::File::open(place.mount()).unwrap();
        jjfsd.sigterm();
        until_detached(&place);
        until("it does not wait for the program", || {
            place.log().contains("programs still use")
        });
        let inside = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        jjfsd.sigterm();
        std::thread::sleep(Duration::from_micros(delay * 250));
        let written = fs::write(inside.join("late.txt"), "late");
        let status = exit_within(&mut jjfsd, SOON);
        drop(dir);
        if let Err(error) = written {
            refused += u32::from(error.raw_os_error() == Some(libc::EROFS));
            continue;
        }
        answered += 1;
        assert_eq!(status.code(), CHANGES_LEFT, "{delay}: {}", place.log());
        let jjfsd = start(&place, &server, "1");
        assert_eq!(read(&place, "late.txt"), "late");
        kill(jjfsd);
    }
    eprintln!("MEASURED of 20 late writes, {answered} were answered and {refused} refused");
}

/// The kernel lets a killed program go only with the answer that it waits for,
/// and the session waits for the program. The bytes here take more than a
/// minute, the directory comes when the call is given up after ten seconds.
#[test]
fn a_program_killed_while_it_waits_for_jj_daemon_does_not_hold_up_the_stop() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new()
        .file("slow", vec![7; 8 << 20])
        .file("dir/file", "text");
    let server = Server::new(&tree);
    let fake = &server.daemon.fake;
    *fake.read_chunk.lock().unwrap() = Some(64 << 10);
    *fake.read_delay.lock().unwrap() = Duration::from_millis(500);
    for writable in [false, true] {
        for reads in [true, false] {
            let case = format!("writable: {writable}, reads: {reads}");
            let place = Place::new();
            let mut command = if writable {
                command(&place, &server)
            } else {
                place.command(Which::CoreVfs, &server)
            };
            command.args(["--shutdown-wait", "3600"]);
            let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
            // The root is here, so that the next tree is the one of `dir`.
            assert_eq!(fs::read_dir(place.mount()).unwrap().count(), 3);
            let held = (!reads).then(|| fake.tree_reply.arm());
            let asked = fake.seen().len();
            let mut program = if reads {
                // Direct, so that the program itself waits, and not only for
                // what the kernel reads ahead.
                let mut dd = Command::new("dd");
                dd.arg(format!("if={}", place.mount().join("slow").display()));
                dd.args(["of=/dev/null", "bs=4096", "count=1", "iflag=direct"]);
                dd
            } else {
                let mut stat = Command::new("stat");
                stat.arg(place.mount().join("dir/file"));
                stat
            };
            let mut program = program.stdout(Stdio::null()).spawn().unwrap();
            let release = held.map(|held| held.recv_timeout(SOON).unwrap());
            until("jj-daemon is not asked", || {
                let read = |call: &String| call.starts_with("read_file");
                release.is_some() || fake.seen()[asked..].iter().any(read)
            });
            jjfsd.sigterm();
            until_detached(&place);
            program.kill().unwrap();
            let killed = Instant::now();
            let status = exit_within(&mut jjfsd, Duration::from_secs(6));
            eprintln!("MEASURED {case}: the stop took {:?}", killed.elapsed());
            assert_eq!(status.code(), Some(0), "{case}: {}", place.log());
            assert!(!program.wait().unwrap().success(), "{case}");
        }
    }
}

/// Of two programs that wait when the stop begins, only the one that is killed
/// after that loses its answer.
#[test]
fn the_stop_gives_up_only_the_wait_of_the_program_that_was_killed() {
    if !can_mount() {
        return;
    }
    let text = vec![7; 512 << 10];
    // Of one size, so both are in one queue.
    let tree = Tree::new()
        .file("killed", vec![8; text.len()])
        .file("patient", text.clone());
    let server = Server::new(&tree);
    let fake = &server.daemon.fake;
    // So each waits for four seconds. The one that is killed can't end before
    // that: nobody reads from its pipe.
    *fake.read_chunk.lock().unwrap() = Some(64 << 10);
    *fake.read_delay.lock().unwrap() = Duration::from_millis(500);
    let place = Place::new();
    let mut command = command(&place, &server);
    command.args(["--shutdown-wait", "3600"]);
    let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
    let read = |name: &str| {
        let mut dd = Command::new("dd");
        dd.arg(format!("if={}", place.mount().join(name).display()));
        dd.args(["bs=512K", "count=1", "iflag=direct,fullblock"]);
        dd.stdout(Stdio::piped()).stderr(Stdio::null());
        dd.spawn().unwrap()
    };
    let (mut killed, patient) = (read("killed"), read("patient"));
    until("jj-daemon is not asked for both", || {
        let seen = fake.seen();
        seen.iter()
            .filter(|call| call.starts_with("read_file"))
            .count()
            >= 2
    });
    jjfsd.sigterm();
    until_detached(&place);
    killed.kill().unwrap();
    let output = patient.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stdout == text, "other bytes");
    assert!(!killed.wait().unwrap().success());
    let status = exit_within(&mut jjfsd, SOON);
    assert_eq!(status.code(), Some(0), "{}", place.log());
}

/// The kernel took the bytes and asks later: only a sync tells the program.
#[test]
fn what_is_stored_through_a_mapping_of_a_read_only_mount_fails_at_the_sync() {
    if !can_mount() {
        return;
    }
    const SCRIPT: &str = "import errno, mmap, os, sys
f = open(sys.argv[1], 'r+b')
m = mmap.mmap(f.fileno(), 0)
assert m[0:5] == b'alpha'
print('.', end='', flush=True)
sys.stdin.readline()
m[0:6] = b'MAPPED'
try:
    m.flush()
except OSError as error:
    print(errno.errorcode[error.errno], end='', flush=True)
os._exit(0)
";
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha, long"));
    let place = Place::new();
    let mut jjfsd = start(&place, &server, "1");
    fs::write(place.mount().join("new.txt"), "new").unwrap();
    let mut python = Command::new("python3");
    let python = python.args(["-c", SCRIPT]).arg(place.mount().join("a.txt"));
    let python = python.stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut program = python.spawn().expect("the tests need python3");
    let output = program.stdout.as_mut().unwrap();
    output.read_exact(&mut [0]).unwrap();

    let other = crate::grpc_common::SettingsReply::version("0.0.1");
    let replies = &server.daemon.fake.settings_replies;
    replies.lock().unwrap().push_back(other);
    attached(&mut server).break_stream();
    until("it takes changes", || {
        place.log().contains("it is read-only now")
    });
    let refused = fs::write(place.mount().join("more.txt"), "").unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EROFS));
    drop(program.stdin.take());
    let output = program.wait_with_output().unwrap();
    assert!(output.status.success());
    let said = String::from_utf8(output.stdout).unwrap();
    // The kernel passes on only that it failed.
    assert!(["EROFS", "EIO"].contains(&&*said), "{said:?}");
    let log = place.log();
    assert!(log.contains("shows new and edited files again"), "{log}");
    assert!(!log.contains("lost-*"), "{log}");

    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, SOON);
    assert_eq!(status.code(), CHANGES_LEFT, "{}", place.log());
    let jjfsd = start(&place, &server, "1");
    assert_eq!(read(&place, "new.txt"), "new");
    assert_eq!(read(&place, "a.txt"), "alpha, long");
    kill(jjfsd);
}
