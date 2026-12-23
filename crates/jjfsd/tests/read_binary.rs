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

//! Smoke tests of the `jjfsd` binary that need no daemon and no FUSE.

use std::process::Command;

/// The binary under test. The crate of the other one runs this file, too, and
/// then it is that one, as a writable mount.
fn jjfsd() -> Command {
    let ours = option_env!("CARGO_BIN_EXE_jjfsd");
    let other = option_env!("CARGO_BIN_EXE_jjfsd-core-vfs");
    match (ours, other) {
        (Some(ours), _) => Command::new(ours),
        (None, Some(other)) => {
            let mut command = Command::new(other);
            command.arg("--writable");
            command
        }
        (None, None) => panic!("cargo builds one of the two"),
    }
}

#[test]
fn help_lists_the_flags() {
    let output = jjfsd().arg("--help").output().unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for flag in ["--daemon-socket", "--workspace", "--mount", "--state-dir"] {
        assert!(help.contains(flag), "{flag} missing from:\n{help}");
    }
}

#[test]
fn a_missing_flag_is_a_usage_error() {
    let output = jjfsd().output().unwrap();
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn an_unreachable_daemon_is_a_runtime_error() {
    let dir = tempfile::tempdir().unwrap();
    let output = jjfsd()
        .arg("--daemon-socket")
        .arg(dir.path().join("no.sock"))
        .args(["--workspace", "repo/ws", "--mount"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(!output.stderr.is_empty());
}
