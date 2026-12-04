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

//! The conformance test skeleton: jjfsd's client code against a real
//! jj-daemon over its socket. Owner: the walking skeleton, then package A4.
//!
//! **Status: a skeleton. It has never run against a real jj-daemon**, because
//! package A7's jj-daemon did not exist when it was written. It compiles and
//! its checks are what the fake-daemon tests in `grpc_cas.rs` and
//! `grpc_control.rs` check, but the way it starts jj-daemon is a guess.
//!
//! * It starts the jj-daemon binary named by `JJ_DAEMON_BIN` as `jj-daemon
//!   serve --socket <tmp>/daemon.sock --registry <tmp>/registry`, after
//!   `jj-daemon workspace add-vfs --repository-id .. --workspace-name ..
//!   --mount .. --backing .. --registry ..`. **The flag names and where
//!   `--registry` goes are guesses**; adjust `DaemonProcess::start` to the real
//!   command line.
//! * **When `JJ_DAEMON_BIN` is unset, every test passes without checking
//!   anything** (it prints a notice), unless `JJ_VFS_REQUIRE_DAEMON=1` is set,
//!   in which case it fails. (`JJ_VFS_REQUIRE_E2E` is for the FUSE mount tests
//!   and does not apply here: CI sets it and has no jj-daemon binary.) A set
//!   but broken `JJ_DAEMON_BIN` always fails. A green run without the variable
//!   proves nothing.
//! * Checks: `Hello`, `ListWorkspaces`, paged `ReadTree`, ranged `ReadFile`, a
//!   `WriteFile` round trip, `StatFile`, symlinks, the major-version refusal,
//!   status mapping, and `Control` attach and the unknown-workspace refusal.
//! * **Not covered: a scripted `SnapshotRequest`**, and a `CheckoutRequest`.
//!   Both need jj-daemon to start a command on the workspace, which a test
//!   cannot drive yet.

use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use core_vfs::error::VfsErrorKind;
use jjfsd::cas::CasClient;
use jjfsd::cas::FileId;
use jjfsd::cas::SymlinkId;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceInfo;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::control::ControlFailure;
use jjfsd::control::ControlHandler;
use jjfsd::control::DirtySignal;
use jjfsd::control::SnapshotOutcome;
use jjfsd::control::run_control;
use jjfsd_proto::v1alpha::HelloRequest;
use jjfsd_proto::v1alpha::ProtocolVersion;
use jjfsd_proto::v1alpha::vfs_objects_client::VfsObjectsClient;

const REPOSITORY_ID: &str = "conformance";
const WORKSPACE_NAME: &str = "ws";

/// A jj-daemon process with one workspace, killed on drop.
struct DaemonProcess {
    child: Child,
    socket: std::path::PathBuf,
    _dir: tempfile::TempDir,
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl DaemonProcess {
    fn start(binary: &str) -> DaemonProcess {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let registry = dir.path().join("registry");
        let backing = dir.path().join("backing");
        let mount = dir.path().join("mount");
        std::fs::create_dir_all(&backing).unwrap();
        std::fs::create_dir_all(&mount).unwrap();

        let add = Command::new(binary)
            .args(["workspace", "add-vfs", "--repository-id", REPOSITORY_ID])
            .args(["--workspace-name", WORKSPACE_NAME])
            .arg("--mount")
            .arg(&mount)
            .arg("--backing")
            .arg(&backing)
            .arg("--registry")
            .arg(&registry)
            .output()
            .expect("cannot run JJ_DAEMON_BIN");
        assert!(
            add.status.success(),
            "workspace add-vfs failed: {}",
            String::from_utf8_lossy(&add.stderr)
        );

        let child = Command::new(binary)
            .arg("serve")
            .arg("--socket")
            .arg(&socket)
            .arg("--registry")
            .arg(&registry)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("cannot start jj-daemon");
        let mut process = DaemonProcess {
            child,
            socket,
            _dir: dir,
        };
        process.wait_for_socket();
        process
    }

    fn wait_for_socket(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !Path::new(&self.socket).exists() {
            if let Some(status) = self.child.try_wait().unwrap() {
                panic!("jj-daemon exited early: {status}");
            }
            assert!(
                Instant::now() < deadline,
                "jj-daemon never created its socket"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Starts jj-daemon, or returns `None` to skip the test.
fn daemon_or_skip(test: &str) -> Option<DaemonProcess> {
    match std::env::var("JJ_DAEMON_BIN") {
        Ok(binary) if !binary.is_empty() => Some(DaemonProcess::start(&binary)),
        _ => {
            assert!(
                std::env::var("JJ_VFS_REQUIRE_DAEMON").as_deref() != Ok("1"),
                "JJ_VFS_REQUIRE_DAEMON=1 but JJ_DAEMON_BIN is not set"
            );
            eprintln!("{test}: skipped, JJ_DAEMON_BIN is not set");
            None
        }
    }
}

fn ws() -> WorkspaceRef {
    WorkspaceRef::new(REPOSITORY_ID, WORKSPACE_NAME)
}

async fn our_workspace(client: &GrpcCasClient) -> WorkspaceInfo {
    client
        .list_workspaces()
        .await
        .unwrap()
        .into_iter()
        .find(|info| info.workspace == ws())
        .expect("jj-daemon does not list the registered workspace")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_and_list_workspaces() {
    let Some(daemon) = daemon_or_skip("hello_and_list_workspaces") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let hello = client.hello().await.unwrap();
    assert_eq!(hello.major, jjfsd_proto::PROTOCOL_VERSION.major);
    let info = our_workspace(&client).await;
    assert!(!info.root_tree_id.as_bytes().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_different_major_version_is_refused() {
    let Some(daemon) = daemon_or_skip("a_different_major_version_is_refused") else {
        return;
    };
    let channel = GrpcCasClient::connect(&daemon.socket)
        .await
        .unwrap()
        .channel();
    let status = VfsObjectsClient::new(channel)
        .hello(HelloRequest {
            version: Some(ProtocolVersion {
                major: jjfsd_proto::PROTOCOL_VERSION.major + 1,
                minor: 0,
            }),
            features: vec![],
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::FailedPrecondition);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_tree_pages_through_the_root() {
    let Some(daemon) = daemon_or_skip("read_tree_pages_through_the_root") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let root = our_workspace(&client).await.root_tree_id;

    // Whole tree at once, then page by page: the same entries, in order.
    let all = client.read_tree(&ws(), "", &root, "", 0).await.unwrap();
    assert_eq!(all.next_page_token, None);
    let mut paged = Vec::new();
    let mut token = String::new();
    loop {
        let page = client.read_tree(&ws(), "", &root, &token, 1).await.unwrap();
        // A page may be larger than asked for only if the server says so; at
        // least one entry unless the tree is exhausted.
        assert!(!page.entries.is_empty() || page.next_page_token.is_none());
        paged.extend(page.entries);
        match page.next_page_token {
            Some(next) => token = next,
            None => break,
        }
    }
    assert_eq!(paged, all.entries);
    let names: Vec<_> = all.entries.iter().map(|entry| entry.name.clone()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);

    let error = client
        .read_tree(&ws(), "", &TreeId::new(vec![0xde, 0xad]), "", 0)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.kind(),
            VfsErrorKind::NotFound | VfsErrorKind::InvalidArgument
        ),
        "{error:?}"
    );
    let error = client
        .read_tree(&ws(), "", &root, "not-a-token", 1)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::InvalidArgument);

    // Walk down to every file and check that the size matches its content.
    for entry in all.entries {
        if let TreeEntryKind::File { file_id, size, .. } = entry.kind {
            let data = client
                .read_file(&ws(), &entry.name, &file_id, 0, None)
                .await
                .unwrap();
            let stat = client
                .stat_file(&ws(), &entry.name, &file_id)
                .await
                .unwrap();
            assert_eq!(stat, data.len() as u64);
            if let Some(size) = size {
                assert_eq!(size, stat);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_round_trip_with_ranges() {
    let Some(daemon) = daemon_or_skip("write_file_round_trip_with_ranges") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    // Three chunks on the wire.
    let data: Vec<u8> = (0..(2 * jjfsd_proto::MAX_CHUNK_BYTES + 777))
        .map(|i| (i % 253) as u8)
        .collect();
    let id = client
        .write_file(&ws(), "conformance/big.bin", &mut data.as_slice())
        .await
        .unwrap();
    assert_eq!(
        client
            .stat_file(&ws(), "conformance/big.bin", &id)
            .await
            .unwrap(),
        data.len() as u64
    );
    assert_eq!(
        client
            .read_file(&ws(), "conformance/big.bin", &id, 0, None)
            .await
            .unwrap(),
        data
    );
    assert_eq!(
        client
            .read_file(&ws(), "conformance/big.bin", &id, 1000, Some(2_000_000))
            .await
            .unwrap(),
        data[1000..2_001_000]
    );
    let past = data.len() as u64 + 5;
    assert!(
        client
            .read_file(&ws(), "conformance/big.bin", &id, past, None)
            .await
            .unwrap()
            .is_empty()
    );
    // The same bytes, the same id.
    let again = client
        .write_file(&ws(), "elsewhere", &mut data.as_slice())
        .await
        .unwrap();
    assert_eq!(again, id);
    // Empty content.
    let empty = client
        .write_file(&ws(), "empty", &mut &b""[..])
        .await
        .unwrap();
    assert_eq!(client.stat_file(&ws(), "empty", &empty).await.unwrap(), 0);

    let missing = FileId::new(vec![0xde, 0xad]);
    let error = client.stat_file(&ws(), "x", &missing).await.unwrap_err();
    assert!(
        matches!(
            error.kind(),
            VfsErrorKind::NotFound | VfsErrorKind::InvalidArgument
        ),
        "{error:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn symlink_round_trip() {
    let Some(daemon) = daemon_or_skip("symlink_round_trip") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let id = client
        .write_symlink(&ws(), "link", "../some/target")
        .await
        .unwrap();
    assert_eq!(
        client.read_symlink(&ws(), "link", &id).await.unwrap(),
        "../some/target"
    );
    assert_eq!(
        client
            .write_symlink(&ws(), "other", "../some/target")
            .await
            .unwrap(),
        id
    );
    let error = client
        .read_symlink(&ws(), "link", &SymlinkId::new(vec![0xde, 0xad]))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error.kind(),
            VfsErrorKind::NotFound | VfsErrorKind::InvalidArgument
        ),
        "{error:?}"
    );
}

/// Serves nothing; only attaches.
struct IdleHandler(TreeId);

impl ControlHandler for IdleHandler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        Err(ControlFailure::Internal("not scripted".to_owned()))
    }

    fn checkout(&self, _: &TreeId, _: Option<u64>) -> Result<(), ControlFailure> {
        Err(ControlFailure::Internal("not scripted".to_owned()))
    }

    fn current_root(&self) -> TreeId {
        self.0.clone()
    }

    fn has_dirty_entries(&self) -> bool {
        false
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_attach_and_unknown_workspace() {
    let Some(daemon) = daemon_or_skip("control_attach_and_unknown_workspace") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let root = our_workspace(&client).await.root_tree_id;

    // A served workspace attaches and keeps the stream open.
    let (signal, receiver) = DirtySignal::new();
    let task = tokio::spawn(run_control(
        client.channel(),
        ws(),
        Arc::new(IdleHandler(root.clone())),
        receiver,
    ));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!task.is_finished(), "run_control ended: {:?}", task.await);
    signal.raise();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!task.is_finished());
    task.abort();

    // An unknown one is refused for good.
    let (_signal, receiver) = DirtySignal::new();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        run_control(
            client.channel(),
            WorkspaceRef::new(REPOSITORY_ID, "no-such-workspace"),
            Arc::new(IdleHandler(root)),
            receiver,
        ),
    )
    .await
    .expect("run_control did not stop");
    assert_eq!(result.unwrap_err().kind(), VfsErrorKind::FailedPrecondition);
}
