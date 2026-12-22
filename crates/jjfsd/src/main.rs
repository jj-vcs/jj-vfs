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
//! (exit status 1). That stream ends only when jj-daemon refuses the
//! workspace while no write is unsnapshotted, or when its task dies; either
//! way jjfsd then checks the store once more and warns about any write left
//! behind, as after a signal. While jj-daemon is away, however long, or
//! refuses a workspace with such writes, the mount stays and the `Control`
//! stream keeps reconnecting: unmounting would lose those writes.
//!
//! On the first signal with such writes, or an unmount from outside, while
//! the `Control` stream is attached, jjfsd announces them again
//! (`WorkspaceDirty` with `stopping`, so that jj-daemon snapshots without
//! waiting for its interval or a failed snapshot's backoff), says on stderr
//! that it waits, and keeps serving until jj-daemon's snapshot and checkout
//! retire them and the checkout's answer has left, for at most
//! `--shutdown-wait` (default 5 s: a jj-daemon that ignores `stopping` starts
//! at most one snapshot every 2 s). The wait is extended, up to three times
//! as long, while a request is unanswered or a snapshot that reported changes
//! still waits for its checkout. A second signal, the end of that wait, or
//! no attached stream stops the wait with an error that counts the changes
//! left behind, and jjfsd exits with status 3: their staging files stay
//! under `--state-dir` and the next start moves them to `lost-*`, with the
//! files that name their paths (see `manifest`): nothing replays them yet.
//! From then on no
//! checkout may start retiring entries (`Overlay::close_checkouts`), since
//! nothing would deliver its answer and staging is all that is left; one
//! retiring entries, or whose answer has not left, gets a few seconds to
//! finish. An unmount can be lazy (ours always is), so writes made until the
//! last process lets go of the mount are settled the same way after it.
//!
//! A checkout can also make a change of an ignored file, without a write: the
//! new tree tracks it, or no longer ignores it. Until a snapshot has looked,
//! the stop treats that like a write: it announces and waits, and a snapshot
//! that finds nothing ends the wait. If none could tell, the stop says so and
//! exits with status 3. Those files stay in place.
//!
//! Startup order: connect and `Hello`; `ListWorkspaces` for the root tree;
//! build the root (a `JjDirectory` plus the `.jj` marker) and `VfsCore`; run
//! the `Control` stream with jjfsd's snapshot and checkout handler (package
//! A6), whose overlay keeps the dirty state under `--state-dir`; and only
//! when jj-daemon's `Settings`, the reply to the attach, have arrived and
//! passed (`jj-lib` version), mount. Until then nothing is served, and a
//! failed attach (jj-daemon unreachable, no `Settings` within the timeout, a
//! wrong first message, another jj-lib version) exits with an error and
//! mounts nothing: there is no write yet to keep a mount for. A signal
//! meanwhile stops the start. The settings are kept in memory only; each
//! attach, also after the mount is up, replaces them.

use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::Parser as _;
use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::fuser_adapter::AdapterConfig;
use core_vfs_reimpl::fuser_adapter::FuserAdapter;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::vfs_core::VfsCore;
use jjfsd::backends::jj_directory::root_directory;
use jjfsd::backends::jj_directory::root_extensions;
use jjfsd::cas::CasClient;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::checkout::JjControlHandler;
use jjfsd::cli::Args;
use jjfsd::control::ControlOptions;
use jjfsd::control::DirtySignal;
use jjfsd::control::run_control_with;
use jjfsd::marker::MarkerConfig;
use jjfsd::overlay::CheckoutPhase;
use jjfsd::overlay::Overlay;
use jjfsd::overlay::create_state_dir;
use jjfsd::read_only::GatedFilesystem;
use jjfsd::settings::SettingsHandle;
use jjfsd::snapshot::ChangesLeft;
use tokio::signal::unix::Signal;
use tokio::signal::unix::SignalKind;

/// The protocol major version this jjfsd speaks.
const PROTOCOL_MAJOR: u32 = 1;

fn main() -> ExitCode {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let args = Args::parse();
    let passthrough = match args.passthrough(std::env::var_os(jjfsd::cli::PASSTHROUGH_ENV)) {
        Ok(passthrough) => passthrough,
        Err(error) => {
            eprintln!("jjfsd: {error}");
            return ExitCode::from(2);
        }
    };
    // Spans go to an OTLP collector only if `OTEL_EXPORTER_OTLP_ENDPOINT` is
    // set (see `jjfsd::telemetry`). The guard sends the last ones when it is
    // dropped at the end of `main`, after `run` has shut the runtime down.
    let (otlp, _spans) = jjfsd::telemetry::otlp_layer().unzip();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(tracing_subscriber::EnvFilter::from_default_env()),
        )
        .with(otlp)
        .init();
    match run(args, passthrough) {
        Ok(Stopped::Clean) => ExitCode::SUCCESS,
        Ok(Stopped::ChangesLeft) => ExitCode::from(EXIT_CHANGES_LEFT),
        Err(error) => {
            eprintln!("jjfsd: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The adapter configuration jjfsd mounts with.
fn adapter_config(passthrough: bool, fuse_threads: u16) -> AdapterConfig {
    // readdirplus stays off in jjfsd: it makes every first listing of a
    // directory call StatFile once per clean file, until ReadTree carries
    // sizes. The kernel then does a plain readdir.
    AdapterConfig {
        readdirplus: false,
        passthrough,
        n_threads: usize::from(fuse_threads),
        ..AdapterConfig::default()
    }
}

/// The exit status of a stop that left changes behind: ones that no checkout
/// has retired, whether jj-daemon did not snapshot them, or did but its
/// checkout did not come; ones whose checkout's answer was lost; or ignored
/// files that a checkout may have made changes and no snapshot could check.
/// The next start moves changes to `lost-*`, and shows ignored files in place.
///
/// Status 0 means that none of these is left: every change is in a commit that
/// a checkout brought back, or was undone, and that checkout's answer has left.
const EXIT_CHANGES_LEFT: u8 = 3;

/// How serving ended, when it ended without an error or left changes behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stopped {
    Clean,
    ChangesLeft,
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

fn run(args: Args, passthrough: bool) -> VfsResult<Stopped> {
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
        .block_on(cas.workspace_info(&args.workspace))?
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
    let (dirty_signal, dirty_receiver) = DirtySignal::new();
    let attach_state = dirty_signal.clone();
    // Before the overlay computes how many files it may hold open.
    jjfsd::overlay::raise_open_file_limit();
    let overlay =
        Overlay::new(&state_dir, root_tree_id.clone(), dirty_signal).map_err(|error| {
            VfsError::failed_precondition(format!(
                "cannot use --state-dir {}: {error}",
                state_dir.display()
            ))
        })?;
    let overlay = Arc::new(overlay);
    let mut extensions = root_extensions(Arc::clone(&cas), args.workspace.clone(), Some(marker));
    extensions.insert(Arc::clone(&overlay));
    // SAFETY: getuid and getgid have no preconditions and cannot fail.
    let owner = UserContext::new(unsafe { libc::getuid() }, unsafe { libc::getgid() });
    let core = Arc::new(VfsCore::new(
        Box::new(root_directory(root_tree_id)),
        owner,
        extensions,
        Arc::new(RealClock),
        handle.clone(),
    ));
    // Hard links between ignored files come back before anyone looks.
    if let Err(error) = jjfsd::snapshot::restore_hard_links(&core) {
        tracing::warn!("cannot restore the hard links of ignored files yet: {error}");
    }
    // Before mounting, so a failure leaves nothing to unmount.
    let mut signals = {
        let _guard = runtime.enter();
        Signals::install().map_err(|error| {
            VfsError::internal("cannot install signal handlers").with_source(error)
        })?
    };
    let handler = Arc::new(JjControlHandler::new(
        core.clone(),
        Arc::clone(&overlay),
        Arc::clone(&cas),
        args.workspace.clone(),
    ));
    let settings = SettingsHandle::new();
    let mut control = handle.spawn(run_control_with(
        channel,
        args.workspace.clone(),
        handler.clone(),
        dirty_receiver,
        ControlOptions {
            settings: settings.clone(),
            give_up_before_settings: true,
            ..ControlOptions::default()
        },
    ));
    // No mount before the settings: the mount would serve a tree that
    // jj-daemon, and the ignore rules, may not yet agree with.
    match handle.block_on(wait_for_first_settings(
        &settings,
        &mut control,
        &mut signals,
    )) {
        Started::Settings => {}
        Started::Signal => {
            tracing::info!("stopped before the settings arrived; nothing was mounted");
            control.abort();
            runtime.shutdown_timeout(Duration::from_secs(2));
            return Ok(Stopped::Clean);
        }
        Started::Failed(error) => {
            control.abort();
            runtime.shutdown_timeout(Duration::from_secs(2));
            return Err(error);
        }
    }
    // Every change goes through the gate, so that the Control task can make the
    // mount read-only without a write slipping past it.
    let gated = Arc::new(GatedFilesystem::new(core, handler.write_gate()));
    if !passthrough {
        tracing::info!("FUSE passthrough is off; jjfsd serves every read and write itself");
    }
    let session = match FuserAdapter::new(gated, adapter_config(passthrough, args.fuse_threads))
        .mount(&mount)
    {
        Ok(session) => session,
        Err(error) => {
            // The Control task is attached: stop it before returning, so that
            // jj-daemon sees the stream end now and no task outlives the
            // failed start.
            control.abort();
            runtime.shutdown_timeout(Duration::from_secs(2));
            return Err(error);
        }
    };
    tracing::info!(workspace = %args.workspace, mount = %mount.display(), "mounted");

    let exit = handle.block_on(wait_for_exit(&mount, &mut control, &mut signals));
    let settle_because = |signals: &mut Signals, detached: &'static str| {
        handle.block_on(settle_before_unmount(Settle {
            handler: &handler,
            overlay: &overlay,
            attach_state: &attach_state,
            state_dir: &state_dir,
            wait: args.shutdown_wait,
            detached,
            signals,
        }))
    };
    let settle = |signals: &mut Signals| settle_because(signals, NOT_ATTACHED);
    let settled_now = || is_settled(&overlay, &attach_state);
    // An unmount from outside (`fusermount -u`) is a stop like a signal: the
    // store still holds the writes, so jj-daemon can still snapshot them.
    let mut settled = !matches!(exit, Exit::Signal | Exit::Unmounted) || settle(&mut signals);
    // Either unmount can be lazy (`fusermount -uz`, and always ours): a process
    // with its cwd or an open file in the mount wrote until it let go, and the
    // end of the session waits for that, however long. Settle those writes too,
    // unless the first settle was cut short or timed out: it has warned, and
    // `close_for_good` counts and tells what came later.
    //
    // Nothing can write once the session ended, so there is no third settle.
    //
    // Bound of the whole stop, not counting how long a process keeps the
    // mount in use, and with W for `--shutdown-wait`:
    // * one settle: 3 W (W if jj-daemon is not busy with a request), plus
    //   APPLY_WAIT and FINAL_COUNT_WAIT if it gives up;
    // * a second one only if the first settled everything;
    // * the unmount: a snapshot that waits for jj-daemon holds the store lock.
    //   After a settle that gave up that is one CALL_TIMEOUT, for a read that
    //   began before: later ones are refused (`Overlay::close_fetching`). After
    //   one that settled everything, a snapshot can still begin while a process
    //   uses the mount. It is refused reads once it has run for a CALL_TIMEOUT
    //   (`Overlay::limit_snapshot_reads`), so the last one ends after two at
    //   most. Neither is one per ignored file;
    // * the end: APPLY_WAIT, FINAL_COUNT_WAIT, ANSWER_GRACE and 2 s for the
    //   runtime.
    // So 3 W + 24.2 s with one settle, and 6 W + 40.2 s with two, also with a
    // frozen jj-daemon and a busy mount.
    //
    // Not covered, as they hold the store lock for longer: a checkout that is
    // still reading trees (one CALL_TIMEOUT for each), and a rule file that
    // trickles in, whose read is limited by `fetch_deadline`, not CALL_TIMEOUT.
    // Nor are the reads of a process that goes on using the mount. And what is
    // refused is a read, not a call: one that began before can take several
    // calls (`StatFile` and `ReadFile`, or the pages of `ReadTree`). With a
    // frozen jj-daemon the first one fails; a slow one can answer each just in
    // time.
    if settled {
        overlay.limit_snapshot_reads(Some(jjfsd::cas_grpc::CALL_TIMEOUT));
    }
    let settle_late = |settled: bool, signals: &mut Signals| {
        overlay.limit_snapshot_reads(None);
        if settled && !settled_now() {
            settle(signals)
        } else {
            settled
        }
    };
    let result = match exit {
        Exit::Unmounted => {
            tracing::info!("unmounted from outside");
            let result = session.join();
            settled = settle_late(settled, &mut signals);
            result
        }
        Exit::Signal => {
            tracing::info!("shutting down");
            let result = session.unmount();
            settled = settle_late(settled, &mut signals);
            result
        }
        Exit::ControlEnded(error) => {
            tracing::error!(%error, "the Control stream ended; shutting down");
            let result = session.unmount();
            // Nothing can snapshot from here on. When the stream ended on a
            // jj-lib mismatch, the Control task made the mount read-only before
            // it found the workspace clean, so no write was acknowledged after
            // that and the store holds none; a refusal that does not do this
            // (an unknown workspace) can still leave one that landed after the
            // check, and so can a task that died. Settling without a stream
            // counts them and says where they go, as after a signal.
            settled = settle_because(&mut signals, CONTROL_ENDED);
            result.and(Err(error))
        }
    };
    settled = handle.block_on(close_for_good(
        &handler,
        &overlay,
        &attach_state,
        &state_dir,
        settled,
        &mut signals,
    ));
    // Only after unmounting, which gives the connection time to write out an
    // answer the transport took. A snapshot handler may still be running on a
    // blocking thread, so do not wait for the task: abort it and bound the
    // runtime shutdown below.
    control.abort();
    runtime.shutdown_timeout(Duration::from_secs(2));
    // A thread that outlived the shutdown above may keep the overlay, and its
    // last chance to repair the index on drop, alive past exit.
    overlay.repair_index_at_shutdown();
    stopped(result, settled)
}

/// How a stop ended whose session ended with `result`. Changes left behind
/// decide the exit status, as the user can still put them back; an error is
/// then only printed.
fn stopped(result: VfsResult<()>, settled: bool) -> VfsResult<Stopped> {
    if settled {
        return result.map(|()| Stopped::Clean);
    }
    if let Err(error) = result {
        eprintln!("jjfsd: {error}");
    }
    Ok(Stopped::ChangesLeft)
}

/// Why the daemon stops serving.
enum Exit {
    /// SIGINT, SIGTERM, SIGHUP or SIGQUIT.
    Signal,
    /// Someone unmounted from outside.
    Unmounted,
    /// `run_control` ended (jj-daemon refused the workspace) or died.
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

/// Creates `dir` and its missing parents with mode 0700 (`create_state_dir`).
/// An existing `dir` must be ours, and is tightened to 0700.
fn create_private_dir(dir: &Path) -> VfsResult<()> {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    let failed = |what: &str, error: std::io::Error| {
        VfsError::internal(format!("{what} {}", dir.display())).with_source(error)
    };
    create_state_dir(dir).map_err(|error| failed("cannot create", error))?;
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

/// The termination signals jjfsd handles: SIGINT, SIGTERM, SIGHUP, SIGQUIT.
struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
    quit: Signal,
}

impl Signals {
    /// Installs the handlers; call within the runtime.
    fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::signal;
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            quit: signal(SignalKind::quit())?,
        })
    }

    /// Waits for the next of them.
    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
            _ = self.hangup.recv() => {}
            _ = self.quit.recv() => {}
        }
    }
}

/// How the wait for the first `Settings` ended.
enum Started {
    Settings,
    Signal,
    Failed(VfsError),
}

/// Waits until the `Control` stream has stored its first `Settings`, a
/// termination signal, or the end of the `Control` task, which at startup is
/// the error of a failed attach.
async fn wait_for_first_settings(
    settings: &SettingsHandle,
    control: &mut tokio::task::JoinHandle<VfsResult<()>>,
    signals: &mut Signals,
) -> Started {
    let mut changes = settings.subscribe();
    tokio::select! {
        () = signals.recv() => Started::Signal,
        arrived = changes.wait_for(Option::is_some) => match arrived {
            Ok(_) => Started::Settings,
            Err(_) => Started::Failed(VfsError::internal("the settings handle closed")),
        },
        ended = &mut *control => Started::Failed(match ended {
            Ok(Err(error)) => error,
            Ok(Ok(())) => VfsError::unavailable("the Control stream ended before the settings"),
            Err(error) => VfsError::internal("the Control task died").with_source(error),
        }),
    }
}

/// Waits for a termination signal, an unmount from outside (`mount` is no
/// longer a mount point), or the end of the `Control` stream task.
async fn wait_for_exit(
    mount: &Path,
    control: &mut tokio::task::JoinHandle<VfsResult<()>>,
    signals: &mut Signals,
) -> Exit {
    let mut poll = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            () = signals.recv() => return Exit::Signal,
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

/// What [`settle_before_unmount`] works with.
struct Settle<'a> {
    handler: &'a Arc<JjControlHandler>,
    overlay: &'a Overlay,
    attach_state: &'a DirtySignal,
    state_dir: &'a Path,
    wait: Duration,
    /// Why there is no `Control` stream, if there is none, for the warning.
    detached: &'static str,
    signals: &'a mut Signals,
}

/// The reason a settle gives when no `Control` stream is attached.
const NOT_ATTACHED: &str = "jj-daemon is not attached";

/// The reason after the `Control` stream ended for good (jj-daemon refused
/// the workspace, or the stream's task died; the error is logged above).
const CONTROL_ENDED: &str = "the Control stream ended";

/// After a shutdown signal, gives jj-daemon a bounded chance to snapshot the
/// writes no checkout has retired, so they reach a commit instead of `lost-*`.
/// The mount keeps serving meanwhile. Returns at once when there are none,
/// when no `Control` stream is attached or it detaches, or on a second
/// signal. The wait ends after `wait`, but not while jj-daemon's request is
/// unanswered or a snapshot it answered still waits for its checkout (jj-daemon
/// publishes on the checkout's answer); that extension stops at three times
/// `wait`. Returns whether nothing is left to snapshot (see [`is_settled`]);
/// otherwise it has closed checkouts (see [`give_up`]) and warned.
///
/// The writes are not all: a checkout can turn an ignored file into a change
/// without a write. Whether it did is for a snapshot to find out, as only
/// that may read rule files from jj-daemon under the store lock. So the stop
/// asks jj-daemon for one, as for a write, at the start and once after each
/// checkout that raises the question. One that finds no change ends the wait.
async fn settle_before_unmount(settle: Settle<'_>) -> bool {
    let Settle {
        handler,
        overlay,
        attach_state,
        state_dir,
        wait,
        detached,
        signals,
    } = settle;
    // The checkout that retires a snapshot's entries makes the overlay clean
    // before its `CheckoutDone` leaves, and jj-daemon publishes only on
    // receipt: settled means both.
    let settled = || is_settled(overlay, attach_state);
    // From here on, every announcement asks jj-daemon to snapshot at once:
    // its interval, or a failed snapshot's backoff of up to 30 s, would
    // outlast the wait.
    attach_state.mark_stopping();
    if settled() {
        return true;
    }
    let give_up = async |known, reason, signals: &mut Signals| {
        give_up(
            handler,
            overlay,
            attach_state,
            state_dir,
            known,
            reason,
            signals,
        )
        .await
    };
    // Nothing will ever send that answer: waiting for it is useless.
    if checkout_answer_lost(overlay, attach_state) {
        return give_up(None, ANSWER_LOST, signals).await;
    }
    // An earlier stop closed checkouts, so no snapshot can settle now.
    if overlay.checkouts_closed() {
        return give_up(None, "an earlier wait already gave up", signals).await;
    }
    // The reasons to look at the ignored files that the first notice below
    // covers. A checkout may add one from here on.
    let mut announced = overlay.classifier().examinations_asked();
    let started = tokio::time::Instant::now();
    let deadline = started + wait;
    let hard_deadline = started + wait * 3;
    // The count walks the store under its lock, which a checkout holds
    // across its `ReadTree` calls: bound it like the wait.
    let known = tokio::select! {
        counted = count_changes(handler) => counted,
        () = signals.recv() => return give_up(None, SECOND_SIGNAL, signals).await,
        () = tokio::time::sleep_until(deadline) => {
            return give_up(None, TIMED_OUT, signals).await;
        }
    };
    if settled() {
        return true;
    }
    if !attach_state.is_attached() {
        return give_up(known, detached, signals).await;
    }
    // On stderr whatever the log filter: a user who stopped jjfsd sees why
    // it has not exited yet, and how to stop it at once.
    if known.is_some_and(|left| left.count == 0) && overlay.classifier().examination_due() {
        overlay.reannounce();
        eprintln!(
            "jjfsd: waiting up to {}s for jj-daemon to check whether ignored files are still \
             ignored; signal again to unmount at once",
            wait.as_secs_f64(),
        );
    } else if known.is_some_and(|left| left.count == 0) {
        // Every write is in a snapshot already; jj-daemon is still busy with
        // it, or its checkout's answer has not left.
        eprintln!(
            "jjfsd: waiting up to {}s for jj-daemon to finish recording the last snapshot; signal \
             again to unmount at once",
            wait.as_secs_f64(),
        );
    } else {
        // jj-daemon may already have an announcement queued behind its
        // throttle; this one carries `stopping`, so it skips the throttle,
        // and it covers one lost with a broken stream.
        overlay.reannounce();
        eprintln!(
            "jjfsd: waiting up to {}s for jj-daemon to snapshot and check out {}; signal again to \
             unmount at once",
            wait.as_secs_f64(),
            changes(known.map(|left| left.count)),
        );
    }
    // jj-daemon is busy with this workspace: a request unanswered, or a
    // snapshot answered whose checkout has not arrived yet.
    let busy = || attach_state.unanswered_requests() > 0 || attach_state.checkout_due();
    let mut poll = tokio::time::interval(Duration::from_millis(50));
    let reason = loop {
        tokio::select! {
            () = signals.recv() => break SECOND_SIGNAL,
            () = tokio::time::sleep_until(deadline), if !busy() => break TIMED_OUT,
            () = tokio::time::sleep_until(hard_deadline) => {
                break if attach_state.checkout_due() {
                    "jj-daemon snapshotted them, but its checkout did not come in time"
                } else if busy() {
                    "jj-daemon's snapshot or checkout did not finish in time"
                } else {
                    TIMED_OUT
                };
            }
            _ = poll.tick() => {
                if !attach_state.is_attached() {
                    break "jj-daemon detached";
                }
                if checkout_answer_lost(overlay, attach_state) {
                    break ANSWER_LOST;
                }
                // No write announces what a checkout made a change. Once per
                // reason, when the checkout is over: a snapshot that cannot tell
                // would not do better at once.
                let asked = overlay.classifier().examinations_asked();
                if asked != announced && is_recorded(overlay, attach_state) {
                    announced = asked;
                    if overlay.classifier().examination_due() {
                        overlay.reannounce();
                    }
                }
                if settled() {
                    tracing::info!("nothing is left to snapshot; unmounting");
                    return true;
                }
            }
        }
    };
    give_up(known, reason, signals).await
}

/// Ends a wait that did not settle: closes checkouts, so none starts retiring
/// entries that nothing will publish, lets one that is retiring them finish
/// and its answer leave (see [`close_checkouts`]), and then says what is left
/// and where. Returns whether everything was settled after all.
async fn give_up(
    handler: &Arc<JjControlHandler>,
    overlay: &Overlay,
    attach_state: &DirtySignal,
    state_dir: &Path,
    known: Option<ChangesLeft>,
    reason: &str,
    signals: &mut Signals,
) -> bool {
    // A snapshot that waits for a frozen jj-daemon once per ignored file fails
    // after the read it is in, and lets go of the store, which the unmount
    // needs. Its changes stay, and are told below.
    overlay.close_fetching();
    if close_checkouts(overlay, attach_state, signals).await == Closed::Pending {
        // At error level: jjfsd's default log filter shows nothing less.
        tracing::error!(
            "unmounting ({reason}) while jj-daemon's checkout of {tree} retires the writes no \
             snapshot had seen, or before its answer left: jj-daemon keeps that operation, \
             unpublished, and merges it when the next jjfsd attaches; an older jj-daemon drops \
             it, and the writes it retired may be lost. What is left stays in {staging}, and the \
             next jjfsd start moves it to {lost}.",
            tree = checkout_tree(overlay),
            staging = state_dir.join("staging").display(),
            lost = state_dir.join("lost-<unix seconds>").display(),
        );
        overlay.note_told(overlay.current_generation());
        return false;
    }
    if is_settled(overlay, attach_state) {
        tracing::info!("nothing is left to snapshot; unmounting");
        return true;
    }
    // A second signal asks for a stop at once: no new count then. An earlier
    // count of none is worth nothing once something was written since.
    if reason == SECOND_SIGNAL {
        let known = known.filter(|left| left.count > 0 || overlay.writes_retired());
        return report_left(overlay, state_dir, known, reason);
    }
    say_what_is_left(handler, overlay, state_dir, reason).await
}

/// Counts what is left, for at most [`FINAL_COUNT_WAIT`], and says so.
/// Returns whether nothing is.
async fn say_what_is_left(
    handler: &Arc<JjControlHandler>,
    overlay: &Overlay,
    state_dir: &Path,
    reason: &str,
) -> bool {
    let left = tokio::select! {
        counted = count_changes(handler) => counted,
        () = tokio::time::sleep(FINAL_COUNT_WAIT) => None,
    };
    report_left(overlay, state_dir, left, reason)
}

/// Warns about what a stop leaves behind, if anything; returns whether nothing
/// is left. The count says nothing of ignored files that no snapshot could
/// check, so those are never "nothing".
fn report_left(
    overlay: &Overlay,
    state_dir: &Path,
    left: Option<ChangesLeft>,
    reason: &str,
) -> bool {
    let unchecked = overlay.classifier().examination_due();
    if left.is_some_and(|left| left.count == 0) && !unchecked {
        return true;
    }
    // "An unknown number of changes" covers what was written until now.
    overlay.note_told(left.map_or_else(|| overlay.current_generation(), |left| left.generation));
    warn_left_behind(left, unchecked, reason, state_dir);
    false
}

/// Nothing is left to snapshot, and what was is recorded: every mutation is
/// retired, no ignored file waits for a check whether a checkout made it a
/// change, no request is unanswered, and a checkout that retired entries had
/// its answer taken by the transport, on this stream or not at all.
///
/// Retired is not always snapshotted: a walk that found nothing to report
/// retires a file that was made and deleted again. And a file no longer
/// ignored that the kernel writes to directly stays out of sight, with its
/// bytes where a restart finds them, until its last handle closes: then it is
/// announced as a change.
///
/// It does not ask [`Overlay::is_known_clean`]: that is also `false` while
/// such a file is open, and while files that a checkout displaced wait to be
/// cleaned up, neither of which is a change to save.
fn is_settled(overlay: &Overlay, attach_state: &DirtySignal) -> bool {
    overlay.nothing_to_snapshot() && is_recorded(overlay, attach_state)
}

/// No request is unanswered, and the last checkout's answer has left.
fn is_recorded(overlay: &Overlay, attach_state: &DirtySignal) -> bool {
    attach_state.unanswered_requests() == 0 && checkout_answered(overlay, attach_state)
}

/// Whether the latest checkout's retired entries are recorded, as far as
/// jjfsd can tell: none is retiring, and one that retired had its answer
/// taken. An answer lost with its stream never counts.
fn checkout_answered(overlay: &Overlay, attach_state: &DirtySignal) -> bool {
    match overlay.checkout_phase() {
        CheckoutPhase::Retiring => false,
        CheckoutPhase::Retired => attach_state.checkout_answer_sent(),
        CheckoutPhase::Idle | CheckoutPhase::Reading => true,
    }
}

/// Whether the latest checkout retired entries and its answer will never be
/// sent: it was not taken, and nothing is unanswered, so it went with a
/// broken stream (the current stream, if any, does not owe it).
fn checkout_answer_lost(overlay: &Overlay, attach_state: &DirtySignal) -> bool {
    if overlay.checkout_phase() != CheckoutPhase::Retired {
        return false;
    }
    // In this order: the outbound side marks an answer sent before it counts
    // it taken, so one taken between the two reads reads as sent.
    let unanswered = attach_state.unanswered_requests();
    unanswered == 0 && !attach_state.checkout_answer_sent()
}

/// Why a stop gives up when [`checkout_answer_lost`].
const ANSWER_LOST: &str = "the answer of jj-daemon's last checkout was lost with its stream";

/// The tree a checkout pending at a stop switches to, for messages.
fn checkout_tree(overlay: &Overlay) -> TreeId {
    overlay
        .checkout_target()
        .unwrap_or_else(|| overlay.root_tree_id())
}

/// How [`close_checkouts`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Closed {
    /// No checkout was pending.
    Settled,
    /// A pending checkout finished and its answer was taken just now.
    Answered,
    /// A checkout is still retiring, or its answer will not reach jj-daemon.
    Pending,
}

/// Stops checkouts from retiring entries (see [`Overlay::close_checkouts`]).
/// A checkout that is retiring entries, or has retired them and whose answer
/// has not been taken, gets at most [`APPLY_WAIT`] to finish and answer: its
/// staging files are gone, so only that answer records the writes. A signal,
/// or the stream gone with the answer untaken, ends that wait at once.
async fn close_checkouts(
    overlay: &Overlay,
    attach_state: &DirtySignal,
    signals: &mut Signals,
) -> Closed {
    overlay.close_checkouts();
    if checkout_answered(overlay, attach_state) {
        return Closed::Settled;
    }
    let deadline = tokio::time::Instant::now() + APPLY_WAIT;
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    loop {
        if checkout_answered(overlay, attach_state) {
            return Closed::Answered;
        }
        if checkout_answer_lost(overlay, attach_state) {
            return Closed::Pending;
        }
        tokio::select! {
            () = signals.recv() => break,
            () = tokio::time::sleep_until(deadline) => break,
            _ = poll.tick() => {}
        }
    }
    if checkout_answered(overlay, attach_state) {
        Closed::Answered
    } else {
        Closed::Pending
    }
}

/// The last look, after the unmount: nothing waits for jj-daemon from here on,
/// so a checkout that retired entries now would delete their staging files
/// while its answer, and so the operation that records them, is dropped with
/// the stream. Returns whether everything is `settled`, as it was before, and
/// says what is not.
async fn close_for_good(
    handler: &Arc<JjControlHandler>,
    overlay: &Overlay,
    attach_state: &DirtySignal,
    state_dir: &Path,
    settled: bool,
    signals: &mut Signals,
) -> bool {
    match close_checkouts(overlay, attach_state, signals).await {
        // The transport may have taken the answer only just now (the wait
        // ends as soon as it has): see `ANSWER_GRACE`.
        Closed::Settled if overlay.checkout_phase() == CheckoutPhase::Retired => {
            tokio::time::sleep(ANSWER_GRACE).await;
        }
        Closed::Answered => tokio::time::sleep(ANSWER_GRACE).await,
        Closed::Settled => {}
        // A settle that gave up has said so already.
        Closed::Pending if !settled => {}
        Closed::Pending => {
            tracing::error!(
                "stopping while jj-daemon's checkout of {tree} retires writes, or before its \
                 answer left: jj-daemon publishes that operation only on the answer and drops it \
                 on the next attach, so those writes may be lost",
                tree = checkout_tree(overlay),
            );
            return false;
        }
    }
    // A checkout may have come between the settle's last look and the close
    // above, and have made a change of an ignored file.
    if settled && !overlay.nothing_to_snapshot() {
        return say_what_is_left(handler, overlay, state_dir, CHECKOUT_AT_THE_END).await;
    }
    // A process that still used the mount wrote after the settle gave up. The
    // session is over, so this is the last word on what is left.
    if !settled && overlay.changed_since_told() {
        say_what_is_left(handler, overlay, state_dir, WRITTEN_AT_THE_END).await;
    }
    settled
}

/// How long the stop lets an answer the transport just took reach the socket
/// before it drops the connection. A precaution: "taken" means that the
/// connection's tasks hold the answer, not that they wrote it, and dropping
/// them first would lose it. No test shows such a loss (they all pass without
/// this), and a jj-daemon that does not read is not covered: a full socket
/// can hold the answer back for longer.
const ANSWER_GRACE: Duration = Duration::from_millis(200);

/// How long a stop waits for a checkout that is retiring entries, or for its
/// answer. Retiring is local work under the store lock, with no RPC.
const APPLY_WAIT: Duration = Duration::from_secs(5);

const SECOND_SIGNAL: &str = "a second signal cut the wait short";
const TIMED_OUT: &str = "jj-daemon did not snapshot them in time";
const CHECKOUT_AT_THE_END: &str = "a checkout came when the wait was over";
const WRITTEN_AT_THE_END: &str = "some came after the first count";

/// How long the count after an unsuccessful wait may take.
const FINAL_COUNT_WAIT: Duration = Duration::from_secs(1);

/// "1 change", "3 changes", or "changes" when the count is unknown.
fn changes(count: Option<usize>) -> String {
    match count {
        Some(1) => "1 change".to_owned(),
        Some(count) => format!("{count} changes"),
        None => "changes".to_owned(),
    }
}

/// Says how many changes leave the workspace, and where their bytes go, and
/// whether ignored files are `unchecked`. One message, whatever is left.
fn warn_left_behind(left: Option<ChangesLeft>, unchecked: bool, reason: &str, state_dir: &Path) {
    const MAYBE: &str = "a checkout may have made some of them changes, and no snapshot could \
                         tell. They stay in place, and the next jjfsd start shows them there";
    if unchecked && left.is_some_and(|left| left.count == 0) {
        tracing::error!("unmounting, but ignored files could not be checked ({reason}): {MAYBE}.");
        return;
    }
    let count = match left {
        None => "an unknown number of changes".to_owned(),
        Some(left) => changes(Some(left.count)),
    };
    let mut also = match left {
        Some(left) if left.kept_in_place > 0 => format!(
            " Except {kept} of them, in files that were ignored until the last checkout: those \
             stay in place, and the next jjfsd start shows them there.",
            kept = left.kept_in_place,
        ),
        _ => String::new(),
    };
    if unchecked {
        also.push_str(&format!(
            " Also, ignored files could not be checked: {MAYBE}."
        ));
    }
    // At error level: jjfsd's default log filter shows nothing less.
    tracing::error!(
        "unmounting with {count} that jj-daemon has not snapshotted and checked out ({reason}); \
         they leave the workspace. The written bytes stay in {staging}, and the next jjfsd start \
         moves them to {lost} where they can be put back by hand: `{manifest}` there lists the \
         changes with their paths, deletions and renames included, and `{origins}` the path of \
         each staging file.{also}",
        staging = state_dir.join("staging").display(),
        lost = state_dir.join("lost-<unix seconds>").display(),
        manifest = jjfsd::manifest::MANIFEST,
        origins = jjfsd::manifest::ORIGINS,
    );
}

/// The changes a snapshot would report now, or `None` if the walk failed.
/// The walk keeps its blocking thread if the caller stops waiting.
async fn count_changes(handler: &Arc<JjControlHandler>) -> Option<ChangesLeft> {
    let handler = Arc::clone(handler);
    // The walk locks the inode store, so it leaves the runtime threads.
    match tokio::task::spawn_blocking(move || handler.changes_left()).await {
        Ok(Ok(left)) => Some(left),
        Ok(Err(error)) => {
            tracing::error!(%error, "cannot count the changes left");
            None
        }
        Err(error) => {
            tracing::error!(%error, "cannot count the changes left");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_config_follows_passthrough() {
        assert!(adapter_config(true, 1).passthrough);
        assert!(!adapter_config(false, 1).passthrough);
        assert!(!adapter_config(true, 1).readdirplus);
    }

    /// What a stop works on, with no mount and no jj-daemon.
    struct Stop {
        runtime: tokio::runtime::Runtime,
        state_dir: tempfile::TempDir,
        attach_state: DirtySignal,
        receiver: jjfsd::control::DirtyReceiver,
        overlay: Arc<Overlay>,
        handler: Arc<JjControlHandler>,
        signals: Signals,
    }

    impl Stop {
        fn new() -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let state_dir = tempfile::tempdir().unwrap();
            let cas = Arc::new(jjfsd::fake_cas::FakeCas::new());
            let root = cas.insert_tree(vec![]);
            let workspace = WorkspaceRef::new("repo", "default");
            let client: Arc<dyn CasClient> = cas;
            let (attach_state, receiver) = DirtySignal::new();
            let overlay = Arc::new(
                Overlay::new(state_dir.path(), root.clone(), attach_state.clone()).unwrap(),
            );
            let mut extensions = root_extensions(client.clone(), workspace.clone(), None);
            extensions.insert(Arc::clone(&overlay));
            let core = Arc::new(VfsCore::new(
                Box::new(root_directory(root)),
                UserContext::new(1000, 1000),
                extensions,
                Arc::new(RealClock),
                runtime.handle().clone(),
            ));
            let handler = Arc::new(JjControlHandler::new(
                core,
                Arc::clone(&overlay),
                client,
                workspace,
            ));
            let signals = {
                let _guard = runtime.enter();
                Signals::install().unwrap()
            };
            Self {
                runtime,
                state_dir,
                attach_state,
                receiver,
                overlay,
                handler,
                signals,
            }
        }

        /// An ignored file that nothing raised a question about.
        fn add_ignored_file(&self) {
            self.overlay.classifier().mark_ignored(
                core_vfs_reimpl::types::INodeNo::from(100),
                core_vfs_reimpl::types::INodeNo::ROOT,
                "build.log".into(),
                jjfsd::overlay_index::Persist {
                    kind: jjfsd::overlay_index::PersistKind::Symlink,
                    data: "elsewhere".to_owned(),
                    perm: None,
                },
            );
        }
    }

    /// A checkout that slips in after the settle's last look can leave an
    /// ignored file that no snapshot has checked: the stop is not clean.
    #[test]
    fn a_checkout_after_the_last_look_is_not_overlooked() {
        let stop = Stop::new();
        stop.add_ignored_file();
        let mut signals = stop.signals;
        let mut close = || {
            stop.runtime.block_on(close_for_good(
                &stop.handler,
                &stop.overlay,
                &stop.attach_state,
                stop.state_dir.path(),
                true,
                &mut signals,
            ))
        };
        assert!(close());
        // What a checkout does that brings other rules.
        stop.overlay.classifier().mark_rules_changed();
        assert!(!close());
    }

    /// An ignored file that a checkout made a change while a program had it
    /// open is one from its last close on. No snapshot has seen it, so the
    /// stop is not clean, although the count finds nothing.
    #[test]
    fn a_file_released_before_the_stop_is_not_overlooked() {
        let stop = Stop::new();
        let ino = core_vfs_reimpl::types::INodeNo::from(100);
        let classifier = stop.overlay.classifier();
        classifier.mark_ignored(
            ino,
            core_vfs_reimpl::types::INodeNo::ROOT,
            "x.o".into(),
            jjfsd::overlay_index::Persist {
                kind: jjfsd::overlay_index::PersistKind::File { executable: false },
                data: "bytes".to_owned(),
                perm: None,
            },
        );
        assert!(classifier.hold(ino));
        assert!(!classifier.unmark(ino), "it waits for its handle");
        // The end of the last handle.
        assert!(classifier.release_hold(ino));
        stop.overlay.record_mutation();
        let (attach_state, mut signals) = (&stop.attach_state, stop.signals);
        let settled = stop.runtime.block_on(settle_before_unmount(Settle {
            handler: &stop.handler,
            overlay: &stop.overlay,
            attach_state,
            state_dir: stop.state_dir.path(),
            wait: Duration::from_secs(60),
            detached: NOT_ATTACHED,
            signals: &mut signals,
        }));
        assert!(!settled, "nobody has snapshotted the file");
    }

    /// A checkout during the wait that raises the question about ignored files
    /// is told to jj-daemon only once its answer has left: a notice before that
    /// would ask for a snapshot in the middle of it.
    #[test]
    fn a_notice_after_a_checkout_waits_for_its_answer() {
        let stop = Stop::new();
        stop.add_ignored_file();
        let (overlay, attach_state) = (&*stop.overlay, &stop.attach_state);
        let (mut receiver, mut signals) = (stop.receiver, stop.signals);
        // The question is there from the start, and a request is running.
        overlay.classifier().mark_rules_changed();
        attach_state.attach_for_tests(1);
        let settle = settle_before_unmount(Settle {
            handler: &stop.handler,
            overlay,
            attach_state,
            state_dir: stop.state_dir.path(),
            wait: Duration::from_secs(60),
            detached: NOT_ATTACHED,
            signals: &mut signals,
        });
        let script = async {
            // The first notice: the wait has begun.
            assert!(receiver.recv().await);
            // The checkout has raised the question again, its answer is out not
            // before `attach_for_tests(0)`.
            overlay.classifier().mark_rules_changed();
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(receiver.try_recv(), None, "a notice before the answer");
            attach_state.attach_for_tests(0);
            let notice = tokio::time::timeout(Duration::from_secs(30), receiver.recv());
            assert_eq!(notice.await, Ok(true), "no notice after the answer");
        };
        stop.runtime.block_on(async {
            // Biased, so that the wait has seen every tick of the sleep first.
            tokio::select! {
                biased;
                settled = settle => panic!("the wait ended: {settled}"),
                () = script => {}
            }
        });
    }

    /// Status 3 tells the user that there are changes to put back: an unmount
    /// that failed as well must not hide it.
    #[test]
    fn changes_left_win_over_an_unmount_error() {
        let failed = || Err(VfsError::eio("cannot unmount"));
        assert_eq!(stopped(failed(), false).unwrap(), Stopped::ChangesLeft);
        assert_eq!(stopped(Ok(()), false).unwrap(), Stopped::ChangesLeft);
        assert!(stopped(failed(), true).is_err());
        assert_eq!(stopped(Ok(()), true).unwrap(), Stopped::Clean);
    }

    #[test]
    fn adapter_config_takes_the_thread_count() {
        assert_eq!(adapter_config(true, 8).n_threads, 8);
    }
}
