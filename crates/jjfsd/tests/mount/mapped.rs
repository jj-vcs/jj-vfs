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

//! What a program stores through a mapping, without a sync, in a file that a
//! checkout replaces or removes on a writable mount. It is there
//! afterwards, or the program hears of the error.

use std::fs;
use std::fs::File;
use std::io::BufRead as _;
use std::io::BufReader;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::process::Child;
use std::process::ChildStdin;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;
use std::time::Instant;

use rustix::process::Pid;

use crate::checkouts::checkout;
use crate::checkouts::with_changes;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::remote::RemoteDaemon;
use crate::remote::big;
use crate::snapshots::PATIENCE;
use crate::snapshots::attached;
use crate::snapshots::reported;
use crate::snapshots::snapshot;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::QUICK_STOP;
use crate::subject::SHORT_CALL_TIMEOUT;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::connection_file;
use crate::subject::freeze;
use crate::subject::give_up_calls_soon;
use crate::subject::stop_with;
use crate::subject::within;
use crate::writable::command;
use crate::writable::start;
use crate::writing::kill;

/// Maps the file `$1`, reads its first byte, and does what each line says.
/// Python, as a mapping needs `unsafe` here.
const PROGRAM: &str = r#"
import mmap, os, sys
f = open(sys.argv[1], "r+b")
m = mmap.mmap(f.fileno(), 0)
f.close()
m[0]
if sys.argv[2:] == ["alone"]:
    # `mmap` keeps a descriptor of its own.
    fds = ["/proc/self/fd/" + fd for fd in os.listdir("/proc/self/fd")]
    [fd] = [fd for fd in fds if os.path.lexists(fd) and os.readlink(fd) == sys.argv[1]]
    os.close(int(os.path.basename(fd)))
print("mapped", flush=True)
for line in sys.stdin:
    order, _, data = line.rstrip("\n").partition(" ")
    try:
        if order == "store":
            m[0:len(data)] = data.encode()
            print("stored", flush=True)
        elif order == "sync":
            m.flush()
            print("synced", flush=True)
        else:
            print(m[0:int(data)].decode(), flush=True)
    except OSError as error:
        print("error", error.errno, flush=True)
"#;

/// How long the program gets for an answer. Nothing here takes this long.
const ANSWER: Duration = Duration::from_secs(120);

/// How long it gets to end.
const END: Duration = Duration::from_secs(10);

/// How long the jj-daemon of [`Slow`] waits after each 64 KiB that it sends
/// for a checkout.
const SLOW: Duration = Duration::from_millis(20);

pub struct Mapping {
    program: Child,
    orders: ChildStdin,
    answers: Receiver<String>,
    patience: Duration,
    /// Of the connection of the mount that the file is on.
    abort: Option<File>,
    /// It gave no answer in time.
    is_stuck: bool,
}

impl Mapping {
    pub fn new(path: &Path) -> Self {
        Self::with(path, &[])
    }

    /// One that no open handle belongs to any more.
    pub fn alone(path: &Path) -> Self {
        Self::with(path, &["alone"])
    }

    fn with(path: &Path, options: &[&str]) -> Self {
        let mut program = Command::new("python3")
            .args(["-c", PROGRAM])
            .arg(path)
            .args(options)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("the tests need python3");
        let orders = program.stdin.take().unwrap();
        let output = BufReader::new(program.stdout.take().unwrap());
        // On a thread, as a read of a pipe has no deadline.
        let (said, answers) = mpsc::channel();
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                if said.send(line).is_err() {
                    return;
                }
            }
        });
        let mut mapping = Self {
            program,
            orders,
            answers,
            patience: ANSWER,
            abort: abort_of(path),
            is_stuck: false,
        };
        assert_eq!(mapping.heard(), "mapped");
        mapping
    }

    fn heard(&mut self) -> String {
        match self.answers.recv_timeout(self.patience) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => {
                self.is_stuck = true;
                panic!("the program with the mapping gives no answer");
            }
            Err(RecvTimeoutError::Disconnected) => panic!("the program with the mapping is gone"),
        }
    }

    pub fn ask(&mut self, order: &str) -> String {
        writeln!(self.orders, "{order}").unwrap();
        self.heard()
    }

    pub fn store(&mut self, data: &str) {
        assert_eq!(self.ask(&format!("store {data}")), "stored");
    }
}

impl Mapping {
    fn abort_the_connection(&mut self) {
        if let Some(abort) = &mut self.abort {
            let _ = abort.write_all(b"1");
        }
    }

    /// Whether it has ended by the end of [`END`].
    fn is_reaped(&mut self) -> bool {
        let start = Instant::now();
        while start.elapsed() < END {
            if !matches!(self.program.try_wait(), Ok(None)) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }
}

/// To abort the connection of the mount that `path` is on. A file system of a
/// disk can have the number of somebody else's connection, so it has none. Nor
/// is there one where this may not be written.
fn abort_of(path: &Path) -> Option<File> {
    let device = fs::metadata(path).ok()?.dev();
    let is_on_a_disk = rustix::fs::major(device) != 0;
    let mut options = File::options();
    let abort = || options.write(true).open(connection_file(path, "abort"));
    (!is_on_a_disk).then(abort)?.ok()
}

/// A program that waits for an answer of jjfsd ends only once it has that, not
/// even if it is killed. So if it is stuck, the mount goes first.
impl Drop for Mapping {
    fn drop(&mut self) {
        if self.is_stuck {
            self.abort_the_connection();
        }
        let _ = self.program.kill();
        if !self.is_reaped() {
            self.abort_the_connection();
            if !self.is_reaped() {
                eprintln!("the program {} does not end", self.program.id());
            }
        }
    }
}

/// Neither if the program stands still, nor if it waits for a jjfsd that does.
#[test]
fn a_mapping_without_an_answer_holds_no_test_up() {
    let gives_up = |mut mapping: Mapping, order: &str| {
        let start = Instant::now();
        mapping.patience = Duration::from_millis(500);
        let asked = catch_unwind(AssertUnwindSafe(|| mapping.ask(order)));
        assert!(asked.is_err(), "{asked:?}");
        let id = mapping.program.id();
        drop(mapping);
        assert!(!Path::new(&format!("/proc/{id}")).exists(), "it is reaped");
        assert!(start.elapsed() < END, "{:?}", start.elapsed());
    };
    let pid = |id: u32| Pid::from_raw(id.try_into().unwrap()).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, "content").unwrap();
    let mapping = Mapping::new(&path);
    freeze(pid(mapping.program.id()));
    gives_up(mapping, "read 1");

    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let mut mapping = Mapping::new(&place.mount().join("a.txt"));
    if mapping.abort.is_none() {
        eprintln!("this process may abort no connection; nothing to check");
        return;
    }
    mapping.store("KEPT");
    freeze(pid(ours.id()));
    gives_up(mapping, "sync");
    kill(ours);
}

#[test]
fn what_is_stored_before_a_checkout_is_a_change_after_it() {
    if !can_mount() {
        return;
    }
    let trees = [
        workspace_tree()
            .file("a.txt", "other content")
            .file("n", "n"),
        workspace_tree().without("a.txt").file("n", "n"),
    ];
    for new in trees {
        let mut server = Server::new(&workspace_tree());
        let place = Place::new();
        let ours = start(&place, &server);
        let mut session = attached(&mut server);
        let path = place.mount().join("a.txt");
        let mut mapping = Mapping::new(&path);
        let before = fs::read_to_string(&path).unwrap();
        mapping.store("KEPT");
        let taken = snapshot(&server, &mut session).unwrap();
        assert!(taken.entries.is_empty(), "nobody has seen it yet");
        let root = new.load(&server.daemon.fake);
        let keep = Some(taken.snapshot_gen);
        checkout(&server, &mut session, &root, keep, &[]).unwrap();
        let expected = format!("KEPT{}", &before[4..]);
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(fs::read_to_string(place.mount().join("n")).unwrap(), "n");
        assert_eq!(mapping.ask("sync"), "synced");
        let after = snapshot(&server, &mut session).unwrap();
        let after = reported(&server, &after);
        assert_eq!(after["a.txt"].0, expected);
        assert_eq!(after.len(), 1, "{after:?}");
        drop(mapping);
        stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
    }
}

/// jj-daemon fails to give the content once, and is well again when the kernel
/// writes back. It drops a page that jjfsd refuses, and tells only a program
/// that asks.
#[test]
fn a_store_that_is_written_back_after_a_failed_fetch_is_kept() {
    if !can_mount() {
        return;
    }
    for which in [Which::Legacy, Which::CoreVfs] {
        for syncs in [false, true] {
            let mut server = Server::new(&workspace_tree());
            let place = Place::new();
            let ours = place.start_quick(which, &server);
            let mut session = attached(&mut server);
            let path = place.mount().join("a.txt");
            let mut mapping = Mapping::new(&path);
            let before = fs::read_to_string(&path).unwrap();
            let fake = &server.daemon.fake;
            *fake.read_file_status.lock().unwrap() = Some(tonic::Code::Unavailable);
            let refused = fs::OpenOptions::new().append(true).open(&path);
            refused.unwrap().write_all(b"x").unwrap_err();
            *fake.read_file_status.lock().unwrap() = None;
            mapping.store("KEPT");
            if syncs {
                assert_eq!(mapping.ask("sync"), "synced", "{which:?}");
            }
            // Its end unmaps the file and closes it.
            drop(mapping);
            let expected = format!("KEPT{}", &before[4..]);
            let after = snapshot(&server, &mut session).unwrap();
            let after = reported(&server, &after);
            let after = after.get("a.txt").map(|(content, ..)| content.as_str());
            assert_eq!(after, Some(&*expected), "{which:?}, syncs: {syncs}");
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
            kill(ours);
        }
    }
}

/// The same on both, and in `docs/jjfsd-differences.md`: without the content of
/// the file jjfsd has to refuse the write, and the kernel drops the page.
#[test]
fn a_store_is_gone_with_both_if_jj_daemon_has_no_content_for_it() {
    if !can_mount() {
        return;
    }
    for which in [Which::Legacy, Which::CoreVfs] {
        for syncs in [false, true] {
            let mut server = Server::new(&workspace_tree());
            let place = Place::new();
            let ours = place.start_quick(which, &server);
            let mut session = attached(&mut server);
            let path = place.mount().join("a.txt");
            let mut mapping = Mapping::new(&path);
            let status = &server.daemon.fake.read_file_status;
            *status.lock().unwrap() = Some(tonic::Code::Unavailable);
            mapping.store("LOST");
            if syncs {
                assert_eq!(mapping.ask("sync"), "error 5", "{which:?}");
            }
            // Its end writes back as well, and nobody hears of the error.
            drop(mapping);
            *status.lock().unwrap() = None;
            let after = snapshot(&server, &mut session).unwrap();
            let after = reported(&server, &after);
            assert!(after.is_empty(), "{which:?}, syncs: {syncs}: {after:?}");
            kill(ours);
        }
    }
}

/// One of the expected differences: the default jjfsd does not know of the
/// store when it replaces the file.
#[test]
fn the_default_jjfsd_puts_what_is_stored_over_the_new_content_or_removes_it() {
    if !can_mount() {
        return;
    }
    for removed in [false, true] {
        let mut server = Server::new(&workspace_tree());
        let place = Place::new();
        let default = place.start_quick(Which::Legacy, &server);
        let mut session = attached(&mut server);
        let path = place.mount().join("a.txt");
        let mut mapping = Mapping::new(&path);
        mapping.store("KEPT");
        let taken = snapshot(&server, &mut session).unwrap();
        let new = if removed {
            workspace_tree().without("a.txt")
        } else {
            workspace_tree().file("a.txt", "other content")
        };
        let root = new.load(&server.daemon.fake);
        let keep = Some(taken.snapshot_gen);
        checkout(&server, &mut session, &root, keep, &[]).unwrap();
        assert_eq!(mapping.ask("sync"), "synced");
        let after = snapshot(&server, &mut session).unwrap();
        let after = reported(&server, &after);
        if removed {
            assert!(!path.exists());
            assert!(after.is_empty(), "{after:?}");
        } else {
            assert_eq!(fs::read_to_string(&path).unwrap(), "KEPTa content");
            assert_eq!(after["a.txt"].0, "KEPTa content");
        }
        drop(mapping);
        kill(default);
    }
}

/// Each snapshot takes what is stored by then, and the checkout is to the
/// commit made of it. The program always finds what it stored last.
#[test]
fn a_mapping_keeps_every_store_during_30_checkouts() {
    if !can_mount() {
        return;
    }
    let mut tree = workspace_tree().file("count", "00000000");
    let mut server = Server::new(&tree);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let path = place.mount().join("count");
    let mut mapping = Mapping::new(&path);
    let mut count = 0;
    let mut store = |mapping: &mut Mapping| {
        assert_eq!(mapping.ask("read 8"), format!("{count:08}"));
        count += 1;
        mapping.store(&format!("{count:08}"));
        count
    };
    for round in 0..30 {
        store(&mut mapping);
        if round % 3 == 0 {
            assert_eq!(mapping.ask("sync"), "synced");
        }
        if round % 3 == 1 {
            store(&mut mapping);
        }
        let taken = snapshot(&server, &mut session).unwrap();
        store(&mut mapping);
        tree = with_changes(&server, &tree, &taken);
        let next = tree.clone().file("round", round.to_string());
        let root = next.load(&server.daemon.fake);
        let keep = Some(taken.snapshot_gen);
        checkout(&server, &mut session, &root, keep, &[]).unwrap();
    }
    let last = store(&mut mapping);
    assert_eq!(mapping.ask("sync"), "synced");
    kill(ours);
    drop(mapping);
    let ours = start(&place, &server);
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{last:08}"));
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// The mount of a jjfsd whose jj-daemon sends 6 MiB in 2 s for a checkout
/// asked for with [`SLOW`], with `big-0` and `big-1` mapped. Otherwise it
/// sends them at once.
struct Slow {
    daemon: RemoteDaemon,
    place: Place,
    jjfsd: Option<crate::jjfsd_guard::Jjfsd>,
}

impl Slow {
    fn start() -> (Self, [Mapping; 2]) {
        Self::start_with(false)
    }

    /// With [`give_up_calls_soon`] for the first jjfsd, not for the ones that
    /// [`Slow::end`] and restarts start.
    fn start_giving_up_soon() -> (Self, [Mapping; 2]) {
        Self::start_with(true)
    }

    fn start_with(gives_up_soon: bool) -> (Self, [Mapping; 2]) {
        let mut slow = Self {
            daemon: RemoteDaemon::start(Some(Duration::ZERO)),
            place: Place::new(),
            jjfsd: None,
        };
        let mut command = slow.command();
        if gives_up_soon {
            give_up_calls_soon(&mut command);
        }
        slow.jjfsd = Some(slow.place.start_command(Which::CoreVfs, &mut command));
        let mappings = [0, 1].map(|n| Mapping::new(&slow.path(n)));
        (slow, mappings)
    }

    fn command(&self) -> Command {
        let (socket, state) = (self.daemon.socket(), self.place.state());
        let mut command = self.place.writable_command_to(&socket, &state);
        command.args(QUICK_STOP);
        command
    }

    fn start_jjfsd(&mut self) {
        let started = self
            .place
            .start_command(Which::CoreVfs, &mut self.command());
        self.jjfsd = Some(started);
    }

    fn path(&self, n: u8) -> std::path::PathBuf {
        self.place.mount().join(format!("big-{n}"))
    }

    /// Whether the file `n` is the one of `tree`, with `stored` at its start.
    #[track_caller]
    fn assert_shows(&self, n: u8, stored: &str, tree: u8) {
        let mut expected = big(tree);
        expected[..stored.len()].copy_from_slice(stored.as_bytes());
        let path = self.path(n);
        let (shown, _) = within(PATIENCE, move || fs::read(path).unwrap());
        assert!(shown == expected, "big-{n}: {:?}", &shown[..8]);
    }

    /// The next snapshot has a change of `big-0` and of `big-1`, and no other.
    fn assert_reports_both(&self) {
        self.daemon.ask();
        let after = self.daemon.answer();
        for (name, is_changed) in [("big-0", true), ("big-1", true), ("a.txt", false)] {
            let is_reported = after.contains(&format!("{name:?}: "));
            assert_eq!(is_reported, is_changed, "{name}");
        }
    }

    fn a_txt(&self) -> String {
        fs::read_to_string(self.place.mount().join("a.txt")).unwrap()
    }

    fn end(mut self) {
        let jjfsd = self.jjfsd.take().unwrap();
        stop_with(Left::Changes, &self.place, &mut self.command(), jjfsd);
    }
}

/// While it sends what the files have, and while it sends what they get.
/// Nothing is replaced, and the stores are there.
mod a_jj_daemon_that_is_killed_before_a_checkout_replaces_files_costs_no_store {
    #[test]
    fn while_it_sends_the_old_content() {
        super::killed_before_a_checkout_replaces_files(false);
    }

    #[test]
    fn while_it_sends_the_new_content() {
        super::killed_before_a_checkout_replaces_files(true);
    }
}

fn killed_before_a_checkout_replaces_files(new: bool) {
    if !can_mount() {
        return;
    }
    let (mut slow, mut mappings) = Slow::start();
    mappings[0].store("KEPT");
    slow.daemon.ask_to_replace(SLOW);
    slow.daemon.wait_until_it_sends_big_1(new);
    // After the write-back of `big-1`, if there was one.
    mappings[1].store("LATE");
    slow.daemon.kill();
    slow.daemon.start_again();
    assert_eq!(slow.a_txt(), "alpha");
    for mapping in &mut mappings {
        assert_eq!(mapping.ask("sync"), "synced");
    }
    slow.assert_shows(0, "KEPT", 0);
    slow.assert_shows(1, "LATE", 1);
    slow.daemon.ask();
    let after = slow.daemon.answer();
    for name in ["big-0", "big-1"] {
        assert!(after.contains(&format!("{name:?}: ")), "{name}");
    }
    assert!(!after.contains("a.txt"));
    drop(mappings);
    slow.end();
}

/// Frozen for a moment, the checkout goes on afterwards. `big-0` has a store
/// from before it and stays, `big-1` one from after its write-back. That is a
/// change of its new content, unless the kernel has written it back once more
/// before the new tree is there. Then the old file has a change, and stays. The
/// kernel does that when it likes, a `sync` of any program is enough. The next
/// test forces that; `a_store_after_the_write_back_is_a_change_of_the_new_file`
/// in `jjfsd` forces the other one, with a kernel of its own.
#[test]
fn a_jj_daemon_that_is_frozen_before_a_checkout_replaces_files_costs_no_store() {
    if !can_mount() {
        return;
    }
    let (slow, mut mappings) = Slow::start();
    mappings[0].store("KEPT");
    slow.daemon.ask_to_replace(SLOW);
    slow.daemon.wait_until_it_sends_big_1(false);
    slow.daemon.freeze();
    std::thread::sleep(Duration::from_millis(500));
    slow.daemon.thaw();
    slow.daemon.wait_until_it_sends_big_1(true);
    slow.daemon.freeze();
    mappings[1].store("LATE");
    // Longer than the 1 s after which a checkout that waits asks again
    // (`STREAM_IS_ASKED_EVERY` in `checkout`).
    std::thread::sleep(Duration::from_secs(2));
    slow.daemon.thaw();
    assert_eq!(slow.daemon.answer(), "checked out");
    assert_eq!(slow.a_txt(), "new");
    slow.assert_shows(0, "KEPT", 0);
    for mapping in &mut mappings {
        assert_eq!(mapping.ask("sync"), "synced");
    }
    let shown = fs::read(slow.path(1)).unwrap();
    let mut old_file = big(1);
    old_file[..4].copy_from_slice(b"LATE");
    // The page of the old file, with the store in it.
    let mut new_file = big(9);
    new_file[..4096].copy_from_slice(&old_file[..4096]);
    if shown != old_file {
        let differ = |n: &usize| shown[*n] != new_file[*n];
        let first = (0..new_file.len()).find(differ);
        let last = (0..new_file.len()).rfind(differ);
        assert_eq!((shown.len(), first, last), (new_file.len(), None, None));
    }
    slow.assert_reports_both();
    drop(mappings);
    slow.end();
}

/// The store comes after jjfsd had the kernel write back, and the kernel writes
/// it back once more before the new tree is there. So the old file has a change
/// by then, and all of it stays.
#[test]
fn a_store_that_is_written_back_before_the_new_tree_keeps_the_old_file() {
    if !can_mount() {
        return;
    }
    let (slow, mut mappings) = Slow::start();
    mappings[0].store("KEPT");
    slow.daemon.ask_to_replace(SLOW);
    slow.daemon.wait_until_it_sends_big_1(true);
    // The new content of `big-1` is missing until it goes on.
    slow.daemon.freeze();
    mappings[1].store("LATE");
    assert_eq!(mappings[1].ask("sync"), "synced");
    slow.daemon.thaw();
    assert_eq!(slow.daemon.answer(), "checked out");
    assert_eq!(slow.a_txt(), "new");
    assert_eq!(mappings[0].ask("sync"), "synced");
    slow.assert_shows(0, "KEPT", 0);
    slow.assert_shows(1, "LATE", 1);
    slow.assert_reports_both();
    drop(mappings);
    slow.end();
}

/// The program that has mapped `big-1` sees the new content then, and stores
/// into that.
#[test]
fn a_store_after_the_new_tree_changes_the_new_file() {
    if !can_mount() {
        return;
    }
    let (slow, mut mappings) = Slow::start();
    mappings[0].store("KEPT");
    // Nothing waits for a part of it.
    slow.daemon.ask_to_replace(Duration::ZERO);
    assert_eq!(slow.daemon.answer(), "checked out");
    mappings[1].store("LATE");
    for mapping in &mut mappings {
        assert_eq!(mapping.ask("sync"), "synced");
    }
    slow.assert_shows(0, "KEPT", 0);
    slow.assert_shows(1, "LATE", 9);
    slow.assert_reports_both();
    drop(mappings);
    slow.end();
}

/// Frozen for longer than jjfsd waits, so the checkout has to end. The kernel
/// would write back by itself after 30 s, and the program would hear of the
/// error.
#[test]
fn a_jj_daemon_that_stays_frozen_ends_the_checkout_and_costs_no_store() {
    if !can_mount() {
        return;
    }
    let (slow, mut mappings) = Slow::start_giving_up_soon();
    mappings[0].store("KEPT");
    slow.daemon.ask_to_replace(SLOW);
    slow.daemon.wait_until_it_sends_big_1(false);
    slow.daemon.freeze();
    std::thread::sleep(SHORT_CALL_TIMEOUT + Duration::from_secs(3));
    slow.daemon.thaw();
    let answer = slow.daemon.answer();
    assert!(answer.starts_with("error: "), "{answer}");
    assert!(
        answer.contains("big-1: it cannot take a write ("),
        "{answer}"
    );
    assert!(answer.contains("jj-daemon call timed out"), "{answer}");
    assert_eq!(slow.a_txt(), "alpha");
    // What failed stands for a second.
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(mappings[0].ask("sync"), "synced");
    slow.assert_shows(0, "KEPT", 0);
    slow.assert_shows(1, "", 1);
    drop(mappings);
    slow.end();
}

/// The kernel has written `big-0` back by the time the new `big-1` comes.
#[test]
fn a_jjfsd_that_is_killed_between_the_write_back_and_the_new_tree_loses_no_store() {
    if !can_mount() {
        return;
    }
    let (mut slow, mut mappings) = Slow::start();
    mappings[0].store("KEPT");
    slow.daemon.ask_to_replace(SLOW);
    slow.daemon.wait_until_it_sends_big_1(true);
    kill(slow.jjfsd.take().unwrap());
    drop(mappings);
    // The process of the test ended with the stream it waited for.
    slow.daemon.kill();
    slow.daemon.start_again();
    slow.start_jjfsd();
    assert_eq!(slow.a_txt(), "alpha");
    slow.assert_shows(0, "KEPT", 0);
    slow.assert_shows(1, "", 1);
    slow.end();
}

/// See `FULL_DISK` in `checkouts.rs`. `$4` is the program that maps the file
/// `$5`.
const FULL_DISK: &str = r#"
set -u
state=$1; mount=$2; meet=$3; program=$4; file=$5; shift 5
fail() { echo "FAILED: $*"; kill -9 $pid; exit 1; }
meet() {
    touch "$meet/$1"
    for _ in $(seq 900); do [ -e "$meet/$1-done" ] && return; sleep 0.1; done
    fail "the test does not go on after $1"
}
ask() { echo "$1" >&"${MAPS[1]}"; read -r answer <&"${MAPS[0]}"; }
mkdir -p "$state"; mount -t tmpfs -o size=1m tmpfs "$state" || exit 77
"$@" & pid=$!
for _ in $(seq 300); do mountpoint -q "$mount" && break; sleep 0.1; done
mountpoint -q "$mount" || fail "no mount"
coproc MAPS { exec python3 -c "$program" "$mount/$file"; }
read -r answer <&"${MAPS[0]}"
ask "store KEPT"
[ "$answer" = stored ] || fail "a store: $answer"
dd if=/dev/zero bs=4k of="$state/fill" 2> /dev/null && fail "it is not full"
meet full
[ "$(cat "$mount/a.txt")" = alpha ] || fail "a.txt after the refused checkout"
# Room for a copy of the file, and nothing for the index.
size=$(stat -c %s "$state/fill")
truncate -s $((size - (100 << 10))) "$state/fill" || fail "no truncate"
meet index
[ "$(cat "$mount/a.txt")" = alpha ] || fail "a.txt after the second refusal"
# And a little for the index.
truncate -s $((size - (100 << 10) - (8 << 12))) "$state/fill" || fail "no truncate"
meet room
[ "$(cat "$mount/a.txt")" = new ] || fail "a.txt after the checkout"
ask sync
[ "$answer" = synced ] || fail "the sync: $answer"
[ "$(head -c 4 "$mount/$file")" = KEPT ] || fail "the store is lost"
[ "$(stat -c %s "$mount/$file")" = $((100 << 10)) ] || fail "the size"
meet last
kill "$MAPS_PID"
kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"
echo DONE
"#;

/// The kernel would throw the store away if there were no room for the write.
/// So it is not asked, and the store stays with the program until there is.
#[test]
fn a_full_disk_refuses_the_checkout_and_costs_no_store() {
    if !can_mount() {
        return;
    }
    // What the index has to record of it does not fit into a page that it has.
    let mapped = format!("{}mapped", format!("{}/", "d".repeat(250)).repeat(8));
    let base = Tree::new()
        .file("a.txt", "alpha")
        .file(&mapped, vec![b'.'; 100 << 10]);
    let mut server = Server::new(&base);
    let place = Place::new();
    let meet = tempfile::tempdir().unwrap();
    let jjfsd = command(&place, &server);
    let mut namespace = Command::new("unshare");
    namespace
        .args(["-rm", "--propagation", "slave"])
        .args(["bash", "-c", FULL_DISK, "-"])
        .args([place.state(), place.mount(), meet.path().to_owned()])
        .args([PROGRAM, &mapped])
        .arg(jjfsd.get_program())
        .args(jjfsd.get_args())
        .env("RUST_LOG", "info");
    let script = std::thread::spawn(move || within(PATIENCE * 2, move || namespace.output()));
    let wait_for = |step: &str| -> bool {
        while !meet.path().join(step).exists() {
            if script.is_finished() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    };
    let go_on = |step: &str| fs::write(meet.path().join(format!("{step}-done")), "").unwrap();
    if !wait_for("full") {
        let output = script.join().unwrap().0.unwrap();
        eprintln!("skipped, or failed: {output:?}");
        assert!(std::env::var_os("JJ_VFS_REQUIRE_E2E").is_none());
        return;
    }
    let mut session = attached(&mut server);
    let next = base
        .clone()
        .file("a.txt", "new")
        .file(&mapped, vec![b'-'; 50 << 10]);
    let root = next.load(&server.daemon.fake);
    for step in ["full", "index"] {
        assert!(wait_for(step), "{:?}", script.join().unwrap().0);
        let refused = checkout(&server, &mut session, &root, Some(0), &[]).unwrap_err();
        assert!(refused.message.contains("mapped"), "{}", refused.message);
        go_on(step);
    }
    assert!(wait_for("room"), "{:?}", script.join().unwrap().0);
    checkout(&server, &mut session, &root, Some(0), &[]).unwrap();
    go_on("room");
    assert!(wait_for("last"), "{:?}", script.join().unwrap().0);
    let after = snapshot(&server, &mut session).unwrap();
    let after = reported(&server, &after);
    assert!(after[&mapped].0.starts_with("KEPT...."));
    assert_eq!(after.len(), 1);
    go_on("last");
    let output = script.join().unwrap().0.unwrap();
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(said.contains("DONE"), "{output:?}");
}

/// With the file `$2` that has nothing in it yet, so each page needs room on
/// the disk of the state directory `$1`. All through one handle: whoever closes
/// one has the kernel write back all that is stored in the file.
const WRITE_AND_STORE: &str = r#"
import errno, mmap, os, sys, time
state, path = sys.argv[1:]
f = os.open(path, os.O_RDWR | os.O_CREAT)
os.ftruncate(f, 100 << 10)
m = mmap.mmap(f, 0)
page = lambda n: os.pread(f, 4, n << 12)
assert page(10) == bytes(4)
m[0:4] = b"KEPT"
fill = os.open(state + "/fill", os.O_WRONLY | os.O_CREAT)
def refused(write):
    try:
        write()
    except OSError as error:
        return error.errno == errno.ENOSPC
    return False
while not refused(lambda: os.write(fill, bytes(4096))):
    pass
assert refused(lambda: os.pwrite(f, b"LOST", 10 << 12)), "it was written"
time.sleep(1)
assert os.fstat(f).st_size == 100 << 10
assert page(0) == b"KEPT", page(0)
os.ftruncate(fill, 0)
m.flush()
direct = os.open(path, os.O_RDONLY | os.O_DIRECT)
room = mmap.mmap(-1, 4096)
os.readv(direct, [room])
assert room[0:4] == b"KEPT", ("jjfsd has", room[0:4])
print("DONE")
"#;

/// The refused write goes to the page that has a store. If `CLOSES`, the
/// program has closed the file by then, and only the mapping is left. Python's
/// own `mmap` would keep a descriptor.
const WRITE_AND_STORE_IN_A_PAGE: &str = r#"
import ctypes, errno, glob, mmap, os, sys, time
state, path = sys.argv[1:]
LENGTH = 100 << 10
libc = ctypes.CDLL(None, use_errno=True)
word, size, number = ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int
libc.mmap.restype = word
libc.mmap.argtypes = [word, size, number, number, number, ctypes.c_long]
libc.msync.argtypes = [word, size, number]
libc.munmap.argtypes = [word, size]
PROT_READ_WRITE, MAP_SHARED, MS_SYNC = 3, 1, 4
# The case is a store that is only in the kernel while the disk is full. The
# kernel may write it back on its own at any time, so such a try counts for
# nothing: then jjfsd has room for the page, or `msync` tells of the refusal.
def attempt():
    f = os.open(path, os.O_RDWR | os.O_CREAT)
    os.ftruncate(f, LENGTH)
    m = libc.mmap(None, LENGTH, PROT_READ_WRITE, MAP_SHARED, f, 0)
    stored = lambda: ctypes.string_at(m + 2000, 4)
    assert stored() == bytes(4)
    if CLOSES:
        os.close(f)
    writer = os.open(path, os.O_WRONLY)
    ctypes.memmove(m + 2000, b"KEPT", 4)
    fill = os.open(state + "/fill", os.O_WRONLY | os.O_CREAT)
    def refused(write):
        try:
            write()
        except OSError as error:
            return error.errno == errno.ENOSPC
        return False
    while not refused(lambda: os.write(fill, bytes(4096))):
        pass
    # A block: the page was written back while there was room.
    early = any(os.stat(n).st_blocks for n in glob.glob(state + "/overlay/data/*"))
    if not early:
        assert refused(lambda: os.pwrite(writer, b"LOST", 0)), "it was written"
        time.sleep(1)
        assert stored() == b"KEPT", ("the program sees", stored())
    os.ftruncate(fill, 0)
    if not early:
        if libc.msync(m, LENGTH, MS_SYNC) == 0:
            direct = os.open(path, os.O_RDONLY | os.O_DIRECT)
            room = mmap.mmap(-1, 4096)
            os.readv(direct, [room])
            assert room[2000:2004] == b"KEPT", ("jjfsd has", room[2000:2004])
            return True
        # The page was written back while the disk was full.
        assert ctypes.get_errno() == errno.ENOSPC, ctypes.get_errno()
    os.ftruncate(writer, 0)
    assert libc.munmap(m, LENGTH) == 0, ctypes.get_errno()
    for handle in [writer, fill] + ([] if CLOSES else [f]):
        os.close(handle)
    return False
if not any(attempt() for _ in range(50)):
    sys.exit("the kernel wrote every store back before the checks were done")
print("DONE")
"#;

/// Three write-backs of page 0 are refused, then there is room.
const STORE_AGAIN: &str = r#"
import errno, mmap, os, sys, time
state, path = sys.argv[1:]
f = os.open(path, os.O_RDWR | os.O_CREAT)
os.ftruncate(f, 100 << 10)
m = mmap.mmap(f, 0)
assert m[0:4] == bytes(4)
fill = os.open(state + "/fill", os.O_WRONLY | os.O_CREAT)
def refused(write):
    try:
        write()
    except OSError as error:
        return error.errno == errno.ENOSPC
    return False
while not refused(lambda: os.write(fill, bytes(4096))):
    pass
for text in b"LOST", b"PAST", b"KEPT":
    m[0:4] = text
    assert refused(m.flush), "msync has no error"
end = time.monotonic() + 1
while time.monotonic() < end:
    assert m[0:4] == b"KEPT", ("the program sees", m[0:4])
    assert os.pread(f, 4, 0) == b"KEPT", ("others see", os.pread(f, 4, 0))
    time.sleep(0.05)
os.ftruncate(fill, 0)
m[4:8] = b"MORE"
m.flush()
direct = os.open(path, os.O_RDONLY | os.O_DIRECT)
room = mmap.mmap(-1, 4096)
os.readv(direct, [room])
assert room[0:8] == b"KEPTMORE", ("jjfsd has", room[0:8])
print("DONE")
"#;

/// `$1` to `$3` are the state directory, the mount and the program.
const FULL_DISK_AND_A_WRITE: &str = r#"
state=$1; mount=$2; program=$3; shift 3
mkdir -p "$state"; mount -t tmpfs -o size=1m tmpfs "$state" || exit 77
"$@" & pid=$!
for _ in $(seq 300); do mountpoint -q "$mount" && break; sleep 0.1; done
python3 -c "$program" "$state" "$mount/sparse"
kill -9 $pid; wait $pid 2> /dev/null; umount -l "$mount"
"#;

/// Runs `program` in a namespace with a state directory of 1 MiB. `None` if
/// there can be no such mount here.
fn on_a_small_disk(program: &str) -> Option<Output> {
    if !can_mount() {
        return None;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let jjfsd = command(&place, &server);
    let mut namespace = Command::new("unshare");
    namespace
        .args(["-rm", "--propagation", "slave"])
        .args(["bash", "-c", FULL_DISK_AND_A_WRITE, "-"])
        .args([place.state(), place.mount()])
        .arg(program)
        .arg(jjfsd.get_program())
        .args(jjfsd.get_args());
    let output = within(PATIENCE, move || namespace.output()).0.unwrap();
    if output.status.code() == Some(77) {
        eprintln!("skipped: {output:?}");
        assert!(std::env::var_os("JJ_VFS_REQUIRE_E2E").is_none());
        return None;
    }
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(said.contains("DONE"), "{output:?}");
    Some(output)
}

/// If the kernel forgot more than the page of the refused write, it would throw
/// the store away: there is no room for it either.
#[test]
fn a_write_that_a_full_disk_refuses_costs_no_store_elsewhere_in_the_file() {
    on_a_small_disk(WRITE_AND_STORE);
}

#[test]
fn a_write_that_a_full_disk_refuses_costs_no_store_in_its_page() {
    for closes in ["False", "True"] {
        on_a_small_disk(&format!("CLOSES = {closes}\n{WRITE_AND_STORE_IN_A_PAGE}"));
    }
}

/// As on a local file system: the program keeps what it stored, and all of it
/// arrives once it stores more there.
#[test]
fn a_store_that_a_full_disk_refuses_arrives_with_the_next_one() {
    let Some(output) = on_a_small_disk(STORE_AGAIN) else {
        return;
    };
    // Without RUST_LOG, so this is what everybody gets.
    let log = String::from_utf8_lossy(&output.stderr);
    let named = |line: &&str| line.contains("could not be written") && line.contains("sparse");
    assert_eq!(log.lines().filter(named).count(), 1, "{log}");
}
