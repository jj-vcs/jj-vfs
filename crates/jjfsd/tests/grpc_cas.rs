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

use std::io;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use std::time::Instant;

use core_vfs::error::VfsErrorKind;
use grpc_common::CHUNK;
use grpc_common::Daemon;
use grpc_common::FAKE_READ_CHUNK;
use jjfsd::cas::CasClient;
use jjfsd::cas::FileId;
use jjfsd::cas::SymlinkId;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::cas_grpc::status_to_vfs_error;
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
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
    assert_eq!(error.errno(), libc::ENOENT);

    let error = client
        .read_tree(&ws(), "", &TreeId::new(b"t".to_vec()), "garbage", 0)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::InvalidArgument);
    assert_eq!(error.errno(), libc::EINVAL);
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_file_of_a_missing_file_is_not_found() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let error = client
        .read_file(&ws(), "f", &FileId::new(b"nope".to_vec()), 0, None)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
    assert_eq!(error.errno(), libc::ENOENT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_streams_several_chunks_and_reads_back() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let data = pattern(2 * CHUNK + CHUNK / 2);
    let id = client
        .write_file(&ws(), "dir/new.txt", &mut data.as_slice())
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
        .write_file(&ws(), "other", &mut data.as_slice())
        .await
        .unwrap();
    assert_eq!(again, id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_file_of_empty_content_sends_only_the_header() {
    let daemon = Daemon::start();
    let client = connect(&daemon).await;
    let id = client
        .write_file(&ws(), "empty", &mut &b""[..])
        .await
        .unwrap();
    assert_eq!(
        *daemon.fake.write_chunks.lock().unwrap(),
        vec![Vec::<usize>::new()]
    );
    assert_eq!(client.stat_file(&ws(), "empty", &id).await.unwrap(), 0);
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
    // nothing is asserted about the fake's storage. Detecting a partial upload
    // on the server needs a protocol change (a length in the header, or a final
    // commit message).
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
        .write_file(&ws(), "f", &mut reader)
        .await
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    feeder.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_file_is_not_cut_off_while_chunks_keep_coming() {
    let daemon = Daemon::start();
    let data = pattern(6 * FAKE_READ_CHUNK);
    put_file(&daemon, b"f", data.clone());
    // Six chunks of 100 ms: 600 ms in all, twice the idle deadline.
    *daemon.fake.read_delay.lock().unwrap() = Duration::from_millis(100);
    let client = GrpcCasClient::connect_with_timeout(&daemon.socket, Duration::from_millis(300))
        .await
        .unwrap();
    let id = FileId::new(b"f".to_vec());
    let started = Instant::now();
    assert_eq!(
        client.read_file(&ws(), "f", &id, 0, None).await.unwrap(),
        data
    );
    assert!(started.elapsed() > Duration::from_millis(300));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_file_that_stalls_mid_stream_hits_the_idle_deadline() {
    let daemon = Daemon::start();
    put_file(&daemon, b"f", pattern(6 * FAKE_READ_CHUNK));
    *daemon.fake.read_stall_after.lock().unwrap() = Some(2);
    let client = GrpcCasClient::connect_with_timeout(&daemon.socket, Duration::from_millis(300))
        .await
        .unwrap();
    let started = Instant::now();
    let error = client
        .read_file(&ws(), "f", &FileId::new(b"f".to_vec()), 0, None)
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded);
    assert_eq!(error.errno(), libc::EIO);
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
    assert_eq!(error.errno(), libc::ENOENT);
}

#[test]
fn status_codes_map_as_the_proto_documents() {
    let cases = [
        (Code::NotFound, libc::ENOENT),
        (Code::InvalidArgument, libc::EINVAL),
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
        VfsErrorKind::NotFound
    );
    assert_eq!(
        status_to_vfs_error(&tonic::Status::invalid_argument("x")).kind(),
        VfsErrorKind::InvalidArgument
    );
    assert_eq!(
        status_to_vfs_error(&tonic::Status::failed_precondition("x")).kind(),
        VfsErrorKind::FailedPrecondition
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_never_answers_hits_the_deadline() {
    let daemon = Daemon::start();
    *daemon.fake.hang_read_symlink.lock().unwrap() = true;
    let client = GrpcCasClient::connect_with_timeout(&daemon.socket, Duration::from_millis(300))
        .await
        .unwrap();
    let started = Instant::now();
    let error = client
        .read_symlink(&ws(), "l", &SymlinkId::new(b"s".to_vec()))
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded);
    assert_eq!(error.errno(), libc::EIO);
    // The client still works afterwards.
    *daemon.fake.hang_read_symlink.lock().unwrap() = false;
    assert_eq!(
        client.write_symlink(&ws(), "l", "t").await.map(|_| ()).ok(),
        Some(())
    );
}
