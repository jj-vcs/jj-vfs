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

use std::fs;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use grpc_common::Daemon;
use jjfsd_guard::Jjfsd;
use jjfsd_guard::can_mount;
use jjfsd_proto::v1alpha::FileEntry;
use jjfsd_proto::v1alpha::TreeEntry;
use jjfsd_proto::v1alpha::WorkspaceInfo;
use jjfsd_proto::v1alpha::WorkspaceRef;
use jjfsd_proto::v1alpha::tree_entry::Kind;

/// The binary under test. The crate of `jjfsd-legacy` runs this file, too,
/// and then it is that one.
fn jjfsd() -> Command {
    let ours = option_env!("CARGO_BIN_EXE_jjfsd");
    let other = option_env!("CARGO_BIN_EXE_jjfsd-legacy");
    match (ours, other) {
        (Some(ours), _) => Command::new(ours),
        (None, Some(other)) => Command::new(other),
        (None, None) => panic!("cargo builds one of the two"),
    }
}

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
        jjfsd()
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
    // Not a string: any mount of the machine may have a path that is not UTF-8.
    String::from_utf8_lossy(&fs::read("/proc/self/mountinfo").unwrap())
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
        jjfsd()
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

/// jjfsd's exit status when it stops with changes no checkout has retired.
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
        let output = jjfsd()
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

/// Whether the next start of the binary under test shows new and edited files
/// at their places again. `jjfsd-legacy` moves them to `lost-*`.
const SHOWS_CHANGES: bool = option_env!("CARGO_BIN_EXE_jjfsd").is_some();

/// Where the binary under test keeps the bytes of new and edited files.
fn bytes_dir(state: &Path) -> std::path::PathBuf {
    state.join(if SHOWS_CHANGES {
        "overlay/data"
    } else {
        "staging"
    })
}

/// What is in the files there, sorted.
fn bytes_left(state: &Path) -> Vec<String> {
    let dir = bytes_dir(state);
    let read = |name: String| fs::read_to_string(dir.join(name)).unwrap();
    let mut left: Vec<_> = names_in(&dir).into_iter().map(read).collect();
    left.sort();
    left
}

/// The message of a stop that left `left` behind names the directory that has
/// the bytes, and no other.
fn assert_names_the_bytes(stderr: &str, state: &Path, left: &[&str]) {
    assert_eq!(bytes_left(state), left, "{stderr}");
    for dir in ["staging", "overlay/data"].map(|dir| state.join(dir)) {
        let named = stderr.contains(&dir.display().to_string());
        assert_eq!(named, dir == bytes_dir(state), "{dir:?}: {stderr}");
    }
}

/// The message says that the one file left behind stays in place: as an
/// exception, or because all of them do. The caller looks for it after a
/// restart.
fn assert_says_that_it_stays(stderr: &str) {
    let all = "shows new and edited files again";
    assert_eq!(
        stderr.contains("Except 1 of them"),
        !SHOWS_CHANGES,
        "{stderr}"
    );
    assert_eq!(stderr.contains(all), SHOWS_CHANGES, "{stderr}");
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
    assert_eq!(bytes_left(&state), Vec::<String>::new());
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
    // The bytes are still there for the next start.
    assert_names_the_bytes(&stderr, &state, &["no jj-daemon to snapshot me\n"]);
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
        stderr.wait_for(
            "signal again to unmount without waiting for jj-daemon",
            Duration::from_secs(10)
        ),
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
        jjfsd()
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
    let staged = bytes_left(&state);
    assert!(
        staged.is_empty() || stderr.contains("lost-"),
        "{} staged change(s) left without a warning; stderr: {stderr:?}",
        staged.len()
    );
    assert!(staged.is_empty() || staged == ["late\n"], "{staged:?}");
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
    assert_eq!(bytes_left(&state), Vec::<String>::new());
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
    let staged = bytes_left(&state);
    assert!(
        staged.is_empty() || stderr.contains("lost-"),
        "{} staged change(s) left without a warning; stderr: {stderr:?}",
        staged.len()
    );
    assert!(staged.is_empty() || staged == ["fresh\n"], "{staged:?}");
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
    assert_names_the_bytes(&stderr, &state, &["fresh\n"]);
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
    assert_eq!(bytes_left(&state), Vec::<String>::new());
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

/// A daemon whose root tree has a committed `.gitignore` ignoring `*.log`. A
/// checkout of such a tree leaves the overlay's re-evaluation of its ignored
/// files pending until the next snapshot, which nothing asks for.
fn start_daemon_with_ignore_rules(runtime: &tokio::runtime::Runtime) -> Daemon {
    let daemon = start_daemon(runtime);
    daemon
        .fake
        .files
        .lock()
        .unwrap()
        .insert(b"rules".to_vec(), b"*.log\n".to_vec());
    daemon
        .fake
        .trees
        .lock()
        .unwrap()
        .get_mut(&b"root".to_vec())
        .unwrap()
        .push(TreeEntry {
            name: ".gitignore".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id: b"rules".to_vec(),
                executable: false,
                size: Some(6),
            })),
        });
    daemon
}

/// jj-daemon's snapshot: returns the result, which must list exactly `paths`.
fn take_snapshot(
    runtime: &tokio::runtime::Runtime,
    session: &mut grpc_common::Session,
    request_id: u64,
    paths: &[&str],
) -> jjfsd_proto::v1alpha::SnapshotResult {
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::SnapshotRequest;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
            request_id,
            workspace: ws_ref(),
        })),
        ..Default::default()
    });
    let result = match next_answer(runtime, session) {
        Msg::SnapshotResult(result) => result,
        other => panic!("expected snapshot_result, got {other:?}"),
    };
    let mut listed: Vec<&str> = result.entries.iter().map(|e| &*e.repo_path).collect();
    listed.sort_unstable();
    assert_eq!(listed, paths);
    result
}

/// jj-daemon's checkout of the commit of `result`: the tree `from` with the
/// snapshot's files added or replaced, stored as `to`.
fn check_out_snapshot(
    runtime: &tokio::runtime::Runtime,
    session: &mut grpc_common::Session,
    daemon: &Daemon,
    result: &jjfsd_proto::v1alpha::SnapshotResult,
    request_id: u64,
    from: &[u8],
    to: &[u8],
) {
    use jjfsd_proto::v1alpha::CheckoutRequest;
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::changed_entry;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    {
        let mut trees = daemon.fake.trees.lock().unwrap();
        let mut entries = trees[from].clone();
        for changed in &result.entries {
            let Some(changed_entry::Kind::File(file)) = &changed.kind else {
                panic!("{:?}", changed.kind);
            };
            let size = daemon.fake.files.lock().unwrap()[&file.file_id].len();
            entries.retain(|entry| entry.name != changed.repo_path);
            entries.push(TreeEntry {
                name: changed.repo_path.clone(),
                kind: Some(Kind::File(FileEntry {
                    file_id: file.file_id.clone(),
                    executable: false,
                    size: Some(size as u64),
                })),
            });
        }
        trees.insert(to.to_vec(), entries);
    }
    session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id,
            workspace: ws_ref(),
            root_tree_id: to.to_vec(),
            keep_entries_after_gen: Some(result.snapshot_gen),
            keep_paths: vec![],
        })),
        ..Default::default()
    });
    match next_answer(runtime, session) {
        Msg::CheckoutDone(done) => assert_eq!(done.request_id, request_id),
        other => panic!("expected checkout_done, got {other:?}"),
    }
}

/// Waits for the notice of a stop: the one marked `stopping`.
fn wait_stopping_notice(runtime: &tokio::runtime::Runtime, session: &mut grpc_common::Session) {
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    loop {
        match runtime.block_on(session.next()).msg {
            Some(Msg::WorkspaceDirty(dirty)) if dirty.stopping => return,
            Some(Msg::WorkspaceDirty(_)) => {}
            other => panic!("expected workspace_dirty, got {other:?}"),
        }
    }
}

/// A jj-daemon that snapshots and checks out whenever it is told of a change,
/// until jjfsd's stream ends. Returns the entries of the last tree whose
/// checkout was answered: what is published.
fn serve_until_gone(
    runtime: &tokio::runtime::Runtime,
    session: &mut grpc_common::Session,
    daemon: &Daemon,
    from: &[u8],
) -> Vec<TreeEntry> {
    use jjfsd_proto::v1alpha::CheckoutRequest;
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::SnapshotRequest;
    use jjfsd_proto::v1alpha::changed_entry;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    let mut published = daemon.fake.trees.lock().unwrap()[from].clone();
    let mut pending: Option<Vec<TreeEntry>> = None;
    let mut id = 100;
    let mut busy = false;
    let mut again = false;
    loop {
        let message = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(40), session.from_client.recv()).await
        });
        let Ok(message) = message else {
            panic!("jjfsd still attached after 40 s");
        };
        let Some(message) = message else {
            return published;
        };
        let snapshot = |id: u64| ControlFromDaemon {
            msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
                request_id: id,
                workspace: ws_ref(),
            })),
            ..Default::default()
        };
        match message.msg {
            Some(Msg::WorkspaceDirty(_)) => {
                if busy {
                    again = true;
                } else {
                    busy = true;
                    id += 1;
                    let _ = session.to_client.send(Ok(snapshot(id)));
                }
            }
            Some(Msg::SnapshotResult(result)) => {
                if result.entries.is_empty() {
                    busy = false;
                    continue;
                }
                let mut entries = published.clone();
                for changed in &result.entries {
                    entries.retain(|entry| entry.name != changed.repo_path);
                    if let Some(changed_entry::Kind::File(file)) = &changed.kind {
                        let size = daemon.fake.files.lock().unwrap()[&file.file_id].len();
                        entries.push(TreeEntry {
                            name: changed.repo_path.clone(),
                            kind: Some(Kind::File(FileEntry {
                                file_id: file.file_id.clone(),
                                executable: false,
                                size: Some(size as u64),
                            })),
                        });
                    }
                }
                id += 1;
                let to = format!("auto-{id}").into_bytes();
                daemon
                    .fake
                    .trees
                    .lock()
                    .unwrap()
                    .insert(to.clone(), entries.clone());
                pending = Some(entries);
                let _ = session.to_client.send(Ok(ControlFromDaemon {
                    msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
                        request_id: id,
                        workspace: ws_ref(),
                        root_tree_id: to,
                        keep_entries_after_gen: Some(result.snapshot_gen),
                        keep_paths: vec![],
                    })),
                    ..Default::default()
                }));
            }
            Some(Msg::CheckoutDone(_)) => {
                published = pending.take().unwrap();
                busy = false;
                if std::mem::take(&mut again) {
                    busy = true;
                    id += 1;
                    let _ = session.to_client.send(Ok(snapshot(id)));
                }
            }
            // A refused checkout: jj-daemon keeps the snapshot unpublished.
            Some(Msg::Error(_)) => {
                pending = None;
                busy = false;
            }
            other => panic!("{other:?}"),
        }
    }
}

/// The content of the file `name` in a tree of [`serve_until_gone`].
fn published_bytes(daemon: &Daemon, entries: &[TreeEntry], name: &str) -> Option<Vec<u8>> {
    let entry = entries.iter().find(|entry| entry.name == name)?;
    let Some(Kind::File(file)) = &entry.kind else {
        panic!("{entry:?}");
    };
    Some(daemon.fake.files.lock().unwrap()[&file.file_id].clone())
}

/// How long a test lets a jjfsd that must keep waiting prove that it does:
/// many times the 50 ms at which the wait looks whether it is settled.
const STILL_WAITING: Duration = Duration::from_secs(1);

/// What a test of the wait starts with: a mounted jjfsd with a `.gitignore`
/// in its tree and a wait no test sits out.
struct Stopping {
    runtime: tokio::runtime::Runtime,
    daemon: Daemon,
    dir: tempfile::TempDir,
    child: Jjfsd,
    session: grpc_common::Session,
}

impl Stopping {
    fn start() -> Self {
        Self::start_waiting(LONG_WAIT)
    }

    /// With `--shutdown-wait` set to `wait` seconds.
    fn start_waiting(wait: &str) -> Self {
        let runtime = runtime();
        let mut daemon = start_daemon_with_ignore_rules(&runtime);
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("mnt");
        fs::create_dir(&mount).unwrap();
        let mut child = spawn_jjfsd_with(
            &daemon.socket,
            &mount,
            &dir.path().join("state"),
            &["--shutdown-wait", wait],
        );
        wait_until_served(&mut child, &mount);
        let mut session = runtime.block_on(daemon.next_session());
        expect_attach(&runtime, &mut session, b"root");
        Self {
            runtime,
            daemon,
            dir,
            child,
            session,
        }
    }

    fn mount(&self) -> std::path::PathBuf {
        self.dir.path().join("mnt")
    }

    /// Writes `log.txt` and has it snapshotted and checked out as `committed`.
    fn commit_log(&mut self) {
        fs::write(self.mount().join("log.txt"), "before\n").unwrap();
        let result = take_snapshot(&self.runtime, &mut self.session, 1, &["log.txt"]);
        check_out_snapshot(
            &self.runtime,
            &mut self.session,
            &self.daemon,
            &result,
            2,
            b"root",
            b"committed",
        );
    }

    /// Writes the ignored `build.log`, then has the tree `to` checked out:
    /// the root tree after `edit`.
    fn check_out_over_ignored(&mut self, to: &[u8], edit: impl FnOnce(&mut Vec<TreeEntry>)) {
        use jjfsd_proto::v1alpha::CheckoutRequest;
        use jjfsd_proto::v1alpha::ControlFromDaemon;
        use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
        use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
        fs::write(self.mount().join("build.log"), "precious\n").unwrap();
        {
            let mut trees = self.daemon.fake.trees.lock().unwrap();
            let mut entries = trees[&b"root".to_vec()].clone();
            edit(&mut entries);
            trees.insert(to.to_vec(), entries);
        }
        self.session.send(ControlFromDaemon {
            msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
                request_id: 1,
                workspace: ws_ref(),
                root_tree_id: to.to_vec(),
                keep_entries_after_gen: None,
                keep_paths: vec![],
            })),
            ..Default::default()
        });
        match next_answer(&self.runtime, &mut self.session) {
            Msg::CheckoutDone(_) => {}
            other => panic!("{other:?}"),
        }
        assert_eq!(
            fs::read(self.mount().join("build.log")).unwrap(),
            b"precious\n"
        );
    }

    /// `fusermount3 -uz`: lazy, so open handles keep working.
    fn unmount_from_outside(&self) {
        let status = Command::new("fusermount3")
            .arg("-uz")
            .arg(self.mount())
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Serves jjfsd to its end, which must be a clean one that got `name`
    /// published with the bytes `want`. Returns the published tree.
    fn expect_published(&mut self, from: &[u8], name: &str, want: &[u8]) -> Vec<TreeEntry> {
        let published = serve_until_gone(&self.runtime, &mut self.session, &self.daemon, from);
        let status = wait_for_exit(&mut self.child, AT_ONCE);
        let stderr = stderr_of(&mut self.child);
        let got = published_bytes(&self.daemon, &published, name);
        assert_eq!(
            got.as_deref().map(String::from_utf8_lossy),
            Some(String::from_utf8_lossy(want)),
            "{name} is not published; {status}, stderr:\n{stderr}"
        );
        assert!(status.success(), "{status}; stderr:\n{stderr}");
        assert!(!stderr.contains("lost-"), "{stderr}");
        published
    }

    /// A new jjfsd on the same state directory, with the workspace at the tree
    /// `root`, shows `name` with the bytes `want`, and sets no bytes aside.
    fn expect_after_restart(&self, root: &[u8], name: &str, want: &[u8]) {
        self.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = root.to_vec();
        let state = self.dir.path().join("state");
        let mut child = spawn_jjfsd_with(&self.daemon.socket, &self.mount(), &state, &[]);
        wait_until_served(&mut child, &self.mount());
        assert_eq!(fs::read(self.mount().join(name)).unwrap(), want);
        let lost: Vec<_> = names_in(&state)
            .into_iter()
            .filter(|name| name.starts_with("lost-"))
            .collect();
        // The list of changes a stop left goes there, but no file's bytes.
        for lost in lost {
            assert_eq!(names_in(&state.join(lost)), ["manifest"]);
        }
    }

    /// jjfsd exits now, clean, with nothing for the next start to move aside.
    fn expect_clean_exit(mut self) {
        let status = wait_for_exit(&mut self.child, AT_ONCE);
        let stderr = stderr_of(&mut self.child);
        assert!(status.success(), "{status}; stderr:\n{stderr}");
        assert!(!stderr.contains("lost-"), "{stderr}");
        assert!(!is_mounted(&self.mount()));
        let staging = self.dir.path().join("state").join("staging");
        assert_eq!(names_in(&staging), Vec::<String>::new());
    }
}

/// The wait ends when the checkout has retired every write, its answer has
/// left, and a snapshot found the ignored file still ignored, not when
/// `--shutdown-wait` runs out.
#[test]
fn a_stop_ends_once_every_write_is_retired() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    fs::write(stop.mount().join("build.log"), "ignored\n").unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    wait_stopping_notice(&stop.runtime, &mut stop.session);
    let result = take_snapshot(&stop.runtime, &mut stop.session, 1, &["fresh.txt"]);
    check_out_snapshot(
        &stop.runtime,
        &mut stop.session,
        &stop.daemon,
        &result,
        2,
        b"root",
        b"committed",
    );
    // The checkout may have made a change of the ignored file.
    wait_stopping_notice(&stop.runtime, &mut stop.session);
    take_snapshot(&stop.runtime, &mut stop.session, 3, &[]);
    assert_eq!(
        names_in(&stop.dir.path().join("state/overlay/data")).len(),
        1,
        "the ignored file's bytes"
    );
    stop.expect_clean_exit();
}

/// A stop with nothing to snapshot does not wait, also after a checkout.
#[test]
fn a_stop_after_a_checkout_does_not_wait() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    let result = take_snapshot(&stop.runtime, &mut stop.session, 1, &["fresh.txt"]);
    check_out_snapshot(
        &stop.runtime,
        &mut stop.session,
        &stop.daemon,
        &result,
        2,
        b"root",
        b"committed",
    );
    send_signal(&stop.child, libc::SIGTERM);
    stop.expect_clean_exit();
}

/// A write that lands between the snapshot and its checkout is not retired by
/// that checkout: the wait goes on until a later snapshot and checkout take it,
/// and a snapshot alone does not end it.
#[test]
fn a_stop_waits_for_a_write_made_during_the_wait() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    fs::write(stop.mount().join("first.txt"), "first\n").unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    wait_stopping_notice(&stop.runtime, &mut stop.session);
    let result = take_snapshot(&stop.runtime, &mut stop.session, 1, &["first.txt"]);
    fs::write(stop.mount().join("second.txt"), "second\n").unwrap();
    check_out_snapshot(
        &stop.runtime,
        &mut stop.session,
        &stop.daemon,
        &result,
        2,
        b"root",
        b"committed",
    );
    std::thread::sleep(STILL_WAITING);
    assert_still_running(&mut stop.child, "with a write no snapshot has seen");
    let result = take_snapshot(&stop.runtime, &mut stop.session, 3, &["second.txt"]);
    std::thread::sleep(STILL_WAITING);
    assert_still_running(&mut stop.child, "with a snapshot not checked out");
    check_out_snapshot(
        &stop.runtime,
        &mut stop.session,
        &stop.daemon,
        &result,
        4,
        b"committed",
        b"committed2",
    );
    stop.expect_clean_exit();
}

/// A handle held across the stop can write after the wait found everything
/// retired: the lazily detached mount keeps serving it, and the stop waits for
/// that write too.
#[test]
fn a_stop_waits_for_a_later_write_through_an_open_handle() {
    use std::io::Write as _;
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    let mut handle = fs::File::create(stop.mount().join("log.txt")).unwrap();
    handle.write_all(b"before\n").unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    wait_stopping_notice(&stop.runtime, &mut stop.session);
    let result = take_snapshot(&stop.runtime, &mut stop.session, 1, &["log.txt"]);
    check_out_snapshot(
        &stop.runtime,
        &mut stop.session,
        &stop.daemon,
        &result,
        2,
        b"root",
        b"committed",
    );
    handle.write_all(b"after\n").unwrap();
    drop(handle);
    let result = take_snapshot(&stop.runtime, &mut stop.session, 3, &["log.txt"]);
    check_out_snapshot(
        &stop.runtime,
        &mut stop.session,
        &stop.daemon,
        &result,
        4,
        b"committed",
        b"committed2",
    );
    let committed = stop.daemon.fake.trees.lock().unwrap()[&b"committed2".to_vec()].clone();
    let Some(Kind::File(file)) = committed
        .iter()
        .find(|entry| entry.name == "log.txt")
        .and_then(|entry| entry.kind.clone())
    else {
        panic!("{committed:?}");
    };
    assert_eq!(
        stop.daemon.fake.files.lock().unwrap()[&file.file_id],
        b"before\nafter\n"
    );
    stop.expect_clean_exit();
}

/// Makes `build.log` tracked, with other content than the ignored file's.
fn track_build_log(entries: &mut Vec<TreeEntry>) {
    entries.push(TreeEntry {
        name: "build.log".to_owned(),
        kind: Some(Kind::File(FileEntry {
            file_id: b"f1".to_vec(),
            executable: false,
            size: Some(5),
        })),
    });
}

/// Takes the rule away that ignores `build.log`.
fn drop_ignore_rules(entries: &mut Vec<TreeEntry>) {
    entries.retain(|entry| entry.name != ".gitignore");
}

/// `build.log` is ignored, and a checkout goes to a tree that tracks it with
/// other content. The mount goes on showing the user's bytes: a change that no
/// write announced. A stop has it snapshotted.
#[test]
fn a_stop_saves_an_ignored_file_the_new_tree_tracks() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    stop.check_out_over_ignored(b"tracks", track_build_log);
    send_signal(&stop.child, libc::SIGTERM);
    let published = stop.expect_published(b"tracks", "build.log", b"precious\n");
    let trees = &stop.daemon.fake.trees;
    trees.lock().unwrap().insert(b"next".to_vec(), published);
    stop.expect_after_restart(b"next", "build.log", b"precious\n");
}

/// The same for a file that the new tree no longer ignores.
#[test]
fn a_stop_saves_a_file_no_longer_ignored() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    stop.check_out_over_ignored(b"norules", drop_ignore_rules);
    send_signal(&stop.child, libc::SIGTERM);
    let published = stop.expect_published(b"norules", "build.log", b"precious\n");
    let trees = &stop.daemon.fake.trees;
    trees.lock().unwrap().insert(b"next".to_vec(), published);
    stop.expect_after_restart(b"next", "build.log", b"precious\n");
}

/// What a stop says when no snapshot could tell whether a checkout made a
/// change of an ignored file.
const UNCHECKED: &str = "ignored files could not be checked";

/// A jj-daemon that does not take such a change in time: the stop says so, and
/// that the file stays in place, which it does. Returns the stop's stderr.
fn an_ignored_file_made_a_change_is_told(
    to: &[u8],
    edit: impl FnOnce(&mut Vec<TreeEntry>),
) -> String {
    let mut stop = Stopping::start_waiting("1");
    stop.check_out_over_ignored(to, edit);
    send_signal(&stop.child, libc::SIGTERM);
    wait_stopping_notice(&stop.runtime, &mut stop.session);
    let status = wait_for_exit(&mut stop.child, AT_ONCE);
    assert_left_changes(status, &mut stop.child);
    let stderr = stderr_of(&mut stop.child);
    stop.expect_after_restart(to, "build.log", b"precious\n");
    stderr
}

#[test]
fn a_stop_tells_of_an_ignored_file_the_new_tree_tracks() {
    if can_mount() {
        // The checkout knows this one for a change.
        let stderr = an_ignored_file_made_a_change_is_told(b"tracks", track_build_log);
        assert!(stderr.contains("unmounting with 1 change "), "{stderr}");
        assert_says_that_it_stays(&stderr);
    }
}

#[test]
fn a_stop_tells_of_a_file_no_longer_ignored() {
    if can_mount() {
        // Whether this one is a change takes a snapshot to find out.
        let stderr = an_ignored_file_made_a_change_is_told(b"norules", drop_ignore_rules);
        assert_eq!(stderr.matches(UNCHECKED).count(), 1, "{stderr}");
        assert!(!stderr.contains("lost-"), "{stderr}");
    }
}

/// The checkout that the stop itself waits for makes the ignored file a
/// change: the wait goes on for it, and tells jj-daemon.
#[test]
fn a_stop_saves_what_its_own_checkout_made_a_change() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    fs::write(stop.mount().join("build.log"), "precious\n").unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    wait_stopping_notice(&stop.runtime, &mut stop.session);
    let result = take_snapshot(&stop.runtime, &mut stop.session, 1, &["fresh.txt"]);
    // What jj-daemon merges with the snapshot has no `.gitignore`.
    {
        let mut trees = stop.daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"root".to_vec()].clone();
        drop_ignore_rules(&mut entries);
        trees.insert(b"norules".to_vec(), entries);
    }
    check_out_snapshot(
        &stop.runtime,
        &mut stop.session,
        &stop.daemon,
        &result,
        2,
        b"norules",
        b"committed",
    );
    stop.expect_published(b"committed", "build.log", b"precious\n");
}

/// `fusermount3 -uz` with a handle open: the wait finds nothing to snapshot,
/// then the handle writes.
#[test]
fn an_unmount_from_outside_saves_a_later_write_through_an_open_handle() {
    use std::io::Write as _;
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    stop.commit_log();
    let mut handle = fs::OpenOptions::new()
        .append(true)
        .open(stop.mount().join("log.txt"))
        .unwrap();
    stop.unmount_from_outside();
    let writer = std::thread::spawn(move || {
        // After the 500 ms poll that sees the unmount.
        std::thread::sleep(Duration::from_millis(1500));
        handle.write_all(b"after\n").unwrap();
    });
    stop.expect_published(b"committed", "log.txt", b"before\nafter\n");
    writer.join().unwrap();
}

/// A shared mapping: its pages reach jjfsd only when the kernel writes them
/// back, at the latest when the process ends.
#[test]
fn an_unmount_from_outside_saves_a_dirty_mapping() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    stop.commit_log();
    let script = [
        "import mmap, os, sys, time",
        "f = open(sys.argv[1], 'r+b')",
        "m = mmap.mmap(f.fileno(), 0)",
        "f.close()",
        "m[0:6] = b'mapped'",
        "print('ready', flush=True)",
        "time.sleep(1.5)",
        "m[0:6] = b'MAPPED'",
        "os._exit(0)",
    ]
    .join("\n");
    let mut python = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(stop.mount().join("log.txt"))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = [0; 6];
    std::io::Read::read_exact(python.stdout.as_mut().unwrap(), &mut ready).unwrap();
    stop.unmount_from_outside();
    stop.expect_published(b"committed", "log.txt", b"MAPPED\n");
    assert!(python.wait().unwrap().success());
}

/// The write comes when the whole `--shutdown-wait` is over: what is written
/// after the session's end gets a wait of its own.
#[test]
fn an_unmount_from_outside_saves_a_write_after_the_whole_wait() {
    use std::io::Write as _;
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    stop.commit_log();
    let mut handle = fs::OpenOptions::new()
        .append(true)
        .open(stop.mount().join("log.txt"))
        .unwrap();
    stop.unmount_from_outside();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(4));
        handle.write_all(b"after\n").unwrap();
    });
    let published = serve_until_gone(&stop.runtime, &mut stop.session, &stop.daemon, b"committed");
    writer.join().unwrap();
    let status = wait_for_exit(&mut stop.child, AT_ONCE);
    let stderr = stderr_of(&mut stop.child);
    let got = published_bytes(&stop.daemon, &published, "log.txt");
    // A machine too busy for the 1 s wait may leave it behind, but not
    // without a word.
    if got.as_deref() == Some(b"before\nafter\n") {
        assert!(status.success(), "{status}; stderr:\n{stderr}");
    } else {
        assert_eq!(status.code(), Some(EXIT_CHANGES_LEFT), "{stderr}");
        assert!(stderr.contains("lost-"), "{stderr}");
    }
}

/// jj-daemon snapshots such a file, but its checkout never comes: the stop
/// counts the change and says that the file stays in place, which it does.
#[test]
fn a_stop_counts_a_file_no_longer_ignored_that_was_not_checked_out() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    stop.check_out_over_ignored(b"norules", drop_ignore_rules);
    take_snapshot(&stop.runtime, &mut stop.session, 7, &["build.log"]);
    let stderr = stop.expect_changes_left(AT_ONCE).1;
    assert!(stderr.contains("unmounting with 1 change "), "{stderr}");
    assert_says_that_it_stays(&stderr);
    assert!(!stderr.contains(UNCHECKED), "{stderr}");
    stop.expect_after_restart(b"norules", "build.log", b"precious\n");
}

impl Stopping {
    /// Has the tree `newrules` checked out over the ignored `build.log`: its
    /// `.gitignore` holds `rules`, which jjfsd has not read.
    fn check_out_new_rules(&mut self, rules: &str) {
        self.daemon
            .fake
            .files
            .lock()
            .unwrap()
            .insert(b"rules2".to_vec(), rules.as_bytes().to_vec());
        let size = rules.len() as u64;
        self.check_out_over_ignored(b"newrules", |entries| {
            entries.retain(|entry| entry.name != ".gitignore");
            entries.push(TreeEntry {
                name: ".gitignore".to_owned(),
                kind: Some(Kind::File(FileEntry {
                    file_id: b"rules2".to_vec(),
                    executable: false,
                    size: Some(size),
                })),
            });
        });
    }

    /// jj-daemon asks for a snapshot, and nobody looks at the answer.
    fn request_snapshot(&self, request_id: u64) {
        use jjfsd_proto::v1alpha::ControlFromDaemon;
        use jjfsd_proto::v1alpha::SnapshotRequest;
        use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
        self.session.send(ControlFromDaemon {
            msg: Some(ToJjfsd::SnapshotRequest(SnapshotRequest {
                request_id,
                workspace: ws_ref(),
            })),
            ..Default::default()
        });
    }

    /// Waits until jjfsd asked for the content of the rule file more often than
    /// `before`: the snapshot that needs it runs, and holds the store.
    fn wait_rules_asked(&self, before: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.rules_asked() <= before {
            assert!(Instant::now() < deadline, "no snapshot asks for the rules");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn rules_asked(&self) -> usize {
        let seen = self.daemon.fake.seen.lock().unwrap();
        let asks = |call: &&String| call.starts_with("read_file ") && call.ends_with(" .gitignore");
        seen.iter().filter(asks).count()
    }

    /// Stops jjfsd, which must leave changes behind within `limit`. Returns how
    /// long it took and its stderr.
    fn expect_changes_left(&mut self, limit: Duration) -> (Duration, String) {
        let started = Instant::now();
        send_signal(&self.child, libc::SIGTERM);
        self.expect_changes_left_since(started, limit)
    }

    fn expect_changes_left_since(
        &mut self,
        started: Instant,
        limit: Duration,
    ) -> (Duration, String) {
        let status = wait_for_exit(&mut self.child, limit);
        let took = started.elapsed();
        let stderr = stderr_of(&mut self.child);
        eprintln!("exit after {took:?}: {status}; stderr:\n{stderr}");
        assert_eq!(status.code(), Some(EXIT_CHANGES_LEFT), "{stderr}");
        (took, stderr)
    }

    /// Makes `other.log` a second name of the ignored `build.log`, and checks
    /// out rules that ignore only `other.log`.
    fn check_out_half_ignored_link(&mut self) {
        let mount = self.mount();
        fs::write(mount.join("build.log"), "precious\n").unwrap();
        fs::hard_link(mount.join("build.log"), mount.join("other.log")).unwrap();
        self.check_out_new_rules("other.log\n");
    }
}

/// The new tree's rules no longer ignore `build.log`, but no snapshot during
/// the stop can read them: the stop asks once, waits, and says what it does not
/// know.
#[test]
fn a_stop_that_cannot_read_the_new_rules_says_so() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("2");
    stop.check_out_new_rules("*.tmp\n");
    *stop.daemon.fake.read_file_status.lock().unwrap() = Some(tonic::Code::Unavailable);
    let started = Instant::now();
    send_signal(&stop.child, libc::SIGTERM);
    wait_stopping_notice(&stop.runtime, &mut stop.session);
    take_snapshot(&stop.runtime, &mut stop.session, 7, &[]);
    let (took, stderr) = stop.expect_changes_left_since(started, AT_ONCE);
    assert!(took >= Duration::from_secs(2), "{took:?}");
    assert_eq!(stderr.matches(UNCHECKED).count(), 1, "{stderr}");
    // No second notice: another snapshot would not have done better.
    while let Some(message) = stop
        .runtime
        .block_on(async { stop.session.from_client.recv().await })
    {
        use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
        assert!(
            !matches!(message.msg, Some(Msg::WorkspaceDirty(_))),
            "asked for a second snapshot: {message:?}"
        );
    }
    *stop.daemon.fake.read_file_status.lock().unwrap() = None;
    stop.expect_after_restart(b"newrules", "build.log", b"precious\n");
}

/// The same without a jj-daemon: there is nothing to wait for.
#[test]
fn a_stop_without_jj_daemon_tells_of_unchecked_files() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("60");
    stop.check_out_new_rules("*.tmp\n");
    stop.daemon.stop();
    std::thread::sleep(Duration::from_secs(1));
    let (took, stderr) = stop.expect_changes_left(AT_ONCE);
    assert!(took < Duration::from_secs(20), "{took:?}");
    assert!(stderr.contains(UNCHECKED), "{stderr}");
}

/// A snapshot could not read the new rules and reported nothing. By the time of
/// the stop they can be read: it asks for another look instead of trusting
/// that.
#[test]
fn a_stop_looks_again_after_a_snapshot_in_doubt() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    stop.check_out_new_rules("*.tmp\n");
    *stop.daemon.fake.read_file_status.lock().unwrap() = Some(tonic::Code::Unavailable);
    take_snapshot(&stop.runtime, &mut stop.session, 7, &[]);
    *stop.daemon.fake.read_file_status.lock().unwrap() = None;
    send_signal(&stop.child, libc::SIGTERM);
    stop.expect_published(b"newrules", "build.log", b"precious\n");
}

/// jj-daemon takes 5 s to send the rules that a snapshot needs. The stop must
/// not take a snapshot that still looks for "nothing left".
fn stop_during_a_slow_snapshot(
    wait: &str,
    meanwhile: impl FnOnce(&mut Stopping),
) -> (Duration, String) {
    let mut stop = Stopping::start_waiting(wait);
    stop.check_out_new_rules("*.tmp\n");
    *stop.daemon.fake.read_delay.lock().unwrap() = Duration::from_secs(5);
    let before = stop.rules_asked();
    stop.request_snapshot(7);
    stop.wait_rules_asked(before);
    let started = Instant::now();
    send_signal(&stop.child, libc::SIGTERM);
    meanwhile(&mut stop);
    stop.expect_changes_left_since(started, AT_ONCE)
}

#[test]
fn a_snapshot_cut_by_the_deadline_is_not_nothing() {
    if can_mount() {
        let (_, stderr) = stop_during_a_slow_snapshot("1", |_| {});
        assert!(stderr.contains(UNCHECKED), "{stderr}");
    }
}

#[test]
fn a_snapshot_cut_by_a_second_signal_is_not_nothing() {
    if can_mount() {
        let (_, stderr) = stop_during_a_slow_snapshot("30", |stop| {
            std::thread::sleep(Duration::from_millis(700));
            assert_still_running(&mut stop.child, "before the second signal");
            send_signal(&stop.child, libc::SIGTERM);
        });
        assert!(stderr.contains(UNCHECKED), "{stderr}");
    }
}

#[test]
fn jj_daemon_killed_during_a_snapshot_is_not_nothing() {
    if can_mount() {
        let (_, stderr) = stop_during_a_slow_snapshot("30", |stop| {
            std::thread::sleep(Duration::from_millis(700));
            stop.daemon.stop();
        });
        assert!(stderr.contains(UNCHECKED), "{stderr}");
    }
}

/// The bound of a stop with `--shutdown-wait 1` whose first wait gives up (see
/// `run` in jjfsd-legacy's `main.rs`): 3 times 1 s, and 24.2 s if each report
/// takes 1 s. The 5 s more a report may take when only the disk holds its count
/// up do not count: these counts write to a quiet disk.
const STOP_BOUND: Duration = Duration::from_millis(27_200);

/// jj-daemon hangs in the `ReadFile` of the new rules, which each of 6 ignored
/// files needs. With `snapshot`, one that jj-daemon asked for before it froze
/// holds the store meanwhile; with `busy`, a process uses the mount.
fn stop_with_frozen_rules(snapshot: bool, busy: bool) {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    for index in 0..5 {
        fs::write(stop.mount().join(format!("f{index}.log")), "x").unwrap();
    }
    stop.check_out_new_rules("*.tmp\n");
    *stop.daemon.fake.read_stall_after.lock().unwrap() = Some(0);
    if snapshot {
        let before = stop.rules_asked();
        stop.request_snapshot(7);
        stop.wait_rules_asked(before);
    }
    let started = Instant::now();
    send_signal(&stop.child, libc::SIGTERM);
    let user = busy.then(|| {
        let mount = stop.mount();
        std::thread::sleep(Duration::from_millis(300));
        std::thread::spawn(move || {
            let begun = Instant::now();
            let _ = fs::metadata(mount.join("not-looked-up-yet"));
            begun.elapsed()
        })
    });
    let (took, stderr) = stop.expect_changes_left_since(started, Duration::from_secs(120));
    if let Some(user) = user {
        eprintln!("the stat took {:?}", user.join().unwrap());
    }
    assert!(stderr.contains(UNCHECKED), "{stderr}");
    // Nothing is running that could hold the store, so nothing is waited for
    // but the wait itself.
    let bound = if snapshot {
        STOP_BOUND
    } else {
        Duration::from_secs(12)
    };
    assert!(took < bound, "{took:?}");
}

#[test]
fn a_stop_with_a_frozen_jj_daemon_is_bounded() {
    stop_with_frozen_rules(false, false);
}

#[test]
fn a_stop_with_a_frozen_jj_daemon_and_a_busy_mount_is_bounded() {
    stop_with_frozen_rules(false, true);
}

#[test]
fn a_stop_during_a_frozen_snapshot_is_bounded() {
    stop_with_frozen_rules(true, false);
}

#[test]
fn a_stop_during_a_frozen_snapshot_with_a_busy_mount_is_bounded() {
    stop_with_frozen_rules(true, true);
}

/// `build.log` and `other.log` are one ignored file, and the new rules ignore
/// only `other.log`. Nothing snapshots: both names are there after a restart.
#[test]
fn a_link_no_longer_ignored_is_told_and_kept() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    stop.check_out_half_ignored_link();
    let (_, stderr) = stop.expect_changes_left(AT_ONCE);
    assert!(stderr.contains(UNCHECKED), "{stderr}");
    stop.expect_after_restart(b"newrules", "build.log", b"precious\n");
    stop.expect_after_restart(b"newrules", "other.log", b"precious\n");
}

/// The same, but a snapshot does look, and cannot make the copy that splits
/// the name off: the stop asks once, and tells.
#[test]
fn a_link_that_cannot_be_split_is_told() {
    use std::os::unix::fs::PermissionsExt as _;
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("2");
    stop.check_out_half_ignored_link();
    let staging = stop.dir.path().join("state/staging");
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o500)).unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    let started = Instant::now();
    serve_until_gone(&stop.runtime, &mut stop.session, &stop.daemon, b"newrules");
    let (_, stderr) = stop.expect_changes_left_since(started, AT_ONCE);
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(stderr.contains(UNCHECKED), "{stderr}");
    assert_eq!(stderr.matches("cannot split").count(), 1, "{stderr}");
}

/// A write that no snapshot took, and a file that may no longer be ignored: one
/// message tells of both.
#[test]
fn a_write_does_not_hide_a_file_no_longer_ignored() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    stop.check_out_over_ignored(b"norules", drop_ignore_rules);
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    let (_, stderr) = stop.expect_changes_left(AT_ONCE);
    assert!(stderr.contains("unmounting with 1 change "), "{stderr}");
    assert_eq!(stderr.matches(UNCHECKED).count(), 1, "{stderr}");
}

/// New files need the rules too, for the count of what the stop leaves: it does
/// not ask a frozen jj-daemon for them, once per file, with the store locked.
#[test]
fn a_stop_with_a_frozen_jj_daemon_and_new_files_is_bounded() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    stop.check_out_new_rules("*.tmp\n");
    *stop.daemon.fake.read_stall_after.lock().unwrap() = Some(0);
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    let started = Instant::now();
    send_signal(&stop.child, libc::SIGTERM);
    wait_stopping_notice(&stop.runtime, &mut stop.session);
    let _ = fs::metadata(stop.mount().join("not-looked-up-yet"));
    let (took, stderr) = stop.expect_changes_left_since(started, Duration::from_secs(120));
    assert!(took < Duration::from_secs(8), "{took:?}");
    assert!(stderr.contains("unmounting with 1 change "), "{stderr}");
}

/// A second signal ends the wait without a new count, and the count from before
/// a write says nothing about it.
#[test]
fn a_second_signal_does_not_hide_a_write_made_during_the_wait() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    stop.check_out_over_ignored(b"norules", drop_ignore_rules);
    let started = Instant::now();
    send_signal(&stop.child, libc::SIGTERM);
    wait_stopping_notice(&stop.runtime, &mut stop.session);
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    let (_, stderr) = stop.expect_changes_left_since(started, AT_ONCE);
    assert!(
        stderr.contains("with an unknown number of changes"),
        "{stderr}"
    );
}

/// A restart comes up with rules that no longer ignore `build.log`, and nothing
/// tells jj-daemon so before the stop does.
#[test]
fn a_stop_after_a_restart_saves_a_file_no_longer_ignored() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start();
    fs::write(stop.mount().join("build.log"), "precious\n").unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    let status = wait_for_exit(&mut stop.child, AT_ONCE);
    assert!(status.success(), "{status}");
    {
        let mut trees = stop.daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"root".to_vec()].clone();
        drop_ignore_rules(&mut entries);
        trees.insert(b"norules".to_vec(), entries);
    }
    stop.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = b"norules".to_vec();
    let state = stop.dir.path().join("state");
    let mount = stop.mount();
    let wait = ["--shutdown-wait", LONG_WAIT];
    stop.child = spawn_jjfsd_with(&stop.daemon.socket, &mount, &state, &wait);
    wait_until_served(&mut stop.child, &mount);
    stop.session = stop.runtime.block_on(stop.daemon.next_session());
    expect_attach(&stop.runtime, &mut stop.session, b"norules");
    send_signal(&stop.child, libc::SIGTERM);
    stop.expect_published(b"norules", "build.log", b"precious\n");
}

// ---- after the stop has given up, and the count's reads ----

fn calls(daemon: &Daemon, rpc: &str) -> usize {
    let seen = daemon.fake.seen.lock().unwrap();
    seen.iter().filter(|call| call.starts_with(rpc)).count()
}

/// Checks out `edit` of the root tree as `to`.
fn check_out(stop: &mut Stopping, to: &[u8], edit: impl FnOnce(&mut Vec<TreeEntry>)) {
    use jjfsd_proto::v1alpha::CheckoutRequest;
    use jjfsd_proto::v1alpha::ControlFromDaemon;
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    {
        let mut trees = stop.daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"root".to_vec()].clone();
        edit(&mut entries);
        trees.insert(to.to_vec(), entries);
    }
    stop.session.send(ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 50,
            workspace: ws_ref(),
            root_tree_id: to.to_vec(),
            keep_entries_after_gen: None,
            keep_paths: vec![],
        })),
        ..Default::default()
    });
    match next_answer(&stop.runtime, &mut stop.session) {
        Msg::CheckoutDone(_) => {}
        other => panic!("{other:?}"),
    }
}

/// New rules that nobody has read, keeping the unsnapshotted write.
fn check_out_rules_again(stop: &mut Stopping) {
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    let files = &stop.daemon.fake.files;
    files
        .lock()
        .unwrap()
        .insert(b"rules3".to_vec(), b"*.log\n#\n".to_vec());
    {
        let mut trees = stop.daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"root".to_vec()].clone();
        entries.retain(|entry| entry.name != ".gitignore");
        entries.push(TreeEntry {
            name: ".gitignore".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id: b"rules3".to_vec(),
                executable: false,
                size: Some(8),
            })),
        });
        trees.insert(b"again".to_vec(), entries);
    }
    stop.session.send(jjfsd_proto::v1alpha::ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(
            jjfsd_proto::v1alpha::CheckoutRequest {
                request_id: 70,
                workspace: ws_ref(),
                root_tree_id: b"again".to_vec(),
                keep_entries_after_gen: Some(0),
                keep_paths: vec![],
            },
        )),
        ..Default::default()
    });
    match next_answer(&stop.runtime, &mut stop.session) {
        Msg::CheckoutDone(_) => {}
        other => panic!("{other:?}"),
    }
}

/// New rules nobody read, with the directory `d` nobody read either.
fn check_out_with_d(stop: &mut Stopping) {
    use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    let files = &stop.daemon.fake.files;
    files
        .lock()
        .unwrap()
        .insert(b"rules4".to_vec(), b"*.log\n##\n".to_vec());
    {
        let mut trees = stop.daemon.fake.trees.lock().unwrap();
        let mut entries = trees[&b"withd".to_vec()].clone();
        entries.retain(|entry| entry.name != ".gitignore");
        entries.push(TreeEntry {
            name: ".gitignore".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id: b"rules4".to_vec(),
                executable: false,
                size: Some(9),
            })),
        });
        trees.insert(b"withd2".to_vec(), entries);
    }
    stop.session.send(jjfsd_proto::v1alpha::ControlFromDaemon {
        msg: Some(ToJjfsd::CheckoutRequest(
            jjfsd_proto::v1alpha::CheckoutRequest {
                request_id: 71,
                workspace: ws_ref(),
                root_tree_id: b"withd2".to_vec(),
                keep_entries_after_gen: Some(0),
                keep_paths: vec![],
            },
        )),
        ..Default::default()
    });
    match next_answer(&stop.runtime, &mut stop.session) {
        Msg::CheckoutDone(_) => {}
        other => panic!("{other:?}"),
    }
}

/// Answers every notice with a snapshot for `during`; returns how many notices
/// came and every path the snapshots listed.
fn snapshots_for(stop: &mut Stopping, during: Duration) -> (usize, Vec<String>) {
    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    let until = Instant::now() + during;
    let (mut notices, mut listed) = (0, vec![]);
    loop {
        let left = until.saturating_duration_since(Instant::now());
        let message = stop
            .runtime
            .block_on(async { tokio::time::timeout(left, stop.session.from_client.recv()).await });
        match message {
            Err(_) | Ok(None) => return (notices, listed),
            Ok(Some(message)) => match message.msg {
                Some(Msg::WorkspaceDirty(_)) => {
                    notices += 1;
                    assert!(notices < 500, "a storm");
                    stop.request_snapshot(1000 + notices as u64);
                }
                Some(Msg::SnapshotResult(result)) => {
                    listed.extend(result.entries.into_iter().map(|entry| entry.repo_path));
                }
                other => eprintln!("{other:?}"),
            },
        }
    }
}

/// The stop has given up, and a process still works in the mount and makes a
/// file whose name the (readable, not yet read) rules ignore: it is an ignored
/// file, in place after the restart.
#[test]
fn an_ignored_file_made_after_the_stop_gave_up_stays_in_place() {
    use std::os::fd::AsRawFd as _;
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    stop.check_out_new_rules("*.log\n");
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    check_out_rules_again(&mut stop);
    let dir = fs::File::open(stop.mount()).unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    let gone = Instant::now() + Duration::from_secs(20);
    while is_mounted(&stop.mount()) {
        assert!(Instant::now() < gone);
        std::thread::sleep(Duration::from_millis(20));
    }
    let inside = std::path::PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    fs::write(inside.join("late.log"), "late\n").unwrap();
    drop(dir);
    wait_for_exit(&mut stop.child, AT_ONCE);
    let state = stop.dir.path().join("state");
    stop.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = b"again".to_vec();
    let mut child = spawn_jjfsd_with(&stop.daemon.socket, &stop.mount(), &state, &[]);
    wait_until_served(&mut child, &stop.mount());
    assert_eq!(
        fs::read_to_string(stop.mount().join("late.log"))
            .ok()
            .as_deref(),
        Some("late\n"),
        "an ignored file stays in place"
    );
}

/// The stop has given up and a process still works in the mount: it reads what
/// jjfsd has not read yet, and an ignored file it makes is in no snapshot.
#[test]
fn an_ignored_file_made_after_the_stop_gave_up_is_in_no_snapshot() {
    use std::os::fd::AsRawFd as _;
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    stop.daemon.fake.trees.lock().unwrap().insert(
        b"dtree".to_vec(),
        vec![TreeEntry {
            name: "x.txt".to_owned(),
            kind: Some(Kind::File(FileEntry {
                file_id: b"f1".to_vec(),
                executable: false,
                size: Some(5),
            })),
        }],
    );
    check_out(&mut stop, b"withd", |entries| {
        entries.push(TreeEntry {
            name: "d".to_owned(),
            kind: Some(Kind::Tree(jjfsd_proto::v1alpha::TreeRef {
                tree_id: b"dtree".to_vec(),
            })),
        });
    });
    stop.check_out_new_rules("*.log\n#\n");
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    let dir = fs::File::open(stop.mount()).unwrap();
    check_out_with_d(&mut stop);
    send_signal(&stop.child, libc::SIGTERM);
    let gone = Instant::now() + Duration::from_secs(20);
    while is_mounted(&stop.mount()) {
        assert!(Instant::now() < gone);
        std::thread::sleep(Duration::from_millis(20));
    }
    let inside = std::path::PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    let read = fs::read(inside.join("d/x.txt"));
    fs::write(inside.join("secret.log"), "secret\n").unwrap();
    stop.request_snapshot(500);
    let (_, listed) = snapshots_for(&mut stop, Duration::from_secs(2));
    drop(dir);
    wait_for_exit(&mut stop.child, AT_ONCE);
    assert_eq!(read.unwrap(), b"hello");
    assert!(
        !listed.contains(&"secret.log".to_owned()),
        "an ignored file is in the snapshot"
    );
}

/// Clean files renamed to ignored names: a walk moves them into the overlay,
/// which needs their content. jjfsd holds the rules and the tree's listing
/// already, so the count can tell that the names are ignored, and must leave it
/// at that.
#[test]
fn a_stop_with_a_frozen_jj_daemon_and_renamed_files_is_bounded() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    check_out(&mut stop, b"many", |entries| {
        for index in 0..7 {
            entries.push(TreeEntry {
                name: format!("t{index}.txt"),
                kind: Some(Kind::File(FileEntry {
                    file_id: b"f1".to_vec(),
                    executable: false,
                    size: Some(5),
                })),
            });
        }
    });
    let mount = stop.mount();
    let hide = |index: usize| {
        fs::rename(
            mount.join(format!("t{index}.txt")),
            mount.join(format!("t{index}.log")),
        )
        .unwrap();
    };
    hide(6);
    take_snapshot(&stop.runtime, &mut stop.session, 1, &["t6.txt"]);
    for index in 0..6 {
        hide(index);
    }
    *stop.daemon.fake.read_stall_after.lock().unwrap() = Some(0);
    let before = calls(&stop.daemon, "read_file");
    let started = Instant::now();
    send_signal(&stop.child, libc::SIGTERM);
    let user = std::thread::spawn({
        let mount = mount.clone();
        move || {
            std::thread::sleep(Duration::from_millis(300));
            let begun = Instant::now();
            let _ = fs::metadata(mount.join("not-looked-up-yet"));
            begun.elapsed()
        }
    });
    let status = wait_for_exit(&mut stop.child, Duration::from_secs(280));
    let took = started.elapsed();
    let reads = calls(&stop.daemon, "read_file") - before;
    let stderr = stderr_of(&mut stop.child);
    eprintln!("exit after {took:?} {status}; ReadFile calls {reads}; {stderr}");
    eprintln!("the stat took {:?}", user.join().unwrap());
    assert_eq!(status.code(), Some(EXIT_CHANGES_LEFT));
    assert!(took < STOP_BOUND, "{took:?}");
    assert_eq!(reads, 0, "the count read from jj-daemon");
}

/// A snapshot that jj-daemon still asks for after the stop gave up needs rules
/// that nobody has read: it fails, once per request and without a notice that
/// would bring the next one, and what it would have reported is still there.
#[test]
fn a_snapshot_refused_after_the_stop_gave_up_loses_nothing() {
    use std::os::fd::AsRawFd as _;

    use jjfsd_proto::v1alpha::control_from_jjfsd::Msg;
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    stop.check_out_new_rules("*.log\n");
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    check_out_rules_again(&mut stop);
    let dir = fs::File::open(stop.mount()).unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    let gone = Instant::now() + Duration::from_secs(20);
    while is_mounted(&stop.mount()) {
        assert!(Instant::now() < gone);
        std::thread::sleep(Duration::from_millis(20));
    }
    let asked = stop.rules_asked();
    stop.request_snapshot(500);
    match next_answer(&stop.runtime, &mut stop.session) {
        // It holds nothing up while it reads, so it may. What follows is in
        // the tests of that binary.
        Msg::SnapshotResult(result) if SHOWS_CHANGES => {
            let listed: Vec<_> = result.entries.iter().map(|e| &*e.repo_path).collect();
            assert_eq!(listed, ["fresh.txt"]);
            return;
        }
        Msg::Error(error) => assert_eq!(error.request_id, 500, "{error:?}"),
        other => panic!("{other:?}"),
    }
    // Every notice from before is taken by now: the next failure brings none.
    stop.request_snapshot(501);
    let next = stop.runtime.block_on(stop.session.next()).msg;
    assert!(matches!(next, Some(Msg::Error(_))), "{next:?}");
    let (notices, listed) = snapshots_for(&mut stop, Duration::from_secs(1));
    assert_eq!((notices, listed), (0, vec![]));
    assert_eq!(stop.rules_asked(), asked, "a refused read was made");
    // The refusal is the snapshot's alone.
    let inside = std::path::PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    fs::write(inside.join("late.txt"), "late\n").unwrap();
    assert_eq!(stop.rules_asked(), asked + 1);
    drop(dir);
    let status = wait_for_exit(&mut stop.child, AT_ONCE);
    let stderr = stderr_of(&mut stop.child);
    assert_eq!(status.code(), Some(EXIT_CHANGES_LEFT), "{stderr}");
    let staging = stop.dir.path().join("state/staging");
    let mut kept: Vec<_> = names_in(&staging)
        .into_iter()
        .map(|name| fs::read_to_string(staging.join(name)).unwrap())
        .collect();
    kept.sort();
    assert_eq!(kept, ["fresh\n", "late\n"]);
    stop.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = b"again".to_vec();
    let state = stop.dir.path().join("state");
    let mut child = spawn_jjfsd_with(&stop.daemon.socket, &stop.mount(), &state, &[]);
    wait_until_served(&mut child, &stop.mount());
    assert_eq!(
        fs::read(stop.mount().join("build.log")).unwrap(),
        b"precious\n"
    );
}

/// Waits until the stop has given up and detached the mount, which a process
/// still uses through `dir`. Returns a path into it.
fn detached(stop: &Stopping, dir: &fs::File) -> std::path::PathBuf {
    use std::os::fd::AsRawFd as _;
    let gone = Instant::now() + Duration::from_secs(20);
    while is_mounted(&stop.mount()) {
        assert!(Instant::now() < gone, "still mounted");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::path::PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()))
}

/// The stop gave up and said what is left: ignored files that nobody could
/// check, or also a change. A process that still used the mount then writes:
/// that is told too, and the manifest has its path. Without such a write
/// nothing is said twice.
#[test]
fn a_write_after_the_stop_gave_up_is_told_and_in_the_manifest() {
    if !can_mount() {
        return;
    }
    for change_before in [false, true] {
        for late in [false, true] {
            let what = format!("change before {change_before}, late {late}");
            let mut stop = Stopping::start_waiting("1");
            stop.check_out_new_rules("*.tmp\n");
            if change_before {
                fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
            }
            let dir = fs::File::open(stop.mount()).unwrap();
            let started = Instant::now();
            send_signal(&stop.child, libc::SIGTERM);
            let inside = detached(&stop, &dir);
            if late {
                fs::write(inside.join("late.txt"), "late\n").unwrap();
            }
            drop(dir);
            let (_, stderr) = stop.expect_changes_left_since(started, AT_ONCE);
            let told = stderr.matches("unmounting").count();
            assert_eq!(told, 1 + usize::from(late), "{what}: {stderr}");
            let left = usize::from(change_before) + usize::from(late);
            if left > 0 {
                let changes = if left == 1 { "change " } else { "changes " };
                let count = format!("unmounting with {left} {changes}");
                assert!(stderr.contains(&count), "{what}: {stderr}");
            }
            let manifest = fs::read_to_string(stop.dir.path().join("state/manifest"));
            let manifest = manifest.unwrap_or_default();
            assert_eq!(manifest.contains("\tlate.txt"), late, "{what}: {manifest}");
            assert_eq!(
                manifest.contains("\tfresh.txt"),
                change_before,
                "{what}: {manifest}"
            );
        }
    }
}

/// The stop gave up, and a snapshot was asked for all the same. A process that
/// still used the mount writes after that. The next start has both changes and
/// what was ignored.
#[test]
fn a_write_after_the_stop_gave_up_is_there_after_the_next_start() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    stop.check_out_new_rules("*.log\n");
    fs::write(stop.mount().join("fresh.txt"), "fresh\n").unwrap();
    check_out_rules_again(&mut stop);
    let dir = fs::File::open(stop.mount()).unwrap();
    let started = Instant::now();
    send_signal(&stop.child, libc::SIGTERM);
    let inside = detached(&stop, &dir);
    stop.request_snapshot(500);
    // Whether it can still tell is up to the binary.
    next_answer(&stop.runtime, &mut stop.session);
    fs::write(inside.join("late.txt"), "late\n").unwrap();
    fs::write(inside.join("fresh.txt"), "fresh again\n").unwrap();
    drop(dir);
    let (_, stderr) = stop.expect_changes_left_since(started, AT_ONCE);
    let state = stop.dir.path().join("state");
    let left = bytes_left(&state);
    for bytes in ["fresh again\n", "late\n"] {
        assert!(left.iter().any(|it| it == bytes), "{left:?}: {stderr}");
    }
    stop.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = b"again".to_vec();
    let mut child = spawn_jjfsd_with(&stop.daemon.socket, &stop.mount(), &state, &[]);
    wait_until_served(&mut child, &stop.mount());
    let read = |name: &str| fs::read_to_string(stop.mount().join(name)).ok();
    assert_eq!(read("build.log").as_deref(), Some("precious\n"));
    let shown = [read("fresh.txt"), read("late.txt")];
    let shown = shown.each_ref().map(Option::as_deref);
    if SHOWS_CHANGES {
        assert_eq!(shown, [Some("fresh again\n"), Some("late\n")]);
    } else {
        assert_eq!(shown, [None, None]);
    }
}

/// The first wait found nothing left. A process still uses the detached mount
/// and hides six committed files, whose content the snapshot that jj-daemon
/// asks for then needs. jj-daemon hangs in the first of these reads: the end
/// of the mount, which needs the store that the snapshot holds, must not wait
/// for a deadline per file.
#[test]
fn a_frozen_snapshot_after_a_settled_wait_does_not_hold_the_unmount_per_file() {
    if !can_mount() {
        return;
    }
    let mut stop = Stopping::start_waiting("1");
    check_out(&mut stop, b"many", |entries| {
        for index in 0..6 {
            entries.push(TreeEntry {
                name: format!("t{index}.txt"),
                kind: Some(Kind::File(FileEntry {
                    file_id: b"f1".to_vec(),
                    executable: false,
                    size: Some(5),
                })),
            });
        }
    });
    let dir = fs::File::open(stop.mount()).unwrap();
    send_signal(&stop.child, libc::SIGTERM);
    let inside = detached(&stop, &dir);
    for index in 0..6 {
        fs::rename(
            inside.join(format!("t{index}.txt")),
            inside.join(format!("t{index}.log")),
        )
        .unwrap();
    }
    *stop.daemon.fake.read_stall_after.lock().unwrap() = Some(0);
    let before = calls(&stop.daemon, "read_file");
    stop.request_snapshot(500);
    let asked = Instant::now() + Duration::from_secs(10);
    while calls(&stop.daemon, "read_file") == before {
        assert!(Instant::now() < asked, "the snapshot reads nothing");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The last call of that process: it needs the store too.
    let started = Instant::now();
    let _ = fs::metadata(inside.join("not-looked-up-yet"));
    eprintln!("the stat took {:?}", started.elapsed());
    drop(dir);
    let (took, stderr) = stop.expect_changes_left_since(started, Duration::from_secs(120));
    // Two deadlines of 10 s at most, then the second wait: 3 times 1 s, and
    // 14.2 s, as no snapshot is left that could hold the store.
    assert!(took < Duration::from_millis(37_200), "{took:?}");
    assert!(stderr.contains("unmounting with "), "{stderr}");
}
