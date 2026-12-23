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

//! Stops whose `FUSERMOUNT_PATH` names a helper that mounts, but does not
//! unmount. A process of its own has that variable.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc;
use std::thread;

use common::FlatFs;
use common::MountPoint;
use common::PATIENCE;
use common::abort_connection;
use common::can_mount;
use common::config;
use common::fusermount;
use common::mount_entry;
use core_vfs_fuse::TransportError;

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
    if let Some(helper) = std::env::var_os("FUSERMOUNT_PATH")
        && std::env::var_os("CHILD_OF_THE_TEST").is_some()
    {
        return stops_with(Path::new(&helper));
    }
    let dir = tempfile::tempdir().unwrap();
    let helper = dir.path().join("helper");
    let written = Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$1" > "$0" && chmod +x "$0""#])
        .arg(&helper)
        .arg(format!(
            "#!/bin/sh\ncase \"$1\" in -u) : > \"$0.asked\"; exit {status} ;; esac\nexec \
             fusermount3 \"$@\"\n"
        ))
        .status()
        .unwrap();
    assert!(written.success());
    let ran = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("FUSERMOUNT_PATH", &helper)
        .env("CHILD_OF_THE_TEST", "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&ran.stdout) + String::from_utf8_lossy(&ran.stderr);
    assert!(ran.status.success() && said.contains("1 passed"), "{said}");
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
