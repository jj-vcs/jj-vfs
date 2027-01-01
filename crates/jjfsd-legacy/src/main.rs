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

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::fuser_adapter::AdapterConfig;
use core_vfs_reimpl::fuser_adapter::FuserAdapter;
use core_vfs_reimpl::vfs_core::VfsCore;
use jjfsd::backends::jj_directory::root_directory;
use jjfsd::backends::jj_directory::root_extensions;
use jjfsd::checkout::JjControlHandler;
use jjfsd::cli::Args;
use jjfsd::control::ControlOptions;
use jjfsd::control::DirtySignal;
use jjfsd::control::run_control_with;
use jjfsd::marker::MarkerConfig;
use jjfsd::overlay::Overlay;
use jjfsd::read_only::GatedFilesystem;
use jjfsd::settings::SettingsHandle;
use jjfsd::settling::CONTROL_ENDED;
use jjfsd::settling::CountsChanges;
use jjfsd::settling::EXIT_CHANGES_LEFT;
use jjfsd::settling::NOT_ATTACHED;
use jjfsd::settling::NextStart;
use jjfsd::settling::Settle;
use jjfsd::settling::Stopped;
use jjfsd::settling::close_for_good;
use jjfsd::settling::is_settled;
use jjfsd::settling::settle_before_unmount;
use jjfsd::settling::stopped;
use jjfsd::startup::Connected;
use jjfsd::startup::Exit;
use jjfsd::startup::Places;
use jjfsd::startup::Signals;
use jjfsd::startup::Started;
use jjfsd::startup::connect;
use jjfsd::startup::create_private_dir;
use jjfsd::startup::init_tracing;
use jjfsd::startup::mount_owner;
use jjfsd::startup::validate_workspace;
use jjfsd::startup::wait_for_exit;
use jjfsd::startup::wait_for_first_settings;

fn main() -> ExitCode {
    let args = Args::parse_for::<VfsCore>();
    let passthrough = match args.passthrough(std::env::var_os(jjfsd::cli::PASSTHROUGH_ENV)) {
        Ok(passthrough) => passthrough,
        Err(error) => {
            eprintln!("jjfsd: {error}");
            return ExitCode::from(2);
        }
    };
    let _spans = match init_tracing() {
        Ok(spans) => spans,
        Err(error) => {
            eprintln!("jjfsd: {error}");
            return ExitCode::FAILURE;
        }
    };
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

fn run(args: Args, passthrough: bool) -> VfsResult<Stopped> {
    validate_workspace(&args.workspace)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| VfsError::internal("cannot start the runtime").with_source(error))?;
    let handle = runtime.handle().clone();

    let Places {
        socket,
        mount,
        state_dir,
    } = Places::resolve(&args)?;
    let Connected {
        channel,
        cas,
        root_tree_id,
    } = handle.block_on(connect(&socket, &args.workspace))?;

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
    let overlay = Overlay::open_of(
        &args.workspace,
        &state_dir,
        root_tree_id.clone(),
        dirty_signal,
        NextStart::MovesThem,
    )
    .map_err(|error| {
        VfsError::failed_precondition(format!(
            "cannot use --state-dir {}: {error}",
            state_dir.display()
        ))
    })?;
    let overlay = Arc::new(overlay);
    let mut extensions = root_extensions(Arc::clone(&cas), args.workspace.clone(), Some(marker));
    extensions.insert(Arc::clone(&overlay));
    let core = Arc::new(VfsCore::new(
        Box::new(root_directory(root_tree_id)),
        mount_owner(),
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

    let counter: Arc<dyn CountsChanges> = handler;
    let exit = handle.block_on(wait_for_exit(&mount, &mut control, &mut signals));
    signals.begin_stop();
    let settle_because = |signals: &mut Signals, detached: &'static str| {
        handle.block_on(settle_before_unmount(Settle {
            handler: &counter,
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
    //   APPLY_WAIT and 6 s for its report (`count_within` in settling.rs) if it
    //   gives up;
    // * a second one only if the first settled everything;
    // * the unmount: a snapshot that waits for jj-daemon holds the store lock.
    //   After a settle that gave up that is one CALL_TIMEOUT, for a read that
    //   began before: later ones are refused (`Overlay::close_fetching`). After
    //   one that settled everything, a snapshot can still begin while a process
    //   uses the mount. It is refused reads once it has run for a CALL_TIMEOUT
    //   (`Overlay::limit_snapshot_reads`), so the last one ends after two at
    //   most. Neither is one per ignored file;
    // * the end: APPLY_WAIT, 6 s for its report, ANSWER_GRACE and 2 s for the
    //   runtime.
    // So 3 W + 34.2 s with one settle, and 6 W + 55.2 s with two, also with a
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
        // Not after a signal that cut the stop short: nobody waits again then.
        if settled && !signals.cut_short() && !settled_now() {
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
        &counter,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_config_follows_passthrough() {
        assert!(adapter_config(true, 1).passthrough);
        assert!(!adapter_config(false, 1).passthrough);
        assert!(!adapter_config(true, 1).readdirplus);
    }

    #[test]
    fn adapter_config_takes_the_thread_count() {
        assert_eq!(adapter_config(true, 8).n_threads, 8);
    }
}
