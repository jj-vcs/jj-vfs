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

//! The fake jj-daemon in a process of its own, so that a test can kill or
//! freeze it as the kernel does. The process is this test binary, told to run
//! [`the_process`] alone. It asks for a snapshot or a checkout when its test
//! does ([`RemoteDaemon::ask`], [`RemoteDaemon::ask_to_drop_big_0`]).

use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;
use tempfile::TempDir;

use crate::checkouts::checkout;
use crate::fixture::Tree;
use crate::snapshots::PATIENCE;
use crate::snapshots::reported;
use crate::snapshots::snapshot;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::freeze;
use crate::subject::stop;

const DIRECTORY: &str = "JJFSD_TEST_FAKE_DAEMON_DIR";
const CHUNK_DELAY: &str = "JJFSD_TEST_FAKE_DAEMON_CHUNK_DELAY_MS";
const STORE_DELAY: &str = "JJFSD_TEST_FAKE_DAEMON_STORE_DELAY_MS";
const ATTACH_DELAY: &str = "JJFSD_TEST_FAKE_DAEMON_ATTACH_DELAY_MS";
const CHUNK: usize = 64 << 10;

/// The size of each of the files `big-0` to `big-3`.
pub const BIG: usize = 6 << 20;

pub fn big(n: u8) -> Vec<u8> {
    let part: Vec<u8> = (0..=250).map(|byte: u8| byte.wrapping_add(n)).collect();
    part.into_iter().cycle().take(BIG).collect()
}

/// What it serves.
fn tree() -> Tree {
    let mut tree = Tree::new()
        .file("a.txt", "alpha")
        .file("cold/b.txt", "beta");
    for n in 0..4 {
        tree = tree.file(&format!("big-{n}"), big(n));
    }
    tree
}

/// Not a test unless a [`RemoteDaemon`] started it.
#[test]
fn the_process() {
    let Some(directory) = std::env::var_os(DIRECTORY).map(PathBuf::from) else {
        return;
    };
    let mut server = Server::new(&tree());
    if let Ok(delay) = std::env::var(STORE_DELAY) {
        let delay = Duration::from_millis(delay.parse().unwrap());
        *server.daemon.fake.write_answer_delay.lock().unwrap() = delay;
    }
    if let Ok(delay) = std::env::var(ATTACH_DELAY) {
        let delay = Duration::from_millis(delay.parse().unwrap());
        *server.daemon.fake.attach_delay.lock().unwrap() = delay;
    }
    if let Ok(delay) = std::env::var(CHUNK_DELAY) {
        let fake = &server.daemon.fake;
        *fake.read_chunk.lock().unwrap() = Some(CHUNK);
        *fake.read_delay.lock().unwrap() = Duration::from_millis(delay.parse().unwrap());
    }
    // A checkout asked for with a delay: that delay for every read while it
    // runs, also one that is not part of it, and the usual one after it.
    let asked = |name: &str| {
        let path = directory.join(name);
        let delay = fs::read_to_string(&path).ok()?;
        fs::remove_file(path).unwrap();
        let delay = Duration::from_millis(delay.parse().unwrap());
        let mut read_delay = server.daemon.fake.read_delay.lock().unwrap();
        Some(std::mem::replace(&mut *read_delay, delay))
    };
    let restore = |delay: Duration| *server.daemon.fake.read_delay.lock().unwrap() = delay;
    // In place of the one of the process before, in one step.
    let new = directory.join("new");
    std::os::unix::fs::symlink(&server.daemon.socket, &new).unwrap();
    fs::rename(&new, directory.join("daemon.sock")).unwrap();
    // Until it is killed, or its test is gone.
    let end = Instant::now() + Duration::from_secs(600);
    let mut session = None;
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
        while let Ok(mut newer) = server.daemon.sessions.try_recv() {
            // The fake passes the attach on after its answer. A request before
            // that answer would make jjfsd break the stream.
            let attach = async { tokio::time::timeout(PATIENCE, newer.from_client.recv()).await };
            if let Ok(Some(_)) = server.runtime.block_on(attach) {
                session = Some(newer);
            }
        }
        if let Some(session) = &mut session
            && fs::remove_file(directory.join("ask")).is_ok()
        {
            let answer = match snapshot(&server, session) {
                Ok(result) => format!("{:?}", reported(&server, &result)),
                Err(error) => format!("error: {}", error.message),
            };
            reply(&directory, &answer);
        }
        if let Some(session) = &mut session
            && let Some(usual) = asked("ask-to-drop")
        {
            let root = tree().without("big-0").load(&server.daemon.fake);
            let reads = || {
                let is_one =
                    |call: &&String| call.starts_with("read_file") && call.ends_with("big-0");
                server.daemon.fake.seen().iter().filter(is_one).count()
            };
            let (before, over) = (reads(), AtomicBool::new(false));
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    while reads() == before && !over.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    fs::write(directory.join("sends-big-0"), "").unwrap();
                });
                let result = checkout(&server, session, &root, Some(0), &["big-0"]);
                over.store(true, Ordering::SeqCst);
                result
            });
            restore(usual);
            let answer = match result {
                Ok(()) => "checked out".to_owned(),
                Err(error) => format!("error: {}", error.message),
            };
            reply(&directory, &answer);
        }
        if let Some(session) = &mut session
            && let Some(usual) = asked("ask-to-replace")
        {
            let new = tree().file("big-0", big(8)).file("big-1", big(9));
            let root = new.file("a.txt", "new").load(&server.daemon.fake);
            // Since now, the ids of `big-1`: first the one that it has.
            server.daemon.fake.files_read.lock().unwrap().clear();
            let ids = || {
                let read = server.daemon.fake.files_read.lock().unwrap();
                let ids = read.iter().filter(|(path, _)| path == "big-1");
                ids.map(|(_, id)| id.clone()).collect::<HashSet<_>>().len()
            };
            let over = AtomicBool::new(false);
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    for (n, marker) in ["sends-old", "sends-new"].iter().enumerate() {
                        while ids() <= n && !over.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        if !over.load(Ordering::SeqCst) {
                            fs::write(directory.join(marker), "").unwrap();
                        }
                    }
                });
                let result = checkout(&server, session, &root, Some(0), &[]);
                over.store(true, Ordering::SeqCst);
                result
            });
            restore(usual);
            let answer = match result {
                Ok(()) => "checked out".to_owned(),
                Err(error) => format!("error: {}", error.message),
            };
            reply(&directory, &answer);
        }
    }
}

fn reply(directory: &Path, answer: &str) {
    put(directory, "answer", answer);
}

/// Writes `name` in one step.
fn put(directory: &Path, name: &str, text: &str) {
    let new = directory.join(format!("new-{name}"));
    fs::write(&new, text).unwrap();
    fs::rename(new, directory.join(name)).unwrap();
}

pub struct RemoteDaemon {
    process: Mutex<Child>,
    dir: TempDir,
    delay: Option<(&'static str, Duration)>,
}

impl RemoteDaemon {
    /// With `chunk_delay` it sends 64 KiB of a file, then waits that long.
    pub fn start(chunk_delay: Option<Duration>) -> Self {
        Self::start_with(chunk_delay.map(|delay| (CHUNK_DELAY, delay)))
    }

    /// It takes a file at once, and answers after `delay`.
    pub fn slow_to_store(delay: Duration) -> Self {
        Self::start_with(Some((STORE_DELAY, delay)))
    }

    /// It takes `delay` to look at a new stream of a jjfsd.
    pub fn slow_to_attach(delay: Duration) -> Self {
        Self::start_with(Some((ATTACH_DELAY, delay)))
    }

    fn start_with(delay: Option<(&'static str, Duration)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let process = Self::spawn(&dir, delay);
        Self {
            process: Mutex::new(process),
            dir,
            delay,
        }
    }

    fn spawn(dir: &TempDir, delay: Option<(&str, Duration)>) -> Child {
        let _ = fs::remove_file(dir.path().join("daemon.sock"));
        let log = File::create(dir.path().join("log")).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "remote::the_process", "--nocapture"])
            .env(DIRECTORY, dir.path())
            // A killed process leaves its files behind: here they go with us.
            .env("TMPDIR", dir.path())
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        if let Some((what, delay)) = delay {
            command.env(what, delay.as_millis().to_string());
        }
        let mut process = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !dir.path().join("daemon.sock").exists() {
            assert_runs(&mut process, dir);
            assert!(Instant::now() < deadline, "no fake jj-daemon");
            std::thread::sleep(Duration::from_millis(20));
        }
        process
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.path().join("daemon.sock")
    }

    /// `kill -9`.
    pub fn kill(&mut self) {
        let process = self.process.get_mut().unwrap();
        process.kill().unwrap();
        process.wait().unwrap();
    }

    pub fn start_again(&mut self) {
        *self.process.get_mut().unwrap() = Self::spawn(&self.dir, self.delay);
    }

    /// The same, but it sends without waiting from now on. For one that
    /// [`RemoteDaemon::start`] started with a delay.
    pub fn start_again_without_delay(&mut self) {
        self.delay = Some((CHUNK_DELAY, Duration::ZERO));
        self.start_again();
    }

    /// Makes it ask jjfsd for a snapshot.
    pub fn ask(&self) {
        let _ = fs::remove_file(self.dir.path().join("answer"));
        fs::write(self.dir.path().join("ask"), "").unwrap();
    }

    /// Makes it ask for a checkout to the same tree without `big-0`, whose file
    /// is to stay. Every change is kept. While the checkout runs, it waits
    /// `delay` after each 64 KiB that it sends, for the checkout or any other
    /// read.
    pub fn ask_to_drop_big_0(&self, delay: Duration) {
        let _ = fs::remove_file(self.dir.path().join("answer"));
        let _ = fs::remove_file(self.dir.path().join("sends-big-0"));
        put(
            self.dir.path(),
            "ask-to-drop",
            &delay.as_millis().to_string(),
        );
    }

    /// Waits until jjfsd has asked for `big-0` for that checkout.
    pub fn wait_until_it_sends_big_0(&self) {
        let deadline = Instant::now() + PATIENCE;
        while !self.dir.path().join("sends-big-0").exists() {
            assert_runs(&mut self.process.lock().unwrap(), &self.dir);
            assert!(Instant::now() < deadline, "nobody reads big-0");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!self.dir.path().join("answer").exists(), "it was too fast");
    }

    /// Makes it ask for a checkout to a tree with other content in `big-0`,
    /// `big-1` and `a.txt`. Every change is kept. It waits `delay` as for
    /// [`RemoteDaemon::ask_to_drop_big_0`].
    pub fn ask_to_replace(&self, delay: Duration) {
        for left in ["answer", "sends-old", "sends-new"] {
            let _ = fs::remove_file(self.dir.path().join(left));
        }
        put(
            self.dir.path(),
            "ask-to-replace",
            &delay.as_millis().to_string(),
        );
    }

    /// Waits until jjfsd has asked for the content that `big-1` has before that
    /// checkout, or for the `new` one.
    pub fn wait_until_it_sends_big_1(&self, new: bool) {
        let marker = if new { "sends-new" } else { "sends-old" };
        let deadline = Instant::now() + PATIENCE;
        while !self.dir.path().join(marker).exists() {
            assert_runs(&mut self.process.lock().unwrap(), &self.dir);
            assert!(Instant::now() < deadline, "nobody reads big-1: {marker}");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!self.dir.path().join("answer").exists(), "it was too fast");
    }

    /// What came back: the files with their bytes, or the error.
    pub fn answer(&self) -> String {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Ok(answer) = fs::read_to_string(self.dir.path().join("answer")) {
                return answer;
            }
            assert_runs(&mut self.process.lock().unwrap(), &self.dir);
            assert!(Instant::now() < deadline, "no answer to a snapshot");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn pid(&self) -> Pid {
        Pid::from_child(&self.process.lock().unwrap())
    }

    pub fn freeze(&self) {
        freeze(self.pid());
    }

    pub fn thaw(&self) {
        kill_process(self.pid(), Signal::CONT).unwrap();
    }
}

impl Drop for RemoteDaemon {
    fn drop(&mut self) {
        // A failed test may have panicked with the lock held.
        let process = self.process.get_mut().unwrap_or_else(|e| e.into_inner());
        let _ = process.kill();
        let _ = process.wait();
    }
}

/// Fails with the output of the process if it has ended.
fn assert_runs(process: &mut Child, dir: &TempDir) {
    if let Some(status) = process.try_wait().unwrap() {
        let log = fs::read_to_string(dir.path().join("log")).unwrap_or_default();
        panic!("the fake jj-daemon ended: {status}\n{log}");
    }
}

/// jj-daemon answers the attach before it asks for anything. A test that asks
/// just when a jjfsd comes back must not break that.
#[test]
fn a_request_waits_until_jjfsd_has_attached() {
    if !can_mount() {
        return;
    }
    let daemon = RemoteDaemon::slow_to_attach(Duration::from_millis(500));
    daemon.ask();
    let place = Place::new();
    let mut command = place.writable_command_to(&daemon.socket(), &place.state());
    let ours = place.start_command(Which::CoreVfs, &mut command);
    assert_eq!(daemon.answer(), "{}");
    stop(ours);
}
