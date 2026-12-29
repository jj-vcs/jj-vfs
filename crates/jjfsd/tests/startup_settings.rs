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

//! The `jjfsd` binary and jj-daemon's `Settings`: no mount before they
//! arrive, an error and no mount when they cannot, and a mount that keeps its
//! writes when a re-attach fails to bring them. The mount tests are skipped
//! (with a notice) when FUSE is unavailable, unless `JJ_VFS_REQUIRE_E2E=1`.

#[path = "grpc_common/mod.rs"]
mod grpc_common;
#[path = "jjfsd_guard/mod.rs"]
mod jjfsd_guard;

use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use grpc_common::Daemon;
use grpc_common::SettingsReply;
use jjfsd::settings::JJ_LIB_VERSION;
use jjfsd_guard::Jjfsd;
use jjfsd_guard::can_mount;
use jjfsd_proto::v1alpha::FileEntry;
use jjfsd_proto::v1alpha::TreeEntry;
use jjfsd_proto::v1alpha::WorkspaceInfo;
use jjfsd_proto::v1alpha::WorkspaceRef;
use jjfsd_proto::v1alpha::tree_entry::Kind;

/// The binary under test. The crate of the other one runs this file, too, and
/// then it is that one, as a writable mount.
fn jjfsd() -> Command {
    let ours = option_env!("CARGO_BIN_EXE_jjfsd");
    let other = option_env!("CARGO_BIN_EXE_jjfsd-core-vfs");
    match (ours, other) {
        (Some(ours), _) => Command::new(ours),
        (None, Some(other)) => {
            let mut command = Command::new(other);
            command.arg("--writable");
            command
        }
        (None, None) => panic!("cargo builds one of the two"),
    }
}

/// What the binary under test says of a stop with unsaved changes: the default
/// jjfsd moves them to `lost-*`, and the other one shows them again.
const AFTER_A_STOP: &str = if option_env!("CARGO_BIN_EXE_jjfsd").is_some() {
    "Stopping jjfsd before that snapshot moves the unsaved changes to lost-*"
} else {
    "Stopping jjfsd before that snapshot leaves them behind: the next start shows new and edited \
     files again, but renames and deletions of files that jj has may be undone"
};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// A fake jj-daemon that serves `repo/ws` with one file, `a.txt`.
fn start_daemon(runtime: &tokio::runtime::Runtime) -> Daemon {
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
            .args(["--shutdown-wait", "0"])
            .stdin(Stdio::null())
            .stderr(Stdio::piped()),
        mount,
    )
}

fn is_mounted(mount: &Path) -> bool {
    let canonical = fs::canonicalize(mount).unwrap();
    fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .lines()
        .any(|line| line.split(' ').nth(4) == canonical.to_str())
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

fn stderr_of(child: &mut Child) -> String {
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    stderr
}

fn assert_still_running(child: &mut Child, what: &str) {
    if let Some(status) = child.try_wait().unwrap() {
        panic!("jjfsd exited {what}: {status}\n{}", stderr_of(child));
    }
}

fn is_empty_dir(dir: &Path) -> bool {
    fs::read_dir(dir).unwrap().next().is_none()
}

fn wait_until_served(child: &mut Child, mount: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(content) = fs::read(mount.join("a.txt")) {
            assert_eq!(content, b"hello");
            return;
        }
        assert_still_running(child, "before serving");
        assert!(Instant::now() < deadline, "jjfsd did not mount in time");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts jjfsd against a daemon that answers the first attach with `reply`,
/// expects it to exit with an error that contains each of `wanted`, and no
/// mount to have existed.
fn startup_fails(reply: SettingsReply, wanted: &[&str]) {
    let runtime = runtime();
    let daemon = start_daemon(&runtime);
    daemon
        .fake
        .settings_replies
        .lock()
        .unwrap()
        .push_back(reply);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &dir.path().join("state"));
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    let stderr = stderr_of(&mut child);
    assert_eq!(status.code(), Some(1), "{stderr}");
    for wanted in wanted {
        assert!(stderr.contains(wanted), "{wanted:?} not in: {stderr}");
    }
    assert!(!is_mounted(&mount));
    assert!(is_empty_dir(&mount));
}

#[test]
fn a_jj_daemon_that_cannot_be_reached_at_startup_ends_in_an_error_with_no_mount() {
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let mut child = spawn_jjfsd(&dir.path().join("none.sock"), &mount, &dir.path().join("s"));
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    let stderr = stderr_of(&mut child);
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("jjfsd:"), "{stderr}");
    assert!(!is_mounted(&mount));
    assert!(is_empty_dir(&mount));
}

#[test]
fn a_jj_daemon_that_goes_away_before_the_control_stream_ends_startup_in_an_error() {
    // Hello and ListWorkspaces work; the Control stream cannot be opened.
    let runtime = runtime();
    let daemon = start_daemon(&runtime);
    *daemon.fake.control_fail.lock().unwrap() = Some(tonic::Code::Unavailable);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &dir.path().join("state"));
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    let stderr = stderr_of(&mut child);
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(!is_mounted(&mount));
    assert!(is_empty_dir(&mount));
}

#[test]
fn settings_that_never_arrive_end_startup_naming_the_message_and_the_timeout() {
    startup_fails(SettingsReply::Never, &["Settings", "3s"]);
}

#[test]
fn settings_of_another_jj_lib_version_end_startup_naming_both_versions() {
    startup_fails(
        SettingsReply::version("0.0.1"),
        &[
            "0.0.1",
            JJ_LIB_VERSION,
            "Upgrade jj-daemon and jjfsd together and restart them together",
        ],
    );
}

#[test]
fn a_first_message_other_than_settings_ends_startup_with_a_protocol_error() {
    startup_fails(
        SettingsReply::SnapshotFirst,
        &["protocol error", "Settings"],
    );
}

#[test]
fn nothing_is_mounted_until_the_settings_have_arrived() {
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    daemon
        .fake
        .settings_replies
        .lock()
        .unwrap()
        .push_back(SettingsReply::Held(release.clone()));
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &dir.path().join("state"));
    // The attach is in, and the settings are held back until `release`, so
    // nothing may be served yet, however slow the machine. 800 ms leaves
    // jjfsd's 3 s wait for the settings well clear.
    let _session = runtime.block_on(daemon.next_session());
    std::thread::sleep(Duration::from_millis(800));
    assert_still_running(&mut child, "while waiting for the settings");
    assert!(!is_mounted(&mount), "mounted before the settings arrived");
    assert!(is_empty_dir(&mount));
    // Once they arrive, it mounts and serves.
    release.notify_one();
    wait_until_served(&mut child, &mount);
    assert!(is_mounted(&mount));
    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    assert!(wait_for_exit(&mut child, Duration::from_secs(15)).success());
    assert!(!is_mounted(&mount));
}

#[test]
fn a_signal_before_the_settings_arrive_stops_the_start_with_nothing_mounted() {
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    daemon
        .fake
        .settings_replies
        .lock()
        .unwrap()
        .push_back(SettingsReply::Never);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &dir.path().join("state"));
    let _session = runtime.block_on(daemon.next_session());
    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let status = wait_for_exit(&mut child, Duration::from_secs(2));
    assert!(status.success(), "{status}: {}", stderr_of(&mut child));
    assert!(!is_mounted(&mount));
}

/// The state a mount must be in after a failed re-attach.
#[derive(Clone, Copy)]
enum MountAfter {
    Writable,
    ReadOnly,
}

/// A mount that holds a write no snapshot has seen, jj-daemon gone, and then
/// back with `reply` to the next attach: the mount and the write stay.
///
/// `after` says what state the mount is left in. After a settings timeout it
/// stays `Writable`. After a re-attach jj-daemon refuses for good (another
/// jj-lib) it is `ReadOnly`: it must refuse new writes with EROFS, and keep
/// reading the unsaved one.
fn a_failed_reattach_with_unsaved_writes_keeps_the_mount(
    reply: SettingsReply,
    wanted: &[&str],
    after: MountAfter,
) {
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &dir.path().join("state"));
    wait_until_served(&mut child, &mount);
    let session = runtime.block_on(daemon.next_session());
    fs::write(mount.join("keep.txt"), "not snapshotted\n").unwrap();

    daemon
        .fake
        .settings_replies
        .lock()
        .unwrap()
        .push_back(reply);
    session.break_stream();
    // The re-attach reaches jj-daemon, which does not send good settings. The
    // wait for them (3 s) and the retry after it must not unmount.
    let _second = runtime.block_on(daemon.next_session());
    std::thread::sleep(Duration::from_secs(4));
    assert_still_running(&mut child, "after the re-attach brought no good settings");
    assert!(is_mounted(&mount));
    assert_eq!(
        fs::read_to_string(mount.join("keep.txt")).unwrap(),
        "not snapshotted\n"
    );
    if matches!(after, MountAfter::ReadOnly) {
        let error = fs::write(mount.join("more.txt"), "written meanwhile\n").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EROFS), "{error}");
        assert!(!mount.join("more.txt").exists());
        let error = fs::remove_file(mount.join("keep.txt")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EROFS), "{error}");
        assert_eq!(
            fs::read_to_string(mount.join("keep.txt")).unwrap(),
            "not snapshotted\n"
        );
    } else {
        // Files can still be created.
        fs::write(mount.join("more.txt"), "written meanwhile\n").unwrap();
    }

    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    // The stop left the unsnapshotted writes behind and said so.
    let stderr = stderr_of(&mut child);
    assert_eq!(status.code(), Some(3), "{stderr}");
    for wanted in wanted {
        assert!(stderr.contains(wanted), "{wanted:?} not in: {stderr}");
    }
}

#[test]
fn a_settings_timeout_on_reattach_with_unsaved_writes_keeps_the_mount_writable() {
    // A timeout is an outage like any other: logged at warn level, which is off
    // by default, so nothing is expected on stderr.
    a_failed_reattach_with_unsaved_writes_keeps_the_mount(
        SettingsReply::Never,
        &[],
        MountAfter::Writable,
    );
}

#[test]
fn a_version_mismatch_on_reattach_with_unsaved_writes_keeps_the_mount_read_only() {
    a_failed_reattach_with_unsaved_writes_keeps_the_mount(
        SettingsReply::version("0.0.1"),
        &[
            "0.0.1",
            JJ_LIB_VERSION,
            "cannot be synced",
            "read-only",
            "1 unsaved change",
            "Upgrade jj-daemon and jjfsd together and restart them together",
            "start the jj-daemon that matches this jjfsd",
            "let it take the snapshot",
            "stop jjfsd and then jj-daemon",
            AFTER_A_STOP,
        ],
        MountAfter::ReadOnly,
    );
}

#[test]
fn a_mount_that_fails_after_the_settings_arrived_ends_the_start_with_an_error() {
    use std::os::unix::fs::PermissionsExt as _;
    if !can_mount() {
        return;
    }
    let runtime = runtime();
    let mut daemon = start_daemon(&runtime);
    let dir = tempfile::tempdir().unwrap();
    // Empty and readable, so that the checks before the mount pass, but not
    // writable, so that the kernel refuses the mount.
    let mount = dir.path().join("mnt");
    fs::create_dir(&mount).unwrap();
    fs::set_permissions(&mount, fs::Permissions::from_mode(0o500)).unwrap();
    let mut child = spawn_jjfsd(&daemon.socket, &mount, &dir.path().join("state"));
    let mut session = runtime.block_on(daemon.next_session());
    let status = wait_for_exit(&mut child, Duration::from_secs(15));
    let stderr = stderr_of(&mut child);
    fs::set_permissions(&mount, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(!is_mounted(&mount), "{stderr}");
    // The stream jjfsd had attached is gone: jj-daemon sees it end.
    let ended = runtime.block_on(async {
        loop {
            match tokio::time::timeout(Duration::from_secs(5), session.from_client.recv()).await {
                Ok(Some(_)) => continue,
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
    });
    assert!(ended, "the Control stream was left open");
}
