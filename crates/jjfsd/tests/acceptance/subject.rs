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
//! types; the implementation is chosen only by the arguments that
//! [`Implementation::jjfsd_args`] gives.
//!
//! Lifecycle: the spawned jjfsd is owned by a [`ChildGuard`] from the spawn on,
//! so a failed attach or start cannot leak a process or a mount. A scenario
//! that ends without stopping jjfsd gets a stop in `Drop` that is checked like
//! any other (exit within the timeout, status 0 or 3, mount gone); only while
//! a panic unwinds is the cleanup best-effort (SIGKILL, lazy unmount).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use jjfsd_proto::v1alpha::CheckoutRequest;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::SnapshotRequest;
use jjfsd_proto::v1alpha::WorkspaceInfo;
use jjfsd_proto::v1alpha::WorkspaceRef;
use jjfsd_proto::v1alpha::changed_entry;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;
use jjfsd_proto::v1alpha::tree_entry;

use crate::changes;
use crate::fixture::Entry;
use crate::fixture::Tree;
use crate::grpc_common::Daemon;
use crate::grpc_common::Fake;
use crate::grpc_common::Session;
use crate::grpc_common::SettingsReply;
use crate::guard::ChildGuard;
use crate::harness::Implementation;

const REPOSITORY: &str = "repo";
const WORKSPACE: &str = "ws";

/// How long jjfsd may take to mount.
const MOUNT_TIMEOUT: Duration = Duration::from_secs(20);

/// How long jjfsd may take to open its control stream.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);

/// How long jjfsd may take to exit after SIGTERM before it counts as hung.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the mount may outlive jjfsd's exit before it counts as left behind.
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(5);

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

    /// The subtree with tree id `id`.
    pub fn tree(id: impl Into<Vec<u8>>) -> Self {
        Self::Tree { id: id.into() }
    }
}

/// `ControlErrorCode::Dirty`, as `Refused::code` carries it.
pub const DIRTY: i32 = 1;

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

/// What a scenario can set about the start of a mount.
#[derive(Clone, Debug, Default)]
pub struct StartOptions {
    /// Excludes files in the `Settings` the fake answers the first attach
    /// with: (origin, content), lowest precedence first.
    pub excludes: Vec<(String, String)>,
}

/// A mounted workspace.
pub struct Subject {
    // Field order is drop order: jjfsd stops (in `Drop`) before the fake
    // jj-daemon and the runtime that serves it.
    child: Option<ChildGuard>,
    mount: PathBuf,
    log: PathBuf,
    session: Session,
    next_request: u64,
    /// Dirty notices that arrived while a request was waiting for its
    /// answer, and no `wait_dirty` has taken yet.
    dirty_notices: usize,
    implementation: Implementation,
    state: PathBuf,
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
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let mut daemon = {
            let _guard = runtime.enter();
            Daemon::start()
        };
        let root = tree.load(&daemon.fake);
        *daemon.fake.workspaces.lock().unwrap() = vec![WorkspaceInfo {
            workspace: Some(workspace()),
            root_tree_id: root.clone(),
            operation_id: b"op".to_vec(),
        }];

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
                .push_back(SettingsReply::good(&excludes));
        }

        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("mnt");
        fs::create_dir(&mount).unwrap();
        let log = dir.path().join("jjfsd.log");
        let state = dir.path().join("state");
        // Guarded from the spawn on: a panic below (no attach, a wrong root,
        // no mount) drops the guard, which kills jjfsd and unmounts.
        let mut child = ChildGuard::new(
            spawn_jjfsd(implementation, &daemon.socket, &mount, &state, &log, 0),
            &mount,
        );

        let mut session = next_session(&runtime, &mut daemon, &mut child, &log);
        expect_attach(&runtime, &mut session, &root);
        wait_until_mounted(&mut child, &mount, &log);
        Subject {
            child: Some(child),
            mount,
            log,
            session,
            next_request: 1,
            dirty_notices: 0,
            implementation,
            state,
            daemon,
            runtime,
            _dir: dir,
        }
    }

    /// The fake jj-daemon, for the knobs it has (answer delays, counters).
    pub fn fake(&self) -> &Fake {
        &self.daemon.fake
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
        let request_id = pending.request_id;
        let result = loop {
            match self.runtime.block_on(self.session.next()).msg {
                Some(FromJjfsd::WorkspaceDirty(_)) => self.dirty_notices += 1,
                Some(FromJjfsd::SnapshotResult(result)) => {
                    assert_eq!(result.request_id, request_id, "answer to another request");
                    break result;
                }
                Some(FromJjfsd::Error(error)) => {
                    assert_eq!(error.request_id, request_id, "answer to another request");
                    return Err(Refused {
                        code: error.code,
                        message: error.message,
                    });
                }
                other => panic!("expected a snapshot result, got {other:?}"),
            }
        };
        let files = self.daemon.fake.files.lock().unwrap();
        let entries: Vec<(String, Change)> = result
            .entries
            .into_iter()
            .map(|entry| {
                let change = match entry.kind {
                    Some(changed_entry::Kind::File(file)) => Change::File {
                        bytes: files.get(&file.file_id).cloned().unwrap_or_else(|| {
                            panic!("{}: a file id jj-daemon never received", entry.repo_path)
                        }),
                        executable: file.executable,
                    },
                    Some(changed_entry::Kind::Symlink(symlink)) => Change::Symlink {
                        target: symlink.target,
                    },
                    Some(changed_entry::Kind::Tree(tree)) => Change::Tree { id: tree.tree_id },
                    Some(changed_entry::Kind::Deleted(_)) => Change::Deleted,
                    None => panic!("{}: a change of no kind", entry.repo_path),
                };
                (entry.repo_path, change)
            })
            .collect();
        drop(files);
        if let Err(broken) = changes::check_order(&entries) {
            crate::harness::red(format_args!(
                "the snapshot's entries break the protocol's rules: {broken}\n  entries: \
                 {entries:?}"
            ));
        }
        Ok(Snapshot {
            generation: result.snapshot_gen,
            base_root: result.base_root_tree_id,
            changes: changes::by_path(&entries),
            entries,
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
            crate::harness::red(format_args!(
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
        let root_tree_id = tree.load(&self.daemon.fake);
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
        loop {
            match self.runtime.block_on(self.session.next()).msg {
                Some(FromJjfsd::WorkspaceDirty(_)) => self.dirty_notices += 1,
                Some(FromJjfsd::CheckoutDone(done)) => {
                    assert_eq!(done.request_id, request_id, "answer to another request");
                    return Ok(());
                }
                Some(FromJjfsd::Error(error)) => {
                    assert_eq!(error.request_id, request_id, "answer to another request");
                    return Err(Refused {
                        code: error.code,
                        message: error.message,
                    });
                }
                other => panic!("expected a checkout answer, got {other:?}"),
            }
        }
    }

    /// Waits up to `within` for a `WorkspaceDirty` from jjfsd; true if one
    /// came. Takes every message that arrives first: only dirty notices are
    /// expected between requests.
    ///
    /// A notice that came while a snapshot or checkout waited for its answer
    /// counts, once: it is taken here by the next call.
    pub fn wait_dirty(&mut self, within: Duration) -> bool {
        if std::mem::take(&mut self.dirty_notices) > 0 {
            return true;
        }
        let message = self.runtime.block_on(async {
            tokio::time::timeout(within, self.session.from_client.recv()).await
        });
        match message {
            Err(_) => false,
            Ok(None) => panic!("jjfsd closed the control stream"),
            Ok(Some(message)) => match message.msg {
                Some(FromJjfsd::WorkspaceDirty(_)) => true,
                other => panic!("expected a dirty notice, got {other:?}"),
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
                Some(FromJjfsd::WorkspaceDirty(_)) => self.dirty_notices += 1,
                other => panic!("expected a dirty notice, got {other:?}"),
            }
        }
        std::mem::take(&mut self.dirty_notices)
    }

    /// Stops jjfsd as an operator does (SIGTERM, wait) and starts it again
    /// on the same state directory and mount point. The fake jj-daemon
    /// serves `tree` as the workspace's root from now on, as it would after
    /// the checkouts so far. Returns once the mount is up and jjfsd has
    /// attached.
    pub fn restart(&mut self, tree: &Tree) {
        self.stop_jjfsd();
        let root = tree.load(&self.daemon.fake);
        self.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = root.clone();
        // Guarded at once, as in `start_with`.
        let mut child = ChildGuard::new(
            spawn_jjfsd(
                self.implementation,
                &self.daemon.socket,
                &self.mount,
                &self.state,
                &self.log,
                0,
            ),
            &self.mount,
        );
        let mut session = next_session(&self.runtime, &mut self.daemon, &mut child, &self.log);
        expect_attach(&self.runtime, &mut session, &root);
        wait_until_mounted(&mut child, &self.mount, &self.log);
        self.child = Some(child);
        self.session = session;
        self.dirty_notices = 0;
    }

    /// Makes jj-daemon answer every attach from now on with settings that name
    /// another jj-lib version (it stays so for the rest of the scenario: jjfsd
    /// asks again after a while, and an answer that turned good would lift the
    /// read-only mode the scenario looks at), and breaks the control stream so
    /// that jjfsd attaches again. Returns once jjfsd has taken the mismatch.
    pub fn break_stream_with_version_mismatch(&mut self, version: &str) {
        *self.daemon.fake.settings_default.lock().unwrap() = Some(SettingsReply::version(version));
        self.session.break_stream();
        let mut second = self.runtime.block_on(self.daemon.next_session());
        match self.runtime.block_on(second.next()).msg {
            Some(FromJjfsd::Attach(_)) => {}
            other => panic!("expected an attach from jjfsd, got {other:?}"),
        }
        self.session = second;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.log_text().contains("read-only") {
            assert!(
                Instant::now() < deadline,
                "jjfsd did not turn read-only on the mismatch\n{}",
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }
}

impl Subject {
    /// SIGTERM, and a stop checked like any other: an exit of its own within
    /// the timeout, status 0 or 3, the mount gone. While a panic unwinds,
    /// best effort only: the guard kills jjfsd and unmounts as it drops.
    fn stop_jjfsd(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        if std::thread::panicking() {
            // Best effort only: the scenario has failed already, and the
            // guard kills jjfsd and unmounts as it drops.
            return;
        }
        child.terminate();
        let Some(status) = child.wait_within(STOP_TIMEOUT) else {
            child.kill();
            crate::harness::red(format_args!(
                "jjfsd did not exit within {STOP_TIMEOUT:?} of SIGTERM; it was killed\n{}",
                self.log_text()
            ));
        };
        crate::harness::check!(
            matches!(status.code(), Some(0 | 3)),
            "jjfsd did not stop cleanly: {}\n{}",
            crate::guard::describe(status),
            self.log_text()
        );
        crate::harness::check!(
            child.wait_unmounted(UNMOUNT_TIMEOUT),
            "jjfsd exited and left {} mounted\n{}",
            self.mount.display(),
            self.log_text()
        );
    }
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
    let deadline = Instant::now() + ATTACH_TIMEOUT;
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
            "jjfsd did not attach within {ATTACH_TIMEOUT:?}\n{}",
            fs::read_to_string(log).unwrap_or_default()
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

impl Drop for Subject {
    fn drop(&mut self) {
        self.stop_jjfsd();
    }
}

/// Starts the jjfsd binary on `mount`, logging to `log` (appended to).
fn spawn_jjfsd(
    implementation: Implementation,
    socket: &Path,
    mount: &Path,
    state: &Path,
    log: &Path,
    shutdown_wait: u32,
) -> Child {
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap();
    let parent = rustix::process::Pid::from_raw(std::process::id() as i32);
    let mut command = Command::new(env!("CARGO_BIN_EXE_jjfsd"));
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
        .args(implementation.jjfsd_args())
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

/// Reads the attach that opens a stream and checks the root it names.
fn expect_attach(runtime: &tokio::runtime::Runtime, session: &mut Session, root: &[u8]) {
    match runtime.block_on(session.next()).msg {
        Some(FromJjfsd::Attach(attach)) => assert_eq!(
            attach.root_tree_id, root,
            "jjfsd attached to another root than it serves"
        ),
        other => panic!("expected an attach from jjfsd, got {other:?}"),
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
    let table = fs::read_to_string("/proc/self/mountinfo")?;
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
    use super::*;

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
