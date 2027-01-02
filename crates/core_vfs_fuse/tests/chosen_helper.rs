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

//! Mounts and stops whose `FUSERMOUNT_PATH` names a helper that misbehaves. A
//! process of its own has that variable.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::fs::File;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use common::FlatFs;
use common::MountPoint;
use common::PATIENCE;
use common::abort_connection;
use common::can_mount;
use common::config;
use common::fusermount;
use common::mount_entry;
use common::wait_or_kill;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::TransportError;
use tempfile::TempDir;

#[test]
fn the_chosen_helper_is_asked_and_its_refusal_reported() {
    stop_with_a_helper_that_exits(1, "the_chosen_helper_is_asked_and_its_refusal_reported");
}

/// Nothing would end the session, and the stop would wait forever.
#[test]
fn a_helper_that_says_it_unmounted_and_did_not_is_reported() {
    stop_with_a_helper_that_exits(0, "a_helper_that_says_it_unmounted_and_did_not_is_reported");
}

fn stop_with_a_helper_that_exits(status: i32, test: &str) {
    if !can_mount() {
        return;
    }
    if let Some(helper) = chosen_helper() {
        return stops_with(&helper);
    }
    passes_with_helper(
        test,
        &format!(
            "#!/bin/sh\ncase \"$1\" in -u) : > \"$0.asked\"; exit {status} ;; esac\nexec \
             fusermount3 \"$@\"\n"
        ),
    );
}

fn stops_with(helper: &Path) {
    let asked = helper.with_file_name("helper.asked");
    for dead in [false, true] {
        let at = MountPoint::new();
        if at.owner.0 == 0 {
            // Root unmounts without a helper.
            return;
        }
        let fs = Arc::new(FlatFs::new(at.owner, ["file".to_owned()]));
        let session = fs.mount(&at, &config(1));
        if dead {
            abort_connection(&at.path);
        }
        let (done, ended) = mpsc::channel();
        thread::spawn(move || done.send(session.unmount()));
        let result = ended.recv_timeout(PATIENCE);
        let left = mount_entry(&at.path).is_some();
        if left {
            fusermount("-uz", &at.path);
        }
        assert!(left, "dead {dead}: another helper unmounted, {result:?}");
        assert!(asked.exists(), "dead {dead}: {result:?}");
        std::fs::remove_file(&asked).unwrap();
        // The session goes on after a refusal only if its connection lives.
        // Without one it has ended, and what is left is a mount.
        match result.unwrap() {
            Err(TransportError::Unmount(_)) if !dead => {}
            Err(TransportError::LeftBehind { .. }) if dead => {}
            other => panic!("dead {dead}: {other:?}"),
        }
    }
}

/// A helper that never answers fails the mount after `mount_wait`, not when
/// the helper ends, which here takes 5 s.
#[test]
fn a_mount_helper_that_hangs_times_out() {
    const TEST: &str = "a_mount_helper_that_hangs_times_out";
    if !can_mount() {
        return;
    }
    if chosen_helper().is_some() {
        return mount_times_out();
    }
    if MountPoint::new().owner.0 == 0 {
        eprintln!("skipping: root mounts without a helper");
        return;
    }
    // It says that it was asked, and as which process.
    let dir = passes_with_helper(TEST, "#!/bin/sh\necho $$ > \"$0.pid\"\nexec sleep 5\n");
    let pid = std::fs::read_to_string(dir.path().join("helper.pid"))
        .expect("the helper was not asked for the mount");
    // Killed with the group of the child; a zombie is gone, too.
    let gone = || {
        std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
            .map_or(true, |stat| stat.contains(") Z "))
    };
    let deadline = Instant::now() + Duration::from_secs(1);
    while !gone() {
        assert!(Instant::now() < deadline, "the helper outlived the test");
        thread::sleep(Duration::from_millis(10));
    }
}

fn mount_times_out() {
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, []));
    let config = SessionConfig {
        mount_wait: Duration::from_secs(1),
        ..config(1)
    };
    let started = Instant::now();
    let result = Session::mount(fs.clone(), &at.path, &config, &fs.invalidator);
    let took = started.elapsed();
    match result {
        Err(TransportError::Mount(error)) if error.kind() == std::io::ErrorKind::TimedOut => {}
        other => panic!("{other:?}"),
    }
    assert!(
        took >= config.mount_wait && took < Duration::from_secs(4),
        "{took:?}"
    );
    assert!(mount_entry(&at.path).is_none());
}

/// The mount helper of this process, if [`passes_with_helper`] started it.
fn chosen_helper() -> Option<PathBuf> {
    std::env::var_os("CHILD_OF_THE_TEST")?;
    std::env::var_os("FUSERMOUNT_PATH").map(PathBuf::from)
}

/// Runs `test` in a process of its own with `script` as its mount helper, and
/// fails unless it passes there. Returns the directory of the helper.
fn passes_with_helper(test: &str, script: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("helper");
    let written = Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$1" > "$0" && chmod +x "$0""#])
        .arg(&helper)
        .arg(script)
        .status()
        .unwrap();
    assert!(written.success());
    let said = dir.path().join("said");
    let out = File::create(&said).unwrap();
    let mut child = Group(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("FUSERMOUNT_PATH", &helper)
            .env("CHILD_OF_THE_TEST", "1")
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out)
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    // A stop test waits up to `PATIENCE` twice.
    let limit = PATIENCE * 3;
    let Some(status) = wait_or_kill(&mut child.0, limit) else {
        panic!("{test} has not ended after {limit:?}");
    };
    let said = std::fs::read_to_string(&said).unwrap();
    assert!(status.success() && said.contains("1 passed"), "{said}");
    dir
}

/// A test child in a process group of its own, with the helpers it started.
/// Dropping it kills the group, and reaps the child within a second.
struct Group(Child);

impl Drop for Group {
    fn drop(&mut self) {
        let group = format!("-{}", self.0.id());
        let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
        let _ = wait_or_kill(&mut self.0, Duration::from_secs(1));
    }
}
