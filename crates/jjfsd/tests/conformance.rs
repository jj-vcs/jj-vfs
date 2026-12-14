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

//! The conformance test: jjfsd's client code, and the `jjfsd` binary, against
//! a real jj-daemon over its socket, on a local backing repository.
//!
//! * **Binaries.** `JJ_DAEMON_BIN` names jj-daemon (from the jj fork). `JJ_BIN`
//!   names the fork's `jj`; by default, the `jj` next to `JJ_DAEMON_BIN`, as
//!   `cargo build -p jj-cli -p jj-daemon` leaves them. When `JJ_DAEMON_BIN` is
//!   unset, every test passes without checking anything (it prints a notice),
//!   unless `JJ_VFS_REQUIRE_DAEMON=1` is set, in which case it fails. A set but
//!   broken `JJ_DAEMON_BIN` always fails. A green run without the variable
//!   proves nothing.
//! * **Setup**, per test, in a fresh directory: `jj git init --no-colocate
//!   backing`, the fixture written and committed with stock jj, `jj-daemon
//!   workspace add-vfs --repository-id .. --workspace-name .. --mount ..
//!   --backing .. --registry ..`, then `jj-daemon serve --socket .. --registry
//!   ..` with its own `XDG_STATE_HOME`. jj-daemon is killed on drop.
//! * **Client tests** (no FUSE): every `VfsObjects` RPC (`Hello` and the
//!   major-version refusal, `ListWorkspaces`, paged `ReadTree`, `StatFile`,
//!   ranged `ReadFile`, `WriteFile`, `ReadSymlink`, `WriteSymlink`), and the
//!   `Control` stream with a scripted handler: a snapshot on `WorkspaceDirty`
//!   and its keeping checkout, a command's snapshot, a strict checkout from `jj
//!   new`, and the refusal of a strict checkout. The commands run the fork's
//!   `jj` in the mount directory, where the test writes the `.jj` marker that
//!   jjfsd would serve.
//! * **Mount test** (FUSE; skipped without FUSE unless `JJ_VFS_REQUIRE_E2E=1`):
//!   the `jjfsd` binary serves the workspace; the mount matches the fixture,
//!   and `jj status`, `jj describe`, `jj new` and `jj log` run in the mount.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Output;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use core_vfs_reimpl::error::VfsErrorKind;
use jjfsd::cas::CasClient;
use jjfsd::cas::FileId;
use jjfsd::cas::SymlinkId;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceInfo;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::control::ChangedEntry;
use jjfsd::control::ChangedEntryKind;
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

/// Entries in `many/`: more than one page of anything a server may choose.
const MANY: usize = 1100;

/// Size of `big.bin`: several 1 MiB chunks plus a tail.
const BIG: usize = 3 * 1024 * 1024 + 123;

/// A node of the fixture, as the mount must show it.
#[derive(Clone, PartialEq, Eq)]
enum Node {
    File { content: Vec<u8>, executable: bool },
    Symlink(String),
}

/// Short: a failed comparison must not print megabytes.
impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Node::File {
                content,
                executable,
            } => {
                let head = String::from_utf8_lossy(&content[..content.len().min(32)]);
                write!(f, "File({} bytes {head:?}, x={executable})", content.len())
            }
            Node::Symlink(target) => write!(f, "Symlink({target:?})"),
        }
    }
}

/// Fails with the paths that differ, not with both trees.
#[track_caller]
fn assert_same_nodes(seen: &BTreeMap<String, Node>, expected: &BTreeMap<String, Node>) {
    let mut differences = Vec::new();
    for (path, node) in expected {
        match seen.get(path) {
            None => differences.push(format!("missing {path}: {node:?}")),
            Some(other) if other != node => {
                differences.push(format!("{path}: {other:?}, expected {node:?}"));
            }
            Some(_) => {}
        }
    }
    for (path, node) in seen {
        if !expected.contains_key(path) {
            differences.push(format!("unexpected {path}: {node:?}"));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

fn big_content() -> Vec<u8> {
    (0..BIG).map(|i| (i * 7 % 251) as u8).collect()
}

/// The fixture committed in the backing repository: every path to its node.
/// Directories are implied by the paths.
fn fixture() -> BTreeMap<String, Node> {
    let file = |content: &[u8]| Node::File {
        content: content.to_vec(),
        executable: false,
    };
    let mut nodes = BTreeMap::from([
        ("README.md".to_owned(), file(b"hello from the fixture\n")),
        (
            "src/lib.rs".to_owned(),
            file(b"pub fn answer() -> u32 { 42 }\n"),
        ),
        ("src/nested/deep.txt".to_owned(), file(b"deep\n")),
        (
            "bin/run.sh".to_owned(),
            Node::File {
                content: b"#!/bin/sh\necho run\n".to_vec(),
                executable: true,
            },
        ),
        ("link".to_owned(), Node::Symlink("README.md".to_owned())),
        (
            "src/up".to_owned(),
            Node::Symlink("../bin/run.sh".to_owned()),
        ),
        ("big.bin".to_owned(), file(&big_content())),
    ]);
    for i in 0..MANY {
        nodes.insert(format!("many/f{i:04}"), file(format!("{i}\n").as_bytes()));
    }
    nodes
}

fn write_fixture(root: &Path, nodes: &BTreeMap<String, Node>) {
    for (path, node) in nodes {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        match node {
            Node::File {
                content,
                executable,
            } => {
                std::fs::write(&path, content).unwrap();
                let mode = if *executable { 0o755 } else { 0o644 };
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            Node::Symlink(target) => std::os::unix::fs::symlink(target, &path).unwrap(),
        }
    }
}

/// A temporary directory whose paths stay short enough for a Unix socket.
fn short_tempdir() -> tempfile::TempDir {
    let base = std::env::temp_dir();
    if base.as_os_str().len() <= 40 {
        tempfile::tempdir_in(base).unwrap()
    } else {
        tempfile::tempdir_in("/tmp").unwrap()
    }
}

/// The binaries under test.
struct Binaries {
    daemon: PathBuf,
    jj: PathBuf,
}

fn binaries_or_skip(test: &str) -> Option<Binaries> {
    match std::env::var_os("JJ_DAEMON_BIN") {
        Some(daemon) if !daemon.is_empty() => {
            let daemon = PathBuf::from(daemon);
            let jj = match std::env::var_os("JJ_BIN") {
                Some(jj) if !jj.is_empty() => PathBuf::from(jj),
                _ => daemon.with_file_name("jj"),
            };
            assert!(daemon.is_file(), "JJ_DAEMON_BIN {daemon:?} is not a file");
            assert!(
                jj.is_file(),
                "{jj:?} is not a file: set JJ_BIN to the jj fork's jj"
            );
            Some(Binaries { daemon, jj })
        }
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

/// A jj-daemon process serving one VFS workspace on a backing repository
/// that holds the fixture. Killed on drop.
struct Daemon {
    child: Child,
    binaries: Binaries,
    socket: PathBuf,
    registry: PathBuf,
    mount: PathBuf,
    home: PathBuf,
    /// The commit holding the fixture: `@-` right after setup.
    fixture_commit: String,
    _dir: tempfile::TempDir,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    fn start(binaries: Binaries) -> Daemon {
        let dir = short_tempdir();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(home.join("state")).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "user.name = \"Conformance\"\nuser.email = \
             \"conformance@example.com\"\nsnapshot.max-new-file-size = \"64MiB\"\n",
        )
        .unwrap();
        let socket = root.join("run/daemon.sock");
        let registry = root.join("registry.toml");
        let backing = root.join("backing");
        let mount = root.join("mount");

        let mut daemon = Daemon {
            child: Command::new("true").spawn().unwrap(),
            binaries,
            socket,
            registry: registry.clone(),
            mount,
            home,
            fixture_commit: String::new(),
            _dir: dir,
        };
        let jj = |cwd: &Path, args: &[&str]| {
            let output = daemon.jj_in(cwd, args);
            assert!(
                output.status.success(),
                "jj {args:?}: {}",
                describe(&output)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        jj(&root, &["git", "init", "--no-colocate", "backing"]);
        write_fixture(&backing, &fixture());
        jj(&backing, &["commit", "-m", "fixture"]);
        let fixture_commit = jj(
            &backing,
            &["log", "-r", "@-", "--no-graph", "-T", "commit_id"],
        );

        let add = daemon
            .daemon_command()
            .args(["workspace", "add-vfs", "--repository-id", REPOSITORY_ID])
            .args(["--workspace-name", WORKSPACE_NAME])
            .arg("--mount")
            .arg(&daemon.mount)
            .arg("--backing")
            .arg(&backing)
            .arg("--registry")
            .arg(&registry)
            .output()
            .expect("cannot run JJ_DAEMON_BIN");
        assert!(
            add.status.success(),
            "workspace add-vfs: {}",
            describe(&add)
        );

        daemon.fixture_commit = fixture_commit;
        daemon.serve();
        daemon
    }

    /// Starts `jj-daemon serve` and waits for its socket.
    fn serve(&mut self) {
        // A killed jj-daemon leaves its socket behind.
        let _ = std::fs::remove_file(&self.socket);
        self.child = self
            .daemon_command()
            .arg("serve")
            .arg("--socket")
            .arg(&self.socket)
            .arg("--registry")
            .arg(&self.registry)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("cannot start jj-daemon");
        self.wait_for_socket();
    }

    /// Kills jj-daemon, as a crash would.
    fn kill(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// jj-daemon with an isolated state directory and configuration.
    fn daemon_command(&self) -> Command {
        let mut command = Command::new(&self.binaries.daemon);
        self.isolate(&mut command);
        command
    }

    fn isolate(&self, command: &mut Command) {
        command
            .env("HOME", &self.home)
            .env("XDG_STATE_HOME", self.home.join("state"))
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("JJ_CONFIG", self.home.join("config.toml"))
            .env("JJ_TZ_OFFSET_MINS", "0")
            .env_remove("JJ_USER")
            .env_remove("JJ_EMAIL")
            .env_remove("NO_COLOR")
            .env_remove("RUST_LOG");
    }

    /// Runs the fork's jj in `cwd`, with the test's configuration.
    fn jj_in(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(&self.binaries.jj);
        self.isolate(&mut command);
        command
            .current_dir(cwd)
            .args(args)
            .args(["--color", "never", "--no-pager"])
            .output()
            .expect("cannot run jj")
    }

    /// Runs jj in the mount and returns its stdout, or describes the failure.
    fn jj_try(&self, args: &[&str]) -> Result<String, String> {
        let output = self.jj_in(&self.mount, args);
        if output.status.success() {
            Ok(String::from_utf8(output.stdout).unwrap())
        } else {
            Err(format!("jj {args:?}: {}", describe(&output)))
        }
    }

    /// Runs jj in the mount and returns its stdout; panics on failure.
    fn jj_ok(&self, args: &[&str]) -> String {
        let output = self.jj_in(&self.mount, args);
        assert!(
            output.status.success(),
            "jj {args:?}: {}",
            describe(&output)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn wait_for_socket(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.socket.exists() {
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

    /// Writes the `.jj` marker that jjfsd serves at the mount root into the
    /// (unmounted) mount directory, so jj finds the workspace there.
    fn write_marker(&self) {
        let dot_jj = self.mount.join(".jj");
        std::fs::create_dir_all(dot_jj.join("repo/store")).unwrap();
        std::fs::create_dir_all(dot_jj.join("working_copy")).unwrap();
        std::fs::write(dot_jj.join("repo/store/type"), "jj_daemon").unwrap();
        std::fs::write(dot_jj.join("working_copy/type"), "jj_daemon").unwrap();
        std::fs::write(
            dot_jj.join("working_copy/workspace"),
            format!("repository_id = \"{REPOSITORY_ID}\"\nworkspace_name = \"{WORKSPACE_NAME}\"\n"),
        )
        .unwrap();
        std::os::unix::fs::symlink(&self.socket, dot_jj.join("daemon.sock")).unwrap();
    }
}

/// Retries `attempt` every 100 ms until it succeeds, for at most 30 s, and
/// returns its value; panics with the last error after that. For what
/// settles asynchronously: a publish after a checkout answer, jjfsd's
/// reconnect after jj-daemon restarts.
#[track_caller]
fn eventually<T>(what: &str, mut attempt: impl FnMut() -> Result<T, String>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match attempt() {
            Ok(value) => return value,
            Err(error) if Instant::now() >= deadline => panic!("{what}: {error}"),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn describe(output: &Output) -> String {
    format!(
        "{}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn daemon_or_skip(test: &str) -> Option<Daemon> {
    binaries_or_skip(test).map(Daemon::start)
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

/// Every file and symlink below `root`, read through the client, following
/// every page of every tree.
async fn walk(client: &GrpcCasClient, root: &TreeId) -> BTreeMap<String, Node> {
    let mut nodes = BTreeMap::new();
    let mut pending = vec![(String::new(), root.clone())];
    while let Some((dir, tree_id)) = pending.pop() {
        let mut token = String::new();
        loop {
            let page = client
                .read_tree(&ws(), &dir, &tree_id, &token, 0)
                .await
                .unwrap();
            for entry in page.entries {
                let path = if dir.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{dir}/{}", entry.name)
                };
                match entry.kind {
                    TreeEntryKind::File {
                        file_id,
                        executable,
                        size,
                    } => {
                        let content = client
                            .read_file(&ws(), &path, &file_id, 0, None)
                            .await
                            .unwrap();
                        if let Some(size) = size {
                            assert_eq!(size, content.len() as u64, "{path}");
                        }
                        nodes.insert(
                            path,
                            Node::File {
                                content,
                                executable,
                            },
                        );
                    }
                    TreeEntryKind::Symlink { symlink_id, target } => {
                        let read = client
                            .read_symlink(&ws(), &path, &symlink_id)
                            .await
                            .unwrap();
                        if let Some(target) = target {
                            assert_eq!(target, read, "{path}");
                        }
                        nodes.insert(path, Node::Symlink(read));
                    }
                    TreeEntryKind::Tree { tree_id } => pending.push((path, tree_id)),
                }
            }
            match page.next_page_token {
                Some(next) => token = next,
                None => break,
            }
        }
    }
    nodes
}

/// The entry `name` of a tree's first level.
async fn entry_of(client: &GrpcCasClient, tree: &TreeId, name: &str) -> TreeEntryKind {
    client
        .read_tree(&ws(), "", tree, "", 0)
        .await
        .unwrap()
        .entries
        .into_iter()
        .find(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("no {name} in the root"))
        .kind
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_and_list_workspaces() {
    let Some(daemon) = daemon_or_skip("hello_and_list_workspaces") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let hello = client.hello().await.unwrap();
    assert_eq!(hello.major, jjfsd_proto::PROTOCOL_VERSION.major);
    let workspaces = client.list_workspaces().await.unwrap();
    assert_eq!(workspaces.len(), 1, "{workspaces:?}");
    let info = our_workspace(&client).await;
    assert!(!info.root_tree_id.as_bytes().is_empty());
    assert!(!info.operation_id.is_empty());
    // The root is the fixture's tree.
    assert_same_nodes(&walk(&client, &info.root_tree_id).await, &fixture());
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

/// jj-daemon does not page yet: it ignores `page_size` and returns every
/// tree in one page, without a token, although the proto makes `page_size` a
/// maximum. Real paging is pending (see the proto's `ReadTreeRequest`). This
/// checks what jj-daemon does today, on a directory of 1,100 entries: one
/// sorted page whatever the page size, and the client's paging loop still
/// reads it whole. When jj-daemon pages, the `page_size` 7 loop below must
/// see pages of at most 7 entries.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_tree_returns_a_large_directory_in_one_page() {
    let Some(daemon) = daemon_or_skip("read_tree_returns_a_large_directory_in_one_page") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let root = our_workspace(&client).await.root_tree_id;
    let TreeEntryKind::Tree { tree_id: many } = entry_of(&client, &root, "many").await else {
        panic!("many is not a tree");
    };

    // Whole tree at once, then page by page: the same entries, in order.
    let all = client.read_tree(&ws(), "many", &many, "", 0).await.unwrap();
    assert_eq!(
        all.next_page_token, None,
        "jj-daemon pages now: update this test"
    );
    assert_eq!(all.entries.len(), MANY);
    let mut paged = Vec::new();
    let mut token = all.next_page_token.clone().unwrap_or_default();
    paged.extend(all.entries.clone());
    while !token.is_empty() {
        let page = client
            .read_tree(&ws(), "many", &many, &token, 0)
            .await
            .unwrap();
        paged.extend(page.entries);
        token = page.next_page_token.unwrap_or_default();
    }
    let mut small_pages = Vec::new();
    let mut token = String::new();
    loop {
        let page = client
            .read_tree(&ws(), "many", &many, &token, 7)
            .await
            .unwrap();
        // At least one entry unless the tree is exhausted.
        assert!(!page.entries.is_empty() || page.next_page_token.is_none());
        small_pages.extend(page.entries);
        match page.next_page_token {
            Some(next) => token = next,
            None => break,
        }
    }
    assert_eq!(paged.len(), MANY);
    assert_eq!(small_pages, paged);
    let names: Vec<_> = paged.iter().map(|entry| entry.name.clone()).collect();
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
    assert_eq!(error.kind(), VfsErrorKind::InvalidArgument, "{error:?}");
    let error = client
        .read_tree(
            &WorkspaceRef::new(REPOSITORY_ID, "no-such-workspace"),
            "",
            &root,
            "",
            0,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::FailedPrecondition, "{error:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stat_file_and_ranged_read_file() {
    let Some(daemon) = daemon_or_skip("stat_file_and_ranged_read_file") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let root = our_workspace(&client).await.root_tree_id;
    let TreeEntryKind::File { file_id, .. } = entry_of(&client, &root, "big.bin").await else {
        panic!("big.bin is not a file");
    };
    let content = big_content();
    assert_eq!(
        client.stat_file(&ws(), "big.bin", &file_id).await.unwrap(),
        BIG as u64
    );
    // After a StatFile the size may be in the tree entry; if so, it is right.
    if let TreeEntryKind::File {
        size: Some(size), ..
    } = entry_of(&client, &root, "big.bin").await
    {
        assert_eq!(size, BIG as u64);
    }
    for (offset, length) in [
        (0, None),
        (0, Some(1)),
        (1000, Some(2_000_000)),
        (BIG as u64 - 10, Some(100)),
        (1024 * 1024, Some(1024 * 1024)),
    ] {
        let read = client
            .read_file(&ws(), "big.bin", &file_id, offset, length)
            .await
            .unwrap();
        let start = offset as usize;
        let end = length.map_or(BIG, |length| (start + length as usize).min(BIG));
        assert!(
            read == content[start..end],
            "{offset} {length:?}: {} bytes",
            read.len()
        );
    }
    assert!(
        client
            .read_file(&ws(), "big.bin", &file_id, BIG as u64 + 5, None)
            .await
            .unwrap()
            .is_empty()
    );
    let missing = FileId::new(vec![0xde, 0xad]);
    let error = client.stat_file(&ws(), "x", &missing).await.unwrap_err();
    assert!(
        matches!(
            error.kind(),
            VfsErrorKind::NotFound | VfsErrorKind::InvalidArgument
        ),
        "{error:?}"
    );
    let error = client
        .read_file(&ws(), "x", &missing, 0, None)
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_round_trip() {
    let Some(daemon) = daemon_or_skip("write_file_round_trip") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    // Three chunks on the wire.
    let data: Vec<u8> = (0..(2 * jjfsd_proto::MAX_CHUNK_BYTES + 777))
        .map(|i| (i % 253) as u8)
        .collect();
    let id = client
        .write_file(
            &ws(),
            "conformance/big.bin",
            Some(data.len() as u64),
            &mut data.as_slice(),
        )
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
    // The same bytes, the same id.
    let again = client
        .write_file(
            &ws(),
            "elsewhere",
            Some(data.len() as u64),
            &mut data.as_slice(),
        )
        .await
        .unwrap();
    assert_eq!(again, id);
    // The fixture's bytes get the fixture's id.
    let root = our_workspace(&client).await.root_tree_id;
    let TreeEntryKind::File { file_id, .. } = entry_of(&client, &root, "README.md").await else {
        panic!("README.md is not a file");
    };
    let same = client
        .write_file(
            &ws(),
            "README.md",
            Some(23),
            &mut &b"hello from the fixture\n"[..],
        )
        .await
        .unwrap();
    assert_eq!(same, file_id);
    // Empty content.
    let empty = client
        .write_file(&ws(), "empty", Some(0), &mut &b""[..])
        .await
        .unwrap();
    assert_eq!(client.stat_file(&ws(), "empty", &empty).await.unwrap(), 0);
    assert!(
        client
            .read_file(&ws(), "empty", &empty, 0, None)
            .await
            .unwrap()
            .is_empty()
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
    // The fixture's link.
    let root = our_workspace(&client).await.root_tree_id;
    let TreeEntryKind::Symlink { symlink_id, .. } = entry_of(&client, &root, "link").await else {
        panic!("link is not a symlink");
    };
    assert_eq!(
        client
            .read_symlink(&ws(), "link", &symlink_id)
            .await
            .unwrap(),
        "README.md"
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

/// A request jj-daemon sent to the scripted handler.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Request {
    Snapshot,
    Checkout(TreeId, Option<u64>),
}

/// jjfsd's side of the `Control` stream, scripted: a snapshot answers the
/// next queued outcome (or "no changes" on the root it serves), a checkout
/// swaps the root unless told to refuse. Every request is reported.
struct ScriptedHandler {
    root: Mutex<TreeId>,
    generation: Mutex<u64>,
    snapshots: Mutex<Vec<Vec<ChangedEntry>>>,
    refuse_checkouts: Mutex<bool>,
    requests: Mutex<mpsc::Sender<Request>>,
}

impl ScriptedHandler {
    fn new(root: TreeId) -> (Arc<ScriptedHandler>, mpsc::Receiver<Request>) {
        let (sender, receiver) = mpsc::channel();
        let handler = ScriptedHandler {
            root: Mutex::new(root),
            generation: Mutex::new(0),
            snapshots: Mutex::new(vec![]),
            refuse_checkouts: Mutex::new(false),
            requests: Mutex::new(sender),
        };
        (Arc::new(handler), receiver)
    }

    /// The next snapshot reports `entries`, at the next generation.
    fn queue_snapshot(&self, entries: Vec<ChangedEntry>) {
        *self.generation.lock().unwrap() += 1;
        self.snapshots.lock().unwrap().push(entries);
    }

    fn report(&self, request: Request) {
        let _ = self.requests.lock().unwrap().send(request);
    }
}

impl ControlHandler for ScriptedHandler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        self.report(Request::Snapshot);
        let mut queued = self.snapshots.lock().unwrap();
        let entries = if queued.is_empty() {
            vec![]
        } else {
            queued.remove(0)
        };
        Ok(SnapshotOutcome {
            snapshot_gen: *self.generation.lock().unwrap(),
            base_root_tree_id: self.root.lock().unwrap().clone(),
            entries,
        })
    }

    fn checkout(
        &self,
        root_tree_id: &TreeId,
        keep_entries_after_gen: Option<u64>,
    ) -> Result<(), ControlFailure> {
        self.report(Request::Checkout(
            root_tree_id.clone(),
            keep_entries_after_gen,
        ));
        if keep_entries_after_gen.is_none() && *self.refuse_checkouts.lock().unwrap() {
            return Err(ControlFailure::Dirty("scripted refusal".to_owned()));
        }
        *self.root.lock().unwrap() = root_tree_id.clone();
        Ok(())
    }

    fn current_root(&self) -> TreeId {
        self.root.lock().unwrap().clone()
    }

    fn has_dirty_entries(&self) -> bool {
        !self.snapshots.lock().unwrap().is_empty()
    }
}

/// The next request, waiting at most 20 s.
fn next_request(requests: &mpsc::Receiver<Request>) -> Request {
    requests
        .recv_timeout(Duration::from_secs(20))
        .expect("jj-daemon sent no request")
}

/// Every request sent so far, without waiting.
fn drain(requests: &mpsc::Receiver<Request>) -> Vec<Request> {
    requests.try_iter().collect()
}

/// Runs jj in the mount on a blocking thread.
async fn jj(daemon: &Arc<Daemon>, args: &[&str]) -> Output {
    let daemon = Arc::clone(daemon);
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        daemon.jj_in(&daemon.mount, &args)
    })
    .await
    .unwrap()
}

async fn jj_ok(daemon: &Arc<Daemon>, args: &[&str]) -> String {
    let output = jj(daemon, args).await;
    assert!(
        output.status.success(),
        "jj {args:?}: {}",
        describe(&output)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_snapshot_and_checkout() {
    let Some(daemon) = daemon_or_skip("control_snapshot_and_checkout") else {
        return;
    };
    let daemon = Arc::new(daemon);
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let initial = our_workspace(&client).await;
    let root0 = initial.root_tree_id.clone();

    let (handler, requests) = ScriptedHandler::new(root0.clone());
    let (signal, receiver) = DirtySignal::new();
    let control = tokio::spawn(run_control(
        client.channel(),
        ws(),
        Arc::clone(&handler) as Arc<dyn ControlHandler>,
        receiver,
    ));

    // 1. WorkspaceDirty: jj-daemon asks for a snapshot, writes it, and checks
    //    out the new tree keeping later entries.
    let new_file = client
        .write_file(&ws(), "notes/new.txt", Some(4), &mut &b"new\n"[..])
        .await
        .unwrap();
    handler.queue_snapshot(vec![
        ChangedEntry {
            repo_path: "README.md".to_owned(),
            kind: ChangedEntryKind::Deleted,
        },
        ChangedEntry {
            repo_path: "notes/new.txt".to_owned(),
            kind: ChangedEntryKind::File {
                file_id: new_file,
                executable: true,
            },
        },
        ChangedEntry {
            repo_path: "notes/to-src".to_owned(),
            kind: ChangedEntryKind::Symlink {
                target: "../src".to_owned(),
            },
        },
    ]);
    signal.raise();
    assert_eq!(next_request(&requests), Request::Snapshot);
    let Request::Checkout(root1, keep) = next_request(&requests) else {
        panic!("expected a checkout");
    };
    assert_eq!(keep, Some(1));
    assert_ne!(root1, root0);
    let mut expected = fixture();
    expected.remove("README.md");
    expected.insert(
        "notes/new.txt".to_owned(),
        Node::File {
            content: b"new\n".to_vec(),
            executable: true,
        },
    );
    expected.insert(
        "notes/to-src".to_owned(),
        Node::Symlink("../src".to_owned()),
    );
    // Published, once jj-daemon has the checkout's answer: ListWorkspaces
    // serves the new root at a new operation.
    let deadline = Instant::now() + Duration::from_secs(20);
    let after = loop {
        let info = our_workspace(&client).await;
        if info.root_tree_id == root1 || Instant::now() >= deadline {
            break info;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(after.root_tree_id, root1);
    assert_ne!(after.operation_id, initial.operation_id);
    assert_same_nodes(&walk(&client, &root1).await, &expected);

    // 2. A command snapshots first; no changes make no checkout.
    daemon.write_marker();
    let status = jj_ok(&daemon, &["status"]).await;
    assert!(status.contains("D README.md"), "{status}");
    assert!(status.contains("A notes/new.txt"), "{status}");
    assert!(status.contains("A notes/to-src"), "{status}");
    assert_eq!(drain(&requests), [Request::Snapshot]);

    // 3. A rewrite of @ that keeps its tree sends no checkout.
    jj_ok(&daemon, &["describe", "-m", "conformance change"]).await;
    assert_eq!(drain(&requests), [Request::Snapshot]);
    let description = jj_ok(
        &daemon,
        &["log", "-r", "@", "--no-graph", "-T", "description"],
    )
    .await;
    assert_eq!(description, "conformance change\n");
    let changed_commit = jj_ok(
        &daemon,
        &["log", "-r", "@", "--no-graph", "-T", "commit_id"],
    )
    .await;
    drain(&requests);

    // 4. `jj new` on the fixture commit: a strict checkout of its tree.
    jj_ok(&daemon, &["new", &daemon.fixture_commit]).await;
    assert_eq!(
        drain(&requests),
        [Request::Snapshot, Request::Checkout(root0.clone(), None)]
    );
    assert_eq!(our_workspace(&client).await.root_tree_id, root0);

    // 5. A refused strict checkout fails the command and publishes nothing.
    // jj-daemon snapshots the mount again after the refusal and, as that
    // snapshot changes nothing, sends the strict checkout once more, which
    // is refused too.
    let operation = our_workspace(&client).await.operation_id;
    *handler.refuse_checkouts.lock().unwrap() = true;
    let refused = jj(&daemon, &["new", &changed_commit]).await;
    assert!(!refused.status.success(), "{}", describe(&refused));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("retry"), "{stderr}");
    assert_eq!(
        drain(&requests),
        [
            Request::Snapshot,
            Request::Checkout(root1.clone(), None),
            Request::Snapshot,
            Request::Checkout(root1.clone(), None),
        ]
    );
    let unchanged = our_workspace(&client).await;
    assert_eq!(unchanged.root_tree_id, root0);
    assert_eq!(unchanged.operation_id, operation);
    *handler.refuse_checkouts.lock().unwrap() = false;
    jj_ok(&daemon, &["new", &changed_commit]).await;
    assert_eq!(our_workspace(&client).await.root_tree_id, root1);

    assert!(!control.is_finished(), "run_control ended");
    control.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_attach_and_unknown_workspace() {
    let Some(daemon) = daemon_or_skip("control_attach_and_unknown_workspace") else {
        return;
    };
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let root = our_workspace(&client).await.root_tree_id;

    // A served workspace attaches and keeps the stream open; with nothing
    // dirty, a WorkspaceDirty makes a snapshot and no checkout.
    let (handler, requests) = ScriptedHandler::new(root.clone());
    let (signal, receiver) = DirtySignal::new();
    let task = tokio::spawn(run_control(
        client.channel(),
        ws(),
        handler as Arc<dyn ControlHandler>,
        receiver,
    ));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!task.is_finished(), "run_control ended: {:?}", task.await);
    signal.raise();
    assert_eq!(next_request(&requests), Request::Snapshot);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(drain(&requests), []);
    assert!(!task.is_finished());
    task.abort();

    // An unknown one is refused for good.
    let (handler, _requests) = ScriptedHandler::new(root);
    let (_signal, receiver) = DirtySignal::new();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        run_control(
            client.channel(),
            WorkspaceRef::new(REPOSITORY_ID, "no-such-workspace"),
            handler as Arc<dyn ControlHandler>,
            receiver,
        ),
    )
    .await
    .expect("run_control did not stop");
    assert_eq!(result.unwrap_err().kind(), VfsErrorKind::FailedPrecondition);
}

// ---------------------------------------------------------------------------
// Through a FUSE mount, with the jjfsd binary.
// ---------------------------------------------------------------------------

fn can_mount() -> bool {
    let fuse = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .is_ok();
    let fusermount = ["fusermount3", "fusermount"].iter().any(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    });
    if fuse && fusermount {
        return true;
    }
    assert!(
        std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"),
        "FUSE is unavailable (/dev/fuse: {fuse}, fusermount: {fusermount}) and \
         JJ_VFS_REQUIRE_E2E=1"
    );
    eprintln!("skipping: FUSE is unavailable");
    false
}

/// The `jjfsd` binary serving the daemon's workspace. On drop: SIGTERM, then
/// a lazy unmount and SIGKILL if it does not exit.
struct Jjfsd {
    child: Child,
    mount: PathBuf,
}

impl Jjfsd {
    fn start(daemon: &Daemon) -> Jjfsd {
        let mut command = Command::new(env!("CARGO_BIN_EXE_jjfsd"));
        daemon.isolate(&mut command);
        let child = command
            .arg("--daemon-socket")
            .arg(&daemon.socket)
            .args(["--workspace", &format!("{REPOSITORY_ID}/{WORKSPACE_NAME}")])
            .arg("--mount")
            .arg(&daemon.mount)
            .arg("--state-dir")
            .arg(daemon.home.join("jjfsd-state"))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("cannot start jjfsd");
        let mut jjfsd = Jjfsd {
            child,
            mount: daemon.mount.clone(),
        };
        let marker = daemon.mount.join(".jj/working_copy/type");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !marker.exists() {
            if let Some(status) = jjfsd.child.try_wait().unwrap() {
                panic!("jjfsd exited early: {status}");
            }
            assert!(Instant::now() < deadline, "jjfsd never mounted");
            std::thread::sleep(Duration::from_millis(50));
        }
        jjfsd
    }
}

impl Drop for Jjfsd {
    fn drop(&mut self) {
        // SAFETY: kill has no memory-safety preconditions.
        unsafe {
            libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = Command::new("fusermount3")
            .arg("-uz")
            .arg(&self.mount)
            .status();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn walk_mount(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Node>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if prefix.is_empty() && name == ".jj" {
            continue;
        }
        let path = format!("{prefix}{name}");
        let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
        if metadata.is_dir() {
            walk_mount(&entry.path(), &format!("{path}/"), out);
        } else if metadata.is_symlink() {
            let target = std::fs::read_link(entry.path()).unwrap();
            out.insert(
                path,
                Node::Symlink(target.into_os_string().into_string().unwrap()),
            );
        } else {
            let content = std::fs::read(entry.path()).unwrap();
            assert_eq!(metadata.len(), content.len() as u64, "{path}");
            out.insert(
                path,
                Node::File {
                    content,
                    executable: metadata.permissions().mode() & 0o111 != 0,
                },
            );
        }
    }
}

#[test]
fn jjfsd_mount_serves_the_workspace_and_runs_jj() {
    let Some(binaries) = binaries_or_skip("jjfsd_mount_serves_the_workspace_and_runs_jj") else {
        return;
    };
    if !can_mount() {
        return;
    }
    let daemon = Daemon::start(binaries);
    let jjfsd = Jjfsd::start(&daemon);
    let mount = daemon.mount.clone();

    // The mount shows the fixture, and its `.jj` marker.
    let mut seen = BTreeMap::new();
    walk_mount(&mount, "", &mut seen);
    assert_same_nodes(&seen, &fixture());
    assert_eq!(
        std::fs::read_to_string(mount.join(".jj/working_copy/type")).unwrap(),
        "jj_daemon"
    );
    assert_eq!(
        std::fs::read_link(mount.join(".jj/daemon.sock")).unwrap(),
        daemon.socket
    );

    // Writes show in `jj status`.
    std::fs::write(mount.join("hello.txt"), "hello\n").unwrap();
    std::fs::write(mount.join("src/lib.rs"), "pub fn answer() -> u32 { 43 }\n").unwrap();
    std::fs::remove_file(mount.join("link")).unwrap();
    // jjfsd attaches its Control stream only after mounting.
    let status = eventually("the first jj status", || daemon.jj_try(&["status"]));
    assert!(status.contains("A hello.txt"), "{status}");
    assert!(status.contains("M src/lib.rs"), "{status}");
    assert!(status.contains("D link"), "{status}");
    // The snapshot leaves the files as they were.
    assert_eq!(
        std::fs::read_to_string(mount.join("hello.txt")).unwrap(),
        "hello\n"
    );

    // describe, new and log behave as in a normal checkout.
    daemon.jj_ok(&["describe", "-m", "through the mount"]);
    daemon.jj_ok(&["new", "-m", "next"]);
    let log = daemon.jj_ok(&["log", "-r", "@ | @-", "--no-graph", "-T", "description"]);
    assert_eq!(log, "next\nthrough the mount\n");
    let status = daemon.jj_ok(&["status"]);
    assert!(
        status.contains("The working copy has no changes"),
        "{status}"
    );

    // `jj new` on the fixture commit updates the mount.
    daemon.jj_ok(&["new", &daemon.fixture_commit]);
    assert!(!mount.join("hello.txt").exists());
    assert_eq!(
        std::fs::read_to_string(mount.join("src/lib.rs")).unwrap(),
        "pub fn answer() -> u32 { 42 }\n"
    );
    let mut seen = BTreeMap::new();
    walk_mount(&mount, "", &mut seen);
    assert_same_nodes(&seen, &fixture());

    drop(jjfsd);
}

/// With jj-daemon gone, what jjfsd has not read fails with EIO, at once; when
/// jj-daemon is back (within jjfsd's reconnect budget), the same paths work,
/// and the writes made meanwhile reach the next snapshot.
#[test]
fn jjfsd_mount_recovers_when_jj_daemon_restarts() {
    let Some(binaries) = binaries_or_skip("jjfsd_mount_recovers_when_jj_daemon_restarts") else {
        return;
    };
    if !can_mount() {
        return;
    }
    let mut daemon = Daemon::start(binaries);
    let jjfsd = Jjfsd::start(&daemon);
    let mount = daemon.mount.clone();
    assert_eq!(
        std::fs::read_to_string(mount.join("README.md")).unwrap(),
        "hello from the fixture\n"
    );

    daemon.kill();
    // Read before: still served.
    assert_eq!(
        std::fs::read_to_string(mount.join("README.md")).unwrap(),
        "hello from the fixture\n"
    );
    // Never read: EIO, not a hang.
    let started = Instant::now();
    let error = std::fs::read_dir(mount.join("src/nested")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO), "{error}");
    let error = std::fs::read_to_string(mount.join("many/f0001")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO), "{error}");
    assert!(started.elapsed() < Duration::from_secs(15));
    std::fs::write(mount.join("offline.txt"), "written offline\n").unwrap();

    daemon.serve();
    // jjfsd retries a failed read after a pause, and reconnects its Control
    // stream with a backoff: wait for both, without assuming how long.
    let names: Vec<_> = eventually("listing src/nested after the restart", || {
        std::fs::read_dir(mount.join("src/nested"))
            .and_then(|entries| {
                entries
                    .map(|entry| entry.map(|entry| entry.file_name()))
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|error| error.to_string())
    });
    assert_eq!(names, ["deep.txt"]);
    assert_eq!(
        std::fs::read_to_string(mount.join("src/nested/deep.txt")).unwrap(),
        "deep\n"
    );
    let content = eventually("reading many/f0001 after the restart", || {
        std::fs::read_to_string(mount.join("many/f0001")).map_err(|error| error.to_string())
    });
    assert_eq!(content, "1\n");
    let status = eventually("jj status after the restart", || daemon.jj_try(&["status"]));
    assert!(status.contains("A offline.txt"), "{status}");

    drop(jjfsd);
}
