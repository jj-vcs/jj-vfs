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

//! Reads of programs that were killed, and of those that wait next to them.

#![cfg(target_os = "linux")]

mod common;
#[path = "common/tree.rs"]
mod tree;

use std::io::Read as _;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::types::InodeId;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::ReadOnly;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::WaitLimits;

use crate::common::MountPoint;
use crate::common::can_mount;
use crate::common::eventually;
use crate::common::mount_entry;
use crate::tree::HeldFs;
use crate::tree::State;
use crate::tree::Tree;

/// How long a program is watched that must not end.
const WATCHED: Duration = Duration::from_millis(300);

/// What a program does with the file, after which it says what it got: the
/// bytes or the errno. Python, so that the tests need no `mmap` and no `ptrace`
/// of their own.
const SCRIPT: &str = r"
import ctypes, mmap, os, sys, threading

def buffered(path):
    return os.pread(os.open(path, os.O_RDONLY), 4, 0)

def direct(path):
    file = os.open(path, os.O_RDONLY | os.O_DIRECT)
    page = mmap.mmap(-1, 4096)
    os.preadv(file, [page], 0)
    return page[:4]

# Random access: the kernel reads no page ahead, so the program itself waits
# for the answer, and holds the lock of the page meanwhile.
def mapped(path):
    pages = mmap.mmap(os.open(path, os.O_RDONLY), 4, prot=mmap.PROT_READ)
    pages.madvise(mmap.MADV_RANDOM)
    return pages[:4]

def found(path):
    return str(os.stat(path).st_size).encode()

def target(path):
    return os.readlink(path + '-link').encode()

def listed(path):
    return ' '.join(sorted(os.listdir(os.path.dirname(path)))).encode()

def in_a_thread(path):
    thread = threading.Thread(target=say, args=(direct, path))
    thread.start()
    thread.join()

def debugged(path):
    ready, go = os.pipe()
    child = os.fork()
    if child == 0:
        os.read(ready, 1)
        say(direct, path)
        os._exit(0)
    libc = ctypes.CDLL(None, use_errno=True)
    PTRACE_SEIZE = 0x4206
    assert libc.ptrace(PTRACE_SEIZE, child, None, None) == 0, ctypes.get_errno()
    print(child, flush=True)
    os.write(go, b'.')
    while not os.WIFSIGNALED(os.waitpid(child, 0)[1]):
        pass

def say(read, path):
    try:
        print(read(path).decode(), flush=True)
    except OSError as error:
        print(error.errno, flush=True)

how, path = globals()[sys.argv[1]], sys.argv[2]
if how in (in_a_thread, debugged):
    how(path)
else:
    say(how, path)
";

/// A program that reads the file. Killed at the end.
struct Program(Child);

impl Program {
    fn signal(&self, signal: &str) {
        signal_to(self.0.id(), signal);
    }

    fn has_ended(&mut self) -> bool {
        self.0.try_wait().unwrap().is_some()
    }

    /// What it said, once it has ended.
    fn said(&mut self) -> String {
        let mut output = self.0.stdout.take().unwrap();
        let (done, said) = mpsc::channel();
        thread::spawn(move || {
            let mut text = String::new();
            output.read_to_string(&mut text).unwrap();
            done.send(text)
        });
        let said = said.recv_timeout(common::PATIENCE);
        said.expect("the program does not end").trim().to_owned()
    }

    /// Until it sleeps in the kernel where only a kill wakes it, or nothing.
    fn until_it_waits(&self) {
        let status = format!("/proc/{}/status", self.0.id());
        eventually("the program waits", || {
            std::fs::read_to_string(&status).is_ok_and(|status| status.contains("\nState:\tD"))
        });
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        // Not waited for: it may need an answer first, which comes later.
    }
}

fn signal_to(id: u32, signal: &str) {
    let command = format!("kill -{signal} {id}");
    let status = Command::new("sh").args(["-c", &command]).status().unwrap();
    assert!(status.success(), "{command}");
}

/// A mount with a file `f` of one page, `text`, and a symlink `f-link`.
struct Place {
    ino: InodeId,
    fs: HeldFs,
    invalidator: Invalidator,
    operations: Arc<ReadOnly<HeldFs>>,
    session: Option<Session>,
    path: PathBuf,
    at: MountPoint,
}

impl Place {
    /// The reads of the file wait.
    fn new(limit: usize) -> Self {
        Self::with(limit, false, |state, ino| {
            state.held.insert(ino);
        })
    }

    /// `hold` says what waits. With `unchanging` the kernel keeps what it got.
    fn with(limit: usize, unchanging: bool, hold: impl FnOnce(&mut State, InodeId)) -> Self {
        let at = MountPoint::new();
        let tree = Tree::new(at.owner);
        let ino = tree.file(InodeId::ROOT, "f", b"text");
        tree.symlink(InodeId::ROOT, "f-link", "to");
        let fs = HeldFs::new(tree);
        fs.update(|state| {
            hold(state, ino);
            state.cancels_each = true;
        });
        let limit = NonZeroUsize::new(limit).unwrap();
        let limits = WaitLimits {
            short: limit,
            listing: limit,
            small_content: limit,
            large_content: limit,
        };
        let workers = NonZeroUsize::new(2).unwrap();
        let (operations, config) = if unchanging {
            (
                ReadOnly::unchanging(fs.clone(), limits),
                SessionConfig::unchanging("killed", workers),
            )
        } else {
            (
                ReadOnly::new(fs.clone(), limits),
                SessionConfig::with_long_waits("killed", workers),
            )
        };
        let operations = Arc::new(operations);
        let (mounted, invalidator) = (operations.clone(), Invalidator::new());
        let session = Session::mount(mounted, &at.path, &config, &invalidator).unwrap();
        Self {
            ino,
            fs,
            invalidator,
            operations,
            session: Some(session),
            path: at.path.join("f"),
            at,
        }
    }

    /// Starts a program, and waits until the read number `n` has arrived.
    fn program(&self, how: &str, n: usize) -> Program {
        let program = self.start(how);
        self.fs.wait("the read", |state| state.offered == n);
        program
    }

    fn start(&self, how: &str) -> Program {
        let child = Command::new("python3")
            .args(["-c", SCRIPT, how])
            .arg(&self.path)
            .stdout(Stdio::piped())
            .spawn()
            .expect("the tests need python3");
        Program(child)
    }

    /// Again and again for a while, as a daemon does that ends: a read may
    /// still be on its way to where it waits.
    fn end_waits(&self) {
        let deadline = Instant::now() + WATCHED;
        while Instant::now() < deadline {
            self.operations.end_waits_of_killed_programs();
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// How many reads came so far that wait. Not with the lock held: a test
    /// that fails with it could not clean up.
    fn offered(&self) -> usize {
        self.fs.state().offered
    }

    fn unmount(&mut self) {
        self.fs.release_all();
        if let Some(session) = self.session.take() {
            session.unmount().unwrap();
        }
    }
}

impl Drop for Place {
    /// Or the programs of a test that failed would wait for this process, and
    /// it for them.
    fn drop(&mut self) {
        self.fs.release_all();
    }
}

/// The end of a program that nothing holds any more.
fn ends(program: &mut Program) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !program.has_ended() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    program.has_ended()
}

/// The stop of a daemon: without the answer, the session ends all the same.
#[test]
fn a_session_ends_without_the_answer_of_a_killed_program() {
    if !can_mount() {
        return;
    }
    let mut place = Place::new(2);
    let mut program = place.program("direct", 1);
    let session = place.session.take().unwrap();
    let unmount = thread::spawn(move || session.unmount());
    eventually("the unmount", || mount_entry(&place.at.path).is_none());
    program.signal("KILL");
    thread::sleep(WATCHED);
    let ended = place.fs.state().ended;
    assert_eq!(ended, 0, "the kernel did not wait");

    place.end_waits();
    // Long before the held answer gives up by itself.
    assert!(ends(&mut program));
    unmount.join().unwrap().unwrap();
    assert_eq!(program.said(), "");
}

/// Both wait for bytes of their own, one of them in the queue.
#[test]
fn the_reads_of_living_programs_go_on() {
    if !can_mount() {
        return;
    }
    for killed_first in [true, false] {
        let mut place = Place::new(1);
        let first = place.program("direct", 1);
        place.fs.wait("the first read", |state| state.started == 1);
        let second = place.program("direct", 2);
        let (mut killed, mut living) = if killed_first {
            (first, second)
        } else {
            (second, first)
        };
        killed.signal("KILL");
        place.end_waits();
        assert!(ends(&mut killed), "killed first: {killed_first}");
        assert!(!living.has_ended(), "killed first: {killed_first}");
        place.fs.release_all();
        assert_eq!(living.said(), "text", "killed first: {killed_first}");
        place.unmount();
    }
}

/// The killed program asked for a page, and a living one waits for the same
/// page. It gets no error, but asks itself.
#[test]
fn a_living_program_that_waits_for_the_same_page_gets_it() {
    if !can_mount() {
        return;
    }
    for how in ["buffered", "mapped"] {
        let mut place = Place::new(2);
        let mut killed = place.program("mapped", 1);
        let mut living = place.start(how);
        living.until_it_waits();
        assert_eq!(place.offered(), 1, "{how}: it asked itself");
        killed.signal("KILL");
        thread::sleep(WATCHED);
        assert!(!killed.has_ended(), "{how}: the kernel did not wait");

        place.end_waits();
        assert!(ends(&mut killed), "{how}");
        place.fs.wait("the second read", |state| state.offered == 2);
        // It waits for its own answer now, which nobody may end.
        place.end_waits();
        assert!(!living.has_ended(), "{how}");
        place.fs.release_all();
        assert_eq!(living.said(), "text", "{how}");
        place.unmount();
    }
}

/// The kernel reads ahead on its own. The killed program does not wait for
/// that, and when it is gone, nobody knows who else does.
#[test]
fn what_the_kernel_reads_ahead_for_a_program_that_is_gone_goes_on() {
    if !can_mount() {
        return;
    }
    let mut place = Place::new(2);
    let mut killed = place.program("buffered", 1);
    let mut living = place.start("buffered");
    living.until_it_waits();
    killed.signal("KILL");
    assert!(ends(&mut killed));
    place.end_waits();
    assert!(!living.has_ended());
    place.fs.release_all();
    assert_eq!(living.said(), "text");
    assert_eq!(place.offered(), 1, "the read was asked for again");
    place.unmount();
}

/// The request has the number of the thread, not of the process.
#[test]
fn a_read_in_a_thread_ends_with_its_process_alone() {
    if !can_mount() {
        return;
    }
    let mut place = Place::new(2);
    let mut killed = place.program("in_a_thread", 1);
    let mut living = place.program("in_a_thread", 2);
    killed.signal("KILL");
    place.end_waits();
    assert!(ends(&mut killed));
    assert!(!living.has_ended());
    place.fs.release_all();
    assert_eq!(living.said(), "text");
    place.unmount();
}

#[test]
fn a_stopped_program_is_alive_until_it_is_killed() {
    if !can_mount() {
        return;
    }
    let mut place = Place::new(2);
    let mut stopped = place.program("direct", 1);
    let mut killed = place.program("direct", 2);
    for program in [&stopped, &killed] {
        program.signal("STOP");
    }
    killed.signal("KILL");
    place.end_waits();
    assert!(ends(&mut killed));
    assert!(!stopped.has_ended());
    place.fs.release_all();
    stopped.signal("CONT");
    assert_eq!(stopped.said(), "text");
    place.unmount();
}

/// Under a debugger, a `SIGTERM` waits for what the debugger says to it. Only a
/// `SIGKILL` ends the program for sure.
#[test]
fn a_program_under_a_debugger_is_alive_until_it_is_killed() {
    if !can_mount() {
        return;
    }
    let mut place = Place::new(2);
    let mut debugger = place.program("debugged", 1);
    let mut child = String::new();
    let output = debugger.0.stdout.as_mut().unwrap();
    while !child.ends_with('\n') {
        let mut byte = [0];
        output.read_exact(&mut byte).unwrap();
        child.push(byte[0].into());
    }
    let child = child.trim().parse().unwrap();
    signal_to(child, "TERM");
    place.end_waits();
    let status = std::fs::read_to_string(format!("/proc/{child}/status")).unwrap();
    assert!(status.contains("\nState:\tD"), "{status}");

    signal_to(child, "KILL");
    place.end_waits();
    assert!(ends(&mut debugger));
    place.unmount();
}

/// Something that a program asks for and that waits.
struct Question {
    what: &'static str,
    /// How the program asks (see [`SCRIPT`]), and what it gets.
    how: &'static str,
    answer: &'static str,
    hold: fn(&mut State, InodeId),
    /// The kernel lets the second program that asks wait for the first.
    shared: bool,
    unchanging: bool,
}

const QUESTIONS: [Question; 6] = [
    Question {
        what: "lookup",
        how: "found",
        answer: "4",
        hold: |state, _| {
            state.held_names.insert("f".into());
        },
        shared: true,
        unchanging: false,
    },
    Question {
        what: "getattr",
        how: "found",
        answer: "4",
        hold: |state, ino| {
            state.held_attributes.insert(ino);
        },
        shared: false,
        unchanging: false,
    },
    Question {
        what: "opendir",
        how: "listed",
        answer: "f f-link",
        hold: |state, _| {
            state.held_directories.insert(InodeId::ROOT);
        },
        shared: false,
        unchanging: false,
    },
    Question {
        what: "readdir",
        how: "listed",
        answer: "f f-link",
        hold: |state, _| {
            state.held_listings.insert(InodeId::ROOT);
        },
        shared: false,
        unchanging: false,
    },
    Question {
        what: "readlink",
        how: "target",
        answer: "to",
        hold: |state, _| state.holds_targets = true,
        shared: false,
        unchanging: false,
    },
    // The kernel keeps the target in a page.
    Question {
        what: "readlink into the page cache",
        how: "target",
        answer: "to",
        hold: |state, _| state.holds_targets = true,
        shared: true,
        unchanging: true,
    },
];

/// Whatever a killed program asks, it goes without the answer. A living one
/// that asks the same gets the right answer, also if it waited for that of the
/// killed one.
#[test]
fn every_wait_of_a_killed_program_ends_and_no_other() {
    if !can_mount() {
        return;
    }
    for question in QUESTIONS {
        let (what, how) = (question.what, question.how);
        let mut place = Place::with(2, question.unchanging, question.hold);
        let mut killed = place.program(how, 1);
        let mut living = if question.shared {
            let living = place.start(how);
            living.until_it_waits();
            assert_eq!(place.offered(), 1, "{what}: it asked itself");
            living
        } else {
            place.program(how, 2)
        };
        killed.signal("KILL");
        thread::sleep(WATCHED);
        assert!(!killed.has_ended(), "{what}: the kernel did not wait");

        place.end_waits();
        assert!(ends(&mut killed), "{what}");
        assert!(!living.has_ended(), "{what}");
        // Its own question, if it waited for the other one before.
        assert_eq!(place.offered(), 2, "{what}");
        place.fs.release_all();
        assert_eq!(living.said(), question.answer, "{what}");
        place.unmount();
        let state = place.fs.state();
        let handles = (state.open.len(), state.wrong_releases);
        drop(state);
        assert_eq!(handles, (0, 0), "{what}");
    }
}

/// The kernel gives back what it got: one reference for each lookup that was
/// answered, and none for the one that was ended.
#[test]
fn a_lookup_that_was_ended_gives_no_reference() {
    if !can_mount() {
        return;
    }
    let mut place = Place::with(2, false, QUESTIONS[0].hold);
    let mut killed = place.program("found", 1);
    killed.signal("KILL");
    place.end_waits();
    assert!(ends(&mut killed));
    place.fs.release_all();
    let mut living = place.start("found");
    assert_eq!(living.said(), "4");
    let answered = place.fs.calls("lookup") - 1;
    assert!(answered > 0);
    place.invalidator.entry(InodeId::ROOT, "f".as_ref());
    place.invalidator.flush(common::PATIENCE).unwrap();
    let ino = place.ino;
    place
        .fs
        .wait("the forget", |state| state.forgotten.contains_key(&ino));
    let forgotten = place.fs.state().forgotten[&ino];
    assert_eq!(forgotten, answered as u64);
    place.unmount();
}
