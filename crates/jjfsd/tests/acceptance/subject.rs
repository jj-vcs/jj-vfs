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

//! The system under test: the `jjfsd` binary serving one workspace from the
//! fake jj-daemon, mounted in a temporary directory.
//!
//! This is the only place that knows how to start, drive and stop jjfsd.
//! A scenario gets the mount's path for file and directory operations, and
//! calls the workspace operations here, which go over the real control
//! protocol, as jj-daemon's would. Nothing here names an implementation's
//! types; the implementation is chosen only by the [`Binary`] that runs.
//!
//! Lifecycle: the spawned jjfsd is owned by a [`ChildGuard`] from the spawn on,
//! so a failed attach or start cannot leak a process or a mount. A scenario
//! that ends without stopping jjfsd gets a stop in `Drop` that is checked like
//! any other (exit within the timeout, mount gone, and status 0, or 3 if it
//! said that it leaves changes: [`Subject::leaves_unretired_changes`]); only
//! while a panic unwinds is the cleanup best-effort (SIGKILL, lazy unmount).

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::CommandExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use jjfsd_proto::v1alpha::CheckoutRequest;
use jjfsd_proto::v1alpha::ControlAttach;
use jjfsd_proto::v1alpha::ControlErrorCode;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::SnapshotRequest;
use jjfsd_proto::v1alpha::SnapshotResult;
use jjfsd_proto::v1alpha::TreeEntry;
use jjfsd_proto::v1alpha::WorkspaceInfo;
use jjfsd_proto::v1alpha::WorkspaceRef;
use jjfsd_proto::v1alpha::changed_entry;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;
use jjfsd_proto::v1alpha::tree_entry;

use crate::binary::Binary;
use crate::changes;
use crate::fixture::Entry;
use crate::fixture::Tree;
use crate::fixture::file_id;
use crate::grpc_common::Daemon;
use crate::grpc_common::Fake;
use crate::grpc_common::Session;
use crate::grpc_common::SettingsReply;
use crate::guard::ChildGuard;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::harness::red;
use crate::observe;

const REPOSITORY: &str = "repo";
const WORKSPACE: &str = "ws";

/// How long jjfsd may take to mount. Generous: the acceptance scenarios run
/// in parallel, and a loaded machine slows a start down.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the fake jj-daemon waits for jjfsd to answer a request (whatever
/// else it sends meanwhile) or open a stream, for the acceptance scenarios
/// only (other test binaries keep the fake's own shorter default).
const ANSWER_WAIT: Duration = Duration::from_secs(60);

/// jjfsd's `--fuse-threads` unless a scenario says otherwise. Given on every
/// start: a binary with another default would be tested with other races.
pub const FUSE_THREADS: u16 = 8;

/// Picks what every jjfsd is told about FUSE passthrough: `on` (the default)
/// or `off`. jjfsd's own `JJFSD_PASSTHROUGH` in the environment of the tests
/// changes nothing.
pub const PASSTHROUGH_VAR: &str = "JJFSD_ACCEPTANCE_PASSTHROUGH";

/// What every jjfsd of this run is told about FUSE passthrough. Whether the
/// kernel then does it is another matter: see [`crate::passthrough`].
pub fn passthrough_setting() -> &'static str {
    match std::env::var(PASSTHROUGH_VAR).as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("on") => "on",
        Ok("off") => "off",
        other => panic!("{PASSTHROUGH_VAR} has to be on or off, not {other:?}"),
    }
}

/// How long jjfsd may take to exit after SIGTERM before it counts as hung.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the mount may outlive jjfsd's exit before it counts as left behind.
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(60);

/// One path's change in a snapshot: a file with the bytes the fake
/// jj-daemon received for it, or a subtree by its opaque id.
#[derive(Clone, PartialEq, Eq)]
pub enum Change {
    File {
        bytes: Vec<u8>,
        executable: bool,
    },
    Symlink {
        target: String,
    },
    /// A clean subtree moved here (a directory rename), by the id of its
    /// tree in jj-daemon's store.
    Tree {
        id: Vec<u8>,
    },
    Deleted,
}

impl std::fmt::Debug for Change {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { bytes, executable } => f
                .debug_struct("File")
                .field("bytes", &bytes.escape_ascii().to_string())
                .field("executable", executable)
                .finish(),
            Self::Symlink { target } => f.debug_struct("Symlink").field("target", target).finish(),
            Self::Tree { id } => f
                .debug_struct("Tree")
                .field("id", &id.escape_ascii().to_string())
                .finish(),
            Self::Deleted => f.write_str("Deleted"),
        }
    }
}

impl Change {
    /// A non-executable file with `bytes`.
    pub fn file(bytes: impl Into<Vec<u8>>) -> Self {
        Self::File {
            bytes: bytes.into(),
            executable: false,
        }
    }

    pub fn executable(bytes: impl Into<Vec<u8>>) -> Self {
        Self::File {
            bytes: bytes.into(),
            executable: true,
        }
    }

    pub fn symlink(target: &str) -> Self {
        Self::Symlink {
            target: target.to_owned(),
        }
    }

    /// The subtree with tree id `id` (see [`Subject::root_id`]).
    pub fn tree(id: impl Into<Vec<u8>>) -> Self {
        Self::Tree { id: id.into() }
    }
}

/// `ControlErrorCode::Dirty`, as `Refused::code` carries it.
pub const DIRTY: i32 = ControlErrorCode::Dirty as i32;

/// `ControlErrorCode::Internal`, as `Refused::code` carries it.
pub const INTERNAL: i32 = ControlErrorCode::Internal as i32;

/// How jjfsd ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// It exited by itself with this status: 0 for a clean stop, 3 when it
    /// left writes no snapshot had seen.
    Code(i32),
    /// It exited with status 3, and all that it said is that ignored files
    /// could not be checked: a checkout or a restart may have made some of
    /// them changes, and no snapshot has looked since. Not `Code(3)`, so that
    /// neither can pass for the other.
    Unchecked,
    /// A signal ended it.
    Signal(i32),
}

impl Exit {
    /// The end with `status` of a jjfsd that logged `said` since it was asked
    /// to stop.
    fn of(status: std::process::ExitStatus, said: &str) -> Self {
        const UNCHECKED: &str = "unmounting, but ignored files could not be checked";
        let lines: Vec<String> = said.lines().map(without_colours).collect();
        // Every error counts, except fuser's "Failed to send FUSE reply" with
        // ENOENT: the reply to a request the kernel stopped waiting for during
        // the unmount, which says nothing of what the stop leaves.
        let errors: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("ERROR") && !is_late_fuse_reply(line))
            .collect();
        let only_unchecked = !errors.is_empty()
            && errors.iter().all(|line| {
                line.contains(UNCHECKED) && target_of(line).is_some_and(is_jjfsd_target)
            });
        match (status.code(), status.signal()) {
            // Any other error means that more is wrong, or left.
            (Some(3), _) if only_unchecked => Self::Unchecked,
            (Some(code), _) => Self::Code(code),
            (None, Some(signal)) => Self::Signal(signal),
            (None, None) => panic!("an exit status with neither a code nor a signal: {status}"),
        }
    }
}

/// `line` without the complete SGR escapes (ESC `[` digits and `;`, then
/// `m`) that jjfsd's log puts around its fields. Anything else stays.
fn without_colours(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find('\u{1b}') {
        plain.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let params = after.strip_prefix('[').map(|body| {
            body.len()
                - body
                    .trim_start_matches(|c: char| c.is_ascii_digit() || c == ';')
                    .len()
        });
        match params {
            Some(len) if after[1 + len..].starts_with('m') => rest = &after[2 + len..],
            _ => {
                plain.push('\u{1b}');
                rest = after;
            }
        }
    }
    plain.push_str(rest);
    plain
}

/// The target of the log line `line`, `<time> ERROR <target>: <message>`, if
/// the text after `ERROR ` starts with a plain module path. With a span
/// before the target, this is the span's name.
fn target_of(line: &str) -> Option<&str> {
    let (_, after) = line.split_once("ERROR ")?;
    let (target, _) = after.split_once(": ")?;
    let plain = !target.is_empty()
        && target
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':');
    plain.then_some(target)
}

/// Whether `target` is jjfsd or one of its modules.
fn is_jjfsd_target(target: &str) -> bool {
    target == "jjfsd" || target.starts_with("jjfsd::")
}

/// Whether `line` is fuser's error for a reply that the kernel no longer
/// waits for: target `fuser::reply`, and ENOENT.
fn is_late_fuse_reply(line: &str) -> bool {
    target_of(line) == Some("fuser::reply") && line.contains("No such file or directory")
}

/// Whether jjfsd named changes it leaves. Status 3 alone does not: it is also
/// the status of ignored files that could not be checked, so without these
/// words it must not pass for a stop that leaves changes.
fn names_changes_left(said: &str) -> bool {
    const WORDS: [&str; 3] = [
        "that jj-daemon has not snapshotted",
        "retires the writes no snapshot had seen",
        "retires writes, or before its answer left",
    ];
    said.lines()
        .any(|line| line.contains("ERROR") && WORDS.iter().any(|words| line.contains(words)))
}

/// A workspace operation that jjfsd refused, with the code it gave.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub code: i32,
    pub message: String,
}

/// What a snapshot reported: its changes, the generation it covers and the
/// root tree they apply to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// The workspace's generation at the start of the walk: every change up
    /// to it is in `changes`. Passing it to [`Subject::accept`] retires them.
    pub generation: u64,
    /// The root tree id the changes apply to.
    pub base_root: Vec<u8>,
    /// The entries in the order jjfsd sent them, which follows the
    /// protocol's ordering rules (see [`changes`]). A path may repeat.
    pub entries: Vec<(String, Change)>,
    /// What `entries` leave at each path they name.
    pub changes: BTreeMap<String, Change>,
}

/// A snapshot request sent and not yet answered.
#[must_use]
pub struct PendingSnapshot {
    request_id: u64,
}

/// A checkout request sent and not yet answered.
#[must_use]
pub struct PendingCheckout {
    request_id: u64,
}

/// An object taken out of the fake's store by [`Subject::hide_file`] or
/// [`Subject::hide_tree`], to put back with [`Subject::reveal`].
pub enum Hidden {
    File(Vec<u8>, Vec<u8>),
    Tree(Vec<u8>, Vec<TreeEntry>),
}

/// What a scenario can set about the start of a mount.
#[derive(Clone, Debug)]
pub struct StartOptions {
    /// Excludes files in the `Settings` the fake answers the first attach
    /// with: (origin, content), lowest precedence first.
    pub excludes: Vec<(String, String)>,
    /// jjfsd's `--shutdown-wait` in seconds: how long a stop waits for
    /// jj-daemon to snapshot what no snapshot has seen. 0 (the default) skips
    /// the wait: the fake answers only when a scenario drives it.
    pub shutdown_wait: u32,
    /// jjfsd's `--fuse-threads`.
    pub fuse_threads: u16,
}

impl Default for StartOptions {
    fn default() -> Self {
        Self {
            excludes: Vec::new(),
            shutdown_wait: 0,
            fuse_threads: FUSE_THREADS,
        }
    }
}

/// A mounted workspace.
pub struct Subject {
    // Field order is drop order: jjfsd stops (in `Drop`) before the fake
    // jj-daemon and the runtime that serves it.
    child: Option<ChildGuard>,
    mount: PathBuf,
    log: PathBuf,
    session: Session,
    /// The message that opened `session`.
    attach: ControlAttach,
    next_request: u64,
    /// Dirty notices that arrived while a request was waiting for its
    /// answer, and no `wait_dirty` has taken yet.
    dirty_notices: usize,
    /// How many of those carried `stopping`, for `wait_stopping`.
    stopping_notices: usize,
    binary: Binary,
    state: PathBuf,
    shutdown_wait: u32,
    fuse_threads: u16,
    /// The changes the scenario leaves at its end, for which the stop there
    /// has to give status 3; `None` for status 0.
    unretired: Option<&'static str>,
    /// The length of the log when the last stop began.
    log_before_stop: usize,
    daemon: Daemon,
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

impl Subject {
    /// Serves `tree` as the workspace's root and mounts it with
    /// `implementation`. Returns once the mount is up and jjfsd has attached.
    pub fn start(implementation: Implementation, tree: &Tree) -> Self {
        Self::start_with(implementation, tree, &StartOptions::default())
    }

    /// Like [`Subject::start`], with the first attach answered as `options`
    /// say.
    pub fn start_with(implementation: Implementation, tree: &Tree, options: &StartOptions) -> Self {
        Self::start_binary(Binary::under_test(implementation), tree, options)
    }

    /// Like [`Subject::start_with`], with `binary` as the jjfsd that runs.
    pub fn start_binary(binary: &Binary, tree: &Tree, options: &StartOptions) -> Self {
        let (runtime, mut daemon, root) = serve(binary, tree);
        if !options.excludes.is_empty() {
            let excludes: Vec<(&str, &str)> = options
                .excludes
                .iter()
                .map(|(origin, content)| (origin.as_str(), content.as_str()))
                .collect();
            daemon
                .fake
                .settings_replies
                .lock()
                .unwrap()
                .push_back(SettingsReply::good_for(&binary.jj_lib_version, &excludes));
        }

        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("mnt");
        fs::create_dir(&mount).unwrap();
        let log = dir.path().join("jjfsd.log");
        let state = dir.path().join("state");
        // Guarded from the spawn on: a panic below (no attach, a wrong root,
        // no mount) drops the guard, which kills jjfsd and unmounts. It is
        // declared after the daemon and the runtime, so it drops first.
        let mut child = ChildGuard::new(
            spawn_jjfsd(
                binary,
                &daemon.socket,
                &mount,
                &state,
                &log,
                options.shutdown_wait,
                options.fuse_threads,
            ),
            &mount,
        );

        let mut session = next_session(&runtime, &mut daemon, &mut child, &log);
        let attach = expect_attach(&runtime, &mut session, &root);
        wait_until_mounted(&mut child, &mount, &log);
        check_only_reads(binary, &mount);
        Subject {
            child: Some(child),
            mount,
            log,
            session,
            attach,
            next_request: 1,
            dirty_notices: 0,
            stopping_notices: 0,
            binary: binary.clone(),
            state,
            shutdown_wait: options.shutdown_wait,
            fuse_threads: options.fuse_threads,
            unretired: None,
            log_before_stop: 0,
            daemon,
            runtime,
            _dir: dir,
        }
    }

    /// Starts jjfsd with a fake jj-daemon that `configure` made refuse it.
    /// Returns how jjfsd exited; fails (RED) if it does not, or mounts.
    pub fn refused_start(
        implementation: Implementation,
        tree: &Tree,
        configure: impl FnOnce(&Fake),
    ) -> Exit {
        let binary = Binary::under_test(implementation);
        let (_runtime, daemon, _) = serve(binary, tree);
        configure(&daemon.fake);
        let dir = tempfile::tempdir().unwrap();
        let (mount, log) = (dir.path().join("mnt"), dir.path().join("jjfsd.log"));
        fs::create_dir(&mount).unwrap();
        let state = dir.path().join("state");
        let options = StartOptions::default();
        let mut child = ChildGuard::new(
            spawn_jjfsd(
                binary,
                &daemon.socket,
                &mount,
                &state,
                &log,
                options.shutdown_wait,
                options.fuse_threads,
            ),
            &mount,
        );
        let exit = child.wait_within(MOUNT_TIMEOUT);
        let log = fs::read_to_string(log).unwrap_or_default();
        check!(!is_mounted(&mount), "a refused jjfsd mounted\n{log}");
        exit.map(|status| Exit::of(status, &log))
            .unwrap_or_else(|| {
                red(format_args!(
                    "a refused jjfsd did not exit within {MOUNT_TIMEOUT:?}\n{log}"
                ))
            })
    }

    /// The instance id of the last attach.
    pub fn instance_id(&self) -> &str {
        &self.attach.instance_id
    }

    /// Breaks the control stream; whether no jjfsd attached again for `time`.
    pub fn stays_detached(&mut self, time: Duration) -> bool {
        self.session.break_stream();
        self.runtime
            .block_on(async { tokio::time::timeout(time, self.daemon.sessions.recv()).await })
            .is_err()
    }

    /// The fake jj-daemon, for the knobs it has (answer delays, counters).
    pub fn fake(&self) -> &Fake {
        &self.daemon.fake
    }

    /// The socket that jjfsd was given for jj-daemon.
    pub fn socket(&self) -> &Path {
        &self.daemon.socket
    }

    /// The mount's root.
    pub fn path(&self) -> &Path {
        &self.mount
    }

    /// `path` below the mount's root.
    pub fn join(&self, path: &str) -> PathBuf {
        self.mount.join(path)
    }

    /// Asks jjfsd for a snapshot, as jj-daemon does before a command, and
    /// returns its changes with the bytes jjfsd uploaded. Does not check out
    /// the snapshot's tree afterwards.
    pub fn snapshot(&mut self) -> Result<BTreeMap<String, Change>, Refused> {
        self.snapshot_full().map(|snapshot| snapshot.changes)
    }

    /// Like [`Subject::snapshot`], with the generation and the base root.
    pub fn snapshot_full(&mut self) -> Result<Snapshot, Refused> {
        let pending = self.begin_snapshot();
        self.finish_snapshot(pending)
    }

    /// Sends a snapshot request without waiting for the answer, so that a
    /// scenario can act on the mount while the snapshot runs.
    pub fn begin_snapshot(&mut self) -> PendingSnapshot {
        let request_id = self.next_request;
        self.next_request += 1;
        self.session.send(ControlFromDaemon {
            msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
                request_id,
                workspace: Some(workspace()),
            })),
            ..Default::default()
        });
        PendingSnapshot { request_id }
    }

    /// Waits for the answer to `pending`.
    pub fn finish_snapshot(&mut self, pending: PendingSnapshot) -> Result<Snapshot, Refused> {
        match self.answer(pending.request_id, "a snapshot") {
            FromJjfsd::SnapshotResult(result) => Ok(read_snapshot(
                result,
                &self.daemon.fake.files.lock().unwrap(),
            )),
            FromJjfsd::Error(error) => Err(Refused {
                code: error.code,
                message: error.message,
            }),
            other => red(format_args!("a snapshot was answered with {other:?}")),
        }
    }

    /// Waits for the answer to the request `request_id`, up to
    /// [`ANSWER_WAIT`] in all. No answer fails the scenario (RED) with how
    /// jjfsd ended, if it did, and its log.
    fn answer(&mut self, request_id: u64, what: &str) -> FromJjfsd {
        let mut dirty = Vec::new();
        let answer = next_answer(
            &self.runtime,
            &mut self.session,
            request_id,
            ANSWER_WAIT,
            &mut dirty,
        );
        for stopping in dirty {
            self.note_dirty(stopping);
        }
        answer.unwrap_or_else(|silence| {
            let state = self.child.as_mut().map_or_else(
                || "was stopped".to_owned(),
                |child| {
                    // The stream of a jjfsd that dies ends before it can be
                    // reaped.
                    let patience = match silence {
                        Silence::StreamEnded => Duration::from_secs(5),
                        Silence::TimedOut => Duration::ZERO,
                    };
                    match child.wait_within(patience) {
                        Some(status) => format!("ended: {}", crate::guard::describe(status)),
                        None => "still runs".to_owned(),
                    }
                },
            );
            red(format_args!(
                "no answer to {what}: {silence:?}, limit {ANSWER_WAIT:?}; jjfsd {state}\n{}",
                self.log_text()
            ))
        })
    }

    /// The tree that `snapshot`'s entries make of its base root, as
    /// jj-daemon would commit it: every subtree it names is read from the
    /// fake's store, which must hold them all (put back what a scenario hid
    /// first). Fails (RED) when the entries cannot apply to the base.
    pub fn applied(&self, snapshot: &Snapshot) -> Tree {
        let read = |id: &[u8]| read_tree(&self.daemon.fake, id);
        let base = read(&snapshot.base_root).expect("the base root is in the fake's store");
        let applied = changes::apply(base, &snapshot.entries, read).unwrap_or_else(|broken| {
            red(format_args!(
                "the snapshot does not apply to its base: {broken}\n  entries: {:?}",
                snapshot.entries
            ))
        });
        applied
            .into_iter()
            .fold(Tree::new(), |tree, (path, entry)| match entry {
                Entry::File {
                    bytes,
                    executable: false,
                } => tree.file(&path, bytes),
                Entry::File {
                    bytes,
                    executable: true,
                } => tree.executable(&path, bytes),
                Entry::Symlink { target } => tree.symlink(&path, &target),
                Entry::EmptyDir => tree.empty_dir(&path),
            })
    }

    /// The root tree id the fake serves for `tree`.
    pub fn root_id(&self, tree: &Tree) -> Vec<u8> {
        tree.load(&self.daemon.fake)
    }

    /// Acknowledges `snapshot` and moves the workspace to `tree`, as
    /// jj-daemon does after a snapshot: changes up to the snapshot's
    /// generation are retired, newer ones stay on top of `tree`.
    pub fn accept(&mut self, snapshot: &Snapshot, tree: &Tree) -> Result<(), Refused> {
        self.accept_generation(snapshot.generation, tree)
    }

    /// Like [`Subject::accept`], for a bare generation (an old one, for
    /// instance).
    pub fn accept_generation(&mut self, generation: u64, tree: &Tree) -> Result<(), Refused> {
        self.checkout_request(tree, Some(generation), &[])
    }

    /// A checkout as a jj command makes it (`jj new`, fetch): nothing is
    /// retired, and jjfsd refuses it while it holds a change no snapshot has
    /// taken.
    pub fn checkout_strict(&mut self, tree: &Tree) -> Result<(), Refused> {
        self.checkout_request(tree, None, &[])
    }

    /// As `jj file untrack` checks out: like [`Subject::accept_generation`],
    /// and the files at `keep` that `tree` no longer has stay on disk.
    pub fn untrack_keep(
        &mut self,
        generation: u64,
        tree: &Tree,
        keep: &[&str],
    ) -> Result<(), Refused> {
        self.checkout_request(tree, Some(generation), keep)
    }

    /// Like [`Subject::untrack_keep`], as a strict checkout.
    pub fn untrack_keep_strict(&mut self, tree: &Tree, keep: &[&str]) -> Result<(), Refused> {
        self.checkout_request(tree, None, keep)
    }

    fn checkout_request(
        &mut self,
        tree: &Tree,
        keep_entries_after_gen: Option<u64>,
        keep: &[&str],
    ) -> Result<(), Refused> {
        let pending = self.send_checkout(tree, keep_entries_after_gen, keep);
        self.finish_checkout(pending)
    }

    /// Sends a strict checkout to `tree` without waiting for the answer, so
    /// that a scenario can stop jjfsd while it runs.
    pub fn begin_checkout(&mut self, tree: &Tree) -> PendingCheckout {
        self.send_checkout(tree, None, &[])
    }

    /// Like [`Subject::accept`], without waiting for the answer.
    pub fn begin_accept(&mut self, snapshot: &Snapshot, tree: &Tree) -> PendingCheckout {
        self.send_checkout(tree, Some(snapshot.generation), &[])
    }

    /// Like [`Subject::accept`], after the fake lost the directory object of
    /// each of `lost` (a [`Tree::subtree`] of `tree`): jjfsd cannot read what
    /// it is asked to check out.
    pub fn accept_losing(
        &mut self,
        snapshot: &Snapshot,
        tree: &Tree,
        lost: &[Tree],
    ) -> Result<(), Refused> {
        // Loading puts every object in the store; take the lost ones out
        // after it, and send the request without loading again.
        let root = tree.load(&self.daemon.fake);
        for subtree in lost {
            let id = subtree.load(&self.daemon.fake);
            self.daemon.fake.trees.lock().unwrap().remove(&id);
        }
        let pending = self.send_checkout_loaded(root, Some(snapshot.generation), &[]);
        self.finish_checkout(pending)
    }

    fn send_checkout(
        &mut self,
        tree: &Tree,
        keep_entries_after_gen: Option<u64>,
        keep: &[&str],
    ) -> PendingCheckout {
        let root = tree.load(&self.daemon.fake);
        self.send_checkout_loaded(root, keep_entries_after_gen, keep)
    }

    /// Sends the checkout of a tree whose objects are in the store already.
    fn send_checkout_loaded(
        &mut self,
        root_tree_id: Vec<u8>,
        keep_entries_after_gen: Option<u64>,
        keep: &[&str],
    ) -> PendingCheckout {
        let request_id = self.next_request;
        self.next_request += 1;
        self.session.send(ControlFromDaemon {
            msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
                request_id,
                workspace: Some(workspace()),
                root_tree_id,
                keep_entries_after_gen,
                keep_paths: keep.iter().map(|path| (*path).to_owned()).collect(),
            })),
            ..Default::default()
        });
        PendingCheckout { request_id }
    }

    /// Waits for the answer to `pending`.
    pub fn finish_checkout(&mut self, pending: PendingCheckout) -> Result<(), Refused> {
        match self.answer(pending.request_id, "a checkout") {
            FromJjfsd::CheckoutDone(_) => Ok(()),
            FromJjfsd::Error(error) => Err(Refused {
                code: error.code,
                message: error.message,
            }),
            other => red(format_args!("a checkout was answered with {other:?}")),
        }
    }

    /// Waits up to `within` for a `WorkspaceDirty` from jjfsd; true if one
    /// came. Takes every message that arrives first: only dirty notices are
    /// expected between requests.
    ///
    /// A notice that came while a snapshot or checkout waited for its answer
    /// counts, once: it is taken here by the next call.
    pub fn wait_dirty(&mut self, within: Duration) -> bool {
        self.stopping_notices = 0;
        if std::mem::take(&mut self.dirty_notices) > 0 {
            return true;
        }
        let message = self.runtime.block_on(async {
            tokio::time::timeout(within, self.session.from_client.recv()).await
        });
        match message {
            Err(_) => false,
            Ok(None) => red(format_args!(
                "jjfsd closed the control stream\n{}",
                self.log_text()
            )),
            Ok(Some(message)) => match message.msg {
                Some(FromJjfsd::WorkspaceDirty(_)) => true,
                other => red(format_args!("expected a dirty notice, got {other:?}")),
            },
        }
    }

    /// Takes and returns the number of dirty notices that have arrived and
    /// that no `wait_dirty` has taken: those that came while a snapshot or
    /// checkout waited for its answer, and any still queued on the stream.
    /// A scenario asserts 0 after a step that must not announce a change, and
    /// calls this before a write whose notice it tests, so a late notice of
    /// an earlier step cannot answer for it.
    pub fn take_dirty_notices(&mut self) -> usize {
        while let Ok(message) = self.session.from_client.try_recv() {
            match message.msg {
                Some(FromJjfsd::WorkspaceDirty(dirty)) => self.note_dirty(dirty.stopping),
                other => red(format_args!("expected a dirty notice, got {other:?}")),
            }
        }
        std::mem::take(&mut self.dirty_notices)
    }

    /// Takes every message jjfsd sent on the control stream that no request
    /// has read, and names each answer: `"SnapshotResult"`, `"CheckoutDone"`
    /// or `"Error"`. Dirty notices are counted as `wait_dirty` would. Only
    /// for a caller that has stopped jjfsd: it reads until the stream ends,
    /// so an answer still in flight when jjfsd exited is included, and
    /// fails the scenario (RED) if the stream does not end within
    /// [`STOP_TIMEOUT`]. For a scenario that stopped jjfsd with a request in
    /// flight and asks, before restarting, whether the request was in fact
    /// answered.
    pub fn take_answers(&mut self) -> Vec<&'static str> {
        let mut answers = Vec::new();
        loop {
            let message = self.runtime.block_on(async {
                tokio::time::timeout(STOP_TIMEOUT, self.session.from_client.recv()).await
            });
            let message = match message {
                Err(_) => red(format_args!(
                    "the control stream did not end within {STOP_TIMEOUT:?} of jjfsd's exit"
                )),
                Ok(None) => return answers,
                Ok(Some(message)) => message,
            };
            match message.msg {
                Some(FromJjfsd::WorkspaceDirty(dirty)) => self.note_dirty(dirty.stopping),
                Some(FromJjfsd::SnapshotResult(_)) => answers.push("SnapshotResult"),
                Some(FromJjfsd::CheckoutDone(_)) => answers.push("CheckoutDone"),
                Some(FromJjfsd::Error(_)) => answers.push("Error"),
                other => red(format_args!(
                    "expected an answer or a dirty notice, got {other:?}"
                )),
            }
        }
    }

    /// Waits up to `within` for a `WorkspaceDirty` that carries `stopping`,
    /// the notice jjfsd sends once a stop has begun and writes remain that no
    /// snapshot has seen. Unmarked notices on the way are skipped. True if
    /// the marked one came, also if it arrived during an earlier wait for an
    /// answer; false on a timeout or when the stream ends first. Any other
    /// message fails the scenario.
    pub fn wait_stopping(&mut self, within: Duration) -> bool {
        if std::mem::take(&mut self.stopping_notices) > 0 {
            self.dirty_notices = 0;
            return true;
        }
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let message = self.runtime.block_on(async {
                tokio::time::timeout(left, self.session.from_client.recv()).await
            });
            match message {
                Err(_) => return false,
                // The stream ended first: jjfsd went away without the notice.
                Ok(None) => return false,
                Ok(Some(message)) => match message.msg {
                    Some(FromJjfsd::WorkspaceDirty(dirty)) if dirty.stopping => {
                        self.dirty_notices = 0;
                        return true;
                    }
                    Some(FromJjfsd::WorkspaceDirty(_)) => {}
                    other => red(format_args!("expected a dirty notice, got {other:?}")),
                },
            }
        }
    }

    /// Says that the scenario ends with changes that no checkout has retired,
    /// whether or not a snapshot has reported them: the stop at its end then
    /// has to say so, with status 3. Without this it has to be status 0. It is
    /// the scenario that says it, not jjfsd, so that a jjfsd that forgets a
    /// change, or invents one, is caught at the stop. `which` names the changes
    /// and is part of the failure: a status that changed has to be explained,
    /// not adjusted.
    pub fn leaves_unretired_changes(&mut self, which: &'static str) {
        self.unretired = Some(which);
    }

    /// SIGSTOP: jjfsd answers nothing until [`Subject::thaw`] or its end.
    pub fn freeze(&mut self) {
        self.child.as_mut().expect("jjfsd is running").freeze();
    }

    pub fn thaw(&mut self) {
        self.signal(rustix::process::Signal::CONT);
    }

    fn signal(&mut self, signal: rustix::process::Signal) {
        self.child
            .as_mut()
            .expect("jjfsd is running")
            .signal(signal);
    }

    /// Whether jjfsd is still running: false once it has exited, whatever
    /// the status.
    pub fn is_running(&mut self) -> bool {
        self.child
            .as_mut()
            .expect("jjfsd is running")
            .exited()
            .is_none()
    }

    fn note_dirty(&mut self, stopping: bool) {
        self.dirty_notices += 1;
        if stopping {
            self.stopping_notices += 1;
        }
    }

    /// Stops jjfsd as an operator does (SIGTERM, wait) and starts it again
    /// on the same state directory and mount point. The fake jj-daemon
    /// serves `tree` as the workspace's root from now on, as it would after
    /// the checkouts so far. Returns how jjfsd exited (status 0 or 3: any
    /// other end of the stop fails the scenario, RED), once the mount is up
    /// again and jjfsd has attached. A jjfsd that does not exit within
    /// [`STOP_TIMEOUT`] fails the scenario (RED): it is killed and unmounted,
    /// and never reported as a stop.
    #[must_use = "the exit status says how jjfsd stopped; check it"]
    pub fn restart(&mut self, tree: &Tree) -> Exit {
        let exit = self.stop();
        self.start_again(tree);
        exit
    }

    /// Restarts jjfsd where a stop can only say that ignored files could not be
    /// checked: `why` names what asked for the check, after the last snapshot.
    /// Checks that this is the whole reason: the stop named no change
    /// ([`Exit::Unchecked`]), the next start serves every entry as before,
    /// bytes included, and a snapshot then finds no change. That snapshot is
    /// the check, so a stop after it has to be clean again. A real jj-daemon
    /// takes it during the stop, which announces itself; here the fake does
    /// not, and jjfsd does not wait.
    pub fn restart_unchecked(&mut self, tree: &Tree, why: &str) {
        let before = observe::walk(&self.mount).expect("walk before the stop");
        let exit = self.stop();
        let said = self.log_text()[self.log_before_stop..].to_owned();
        self.start_again(tree);
        check_eq!(
            exit,
            Exit::Unchecked,
            "a stop with nothing to save and ignored files to check ({why}); it said:\n{said}"
        );
        check_eq!(
            observe::walk(&self.mount).expect("walk after the restart"),
            before,
            "what is served after a stop that could not check ignored files ({why})"
        );
        let left = self.snapshot().expect("a snapshot after the restart");
        check!(
            left.is_empty(),
            "a stop that named no change left some ({why}): {left:?}"
        );
    }

    /// Stops jjfsd as [`Subject::restart`] does, without starting it again.
    /// Returns how it exited; a jjfsd that hangs fails the scenario (RED).
    #[must_use = "the exit status says how jjfsd stopped; check it"]
    pub fn stop(&mut self) -> Exit {
        self.begin_stop();
        self.finish_stop()
    }

    /// Sends SIGTERM and returns, so that a scenario can play jj-daemon's
    /// part of the stop (snapshot, checkout) while jjfsd waits for it.
    pub fn begin_stop(&mut self) {
        let child = self.child.as_mut().expect("jjfsd is running");
        if let Some(status) = child.exited() {
            red(format_args!(
                "jjfsd ended before it was asked to stop: {}\n{}",
                crate::guard::describe(status),
                self.log_text()
            ));
        }
        self.log_before_stop = self.log_text().len();
        self.child.as_mut().expect("jjfsd is running").terminate();
    }

    /// Waits up to [`Subject::stop_timeout`] for the exit that
    /// [`Subject::begin_stop`] asked for. On a timeout, kills jjfsd, unmounts,
    /// and fails (RED). A stop that ends in anything but status 0 (clean) or 3
    /// (changes left behind), a crash or another status for instance, fails
    /// (RED) too, so that no caller can pass over it by ignoring the returned
    /// status.
    #[must_use = "the exit status says how jjfsd stopped; check it"]
    pub fn finish_stop(&mut self) -> Exit {
        match self.wait_for_exit() {
            Ok(exit @ (Exit::Code(0 | 3) | Exit::Unchecked)) => exit,
            Ok(exit) => red(format_args!(
                "jjfsd did not stop cleanly after SIGTERM (expected exit status 0 or 3): \
                 {exit:?}\n{}",
                self.log_text()
            )),
            Err(Hung) => red(format_args!(
                "jjfsd did not exit within {:?} of SIGTERM; it was killed\n{}",
                self.stop_timeout(),
                self.log_text()
            )),
        }
    }

    /// Starts jjfsd again after a stop or a crash, on the same state and
    /// mount point, serving `tree` as the root. Returns once the mount is up
    /// and jjfsd has attached.
    pub fn start_again(&mut self, tree: &Tree) {
        let options = StartOptions {
            shutdown_wait: self.shutdown_wait,
            fuse_threads: self.fuse_threads,
            ..StartOptions::default()
        };
        self.start_again_with(tree, &options);
    }

    /// Like [`Subject::start_again`], with `options.shutdown_wait` as jjfsd's
    /// `--shutdown-wait` and `options.fuse_threads` as its `--fuse-threads`
    /// from now on (also for later restarts), and the
    /// attach answered with `options.excludes` as at the first start.
    pub fn start_again_with(&mut self, tree: &Tree, options: &StartOptions) {
        assert!(
            self.child.is_none(),
            "start_again with jjfsd still running: stop or crash it first"
        );
        self.shutdown_wait = options.shutdown_wait;
        self.fuse_threads = options.fuse_threads;
        if !options.excludes.is_empty() {
            let excludes: Vec<(&str, &str)> = options
                .excludes
                .iter()
                .map(|(origin, content)| (origin.as_str(), content.as_str()))
                .collect();
            self.daemon
                .fake
                .settings_replies
                .lock()
                .unwrap()
                .push_back(SettingsReply::good_for(
                    &self.binary.jj_lib_version,
                    &excludes,
                ));
        }
        let root = tree.load(&self.daemon.fake);
        self.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = root.clone();
        // Guarded at once, as in `start_with`.
        let mut child = ChildGuard::new(
            spawn_jjfsd(
                &self.binary,
                &self.daemon.socket,
                &self.mount,
                &self.state,
                &self.log,
                self.shutdown_wait,
                self.fuse_threads,
            ),
            &self.mount,
        );
        let mut session = next_session(&self.runtime, &mut self.daemon, &mut child, &self.log);
        self.attach = expect_attach(&self.runtime, &mut session, &root);
        wait_until_mounted(&mut child, &self.mount, &self.log);
        check_only_reads(&self.binary, &self.mount);
        self.child = Some(child);
        self.session = session;
        self.dirty_notices = 0;
        self.stopping_notices = 0;
    }

    /// Makes jj-daemon answer every attach from now on with settings that name
    /// another jj-lib version (it stays so for the rest of the scenario: jjfsd
    /// asks again after a while, and an answer that turned good would lift the
    /// read-only mode the scenario looks at), and breaks the control stream so
    /// that jjfsd attaches again. Returns once jjfsd has taken the mismatch.
    pub fn break_stream_with_version_mismatch(&mut self, version: &str) {
        *self.daemon.fake.settings_default.lock().unwrap() = Some(SettingsReply::version(version));
        self.session.break_stream();
        let mut second = self
            .runtime
            .block_on(self.daemon.next_session_within(ANSWER_WAIT));
        self.attach = read_attach(&self.runtime, &mut second);
        self.session = second;
        // Read-only mode has no other signal than a refusal. The probe asks for
        // a change that a writable mount refuses as well, so it never changes
        // anything: rmdir of a directory that is not empty, which is ENOTEMPTY
        // until the mount answers EROFS.
        let probe = fs::read_dir(&self.mount)
            .expect("list the mount")
            .map(|entry| entry.expect("list the mount"))
            .find(|entry| {
                entry.file_name() != observe::MARKER
                    && entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && fs::read_dir(entry.path()).is_ok_and(|mut below| below.next().is_some())
            })
            .expect("a directory in the root that is not empty, to probe with")
            .path();
        let deadline = Instant::now() + MOUNT_TIMEOUT;
        loop {
            match observe::errno(fs::remove_dir(&probe)) {
                Some(libc::EROFS) => break,
                Some(libc::ENOTEMPTY) => {}
                other => red(format_args!(
                    "rmdir of {probe:?}, which is not empty, returned {other:?}"
                )),
            }
            check!(
                Instant::now() < deadline,
                "jjfsd did not turn read-only within {MOUNT_TIMEOUT:?} of the mismatch\n{}",
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Waits for the next attach. jjfsd makes one every 30 s while the
    /// versions do not match, and jj-daemon answers as it did before.
    pub fn next_attach(&mut self) {
        let mut session = self
            .runtime
            .block_on(self.daemon.next_session_within(ANSWER_WAIT));
        self.attach = read_attach(&self.runtime, &mut session);
        self.session = session;
    }

    /// Undoes [`Subject::break_stream_with_version_mismatch`] for the next
    /// attach, and waits for that.
    pub fn match_versions_again(&mut self) {
        *self.daemon.fake.settings_default.lock().unwrap() =
            Some(SettingsReply::good_for(&self.binary.jj_lib_version, &[]));
        self.next_attach();
    }

    /// Lets jjfsd open no more files (`EMFILE`), or lifts that. What it has
    /// open stays open.
    pub fn limit_open_files(&mut self, limit: bool) {
        self.child
            .as_ref()
            .expect("jjfsd is running")
            .limit_open_files(limit);
    }

    /// Takes the content of the file with `bytes` out of the store: reading
    /// it fails at jj-daemon with "not found".
    pub fn hide_file(&self, bytes: &[u8]) -> Hidden {
        let id = file_id(bytes);
        let content = self
            .daemon
            .fake
            .files
            .lock()
            .unwrap()
            .remove(&id)
            .expect("no such file object in the fake");
        Hidden::File(id, content)
    }

    /// Takes the directory object of `subtree` (a [`Tree::subtree`]) out of
    /// the store.
    pub fn hide_tree(&self, subtree: &Tree) -> Hidden {
        let id = subtree.load(&self.daemon.fake);
        let entries = self
            .daemon
            .fake
            .trees
            .lock()
            .unwrap()
            .remove(&id)
            .expect("no such tree object in the fake");
        Hidden::Tree(id, entries)
    }

    /// Puts back what [`Subject::hide_file`] or [`Subject::hide_tree`] took.
    pub fn reveal(&self, hidden: Hidden) {
        match hidden {
            Hidden::File(id, content) => {
                self.daemon.fake.files.lock().unwrap().insert(id, content);
            }
            Hidden::Tree(id, entries) => {
                self.daemon.fake.trees.lock().unwrap().insert(id, entries);
            }
        }
    }

    /// Makes every upload to jj-daemon fail (or work again).
    pub fn fail_uploads(&self, fail: bool) {
        *self.daemon.fake.write_status.lock().unwrap() = fail.then_some(tonic::Code::Unavailable);
    }

    /// jj-daemon dies: its server and every connection to it stop.
    pub fn stop_daemon(&mut self) {
        self.daemon.stop();
    }

    /// jj-daemon is back on the same socket. Returns once jjfsd has
    /// reconnected and attached again.
    pub fn restart_daemon(&mut self) {
        self.daemon.restart();
        // jjfsd reconnects with a backoff.
        let deadline = Instant::now() + MOUNT_TIMEOUT;
        let mut session = loop {
            let wait = self.runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(1), self.daemon.sessions.recv()).await
            });
            if let Ok(Some(session)) = wait {
                break session;
            }
            assert!(
                Instant::now() < deadline,
                "jjfsd did not reconnect within {MOUNT_TIMEOUT:?}\n{}",
                self.log_text()
            );
        };
        self.attach = read_attach(&self.runtime, &mut session);
        self.session = session;
        self.dirty_notices = 0;
        self.stopping_notices = 0;
    }

    /// Kills jjfsd with SIGKILL, as a crash does (no stop handling runs),
    /// then starts it again like [`Subject::restart`].
    pub fn crash(&mut self, tree: &Tree) {
        let mut child = self.child.take().expect("jjfsd is running");
        // A crash leaves the mount behind, dead: unmount it, as an operator
        // does before starting again.
        let status = child.kill();
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "jjfsd was not running when it was crashed: {}",
            crate::guard::describe(status)
        );
        assert!(
            !is_mounted(&self.mount),
            "the crashed jjfsd's mount is still there after the lazy unmount"
        );
        drop(child);
        self.start_again(tree);
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

/// A jjfsd that had to be killed: it did not exit after SIGTERM.
struct Hung;

impl Subject {
    /// How long a stop may take: [`STOP_TIMEOUT`] on top of the
    /// `--shutdown-wait` jjfsd runs with, which it may use up legitimately.
    fn stop_timeout(&self) -> Duration {
        STOP_TIMEOUT + Duration::from_secs(self.shutdown_wait.into())
    }

    /// Waits up to [`Subject::stop_timeout`] for jjfsd to exit and returns how,
    /// once the mount is gone too: a jjfsd that exits and leaves its mount
    /// behind fails the scenario. When it does not exit in time, kills it and
    /// unmounts lazily, so that no mount outlives the scenario, and says so.
    fn wait_for_exit(&mut self) -> Result<Exit, Hung> {
        let Some(mut child) = self.child.take() else {
            return Err(Hung);
        };
        let Some(status) = child.wait_within(self.stop_timeout()) else {
            child.kill();
            return Err(Hung);
        };
        let log = self.log_text();
        let said = log.get(self.log_before_stop..).unwrap_or(&log);
        let exit = Exit::of(status, said);
        check!(
            exit != Exit::Code(3) || names_changes_left(said),
            "jjfsd exited with status 3 and did not say that it leaves changes\n{log}"
        );
        check!(
            child.wait_unmounted(UNMOUNT_TIMEOUT),
            "jjfsd exited ({exit:?}) and left {} mounted\n{}",
            self.mount.display(),
            self.log_text()
        );
        Ok(exit)
    }

    /// Return whether the only pending edit was replayed. Before treating
    /// missing replay as a known defect, require the exact legacy fallback:
    /// for legacy, the exact edit in a `lost-*` staging file with its origin
    /// record. Another implementation's state layout is not parsed: the
    /// outcome (served or not) decides, and the caller checks it.
    pub fn check_restarted_edit(&mut self, path: &str, original: &str, edit: &str) -> bool {
        let shown = fs::read(self.join(path)).expect("read tracked file after restart");
        let snapshot = self.snapshot().expect("snapshot after restart");
        if shown == edit.as_bytes() {
            check_eq!(
                snapshot,
                BTreeMap::from([(path.to_owned(), Change::file(edit))]),
                "the snapshot must agree with the replayed edit to {path}"
            );
            return true;
        }
        check_eq!(
            shown.as_slice(),
            original.as_bytes(),
            "expected the original or edited bytes at {path}"
        );
        check!(
            snapshot.is_empty(),
            "the mount shows the original tree but the snapshot reports {snapshot:?}"
        );
        // The lost-*/staging/origins layout is legacy's state format.
        if self.binary.implementation == Implementation::Legacy {
            check!(
                recovered(&self.state, path, edit.as_bytes()),
                "no lost-* directory contains the exact staged edit for {path}"
            );
        }
        false
    }

    /// The `lost-*` entries under jjfsd's state directory: where legacy
    /// moves the writes a stop or a crash left behind, at its next start.
    /// Legacy-layout-specific: another implementation keeps its state
    /// elsewhere, and a caller must not use this for it.
    pub fn lost_entries(&self) -> Vec<String> {
        let mut found: Vec<String> = fs::read_dir(&self.state)
            .expect("list state directory")
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("lost-"))
            .collect();
        found.sort();
        found
    }
}

impl Subject {
    /// Every file in a `lost-*` of the state directory, the ones with names
    /// and targets among them, by its path in the state directory, with its
    /// content.
    pub fn lost_files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut dirs: Vec<PathBuf> = self
            .lost_entries()
            .iter()
            .map(|name| self.state.join(name))
            .collect();
        let mut found = BTreeMap::new();
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(&dir).expect("list a lost-* directory") {
                let path = entry.expect("an entry of a lost-* directory").path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let bytes = fs::read(&path).expect("read a file in lost-*");
                    let path = path.strip_prefix(&self.state).expect("below the state");
                    found.insert(path.to_owned(), bytes);
                }
            }
        }
        found
    }
}

/// Legacy's recovery format: a `lost-*` directory can hold metadata or a
/// snapshot pin alone. Check the staging file and its original path
/// together. The fixture paths used here contain no tabs, newlines or
/// backslashes that would need escaping. A layout that does not match (for
/// example a `staging/` with no `origins` file) is RED, not a panic.
fn recovered(state: &Path, path: &str, expected: &[u8]) -> bool {
    let entries = fs::read_dir(state).unwrap_or_else(|error| {
        red(format_args!(
            "cannot list the state directory {state:?}: {error}"
        ))
    });
    for entry in entries {
        let Ok(entry) = entry else { continue };
        if !entry.file_name().to_string_lossy().starts_with("lost-")
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let dir = entry.path();
        let staging = dir.join("staging");
        if !staging.is_dir() {
            continue;
        }
        let origins = fs::read_to_string(dir.join("origins")).unwrap_or_else(|error| {
            red(format_args!(
                "{dir:?} has a staging directory but its origins file cannot be read: {error}"
            ))
        });
        let files = fs::read_dir(&staging)
            .unwrap_or_else(|error| red(format_args!("cannot list {staging:?}: {error}")));
        for file in files {
            let Ok(file) = file else { continue };
            let Some(name) = file.file_name().to_str().map(str::to_owned) else {
                red(format_args!("non-UTF-8 name in {staging:?}"));
            };
            let record = format!("staging/{name}\tcommitted\t{path}");
            if file.file_type().is_ok_and(|kind| kind.is_file())
                && origins.lines().any(|line| line == record)
                && fs::read(file.path()).is_ok_and(|bytes| bytes == expected)
            {
                return true;
            }
        }
    }
    false
}

impl Drop for Subject {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Best effort only: the scenario has failed already, and the
            // guard kills jjfsd and unmounts as it drops.
            return;
        }
        // A scenario that ends without stopping jjfsd stops it here, and the
        // stop is checked like any other.
        if self.child.is_some() {
            self.begin_stop();
            let (expected, left) = match self.unretired {
                Some(which) => (Exit::Code(3), which),
                None => (Exit::Code(0), "nothing"),
            };
            match self.wait_for_exit() {
                Ok(exit) => check_eq!(
                    exit,
                    expected,
                    "how jjfsd stopped at the end of the scenario, which leaves {left} (0: \
                     nothing left, 3: changes that no checkout has retired)\n{}",
                    self.log_text()
                ),
                Err(Hung) => red(format_args!(
                    "jjfsd did not exit within {:?} of SIGTERM at the end of the scenario; it was \
                     killed\n{}",
                    self.stop_timeout(),
                    self.log_text()
                )),
            }
        }
    }
}

/// Starts the jjfsd binary on `mount`, logging to `log` (appended to).
fn spawn_jjfsd(
    binary: &Binary,
    socket: &Path,
    mount: &Path,
    state: &Path,
    log: &Path,
    shutdown_wait: u32,
    fuse_threads: u16,
) -> Child {
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    let parent = rustix::process::Pid::from_raw(std::process::id() as i32);
    let mut command = Command::new(binary.checked_path());
    command
        .arg("--daemon-socket")
        .arg(socket)
        .arg("--workspace")
        .arg(format!("{REPOSITORY}/{WORKSPACE}"))
        .arg("--mount")
        .arg(mount)
        .arg("--state-dir")
        .arg(state)
        // The fake snapshots and checks out only when a scenario asks: the
        // default wait is none, so a stop does not wait for a snapshot nobody
        // will take.
        .args(["--shutdown-wait", &shutdown_wait.to_string()])
        .args(["--fuse-threads", &fuse_threads.to_string()])
        .args(binary.options)
        .env(jjfsd::cli::PASSTHROUGH_ENV, passthrough_setting())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    // SAFETY: `pre_exec` requires the closure to do only async-signal-safe
    // work between fork and exec: no allocation, no locks, nothing that
    // another thread of the parent could have left held in the forked copy.
    // The closure calls `die_with_parent`, which makes two plain syscalls
    // (prctl, getppid) through rustix, which wraps each in a bare syscall
    // with no allocation or locking, and on failure builds an `io::Error`
    // from an errno, which is a tagged integer and does not allocate. It
    // touches only `parent`, a `Copy` value captured by move.
    unsafe {
        command.pre_exec(move || die_with_parent(parent));
    }
    command.spawn().unwrap()
}

/// Makes the child that calls it (in `pre_exec`) get SIGTERM when its parent
/// ends, so that a test binary that is killed or aborts does not leave jjfsd
/// and its mount behind (jjfsd then stops as an operator's SIGTERM does,
/// unmounting). Not SIGKILL: that would leave a dead mount.
///
/// The kernel delivers the signal when the parent *thread* that forked
/// exits, not the process. That is the scenario's own thread: `Subject` starts
/// jjfsd (`start_with`, `start_again`) and drops on it, and it is not moved to
/// another thread, so the child never outlives it by design. `parent` is the
/// pid of the forking process: if it is gone already, the signal would never
/// come, so the spawn fails.
///
/// Runs between fork and exec, so it must stay async-signal-safe: syscalls
/// and integer errors only, no allocation (hence an errno error, not a
/// message).
fn die_with_parent(parent: Option<rustix::process::Pid>) -> std::io::Result<()> {
    rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::TERM))?;
    if rustix::process::getppid() != parent {
        // ESRCH: the parent is gone. No message: a String would allocate.
        return Err(rustix::io::Errno::SRCH.into());
    }
    Ok(())
}

/// Why there is no answer to a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Silence {
    /// jjfsd closed the stream, or died.
    StreamEnded,
    TimedOut,
}

/// The answer to the request `request_id`, a `SnapshotResult`, `CheckoutDone`
/// or `Error`, if it comes within `limit`: one deadline, which the dirty
/// notices on the way do not extend. Each of those adds whether it was marked
/// as `stopping` to `dirty`. Any other message, and an answer to another
/// request, break the protocol and fail the scenario (RED).
fn next_answer(
    runtime: &tokio::runtime::Runtime,
    session: &mut Session,
    request_id: u64,
    limit: Duration,
    dirty: &mut Vec<bool>,
) -> Result<FromJjfsd, Silence> {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let next = runtime.block_on(async {
            tokio::time::timeout_at(deadline, session.from_client.recv()).await
        });
        let message = match next {
            Err(_) => return Err(Silence::TimedOut),
            Ok(None) => return Err(Silence::StreamEnded),
            Ok(Some(message)) => message.msg,
        };
        let answered = match &message {
            Some(FromJjfsd::WorkspaceDirty(notice)) => {
                dirty.push(notice.stopping);
                // The timeout looks at the stream first, and a flood of
                // notices would always have one.
                if tokio::time::Instant::now() >= deadline {
                    return Err(Silence::TimedOut);
                }
                continue;
            }
            Some(FromJjfsd::SnapshotResult(result)) => result.request_id,
            Some(FromJjfsd::CheckoutDone(done)) => done.request_id,
            Some(FromJjfsd::Error(error)) => error.request_id,
            Some(FromJjfsd::Attach(_)) | None => red(format_args!(
                "expected the answer to request {request_id}, got {message:?}"
            )),
        };
        check_eq!(answered, request_id, "the request that was answered");
        return Ok(message.expect("matched above"));
    }
}

/// Reads a snapshot's entries, with the bytes of each file from what
/// jj-daemon received. Fails (RED) on one that breaks the protocol.
fn read_snapshot(result: SnapshotResult, files: &HashMap<Vec<u8>, Vec<u8>>) -> Snapshot {
    let entries: Vec<(String, Change)> = (result.entries.into_iter())
        .map(|entry| {
            let path = entry.repo_path;
            let change = match entry.kind {
                Some(changed_entry::Kind::File(file)) => Change::File {
                    bytes: files.get(&file.file_id).cloned().unwrap_or_else(|| {
                        red(format_args!("{path}: a file id jj-daemon never received"))
                    }),
                    executable: file.executable,
                },
                Some(changed_entry::Kind::Symlink(symlink)) => Change::Symlink {
                    target: symlink.target,
                },
                Some(changed_entry::Kind::Tree(tree)) => Change::Tree { id: tree.tree_id },
                Some(changed_entry::Kind::Deleted(_)) => Change::Deleted,
                None => red(format_args!("{path}: a change of no kind")),
            };
            (path, change)
        })
        .collect();
    if let Err(broken) = changes::check_order(&entries) {
        red(format_args!(
            "the snapshot's entries break the protocol's rules: {broken}\n  entries: {entries:?}"
        ));
    }
    Snapshot {
        generation: result.snapshot_gen,
        base_root: result.base_root_tree_id,
        changes: changes::by_path(&entries),
        entries,
    }
}

/// A fake jj-daemon that serves `tree` as the root of the workspace, to a
/// jjfsd that links the jj-lib of `binary`; its runtime, and the root's id.
fn serve(binary: &Binary, tree: &Tree) -> (tokio::runtime::Runtime, Daemon, Vec<u8>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let daemon = {
        let _guard = runtime.enter();
        Daemon::start()
    };
    let root = tree.load(&daemon.fake);
    *daemon.fake.workspaces.lock().unwrap() = vec![WorkspaceInfo {
        workspace: Some(workspace()),
        root_tree_id: root.clone(),
        operation_id: b"op".to_vec(),
    }];
    *daemon.fake.settings_default.lock().unwrap() =
        Some(SettingsReply::good_for(&binary.jj_lib_version, &[]));
    (runtime, daemon, root)
}

/// Reads the attach that opens a stream.
fn read_attach(runtime: &tokio::runtime::Runtime, session: &mut Session) -> ControlAttach {
    match runtime.block_on(session.next_within(ANSWER_WAIT)).msg {
        Some(FromJjfsd::Attach(attach)) => attach,
        other => red(format_args!("expected an attach from jjfsd, got {other:?}")),
    }
}

/// [`read_attach`], and checks the root it names.
fn expect_attach(
    runtime: &tokio::runtime::Runtime,
    session: &mut Session,
    root: &[u8],
) -> ControlAttach {
    let attach = read_attach(runtime, session);
    check_eq!(
        attach.root_tree_id,
        root,
        "jjfsd attached to another root than it serves"
    );
    attach
}

/// The tree with id `id` in `fake`'s store, by path, as [`Tree`] holds
/// one; `None` if the store lacks it or any object below it.
fn read_tree(fake: &Fake, id: &[u8]) -> Option<BTreeMap<String, Entry>> {
    let entries = fake.trees.lock().unwrap().get(id).cloned()?;
    let mut tree = BTreeMap::new();
    for entry in entries {
        match entry.kind? {
            tree_entry::Kind::File(file) => {
                let bytes = fake.files.lock().unwrap().get(&file.file_id).cloned()?;
                tree.insert(
                    entry.name,
                    Entry::File {
                        bytes,
                        executable: file.executable,
                    },
                );
            }
            tree_entry::Kind::Symlink(symlink) => {
                let target = match symlink.target {
                    Some(target) => target,
                    None => fake
                        .symlinks
                        .lock()
                        .unwrap()
                        .get(&symlink.symlink_id)
                        .cloned()?,
                };
                tree.insert(entry.name, Entry::Symlink { target });
            }
            tree_entry::Kind::Tree(subtree) => {
                let below = read_tree(fake, &subtree.tree_id)?;
                if below.is_empty() {
                    tree.insert(entry.name.clone(), Entry::EmptyDir);
                }
                for (path, leaf) in below {
                    tree.insert(format!("{}/{path}", entry.name), leaf);
                }
            }
        }
    }
    Some(tree)
}

/// Waits for jjfsd to open its `Control` stream. A jjfsd that exits first
/// fails the scenario at once, with its log, instead of after the timeout.
fn next_session(
    runtime: &tokio::runtime::Runtime,
    daemon: &mut Daemon,
    child: &mut ChildGuard,
    log: &Path,
) -> Session {
    let deadline = Instant::now() + ANSWER_WAIT;
    loop {
        let next = runtime.block_on(async {
            tokio::time::timeout(Duration::from_millis(100), daemon.sessions.recv()).await
        });
        match next {
            Ok(Some(session)) => return session,
            Ok(None) => panic!("fake daemon stopped"),
            Err(_) => {}
        }
        if let Some(status) = child.exited() {
            panic!(
                "jjfsd exited before it attached: {}\n{}",
                crate::guard::describe(status),
                fs::read_to_string(log).unwrap_or_default()
            );
        }
        assert!(
            Instant::now() < deadline,
            "jjfsd did not attach within {ANSWER_WAIT:?}\n{}",
            fs::read_to_string(log).unwrap_or_default()
        );
    }
}

/// Fails (RED) if `binary` was named as one that only reads and its mount takes
/// a new file: that run would leave out what such a jjfsd has to be tested for.
fn check_only_reads(binary: &Binary, mount: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    if !binary.implementation.only_reads() {
        return;
    }
    let name = mount.join("a-change");
    let chmod = || {
        let mode = fs::metadata(mount)?.permissions().mode();
        fs::set_permissions(mount, fs::Permissions::from_mode(mode))
    };
    // None of these needs a name of the tree, so that no scenario counts a
    // fetch more.
    let attempts: [(&str, &dyn Fn() -> std::io::Result<()>); 4] = [
        ("a new file", &|| fs::write(&name, "")),
        ("a new directory", &|| fs::create_dir(&name)),
        ("a new symlink", &|| {
            std::os::unix::fs::symlink("target", &name)
        }),
        ("a chmod of the root", &chmod),
    ];
    for (what, attempt) in attempts {
        check_eq!(
            observe::errno(attempt()),
            Some(libc::EROFS),
            "{what} on the mount of a jjfsd that is said to only read"
        );
    }
}

/// Waits for the mount to appear. A jjfsd that exits first, or does not mount
/// in time, fails the scenario (the guard then ends it).
fn wait_until_mounted(child: &mut ChildGuard, mount: &Path, log: &Path) {
    let deadline = Instant::now() + MOUNT_TIMEOUT;
    let log_text = || fs::read_to_string(log).unwrap_or_default();
    while !is_mounted(mount) {
        if let Some(status) = child.exited() {
            panic!(
                "jjfsd exited before mounting: {}\n{}",
                crate::guard::describe(status),
                log_text()
            );
        }
        assert!(
            Instant::now() < deadline,
            "jjfsd did not mount within {MOUNT_TIMEOUT:?}\n{}",
            log_text()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn workspace() -> WorkspaceRef {
    WorkspaceRef {
        repository_id: REPOSITORY.to_owned(),
        workspace_name: WORKSPACE.to_owned(),
    }
}

/// Whether `mount` is a mount point, from `/proc/self/mountinfo`. The path is
/// compared by its parent's canonical form plus its own name: canonicalizing
/// the mount itself would touch it (a dead mount fails, a hung one blocks).
/// Fails only when the mount table cannot be read.
pub(crate) fn mounted(mount: &Path) -> std::io::Result<bool> {
    // Any mount of the machine may have a path that is not UTF-8.
    let table = fs::read("/proc/self/mountinfo")?;
    let table = String::from_utf8_lossy(&table);
    let (Some(parent), Some(name)) = (mount.parent(), mount.file_name()) else {
        return Ok(false);
    };
    let Ok(parent) = fs::canonicalize(parent) else {
        return Ok(false);
    };
    let wanted = parent.join(name);
    Ok(table
        .lines()
        .filter_map(|line| line.split(' ').nth(4))
        .any(|point| unescape_mountinfo(point).as_slice() == wanted.as_os_str().as_bytes()))
}

/// [`mounted`] for a check: failing to read the table fails the scenario.
pub(crate) fn is_mounted(mount: &Path) -> bool {
    mounted(mount).expect("read /proc/self/mountinfo")
}

/// A mountinfo path field with its octal escapes (`\040` for a space, and
/// those of tab, newline and backslash) decoded.
fn unescape_mountinfo(field: &str) -> Vec<u8> {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let octal = (bytes[at] == b'\\' && at + 3 < bytes.len())
            .then(|| &bytes[at + 1..at + 4])
            .filter(|digits| digits.iter().all(|digit| (b'0'..=b'7').contains(digit)))
            .map(|digits| digits.iter().fold(0u32, |n, d| n * 8 + u32::from(d - b'0')));
        match octal {
            Some(value) => {
                out.push(value as u8);
                at += 4;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use jjfsd_proto::v1alpha::ChangedEntry;
    use jjfsd_proto::v1alpha::CheckoutDone;
    use jjfsd_proto::v1alpha::ControlFromJjfsd;
    use jjfsd_proto::v1alpha::WorkspaceDirty;
    use tokio::sync::mpsc;

    use super::*;
    use crate::grpc_common::Hold;

    type ToSession = mpsc::UnboundedSender<ControlFromJjfsd>;

    /// What comes of request 7 when `jjfsd` sends the messages; its sender is
    /// kept until the wait is over if it is returned.
    fn answer_to_7(
        limit: Duration,
        jjfsd: impl FnOnce(ToSession) -> Option<ToSession>,
    ) -> Result<FromJjfsd, Silence> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (sender, from_client) = mpsc::unbounded_channel();
        let (to_client, _requests) = mpsc::unbounded_channel();
        let mut session = Session {
            from_client,
            to_client,
        };
        let _open = jjfsd(sender);
        next_answer(&runtime, &mut session, 7, limit, &mut Vec::new())
    }

    fn done(request_id: u64) -> ControlFromJjfsd {
        ControlFromJjfsd {
            msg: Some(FromJjfsd::CheckoutDone(CheckoutDone { request_id })),
        }
    }

    /// A jjfsd that takes changes cannot be named as one that only reads.
    #[test]
    fn a_writable_subject_is_not_taken_for_one_that_only_reads() {
        if !crate::harness::prerequisites("read-only self test", crate::harness::MOUNT) {
            return;
        }
        let _watch = crate::watch::for_self_test(crate::harness::SCENARIO_LIMIT);
        let mut binary = Binary::for_self_tests().clone();
        binary.implementation = Implementation::CoreVfsReadOnly;
        let started = std::panic::catch_unwind(|| {
            drop(Subject::start_binary(
                &binary,
                &crate::fixture::workspace_tree(),
                &StartOptions::default(),
            ));
        });
        let message = *started
            .expect_err("a jjfsd that takes changes was taken for one that only reads")
            .downcast::<String>()
            .expect("a panic with a message");
        assert!(
            message
                .starts_with("RED: a new file on the mount of a jjfsd that is said to only read"),
            "{message}"
        );
    }

    /// A stop that only could not check ignored files is told from one that
    /// left changes, or said anything else.
    #[test]
    fn unchecked_ignored_files_are_not_changes_left() {
        let status = |code: i32| std::process::ExitStatus::from_raw(code << 8);
        let line = |text: &str| format!("2026-01-01T00:00:00Z ERROR jjfsd: {text}\n");
        let unchecked = line("unmounting, but ignored files could not be checked (why): maybe.");
        let changes = line("unmounting with 1 change that jj-daemon has not snapshotted");
        assert_eq!(Exit::of(status(3), &unchecked), Exit::Unchecked);
        for said in [
            String::new(),
            changes.clone(),
            format!("{changes}{unchecked}"),
            format!("{unchecked}{changes}"),
            format!(
                "{unchecked}{}",
                line("stopping while jj-daemon's checkout retires")
            ),
        ] {
            assert_eq!(Exit::of(status(3), &said), Exit::Code(3), "{said}");
        }
        assert_eq!(Exit::of(status(0), &unchecked), Exit::Code(0));
        assert_eq!(Exit::of(status(1), &unchecked), Exit::Code(1));
    }

    /// fuser's ENOENT for a reply the kernel no longer waits for, logged
    /// during the unmount, doesn't turn a stop that only could not check
    /// ignored files into one that leaves changes. Every other error still
    /// does, and a silent status 3, or the notice from another crate, is
    /// still no `Unchecked`.
    #[test]
    fn late_fuse_replies_do_not_hide_unchecked_ignored_files() {
        let status = |code: i32| std::process::ExitStatus::from_raw(code << 8);
        // As jjfsd's log writes them, colours included.
        let line = |target: &str, text: &str| {
            format!(
                "\u{1b}[2m2026-01-01T00:00:00Z\u{1b}[0m \u{1b}[31mERROR\u{1b}[0m \
                 \u{1b}[2m{target}\u{1b}[0m\u{1b}[2m:\u{1b}[0m {text}\n"
            )
        };
        let reply = line(
            "fuser::reply",
            "Failed to send FUSE reply: No such file or directory (os error 2)",
        );
        let unchecked = |target: &str| {
            line(
                target,
                "unmounting, but ignored files could not be checked (jj-daemon did not snapshot \
                 them in time): maybe.",
            )
        };
        for target in ["jjfsd", "jjfsd::settling"] {
            let said = format!("{reply}{}{reply}", unchecked(target));
            assert_eq!(Exit::of(status(3), &said), Exit::Unchecked, "{said}");
        }
        let foreign_notice = unchecked("core_vfs::stop");
        let unchecked = unchecked("jjfsd");
        for said in [
            String::new(),
            reply.clone(),
            format!(
                "{reply}{unchecked}{}",
                line("jjfsd", "stopping while jj-daemon's checkout retires")
            ),
            format!(
                "{unchecked}{}",
                line(
                    "jjfsd::settling",
                    "unmounting with 1 change that jj-daemon has not snapshotted"
                )
            ),
            format!("{unchecked}{}", line("span{id=1}: jjfsd", "something else")),
            // A library's error still counts.
            format!(
                "{unchecked}{}",
                line(
                    "core_vfs_reimpl::vfs_core",
                    "rollback failed to remove an entry: Input/output error (os error 5)"
                )
            ),
            // So does a jjfsd error inside a span with no fields.
            format!(
                "{unchecked}{}",
                line(
                    "settle: jjfsd::settling",
                    "stopping while jj-daemon's checkout retires"
                )
            ),
            // fuser's reply errors count unless they are ENOENT.
            format!(
                "{unchecked}{}",
                line(
                    "fuser::reply",
                    "Failed to send FUSE reply: Bad file descriptor (os error 9)"
                )
            ),
            // The notice counts only from jjfsd.
            format!("{reply}{foreign_notice}"),
        ] {
            assert_eq!(Exit::of(status(3), &said), Exit::Code(3), "{said}");
        }
    }

    /// A stop that is to leave changes has to say so: a missing or reworded
    /// message is not taken for it.
    #[test]
    fn only_words_about_changes_name_changes_left() {
        let line =
            |level: &str, text: &str| format!("2026-01-01T00:00:00Z {level} jjfsd: {text}\n");
        for said in [
            "unmounting with 2 changes that jj-daemon has not snapshotted and checked out (why)",
            "unmounting (why) while jj-daemon's checkout of t retires the writes no snapshot had \
             seen",
            "stopping while jj-daemon's checkout of t retires writes, or before its answer left",
        ] {
            assert!(names_changes_left(&line("ERROR", said)), "{said}");
        }
        for said in [
            String::new(),
            line(
                "ERROR",
                "unmounting, but ignored files could not be checked (why): maybe.",
            ),
            line("ERROR", "leaving with 2 changes"),
            line("INFO", "nothing that jj-daemon has not snapshotted"),
        ] {
            assert!(!names_changes_left(&said), "{said}");
        }
    }

    /// Notices do not extend the time a request has.
    #[test]
    fn dirty_notices_do_not_extend_the_deadline() {
        let started = Instant::now();
        let answer = answer_to_7(Duration::from_millis(500), |sender| {
            std::thread::spawn(move || {
                let notice = ControlFromJjfsd {
                    msg: Some(FromJjfsd::WorkspaceDirty(WorkspaceDirty::default())),
                };
                let end = Instant::now() + Duration::from_secs(20);
                while Instant::now() < end && sender.send(notice.clone()).is_ok() {
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            None
        });
        assert_eq!(answer, Err(Silence::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(15), "{started:?}");
    }

    #[test]
    fn an_ended_stream_is_told_from_a_slow_answer() {
        let minute = Duration::from_secs(60);
        assert_eq!(answer_to_7(minute, |_| None), Err(Silence::StreamEnded));
        let answer = answer_to_7(minute, |sender| {
            sender.send(done(7)).unwrap();
            Some(sender)
        });
        assert_eq!(answer.ok(), done(7).msg);
    }

    #[test]
    #[should_panic(expected = "RED: the request that was answered")]
    fn an_answer_to_another_request_is_red() {
        let _ = answer_to_7(Duration::from_secs(60), |sender| {
            sender.send(done(6)).unwrap();
            Some(sender)
        });
    }

    fn one_entry(kind: Option<changed_entry::Kind>) -> SnapshotResult {
        SnapshotResult {
            entries: vec![ChangedEntry {
                repo_path: "a".to_owned(),
                kind,
            }],
            ..SnapshotResult::default()
        }
    }

    #[test]
    #[should_panic(expected = "RED: a: a file id jj-daemon never received")]
    fn an_unknown_file_id_is_red() {
        let file = changed_entry::File {
            file_id: b"unknown".to_vec(),
            executable: false,
        };
        read_snapshot(
            one_entry(Some(changed_entry::Kind::File(file))),
            &HashMap::new(),
        );
    }

    #[test]
    #[should_panic(expected = "RED: a: a change of no kind")]
    fn a_change_of_no_kind_is_red() {
        read_snapshot(one_entry(None), &HashMap::new());
    }

    /// A jjfsd that dies while a request waits is reported with how it ended
    /// and what it logged.
    #[test]
    fn a_jjfsd_that_dies_during_a_request_says_how() {
        let _watch = crate::watch::for_self_test(crate::harness::SCENARIO_LIMIT);
        if !crate::harness::prerequisites("dying jjfsd self test", crate::harness::MOUNT) {
            return;
        }
        let tree = crate::fixture::workspace_tree();
        let mut subject =
            Subject::start_binary(Binary::for_self_tests(), &tree, &StartOptions::default());
        fs::write(&subject.log, "the last words\n").unwrap();
        subject.freeze();
        let pending = subject.begin_snapshot();
        subject.signal(rustix::process::Signal::KILL);
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            subject.finish_snapshot(pending)
        }));
        let message = crate::harness::panic_message(&*failed.unwrap_err());
        assert!(
            message.starts_with("RED: no answer to a snapshot: StreamEnded")
                && message.contains("killed by signal 9")
                && message.contains("the last words"),
            "{message}"
        );
        drop(subject.child.take());
    }

    /// A gate for one tree holds that read alone, by its path or its id: the
    /// reads before it pass.
    #[test]
    fn a_gate_holds_the_request_it_names() {
        let _watch = crate::watch::for_self_test(crate::harness::SCENARIO_LIMIT);
        if !crate::harness::prerequisites("reply gate self test", crate::harness::MOUNT) {
            return;
        }
        let tree = crate::fixture::workspace_tree();
        for by_id in [false, true] {
            let mut subject =
                Subject::start_binary(Binary::for_self_tests(), &tree, &StartOptions::default());
            let hold = if by_id {
                Hold::Id(subject.root_id(&tree.subtree("src/deep")))
            } else {
                Hold::Path("src/deep".to_owned())
            };
            let held = subject.fake().tree_reply.arm_for(hold);
            let (src, deep) = (subject.join("src"), subject.join("src/deep"));
            let below_src = observe::within(ANSWER_WAIT, "src, not held", move || {
                observe::listing(&src).unwrap()
            });
            assert_eq!(below_src.len(), 4);
            assert!(held.try_recv().is_err(), "another read was held");
            let reader = std::thread::spawn(move || observe::listing(&deep));
            let release = held.recv_timeout(ANSWER_WAIT).expect("src/deep is held");
            drop(release);
            assert_eq!(reader.join().unwrap().unwrap(), ["x"]);
            assert_eq!(subject.stop(), Exit::Code(0));
        }
    }

    #[test]
    fn mountinfo_escapes_are_decoded() {
        assert_eq!(unescape_mountinfo("/a\\040b"), b"/a b");
        assert_eq!(unescape_mountinfo("/t\\011\\134n\\012"), b"/t\t\\n\n");
        assert_eq!(unescape_mountinfo("/plain"), b"/plain");
        assert_eq!(unescape_mountinfo("/odd\\9"), b"/odd\\9");
    }

    #[test]
    fn mounts_are_found_by_their_path() {
        assert_eq!(mounted(Path::new("/proc")).ok(), Some(true));
        assert_eq!(mounted(Path::new("/nonexistent-dir/mnt")).ok(), Some(false));
        assert_eq!(
            mounted(Path::new("/tmp/no-such-mount-here")).ok(),
            Some(false)
        );
    }
}
