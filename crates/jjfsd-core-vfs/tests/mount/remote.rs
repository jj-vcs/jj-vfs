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
//! [`the_process`] alone.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;
use tempfile::TempDir;

use crate::fixture::Tree;
use crate::subject::Server;

const DIRECTORY: &str = "JJFSD_TEST_FAKE_DAEMON_DIR";
const CHUNK_DELAY: &str = "JJFSD_TEST_FAKE_DAEMON_CHUNK_DELAY_MS";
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
    let server = Server::new(&tree());
    if let Ok(delay) = std::env::var(CHUNK_DELAY) {
        let fake = &server.daemon.fake;
        *fake.read_chunk.lock().unwrap() = Some(CHUNK);
        *fake.read_delay.lock().unwrap() = Duration::from_millis(delay.parse().unwrap());
    }
    // In place of the one of the process before, in one step.
    let new = directory.join("new");
    std::os::unix::fs::symlink(&server.daemon.socket, &new).unwrap();
    fs::rename(&new, directory.join("daemon.sock")).unwrap();
    // Until it is killed, or its test is gone.
    std::thread::sleep(Duration::from_secs(600));
}

pub struct RemoteDaemon {
    process: Child,
    dir: TempDir,
    chunk_delay: Option<Duration>,
}

impl RemoteDaemon {
    /// With `chunk_delay` it sends 64 KiB of a file, then waits that long.
    pub fn start(chunk_delay: Option<Duration>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let process = Self::spawn(&dir, chunk_delay);
        Self {
            process,
            dir,
            chunk_delay,
        }
    }

    fn spawn(dir: &TempDir, chunk_delay: Option<Duration>) -> Child {
        let _ = fs::remove_file(dir.path().join("daemon.sock"));
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "remote::the_process"])
            .env(DIRECTORY, dir.path())
            // A killed process leaves its files behind: here they go with us.
            .env("TMPDIR", dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        if let Some(delay) = chunk_delay {
            command.env(CHUNK_DELAY, delay.as_millis().to_string());
        }
        let process = command.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        while !dir.path().join("daemon.sock").exists() {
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
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }

    pub fn start_again(&mut self) {
        self.process = Self::spawn(&self.dir, self.chunk_delay);
    }

    pub fn freeze(&self) {
        kill_process(Pid::from_child(&self.process), Signal::STOP).unwrap();
    }

    pub fn thaw(&self) {
        kill_process(Pid::from_child(&self.process), Signal::CONT).unwrap();
    }
}

impl Drop for RemoteDaemon {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}
