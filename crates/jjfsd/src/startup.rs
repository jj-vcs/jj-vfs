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

//! What every jjfsd binary does around its mount: tracing, the checks of the
//! command line, the connection to jj-daemon, the state directory, the wait for
//! the first `Settings`, signals, and the wait for the end.
//!
//! * **No dispatcher here.** Each binary mounts with one of its own and decides
//!   itself what a stop has to settle first.
//! * **Order:** [`validate_workspace`], [`Places::resolve`], [`connect`], then
//!   [`create_private_dir`]: a jj-daemon that refuses us leaves no directory
//!   behind. Then [`Signals::install`], the `Control` stream,
//!   [`wait_for_first_settings`], and only then the mount.
//! * **Nothing is mounted before the settings:** the mount would serve a tree
//!   that jj-daemon, and the ignore rules, may not yet agree with.
//! * **Waits:** the first settings are bounded by the deadlines of the
//!   `Control` stream (see [`crate::control::ControlOptions`]), and a signal
//!   ends that wait. An unmount from outside is noticed within 500 ms.

use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::user_context::UserContext;
use tokio::signal::unix::Signal;
use tokio::signal::unix::SignalKind;

use crate::cas::CasClient;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::cas_grpc::GrpcCasClient;
use crate::cli::Args;
use crate::overlay::create_state_dir;
use crate::settings::SettingsHandle;
use crate::telemetry::TracerGuard;

/// The protocol major version this jjfsd speaks.
const PROTOCOL_MAJOR: u32 = 1;

/// Sends log lines to stderr, as `RUST_LOG` says, and spans to an OTLP
/// collector only if `OTEL_EXPORTER_OTLP_ENDPOINT` is set (see
/// [`crate::telemetry`]). The guard sends the last spans when it is dropped: do
/// that at the end of `main`, once the runtime has shut down.
///
/// Fails if the process has a subscriber already: there can be only one.
#[must_use = "dropping it ends the export of spans"]
pub fn init_tracing() -> VfsResult<Option<TracerGuard>> {
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    let (otlp, spans) = crate::telemetry::otlp_layer().unzip();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(tracing_subscriber::EnvFilter::from_default_env()),
        )
        .with(otlp)
        .try_init()
        .map_err(|error| VfsError::internal(format!("cannot set up tracing: {error}")))?;
    Ok(spans)
}

/// The paths a jjfsd works with, checked.
pub struct Places {
    /// jj-daemon's socket, absolute.
    pub socket: PathBuf,
    /// The empty directory to mount on. Resolved, so it matches the path in
    /// `/proc/self/mountinfo`.
    pub mount: PathBuf,
    /// Need not exist yet.
    pub state_dir: PathBuf,
}

impl Places {
    pub fn resolve(args: &Args) -> VfsResult<Self> {
        let socket = std::path::absolute(&args.daemon_socket).map_err(|error| {
            VfsError::invalid_argument("bad --daemon-socket").with_source(error)
        })?;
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
        Ok(Self {
            socket,
            mount,
            state_dir,
        })
    }
}

/// jj-daemon, connected, and the tree it serves for the workspace.
pub struct Connected {
    pub channel: tonic::transport::Channel,
    pub cas: Arc<dyn CasClient>,
    pub root_tree_id: TreeId,
}

/// Connects to jj-daemon and asks for the root tree of `workspace`. Fails if it
/// speaks another major version or does not serve the workspace.
pub async fn connect(socket: &Path, workspace: &WorkspaceRef) -> VfsResult<Connected> {
    let grpc = GrpcCasClient::connect(socket).await?;
    let channel = grpc.channel();
    let cas: Arc<dyn CasClient> = Arc::new(grpc);
    let hello = cas.hello().await?;
    if hello.major != PROTOCOL_MAJOR {
        return Err(VfsError::failed_precondition(format!(
            "jj-daemon speaks protocol major version {}, jjfsd speaks {PROTOCOL_MAJOR}",
            hello.major
        )));
    }
    let root_tree_id = cas
        .workspace_info(workspace)
        .await?
        .map(|info| info.root_tree_id)
        .ok_or_else(|| {
            VfsError::not_found_with_message(format!(
                "jj-daemon does not serve workspace {workspace}"
            ))
        })?;
    Ok(Connected {
        channel,
        cas,
        root_tree_id,
    })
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

/// Whether `mountpoint` is listed in `/proc/self/mountinfo`. That goes by path,
/// so a mount of someone else there counts, too. Without that file, so anywhere
/// but on Linux, the answer is always yes, and nobody notices an unmount from
/// outside.
pub fn is_mounted(mountpoint: &Path) -> bool {
    // As bytes: any mount of the machine may have a path that is not UTF-8.
    mounted_in(Path::new("/proc/self/mountinfo"), mountpoint)
}

/// [`is_mounted`] with the table at `table`. One that cannot be read counts as
/// mounted.
fn mounted_in(table: &Path, mountpoint: &Path) -> bool {
    std::fs::read(table).map_or(true, |mounts| lists_mount(&mounts, mountpoint))
}

fn lists_mount(mountinfo: &[u8], mountpoint: &Path) -> bool {
    // mountinfo escapes space, tab, newline and backslash as octal.
    let mut wanted = Vec::new();
    for byte in mountpoint.as_os_str().as_bytes() {
        match byte {
            b'\\' => wanted.extend_from_slice(b"\\134"),
            b' ' => wanted.extend_from_slice(b"\\040"),
            b'\t' => wanted.extend_from_slice(b"\\011"),
            b'\n' => wanted.extend_from_slice(b"\\012"),
            _ => wanted.push(*byte),
        }
    }
    mountinfo
        .split(|byte| *byte == b'\n')
        .any(|line| line.split(|byte| *byte == b' ').nth(4) == Some(wanted.as_slice()))
}

/// A repository id or workspace name becomes a path component of the state
/// directory, so it must not climb out of it.
pub fn validate_workspace(workspace: &WorkspaceRef) -> VfsResult<()> {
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
pub fn create_private_dir(dir: &Path) -> VfsResult<()> {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    let failed = |what: &str, error: std::io::Error| {
        VfsError::internal(format!("{what} {}", dir.display())).with_source(error)
    };
    create_state_dir(dir).map_err(|error| failed("cannot create", error))?;
    let metadata = std::fs::metadata(dir).map_err(|error| failed("cannot stat", error))?;
    if metadata.uid() != rustix::process::getuid().as_raw() {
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

/// Who owns every file of the mount: the user who runs this jjfsd.
pub fn mount_owner() -> UserContext {
    UserContext::new(
        rustix::process::getuid().as_raw(),
        rustix::process::getgid().as_raw(),
    )
}

/// The termination signals jjfsd handles: SIGINT, SIGTERM, SIGHUP, SIGQUIT.
pub struct Signals {
    interrupt: Signal,
    terminate: Signal,
    hangup: Signal,
    quit: Signal,
    received: usize,
    /// [`Self::received`] when the stop began; `usize::MAX` before.
    at_stop: usize,
    /// A signal of this process alone, for tests that run beside others.
    #[cfg(test)]
    for_tests: std::sync::Arc<tokio::sync::Notify>,
}

impl Signals {
    /// Installs the handlers; call within the runtime.
    pub fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::signal;
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
            quit: signal(SignalKind::quit())?,
            received: 0,
            at_stop: usize::MAX,
            #[cfg(test)]
            for_tests: Default::default(),
        })
    }

    /// How many [`Self::recv`] has told of.
    pub fn received(&self) -> usize {
        self.received
    }

    /// Marks the start of the stop. The signal that started it, if any, has
    /// been told of already, so it does not count as cutting the stop short.
    pub fn begin_stop(&mut self) {
        self.at_stop = self.received;
    }

    /// Whether a signal has come since [`Self::begin_stop`]: it cut a wait of
    /// the stop short, and whoever sent it wants the stop to end.
    pub fn cut_short(&self) -> bool {
        self.received > self.at_stop
    }

    /// Whether a further signal has come since the one that [cut the stop
    /// short](Self::cut_short): the stop starts no wait any more.
    pub fn insisted(&self) -> bool {
        self.received > self.at_stop.saturating_add(1)
    }

    /// As if [`Self::recv`] had told of one.
    #[cfg(test)]
    pub(crate) fn tell_of_one_for_tests(&mut self) {
        self.received += 1;
    }

    /// Wakes [`Self::recv`] as a signal would; the next one if none waits.
    #[cfg(test)]
    pub(crate) fn sender_for_tests(&self) -> std::sync::Arc<tokio::sync::Notify> {
        self.for_tests.clone()
    }

    /// Waits for the next of them.
    pub async fn recv(&mut self) {
        let any = async {
            tokio::select! {
                _ = self.interrupt.recv() => {}
                _ = self.terminate.recv() => {}
                _ = self.hangup.recv() => {}
                _ = self.quit.recv() => {}
            }
        };
        #[cfg(test)]
        let any = async {
            tokio::select! {
                () = any => {}
                () = self.for_tests.notified() => {}
            }
        };
        any.await;
        self.received += 1;
    }
}

/// How the wait for the first `Settings` ended.
pub enum Started {
    Settings,
    Signal,
    Failed(VfsError),
}

/// Waits until the `Control` stream has stored its first `Settings`, a
/// termination signal, or the end of the `Control` task, which at startup is
/// the error of a failed attach.
pub async fn wait_for_first_settings(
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

/// Why the daemon stops serving.
pub enum Exit {
    /// SIGINT, SIGTERM, SIGHUP or SIGQUIT.
    Signal,
    /// Someone unmounted from outside.
    Unmounted,
    /// `run_control` ended (jj-daemon refused the workspace) or died.
    ControlEnded(VfsError),
}

/// Waits for a termination signal, an unmount from outside (`mount` is no
/// longer a mount point), or the end of the `Control` stream task.
pub async fn wait_for_exit(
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

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    /// A mount of somebody else says nothing about ours, whatever its path.
    #[test]
    fn a_mount_is_found_next_to_one_whose_path_is_not_utf8() {
        let mounts = b"40 1 0:30 / /mnt/\xff rw - tmpfs x rw\n\
                       41 1 0:31 / /mnt/a\\040b\\134\\011\\012c rw - fuse x rw\n";
        let listed = |path: &[u8]| lists_mount(mounts, Path::new(OsStr::from_bytes(path)));
        assert!(listed(b"/mnt/a b\\\t\nc"));
        assert!(listed(b"/mnt/\xff"));
        assert!(!listed(b"/mnt/\xfe"));
        assert!(!listed("/mnt/\u{fffd}".as_bytes()));
        assert!(!listed(b"/mnt"));
    }

    /// The table is read as bytes: a mount elsewhere whose path is not UTF-8
    /// does not make every path look mounted.
    #[test]
    fn a_table_with_a_path_that_is_not_utf8_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let table = dir.path().join("mountinfo");
        std::fs::write(&table, b"40 1 0:30 / /mnt/\xff rw - tmpfs x rw\n").unwrap();
        assert!(mounted_in(
            &table,
            Path::new(OsStr::from_bytes(b"/mnt/\xff"))
        ));
        assert!(!mounted_in(&table, Path::new("/mnt/ours")));
        assert!(mounted_in(
            &dir.path().join("missing"),
            Path::new("/mnt/ours")
        ));
    }
}
