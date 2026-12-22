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

//! Stops whose `FUSERMOUNT_PATH` names a helper that mounts, but refuses to
//! unmount. A process of its own has that variable.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use common::FlatFs;
use common::MountPoint;
use common::abort_connection;
use common::can_mount;
use common::config;
use common::fusermount;
use common::mount_entry;
use core_vfs_fuse::TransportError;

const HELPER: &str = r#"#!/bin/sh
case "$1" in
  -u) : > "$0.asked"; exit 1 ;;
esac
exec fusermount3 "$@"
"#;

#[test]
fn the_chosen_helper_is_asked_and_its_refusal_reported() {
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
        .arg(HELPER)
        .status()
        .unwrap();
    assert!(written.success());
    let ran = Command::new(std::env::current_exe().unwrap())
        .arg("--nocapture")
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
        let result = session.unmount();
        let left = mount_entry(&at.path).is_some();
        if left {
            fusermount("-uz", &at.path);
        }
        assert!(left, "dead {dead}: another helper unmounted, {result:?}");
        assert!(asked.exists(), "dead {dead}: {result:?}");
        std::fs::remove_file(&asked).unwrap();
        // The session goes on after a refusal only if its connection lives.
        // Without one it has ended, and what is left is a mount.
        match result {
            Err(TransportError::Unmount(_)) if !dead => {}
            Err(TransportError::LeftBehind { .. }) if dead => {}
            other => panic!("dead {dead}: {other:?}"),
        }
    }
}
