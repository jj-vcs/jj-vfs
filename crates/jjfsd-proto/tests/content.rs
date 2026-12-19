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

//! Frames of the content socket over a socket pair.

use std::io::Read as _;
use std::io::Seek as _;
use std::io::Write as _;
use std::mem::MaybeUninit;
use std::os::fd::AsFd as _;
use std::os::fd::BorrowedFd;
use std::time::Duration;

use jjfsd_proto::content::MAX_REQUEST_BYTES;
use jjfsd_proto::content::MAX_RESPONSE_BYTES;
use jjfsd_proto::content::read_frame;
use jjfsd_proto::content::write_frame;
use jjfsd_proto::v1alpha::OpenContentFile;
use jjfsd_proto::v1alpha::OpenContentRequest;
use jjfsd_proto::v1alpha::OpenContentResponse;
use jjfsd_proto::v1alpha::open_content_response::Reply;
use prost::Message as _;
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;

fn file_reply(size: u64) -> OpenContentResponse {
    OpenContentResponse {
        reply: Some(Reply::File(OpenContentFile { size })),
    }
}

#[tokio::test]
async fn a_frame_carries_its_message_and_at_most_its_descriptor() {
    let (a, b) = UnixStream::pair().unwrap();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"content").unwrap();
    write_frame(&a, &file_reply(7), Some(file.as_fd()))
        .await
        .unwrap();
    write_frame(&a, &file_reply(8), None).await.unwrap();

    let (reply, fds) = read_frame::<OpenContentResponse>(&b, MAX_RESPONSE_BYTES, 1)
        .await
        .unwrap();
    assert_eq!(reply, file_reply(7));
    assert_eq!(fds.len(), 1);
    let mut received = std::fs::File::from(fds.into_iter().next().unwrap());
    let mut text = String::new();
    received.rewind().unwrap();
    received.read_to_string(&mut text).unwrap();
    assert_eq!(text, "content");

    let (reply, fds) = read_frame::<OpenContentResponse>(&b, MAX_RESPONSE_BYTES, 1)
        .await
        .unwrap();
    assert_eq!(reply, file_reply(8));
    assert!(fds.is_empty());
}

#[tokio::test]
async fn a_frame_over_the_bound_fails() {
    let (a, b) = UnixStream::pair().unwrap();
    let request = OpenContentRequest {
        workspace: None,
        repo_path: "x".repeat(100),
        file_id: vec![1],
    };
    write_frame(&a, &request, None).await.unwrap();
    let error = read_frame::<OpenContentRequest>(&b, 100, 0)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
}

#[tokio::test]
async fn a_truncated_frame_fails() {
    let (mut a, b) = UnixStream::pair().unwrap();
    a.write_all(&10u32.to_le_bytes()).await.unwrap();
    a.write_all(b"abc").await.unwrap();
    drop(a);
    let error = read_frame::<OpenContentResponse>(&b, MAX_RESPONSE_BYTES, 1)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof, "{error}");
}

/// Sends `bytes` in one `sendmsg` with `fds` attached.
fn send_raw(stream: &UnixStream, bytes: &[u8], fds: &[BorrowedFd<'_>]) {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(8))];
    let mut control = rustix::net::SendAncillaryBuffer::new(&mut space);
    assert!(control.push(rustix::net::SendAncillaryMessage::ScmRights(fds)));
    let sent = rustix::net::sendmsg(
        stream.as_fd(),
        &[std::io::IoSlice::new(bytes)],
        &mut control,
        rustix::net::SendFlags::empty(),
    )
    .unwrap();
    assert_eq!(sent, bytes.len());
}

/// One end of a socket pair whose other end only `fds` holds: it reads end
/// of file once every copy of that end is closed.
fn probe() -> (
    std::os::unix::net::UnixStream,
    std::os::unix::net::UnixStream,
) {
    let (probe, end) = std::os::unix::net::UnixStream::pair().unwrap();
    probe
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    (probe, end)
}

/// A descriptor over the frame's allowance fails the read as it arrives,
/// before the rest of the frame, and the descriptor is closed.
#[tokio::test]
async fn a_descriptor_over_the_allowance_fails_at_once_and_is_closed() {
    let (a, b) = UnixStream::pair().unwrap();
    let (mut probe, end) = probe();
    // A frame of 10 bytes, of which only the first comes, with a descriptor.
    let mut start = 10u32.to_le_bytes().to_vec();
    start.push(0);
    send_raw(&a, &start, &[end.as_fd()]);
    drop(end);
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        read_frame::<OpenContentRequest>(&b, MAX_REQUEST_BYTES, 0),
    )
    .await
    .expect("refused before the frame ends")
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
    assert_eq!(
        probe.read(&mut [0; 1]).unwrap(),
        0,
        "the descriptor is closed"
    );
    drop(a);
}

/// More descriptors than the receive buffer holds: the kernel truncates the
/// control data, and the read fails with that.
#[tokio::test]
async fn truncated_control_data_fails() {
    let (a, b) = UnixStream::pair().unwrap();
    let files: Vec<_> = (0..8).map(|_| tempfile::tempfile().unwrap()).collect();
    let fds: Vec<_> = files.iter().map(|file| file.as_fd()).collect();
    let body = file_reply(1).encode_to_vec();
    let mut frame = (body.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(&body);
    send_raw(&a, &frame, &fds);
    let error = read_frame::<OpenContentResponse>(&b, MAX_RESPONSE_BYTES, 1)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
    assert!(error.to_string().contains("truncated"), "{error}");
}
