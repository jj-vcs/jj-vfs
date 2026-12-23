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

//! The `jjfsd` command line (C-D).

use std::path::PathBuf;

use clap::Parser as _;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cli::Args;

#[test]
fn parses_the_required_and_optional_flags() {
    let args = Args::try_parse_from([
        "jjfsd",
        "--daemon-socket",
        "/run/user/1000/jj-daemon/daemon.sock",
        "--workspace",
        "repo-123/default",
        "--mount",
        "/home/me/ws",
    ])
    .unwrap();
    assert_eq!(
        args.daemon_socket,
        PathBuf::from("/run/user/1000/jj-daemon/daemon.sock")
    );
    assert_eq!(args.workspace, WorkspaceRef::new("repo-123", "default"));
    assert_eq!(args.mount, PathBuf::from("/home/me/ws"));
    assert_eq!(args.state_dir, None);

    let args = Args::try_parse_from([
        "jjfsd",
        "--daemon-socket=/s",
        "--workspace=r/w",
        "--mount=/m",
        "--state-dir=/state",
    ])
    .unwrap();
    assert_eq!(args.state_dir, Some(PathBuf::from("/state")));
}

#[test]
fn every_required_flag_is_required() {
    for missing in ["--daemon-socket", "--workspace", "--mount"] {
        let mut argv = vec!["jjfsd"];
        for (flag, value) in [
            ("--daemon-socket", "/s"),
            ("--workspace", "r/w"),
            ("--mount", "/m"),
        ] {
            if flag != missing {
                argv.extend([flag, value]);
            }
        }
        assert!(
            Args::try_parse_from(argv).is_err(),
            "{missing} must be required"
        );
    }
}

#[test]
fn workspace_is_repository_id_slash_workspace_name() {
    assert_eq!(
        "r/w".parse::<WorkspaceRef>().unwrap(),
        WorkspaceRef::new("r", "w")
    );
    // Exactly one `/`, with a non-empty part on each side.
    for bad in ["", "r", "/w", "r/", "r/w/x"] {
        assert!(
            bad.parse::<WorkspaceRef>().is_err(),
            "{bad:?} must be rejected"
        );
    }
}

#[test]
fn workspace_ref_displays_as_parsed() {
    assert_eq!(WorkspaceRef::new("repo", "ws").to_string(), "repo/ws");
}

/// `--version` names the dispatcher the binary serves with and its jj-lib;
/// the first line, all that `-V` prints, stays the name and the version.
#[test]
fn version_names_the_dispatcher_and_jj_lib() {
    let print = |flag: &str| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_jjfsd"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success(), "{flag}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let version = concat!("jjfsd ", env!("CARGO_PKG_VERSION"), "\n");
    assert_eq!(print("-V"), version);
    assert_eq!(
        print("--version"),
        format!(
            "{version}dispatcher: core_vfs_reimpl\njj-lib: {}\n",
            jjfsd::settings::JJ_LIB_VERSION
        )
    );
}
