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

//! The `jjfsd` command line (C-D). Owner: package A5 (the binary); the flags
//! themselves are a contract.
//!
//! `jjfsd --daemon-socket <path> --workspace <repository_id>/<workspace_name>
//! --mount <dir> [--state-dir <dir>] [--shutdown-wait <seconds>]`

use std::path::PathBuf;
use std::time::Duration;

use crate::cas::WorkspaceRef;

/// Serves one jj workspace from jj-daemon as a FUSE mount.
#[derive(Debug, clap::Parser)]
#[command(name = "jjfsd", version)]
pub struct Args {
    /// jj-daemon's Unix socket.
    #[arg(long, value_name = "PATH")]
    pub daemon_socket: PathBuf,

    /// The workspace to serve, as `<repository_id>/<workspace_name>`.
    #[arg(long, value_name = "REPOSITORY_ID/WORKSPACE_NAME")]
    pub workspace: WorkspaceRef,

    /// The directory to mount the workspace on.
    #[arg(long, value_name = "DIR")]
    pub mount: PathBuf,

    /// Where jjfsd keeps staging files. Default: a directory under
    /// `$XDG_STATE_HOME`, chosen by the binary.
    #[arg(long, value_name = "DIR")]
    pub state_dir: Option<PathBuf>,

    /// On SIGINT, SIGTERM, SIGHUP or SIGQUIT, or an unmount from outside,
    /// with writes no snapshot has seen, how long to wait for jj-daemon to
    /// snapshot them before unmounting, in seconds. jj-daemon starts at most
    /// one such snapshot every 2 s, so this allows for that. A snapshot or
    /// checkout still running, or a snapshot answered whose checkout has not
    /// come yet, extends the wait, up to three times this long. A second
    /// signal unmounts at once. jjfsd exits with status 3 when it stops with
    /// changes left behind; the next start moves their bytes to `lost-*`.
    #[arg(long, value_name = "SECONDS", default_value = "5", value_parser = parse_seconds)]
    pub shutdown_wait: Duration,
}

fn parse_seconds(value: &str) -> Result<Duration, String> {
    let seconds: f64 = value
        .parse()
        .map_err(|error| format!("not a number of seconds: {error}"))?;
    Duration::try_from_secs_f64(seconds).map_err(|error| error.to_string())
}
