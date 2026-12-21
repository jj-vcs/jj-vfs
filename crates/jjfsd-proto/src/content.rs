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

//! Frames of the content socket, on which jj-daemon hands jjfsd an open
//! descriptor of a cached file (see "Content socket" in the proto).
//!
//! * A frame is a little-endian `u32` length, then a prost message. A frame
//!   over the reader's bound, one cut short by the end of the stream, or one
//!   that does not decode is an `InvalidData` or `UnexpectedEof` error, and the
//!   caller closes the connection.
//! * A descriptor travels as `SCM_RIGHTS` ancillary data of the `sendmsg` that
//!   carries the start of its frame. [`read_frame`] returns the descriptors
//!   that arrived with the frame, close-on-exec. More than the caller allows (0
//!   on a request, 1 on a reply) is an error as soon as they arrive, as is
//!   truncated ancillary data; the descriptors received so far are closed.
//! * Deadlines are the caller's: wrap each call in a timeout.

use std::io;
use std::mem::MaybeUninit;
use std::os::fd::AsFd as _;
use std::os::fd::BorrowedFd;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::path::PathBuf;

use prost::Message;
use rustix::net::RecvAncillaryBuffer;
use rustix::net::RecvAncillaryMessage;
use rustix::net::RecvFlags;
use rustix::net::ReturnFlags;
use rustix::net::SendAncillaryBuffer;
use rustix::net::SendAncillaryMessage;
use rustix::net::SendFlags;
use tokio::io::Interest;
use tokio::net::UnixStream;

/// The largest `OpenContentRequest` frame body jj-daemon reads.
pub const MAX_REQUEST_BYTES: usize = 64 << 10;

/// The largest `OpenContentResponse` frame body jjfsd reads: room for an
/// `error` reply's message.
pub const MAX_RESPONSE_BYTES: usize = 4 << 10;

/// The longest `OpenContentError.message` jj-daemon sends; it cuts a longer
/// one.
pub const MAX_ERROR_MESSAGE_BYTES: usize = 1 << 10;

/// What jj-daemon appends to its socket's path, symlinks resolved, for the
/// content socket.
pub const SOCKET_SUFFIX: &str = ".content";

/// The content socket of the jj-daemon listening at `socket`, which must be
/// the path with symlinks resolved, so that the name follows the socket
/// itself and two jj-daemons never share one.
pub fn socket_path(socket: &Path) -> PathBuf {
    let mut path = socket.as_os_str().to_owned();
    path.push(SOCKET_SUFFIX);
    PathBuf::from(path)
}

/// Sends `message` as one frame, with `fd` attached to its first byte.
pub async fn write_frame(
    stream: &UnixStream,
    message: &impl Message,
    fd: Option<BorrowedFd<'_>>,
) -> io::Result<()> {
    let body = message.encode_to_vec();
    let length = u32::try_from(body.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too long"))?;
    let mut frame = length.to_le_bytes().to_vec();
    frame.extend_from_slice(&body);
    let mut sent = 0;
    let mut fd = fd;
    while sent < frame.len() {
        let n = stream
            .async_io(Interest::WRITABLE, || {
                send_some(stream.as_fd(), &frame[sent..], fd)
            })
            .await?;
        // A partial send carried the descriptor: the rest goes without it.
        fd = None;
        sent += n;
    }
    Ok(())
}

fn send_some(
    socket: BorrowedFd<'_>,
    bytes: &[u8],
    fd: Option<BorrowedFd<'_>>,
) -> io::Result<usize> {
    let fds = fd.as_slice();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
        return Err(io::Error::other("no room for the descriptor"));
    }
    Ok(rustix::net::sendmsg(
        socket,
        &[io::IoSlice::new(bytes)],
        &mut control,
        SendFlags::empty(),
    )?)
}

/// Reads one frame of at most `max_bytes` and the descriptors that came with
/// it, at most `max_fds` of them.
pub async fn read_frame<M: Message + Default>(
    stream: &UnixStream,
    max_bytes: usize,
    max_fds: usize,
) -> io::Result<(M, Vec<OwnedFd>)> {
    let mut fds = Received {
        fds: Vec::new(),
        max: max_fds,
    };
    let mut header = [0; 4];
    read_exact(stream, &mut header, &mut fds).await?;
    let length = u32::from_le_bytes(header) as usize;
    if length > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a frame of {length} bytes, over the {max_bytes}-byte bound"),
        ));
    }
    let mut body = vec![0; length];
    read_exact(stream, &mut body, &mut fds).await?;
    let message =
        M::decode(&body[..]).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok((message, fds.fds))
}

/// The descriptors of a frame so far, and how many it may have.
struct Received {
    fds: Vec<OwnedFd>,
    max: usize,
}

async fn read_exact(stream: &UnixStream, buffer: &mut [u8], fds: &mut Received) -> io::Result<()> {
    let mut filled = 0;
    while filled < buffer.len() {
        let n = stream
            .async_io(Interest::READABLE, || {
                recv_some(stream.as_fd(), &mut buffer[filled..], fds)
            })
            .await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        filled += n;
    }
    Ok(())
}

fn recv_some(socket: BorrowedFd<'_>, buffer: &mut [u8], fds: &mut Received) -> io::Result<usize> {
    // Sized for one descriptor: the kernel closes those that do not fit and
    // sets MSG_CTRUNC. The reader refuses truncated control data, and more
    // descriptors than the frame allows.
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    #[cfg(not(target_vendor = "apple"))]
    let flags = RecvFlags::CMSG_CLOEXEC;
    #[cfg(target_vendor = "apple")]
    let flags = RecvFlags::empty();
    let received = rustix::net::recvmsg(
        socket,
        &mut [io::IoSliceMut::new(buffer)],
        &mut control,
        flags,
    )?;
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(received) = message {
            for fd in received {
                // macOS has no MSG_CMSG_CLOEXEC: set it right after.
                #[cfg(target_vendor = "apple")]
                rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)?;
                fds.fds.push(fd);
            }
        }
    }
    if received.flags.contains(ReturnFlags::CTRUNC) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "truncated ancillary data",
        ));
    }
    if fds.fds.len() > fds.max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("more than {} descriptors in a frame", fds.max),
        ));
    }
    Ok(received.bytes)
}
