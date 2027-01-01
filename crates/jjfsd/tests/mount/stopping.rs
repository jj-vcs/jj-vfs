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
//! How a writable mount stops where the default jjfsd stops in another way,
//! or not at all. What both do is in `as_jjfsd`.

use std::collections::HashSet;
use std::fs;
use std::io::BufRead as _;
use std::io::BufReader;
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdin;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;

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
use crate::subject::connection_file;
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
/// then is refused, or counted. A program writes one file after another until
/// one is refused, and the second signal comes while it does, at different
/// times after its first answered write, 250 µs apart. Each stop takes 1 s, so
/// five times in each test.
mod no_write_is_answered_and_not_told_of_after_a_stop_is_cut_short {
    #[test]
    fn delays_0_to_4() {
        super::late_writes(0..5);
    }

    #[test]
    fn delays_5_to_9() {
        super::late_writes(5..10);
    }

    #[test]
    fn delays_10_to_14() {
        super::late_writes(10..15);
    }

    #[test]
    fn delays_15_to_19() {
        super::late_writes(15..20);
    }
}

/// `delays` in quarters of a millisecond, from the first answered write to the
/// second signal. jjfsd refuses changes within microseconds of that signal, so
/// a single write sent after it was never answered: the writes have to be going
/// on when it comes.
fn late_writes(delays: std::ops::Range<u64>) {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let (mut answered, mut refused) = (Vec::new(), 0);
    for delay in delays {
        let place = Place::new();
        let mut jjfsd = start(&place, &server, "1");
        // Declared first, so that on a panic the deadline goes before it.
        let mut writer;
        let deadline = Deadline::new(&place.mount());
        writer = Asker::running(Asker::LATE_WRITES, &place.mount());
        jjfsd.sigterm();
        until_detached(&place);
        until("it does not wait for the program", || {
            place.log().contains("programs still use")
        });
        writer.go();
        assert_eq!(
            writer.heard(),
            "first",
            "{delay}: no write was answered before the stop"
        );
        std::thread::sleep(Duration::from_micros(delay * 250));
        jjfsd.sigterm();
        let status = exit_within(&mut jjfsd, SOON);
        let ended = writer.heard();
        drop((deadline, writer));
        let fields: Vec<&str> = ended.split(' ').collect();
        let [created, written, failed, errno] = fields[..] else {
            panic!("{delay}: {ended}")
        };
        let created: usize = created.parse().unwrap();
        let written: usize = written.parse().unwrap();
        let errno: i32 = errno.parse().unwrap();
        answered.push(written);
        assert_eq!(status.code(), CHANGES_LEFT, "{delay}: {}", place.log());
        assert!(
            place
                .log()
                .contains("signalled; programs that still use the mount lose their files"),
            "{delay}: {}",
            place.log()
        );
        let manifest = fs::read_to_string(place.state().join("manifest")).unwrap();
        let told: HashSet<&str> = manifest
            .lines()
            .filter_map(|line| line.strip_prefix("file\t"))
            .filter_map(|line| line.rsplit('\t').next())
            .collect();
        for name in (0..created).map(late) {
            assert!(
                told.contains(name.as_str()),
                "{delay}: {name} is not told of: {manifest}"
            );
        }
        match failed {
            "create" | "write" | "close" => {}
            "short" => panic!("{delay}: late-{written}.txt was written in part"),
            "none" => panic!("{delay}: nothing was refused after 10 000 files"),
            other => panic!("{delay}: the writer says {other}"),
        }
        // A writer that is off the processor until jjfsd has gone meets no
        // mount instead of a refusal; at least one stop of each test must not.
        let ends = [libc::EROFS, libc::ENOTCONN, libc::ECONNABORTED];
        assert!(
            ends.contains(&errno),
            "{delay}: {failed} ended with errno {errno}"
        );
        let change_refused = matches!(failed, "create" | "write");
        refused += usize::from(change_refused && errno == libc::EROFS);
        let jjfsd = start(&place, &server, "1");
        let reads = Deadline::new(&place.mount());
        for i in 0..written {
            assert_eq!(read(&place, &late(i)), format!("late {i}"), "{delay}");
        }
        // Its create was answered, and its write too if only the close failed.
        // A write whose answer was lost with the mount may have been stored.
        if created > written {
            let bytes = fs::read(place.mount().join(late(written))).unwrap();
            let content = format!("late {written}").into_bytes();
            let stored = match (failed, errno) {
                ("write", libc::EROFS) => bytes.is_empty(),
                ("write", _) => bytes.is_empty() || bytes == content,
                _ => bytes == content,
            };
            assert!(stored, "{delay}: {}: {bytes:?}", late(written));
        }
        drop(reads);
        kill(jjfsd);
    }
    eprintln!("MEASURED answered late writes per stop {answered:?}, {refused} stops refused one");
    assert!(
        refused > 0,
        "no stop refused a write: every one ended after jjfsd"
    );
}

fn late(i: usize) -> String {
    format!("late-{i}.txt")
}

/// Whether the thread that tells the kernel what to forget waits in it, where
/// no signal reaches it.
fn waits_to_forget(jjfsd: &Child) -> bool {
    let tasks = fs::read_dir(format!("/proc/{}/task", jjfsd.id())).unwrap();
    tasks.map(|task| task.unwrap().path()).any(|task| {
        let stat = fs::read_to_string(task.join("stat")).unwrap_or_default();
        stat.contains("(fuse-invalidate) D")
    })
}

/// A program that asks a mount that stands still, each time from a thread of
/// its own. The tests must not do that themselves: whatever another test starts
/// then inherits their open files for a moment, and closes them, which asks the
/// mount, too. The other test waits for that, and so does everyone who starts a
/// program.
struct Asker {
    program: Child,
    orders: ChildStdin,
    answers: mpsc::Receiver<String>,
}

impl Asker {
    const SCRIPT: &str = "import os, sys, threading
held = os.open(sys.argv[1], os.O_RDONLY)
def ask(order, path):
    try:
        if order == 'look':
            os.lstat(path)
        elif order == 'read':
            os.read(os.open(path, os.O_RDONLY), 1)
        else:
            os.read(held, 1)
        said = 'done'
    except OSError:
        said = 'error'
    os.write(1, (said + '\\n').encode())
os.write(1, b'open\\n')
for line in sys.stdin:
    order, _, path = line.rstrip('\\n').partition(' ')
    threading.Thread(target=ask, args=(order, path)).start()
";

    /// Opens the mount `held` as a directory, and on `go` writes `late-0.txt`,
    /// `late-1.txt` and so on in it (each `late <i>`), until a call fails.
    /// Says `first` after the first whole file, and then how many creates were
    /// answered, how many files were written and closed, and the first failure:
    /// the call (`create`, `write`, `close`, `short` for a write in part, or
    /// `none` after 10 000 files) and its errno.
    const LATE_WRITES: &str = "import os, sys
held = os.open(sys.argv[1], os.O_RDONLY)
os.write(1, b'open\\n')
sys.stdin.readline()
created, written, failed, errno = 0, 0, 'none', 0
flags = os.O_WRONLY | os.O_CREAT
while written < 10000:
    try:
        file = os.open(f'late-{written}.txt', flags, 0o644, dir_fd=held)
    except OSError as error:
        failed, errno = 'create', error.errno
    else:
        created += 1
        content = f'late {written}'.encode()
        try:
            if os.write(file, content) != len(content):
                failed = 'short'
        except OSError as error:
            failed, errno = 'write', error.errno
        try:
            os.close(file)
        except OSError as error:
            if failed == 'none':
                failed, errno = 'close', error.errno
        if failed == 'none':
            written += 1
            if written == 1:
                os.write(1, b'first\\n')
    if failed != 'none':
        break
os.write(1, f'{created} {written} {failed} {errno}\\n'.encode())
";

    /// It opens `held` now.
    fn new(held: &Path) -> Self {
        Self::running(Self::SCRIPT, held)
    }

    /// A program that says `open` once it has opened `held`.
    fn running(script: &str, held: &Path) -> Self {
        let mut program = Command::new("python3")
            .args(["-c", script])
            .arg(held)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the tests need python3");
        let orders = program.stdin.take().unwrap();
        let output = BufReader::new(program.stdout.take().unwrap());
        let (said, answers) = mpsc::channel();
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let _ = said.send(line);
            }
        });
        let asker = Self {
            program,
            orders,
            answers,
        };
        assert_eq!(asker.heard(), "open");
        asker
    }

    fn heard(&self) -> String {
        self.answers.recv_timeout(SOON).unwrap()
    }

    fn look(&mut self, path: &Path) {
        writeln!(self.orders, "look {}", path.display()).unwrap();
    }

    fn read(&mut self, path: &Path) {
        writeln!(self.orders, "read {}", path.display()).unwrap();
    }

    fn read_held(&mut self) {
        writeln!(self.orders, "held").unwrap();
    }

    fn go(&mut self) {
        writeln!(self.orders, "go").unwrap();
    }
}

impl Drop for Asker {
    fn drop(&mut self) {
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

/// Aborts the connection of a mount after a minute, and when it is dropped, so
/// that a test which fails does not leave programs that nobody can end. It is
/// to be dropped before those.
struct Deadline {
    over: Option<mpsc::Sender<()>>,
    was_late: Option<JoinHandle<bool>>,
}

impl Deadline {
    fn new(mount: &Path) -> Self {
        // Opened now: it is of no other mount later, even if that one gets the
        // number.
        let mut options = fs::File::options();
        let abort = options.write(true).open(connection_file(mount, "abort"));
        let mut abort = abort.unwrap();
        let (over, ended) = mpsc::channel::<()>();
        let was_late = std::thread::spawn(move || {
            let waited = ended.recv_timeout(Duration::from_secs(60));
            let _ = abort.write_all(b"1");
            waited == Err(mpsc::RecvTimeoutError::Timeout)
        });
        Self {
            over: Some(over),
            was_late: Some(was_late),
        }
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        drop(self.over.take());
        let was_late = self.was_late.take().unwrap().join().unwrap();
        assert!(!was_late || std::thread::panicking(), "it hung");
    }
}

/// Stops `jjfsd` and cuts each wait of its stop short, one signal for each.
/// jjfsd takes signals of one kind one at a time, so each kind is sent once
/// for each stage, and each stage waits for the log line that ends the one
/// before:
///
/// 1. SIGTERM starts the stop: "shutting down".
/// 2. SIGINT ends the wait for jj-daemon, SIGHUP the one for the answer of a
///    checkout (`APPLY_WAIT` in `settling`, 5 s), and the wait for the programs
///    ends: "lose their files". Within [`STAGE`], or one of the signals did not
///    end its wait.
/// 3. SIGTERM ends the last wait for that answer.
fn cut_short(jjfsd: &Jjfsd, place: &Place) {
    let pid = Pid::from_child(jjfsd);
    let count = |line: &str| place.log().matches(line).count();
    let (started, cut) = (count("shutting down"), count("lose their files"));
    kill_process(pid, Signal::TERM).unwrap();
    until("it does not stop", || count("shutting down") > started);
    let begun = Instant::now();
    kill_process(pid, Signal::INT).unwrap();
    kill_process(pid, Signal::HUP).unwrap();
    until("the stop is not cut short", || {
        count("lose their files") > cut
    });
    let took = begun.elapsed();
    assert!(took < STAGE, "a wait did not end at its signal: {took:?}");
    kill_process(pid, Signal::TERM).unwrap();
}

/// How long the second stage of [`cut_short`] may take: 1 s for the programs
/// to let go (`LETTING_GO` in `jjfsd`), with 2 s to spare. Less than the 5 s of
/// a wait for the answer of a checkout that no signal ended.
const STAGE: Duration = Duration::from_secs(3);

/// How long the end after [`cut_short`] may take: 1 s for the mount to refuse
/// changes, 1 s for the kernel to forget and as long again after the abort
/// (`FORGETTING` in `jjfsd`), and 2 s for the runtime, with 3 s to spare for a
/// busy machine.
const END_AFTER_A_CUT: Duration = Duration::from_secs(8);

/// The kernel holds the lock of a directory for a lookup in it, and has to wait
/// for that to forget a name there. If jjfsd just ended then, nobody would
/// answer the lookup, and the two would hold each other up for good, and with
/// them the lock of the state directory.
///
/// A checkout changes `one` and `two`. The lookup in `one` waits for jj-daemon,
/// which is frozen. The one in `two` finds no thread that serves it, as all
/// wait for a disk that stands still.
///
/// The same goes for the content of a file: a read holds the lock of its page.
/// One test for each case: each end takes 4 s.
mod a_stop_that_is_cut_short_ends_while_the_kernel_waits_to_forget {
    #[test]
    fn for_a_lookup_on_1_thread() {
        super::cut_short_while_the_kernel_waits_to_forget(1, false);
    }

    #[test]
    fn for_a_lookup_on_8_threads() {
        super::cut_short_while_the_kernel_waits_to_forget(8, false);
    }

    #[test]
    fn for_a_page_on_1_thread() {
        super::cut_short_while_the_kernel_waits_to_forget(1, true);
    }

    #[test]
    fn for_a_page_on_8_threads() {
        super::cut_short_while_the_kernel_waits_to_forget(8, true);
    }
}

fn cut_short_while_the_kernel_waits_to_forget(threads: usize, for_a_page: bool) {
    if !can_mount() {
        return;
    }
    let case = format!("{threads} threads, for a page: {for_a_page}");
    // A checkout is refused while there is a change that no commit has.
    let base = Tree::new().file(".gitignore", "new-*\n");
    let base = base.symlink("one/link", "old").file("two/a", "alpha");
    let next = Tree::new().file(".gitignore", "new-*\n");
    let next = next
        .symlink("one/link", "new")
        .file("two/a", "other")
        .file("two/b", "beta");
    let mut server = Server::new(&base);
    let root = next.load(&server.daemon.fake);
    let place = Place::new();
    let at = |name: &str| place.mount().join(name);
    let command = || {
        let threads = threads.to_string();
        let mut command = place.writable_command_with_threads(&server, &threads);
        // With passthrough, the kernel is offered the pipe for a file,
        // refuses it, and no read waits.
        command.args(["--shutdown-wait", "1", "--no-passthrough"]);
        command
    };
    let commands = [command(), command(), command()];
    let [mut first, mut second, mut third] = commands;
    let jjfsd = place.start_command(Which::CoreVfs, &mut first);
    for n in 0..threads {
        fs::write(at(&format!("new-{n}")), "text").unwrap();
    }
    kill(jjfsd);
    server.runtime.block_on(server.daemon.next_session());

    let mut jjfsd = place.start_command(Which::CoreVfs, &mut second);
    let session = attached(&mut server);
    let mut asker = Asker::new(&at("two/a"));
    let _deadline = Deadline::new(&place.mount());
    assert_eq!(fs::read_dir(at("one")).unwrap().count(), 1);
    for n in 0..threads {
        fs::metadata(at(&format!("new-{n}"))).unwrap();
    }
    // An open of a pipe waits for whoever writes to it.
    let data = place.state().join("overlay/data");
    let kept = place.state().join("kept");
    fs::rename(&data, &kept).unwrap();
    fs::create_dir(&data).unwrap();
    for file in fs::read_dir(&kept).unwrap() {
        let pipe = data.join(file.unwrap().file_name());
        assert!(Command::new("mkfifo").arg(pipe).status().unwrap().success());
    }
    let waiting = connection_file(&place.mount(), "waiting");
    let until_waiting = |count: usize| {
        until("the requests do not wait", || {
            fs::read_to_string(&waiting).unwrap().trim() == count.to_string()
        });
    };
    *server.daemon.fake.hang_read_symlink.lock().unwrap() = true;
    asker.look(&at("one/link"));
    until_waiting(1);
    checkouts::ask(&session, &root, None, &[]);
    until("the kernel forgets at once", || waits_to_forget(&jjfsd));
    for n in 0..threads {
        asker.read(&at(&format!("new-{n}")));
    }
    until_waiting(1 + threads);
    if for_a_page {
        asker.read_held();
    } else {
        asker.look(&at("two/none"));
    }
    until_waiting(2 + threads);

    cut_short(&jjfsd, &place);
    let begun = Instant::now();
    let status = exit_within(&mut jjfsd, SOON);
    let took = begun.elapsed();
    eprintln!("MEASURED {case}: the end took {took:?}");
    assert!(took < END_AFTER_A_CUT, "{case}: {took:?}");
    assert_eq!(status.code(), CHANGES_LEFT, "{case}: {}", place.log());
    for _ in 0..threads + 2 {
        assert_eq!(asker.heard(), "error", "{case}");
    }
    fs::remove_dir_all(&data).unwrap();
    fs::rename(&kept, &data).unwrap();
    *server.daemon.fake.hang_read_symlink.lock().unwrap() = false;
    let jjfsd = place.start_command(Which::CoreVfs, &mut third);
    for n in 0..threads {
        assert_eq!(read(&place, &format!("new-{n}")), "text");
    }
    kill(jjfsd);
}

/// The same with a lookup that waits for a frozen jj-daemon alone. A read-only
/// mount has nothing to forget.
#[test]
fn a_stop_that_is_cut_short_ends_while_jj_daemon_is_frozen() {
    if !can_mount() {
        return;
    }
    let base = Tree::new()
        .symlink("dir/link", "old")
        .file("a.txt", "alpha");
    let next = Tree::new()
        .symlink("dir/link", "new")
        .file("a.txt", "alpha");
    for (writable, threads) in [(true, "1"), (true, "8"), (false, "1"), (false, "8")] {
        let case = format!("writable: {writable}, threads: {threads}");
        let mut server = Server::new(&base);
        let root = next.load(&server.daemon.fake);
        let fake = server.daemon.fake.clone();
        let place = Place::new();
        let command = || {
            let mut command = if writable {
                place.writable_command_with_threads(&server, threads)
            } else {
                place.command_with_threads(Which::CoreVfs, &server, Some(threads))
            };
            command.args(["--shutdown-wait", "1"]);
            command
        };
        let (mut first, mut second) = (command(), command());
        let mut jjfsd = place.start_command(Which::CoreVfs, &mut first);
        let _deadline = Deadline::new(&place.mount());
        let session = attached(&mut server);
        assert_eq!(fs::read_dir(place.mount().join("dir")).unwrap().count(), 1);
        *fake.hang_read_symlink.lock().unwrap() = true;
        let link = place.mount().join("dir/link");
        let (done, looked_up) = mpsc::channel();
        std::thread::spawn(move || done.send(fs::symlink_metadata(link).map(drop)));
        until("the lookup does not wait", || {
            let seen = fake.seen();
            seen.iter().any(|call| call.starts_with("read_symlink"))
        });
        if writable {
            checkouts::ask(&session, &root, None, &[]);
            until("the kernel forgets at once", || waits_to_forget(&jjfsd));
            fs::write(place.mount().join("late.txt"), "late").unwrap();
        }
        cut_short(&jjfsd, &place);
        let begun = Instant::now();
        let status = exit_within(&mut jjfsd, SOON);
        let took = begun.elapsed();
        eprintln!("MEASURED {case}: the end took {took:?}");
        assert!(took < END_AFTER_A_CUT, "{case}: {took:?}");
        let expected = if writable { CHANGES_LEFT } else { Some(0) };
        assert_eq!(status.code(), expected, "{case}: {}", place.log());
        looked_up.recv_timeout(SOON).unwrap().unwrap_err();
        *fake.hang_read_symlink.lock().unwrap() = false;
        let jjfsd = place.start_command(Which::CoreVfs, &mut second);
        assert_eq!(read(&place, "a.txt"), "alpha", "{case}");
        if writable {
            assert_eq!(read(&place, "late.txt"), "late", "{case}");
        }
        kill(jjfsd);
    }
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
