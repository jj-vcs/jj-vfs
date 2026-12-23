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

//! `GrpcCasClient::open_content` against a scripted content socket next to
//! an in-process fake jj-daemon.

mod grpc_common;

use std::io::Write as _;
use std::mem::MaybeUninit;
use std::os::fd::AsFd as _;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::FileExt as _;
use std::time::Duration;
use std::time::Instant;

use core_vfs_reimpl::error::VfsResult;
use grpc_common::Daemon;
use jjfsd::cas::CasClient as _;
use jjfsd::cas::FileId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd_proto::content;
use jjfsd_proto::v1alpha::OpenContentError;
use jjfsd_proto::v1alpha::OpenContentFile;
use jjfsd_proto::v1alpha::OpenContentPending;
use jjfsd_proto::v1alpha::OpenContentRequest;
use jjfsd_proto::v1alpha::OpenContentResponse;
use jjfsd_proto::v1alpha::OpenContentUseReadFile;
use jjfsd_proto::v1alpha::open_content_response::Reply;
use prost::Message as _;
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixListener;
use tokio::net::UnixStream;

const TIMEOUT: Duration = Duration::from_millis(400);

fn ws() -> WorkspaceRef {
    WorkspaceRef::new("repo", "default")
}

fn file(size: u64) -> OpenContentResponse {
    OpenContentResponse {
        reply: Some(Reply::File(OpenContentFile { size })),
    }
}

fn pending() -> OpenContentResponse {
    OpenContentResponse {
        reply: Some(Reply::Pending(OpenContentPending {})),
    }
}

fn use_read_file() -> OpenContentResponse {
    OpenContentResponse {
        reply: Some(Reply::UseReadFile(OpenContentUseReadFile {})),
    }
}

fn temp_file(content: &[u8]) -> std::fs::File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(content).unwrap();
    file
}

/// A content socket where jj-daemon would put it, and a client of the
/// daemon with a short deadline.
async fn rig() -> (Daemon, UnixListener, GrpcCasClient) {
    let daemon = Daemon::start();
    let real = std::fs::canonicalize(&daemon.socket).unwrap();
    let listener = UnixListener::bind(content::socket_path(&real)).unwrap();
    let client = GrpcCasClient::connect_with_timeout(&daemon.socket, TIMEOUT)
        .await
        .unwrap();
    (daemon, listener, client)
}

/// Accepts one connection, reads the request, and sends `script`: frames
/// with their descriptors, each after its delay. Returns the request and
/// whether the client closed the connection afterwards.
async fn answer(
    listener: &UnixListener,
    script: Vec<(Duration, OpenContentResponse, Vec<BorrowedFd<'_>>)>,
) -> (OpenContentRequest, bool) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let (request, fds) =
        content::read_frame::<OpenContentRequest>(&stream, content::MAX_REQUEST_BYTES, 0)
            .await
            .unwrap();
    assert!(fds.is_empty());
    for (delay, reply, fds) in script {
        tokio::time::sleep(delay).await;
        send_with(&stream, &reply, &fds);
    }
    // A client that closes with a reply's bytes unread resets the
    // connection (Linux) rather than ending it.
    let closed = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut [0; 1]))
        .await
        .is_ok_and(|read| read.is_err() || read.is_ok_and(|n| n == 0));
    (request, closed)
}

/// One frame with any number of descriptors, in one `sendmsg`.
fn send_with(stream: &UnixStream, reply: &OpenContentResponse, fds: &[BorrowedFd<'_>]) {
    let body = reply.encode_to_vec();
    let mut frame = (body.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(&body);
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() {
        assert!(control.push(rustix::net::SendAncillaryMessage::ScmRights(fds)));
    }
    let sent = rustix::net::sendmsg(
        stream.as_fd(),
        &[std::io::IoSlice::new(&frame)],
        &mut control,
        rustix::net::SendFlags::empty(),
    )
    .unwrap();
    assert_eq!(sent, frame.len());
}

/// The size every handoff here is for, unless a test gives its own.
const SIZE: u64 = 1 << 20;

async fn open_sized(client: &GrpcCasClient, size: u64) -> VfsResult<Option<std::fs::File>> {
    client
        .open_content(&ws(), "dir/big", &FileId::new(b"id".to_vec()), size)
        .await
}

async fn open_result(client: &GrpcCasClient) -> VfsResult<Option<std::fs::File>> {
    open_sized(client, SIZE).await
}

async fn open(client: &GrpcCasClient) -> Option<std::fs::File> {
    open_result(client).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_reply_hands_over_its_descriptor_on_a_connection_of_its_own() {
    let (_daemon, listener, client) = rig().await;
    let cached = temp_file(b"cached bytes");
    let server = async {
        let mut requests = Vec::new();
        for _ in 0..2 {
            let script = vec![(Duration::ZERO, file(12), vec![cached.as_fd()])];
            let (request, closed) = answer(&listener, script).await;
            assert!(closed, "the client closes after the terminal reply");
            requests.push(request);
        }
        requests
    };
    let client_side = async {
        let first = open(&client).await.expect("a descriptor");
        let second = open(&client).await.expect("a descriptor");
        (first, second)
    };
    let (requests, (first, second)) = tokio::join!(server, client_side);
    let mut buffer = [0; 5];
    first.read_exact_at(&mut buffer, 7).unwrap();
    assert_eq!(&buffer, b"bytes");
    drop(second);
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert_eq!(request.repo_path, "dir/big");
        assert_eq!(request.file_id, b"id");
        let workspace = request.workspace.unwrap();
        assert_eq!(workspace.repository_id, "repo");
        assert_eq!(workspace.workspace_name, "default");
    }
}

/// Each `pending` restarts the deadline: three of them, each under it but
/// together past it, and then the descriptor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_replies_restart_the_deadline() {
    let (_daemon, listener, client) = rig().await;
    let cached = temp_file(b"late");
    let tick = TIMEOUT * 2 / 3;
    let script = vec![
        (tick, pending(), vec![]),
        (tick, pending(), vec![]),
        (tick, pending(), vec![]),
        (tick, file(4), vec![cached.as_fd()]),
    ];
    let (_, opened) = tokio::join!(answer(&listener, script), open(&client));
    assert!(opened.is_some());
}

/// A jj-daemon that sends nothing for a whole deadline after the request
/// has a download that doesn't move (it sends `pending` within a tick of
/// any progress): the handoff fails with `EIO`, as `ReadFile` would after
/// the same silence, rather than wait for it again through `ReadFile`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silence_past_the_deadline_is_an_eio_error() {
    let (_daemon, listener, client) = rig().await;
    let started = Instant::now();
    let (_, opened) = tokio::join!(
        async {
            let (stream, _) = listener.accept().await.unwrap();
            // Hold the connection, answer nothing.
            tokio::time::sleep(TIMEOUT * 3).await;
            drop(stream);
        },
        async {
            let opened = open_result(&client).await;
            assert!(started.elapsed() < TIMEOUT * 2, "{:?}", started.elapsed());
            opened
        }
    );
    let error = opened.unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert!(jjfsd::cas_grpc::Silent::caused(&error), "it was silent");
}

/// Content jj-daemon could not fetch is an `EIO` error with its status, not
/// `None`: the caller doesn't wait for it again through `ReadFile`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_reply_is_an_eio_error() {
    let (_daemon, listener, client) = rig().await;
    let error = OpenContentResponse {
        reply: Some(Reply::Error(OpenContentError {
            code: tonic::Code::Unavailable as i32,
            message: "jj-server sent nothing for 60 s".to_owned(),
        })),
    };
    let script = vec![
        (Duration::ZERO, pending(), vec![]),
        (Duration::ZERO, error, vec![]),
    ];
    let ((_, closed), opened) = tokio::join!(answer(&listener, script), open_result(&client));
    let error = opened.unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert!(error.to_string().contains("sent nothing"), "{error}");
    assert!(closed);
}

/// An `error` reply gets the errno `ReadFile` would have failed with for
/// its status: `NOT_FOUND` is `EIO`, as every status is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_reply_gets_the_errno_of_its_status() {
    let (_daemon, listener, client) = rig().await;
    // Every code but OK, which is no error.
    for code in (1..=16).map(tonic::Code::from_i32) {
        let error = OpenContentResponse {
            reply: Some(Reply::Error(OpenContentError {
                code: code as i32,
                message: "no such file in the store".to_owned(),
            })),
        };
        let script = vec![(Duration::ZERO, error, vec![])];
        let (_, opened) = tokio::join!(answer(&listener, script), open_result(&client));
        let error = opened.unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "{code:?}: {error}");
        let status = tonic::Status::new(code, "x");
        let read_file = jjfsd::cas_grpc::status_to_vfs_error(&status);
        assert_eq!(error.kind(), read_file.kind(), "{code:?}: {error}");
    }
}

/// A download that keeps moving past the old budget of 1 MiB/s is not cut
/// off: `pending` replies, each within the deadline, for longer than 12 call
/// deadlines plus 1 s per MiB, and then the descriptor. The handoff deadline
/// (64 KiB/s) is far past that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_replies_past_the_old_budget_still_hand_over() {
    let (_daemon, listener, client) = rig().await;
    let cached = temp_file(b"late");
    let old_deadline = TIMEOUT * 12 + Duration::from_secs(SIZE >> 20);
    let tick = TIMEOUT / 2;
    let ticks = (old_deadline + TIMEOUT).as_millis() / tick.as_millis() + 1;
    let mut script: Vec<_> = (0..ticks).map(|_| (tick, pending(), vec![])).collect();
    script.push((Duration::ZERO, file(4), vec![cached.as_fd()]));
    let started = Instant::now();
    let (_, opened) = tokio::join!(answer(&listener, script), open(&client));
    assert!(opened.is_some());
    assert!(started.elapsed() > old_deadline, "{:?}", started.elapsed());
}

/// `pending` replies restart the deadline of each frame, but not past the
/// handoff's own deadline (`fetch_deadline` of the size): a jj-daemon that
/// keeps sending them fails the handoff with `EIO` rather than hold it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_replies_end_at_the_handoff_deadline() {
    let (_daemon, listener, client) = rig().await;
    let size = 4;
    let overall = jjfsd::cas_grpc::fetch_deadline(TIMEOUT, Some(size));
    let started = Instant::now();
    let (_, opened) = tokio::join!(
        async {
            let (stream, _) = listener.accept().await.unwrap();
            let deadline = started + overall * 2;
            while Instant::now() < deadline {
                tokio::time::sleep(TIMEOUT / 4).await;
                let body = pending().encode_to_vec();
                let mut frame = (body.len() as u32).to_le_bytes().to_vec();
                frame.extend_from_slice(&body);
                if stream.try_write(&frame).is_err() {
                    break;
                }
            }
        },
        async {
            let opened = open_sized(&client, size).await;
            let elapsed = started.elapsed();
            assert!(elapsed < overall + TIMEOUT, "{elapsed:?}");
            opened
        }
    );
    let error = opened.unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert!(
        !jjfsd::cas_grpc::Silent::caused(&error),
        "it was not silent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn use_read_file_or_no_content_socket_gives_none() {
    let (daemon, listener, client) = rig().await;
    let script = vec![(Duration::ZERO, use_read_file(), vec![])];
    let ((_, closed), opened) = tokio::join!(answer(&listener, script), open(&client));
    assert!(opened.is_none());
    assert!(closed);

    let real = std::fs::canonicalize(&daemon.socket).unwrap();
    drop(listener);
    std::fs::remove_file(content::socket_path(&real)).unwrap();
    assert!(open(&client).await.is_none());
}

/// Any reply that breaks the descriptor contract closes the connection and
/// gives `None`: two descriptors (the frame reader refuses more than one),
/// one on `pending` or on `use_read_file`, none on `file`, and one whose
/// length is not the reply's size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_that_breaks_the_descriptor_contract_gives_none() {
    let (_daemon, listener, client) = rig().await;
    let cached = temp_file(b"four");
    let other = temp_file(b"four");
    let scripts = [
        (
            "two descriptors",
            file(4),
            vec![cached.as_fd(), other.as_fd()],
        ),
        ("a descriptor on pending", pending(), vec![cached.as_fd()]),
        (
            "a descriptor on use_read_file",
            use_read_file(),
            vec![cached.as_fd()],
        ),
        ("no descriptor on file", file(4), vec![]),
        ("another length", file(5), vec![cached.as_fd()]),
    ];
    for (what, reply, fds) in scripts {
        let script = vec![(Duration::ZERO, reply, fds)];
        let ((_, closed), opened) = tokio::join!(answer(&listener, script), open(&client));
        assert!(opened.is_none(), "{what}");
        assert!(closed, "{what}: the client closes the connection");
    }
}
