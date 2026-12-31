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
//! --mount <dir> [--state-dir <dir>] [--shutdown-wait <seconds>]
//! [--no-passthrough] [--fuse-threads <n>]`

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use clap::CommandFactory as _;
use clap::FromArgMatches as _;

use crate::cas::WorkspaceRef;
use crate::settings::JJ_LIB_VERSION;

/// Serves one jj workspace from jj-daemon as a FUSE mount.
#[derive(Debug, clap::Parser)]
#[command(name = "jjfsd", version)]
pub struct Args {
    /// jj-daemon's Unix socket. At start, jjfsd waits up to 5 s for it.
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
    /// with changes no checkout has retired, how long to wait for jj-daemon to
    /// snapshot and check them out before unmounting, in seconds. jj-daemon
    /// starts at most one such snapshot every 2 s, so this allows for that. A
    /// snapshot or checkout still running, or a snapshot answered whose
    /// checkout has not come yet, extends the wait, up to three times this
    /// long. A second signal unmounts at once. jjfsd exits with status 3 when
    /// it stops with changes left behind, or with ignored files that a checkout
    /// may have made changes and no snapshot could check. The next start moves
    /// the bytes of written files to `lost-*`; files that were ignored until a
    /// checkout stay in place.
    #[arg(long, value_name = "SECONDS", default_value = "5", value_parser = parse_seconds)]
    pub shutdown_wait: Duration,

    /// Serve every read and write of a file jjfsd keeps locally itself,
    /// without asking the kernel for FUSE passthrough, for example to compare
    /// or benchmark the two. `JJFSD_PASSTHROUGH=off` (or `0`, `false`, `no`)
    /// does the same; `on`, `1`, `true`, `yes` or unset leave passthrough on.
    /// This flag wins over the variable.
    #[arg(long)]
    pub no_passthrough: bool,

    /// Threads that serve FUSE requests, 1 to 64; 8 by default on Linux, so a
    /// read waiting on jj-daemon leaves the others to serve the mount. More
    /// than 1 only on Linux: elsewhere the FUSE session refuses them (1 by
    /// default there).
    #[arg(long, value_name = "N", default_value_t = DEFAULT_FUSE_THREADS,
          value_parser = parse_fuse_threads)]
    pub fuse_threads: u16,
}

/// The default of `--fuse-threads`: 8 on Linux, where a read fetches its
/// content from jj-daemon without the store lock, so other requests go on
/// meanwhile on the other threads; 1 elsewhere, where fuser fails a session
/// with more.
pub const DEFAULT_FUSE_THREADS: u16 = if cfg!(target_os = "linux") { 8 } else { 1 };

/// The environment variable that turns FUSE passthrough off or on.
pub const PASSTHROUGH_ENV: &str = "JJFSD_PASSTHROUGH";

/// What `--version` prints after the binary's name, for a binary that serves
/// with the dispatcher `D`: the version, then the crate `D` comes from and the
/// jj-lib that is linked, one `name: value` line each. A test that is given
/// a binary reads from it which implementation it runs. `-V` prints the first
/// line alone.
pub fn version_report<D>() -> String {
    let path = std::any::type_name::<D>();
    let dispatcher = path.split("::").next().unwrap_or(path);
    format!(
        "{}\ndispatcher: {dispatcher}\njj-lib: {JJ_LIB_VERSION}",
        env!("CARGO_PKG_VERSION")
    )
}

impl Args {
    /// Parses the command line of a binary that serves with the dispatcher
    /// `D`, the type the binary constructs, so that `--version` cannot name
    /// another one. Exits on `--help`, `--version` and errors, as
    /// `clap::Parser::parse` does.
    pub fn parse_for<D>() -> Args {
        // clap keeps a `&'static str`; this runs once per process.
        let command = Args::command().long_version(&*version_report::<D>().leak());
        let mut matches = command.get_matches();
        Args::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| error.exit())
    }

    /// Whether to ask the kernel for FUSE passthrough, given the value of
    /// [`PASSTHROUGH_ENV`]. `--no-passthrough` wins over the variable, but a
    /// value the variable does not accept is an error either way.
    pub fn passthrough(&self, env: Option<OsString>) -> Result<bool, String> {
        let from_env = match env {
            None => true,
            Some(value) => parse_passthrough_env(&value)?,
        };
        Ok(from_env && !self.no_passthrough)
    }
}

fn parse_passthrough_env(value: &std::ffi::OsStr) -> Result<bool, String> {
    let text = value.to_string_lossy();
    match text.to_ascii_lowercase().as_str() {
        "" | "on" | "1" | "true" | "yes" => Ok(true),
        "off" | "0" | "false" | "no" => Ok(false),
        _ => Err(format!(
            "{PASSTHROUGH_ENV}={text:?} is not accepted: use off, 0, false or no to turn \
             passthrough off, or on, 1, true or yes (or leave it unset) to keep it on"
        )),
    }
}

fn parse_fuse_threads(value: &str) -> Result<u16, String> {
    let threads: u16 = value
        .parse()
        .map_err(|error| format!("not a thread count: {error}"))?;
    match threads {
        1..=64 if threads == 1 || cfg!(target_os = "linux") => Ok(threads),
        1..=64 => Err("more than 1 FUSE thread needs Linux".to_owned()),
        _ => Err("use 1 to 64 threads".to_owned()),
    }
}

fn parse_seconds(value: &str) -> Result<Duration, String> {
    let seconds: f64 = value
        .parse()
        .map_err(|error| format!("not a number of seconds: {error}"))?;
    Duration::try_from_secs_f64(seconds).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use clap::Parser as _;

    use super::*;

    fn args(extra: &[&str]) -> Args {
        let mut argv = vec![
            "jjfsd",
            "--daemon-socket",
            "/s",
            "--workspace",
            "repo/ws",
            "--mount",
            "/m",
        ];
        argv.extend_from_slice(extra);
        Args::try_parse_from(argv).unwrap()
    }

    fn env(value: &str) -> Option<OsString> {
        Some(OsString::from(value))
    }

    #[test]
    fn passthrough_is_on_by_default() {
        assert_eq!(args(&[]).passthrough(None), Ok(true));
        assert_eq!(args(&[]).passthrough(env("")), Ok(true));
    }

    #[test]
    fn no_passthrough_flag_turns_it_off() {
        assert_eq!(args(&["--no-passthrough"]).passthrough(None), Ok(false));
    }

    #[test]
    fn env_spellings_for_off() {
        for value in ["off", "OFF", "0", "false", "False", "no", "NO"] {
            assert_eq!(args(&[]).passthrough(env(value)), Ok(false), "{value}");
        }
    }

    #[test]
    fn env_spellings_for_on() {
        for value in ["on", "On", "1", "true", "TRUE", "yes", "Yes"] {
            assert_eq!(args(&[]).passthrough(env(value)), Ok(true), "{value}");
        }
    }

    #[test]
    fn flag_wins_over_env() {
        let args = args(&["--no-passthrough"]);
        assert_eq!(args.passthrough(env("on")), Ok(false));
        assert_eq!(args.passthrough(env("off")), Ok(false));
    }

    #[test]
    fn fuse_threads_above_one_need_linux() {
        #[cfg(target_os = "linux")]
        assert_eq!(args(&[]).fuse_threads, 8);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(args(&[]).fuse_threads, 1);
        let parse = |n: &str| {
            Args::try_parse_from([
                "jjfsd",
                "--daemon-socket",
                "/s",
                "--workspace",
                "repo/ws",
                "--mount",
                "/m",
                "--fuse-threads",
                n,
            ])
        };
        assert!(parse("0").is_err());
        assert!(parse("65").is_err());
        assert_eq!(parse("1").unwrap().fuse_threads, 1);
        assert_eq!(parse("8").is_ok(), cfg!(target_os = "linux"));
    }

    #[test]
    fn invalid_env_value_is_an_error() {
        let error = args(&[]).passthrough(env("of")).unwrap_err();
        assert!(error.contains(PASSTHROUGH_ENV), "{error}");
        assert!(error.contains("of"), "{error}");
        assert!(error.contains("off"), "{error}");
        // A flag does not hide a typo in the variable either.
        assert!(
            args(&["--no-passthrough"])
                .passthrough(env("bogus"))
                .is_err()
        );
    }
}
