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
//! --mount <dir> [--state-dir <dir>]`

use std::path::PathBuf;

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
}
