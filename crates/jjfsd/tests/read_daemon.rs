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

//! The `jjfsd` binary against an in-process fake jj-daemon: it mounts, serves
//! the tree, and unmounts cleanly on SIGTERM. Skipped (with a notice) when
//! FUSE is unavailable, unless `JJ_VFS_REQUIRE_E2E=1`.

#[path = "grpc_common/mod.rs"]
mod grpc_common;
#[path = "jjfsd_guard/mod.rs"]
mod jjfsd_guard;
mod read_support;

use std::fs;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use grpc_common::Daemon;
use jjfsd_guard::Jjfsd;
use jjfsd_proto::v1alpha::FileEntry;
use jjfsd_proto::v1alpha::TreeEntry;
use jjfsd_proto::v1alpha::WorkspaceInfo;
use jjfsd_proto::v1alpha::WorkspaceRef;
use jjfsd_proto::v1alpha::tree_entry::Kind;
use read_support::can_mount;

fn start_daemon(runtime: &tokio::runtime::Runtime) -> Daemon {
    start_daemon_serving(runtime, true)
}

/// A fake jj-daemon; with `serves_workspace` false, `repo/ws` is unknown.
fn start_daemon_serving(runtime: &tokio::runtime::Runtime, serves_workspace: bool) -> Daemon {
    let _guard = runtime.enter();
    let daemon = Daemon::start();
    daemon
        .fake
        .files
        .lock()
        .unwrap()
        .insert(b"f1".to_vec(), b"hello".to_vec());
    daemon.fake.trees.lock().unwrap().insert(
        b"root".to_vec(),
        vec![TreeEntry {
            name: "a.txt".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id: b"f1".to_vec(),
                executable: false,
                size: Some(5),
            })),
        }],
    );
    if !serves_workspace {
        return daemon;
    }
    *daemon.fake.workspaces.lock().unwrap() = vec![WorkspaceInfo {
        workspace: Some(WorkspaceRef {
            repository_id: "repo".to_owned(),
            workspace_name: "ws".to_owned(),
        }),
        root_tree_id: b"root".to_vec(),
        operation_id: b"op".to_vec(),
    }];
    daemon
}

fn spawn_jjfsd(socket: &Path, mount: &Path, state: &Path) -> Jjfsd {
    Jjfsd::spawn(
        Command::new(env!("CARGO_BIN_EXE_jjfsd"))
            .arg("--daemon-socket")
            .arg(socket)
            .args(["--workspace", "repo/ws", "--mount"])
            .arg(mount)
            .arg("--state-dir")
            .arg(state)
            .stdin(Stdio::null()),
        mount,
    )
}

/// Waits until `mount/a.txt` reads back, or fails if jjfsd exits first.
fn wait_until_served(child: &mut Jjfsd, mount: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(content) = fs::read(mount.join("a.txt")) {
            assert_eq!(content, b"hello");
            child.note_connection();
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("jjfsd exited early: {status}");
        }
        assert!(Instant::now() < deadline, "jjfsd did not mount in time");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Waits for jjfsd to exit. A copy of its mount in another mount namespace
/// would keep jjfsd waiting for the FUSE session to end: see
/// [`Jjfsd::abort_a_foreign_copy`].
fn wait_for_exit(child: &mut Jjfsd, within: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("jjfsd did not exit in time");
        }
        child.abort_a_foreign_copy();
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn is_mounted(mount: &Path) -> bool {
    let canonical = fs::canonicalize(mount).unwrap();
    fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .lines()
        .any(|line| line.split(' ').nth(4) == canonical.to_str())
}

fn mode_of(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn sigterm_unmounts_cleanly() {
    unmounts_cleanly_on(libc::SIGTERM);
}

#[test]
fn sighup_unmounts_cleanly() {
    unmounts_cleanly_on(libc::SIGHUP);
}

fn unmounts_cleanly_on(signal: i32) {
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("deeper/state");
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &state);
    wait_until_served(&mut child, &mount);
    // The Control stream is attached to the same workspace.
    let _session = runtime.block_on(daemon.next_session());
    assert!(is_mounted(&mount));
    // The new state directory, and the parent made for it, are private.
    assert_eq!(mode_of(&state), 0o700);
    assert_eq!(mode_of(state.parent().unwrap()), 0o700);

    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(status.success(), "{status}");
    assert!(!is_mounted(&mount));
    assert_eq!(fs::read_dir(&mount).unwrap().count(), 0);
}

/// Starts jjfsd on `mount`, returns the instance id of its first attach,
/// and stops it.
fn instance_id_of_a_run(
    runtime: &tokio::runtime::Runtime,
    daemon: &mut Daemon,
    dir: &Path,
) -> String {
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    let mount = dir.join("mnt");
    fs::create_dir_all(&mount).unwrap();
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &dir.join("state"));
    wait_until_served(&mut child, &mount);
    let mut session = runtime.block_on(daemon.next_session());
    let id = match runtime.block_on(session.next()).msg {
        Some(Msg::Attach(attach)) => attach.instance_id,
        other => panic!("expected attach, got {other:?}"),
    };
    send_signal(&child, libc::SIGTERM);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert!(status.success(), "{status}");
    id
}

#[test]
fn a_restarted_jjfsd_attaches_with_another_instance_id() {
    // A restart loses the dirty entries, and jj-daemon tells it from a broken
    // stream by this id.
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let first = instance_id_of_a_run(&runtime, &mut daemon, dir.path());
    let second = instance_id_of_a_run(&runtime, &mut daemon, dir.path());
    assert!(!first.is_empty(), "no instance id");
    assert_ne!(first, second, "a restarted jjfsd kept its instance id");
}

#[test]
fn a_non_empty_mount_directory_is_refused() {
    let runtime = runtime();
    let daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    fs::write(mount.join("x"), "x").unwrap();
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &dir.path().join("state"));
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert_eq!(status.code(), Some(1));
    assert!(!dir.path().join("state").exists(), "nothing is created");
}

/// Runs jjfsd with stderr captured.
fn spawn_jjfsd_for_outage(socket: &Path, mount: &Path, state: &Path) -> Jjfsd {
    spawn_jjfsd_with(socket, mount, state, &[])
}

/// [`spawn_jjfsd_for_outage`] with more arguments, such as `--shutdown-wait`.
fn spawn_jjfsd_with(socket: &Path, mount: &Path, state: &Path, extra: &[&str]) -> Jjfsd {
    Jjfsd::spawn(
        Command::new(env!("CARGO_BIN_EXE_jjfsd"))
            .arg("--daemon-socket")
            .arg(socket)
            .args(["--workspace", "repo/ws", "--mount"])
            .arg(mount)
            .arg("--state-dir")
            .arg(state)
            .args(extra)
            .stdin(Stdio::null())
            .stderr(Stdio::piped()),
        mount,
    )
}

/// A `--shutdown-wait` far longer than any exit takes, so that a test can tell
/// "unmounts at once" from "waited" with a bound a busy machine still meets.
const LONG_WAIT: &str = "60";

/// What "at once" allows on a loaded machine: unmounting and exiting can take
/// seconds there, but stays far below [`LONG_WAIT`].
const AT_ONCE: Duration = Duration::from_secs(20);

/// jjfsd's exit status when it stops with changes no snapshot has seen.
const EXIT_CHANGES_LEFT: i32 = 3;

/// A stop that left changes behind exits with [`EXIT_CHANGES_LEFT`]. On a
/// mismatch, fails with jjfsd's stderr, unless the test reads it itself.
fn assert_left_changes(status: std::process::ExitStatus, child: &mut Child) {
    if status.code() != Some(EXIT_CHANGES_LEFT) {
        let stderr = match child.stderr.take() {
            Some(mut pipe) => {
                let mut stderr = String::new();
                let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
                stderr
            }
            None => "(read by the test)".to_owned(),
        };
        panic!("{status}, expected exit status {EXIT_CHANGES_LEFT}; stderr:\n{stderr}");
    }
}

/// Fails with jjfsd's stderr if it is no longer running.
fn assert_still_running(child: &mut Child, what: &str) {
    if let Some(status) = child.try_wait().unwrap() {
        let mut stderr = String::new();
        std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
        panic!("jjfsd exited {what}: {status}\n{stderr}");
    }
}

/// The next message on a `Control` stream must attach to `root`.
fn expect_attach(
    runtime: &tokio::runtime::Runtime,
    session: &mut grpc_common::Session,
    root: &[u8],
) {
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    match runtime.block_on(session.next()).msg {
        Some(Msg::Attach(attach)) => assert_eq!(attach.root_tree_id, root),
        other => panic!("expected attach, got {other:?}"),
    }
}

#[test]
fn a_long_jj_daemon_outage_keeps_the_mount_serving() {
    use std::io::Read as _;
    use std::io::Seek as _;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let mut child = spawn_jjfsd_for_outage(&daemon.socket, &mount, &dir.path().join("state"));
    wait_until_served(&mut child, &mount);
    let _session = runtime.block_on(daemon.next_session());
    // A file open across the outage keeps serving what it read.
    let mut open = fs::File::open(mount.join("a.txt")).unwrap();
    // `wait_until_served` left "hello" in the page cache, so a read through
    // this handle would never reach jjfsd, which keeps a file's content only
    // from a read until the file's last release. Drop those pages before each
    // read, so both reads below are jjfsd's: the second one checks that jjfsd
    // still serves the content during the outage. Apple targets have no
    // posix_fadvise; there the reads may come from the page cache.
    let drop_cached_pages = |file: &fs::File| {
        #[cfg(target_os = "linux")]
        rustix::fs::fadvise(file, 0, None, rustix::fs::Advice::DontNeed).unwrap();
        #[cfg(not(target_os = "linux"))]
        let _ = file;
    };
    drop_cached_pages(&open);
    let mut content = String::new();
    open.read_to_string(&mut content).unwrap();
    assert_eq!(content, "hello");

    // jj-daemon dies and stays away for 4 s, many reconnect attempts.
    daemon.stop();
    std::thread::sleep(Duration::from_secs(4));
    assert_still_running(&mut child, "while jj-daemon was away");
    assert!(is_mounted(&mount));
    let names: Vec<_> = fs::read_dir(&mount)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(names.iter().any(|name| name == "a.txt"), "{names:?}");
    open.rewind().unwrap();
    drop_cached_pages(&open);
    content.clear();
    open.read_to_string(&mut content).unwrap();
    assert_eq!(content, "hello");

    // jj-daemon is back: jjfsd attaches again, with the root it serves.
    daemon.restart();
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");
    assert_still_running(&mut child, "after jj-daemon came back");
    drop(open);
    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert!(wait_for_exit(&mut child, Duration::from_secs(15)).success());
    assert!(!is_mounted(&mount));
}

#[test]
fn an_existing_state_directory_is_tightened_to_0700() {
    use std::os::unix::fs::PermissionsExt as _;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    fs::create_dir(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &state);
    wait_until_served(&mut child, &mount);
    let _session = runtime.block_on(daemon.next_session());
    assert_eq!(mode_of(&state), 0o700);
    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert!(wait_for_exit(&mut child, Duration::from_secs(15)).success());
}

/// Runs jjfsd against `daemon` and checks that it fails with status 1 and
/// leaves no state directory behind.
fn assert_refused_without_state_dir(daemon: &Daemon) {
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &state);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert_eq!(status.code(), Some(1));
    assert!(!state.exists(), "the state directory must not be created");
    assert!(!is_mounted(&mount));
}

#[test]
fn a_refused_hello_creates_no_state_directory() {
    let runtime = runtime();
    let daemon = start_daemon(&runtime);
    *daemon.fake.hello_status.lock().unwrap() = Some(tonic::Code::FailedPrecondition);
    assert_refused_without_state_dir(&daemon);
}

#[test]
fn an_unknown_workspace_creates_no_state_directory() {
    let runtime = runtime();
    let daemon = start_daemon_serving(&runtime, false);
    assert_refused_without_state_dir(&daemon);
    // Hello did succeed: the refusal came from ListWorkspaces' answer.
    assert!(
        daemon
            .fake
            .seen()
            .iter()
            .all(|call| !call.starts_with("read_tree"))
    );
}

#[test]
fn bad_workspace_names_are_rejected_before_anything_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    for workspace in [
        "/ws", "repo/", "/", "", "a/b/c", "./ws", "../ws", "repo/.", "repo/..", "./.", "../..",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_jjfsd"))
            .arg("--daemon-socket")
            .arg(dir.path().join("no.sock"))
            .args(["--workspace", workspace, "--mount"])
            .arg(&mount)
            .arg("--state-dir")
            .arg(&state)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{workspace:?} was accepted");
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Rejected by the parser or the validation, not by the missing socket.
        assert!(
            stderr.contains("workspace") && !stderr.contains("no.sock"),
            "{workspace:?}: {stderr}"
        );
        assert!(!state.exists());
    }
}

#[test]
fn unsnapshotted_writes_survive_a_long_jj_daemon_outage() {
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::SnapshotRequest;
    use jjfsd_proto::v1alpha::changed_entry;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    // This fake jj-daemon never checks out: no wait at the stop.
    let mut child = spawn_jjfsd_with(
        &daemon.socket,
        &mount,
        &dir.path().join("state"),
        &["--shutdown-wait", "0"],
    );
    wait_until_served(&mut child, &mount);
    let _session = runtime.block_on(daemon.next_session());
    fs::write(mount.join("before.txt"), "written before the outage\n").unwrap();

    // jj-daemon dies and stays away for 4 s, many reconnect attempts; writes
    // keep working meanwhile.
    daemon.stop();
    std::thread::sleep(Duration::from_secs(4));
    assert_still_running(&mut child, "while jj-daemon was away");
    fs::write(mount.join("during.txt"), "written during the outage\n").unwrap();
    assert_eq!(
        fs::read_to_string(mount.join("before.txt")).unwrap(),
        "written before the outage\n"
    );

    // jj-daemon is back: jjfsd attaches, says it is dirty, and the next
    // snapshot reports both writes with their content.
    daemon.restart();
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");
    match runtime.block_on(session.next()).msg {
        Some(Msg::WorkspaceDirty(_)) => {}
        other => panic!("expected workspace_dirty, got {other:?}"),
    }
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
            request_id: 1,
            workspace: Some(WorkspaceRef {
                repository_id: "repo".to_owned(),
                workspace_name: "ws".to_owned(),
            }),
        })),
        ..Default::default()
    });
    let result = match runtime.block_on(session.next()).msg {
        Some(Msg::SnapshotResult(result)) => result,
        other => panic!("expected snapshot_result, got {other:?}"),
    };
    for (path, content) in [
        ("before.txt", "written before the outage\n"),
        ("during.txt", "written during the outage\n"),
    ] {
        let entry = result
            .entries
            .iter()
            .find(|entry| entry.repo_path == path)
            .unwrap_or_else(|| panic!("{path} missing from {:?}", result.entries));
        let Some(changed_entry::Kind::File(file)) = &entry.kind else {
            panic!("{path}: {:?}", entry.kind);
        };
        assert_eq!(
            daemon
                .fake
                .files
                .lock()
                .unwrap()
                .get(&file.file_id)
                .cloned(),
            Some(content.as_bytes().to_vec()),
            "{path}"
        );
    }
    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert_left_changes(status, &mut child);
}

#[test]
fn a_refusal_with_unsnapshotted_writes_keeps_the_mount() {
    // jj-daemon refuses the workspace on re-attach (FAILED_PRECONDITION, as
    // for a root it cannot reconcile) while a write is not yet snapshotted:
    // jjfsd keeps the mount so the file can still be read and copied out.
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    // This fake jj-daemon never checks out: no wait at the stop.
    let mut child = spawn_jjfsd_with(
        &daemon.socket,
        &mount,
        &dir.path().join("state"),
        &["--shutdown-wait", "0"],
    );
    wait_until_served(&mut child, &mount);
    let session = runtime.block_on(daemon.next_session());
    fs::write(mount.join("keep.txt"), "not snapshotted\n").unwrap();

    *daemon.fake.control_fail.lock().unwrap() = Some(tonic::Code::FailedPrecondition);
    session.break_stream();
    std::thread::sleep(Duration::from_secs(2));
    assert_still_running(&mut child, "after jj-daemon refused the workspace");
    assert!(is_mounted(&mount));
    assert_eq!(
        fs::read_to_string(mount.join("keep.txt")).unwrap(),
        "not snapshotted\n"
    );

    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    assert_left_changes(status, &mut child);
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(stderr.contains("cannot be synced"), "{stderr}");
}

/// Sends `signal` to `child`.
fn send_signal(child: &Child, signal: i32) {
    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
}

/// jjfsd's whole stderr, once it has exited.
fn stderr_of(child: &mut Child) -> String {
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    stderr
}

/// The names in `dir`, or none if it does not exist.
fn names_in(dir: &Path) -> Vec<String> {
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn ws_ref() -> Option<WorkspaceRef> {
    Some(WorkspaceRef {
        repository_id: "repo".to_owned(),
        workspace_name: "ws".to_owned(),
    })
}

/// The next message on `session` that is not a `WorkspaceDirty`.
fn next_answer(
    runtime: &tokio::runtime::Runtime,
    session: &mut grpc_common::Session,
) -> jjfsd_proto::v1alpha::control_from_jjfsd::Msg {
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    loop {
        match runtime.block_on(session.next()).msg {
            Some(Msg::WorkspaceDirty(_)) => {}
            Some(other) => return other,
            None => panic!("an empty Control message"),
        }
    }
}

/// A write made just before SIGTERM, inside jj-daemon's snapshot throttle:
/// jjfsd announces it, waits for jj-daemon's snapshot and checkout, and only
/// then unmounts, so nothing is left for the next start to move to `lost-*`.
#[test]
fn a_signal_waits_for_jj_daemon_to_snapshot_a_fresh_write() {
    use jjfsd_proto::v1alpha::CheckoutRequest;
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::SnapshotRequest;
    use jjfsd_proto::v1alpha::changed_entry;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_for_outage(&daemon.socket, &mount, &state);
    wait_until_served(&mut child, &mount);
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");

    fs::write(mount.join("fresh.txt"), "written just before the signal\n").unwrap();
    let signalled = Instant::now();
    send_signal(&child, libc::SIGTERM);

    // The write announced itself; the stop announces it again, marked
    // `stopping` so that jj-daemon skips its throttle.
    loop {
        match runtime.block_on(session.next()).msg {
            Some(Msg::WorkspaceDirty(dirty)) if dirty.stopping => break,
            Some(Msg::WorkspaceDirty(_)) => {}
            other => panic!("expected workspace_dirty, got {other:?}"),
        }
    }
    // An older jj-daemon's throttle: the snapshot starts up to 2 s after the
    // report.
    std::thread::sleep(Duration::from_secs(1));
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
            request_id: 1,
            workspace: ws_ref(),
        })),
        ..Default::default()
    });
    let result = match next_answer(&runtime, &mut session) {
        Msg::SnapshotResult(result) => result,
        other => panic!("expected snapshot_result, got {other:?}"),
    };
    let [entry] = result.entries.as_slice() else {
        panic!("{:?}", result.entries);
    };
    assert_eq!(entry.repo_path, "fresh.txt");
    let Some(changed_entry::Kind::File(file)) = &entry.kind else {
        panic!("{:?}", entry.kind);
    };
    assert_eq!(
        daemon
            .fake
            .files
            .lock()
            .unwrap()
            .get(&file.file_id)
            .cloned(),
        Some(b"written just before the signal\n".to_vec())
    );
    // jj-daemon commits it and checks out the commit's tree.
    {
        let mut trees = daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"root".to_vec()].clone();
        entries.push(TreeEntry {
            name: "fresh.txt".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id: file.file_id.clone(),
                executable: false,
                size: Some(31),
            })),
        });
        trees.insert(b"committed".to_vec(), entries);
    }
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 2,
            workspace: ws_ref(),
            root_tree_id: b"committed".to_vec(),
            keep_entries_after_gen: Some(result.snapshot_gen),
            keep_paths: vec![],
        })),
        ..Default::default()
    });
    // jj-daemon publishes the snapshot only once this answer arrives: jjfsd
    // must not unmount, and drop it, as soon as the checkout made it clean.
    match next_answer(&runtime, &mut session) {
        Msg::CheckoutDone(done) => assert_eq!(done.request_id, 2),
        other => panic!("expected checkout_done, got {other:?}"),
    }

    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    assert!(status.success(), "{status}");
    assert!(
        signalled.elapsed() < Duration::from_secs(5),
        "took {:?}",
        signalled.elapsed()
    );
    assert!(!is_mounted(&mount));
    let stderr = stderr_of(&mut child);
    assert!(!stderr.contains("lost-"), "{stderr}");
    // What the next start would move to lost-*.
    assert_eq!(names_in(&state.join("staging")), Vec::<String>::new());
    assert_eq!(names_in(&state.join("pins")), Vec::<String>::new());
}

/// Without jj-daemon, nothing can snapshot a write: jjfsd unmounts at once
/// and says how many changes the next start moves to `lost-*`, and where.
#[test]
fn a_signal_without_jj_daemon_exits_at_once_and_warns() {
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_logging(&daemon.socket, &mount, &state);
    let mut stderr = StderrLines::of(&mut child);
    wait_until_served(&mut child, &mount);
    let _session = runtime.block_on(daemon.next_session());
    daemon.stop();
    fs::write(mount.join("orphan.txt"), "no jj-daemon to snapshot me\n").unwrap();
    assert!(
        stderr.wait_for("Control stream is down", Duration::from_secs(10)),
        "jjfsd did not notice the stream is gone"
    );

    let signalled = Instant::now();
    send_signal(&child, libc::SIGTERM);
    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    assert_left_changes(status, &mut child);
    assert!(
        signalled.elapsed() < AT_ONCE,
        "took {:?}",
        signalled.elapsed()
    );
    assert!(!is_mounted(&mount));
    let stderr = stderr.rest();
    assert!(stderr.contains("1 change"), "{stderr}");
    assert!(stderr.contains("lost-"), "{stderr}");
    assert!(
        stderr.contains(&state.join("staging").display().to_string()),
        "{stderr}"
    );
    // The bytes are still there for the next start to move aside.
    assert_eq!(names_in(&state.join("staging")).len(), 1);
}

/// A second signal while jjfsd waits for a snapshot unmounts at once.
#[test]
fn a_second_signal_cuts_the_wait_short() {
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_with(
        &daemon.socket,
        &mount,
        &state,
        &["--shutdown-wait", LONG_WAIT],
    );
    let mut stderr = StderrLines::of(&mut child);
    wait_until_served(&mut child, &mount);
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");
    fs::write(mount.join("pending.txt"), "never snapshotted\n").unwrap();
    match runtime.block_on(session.next()).msg {
        Some(Msg::WorkspaceDirty(_)) => {}
        other => panic!("expected workspace_dirty, got {other:?}"),
    }

    // This fake jj-daemon never snapshots: jjfsd waits for it. The wait is
    // announced without RUST_LOG: a user who pressed Ctrl-C sees why jjfsd has
    // not exited yet, and how to stop it at once.
    send_signal(&child, libc::SIGTERM);
    assert!(
        stderr.wait_for("signal again to unmount at once", Duration::from_secs(10)),
        "jjfsd did not announce the wait"
    );
    assert_still_running(&mut child, "before the wait was over");
    assert!(is_mounted(&mount));

    let second = Instant::now();
    send_signal(&child, libc::SIGINT);
    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    assert_left_changes(status, &mut child);
    assert!(second.elapsed() < AT_ONCE, "took {:?}", second.elapsed());
    assert!(!is_mounted(&mount));
    let stderr = stderr.rest();
    assert!(stderr.contains("lost-"), "{stderr}");
}

/// Runs jjfsd with stderr captured and its own info logs on.
fn spawn_jjfsd_logging(socket: &Path, mount: &Path, state: &Path) -> Jjfsd {
    Jjfsd::spawn(
        Command::new(env!("CARGO_BIN_EXE_jjfsd"))
            .arg("--daemon-socket")
            .arg(socket)
            .args(["--workspace", "repo/ws", "--mount"])
            .arg(mount)
            .arg("--state-dir")
            .arg(state)
            .args(["--shutdown-wait", LONG_WAIT])
            .env("RUST_LOG", "jjfsd=info")
            .stdin(Stdio::null())
            .stderr(Stdio::piped()),
        mount,
    )
}

/// jjfsd's stderr, line by line, as it is written.
struct StderrLines {
    lines: std::sync::mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl StderrLines {
    fn of(child: &mut Child) -> Self {
        use std::io::BufRead as _;
        let stderr = child.stderr.take().unwrap();
        let (sender, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            lines,
            seen: Vec::new(),
        }
    }

    /// Whether a line containing `needle` arrives within `within`.
    fn wait_for(&mut self, needle: &str, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    let found = line.contains(needle);
                    self.seen.push(line);
                    if found {
                        return true;
                    }
                }
                Err(_) => return false,
            }
        }
    }

    /// Everything written, once jjfsd has exited.
    fn rest(mut self) -> String {
        while let Ok(line) = self.lines.recv_timeout(Duration::from_secs(5)) {
            self.seen.push(line);
        }
        self.seen.join("\n")
    }
}

/// Counting the changes left takes the store lock, which a checkout holds
/// across its `ReadTree` calls: a second signal must still unmount at once.
#[test]
fn a_second_signal_is_not_held_up_by_a_running_checkout() {
    use jjfsd_proto::v1alpha::CheckoutRequest;
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_for_outage(&daemon.socket, &mount, &state);
    wait_until_served(&mut child, &mount);
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");
    fs::write(mount.join("stuck.txt"), "behind a slow checkout\n").unwrap();
    match runtime.block_on(session.next()).msg {
        Some(Msg::WorkspaceDirty(_)) => {}
        other => panic!("expected workspace_dirty, got {other:?}"),
    }

    // A checkout that keeps the write and hangs in ReadTree, holding the
    // store lock.
    {
        let mut trees = daemon.fake.trees.lock().unwrap();
        let entries = trees[&b"root".to_vec()].clone();
        trees.insert(b"slow".to_vec(), entries);
    }
    let tree_reads = || {
        daemon
            .fake
            .seen()
            .iter()
            .filter(|call| call.starts_with("read_tree"))
            .count()
    };
    let reads_before = tree_reads();
    *daemon.fake.read_tree_delay.lock().unwrap() = Duration::from_secs(30);
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 1,
            workspace: ws_ref(),
            root_tree_id: b"slow".to_vec(),
            keep_entries_after_gen: Some(0),
            keep_paths: vec![],
        })),
        ..Default::default()
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while tree_reads() == reads_before {
        assert!(Instant::now() < deadline, "the checkout did not start");
        std::thread::sleep(Duration::from_millis(10));
    }

    send_signal(&child, libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(500));
    assert_still_running(&mut child, "before the second signal");
    let second = Instant::now();
    send_signal(&child, libc::SIGTERM);
    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    assert_left_changes(status, &mut child);
    // Bounded, not fast: unmounting, then up to 2 s for the stuck handler's
    // thread, on a machine that may be loaded.
    assert!(
        second.elapsed() < Duration::from_secs(15),
        "took {:?}",
        second.elapsed()
    );
    assert!(!is_mounted(&mount));
    let stderr = stderr_of(&mut child);
    assert!(stderr.contains("lost-"), "{stderr}");
}

/// A shell whose working directory is in the mount keeps the lazily detached
/// mount serving after the signal; a write it makes then must not vanish
/// without the error that names `lost-*`.
#[test]
fn a_write_after_the_wait_is_not_lost_silently() {
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_for_outage(&daemon.socket, &mount, &state);
    wait_until_served(&mut child, &mount);
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");

    let mut shell = Command::new("sh")
        .arg("-c")
        .arg("sleep 1 && echo late > late.txt")
        .current_dir(&mount)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    send_signal(&child, libc::SIGTERM);
    assert!(shell.wait().unwrap().success(), "the write failed");

    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    let stderr = stderr_of(&mut child);
    let staged = names_in(&state.join("staging"));
    assert!(
        staged.is_empty() || stderr.contains("lost-"),
        "{} staged change(s) left without a warning; stderr: {stderr:?}",
        staged.len()
    );
    let expected = if staged.is_empty() {
        0
    } else {
        EXIT_CHANGES_LEFT
    };
    assert_eq!(status.code(), Some(expected), "{status}; stderr: {stderr}");
}

/// A checkout still running when `--shutdown-wait` runs out is the one that
/// retires the write: cutting it off sends the write to `lost-*`.
#[test]
fn a_running_checkout_outlasts_the_wait() {
    use jjfsd_proto::v1alpha::CheckoutRequest;
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::SnapshotRequest;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_with(&daemon.socket, &mount, &state, &["--shutdown-wait", "3"]);
    wait_until_served(&mut child, &mount);
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");

    fs::write(mount.join("fresh.txt"), "fresh\n").unwrap();
    send_signal(&child, libc::SIGTERM);
    match runtime.block_on(session.next()).msg {
        Some(Msg::WorkspaceDirty(_)) => {}
        other => panic!("expected workspace_dirty, got {other:?}"),
    }
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
            request_id: 1,
            workspace: ws_ref(),
        })),
        ..Default::default()
    });
    let result = match next_answer(&runtime, &mut session) {
        Msg::SnapshotResult(result) => result,
        other => panic!("expected snapshot_result, got {other:?}"),
    };
    let file_id = match &result.entries[0].kind {
        Some(jjfsd_proto::v1alpha::changed_entry::Kind::File(file)) => file.file_id.clone(),
        other => panic!("{other:?}"),
    };
    {
        let mut trees = daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"root".to_vec()].clone();
        entries.push(TreeEntry {
            name: "fresh.txt".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id,
                executable: false,
                size: Some(6),
            })),
        });
        trees.insert(b"committed".to_vec(), entries);
    }
    // A checkout that starts about 1 s into the 3 s wait and needs 4 s: it
    // is still running at the deadline, and done well before 9 s, three
    // times the wait.
    std::thread::sleep(Duration::from_secs(1));
    *daemon.fake.read_tree_delay.lock().unwrap() = Duration::from_secs(4);
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 2,
            workspace: ws_ref(),
            root_tree_id: b"committed".to_vec(),
            keep_entries_after_gen: Some(result.snapshot_gen),
            keep_paths: vec![],
        })),
        ..Default::default()
    });

    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    assert!(status.success(), "{status}");
    let stderr = stderr_of(&mut child);
    assert!(!stderr.contains("lost-"), "{stderr}");
    assert_eq!(names_in(&state.join("staging")), Vec::<String>::new());
}

/// An unmount from outside (`fusermount -u`) is a stop like a signal: a
/// write no snapshot has seen must not vanish without a word.
#[test]
fn an_unmount_from_outside_does_not_drop_writes_silently() {
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_for_outage(&daemon.socket, &mount, &state);
    wait_until_served(&mut child, &mount);
    let _session = runtime.block_on(daemon.next_session());

    fs::write(mount.join("fresh.txt"), "fresh\n").unwrap();
    let unmounted = Command::new("fusermount3")
        .arg("-u")
        .arg(&mount)
        .status()
        .unwrap();
    assert!(unmounted.success());

    let status = wait_for_exit(&mut child, Duration::from_secs(10));
    let stderr = stderr_of(&mut child);
    let staged = names_in(&state.join("staging"));
    assert!(
        staged.is_empty() || stderr.contains("lost-"),
        "{} staged change(s) left without a warning; stderr: {stderr:?}",
        staged.len()
    );
    let expected = if staged.is_empty() {
        0
    } else {
        EXIT_CHANGES_LEFT
    };
    assert_eq!(status.code(), Some(expected), "{status}; stderr: {stderr}");
}

/// A second signal while jj-daemon's checkout still reads its trees: jjfsd
/// stops at once, and says the written bytes stay in staging. The checkout
/// must then not retire them when its reads finish before jjfsd exits, or
/// they would be in neither staging, `lost-*`, nor a published operation.
#[test]
fn a_checkout_cut_short_leaves_the_writes_in_staging() {
    use jjfsd_proto::v1alpha::CheckoutRequest;
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::SnapshotRequest;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_for_outage(&daemon.socket, &mount, &state);
    wait_until_served(&mut child, &mount);
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");

    fs::write(mount.join("fresh.txt"), "fresh\n").unwrap();
    send_signal(&child, libc::SIGTERM);
    match runtime.block_on(session.next()).msg {
        Some(Msg::WorkspaceDirty(_)) => {}
        other => panic!("expected workspace_dirty, got {other:?}"),
    }
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
            request_id: 1,
            workspace: ws_ref(),
        })),
        ..Default::default()
    });
    let result = match next_answer(&runtime, &mut session) {
        Msg::SnapshotResult(result) => result,
        other => panic!("expected snapshot_result, got {other:?}"),
    };
    let file_id = match &result.entries[0].kind {
        Some(jjfsd_proto::v1alpha::changed_entry::Kind::File(file)) => file.file_id.clone(),
        other => panic!("{other:?}"),
    };
    {
        let mut trees = daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"root".to_vec()].clone();
        entries.push(TreeEntry {
            name: "fresh.txt".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id,
                executable: false,
                size: Some(6),
            })),
        });
        trees.insert(b"committed".to_vec(), entries);
    }
    // The checkout's reads take 1 s: they end after the second signal, while
    // the unmount waits for the shell whose working directory is in the mount.
    let tree_reads = || {
        daemon
            .fake
            .seen()
            .iter()
            .filter(|call| call.starts_with("read_tree"))
            .count()
    };
    // Spawned before the checkout: entering the mount needs jjfsd, which the
    // checkout's store lock may hold up. It keeps the lazily detached mount,
    // and so the unmount, busy while the checkout's reads end.
    let mut shell = Command::new("sh")
        .arg("-c")
        .arg("sleep 4")
        .current_dir(&mount)
        .spawn()
        .unwrap();
    let reads_before = tree_reads();
    *daemon.fake.read_tree_delay.lock().unwrap() = Duration::from_secs(1);
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 2,
            workspace: ws_ref(),
            root_tree_id: b"committed".to_vec(),
            keep_entries_after_gen: Some(result.snapshot_gen),
            keep_paths: vec![],
        })),
        ..Default::default()
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while tree_reads() == reads_before {
        assert!(Instant::now() < deadline, "the checkout did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    send_signal(&child, libc::SIGTERM);
    shell.wait().unwrap();

    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    assert_left_changes(status, &mut child);
    let stderr = stderr_of(&mut child);
    assert!(stderr.contains("lost-"), "{stderr}");
    assert!(
        stderr.contains(&state.join("staging").display().to_string()),
        "{stderr}"
    );
    assert_eq!(
        names_in(&state.join("staging")).len(),
        1,
        "the log says the bytes stay in staging; stderr: {stderr}"
    );
}

/// A snapshot whose upload outlasts `--shutdown-wait`: its answer leaves
/// after the deadline, and jj-daemon then commits and sends the checkout. The
/// wait must not end in that gap, when no request is unanswered, or the
/// snapshot jj-daemon took is never checked out and the write goes to
/// `lost-*`.
#[test]
fn a_snapshot_answered_after_the_deadline_waits_for_its_checkout() {
    use jjfsd_proto::v1alpha::CheckoutRequest;
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::SnapshotRequest;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_with(&daemon.socket, &mount, &state, &["--shutdown-wait", "2"]);
    wait_until_served(&mut child, &mount);
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");

    fs::write(mount.join("fresh.txt"), "fresh\n").unwrap();
    send_signal(&child, libc::SIGTERM);
    match runtime.block_on(session.next()).msg {
        Some(Msg::WorkspaceDirty(_)) => {}
        other => panic!("expected workspace_dirty, got {other:?}"),
    }
    // The upload's answer comes 3 s later: past the 2 s deadline, well
    // before 6 s, three times the wait.
    *daemon.fake.write_answer_delay.lock().unwrap() = Duration::from_secs(3);
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
            request_id: 1,
            workspace: ws_ref(),
        })),
        ..Default::default()
    });
    let result = match next_answer(&runtime, &mut session) {
        Msg::SnapshotResult(result) => result,
        other => panic!("expected snapshot_result, got {other:?}"),
    };
    let file_id = match &result.entries[0].kind {
        Some(jjfsd_proto::v1alpha::changed_entry::Kind::File(file)) => file.file_id.clone(),
        other => panic!("{other:?}"),
    };
    {
        let mut trees = daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"root".to_vec()].clone();
        entries.push(TreeEntry {
            name: "fresh.txt".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id,
                executable: false,
                size: Some(6),
            })),
        });
        trees.insert(b"committed".to_vec(), entries);
    }
    // jj-daemon commits before it checks out.
    std::thread::sleep(Duration::from_millis(500));
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 2,
            workspace: ws_ref(),
            root_tree_id: b"committed".to_vec(),
            keep_entries_after_gen: Some(result.snapshot_gen),
            keep_paths: vec![],
        })),
        ..Default::default()
    });

    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    let stderr = stderr_of(&mut child);
    assert!(status.success(), "{status}; stderr: {stderr}");
    assert!(!stderr.contains("lost-"), "{stderr}");
    assert_eq!(names_in(&state.join("staging")), Vec::<String>::new());
}

/// A checkout whose answer was lost with its stream, after jjfsd attached
/// again: nothing will ever send that answer, so a stop gives up at once
/// instead of waiting for it, and says the retired writes may be lost.
#[test]
fn a_checkout_answer_lost_with_its_stream_does_not_hold_up_a_stop() {
    use jjfsd_proto::v1alpha::CheckoutRequest;
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::SnapshotRequest;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let state = dir.path().join("state");
    let mut child = spawn_jjfsd_for_outage(&daemon.socket, &mount, &state);
    wait_until_served(&mut child, &mount);
    let mut session = runtime.block_on(daemon.next_session());
    expect_attach(&runtime, &mut session, b"root");

    fs::write(mount.join("fresh.txt"), "fresh\n").unwrap();
    match runtime.block_on(session.next()).msg {
        Some(Msg::WorkspaceDirty(_)) => {}
        other => panic!("expected workspace_dirty, got {other:?}"),
    }
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
            request_id: 1,
            workspace: ws_ref(),
        })),
        ..Default::default()
    });
    let result = match next_answer(&runtime, &mut session) {
        Msg::SnapshotResult(result) => result,
        other => panic!("expected snapshot_result, got {other:?}"),
    };
    let file_id = match &result.entries[0].kind {
        Some(jjfsd_proto::v1alpha::changed_entry::Kind::File(file)) => file.file_id.clone(),
        other => panic!("{other:?}"),
    };
    {
        let mut trees = daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"root".to_vec()].clone();
        entries.push(TreeEntry {
            name: "fresh.txt".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id,
                executable: false,
                size: Some(6),
            })),
        });
        trees.insert(b"committed".to_vec(), entries);
    }
    // The stream breaks while the checkout reads its trees: the checkout
    // still retires the write, and its answer is void.
    *daemon.fake.read_tree_delay.lock().unwrap() = Duration::from_secs(1);
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 2,
            workspace: ws_ref(),
            root_tree_id: b"committed".to_vec(),
            keep_entries_after_gen: Some(result.snapshot_gen),
            keep_paths: vec![],
        })),
        ..Default::default()
    });
    std::thread::sleep(Duration::from_millis(300));
    session.break_stream();
    // jjfsd attaches again once the checkout is done, on its new root.
    let mut second = runtime.block_on(daemon.next_session());
    *daemon.fake.read_tree_delay.lock().unwrap() = Duration::ZERO;
    expect_attach(&runtime, &mut second, b"committed");

    let signalled = Instant::now();
    send_signal(&child, libc::SIGTERM);
    let status = wait_for_exit(&mut child, Duration::from_secs(30));
    let took = signalled.elapsed();
    assert_left_changes(status, &mut child);
    let stderr = stderr_of(&mut child);
    assert!(
        took < Duration::from_secs(3),
        "the stop waited {took:?} for an answer nothing will send; stderr: {stderr}"
    );
    assert_eq!(stderr.matches("may be lost").count(), 1, "{stderr}");
    assert!(
        stderr.contains(&jjfsd::cas::TreeId::new(b"committed".to_vec()).to_string()),
        "{stderr}"
    );
}
