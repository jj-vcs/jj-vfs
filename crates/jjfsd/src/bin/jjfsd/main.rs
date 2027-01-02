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

//! Entry point of `jjfsd`: serves a jj workspace as a FUSE mount, through the
//! `core_vfs` dispatcher.
//!
//! * **The options** are in [`command`]. Nothing is mounted before jj-daemon's
//!   `Settings` have arrived and passed.
//! * **Which one runs:** `--version` says `dispatcher: core_vfs`. The jjfsd of
//!   before, on `core_vfs_reimpl`, is `jjfsd-legacy`, which only tests use.
//! * **Changes:** the mount shows what an earlier jjfsd left in the state
//!   directory, too. Files can change, and files, directories and symlinks can
//!   be made, removed, renamed and linked. A snapshot reports that, and a
//!   checkout brings another tree (see [`WorkspaceControl`]). While jj-daemon
//!   has another version of jj-lib, the mount takes no changes.
//! * **The kernel keeps what it read:** names, attributes, symlink targets and
//!   pages, so reading again costs no request. Whatever changes something that
//!   the kernel did not ask for says so (see [`kernel`] and [`mounted`]).
//!   Errors are never kept.
//! * **FUSE passthrough** unless it is turned off (see [`Args::passthrough`]):
//!   the kernel then reads and writes ignored files without jjfsd, if jjfsd has
//!   the right that this takes. A mount that only reads has no such files.
//! * **The end:** a signal, an unmount from outside, an abort of the FUSE
//!   connection, or the end of the `Control` stream. jj-daemon gets time to
//!   take the changes, programs that still use the mount are waited for without
//!   a limit, and the log says what is left (see [`WritableStop`]). What a
//!   killed program waits for is given up (see [`KilledPrograms`]).
//! * **Exit status:** 0 after a stop, 1 after an error, 2 for a bad command
//!   line, 3 if changes are left behind.
//! * **`--read-only`** serves the committed tree alone.
//!   * Local changes are never hidden: it does not start on a state directory
//!     that holds any (see [`ReadOnlyState`]). It keeps only file times there,
//!     and the lock.
//!   * A snapshot finds no changes, so `jj` commands work as long as they leave
//!     the tree of `@` alone. A checkout to another tree is refused (see
//!     [`ReadOnlyControl`]). So the mount shows one tree from its start to its
//!     end, and nothing has to be invalidated.
//!   * At the end the mount leaves the tree at once. After a signal and the end
//!     of the stream, programs that still use it are served for a limited time
//!     (see [`finish`]). Their files fail after it, and nothing can be lost.
//! * **`df`** shows 4 TiB, all free, so that programs which look for room first
//!   do not refuse to write. What the disk really has shows at a write.

mod kernel;
mod mounted;

use std::mem::ManuallyDrop;
use std::num::NonZeroUsize;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use clap::CommandFactory as _;
use clap::FromArgMatches as _;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::vfs_core::VfsCore;
use core_vfs_fuse::Detached;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::Leaving;
use core_vfs_fuse::Left;
use core_vfs_fuse::ReadOnly;
use core_vfs_fuse::ReadWrite;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::TransportError;
use core_vfs_fuse::WaitLimits;
use jjfsd::clean_times::CleanTimes;
use jjfsd::cli::Args;
use jjfsd::cli::version_report;
use jjfsd::control::ControlHandler;
use jjfsd::control::ControlOptions;
use jjfsd::control::DirtySignal;
use jjfsd::control::run_control_with;
use jjfsd::core_backends::CommittedTree;
use jjfsd::core_backends::READS_MAY_TAKE;
use jjfsd::core_backends::Workspace;
use jjfsd::core_backends::WorkspaceControl;
use jjfsd::marker_tree::MarkerConfig;
use jjfsd::overlay::Overlay;
use jjfsd::read_only_control::ReadOnlyControl;
use jjfsd::read_only_state::ReadOnlyState;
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
use jjfsd::settling::refuse_changes;
use jjfsd::settling::settle_before_unmount;
use jjfsd::settling::stop_before_the_mount;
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
use tokio::sync::oneshot;

use crate::kernel::Kernel;
use crate::mounted::MountedWorkspace;

/// The name of the binary, also the source of its mounts in the mount table.
const NAME: &str = "jjfsd";

/// How many answers of each kind may wait at a time. Each takes a thread, which
/// starts when it is needed. The library itself lets few reads fetch at once,
/// so the threads mostly bound how many programs may wait. The requests after
/// that have not begun, so they take longer than the deadlines that
/// `jjfsd::core_backends` states. Many programs that wait for one slow
/// directory can so hold up the first look into another one, but nothing else.
const WAIT_LIMITS: WaitLimits = WaitLimits {
    short: NonZeroUsize::new(256).expect("not zero"),
    listing: NonZeroUsize::new(256).expect("not zero"),
    small_content: NonZeroUsize::new(256).expect("not zero"),
    large_content: NonZeroUsize::new(128).expect("not zero"),
};

/// The name of the option that serves the committed tree alone.
const READ_ONLY: &str = "read-only";

/// The name of the hidden option with the seconds that reads may hold up a
/// checkout, for tests: see [`READS_MAY_TAKE`].
const READS_MAY_HOLD: &str = "reads-may-hold-a-checkout";

fn main() -> ExitCode {
    let (args, writable) = match parse_args() {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("{NAME}: {error}");
            return ExitCode::from(2);
        }
    };
    let _spans = match init_tracing() {
        Ok(spans) => spans,
        Err(error) => {
            eprintln!("{NAME}: {error}");
            return ExitCode::FAILURE;
        }
    };
    match run(args, writable) {
        Ok(Stopped::Clean) => ExitCode::SUCCESS,
        Ok(Stopped::ChangesLeft) => ExitCode::from(EXIT_CHANGES_LEFT),
        Err(error) => {
            eprintln!("{NAME}: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The command line. Whatever worked with the jjfsd of before still does, as
/// far as it can. The help says what the options do here.
fn command() -> clap::Command {
    // clap keeps a `&'static str`; this runs once per process.
    let version: &'static str = version_report::<VfsCore>().leak();
    let help = |arg: clap::Arg, text: &'static str| arg.help(text).long_help(text);
    Args::command()
        .name(NAME)
        .long_version(version)
        .mut_arg("state_dir", |arg| {
            help(
                arg,
                "Where the changes are kept until they are in a commit, with the ignored files \
                 and the file times. Made private (mode 0700). Default: a directory under \
                 `$XDG_STATE_HOME`.",
            )
        })
        .mut_arg("shutdown_wait", |arg| {
            help(
                arg,
                "On SIGINT, SIGTERM, SIGHUP or SIGQUIT, or an unmount from outside, with changes \
                 that no checkout has retired, how long to wait for jj-daemon to snapshot and \
                 check them out, in seconds. A snapshot or checkout that still runs, or is still \
                 to come, extends the wait, up to three times this long. A second signal ends it. \
                 If changes are left behind, or ignored files that no snapshot could check, the \
                 exit status is 3, and the next start shows new and edited files again. With \
                 --read-only: how long to go on serving programs that still use the mount after a \
                 signal, or when jj-daemon does not serve the workspace any more.",
            )
        })
        .mut_arg("no_passthrough", |arg| {
            help(
                arg,
                "Turns FUSE passthrough off, so that jjfsd serves the reads and writes of ignored \
                 files, such as build output, itself. Without this option it is on wherever the \
                 kernel allows it, and the kernel then reads and writes these files without \
                 jjfsd. The kernel wants CAP_SYS_ADMIN in the first user namespace for that, and \
                 a --state-dir that is not on a stacked file system. The log says so if it \
                 refuses. `JJFSD_PASSTHROUGH=off` (or `0`, `false`, `no`) does the same as this \
                 option; `on`, `1`, `true`, `yes` or unset leave passthrough on. This option wins \
                 over the variable.",
            )
        })
        .mut_arg("fuse_threads", |arg| {
            help(
                arg,
                "Threads that read FUSE requests, 1 to 64. The default is 8 on Linux. Elsewhere \
                 only 1 is possible. Requests that wait for jj-daemon take none of them.",
            )
        })
        .arg(help(
            clap::Arg::new(READ_ONLY)
                .long(READ_ONLY)
                .action(clap::ArgAction::SetTrue),
            "Serve the committed files alone, for reading only: every change is refused, and so \
             is a checkout to another tree. Does not start if the state directory holds changes \
             or ignored files. Makes the state directory and its lock if they are missing, and \
             changes nothing there but the file times.",
        ))
        .arg(
            clap::Arg::new(READS_MAY_HOLD)
                .long(READS_MAY_HOLD)
                .hide(true)
                .conflicts_with(READ_ONLY)
                .value_parser(clap::value_parser!(u64).range(1..=60)),
        )
}

/// How to serve local changes.
#[derive(Clone, Copy)]
struct Writable {
    reads_may_take: Duration,
    /// Whether to ask the kernel for FUSE passthrough.
    passthrough: bool,
}

/// The arguments, checked for what this binary cannot do, and how to serve
/// local changes, if at all. Exits by itself on `--help`, `--version` and
/// arguments that clap refuses.
fn parse_args() -> Result<(Args, Option<Writable>), String> {
    let matches = command().get_matches();
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    let passthrough = args.passthrough(std::env::var_os(jjfsd::cli::PASSTHROUGH_ENV))?;
    let limit = matches.get_one(READS_MAY_HOLD).copied();
    let writable = (!matches.get_flag(READ_ONLY)).then(|| Writable {
        reads_may_take: limit.map_or(READS_MAY_TAKE, Duration::from_secs),
        passthrough,
    });
    Ok((args, writable))
}

fn run(args: Args, writable: Option<Writable>) -> VfsResult<Stopped> {
    validate_workspace(&args.workspace)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| VfsError::internal("cannot start the runtime").with_source(error))?;
    let result = serve(&args, writable, runtime.handle());
    // Whatever still runs has nobody to answer to.
    runtime.shutdown_timeout(Duration::from_secs(2));
    result
}

/// The state directory, locked, as the mount uses it.
enum State {
    /// Holds no changes.
    ReadOnly(#[expect(dead_code, reason = "holds the lock")] ReadOnlyState),
    Writable(Arc<Overlay>),
}

fn serve(
    args: &Args,
    writable: Option<Writable>,
    runtime: &tokio::runtime::Handle,
) -> VfsResult<Stopped> {
    let Places {
        socket,
        mount,
        state_dir,
    } = Places::resolve(args)?;
    let Connected {
        channel,
        cas,
        root_tree_id,
    } = runtime.block_on(connect(&socket, &args.workspace))?;
    create_private_dir(&state_dir)?;
    // Before anything computes how many files it may hold open.
    jjfsd::overlay::raise_open_file_limit();
    let (dirty_signal, dirty_receiver) = DirtySignal::new();
    let state = if writable.is_some() {
        let signal = dirty_signal.clone();
        Overlay::open_of(
            &args.workspace,
            &state_dir,
            root_tree_id.clone(),
            signal,
            NextStart::ShowsThem,
        )
        .map(|overlay| State::Writable(Arc::new(overlay)))
    } else {
        // Nothing raises the signal: there are no changes to announce.
        ReadOnlyState::open(&state_dir).map(State::ReadOnly)
    };
    let state = state.map_err(|error| {
        VfsError::failed_precondition(format!("cannot use --state-dir {}", state_dir.display()))
            .with_source(error)
    })?;
    // Never dropped: the lock goes with the process. A stop that is cut short
    // returns from here while the session still answers and notes file times,
    // and the next jjfsd must not open them before that has ended.
    let state = ManuallyDrop::new(state);

    let tree = CommittedTree {
        cas,
        workspace: args.workspace.clone(),
        root: root_tree_id.clone(),
        marker: Some(MarkerConfig {
            daemon_socket: socket,
            workspace: args.workspace.clone(),
        }),
        times: match *state {
            State::ReadOnly(_) => Some(Arc::new(CleanTimes::open(&state_dir))),
            State::Writable(_) => None,
        },
        owner: mount_owner(),
    };
    // Before the mount: a checkout can come as soon as there is a stream.
    let invalidator = Invalidator::new();
    let (workspace, handler): (_, Arc<dyn ControlHandler>) = match &*state {
        State::ReadOnly(_) => (
            tree.open(runtime)?,
            Arc::new(ReadOnlyControl::new(root_tree_id)),
        ),
        State::Writable(overlay) => {
            let workspace = tree.open_with_changes(overlay.clone(), runtime)?;
            workspace.restore_links();
            let kernel = Box::new(Kernel(invalidator.clone()));
            let mut handler = WorkspaceControl::new(workspace.clone(), overlay.clone(), kernel);
            if let Some(writable) = writable {
                handler = handler.with_reads_that_take(writable.reads_may_take);
            }
            (workspace, Arc::new(handler))
        }
    };

    // Before mounting, so a failure leaves nothing to unmount.
    let mut signals = {
        let _guard = runtime.enter();
        Signals::install().map_err(|error| {
            VfsError::internal("cannot install signal handlers").with_source(error)
        })?
    };
    let settings = SettingsHandle::new();
    let mut control = runtime.spawn(run_control_with(
        channel,
        args.workspace.clone(),
        handler,
        dirty_receiver,
        ControlOptions {
            settings: settings.clone(),
            give_up_before_settings: true,
            ..ControlOptions::default()
        },
    ));
    match runtime.block_on(wait_for_first_settings(
        &settings,
        &mut control,
        &mut signals,
    )) {
        Started::Settings => {}
        Started::Signal => {
            tracing::info!("stopped before the settings arrived; nothing was mounted");
            control.abort();
            let State::Writable(overlay) = &*state else {
                return Ok(Stopped::Clean);
            };
            let counter: Arc<dyn CountsChanges> = workspace;
            let none = stop_before_the_mount(&counter, overlay, &state_dir);
            return stopped(Ok(()), runtime.block_on(none));
        }
        Started::Failed(error) => {
            control.abort();
            return Err(error);
        }
    }

    let workers = NonZeroUsize::new(args.fuse_threads.into()).expect("clap takes 1 to 64");
    let (mounted, session_over) =
        MountedWorkspace::new(workspace.clone(), Arc::new(Kernel(invalidator.clone())));
    let passthrough = writable.is_some_and(|writable| writable.passthrough);
    let (session, killed_programs) = match *state {
        State::ReadOnly(_) => {
            let operations = Arc::new(ReadOnly::unchanging(mounted, WAIT_LIMITS));
            let killed = KilledPrograms::of(&operations, ReadOnly::end_waits_of_killed_programs);
            let config = SessionConfig::unchanging(NAME, workers);
            let session = Session::mount(operations, &mount, &config, &invalidator);
            (session, killed)
        }
        State::Writable(_) => {
            if !passthrough {
                tracing::info!("FUSE passthrough is off; jjfsd serves every read and write itself");
            }
            let mounted = mounted.lending(passthrough);
            let operations = Arc::new(ReadWrite::invalidated(mounted, WAIT_LIMITS));
            let killed = KilledPrograms::of(&operations, ReadWrite::end_waits_of_killed_programs);
            let config = SessionConfig::invalidated(NAME, workers);
            let session = Session::mount(operations, &mount, &config, &invalidator);
            (session, killed)
        }
    };
    let session = match session {
        Ok(session) => session,
        Err(error) => {
            control.abort();
            return Err(mount_error(error, &mount));
        }
    };
    let _last = session.leaving(&invalidator).map(LastStep);
    tracing::info!(
        workspace = %args.workspace,
        mount = %mount.display(),
        "mounted {} by {NAME}",
        if writable.is_some() { "read-write" } else { "read-only" }
    );

    let (exit, gone) = runtime.block_on(async {
        tokio::select! {
            // It says so once nothing is mounted at our path.
            exit = wait_for_exit(&mount, &mut control, &mut signals) => {
                let gone = matches!(exit, Exit::Unmounted);
                (exit, gone)
            }
            // After an abort the mount is still there: `join` removes it.
            _ = session_over => (Exit::Unmounted, false),
        }
    });
    // To the end of the stop, whatever that waits for.
    let _ending_waits = killed_programs.end_their_waits(runtime);
    if let State::Writable(overlay) = &*state {
        let stop = WritableStop {
            workspace,
            overlay,
            attach_state: &dirty_signal,
            state_dir: &state_dir,
            wait: args.shutdown_wait,
            mount: &mount,
        };
        return runtime.block_on(stop.run(session, exit, gone, control, &mut signals));
    }
    let (ended, result) = runtime.block_on(async {
        // From here on jj-daemon has no mount to ask for anything.
        control.abort();
        let (unmount, result) = match exit {
            Exit::Signal => {
                tracing::info!("shutting down");
                (true, Ok(()))
            }
            Exit::Unmounted => {
                tracing::info!("the mount is gone");
                (false, Ok(()))
            }
            Exit::ControlEnded(error) => {
                tracing::error!(%error, "the Control stream ended; shutting down");
                (true, Err(error))
            }
        };
        let detach = if unmount {
            Detach::Now
        } else {
            Detach::Done { gone }
        };
        let limit = if unmount {
            Limit::After(args.shutdown_wait)
        } else {
            Limit::None
        };
        let ended = finish(session, detach, limit, &mount, &mut signals).await;
        (ended, result)
    });
    ended.and(result).map(|_| Stopped::Clean)
}

/// The end of a mount with local changes. As `jjfsd-legacy` does it (see
/// [`jjfsd::settling`]):
///
/// 1. While the mount and the `Control` stream live, jj-daemon gets time to
///    take the changes.
/// 2. The mount leaves the tree. Programs that still use it are waited for
///    **without a limit**: one that stored through a mapping hears of no error
///    if the session ends before the kernel has written its pages back. A
///    signal ends this wait, and with it what is not written back yet.
/// 3. What came meanwhile is waited for as before.
/// 4. The last look, and only then the end of the stream.
struct WritableStop<'a> {
    workspace: Arc<Workspace>,
    overlay: &'a Overlay,
    attach_state: &'a DirtySignal,
    state_dir: &'a Path,
    wait: Duration,
    mount: &'a Path,
}

impl WritableStop<'_> {
    async fn run(
        self,
        session: Session,
        exit: Exit,
        gone: bool,
        control: tokio::task::JoinHandle<VfsResult<()>>,
        signals: &mut Signals,
    ) -> VfsResult<Stopped> {
        let counter: Arc<dyn CountsChanges> = self.workspace.clone();
        let (ended, why, settled) = match exit {
            Exit::Signal | Exit::Unmounted => {
                let detach = if matches!(exit, Exit::Signal) {
                    tracing::info!("shutting down");
                    Detach::Now
                } else {
                    tracing::info!("the mount is gone");
                    Detach::Done { gone }
                };
                let received = signals.received();
                let settled = self.settle(&counter, NOT_ATTACHED, signals).await;
                let limit = if signals.received() == received {
                    Limit::None
                } else {
                    Limit::Signalled
                };
                let ended = finish(session, detach, limit, self.mount, signals).await;
                // Not after a signal that cut the wait short: nobody waits
                // again then. Nor after a first settle that gave up, which
                // has said so. Below is counted and told what came later.
                let again = settled
                    && matches!(ended, Ok(Ended::MountGone))
                    && !is_settled(self.overlay, self.attach_state);
                let settled = if again {
                    self.settle(&counter, NOT_ATTACHED, signals).await
                } else {
                    settled
                };
                (ended, Ok(()), settled)
            }
            Exit::ControlEnded(error) => {
                tracing::error!(%error, "the Control stream ended; shutting down");
                let ended = finish(session, Detach::Now, Limit::None, self.mount, signals).await;
                // Nothing takes changes from here on, so this counts them. One
                // can have come after the stream's last look.
                let settled = self.settle(&counter, CONTROL_ENDED, signals).await;
                (ended, Err(error), settled)
            }
        };
        let settled = if matches!(ended, Ok(Ended::MountGone)) {
            settled
        } else {
            // Programs can still write, and nobody looks after the count below.
            let workspace = Arc::clone(&self.workspace);
            refuse_changes(move || workspace.refuse_changes_for_good()).await && settled
        };
        let settled = close_for_good(
            &counter,
            self.overlay,
            self.attach_state,
            self.state_dir,
            settled,
            signals,
        )
        .await;
        control.abort();
        // What the end of the overlay would do, which never comes: see `serve`.
        if let Ok(Ended::MountGone) = ended {
            self.workspace.mount_gone();
        } else {
            self.workspace.log_removed();
        }
        self.overlay.repair_index_at_shutdown();
        self.overlay.clean_times().sync();
        stopped(ended.and(why), settled)
    }

    async fn settle(
        &self,
        counter: &Arc<dyn CountsChanges>,
        detached: &'static str,
        signals: &mut Signals,
    ) -> bool {
        settle_before_unmount(Settle {
            handler: counter,
            overlay: self.overlay,
            attach_state: self.attach_state,
            state_dir: self.state_dir,
            wait: self.wait,
            detached,
            signals,
        })
        .await
    }
}

/// Runs when [`serve`] returns, however it does: programs may still use the
/// mount then, and the process has to be able to end (see [`Leaving::end`]).
/// Every change that was answered is recorded by then, and counted.
struct LastStep(Leaving);

/// How long the kernel may take to forget a name, and as long again after an
/// abort. Whoever sent a second signal wants the stop to end, so this is short.
/// Requests that need no jj-daemon are answered in far less. One that waits for
/// a frozen jj-daemon would take 10 s, and its program loses the mount anyway.
const FORGETTING: Duration = Duration::from_secs(1);

impl Drop for LastStep {
    fn drop(&mut self) {
        match self.0.end(FORGETTING) {
            Left::Free => {}
            Left::Aborted => tracing::warn!(
                "a program waits for an answer, and the kernel waits for that program to forget a \
                 name: aborted the connection of the mount, so that this process can end"
            ),
            Left::Stuck { by_hand, error } => tracing::error!(
                %error,
                "a program waits for an answer, and the kernel waits for that program to forget a \
                 name. This process may hang at its end and keep the state directory locked. To \
                 end it: echo 1 > {}",
                by_hand.display()
            ),
        }
    }
}

/// The programs that were killed while they wait for an answer of the mount.
/// The kernel lets them go only with the answer, and the session ends only
/// after them, so a stop would wait for a slow download that nobody wants.
struct KilledPrograms(Arc<dyn Fn() + Send + Sync>);

impl KilledPrograms {
    /// `end_waits` ends the waits of the killed programs in `operations`.
    fn of<T: Send + Sync + 'static>(operations: &Arc<T>, end_waits: fn(&T)) -> Self {
        // Weak: the session is over when the operations are dropped.
        let operations = Arc::downgrade(operations);
        Self(Arc::new(move || {
            if let Some(operations) = operations.upgrade() {
                end_waits(&operations);
            }
        }))
    }

    /// Ends their waits at once and then every second, until the result is
    /// dropped. Programs that live are served as before.
    fn end_their_waits(self, runtime: &tokio::runtime::Handle) -> EndingWaits {
        const EVERY: Duration = Duration::from_secs(1);
        let task = runtime.spawn(async move {
            loop {
                // It reads files of `/proc`. The next round waits for it.
                let end_waits = Arc::clone(&self.0);
                if let Err(error) = tokio::task::spawn_blocking(move || end_waits()).await {
                    tracing::warn!(%error, "cannot end the waits of killed programs");
                }
                tokio::time::sleep(EVERY).await;
            }
        });
        EndingWaits(task.abort_handle())
    }
}

/// See [`KilledPrograms::end_their_waits`].
struct EndingWaits(tokio::task::AbortHandle);

impl Drop for EndingWaits {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Whether [`finish`] has to take the mount out of the tree.
#[derive(Clone, Copy)]
enum Detach {
    Now,
    /// Somebody else did, or will when the session ends. `gone` says that it
    /// has happened. From then on the path may be someone else's mount, so only
    /// the session is asked about ours.
    Done {
        gone: bool,
    },
}

/// How a session came to its end without an error.
enum Ended {
    /// The kernel has let go of the mount and asks for nothing any more.
    MountGone,
    /// Programs still use the mount.
    CutShort,
}

/// How long to wait for the mount to leave the tree, which is quick, when the
/// programs that use it are no longer waited for. Longer than the 11 s after
/// which `core_vfs_fuse` has killed a `fusermount3` that stalls. If this
/// process ended before, that one could still unmount later, whatever is there
/// by then.
const DETACH_WAIT: Duration = Duration::from_secs(15);

/// How long an unmount from outside may take to end the session before the log
/// says that programs still use the mount.
const LETTING_GO: Duration = Duration::from_secs(1);

/// How long [`finish`] serves the programs that still use the mount.
#[derive(Clone, Copy)]
enum Limit {
    /// Until they let go.
    None,
    After(Duration),
    /// A signal has ended an earlier wait of this stop already, and none is
    /// started after it.
    Signalled,
}

/// Ends the session: unmounts and serves the programs that still use the mount
/// for at most `limit`, so that a service manager that sends one SIGTERM never
/// waits without end. With [`Limit::None`] it waits until they let go: after an
/// unmount from outside, as nobody asked this process to end then, and for a
/// mount with local changes (see [`WritableStop`]). It holds the state
/// directory meanwhile, and says so in the log. A signal ends either wait.
async fn finish(
    mut session: Session,
    detach: Detach,
    limit: Limit,
    mount: &Path,
    signals: &mut Signals,
) -> VfsResult<Ended> {
    let (done, mut finished) = oneshot::channel();
    let (unmounted, detached) = oneshot::channel();
    // A thread of its own, not one of the runtime: it can block for hours, and
    // the runtime must not wait for it at the end.
    std::thread::Builder::new()
        .name("unmount".to_owned())
        .spawn(move || {
            let detached = match detach {
                Detach::Now => session.detach(),
                Detach::Done { gone: true } => Ok(Detached::Gone),
                Detach::Done { gone: false } => Ok(Detached::Dead),
            };
            // A dead one is still to be removed, by `join`.
            if let Ok(detached @ (Detached::Gone | Detached::Unknown)) = detached {
                let _ = unmounted.send(detached);
            }
            // Nobody listens once the wait was cut short.
            let _ = done.send(detached.and_then(|_| session.join()));
        })
        .map_err(|error| VfsError::internal("cannot start a thread").with_source(error))?;
    let left = || {
        VfsError::internal(format!(
            "the mount is left at {0}; remove it with: fusermount3 -uz {0}",
            mount.display()
        ))
    };
    let ended = |result| match result {
        // The helper refused, or did not do what it said. This process goes
        // all the same, and with it every answer.
        Ok(Err(TransportError::Unmount(error))) => Err(left().with_source(error)),
        Ok(Err(error)) => Err(transport_error(error)),
        Ok(Ok(())) => Ok(Ended::MountGone),
        Err(_) => Err(VfsError::internal("the unmount thread died")),
    };
    let out_of_time = async {
        match limit {
            Limit::None => {}
            Limit::After(limit) => {
                tokio::time::sleep(limit).await;
                return "--shutdown-wait is over";
            }
            // The end of a session that nobody uses takes a moment, too.
            Limit::Signalled => {
                tokio::time::sleep(LETTING_GO).await;
                return "signalled";
            }
        }
        tokio::time::sleep(LETTING_GO).await;
        tracing::warn!(
            "programs still use the unmounted files, so this process stays and holds the lock of \
             the state directory until they let go or it gets a signal"
        );
        std::future::pending().await
    };
    let why = tokio::select! {
        biased;
        result = &mut finished => return ended(result),
        () = signals.recv() => "signalled",
        why = out_of_time => why,
    };
    // The unmount itself may not have happened yet, if the wait was very short.
    tokio::select! {
        biased;
        result = &mut finished => return ended(result),
        Ok(detached) = detached => if detached == Detached::Unknown {
            tracing::warn!("cannot tell whether the mount has left the tree");
        },
        () = tokio::time::sleep(DETACH_WAIT) => return Err(left()),
    }
    tracing::warn!("{why}; programs that still use the mount lose their files");
    Ok(Ended::CutShort)
}

fn transport_error(error: TransportError) -> VfsError {
    VfsError::internal("the FUSE mount failed").with_source(error)
}

/// After a timeout a mount may still come at `mount`, and stays there.
fn mount_error(error: TransportError, mount: &Path) -> VfsError {
    match &error {
        TransportError::Mount(source) if source.kind() == std::io::ErrorKind::TimedOut => {
            VfsError::deadline_exceeded(format!(
                "the FUSE mount at {0:?} did not finish in time; if a FUSE mount is still listed \
                 there, remove it with: fusermount3 -uz {0:?}",
                mount.display()
            ))
            .with_source(error)
        }
        _ => transport_error(error),
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use core_vfs::core_vfs::error::VfsErrorKind;

    use super::*;

    #[test]
    fn a_mount_that_timed_out_exceeded_its_deadline_and_names_its_path() {
        let error = |source| mount_error(TransportError::Mount(source), Path::new("/m"));
        let timed_out = error(io::ErrorKind::TimedOut.into());
        assert_eq!(timed_out.kind(), VfsErrorKind::DeadlineExceeded);
        assert!(
            timed_out
                .message()
                .is_some_and(|message| message.contains("fusermount3 -uz \"/m\"")),
            "{timed_out}"
        );
        assert_eq!(
            error(io::Error::other("refused")).kind(),
            VfsErrorKind::Internal
        );
    }
}
