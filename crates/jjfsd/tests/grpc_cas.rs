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

//! `GrpcCasClient` against an in-process fake jj-daemon.

mod grpc_common;

use std::future::Future as _;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsErrorKind;
use grpc_common::CHUNK;
use grpc_common::Daemon;
use grpc_common::FAKE_READ_CHUNK;
use grpc_common::MemoryDaemon;
use jjfsd::cas::CasClient;
use jjfsd::cas::FileId;
use jjfsd::cas::SymlinkId;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::CALL_TIMEOUT;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::cas_grpc::Silent;
use jjfsd::cas_grpc::fetch_deadline;
use jjfsd::cas_grpc::status_to_vfs_error;
use jjfsd::startup::connect_within;
use jjfsd_proto::v1alpha::FileEntry;
use jjfsd_proto::v1alpha::SymlinkEntry;
use jjfsd_proto::v1alpha::TreeEntry;
use jjfsd_proto::v1alpha::TreeRef;
use jjfsd_proto::v1alpha::WorkspaceInfo;
use jjfsd_proto::v1alpha::tree_entry::Kind;
use tokio::io::AsyncRead;
use tokio::io::ReadBuf;
use tonic::Code;

fn ws() -> WorkspaceRef {
    WorkspaceRef::new("repo", "default")
}

async fn connect(daemon: &Daemon) -> GrpcCasClient {
    GrpcCasClient::connect(&daemon.socket).await.unwrap()
}

fn entry(name: &str, kind: Kind) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: Some(kind),
    }
}

fn file_entry(name: &str, id: &[u8], size: Option<u64>) -> TreeEntry {
    entry(
        name,
        Kind::File(FileEntry {
            file_id: id.to_vec(),
            executable: name.ends_with(".sh"),
            size,
        }),
    )
}

fn put_file(daemon: &Daemon, id: &[u8], data: Vec<u8>) {
    daemon.fake.files.lock().unwrap().insert(id.to_vec(), data);
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_reports_the_servers_version_and_features() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let hello = client.hello().await.unwrap();
    assert_eq!(hello.major, jjfsd_proto::PROTOCOL_VERSION.major);
    assert_eq!(hello.features, vec!["fake".to_owned()]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_refuses_a_different_major_version() {
    let daemon = Daemon::start();
    *daemon.fake.hello_major.lock().unwrap() = jjfsd_proto::PROTOCOL_VERSION.major + 1;
    let Err(error) = GrpcCasClient::connect(&daemon.socket).await else {
        panic!("connect must refuse a different major version");
    };
    assert_eq!(error.kind(), VfsErrorKind::FailedPrecondition);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_fails_when_the_server_refuses_hello() {
    let daemon = Daemon::start();
    *daemon.fake.hello_status.lock().unwrap() = Some(Code::FailedPrecondition);
    let Err(error) = GrpcCasClient::connect(&daemon.socket).await else {
        panic!("connect must fail");
    };
    assert_eq!(error.kind(), VfsErrorKind::FailedPrecondition);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_fails_without_a_socket() {
    let dir = tempfile::tempdir().unwrap();
    let Err(error) = GrpcCasClient::connect(&dir.path().join("nothing.sock")).await else {
        panic!("connect must fail");
    };
    assert_eq!(error.errno(), libc::EIO);
}

/// Sets the mode of `dir`.
fn chmod(dir: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A socket in a directory that group or others can enter could have been
/// put there by another user: connect refuses it, and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_refuses_a_socket_in_an_open_directory() {
    let daemon = Daemon::start();
    let dir = daemon.socket.parent().unwrap();
    chmod(dir, 0o755);
    let Err(error) = GrpcCasClient::connect(&daemon.socket).await else {
        panic!("connect must refuse a socket in a directory others can access");
    };
    chmod(dir, 0o700);
    let message = format!("{error:#}");
    assert!(
        message.contains("is accessible to group or others"),
        "{message}"
    );
    // The same socket in a private directory is trusted.
    GrpcCasClient::connect(&daemon.socket).await.unwrap();
}

/// The directory checked is the socket's own, with symlinks resolved: a
/// link in an open directory (such as a workspace's `.jj/daemon.sock`) to a
/// socket in a private one is trusted, and a link in a private directory to
/// a socket in an open one is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_checks_the_directory_the_socket_link_resolves_to() {
    let daemon = Daemon::start();
    let links = tempfile::tempdir().unwrap();
    let link = links.path().join("daemon.sock");
    std::os::unix::fs::symlink(&daemon.socket, &link).unwrap();
    chmod(links.path(), 0o755);
    GrpcCasClient::connect(&link).await.unwrap();

    chmod(links.path(), 0o700);
    chmod(daemon.socket.parent().unwrap(), 0o755);
    let result = GrpcCasClient::connect(&link).await;
    chmod(daemon.socket.parent().unwrap(), 0o700);
    let Err(error) = result else {
        panic!("connect must refuse the link");
    };
    let message = format!("{error:#}");
    assert!(
        message.contains("is accessible to group or others"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_workspaces_round_trip() {
    let daemon = Daemon::start();
    *daemon.fake.workspaces.lock().unwrap() = vec![WorkspaceInfo {
        workspace: Some(jjfsd_proto::v1alpha::WorkspaceRef {
            repository_id: "repo".to_owned(),
            workspace_name: "default".to_owned(),
        }),
        root_tree_id: b"root".to_vec(),
        operation_id: b"op".to_vec(),
    }];
    let client = connect(&daemon).await;
    let workspaces = client.list_workspaces().await.unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].workspace, ws());
    assert_eq!(workspaces[0].root_tree_id, TreeId::new(b"root".to_vec()));
    assert_eq!(workspaces[0].operation_id, b"op".to_vec());
}

/// `workspace_info` asks for its workspace only, and finds it in the
/// answer of a jj-daemon that lists every workspace (one from before the
/// filter). `list_workspaces` asks for all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workspace_info_asks_for_its_workspace() {
    let daemon = Daemon::start();
    *daemon.fake.workspaces.lock().unwrap() = ["other", "default"]
        .map(|name| WorkspaceInfo {
            workspace: Some(jjfsd_proto::v1alpha::WorkspaceRef {
                repository_id: "repo".to_owned(),
                workspace_name: name.to_owned(),
            }),
            root_tree_id: format!("root of {name}").into_bytes(),
            operation_id: b"op".to_vec(),
        })
        .to_vec();
    let client = connect(&daemon).await;
    let info = client.workspace_info(&ws()).await.unwrap().unwrap();
    assert_eq!(info.workspace, ws());
    assert_eq!(info.root_tree_id, TreeId::new(b"root of default".to_vec()));
    let missing = WorkspaceRef::new("repo", "missing");
    assert_eq!(client.workspace_info(&missing).await.unwrap(), None);
    client.list_workspaces().await.unwrap();
    let lists: Vec<_> = daemon
        .fake
        .seen()
        .into_iter()
        .filter(|call| call.starts_with("list_workspaces"))
        .collect();
    assert_eq!(
        lists,
        [
            "list_workspaces repo/default ",
            "list_workspaces repo/missing ",
            "list_workspaces / ",
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_tree_pages_and_converts_every_kind() {
    let daemon = Daemon::start();
    daemon.fake.trees.lock().unwrap().insert(
        b"t".to_vec(),
        vec![
            file_entry("a", b"fa", Some(5)),
            file_entry("b.sh", b"fb", None),
            entry(
                "c",
                Kind::Symlink(SymlinkEntry {
                    symlink_id: b"sc".to_vec(),
                    target: Some("a".to_owned()),
                }),
            ),
            entry(
                "d",
                Kind::Symlink(SymlinkEntry {
                    symlink_id: b"sd".to_vec(),
                    target: None,
                }),
            ),
            entry(
                "e",
                Kind::Tree(TreeRef {
                    tree_id: b"te".to_vec(),
                }),
            ),
        ],
    );
    let client = connect(&daemon).await;
    let tree = TreeId::new(b"t".to_vec());

    let mut entries = Vec::new();
    let mut token = String::new();
    let mut pages = 0;
    loop {
        let page = client
            .read_tree(&ws(), "dir/sub", &tree, &token, 2)
            .await
            .unwrap();
        pages += 1;
        entries.extend(page.entries);
        match page.next_page_token {
            Some(next) => token = next,
            None => break,
        }
    }
    assert_eq!(pages, 3);
    let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["a", "b.sh", "c", "d", "e"]);
    assert_eq!(
        entries[0].kind,
        TreeEntryKind::File {
            file_id: FileId::new(b"fa".to_vec()),
            executable: false,
            size: Some(5),
        }
    );
    assert_eq!(
        entries[1].kind,
        TreeEntryKind::File {
            file_id: FileId::new(b"fb".to_vec()),
            executable: true,
            size: None,
        }
    );
    assert_eq!(
        entries[2].kind,
        TreeEntryKind::Symlink {
            symlink_id: SymlinkId::new(b"sc".to_vec()),
            target: Some("a".to_owned()),
        }
    );
    assert_eq!(
        entries[3].kind,
        TreeEntryKind::Symlink {
            symlink_id: SymlinkId::new(b"sd".to_vec()),
            target: None,
        }
    );
    assert_eq!(
        entries[4].kind,
        TreeEntryKind::Tree {
            tree_id: TreeId::new(b"te".to_vec())
        }
    );
    // The workspace and the origin path travel with every request.
    assert!(
        daemon
            .fake
            .seen()
            .iter()
            .all(|line| line == "read_tree repo/default dir/sub")
    );

    // Page size 0 lets the server choose: here, everything at once.
    let page = client.read_tree(&ws(), "", &tree, "", 0).await.unwrap();
    assert_eq!(page.entries.len(), 5);
    assert_eq!(page.next_page_token, None);
}

/// A page of them has to look different from an empty one, which is an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_tree_counts_the_entries_of_unknown_kinds() {
    let daemon = Daemon::start();
    let unknown = |name: &str| TreeEntry {
        name: name.to_owned(),
        kind: None,
    };
    let entries = vec![unknown("a"), unknown("b"), file_entry("c", b"fc", None)];
    let trees = &daemon.fake.trees;
    trees.lock().unwrap().insert(b"t".to_vec(), entries);
    let client = connect(&daemon).await;
    let tree = TreeId::new(b"t".to_vec());

    let first = client.read_tree(&ws(), "", &tree, "", 2).await.unwrap();
    assert_eq!((first.entries.len(), first.skipped), (0, 2));
    let next = first.next_page_token.unwrap();
    let second = client.read_tree(&ws(), "", &tree, &next, 2).await.unwrap();
    assert_eq!((second.entries.len(), second.skipped), (1, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_tree_accepts_a_response_above_the_default_limit() {
    let daemon = Daemon::start();
    // About 6 MiB: over tonic's 4 MiB default decoding limit.
    let entries: Vec<_> = (0..60_000)
        .map(|i| file_entry(&format!("{i:0>90}"), b"f", Some(1)))
        .collect();
    daemon
        .fake
        .trees
        .lock()
        .unwrap()
        .insert(b"big".to_vec(), entries);
    let client = connect(&daemon).await;
    let page = client
        .read_tree(&ws(), "", &TreeId::new(b"big".to_vec()), "", 0)
        .await
        .unwrap();
    assert_eq!(page.entries.len(), 60_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_tree_errors_map_to_errnos() {
    let daemon = Daemon::start();
    daemon
        .fake
        .trees
        .lock()
        .unwrap()
        .insert(b"t".to_vec(), vec![file_entry("a", b"fa", None)]);
    let client = connect(&daemon).await;

    let error = client
        .read_tree(&ws(), "", &TreeId::new(b"nope".to_vec()), "", 0)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::DataLoss);
    assert_eq!(error.errno(), libc::EIO);

    let error = client
        .read_tree(&ws(), "", &TreeId::new(b"t".to_vec()), "garbage", 0)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::Internal);
    assert_eq!(error.errno(), libc::EIO);
}

/// A name the kernel cannot list (empty, `.`, `..`, or with `/` or NUL)
/// fails the ReadTree with EIO and names the bad entry, instead of reaching
/// a directory where one entry would make every `readdir` fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_tree_refuses_an_entry_with_an_invalid_name() {
    let daemon = Daemon::start();
    let bad_names = ["", ".", "..", "a/b", "/", "nul\0byte"];
    let problems = [
        "is empty",
        "is reserved",
        "is reserved",
        "contains '/'",
        "contains '/'",
        "contains NUL",
    ];
    for (i, name) in bad_names.iter().enumerate() {
        daemon.fake.trees.lock().unwrap().insert(
            format!("bad{i}").into_bytes(),
            vec![
                file_entry("ok", b"f", Some(1)),
                file_entry(name, b"f", Some(1)),
            ],
        );
    }
    let client = connect(&daemon).await;
    for (i, name) in bad_names.iter().enumerate() {
        let error = client
            .read_tree(
                &ws(),
                "dir",
                &TreeId::new(format!("bad{i}").into_bytes()),
                "",
                0,
            )
            .await
            .expect_err(&format!("{name:?} was accepted"));
        assert_eq!(error.kind(), VfsErrorKind::Internal, "{name:?}: {error}");
        assert_eq!(error.errno(), libc::EIO, "{name:?}");
        assert_eq!(
            error.message(),
            Some(
                format!(
                    "jj-daemon sent an entry named {name:?} in dir: the name {}, which no \
                     directory entry may have; the tree in jj-daemon's repository is corrupt, or \
                     jj-daemon is broken",
                    problems[i]
                )
                .as_str()
            )
        );
    }
    // At the root, the message names the root.
    let error = client
        .read_tree(&ws(), "", &TreeId::new(b"bad0".to_vec()), "", 0)
        .await
        .unwrap_err();
    assert!(
        error
            .message()
            .unwrap()
            .starts_with("jj-daemon sent an entry named \"\" in the workspace root: "),
        "{error}"
    );
    // Names that only look odd are fine.
    daemon.fake.trees.lock().unwrap().insert(
        b"odd".to_vec(),
        vec![
            file_entry("...", b"f", Some(1)),
            file_entry(".hidden", b"f", Some(1)),
            file_entry("a\\b", b"f", Some(1)),
            file_entry("sp ace", b"f", Some(1)),
        ],
    );
    let page = client
        .read_tree(&ws(), "", &TreeId::new(b"odd".to_vec()), "", 0)
        .await
        .unwrap();
    assert_eq!(page.entries.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stat_file_returns_the_size() {
    let daemon = Daemon::start();
    put_file(&daemon, b"f", pattern(1234));
    let client = connect(&daemon).await;
    let size = client
        .stat_file(&ws(), "x/y", &FileId::new(b"f".to_vec()))
        .await
        .unwrap();
    assert_eq!(size, 1234);
    assert_eq!(daemon.fake.seen(), ["stat_file repo/default x/y"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_file_whole_range_and_past_the_end() {
    let daemon = Daemon::start();
    // More than three of the fake's chunks.
    let data = pattern(3 * FAKE_READ_CHUNK + 123);
    put_file(&daemon, b"f", data.clone());
    let client = connect(&daemon).await;
    let id = FileId::new(b"f".to_vec());

    assert_eq!(
        client.read_file(&ws(), "f", &id, 0, None).await.unwrap(),
        data
    );
    assert_eq!(
        client
            .read_file(&ws(), "f", &id, 10, Some(2500))
            .await
            .unwrap(),
        data[10..2510]
    );
    assert_eq!(
        client.read_file(&ws(), "f", &id, 3000, None).await.unwrap(),
        data[3000..]
    );
    // Length beyond the end is cut short.
    assert_eq!(
        client
            .read_file(&ws(), "f", &id, 3100, Some(10_000))
            .await
            .unwrap(),
        data[3100..]
    );
    // Zero length and offsets at or past the end give nothing, not an error.
    assert!(
        client
            .read_file(&ws(), "f", &id, 5, Some(0))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        client
            .read_file(&ws(), "f", &id, data.len() as u64, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        client
            .read_file(&ws(), "f", &id, data.len() as u64 + 99, None)
            .await
            .unwrap()
            .is_empty()
    );
}

/// A reply with more bytes than asked for is EIO, not data to serve: the
/// client stops reading at the length, so a server that never ends the
/// stream cannot grow the buffer without bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_file_refuses_more_bytes_than_asked_for() {
    let daemon = Daemon::start();
    let data = pattern(3 * FAKE_READ_CHUNK);
    put_file(&daemon, b"f", data.clone());
    *daemon.fake.read_ignores_length.lock().unwrap() = true;
    let client = connect(&daemon).await;
    let id = FileId::new(b"f".to_vec());
    for (offset, length) in [(0, 0), (0, 10), (10, 1500), (0, 2999)] {
        let error = client
            .read_file(&ws(), "f", &id, offset, Some(length))
            .await
            .map(|data| data.len())
            .expect_err(&format!("offset {offset}, length {length} accepted"));
        assert_eq!(error.errno(), libc::EIO, "{error}");
        assert_eq!(error.kind(), VfsErrorKind::DataLoss, "{error}");
        assert!(error.to_string().contains("more than"), "{error}");
    }
    // Exactly the length asked for, or no length at all, is fine.
    assert_eq!(
        client
            .read_file(&ws(), "f", &id, 0, Some(3000))
            .await
            .unwrap(),
        data
    );
    assert_eq!(
        client.read_file(&ws(), "f", &id, 0, None).await.unwrap(),
        data
    );
}

/// A chunk over `MAX_CHUNK_BYTES` breaks the protocol: EIO.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_file_refuses_a_chunk_over_the_limit() {
    let daemon = Daemon::start();
    put_file(&daemon, b"f", pattern(CHUNK + 1));
    *daemon.fake.read_chunk.lock().unwrap() = Some(CHUNK + 1);
    let client = connect(&daemon).await;
    let error = client
        .read_file(&ws(), "f", &FileId::new(b"f".to_vec()), 0, None)
        .await
        .map(|data| data.len())
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert_eq!(error.kind(), VfsErrorKind::Internal, "{error}");
    assert!(error.to_string().contains("chunk"), "{error}");
    // A chunk of exactly the limit is fine.
    *daemon.fake.read_chunk.lock().unwrap() = Some(CHUNK);
    put_file(&daemon, b"g", pattern(CHUNK));
    assert_eq!(
        client
            .read_file(&ws(), "g", &FileId::new(b"g".to_vec()), 0, None)
            .await
            .unwrap(),
        pattern(CHUNK)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_file_of_a_missing_file_is_data_loss() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let error = client
        .read_file(&ws(), "f", &FileId::new(b"nope".to_vec()), 0, None)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::DataLoss);
    assert_eq!(error.errno(), libc::EIO);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_streams_several_chunks_and_reads_back() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let data = pattern(2 * CHUNK + CHUNK / 2);
    let id = client
        .write_file(
            &ws(),
            "dir/new.txt",
            Some(data.len() as u64),
            &mut data.as_slice(),
        )
        .await
        .unwrap();
    assert_eq!(
        *daemon.fake.write_chunks.lock().unwrap(),
        vec![vec![CHUNK, CHUNK, CHUNK / 2]]
    );
    assert_eq!(daemon.fake.seen(), ["write_file repo/default dir/new.txt"]);
    assert_eq!(
        client.stat_file(&ws(), "dir/new.txt", &id).await.unwrap(),
        data.len() as u64
    );
    assert_eq!(
        client
            .read_file(&ws(), "dir/new.txt", &id, 0, None)
            .await
            .unwrap(),
        data
    );

    // The same bytes give the same id.
    let again = client
        .write_file(
            &ws(),
            "other",
            Some(data.len() as u64),
            &mut data.as_slice(),
        )
        .await
        .unwrap();
    assert_eq!(again, id);
}

/// Calls made in a traced span carry its trace context, uploads (which run
/// in a task of their own) too, so that jj-daemon's spans for them join the
/// trace; calls outside a trace carry none.
#[tokio::test]
async fn calls_carry_the_current_trace_context() {
    use opentelemetry::trace::TraceContextExt as _;
    use opentelemetry::trace::TracerProvider as _;
    use tracing::Instrument as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    use tracing_subscriber::Layer as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::sink))
            .with(
                tracing_opentelemetry::layer()
                    .with_tracer(provider.tracer("test"))
                    .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                        metadata.name() == "control request"
                    })),
            ),
    );
    let data = pattern(CHUNK + 1);
    let write = |path| {
        let client = &client;
        let data = &data;
        async move {
            client
                .write_file(&ws(), path, Some(data.len() as u64), &mut data.as_slice())
                .await
                .unwrap()
        }
    };
    write("untraced").await;
    let span = tracing::info_span!("control request");
    let context = span.context().span().span_context().clone();
    async {
        let id = write("traced").await;
        client.stat_file(&ws(), "traced", &id).await.unwrap();
    }
    // A span that only the log sees must not hide the trace.
    .instrument(tracing::info_span!("walk"))
    .instrument(span)
    .await;

    let traceparent = format!("00-{}-{}-01", context.trace_id(), context.span_id());
    assert_eq!(
        *daemon.fake.traceparents.lock().unwrap(),
        [
            format!("write_file {traceparent}"),
            format!("stat_file {traceparent}"),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_of_empty_content_sends_only_the_header() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let id = client
        .write_file(&ws(), "empty", Some(0), &mut &b""[..])
        .await
        .unwrap();
    assert_eq!(
        *daemon.fake.write_chunks.lock().unwrap(),
        vec![Vec::<usize>::new()]
    );
    assert_eq!(client.stat_file(&ws(), "empty", &id).await.unwrap(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_announces_the_length_in_the_header() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let data = pattern(CHUNK + 17);
    client
        .write_file(&ws(), "f", Some(data.len() as u64), &mut data.as_slice())
        .await
        .unwrap();
    client
        .write_file(&ws(), "empty", Some(0), &mut &b""[..])
        .await
        .unwrap();
    client
        .write_file(&ws(), "unknown", None, &mut &b"abc"[..])
        .await
        .unwrap();
    assert_eq!(
        *daemon.fake.write_lengths.lock().unwrap(),
        [Some(data.len() as u64), Some(0), None]
    );
}

/// The content grew or shrank after its length was taken, as when a file
/// changes during its upload: the call fails without an id, and the server,
/// which checks the announced length, stores nothing. Content that grew must
/// be caught before its last announced byte is sent: the cancelled stream
/// reaches the server as a clean end, which would otherwise match the length.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_whose_content_differs_from_its_length_fails() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let cases = [
        (CHUNK as u64, CHUNK + 1),
        (CHUNK as u64 + 10, CHUNK + 5),
        (CHUNK as u64 + 10, CHUNK + 11),
        (2 * CHUNK as u64, CHUNK),
        (0, 1),
        (1, 0),
    ];
    for (done, (announced, actual)) in cases.into_iter().enumerate() {
        let data = pattern(actual);
        let error = client
            .write_file(&ws(), "f", Some(announced), &mut data.as_slice())
            .await
            .unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "{announced} vs {actual}");
        // A complete upload after the failed one, on the same connection.
        let sentinel = format!("sentinel {done}").into_bytes();
        client
            .write_file(
                &ws(),
                "sentinel",
                Some(sentinel.len() as u64),
                &mut sentinel.as_slice(),
            )
            .await
            .unwrap();
        daemon.fake.wait_for_writes_to_settle().await;
        assert_eq!(
            daemon.fake.files.lock().unwrap().len(),
            done + 1,
            "{announced} vs {actual}: the server stored the failed upload"
        );
    }
}

/// Yields `data`, then, on the next read, reports that the read is pending
/// on `probing` and waits for `gate` before it yields `more`: content that
/// grows exactly while the client checks for its end.
struct GatedReader {
    data: Vec<u8>,
    more: &'static [u8],
    probing: Option<tokio::sync::oneshot::Sender<()>>,
    gate: tokio::sync::oneshot::Receiver<()>,
}

impl AsyncRead for GatedReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.data.is_empty() {
            let len = self.data.len().min(buf.remaining());
            buf.put_slice(&self.data[..len]);
            self.data.drain(..len);
            return Poll::Ready(Ok(()));
        }
        if let Some(probing) = self.probing.take() {
            let _ = probing.send(());
        }
        if Pin::new(&mut self.gate).poll(cx).is_pending() {
            return Poll::Pending;
        }
        let len = self.more.len().min(buf.remaining());
        let more = self.more;
        buf.put_slice(&more[..len]);
        self.more = &more[len..];
        Poll::Ready(Ok(()))
    }
}

/// Content that grows only after all its announced bytes were read, as when
/// a file is appended to during its upload. The client must check for the
/// end before it sends the last announced byte: the server would otherwise
/// see a stream whose size matches the header end cleanly when the client
/// cancels.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_of_content_that_grows_late_stores_nothing() {
    let daemon = Daemon::start();
    let client = Arc::new(connect(&daemon).await);
    let (probing, probed) = tokio::sync::oneshot::channel();
    let (open_gate, gate) = tokio::sync::oneshot::channel();
    let mut reader = GatedReader {
        data: pattern(CHUNK),
        more: b"more",
        probing: Some(probing),
        gate,
    };
    let upload = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .write_file(&ws(), "f", Some(CHUNK as u64), &mut reader)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), probed)
        .await
        .expect("the client never checked for the end of the content")
        .unwrap();
    // The chunk that completes the length waits for the end-of-content
    // check: none of the data is on the request stream yet.
    assert_eq!(
        client.queued_upload_bytes(),
        0,
        "the last announced chunk left before the end-of-content check"
    );
    assert!(!upload.is_finished());
    open_gate.send(()).unwrap();
    let error = upload.await.unwrap().unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    client
        .write_file(&ws(), "sentinel", Some(1), &mut &b"s"[..])
        .await
        .unwrap();
    daemon.fake.wait_for_writes_to_settle().await;
    // A stream that ended at all ended short of the announced length.
    let ends = daemon.fake.write_stream_ends.lock().unwrap().clone();
    assert!(
        ends.iter().all(|&end| end < CHUNK),
        "a stream carried every announced byte: {ends:?}"
    );
    assert_eq!(daemon.fake.files.lock().unwrap().len(), 1);
}

/// Yields `remaining` bytes, then fails.
struct FailingReader {
    remaining: usize,
}

impl AsyncRead for FailingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.remaining == 0 {
            return Poll::Ready(Err(io::Error::other("disk on fire")));
        }
        let len = self.remaining.min(buf.remaining()).min(64 * 1024);
        buf.put_slice(&vec![7; len]);
        self.remaining -= len;
        Poll::Ready(Ok(()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_with_a_failing_reader_fails_without_an_id() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let error = client
        .write_file(
            &ws(),
            "f",
            None,
            &mut FailingReader {
                remaining: CHUNK + 100,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    // All a client can check is that it gets an error and no id. The server
    // may still store the bytes that arrived under their own content id,
    // because hyper turns the cancelled stream into a clean end of the body, so
    // nothing is asserted about the fake's storage. With no length in the
    // header, the server cannot detect the partial upload; with one, it can
    // (see `write_file_whose_content_differs_from_its_length_fails`).
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_answered_before_the_end_of_the_content_is_an_error() {
    use tokio::io::AsyncWriteExt as _;
    let daemon = Daemon::start();
    *daemon.fake.write_answers_early.lock().unwrap() = true;
    let client = connect(&daemon).await;
    // The content ends 500 ms after its first bytes, long after the fake has
    // answered, so the answer is early however the tasks are scheduled.
    let (mut writer, mut reader) = tokio::io::duplex(64 * 1024);
    let feeder = tokio::spawn(async move {
        writer.write_all(&pattern(1000)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Dropping the writer ends the content.
    });
    let error = client
        .write_file(&ws(), "f", None, &mut reader)
        .await
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    feeder.await.unwrap();
}

/// A client of the in-memory fake, which holds `data` as the file `f`: for the
/// tests of deadlines, on a paused clock. They count the time that the fake
/// waits between chunks, and not how long a busy machine took for them, so a
/// slow machine can't stretch a gap past the deadline.
async fn paused_client(timeout: Duration, data: Vec<u8>) -> (MemoryDaemon, GrpcCasClient) {
    let (daemon, channel) = MemoryDaemon::start().await;
    daemon
        .fake
        .files
        .lock()
        .unwrap()
        .insert(b"f".to_vec(), data);
    let socket = PathBuf::from("/nonexistent/jj-daemon.sock");
    let client = GrpcCasClient::connect_over(channel, socket, timeout)
        .await
        .unwrap();
    (daemon, client)
}

#[tokio::test(start_paused = true)]
async fn read_file_is_not_cut_off_while_chunks_keep_coming() {
    let data = pattern(6 * FAKE_READ_CHUNK);
    let (daemon, client) = paused_client(Duration::from_millis(300), data.clone()).await;
    // Six chunks of 100 ms: 600 ms in all, twice the idle deadline.
    *daemon.fake.read_delay.lock().unwrap() = Duration::from_millis(100);
    let id = FileId::new(b"f".to_vec());
    let started = tokio::time::Instant::now();
    assert_eq!(
        client.read_file(&ws(), "f", &id, 0, None).await.unwrap(),
        data
    );
    assert!(started.elapsed() > Duration::from_millis(300));
}

/// Empty chunks carry no data but restart the idle deadline, so a reply
/// that jj-daemon keeps alive while it waits for a download is not cut off.
#[tokio::test(start_paused = true)]
async fn read_file_empty_chunks_restart_the_idle_deadline() {
    let data = pattern(FAKE_READ_CHUNK + 10);
    let (daemon, client) = paused_client(Duration::from_millis(300), data.clone()).await;
    // Five empty chunks of 100 ms before the data: more than the deadline.
    *daemon.fake.read_empty_chunks.lock().unwrap() = 5;
    *daemon.fake.read_delay.lock().unwrap() = Duration::from_millis(100);
    let id = FileId::new(b"f".to_vec());
    let started = tokio::time::Instant::now();
    assert_eq!(
        client.read_file(&ws(), "f", &id, 0, None).await.unwrap(),
        data
    );
    assert!(started.elapsed() > Duration::from_millis(300));
}

/// A download that keeps moving past the old budget of 1 MiB/s is not cut
/// off: empty chunks, each within the idle deadline, for longer than 12 call
/// deadlines plus 1 s per MiB of a 1 MiB file, and then the content. The
/// fetch deadline (64 KiB/s) is far past that.
#[tokio::test(start_paused = true)]
async fn read_file_empty_chunks_past_the_old_budget_still_end_with_the_content() {
    let data = pattern(10);
    let timeout = Duration::from_millis(100);
    let (daemon, client) = paused_client(timeout, data.clone()).await;
    let size = 1 << 20;
    let old_deadline = timeout * 12 + Duration::from_secs(1);
    // 3 s of empty chunks: past the old 2.2 s, within the new 17.2 s.
    *daemon.fake.read_empty_chunks.lock().unwrap() = 100;
    *daemon.fake.read_delay.lock().unwrap() = Duration::from_millis(30);
    let started = tokio::time::Instant::now();
    let read = client
        .read_file_sized(&ws(), "f", &FileId::new(b"f".to_vec()), 0, None, Some(size))
        .await
        .unwrap();
    assert_eq!(read, data);
    assert!(started.elapsed() > old_deadline, "{:?}", started.elapsed());
}

/// Empty chunks restart the idle deadline, but not past the fetch deadline:
/// a jj-daemon that keeps sending them fails the read with `EIO` rather
/// than hang it.
#[tokio::test(start_paused = true)]
async fn read_file_empty_chunks_end_at_the_fetch_deadline() {
    let timeout = Duration::from_millis(100);
    let (daemon, client) = paused_client(timeout, pattern(10)).await;
    // 30 s of empty chunks, each well within the idle deadline.
    *daemon.fake.read_empty_chunks.lock().unwrap() = 1000;
    *daemon.fake.read_delay.lock().unwrap() = Duration::from_millis(30);
    let started = tokio::time::Instant::now();
    let error = client
        .read_file_sized(&ws(), "f", &FileId::new(b"f".to_vec()), 0, None, Some(10))
        .await
        .map(|data| data.len())
        .unwrap_err();
    let elapsed = started.elapsed();
    let deadline = fetch_deadline(timeout, Some(10));
    // tokio rounds a timer up to the next millisecond.
    assert!(elapsed >= deadline, "{elapsed:?}");
    assert!(
        elapsed <= deadline + Duration::from_millis(1),
        "{elapsed:?}"
    );
    assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded);
    assert!(!Silent::caused(&error), "it was not silent");
    assert_eq!(error.errno(), libc::EIO);
}

/// 2 min plus 1 s per 64 KiB of the size; 1 h without one.
#[test]
fn fetch_deadline_scales_with_the_size() {
    assert_eq!(
        fetch_deadline(CALL_TIMEOUT, Some(0)),
        Duration::from_secs(120)
    );
    assert_eq!(
        fetch_deadline(CALL_TIMEOUT, Some(1 << 30)),
        Duration::from_secs(120 + (1 << 14))
    );
    assert_eq!(
        fetch_deadline(CALL_TIMEOUT, None),
        Duration::from_secs(3600)
    );
}

#[tokio::test(start_paused = true)]
async fn read_file_that_stalls_mid_stream_hits_the_idle_deadline() {
    let timeout = Duration::from_millis(300);
    let (daemon, client) = paused_client(timeout, pattern(6 * FAKE_READ_CHUNK)).await;
    // Two chunks, 100 ms apart, and then none.
    *daemon.fake.read_stall_after.lock().unwrap() = Some(2);
    *daemon.fake.read_delay.lock().unwrap() = Duration::from_millis(100);
    let started = tokio::time::Instant::now();
    let error = client
        .read_file(&ws(), "f", &FileId::new(b"f".to_vec()), 0, None)
        .await
        .map(|data| data.len())
        .unwrap_err();
    // One idle deadline after the second chunk: so both chunks came, and each
    // restarted the deadline.
    let elapsed = started.elapsed();
    let expected = Duration::from_millis(200) + timeout;
    assert!(elapsed >= expected, "{elapsed:?}");
    assert!(
        elapsed <= expected + Duration::from_millis(1),
        "{elapsed:?}"
    );
    assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded);
    assert_eq!(error.errno(), libc::EIO);
    assert!(Silent::caused(&error), "it was silent");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn symlinks_round_trip() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let id = client.write_symlink(&ws(), "l", "../target").await.unwrap();
    assert_eq!(
        client.read_symlink(&ws(), "l", &id).await.unwrap(),
        "../target"
    );
    let error = client
        .read_symlink(&ws(), "l", &SymlinkId::new(b"nope".to_vec()))
        .await
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
}

#[test]
fn status_codes_map_as_the_proto_documents() {
    let cases = [
        (Code::NotFound, libc::EIO),
        (Code::InvalidArgument, libc::EIO),
        (Code::Unavailable, libc::EIO),
        (Code::DeadlineExceeded, libc::EIO),
        (Code::FailedPrecondition, libc::EIO),
        (Code::PermissionDenied, libc::EIO),
        (Code::Internal, libc::EIO),
        (Code::Unknown, libc::EIO),
        (Code::Unimplemented, libc::EIO),
    ];
    for (code, errno) in cases {
        let error = status_to_vfs_error(&tonic::Status::new(code, "x"));
        assert_eq!(error.errno(), errno, "{code:?}");
    }
    assert_eq!(
        status_to_vfs_error(&tonic::Status::not_found("x")).kind(),
        VfsErrorKind::DataLoss
    );
    assert_eq!(
        status_to_vfs_error(&tonic::Status::invalid_argument("x")).kind(),
        VfsErrorKind::Internal
    );
    assert_eq!(
        status_to_vfs_error(&tonic::Status::failed_precondition("x")).kind(),
        VfsErrorKind::FailedPrecondition
    );
}

/// Only a jj-daemon that is down, restarting or slow is transient (kind
/// `Unavailable` or `DeadlineExceeded`): a directory whose read failed that
/// way reads again later. Every other failure has kind `Internal`, or
/// `DataLoss` for a corrupt object (errno EIO both), so it is cached, not
/// retried on every access.
#[test]
fn only_an_unreachable_or_slow_daemon_is_transient() {
    for (code, kind) in [
        (Code::Unavailable, VfsErrorKind::Unavailable),
        (Code::DeadlineExceeded, VfsErrorKind::DeadlineExceeded),
        (Code::Internal, VfsErrorKind::Internal),
        (Code::Unknown, VfsErrorKind::Internal),
        (Code::Unimplemented, VfsErrorKind::Internal),
        (Code::ResourceExhausted, VfsErrorKind::Internal),
        (Code::OutOfRange, VfsErrorKind::Internal),
        (Code::PermissionDenied, VfsErrorKind::Internal),
        (Code::DataLoss, VfsErrorKind::DataLoss),
        (Code::Aborted, VfsErrorKind::Internal),
    ] {
        let error = status_to_vfs_error(&tonic::Status::new(code, "x"));
        assert_eq!(error.kind(), kind, "{code:?}");
        assert_eq!(error.errno(), libc::EIO, "{code:?}");
    }
    // A broken connection surfaces from tonic as UNKNOWN with the transport
    // error as its source: transient.
    let broken = tonic::Status::from_error(Box::new(std::io::Error::new(
        std::io::ErrorKind::ConnectionReset,
        "h2 protocol error: error reading a body from connection",
    )));
    assert_eq!(broken.code(), Code::Unknown);
    assert_eq!(
        status_to_vfs_error(&broken).kind(),
        VfsErrorKind::Unavailable
    );
}

/// tonic builds a status from a local transport error with that error as its
/// source, whatever code it picks: CANCELLED when hyper cancels a request
/// queued on a connection that closed, INTERNAL, RESOURCE_EXHAUSTED or
/// PERMISSION_DENIED for an h2 reset or GOAWAY. Such a status means the
/// connection to jj-daemon broke, so it is transient. A status decoded from
/// jj-daemon's trailers has no source and keeps its meaning.
#[test]
fn a_status_from_a_local_transport_error_is_transient_whatever_its_code() {
    let with_source = |code: Code| {
        let mut status = tonic::Status::new(code, "transport");
        status.set_source(std::sync::Arc::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection closed",
        )));
        status
    };
    for code in [
        Code::Cancelled,
        Code::Internal,
        Code::ResourceExhausted,
        Code::PermissionDenied,
        Code::Unknown,
        Code::Unavailable,
    ] {
        let error = status_to_vfs_error(&with_source(code));
        assert_eq!(error.kind(), VfsErrorKind::Unavailable, "{code:?}");
        assert_eq!(error.errno(), libc::EIO, "{code:?}");
    }
    assert_eq!(
        status_to_vfs_error(&with_source(Code::DeadlineExceeded)).kind(),
        VfsErrorKind::DeadlineExceeded
    );
    // From the server: no source.
    assert_eq!(
        status_to_vfs_error(&tonic::Status::internal("corrupt object")).kind(),
        VfsErrorKind::Internal
    );
    assert_eq!(
        status_to_vfs_error(&tonic::Status::cancelled("x")).kind(),
        VfsErrorKind::Internal
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn other_statuses_surface_as_eio() {
    let daemon = Daemon::start();
    put_file(&daemon, b"f", vec![1]);
    let client = connect(&daemon).await;
    for code in [Code::Unavailable, Code::Internal, Code::PermissionDenied] {
        *daemon.fake.stat_status.lock().unwrap() = Some(code);
        let error = client
            .stat_file(&ws(), "f", &FileId::new(b"f".to_vec()))
            .await
            .unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "{code:?}");
    }
}

/// Every fetch of the object behind an existing name (a tree, a file's size
/// or bytes, a symlink's target) that jj-daemon fails is `EIO`, whatever the
/// status: `NOT_FOUND` keeps its cause as kind `DataLoss`, `INVALID_ARGUMENT`
/// as `Internal`, and the transient ones keep theirs. Never `ENOENT`, which
/// the kernel would keep as a negative entry for a name that exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_failed_fetch_is_eio_whatever_the_status() {
    let daemon = Daemon::start();
    put_file(&daemon, b"f", vec![1, 2, 3]);
    daemon
        .fake
        .trees
        .lock()
        .unwrap()
        .insert(b"t".to_vec(), vec![file_entry("a", b"f", Some(3))]);
    daemon
        .fake
        .symlinks
        .lock()
        .unwrap()
        .insert(b"s".to_vec(), "a".to_owned());
    let client = connect(&daemon).await;
    let fake = &daemon.fake;
    for (code, kind) in [
        (Code::NotFound, VfsErrorKind::DataLoss),
        (Code::InvalidArgument, VfsErrorKind::Internal),
        (Code::Unavailable, VfsErrorKind::Unavailable),
        (Code::DeadlineExceeded, VfsErrorKind::DeadlineExceeded),
        (Code::Internal, VfsErrorKind::Internal),
    ] {
        *fake.read_tree_status.lock().unwrap() = Some(code);
        *fake.stat_status.lock().unwrap() = Some(code);
        *fake.read_file_status.lock().unwrap() = Some(code);
        *fake.read_symlink_status.lock().unwrap() = Some(code);
        let errors = [
            (
                "ReadTree",
                client
                    .read_tree(&ws(), "", &TreeId::new(b"t".to_vec()), "", 0)
                    .await
                    .map(|_| ())
                    .unwrap_err(),
            ),
            (
                "StatFile",
                client
                    .stat_file(&ws(), "a", &FileId::new(b"f".to_vec()))
                    .await
                    .map(|_| ())
                    .unwrap_err(),
            ),
            (
                "ReadFile",
                client
                    .read_file(&ws(), "a", &FileId::new(b"f".to_vec()), 0, None)
                    .await
                    .map(|_| ())
                    .unwrap_err(),
            ),
            (
                "ReadSymlink",
                client
                    .read_symlink(&ws(), "l", &SymlinkId::new(b"s".to_vec()))
                    .await
                    .map(|_| ())
                    .unwrap_err(),
            ),
        ];
        for (rpc, error) in errors {
            assert_eq!(error.errno(), libc::EIO, "{rpc} {code:?}: {error}");
            assert_eq!(error.kind(), kind, "{rpc} {code:?}: {error}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_call_that_never_answers_hits_the_deadline() {
    let timeout = Duration::from_millis(300);
    let (daemon, client) = paused_client(timeout, Vec::new()).await;
    *daemon.fake.hang_read_symlink.lock().unwrap() = true;
    let started = tokio::time::Instant::now();
    // A watchdog of the test's own, far past the deadline: a call that ignores
    // its deadline fails here instead of hanging the test.
    let (workspace, id) = (ws(), SymlinkId::new(b"s".to_vec()));
    let read = client.read_symlink(&workspace, "l", &id);
    let error = tokio::time::timeout(Duration::from_secs(10), read)
        .await
        .expect("read_symlink did not end at its deadline")
        .unwrap_err();
    let elapsed = started.elapsed();
    assert!(elapsed >= timeout, "{elapsed:?}");
    assert!(elapsed <= timeout + Duration::from_millis(1), "{elapsed:?}");
    assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded);
    assert_eq!(error.errno(), libc::EIO);
    assert!(Silent::caused(&error), "it was silent");
    // The client still works afterwards.
    *daemon.fake.hang_read_symlink.lock().unwrap() = false;
    assert_eq!(
        client.write_symlink(&ws(), "l", "t").await.map(|_| ()).ok(),
        Some(())
    );
}

/// jj-daemon answers `WriteFile` only after it stored the whole content,
/// which takes longer for a larger file: the wait for the answer grows with
/// the bytes sent, so a large upload is not cut off by the fixed deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_upload_may_take_longer_than_the_deadline_to_answer() {
    let daemon = Daemon::start();
    // The fake answers 2.5 s after the stream ended, which is after the
    // client sent its last byte and started to wait: past the 2 s deadline
    // however slowly the upload went. The client waits 2 s plus 48 MiB at
    // 8 MiB/s, 8 s in all, which leaves 5.5 s for the last bytes still in
    // flight when it started to wait. On a loaded machine that took up to
    // 2.5 s, and sending one chunk up to 1 s, so the deadline and the size
    // leave both at least twice that.
    *daemon.fake.write_answer_delay.lock().unwrap() = Duration::from_millis(2500);
    let client = GrpcCasClient::connect_with_timeout(&daemon.socket, Duration::from_secs(2))
        .await
        .unwrap();
    let data = pattern(48 << 20);
    let id = client
        .write_file(&ws(), "big", Some(data.len() as u64), &mut data.as_slice())
        .await
        .unwrap();
    assert_eq!(
        daemon.fake.files.lock().unwrap().get(id.as_bytes()),
        Some(&data)
    );
}

/// The wait stays bounded: a small upload that is not answered in time
/// still fails with a deadline error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_small_upload_answered_too_late_hits_the_deadline() {
    let daemon = Daemon::start();
    *daemon.fake.write_answer_delay.lock().unwrap() = Duration::from_secs(2);
    let client = GrpcCasClient::connect_with_timeout(&daemon.socket, Duration::from_secs(1))
        .await
        .unwrap();
    let started = Instant::now();
    let error = client
        .write_file(&ws(), "small", Some(1), &mut &b"x"[..])
        .await
        .unwrap_err();
    // Cut off at 1 s, well before the answer at 2 s.
    assert!(started.elapsed() < Duration::from_millis(1900));
    assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded);
}

/// The first `io::Error` among the causes of `error`.
fn io_cause<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a io::Error> {
    let mut cause = error.source();
    while let Some(current) = cause {
        if let Some(io) = current.downcast_ref::<io::Error>() {
            return Some(io);
        }
        cause = current.source();
    }
    None
}

/// Starts jjfsd's connect (waiting up to 5 s for the socket) on a task, with
/// `daemon` serving the workspace. Returns the task, which ends with the root
/// tree, and a receiver of the kind of every retried probe error.
fn spawn_wait(
    daemon: &Daemon,
) -> (
    tokio::task::JoinHandle<core_vfs_reimpl::error::VfsResult<TreeId>>,
    tokio::sync::mpsc::UnboundedReceiver<Option<io::ErrorKind>>,
) {
    *daemon.fake.workspaces.lock().unwrap() = vec![WorkspaceInfo {
        workspace: Some(jjfsd_proto::v1alpha::WorkspaceRef {
            repository_id: "repo".to_owned(),
            workspace_name: "default".to_owned(),
        }),
        root_tree_id: b"root".to_vec(),
        operation_id: b"op".to_vec(),
    }];
    let (retried, retries) = tokio::sync::mpsc::unbounded_channel();
    let socket = daemon.socket.clone();
    let task = tokio::spawn(async move {
        let connected = connect_within(&socket, &ws(), Duration::from_secs(5), |error| {
            let _ = retried.send(io_cause(error).map(io::Error::kind));
        })
        .await?;
        Ok(connected.root_tree_id)
    });
    (task, retries)
}

/// A jj-daemon that binds its socket only after jjfsd started is waited
/// for, and jjfsd then connects and finds its workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_waits_for_a_socket_bound_late() {
    let mut daemon = Daemon::start();
    daemon.stop();
    let (task, mut retries) = spawn_wait(&daemon);
    let kind = tokio::time::timeout(Duration::from_secs(5), retries.recv())
        .await
        .expect("no probe failed within 5 s");
    assert_eq!(kind, Some(Some(io::ErrorKind::NotFound)));
    daemon.restart();
    let root_tree_id = task.await.unwrap().unwrap();
    assert_eq!(root_tree_id, TreeId::new(b"root".to_vec()));
}

/// A stale socket file, left by a jj-daemon that died, refuses: that is
/// waited out too, until a new jj-daemon binds there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_waits_out_a_stale_socket() {
    let mut daemon = Daemon::start();
    daemon.stop();
    // Bound and closed: the file stays, and connecting to it is refused.
    drop(std::os::unix::net::UnixListener::bind(&daemon.socket).unwrap());
    let (task, mut retries) = spawn_wait(&daemon);
    let kind = tokio::time::timeout(Duration::from_secs(5), retries.recv())
        .await
        .expect("no probe failed within 5 s");
    assert_eq!(kind, Some(Some(io::ErrorKind::ConnectionRefused)));
    std::fs::remove_file(&daemon.socket).unwrap();
    daemon.restart();
    task.await.unwrap().unwrap();
}

/// A socket that never appears fails the start after the wait, with an
/// error that names the socket and keeps the cause.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_gives_up_on_a_socket_never_bound() {
    let mut daemon = Daemon::start();
    daemon.stop();
    let started = Instant::now();
    let workspace = ws();
    let connecting = connect_within(
        &daemon.socket,
        &workspace,
        Duration::from_millis(300),
        |_| {},
    );
    let error = match tokio::time::timeout(Duration::from_secs(5), connecting)
        .await
        .expect("the wait did not end within 5 s")
    {
        Ok(_) => panic!("connected to a socket that does not exist"),
        Err(error) => error,
    };
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(error.kind(), VfsErrorKind::Unavailable);
    assert!(
        error
            .message()
            .unwrap()
            .contains(&daemon.socket.display().to_string()),
        "{error}"
    );
    assert_eq!(
        io_cause(&error).map(io::Error::kind),
        Some(io::ErrorKind::NotFound),
        "{error}"
    );
}

/// A socket refused for good (its directory is open to others) fails at
/// once, without waiting, and keeps the original error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_fails_fast_on_an_untrusted_socket() {
    use std::os::unix::fs::PermissionsExt as _;

    let daemon = Daemon::start();
    let dir = daemon.socket.parent().unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (task, mut retries) = spawn_wait(&daemon);
    let error = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("did not fail within 1 s")
        .unwrap()
        .unwrap_err();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(error.kind(), VfsErrorKind::Unavailable);
    assert_eq!(
        io_cause(&error).map(io::Error::kind),
        Some(io::ErrorKind::PermissionDenied),
        "{error}"
    );
    assert!(retries.try_recv().is_err(), "retried a permanent error");
}

/// A jj-daemon that accepts the connection and then goes away (it was
/// stopping) is not the end: the whole connect is tried again while the
/// wait lasts, and finds the jj-daemon that binds next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_tries_again_after_a_connection_closed_at_once() {
    let mut daemon = Daemon::start();
    daemon.stop();
    let listener = tokio::net::UnixListener::bind(&daemon.socket).unwrap();
    let (task, mut retries) = spawn_wait(&daemon);
    // Accepted, then closed before any answer, as by a jj-daemon that exits.
    let accepted = tokio::spawn(async move { drop(listener.accept().await.unwrap()) });
    tokio::time::timeout(Duration::from_secs(5), accepted)
        .await
        .expect("no connection within 5 s")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), retries.recv())
        .await
        .expect("the closed connection was not retried within 5 s")
        .unwrap();
    std::fs::remove_file(&daemon.socket).unwrap();
    daemon.restart();
    let root_tree_id = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .expect("did not connect within 10 s")
        .unwrap()
        .unwrap();
    assert_eq!(root_tree_id, TreeId::new(b"root".to_vec()));
}

/// A peer that accepts the connection and then says nothing (a frozen
/// jj-daemon) fails the start once the wait is over, not a call deadline
/// later, and is not reported as a socket nobody listens on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_gives_up_on_a_peer_that_never_answers() {
    let mut daemon = Daemon::start();
    daemon.stop();
    let listener = tokio::net::UnixListener::bind(&daemon.socket).unwrap();
    // Keeps every connection open, silent, until the test ends.
    let _silent = tokio::spawn(async move {
        let mut open = Vec::new();
        while let Ok((stream, _)) = listener.accept().await {
            open.push(stream);
        }
    });
    let started = Instant::now();
    let workspace = ws();
    let connecting = connect_within(&daemon.socket, &workspace, Duration::from_secs(1), |_| {});
    let error = match tokio::time::timeout(Duration::from_secs(5), connecting)
        .await
        .expect("the start did not end within 5 s")
    {
        Ok(_) => panic!("connected to a peer that never answers"),
        Err(error) => error,
    };
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded, "{error}");
    assert!(
        error
            .message()
            .unwrap()
            .contains(&daemon.socket.display().to_string()),
        "{error}"
    );
}

/// A socket not there yet in a directory open to others fails the start at
/// once as untrusted, as it would once there: waiting for it can't help.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_refuses_a_missing_socket_in_an_open_directory_at_once() {
    let dir = tempfile::tempdir().unwrap();
    chmod(dir.path(), 0o755);
    let socket = dir.path().join("jj-daemon.sock");
    let workspace = ws();
    let mut retried = 0;
    let connecting = connect_within(&socket, &workspace, Duration::from_secs(5), |_| {
        retried += 1
    });
    let error = match tokio::time::timeout(Duration::from_secs(1), connecting)
        .await
        .expect("waited for a socket in an untrusted directory")
    {
        Ok(_) => panic!("connected to a socket that does not exist"),
        Err(error) => error,
    };
    assert_eq!(retried, 0, "{error}");
    assert_eq!(
        io_cause(&error).map(io::Error::kind),
        Some(io::ErrorKind::PermissionDenied),
        "{error}"
    );
}

/// The error of a failed start adds no copy of its causes to its own
/// messages: they are shown once each, as causes (tonic's own chain may still
/// show the `io::Error` twice).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_start_shows_each_cause_once() {
    let mut daemon = Daemon::start();
    daemon.stop();
    let workspace = ws();
    let connecting = connect_within(
        &daemon.socket,
        &workspace,
        Duration::from_millis(200),
        |_| {},
    );
    let error = match connecting.await {
        Ok(_) => panic!("connected to a socket that does not exist"),
        Err(error) => error,
    };
    let cause = io_cause(&error).unwrap().to_string();
    let first: &(dyn std::error::Error + 'static) = &error;
    for frame in std::iter::successors(Some(first), |frame| frame.source())
        .filter_map(|frame| frame.downcast_ref::<VfsError>())
    {
        let message = frame.message().unwrap_or_default();
        assert!(!message.contains(&cause), "{message:?} in {error}");
    }
}

/// A jj-daemon that answers `Hello` as unavailable for the whole wait is not
/// reported as one that does not listen: the error keeps its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_gives_up_on_a_daemon_that_stays_unavailable() {
    let daemon = Daemon::start();
    *daemon.fake.hello_status.lock().unwrap() = Some(Code::Unavailable);
    let workspace = ws();
    let mut retried = 0;
    let Err(error) = connect_within(
        &daemon.socket,
        &workspace,
        Duration::from_millis(400),
        |_| retried += 1,
    )
    .await
    else {
        panic!("connected to a jj-daemon that is unavailable");
    };
    assert!(retried > 0, "{error}");
    assert_eq!(error.kind(), VfsErrorKind::Unavailable, "{error}");
    assert!(error.to_string().contains("unavailable"), "{error}");
}

/// The same with a jj-daemon that takes 100 ms to answer: the last try is
/// still waiting when the wait ends, and the error keeps the earlier answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_keeps_the_answer_of_a_slow_unavailable_daemon() {
    let daemon = Daemon::start();
    *daemon.fake.hello_status.lock().unwrap() = Some(Code::Unavailable);
    *daemon.fake.hello_delay.lock().unwrap() = Duration::from_millis(100);
    let workspace = ws();
    let mut retried = 0;
    let Err(error) = connect_within(
        &daemon.socket,
        &workspace,
        Duration::from_millis(400),
        |_| retried += 1,
    )
    .await
    else {
        panic!("connected to a jj-daemon that is unavailable");
    };
    assert!(retried > 0, "{error}");
    assert!(error.to_string().contains("unavailable"), "{error}");
}

/// A jj-daemon of another major version answered: the start fails at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_fails_at_once_on_another_major_version() {
    let daemon = Daemon::start();
    *daemon.fake.hello_major.lock().unwrap() = jjfsd_proto::PROTOCOL_VERSION.major + 1;
    let workspace = ws();
    let started = Instant::now();
    let mut retried = 0;
    let Err(error) = connect_within(&daemon.socket, &workspace, Duration::from_secs(5), |_| {
        retried += 1
    })
    .await
    else {
        panic!("connected to a jj-daemon of another major version");
    };
    assert_eq!(retried, 0, "{error}");
    assert_eq!(error.kind(), VfsErrorKind::FailedPrecondition, "{error}");
    assert!(started.elapsed() < Duration::from_secs(1), "{error}");
}

/// A jj-daemon whose `Hello` carries no version gave an answer: the start
/// fails at once instead of asking again for the whole wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_fails_at_once_on_a_hello_without_a_version() {
    let daemon = Daemon::start();
    *daemon.fake.hello_no_version.lock().unwrap() = true;
    let workspace = ws();
    let mut retried = 0;
    let Err(error) = connect_within(&daemon.socket, &workspace, Duration::from_secs(5), |_| {
        retried += 1
    })
    .await
    else {
        panic!("connected to a jj-daemon whose Hello has no version");
    };
    assert_eq!(retried, 0, "{error}");
    assert_ne!(error.kind(), VfsErrorKind::Unavailable, "{error}");
}

/// A dial error that is final at once (here a socket path under a regular
/// file) names the socket, so the user knows which --daemon-socket to fix.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_error_under_a_regular_file_names_the_socket() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("not-a-dir");
    std::fs::write(&file, b"").unwrap();
    let socket = file.join("jj-daemon.sock");
    let mut retried = 0;
    let Err(error) = connect_within(&socket, &ws(), Duration::from_secs(5), |_| retried += 1).await
    else {
        panic!("connected under a regular file");
    };
    assert_eq!(retried, 0, "{error}");
    assert!(
        error.to_string().contains(&socket.display().to_string()),
        "{error}"
    );
}
