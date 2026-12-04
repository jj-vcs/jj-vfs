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
mod read_support;

use std::fs;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use grpc_common::Daemon;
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

fn spawn_jjfsd(socket: &Path, mount: &Path, state: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_jjfsd"))
        .arg("--daemon-socket")
        .arg(socket)
        .args(["--workspace", "repo/ws", "--mount"])
        .arg(mount)
        .arg("--state-dir")
        .arg(state)
        .stdin(Stdio::null())
        .spawn()
        .unwrap()
}

/// Waits until `mount/a.txt` reads back, or fails if jjfsd exits first.
fn wait_until_served(child: &mut Child, mount: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(content) = fs::read(mount.join("a.txt")) {
            assert_eq!(content, b"hello");
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!("jjfsd exited early: {status}");
        }
        assert!(Instant::now() < deadline, "jjfsd did not mount in time");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_exit(child: &mut Child, within: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("jjfsd did not exit in time");
        }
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
fn spawn_jjfsd_for_outage(socket: &Path, mount: &Path, state: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_jjfsd"))
        .arg("--daemon-socket")
        .arg(socket)
        .args(["--workspace", "repo/ws", "--mount"])
        .arg(mount)
        .arg("--state-dir")
        .arg(state)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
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
    let mut child = spawn_jjfsd_for_outage(&daemon.socket, &mount, &dir.path().join("state"));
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
    assert!(wait_for_exit(&mut child, Duration::from_secs(15)).success());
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
    let mut child = spawn_jjfsd_for_outage(&daemon.socket, &mount, &dir.path().join("state"));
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
    assert!(wait_for_exit(&mut child, Duration::from_secs(15)).success());
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(stderr.contains("cannot be synced"), "{stderr}");
}
