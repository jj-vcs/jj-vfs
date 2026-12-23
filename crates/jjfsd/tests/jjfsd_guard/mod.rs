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

//! A spawned `jjfsd` that is stopped, and its mount removed, however the test
//! ends, shared by the tests that run the `jjfsd` binary.

#![allow(dead_code)]

use std::fs;
use std::ops::Deref;
use std::ops::DerefMut;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;

/// A spawned `jjfsd`. On drop: SIGTERM, SIGKILL if it has not exited after
/// 10 s, then a lazy unmount, so a failed assertion leaves neither the process
/// nor its FUSE mount behind. Derefs to the `Child`, so the test drives it as
/// before.
pub struct Jjfsd {
    child: Child,
    mount: PathBuf,
    /// The file jjfsd's stderr goes to, if any: its tail is printed if the
    /// test fails, before the temporary directory that holds it is deleted.
    log: Option<PathBuf>,
}

impl Jjfsd {
    /// Spawns `command`, a jjfsd that mounts on `mount`.
    pub fn spawn(command: &mut Command, mount: &Path) -> Jjfsd {
        Jjfsd::spawn_with_log(command, mount, None)
    }

    /// Like `spawn`, for a `command` whose stderr goes to the file `log`.
    pub fn spawn_with_log(command: &mut Command, mount: &Path, log: Option<&Path>) -> Jjfsd {
        Jjfsd {
            child: command.spawn().expect("cannot start jjfsd"),
            mount: mount.to_owned(),
            log: log.map(Path::to_owned),
        }
    }

    /// Sends SIGTERM to jjfsd.
    pub fn sigterm(&self) {
        kill_process(Pid::from_child(&self.child), Signal::TERM).unwrap();
    }
}

impl Deref for Jjfsd {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.child
    }
}

impl DerefMut for Jjfsd {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for Jjfsd {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(log) = &self.log
        {
            let log = fs::read_to_string(log).unwrap_or_default();
            let tail: Vec<_> = log.lines().rev().take(200).collect();
            eprintln!("jjfsd log, last {} lines:", tail.len());
            for line in tail.into_iter().rev() {
                eprintln!("  {line}");
            }
        }
        // `try_wait` keeps the status of a reaped child, so a jjfsd the test
        // already waited for is never signalled again (its pid may be reused).
        if let Ok(None) = self.child.try_wait() {
            let _ = kill_process(Pid::from_child(&self.child), Signal::TERM);
            let deadline = Instant::now() + Duration::from_secs(10);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // A killed or crashed jjfsd leaves its mount behind; a clean exit
        // removed it already, and this fails quietly. `fusermount` runs only
        // when `fusermount3` is missing: `status()` is `Ok` whatever the exit
        // code.
        for fusermount in ["fusermount3", "fusermount"] {
            let status = Command::new(fusermount)
                .arg("-uz")
                .arg(&self.mount)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if status.is_ok() {
                break;
            }
        }
    }
}

/// Whether the test may mount; panics instead of skipping when e2e is required.
pub fn can_mount() -> bool {
    let fuse = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .is_ok();
    let fusermount = ["fusermount3", "fusermount"].iter().any(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    });
    if fuse && fusermount {
        return true;
    }
    assert!(
        std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"),
        "FUSE is unavailable (/dev/fuse: {fuse}, fusermount: {fusermount}) and \
         JJ_VFS_REQUIRE_E2E=1"
    );
    eprintln!("skipping: FUSE is unavailable");
    false
}
