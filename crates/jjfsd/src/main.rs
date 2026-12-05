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

//! Entry point of the `jjfsd` binary: serves one jj workspace from jj-daemon
//! as a FUSE mount, in the foreground, until SIGINT, SIGTERM, SIGHUP or
//! SIGQUIT, an unmount from outside, or the end of the `Control` stream
//! (exit status 1).
//!
//! Startup order: connect and `Hello`; `ListWorkspaces` for the root tree;
//! build the root (a `JjDirectory` plus the `.jj` marker), `VfsCore` and the
//! mount; then run the `Control` stream. Until package A6 lands, the control
//! handler answers every snapshot and checkout with "not implemented".

use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser as _;
use core_vfs::clock::RealClock;
use core_vfs::error::VfsError;
use core_vfs::error::VfsResult;
use core_vfs::fuser_adapter::AdapterConfig;
use core_vfs::fuser_adapter::FuserAdapter;
use core_vfs::user_context::UserContext;
use core_vfs::vfs_core::VfsCore;
use jjfsd::backends::jj_directory::root_directory;
use jjfsd::backends::jj_directory::root_extensions;
use jjfsd::cas::CasClient;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::cli::Args;
use jjfsd::control::ControlFailure;
use jjfsd::control::ControlHandler;
use jjfsd::control::ControlOptions;
use jjfsd::control::DirtySignal;
use jjfsd::control::SnapshotOutcome;
use jjfsd::control::run_control_with;
use jjfsd::marker::MarkerConfig;

/// The protocol major version this jjfsd speaks.
const PROTOCOL_MAJOR: u32 = 1;

/// Until package A6: no snapshot, no checkout, nothing dirty.
struct NotImplementedHandler {
    root: TreeId,
}

impl ControlHandler for NotImplementedHandler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        Err(ControlFailure::Internal(
            "snapshot is not implemented yet".to_owned(),
        ))
    }

    fn checkout(&self, _: &TreeId, _: Option<u64>) -> Result<(), ControlFailure> {
        Err(ControlFailure::Internal(
            "checkout is not implemented yet".to_owned(),
        ))
    }

    fn current_root(&self) -> TreeId {
        self.root.clone()
    }

    fn has_dirty_entries(&self) -> bool {
        false
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("jjfsd: {error}");
            ExitCode::FAILURE
        }
    }
}

/// `$XDG_STATE_HOME/jjfsd/<repository_id>/<workspace_name>`, falling back to
/// `~/.local/state`.
fn default_state_dir(workspace: &WorkspaceRef) -> VfsResult<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|value| !value.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => {
            let home = std::env::var_os("HOME").ok_or_else(|| {
                VfsError::failed_precondition("neither XDG_STATE_HOME nor HOME is set")
            })?;
            PathBuf::from(home).join(".local/state")
        }
    };
    Ok(base
        .join("jjfsd")
        .join(&workspace.repository_id)
        .join(&workspace.workspace_name))
}

/// Whether `mountpoint` is listed in `/proc/self/mountinfo`.
fn is_mounted(mountpoint: &Path) -> bool {
    let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return true;
    };
    // mountinfo escapes space, tab, newline and backslash as octal.
    let wanted = mountpoint
        .to_string_lossy()
        .replace('\\', "\\134")
        .replace(' ', "\\040")
        .replace('\t', "\\011")
        .replace('\n', "\\012");
    mountinfo
        .lines()
        .any(|line| line.split(' ').nth(4) == Some(wanted.as_str()))
}

fn run(args: Args) -> VfsResult<()> {
    validate_workspace(&args.workspace)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| VfsError::internal("cannot start the runtime").with_source(error))?;
    let handle = runtime.handle().clone();

    let socket = std::path::absolute(&args.daemon_socket)
        .map_err(|error| VfsError::invalid_argument("bad --daemon-socket").with_source(error))?;
    // Resolved, so it matches the path in /proc/self/mountinfo.
    let mount = std::fs::canonicalize(&args.mount).map_err(|error| {
        VfsError::invalid_argument(format!("bad --mount {}", args.mount.display()))
            .with_source(error)
    })?;
    let mount_is_empty = std::fs::read_dir(&mount)
        .map_err(|error| {
            VfsError::invalid_argument(format!("cannot read --mount {}", mount.display()))
                .with_source(error)
        })?
        .next()
        .is_none();
    if !mount_is_empty {
        return Err(VfsError::invalid_argument(format!(
            "--mount {} is not empty",
            mount.display()
        )));
    }
    let state_dir = match &args.state_dir {
        Some(dir) => dir.clone(),
        None => default_state_dir(&args.workspace)?,
    };

    let grpc = handle.block_on(GrpcCasClient::connect(&socket))?;
    let channel = grpc.channel();
    let cas: Arc<dyn CasClient> = Arc::new(grpc);
    let hello = handle.block_on(cas.hello())?;
    if hello.major != PROTOCOL_MAJOR {
        return Err(VfsError::failed_precondition(format!(
            "jj-daemon speaks protocol major version {}, jjfsd speaks {PROTOCOL_MAJOR}",
            hello.major
        )));
    }
    let root_tree_id = handle
        .block_on(cas.list_workspaces())?
        .into_iter()
        .find(|info| info.workspace == args.workspace)
        .map(|info| info.root_tree_id)
        .ok_or_else(|| {
            VfsError::not_found_with_message(format!(
                "jj-daemon does not serve workspace {}",
                args.workspace
            ))
        })?;

    // Only after a successful connect, `Hello` and `ListWorkspaces`, so a
    // daemon that refuses us leaves no directory behind. A failure to mount
    // after this point leaves the (private, reusable) state directory.
    create_private_dir(&state_dir)?;

    let marker = MarkerConfig {
        daemon_socket: socket,
        workspace: args.workspace.clone(),
    };
    let extensions = root_extensions(Arc::clone(&cas), args.workspace.clone(), Some(marker));
    // SAFETY: getuid and getgid have no preconditions and cannot fail.
    let owner = UserContext::new(unsafe { libc::getuid() }, unsafe { libc::getgid() });
    let core = VfsCore::new(
        Box::new(root_directory(root_tree_id.clone())),
        owner,
        extensions,
        Arc::new(RealClock),
        handle.clone(),
    );
    let session = FuserAdapter::new(Arc::new(core), AdapterConfig::default()).mount(&mount)?;
    tracing::info!(workspace = %args.workspace, mount = %mount.display(), "mounted");

    let (dirty_signal, dirty_receiver) = DirtySignal::new();
    let handler = Arc::new(NotImplementedHandler { root: root_tree_id });
    let mut control = handle.spawn(run_control_with(
        channel,
        args.workspace.clone(),
        handler,
        dirty_receiver,
        control_options(),
    ));

    let exit = handle.block_on(wait_for_exit(&mount, &mut control));
    // A snapshot handler may still be running on a blocking thread, so do not
    // wait for the task: abort it and bound the runtime shutdown below.
    control.abort();
    let result = match exit {
        Exit::Unmounted => {
            tracing::info!("unmounted from outside");
            session.join()
        }
        Exit::Signal => {
            tracing::info!("shutting down");
            session.unmount()
        }
        Exit::ControlEnded(error) => {
            tracing::error!(%error, "the Control stream ended; shutting down");
            session.unmount().and(Err(error))
        }
    };
    drop(dirty_signal);
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

/// The environment variable that shortens the `Control` stream's budget.
const BUDGET_VARIABLE: &str = "JJFSD_TEST_CONTROL_BUDGET_MS";

/// The longest accepted override: the default budget, so the override can only
/// shorten it.
const MAX_BUDGET_MS: u64 = 30_000;

/// Parses the override: a number of milliseconds from 1 to 30000.
fn parse_budget(value: &str) -> Option<Duration> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .filter(|millis| (1..=MAX_BUDGET_MS).contains(millis))
        .map(Duration::from_millis)
}

/// The `Control` stream's timing: the defaults (give up after 30 s of failed
/// reconnects). `JJFSD_TEST_CONTROL_BUDGET_MS` is test-only, undocumented for
/// users, and can only shorten the budget (1 to 30000 ms), together with every
/// timeout. A warning is logged whenever it is active, or when its value is
/// refused and the defaults are used.
fn control_options() -> ControlOptions {
    let Some(value) = std::env::var_os(BUDGET_VARIABLE) else {
        return ControlOptions::default();
    };
    let Some(budget) = value.to_str().and_then(parse_budget) else {
        tracing::warn!(
            "ignoring {BUDGET_VARIABLE}={value:?}: it must be 1 to {MAX_BUDGET_MS}; using the \
             defaults"
        );
        return ControlOptions::default();
    };
    tracing::warn!("{BUDGET_VARIABLE} is set: giving up on the Control stream after {budget:?}");
    shortened_options(budget)
}

/// The defaults with every duration capped at `budget` and never above its
/// default, so the result is never slower than `ControlOptions::default()`.
fn shortened_options(budget: Duration) -> ControlOptions {
    let defaults = ControlOptions::default();
    ControlOptions {
        reconnect_budget: budget.min(defaults.reconnect_budget),
        backoff_initial: Duration::from_millis(20)
            .min(budget)
            .min(defaults.backoff_initial),
        backoff_max: Duration::from_millis(100)
            .min(budget)
            .min(defaults.backoff_max),
        open_timeout: budget.min(defaults.open_timeout),
        // A stream counts as stable once it outlived the budget, so a short
        // budget is not stretched by a stream that merely attached; and a
        // handler still running after a break is waited for no longer than the
        // budget, so the exit stays bounded. Neither exceeds its default.
        stable_after: budget.min(defaults.stable_after),
        handler_wait: budget.min(defaults.handler_wait),
    }
}

/// Why the daemon stops serving.
enum Exit {
    /// SIGINT, SIGTERM, SIGHUP or SIGQUIT.
    Signal,
    /// Someone unmounted from outside.
    Unmounted,
    /// `run_control` gave up (jj-daemon is gone) or died.
    ControlEnded(VfsError),
}

/// A repository id or workspace name becomes a path component of the state
/// directory, so it must not climb out of it.
fn validate_workspace(workspace: &WorkspaceRef) -> VfsResult<()> {
    for (what, part) in [
        ("repository id", &workspace.repository_id),
        ("workspace name", &workspace.workspace_name),
    ] {
        if part.is_empty() || part.contains('/') || part == "." || part == ".." {
            return Err(VfsError::invalid_argument(format!(
                "invalid {what} {part:?} in --workspace"
            )));
        }
    }
    Ok(())
}

/// Creates `dir` and its missing parents with mode 0700. An existing `dir`
/// must be ours, and is tightened to 0700.
fn create_private_dir(dir: &Path) -> VfsResult<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    let failed = |what: &str, error: std::io::Error| {
        VfsError::internal(format!("{what} {}", dir.display())).with_source(error)
    };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|error| failed("cannot create", error))?;
    let metadata = std::fs::metadata(dir).map_err(|error| failed("cannot stat", error))?;
    // SAFETY: getuid has no preconditions and cannot fail.
    if metadata.uid() != unsafe { libc::getuid() } {
        return Err(VfsError::failed_precondition(format!(
            "state directory {} is not owned by the current user",
            dir.display()
        )));
    }
    if metadata.permissions().mode() & 0o777 != 0o700 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| failed("cannot chmod", error))?;
    }
    Ok(())
}

/// Waits for a termination signal, an unmount from outside (`mount` is no
/// longer a mount point), or the end of the `Control` stream task.
async fn wait_for_exit(mount: &Path, control: &mut tokio::task::JoinHandle<VfsResult<()>>) -> Exit {
    use tokio::signal::unix::SignalKind;
    use tokio::signal::unix::signal;

    let kinds = [
        SignalKind::interrupt(),
        SignalKind::terminate(),
        SignalKind::hangup(),
        SignalKind::quit(),
    ];
    let mut signals = Vec::new();
    for kind in kinds {
        match signal(kind) {
            Ok(stream) => signals.push(stream),
            Err(error) => {
                return Exit::ControlEnded(
                    VfsError::internal("cannot install signal handlers").with_source(error),
                );
            }
        }
    }
    let [mut interrupt, mut terminate, mut hangup, mut quit] =
        <[_; 4]>::try_from(signals).unwrap_or_else(|_| unreachable!("four signals"));
    let mut poll = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            _ = interrupt.recv() => return Exit::Signal,
            _ = terminate.recv() => return Exit::Signal,
            _ = hangup.recv() => return Exit::Signal,
            _ = quit.recv() => return Exit::Signal,
            ended = &mut *control => {
                return Exit::ControlEnded(match ended {
                    Ok(Ok(())) => VfsError::unavailable("the Control stream ended"),
                    Ok(Err(error)) => error,
                    Err(error) => VfsError::internal("the Control task died").with_source(error),
                });
            }
            _ = poll.tick() => {
                if !is_mounted(mount) {
                    return Exit::Unmounted;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_budget_override_only_accepts_1_to_30000_ms() {
        assert_eq!(parse_budget("2000"), Some(Duration::from_millis(2000)));
        assert_eq!(parse_budget("1"), Some(Duration::from_millis(1)));
        assert_eq!(parse_budget("30000"), Some(Duration::from_secs(30)));
        assert_eq!(parse_budget(" 500 "), Some(Duration::from_millis(500)));
        assert_eq!(parse_budget("0"), None);
        assert_eq!(parse_budget("30001"), None);
        assert_eq!(parse_budget("-5"), None);
        assert_eq!(parse_budget("fast"), None);
        assert_eq!(parse_budget(""), None);
        assert_eq!(parse_budget("1.5"), None);
        // Overflows u64.
        assert_eq!(parse_budget("99999999999999999999"), None);
    }

    #[test]
    fn the_override_never_makes_any_timing_longer_than_the_default() {
        let defaults = ControlOptions::default();
        for millis in [1, 2000, 10_001, 30_000] {
            let budget = parse_budget(&millis.to_string()).unwrap();
            // Destructured, so a field added to ControlOptions fails to
            // compile here until it is checked too.
            let ControlOptions {
                reconnect_budget,
                backoff_initial,
                backoff_max,
                open_timeout,
                stable_after,
                handler_wait,
            } = shortened_options(budget);
            assert!(reconnect_budget <= defaults.reconnect_budget, "{millis}");
            assert!(backoff_initial <= defaults.backoff_initial, "{millis}");
            assert!(backoff_max <= defaults.backoff_max, "{millis}");
            assert!(open_timeout <= defaults.open_timeout, "{millis}");
            assert!(stable_after <= defaults.stable_after, "{millis}");
            assert!(handler_wait <= defaults.handler_wait, "{millis}");
            assert!(stable_after <= budget && handler_wait <= budget);
            assert!(reconnect_budget <= budget && open_timeout <= budget);
        }
        // 10001 ms must not lift the open timeout above its 10 s default.
        assert_eq!(
            shortened_options(Duration::from_millis(10_001)).open_timeout,
            Duration::from_secs(10)
        );
    }
}
