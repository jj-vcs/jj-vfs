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

//! The gRPC [`CasClient`] over jj-daemon's Unix socket. Owner: package A4.
//!
//! * Connects with tonic over a Unix socket (`--daemon-socket`) and calls
//!   `Hello` first; a different major version stops jjfsd.
//! * Trusts only this user's jj-daemon, on every connection, reconnects
//!   included: the socket's directory (symlinks resolved) must belong to this
//!   user with no access for group or others, and the peer's UID
//!   (`SO_PEERCRED`) must be ours. Otherwise another local user who listens
//!   there first, say under `/tmp` without `XDG_RUNTIME_DIR`, would serve the
//!   mount's trees and receive its writes. The connection fails with
//!   `PermissionDenied`; at start that is final, while a socket that is missing
//!   or refuses is waited for (see [`GrpcCasClient::connect_waiting`]).
//! * Every call has a 10 s deadline (the first `Hello` at start: what is left
//!   of the start's wait); for `read_file` it is an idle deadline (10 s for the
//!   response and 10 s for each chunk, empty ones included) within the
//!   [`fetch_deadline`] of the file's size (2 min plus 1 s per 64 KiB, or 1 h
//!   when the size is unknown). jj-daemon sends an empty chunk only while the
//!   download moves, so a download that stops fails within 10 s. The overall
//!   deadline bounds a jj-daemon that keeps sending them without progress, and
//!   also ends a real download of the file slower than 64 KiB/s on average
//!   (jj-daemon then stops it, and the next read starts it from zero): a
//!   trade-off chosen with the reviewers, so that no wait depends on jj-daemon
//!   behaving. A missed deadline fails with errno `EIO`. `write_file` has 10 s
//!   for each chunk it sends, and then for the answer 10 s plus one second per
//!   [`ANSWER_BYTES_PER_SECOND`] sent, because jj-daemon answers only once it
//!   stored the whole content. Status codes map to `VfsError` as the proto
//!   documents: every one is errno `EIO`, since a name that exists never fails
//!   with `ENOENT` (see [`status_to_vfs_error`]). Its kind keeps the cause and
//!   tells transient failures apart, so callers can retry them: `Unavailable`
//!   for `UNAVAILABLE` and for any status tonic built from a local transport
//!   error (a broken connection, whatever its code), `DeadlineExceeded` for a
//!   deadline, `DataLoss` for `NOT_FOUND` and `DATA_LOSS`, `FailedPrecondition`
//!   for `FAILED_PRECONDITION`, `Internal` for the rest.
//! * `open_content` makes one handoff on the content socket (see the proto): it
//!   connects to jj-daemon's socket path, symlinks resolved, with `.content`
//!   appended, with the same trust checks, and gives each frame the call
//!   deadline (a `pending` reply, which jj-daemon sends only while the download
//!   moves, restarts it) and the whole handoff the [`fetch_deadline`] of the
//!   file's size, as `read_file` does its chunks and stream. The content could
//!   not be fetched, and `ReadFile` would wait for it again, on an `error`
//!   reply, which fails with the errno `ReadFile` gives its status, and on a
//!   missed deadline of a reply or of the handoff, which fails with errno
//!   `EIO`. A reply with a descriptor other than `file`, `file` without exactly
//!   one, a descriptor whose length is not the reply's size, or any other
//!   failure closes the connection and gives `None`, as `use_read_file` does:
//!   the caller reads with `ReadFile`.
//! * Sets `max_decoding_message_size` to `jjfsd_proto::MAX_MESSAGE_BYTES`.
//! * `read_tree` sends `page_size` and the token through and fails with
//!   `Internal` (EIO) on an entry name that is not one path component;
//!   `read_file` collects the stream of chunks, and fails with `Internal` on
//!   one over `jjfsd_proto::MAX_CHUNK_BYTES`, and with `DataLoss` on one past
//!   the `length` asked for; `write_file` sends the header, with the content's
//!   length when the caller knows it, and then chunks of at most
//!   `jjfsd_proto::MAX_CHUNK_BYTES`. Content that turns out longer or shorter
//!   than that length fails the call before the stream ends.
//!
//! [`CasClient`]: crate::cas::CasClient

use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use futures::FutureExt as _;
use futures::StreamExt as _;
use hyper_util::rt::TokioIo;
use jjfsd_proto::MAX_CHUNK_BYTES;
use jjfsd_proto::MAX_MESSAGE_BYTES;
use jjfsd_proto::PROTOCOL_VERSION;
use jjfsd_proto::content;
use jjfsd_proto::v1alpha;
use jjfsd_proto::v1alpha::vfs_objects_client::VfsObjectsClient;
use opentelemetry::context::FutureExt as _;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::task::AbortOnDropHandle;
use tonic::Code;
use tonic::Request;
use tonic::Status;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Channel;
use tonic::transport::Endpoint;
use tonic::transport::Uri;
use tracing::Instrument as _;

use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::HelloInfo;
use crate::cas::SymlinkId;
use crate::cas::TreeEntry;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::cas::TreePage;
use crate::cas::WorkspaceInfo;
use crate::cas::WorkspaceRef;
use crate::telemetry;
use crate::telemetry::TraceContextInterceptor;

/// The deadline of every call.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// The base of [`fetch_deadline`], in call deadlines (2 min with
/// [`CALL_TIMEOUT`]).
pub const FETCH_TIMEOUTS: u32 = 12;

/// The slowest rate [`fetch_deadline`] allows for a file of known size: low,
/// so that a jj-daemon that keeps sending empty chunks or `pending` replies
/// without progress is cut off, and few real downloads are. A download that
/// moves slower than this on average (a slow link, or several downloads
/// sharing one) is cut off too.
pub const FETCH_BYTES_PER_SECOND: u64 = 64 << 10;

/// [`fetch_deadline`] for a file of unknown size.
pub const UNKNOWN_SIZE_FETCH_DEADLINE: Duration = Duration::from_secs(60 * 60);

/// The overall deadline of fetching a file's content, `read_file` or a
/// content handoff, for a file of `size` bytes: [`FETCH_TIMEOUTS`] call
/// deadlines plus one second per [`FETCH_BYTES_PER_SECOND`] (2 min plus
/// about 4.5 h for 1 GiB), or [`UNKNOWN_SIZE_FETCH_DEADLINE`] without a
/// size. Empty chunks and `pending` replies restart the idle deadline of
/// each message, but not this one.
pub fn fetch_deadline(timeout: Duration, size: Option<u64>) -> Duration {
    match size {
        Some(size) => {
            timeout * FETCH_TIMEOUTS
                + Duration::from_secs_f64(size as f64 / FETCH_BYTES_PER_SECOND as f64)
        }
        None => UNKNOWN_SIZE_FETCH_DEADLINE,
    }
}

/// The slowest rate at which `write_file` expects jj-daemon to store what
/// it received before answering: the wait for the answer is the call
/// deadline plus the bytes sent divided by this (2 min 8 s more for 1 GiB).
pub const ANSWER_BYTES_PER_SECOND: u64 = 8 << 20;

/// How long `write_file` waits for the answer after sending `sent` bytes.
fn answer_deadline(timeout: Duration, sent: u64) -> Duration {
    timeout + Duration::from_secs_f64(sent as f64 / ANSWER_BYTES_PER_SECOND as f64)
}

/// Runs blocking file-system work `work` on the blocking pool, off the
/// runtime threads; the caller's deadline bounds the wait for it (a missed
/// one leaves the work to finish there, its result dropped).
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(std::io::Error::other)?
}

/// Connects to jj-daemon's `socket`, if only this user controls it: its
/// directory, symlinks resolved, belongs to this user and is closed to group
/// and others, and the process at the other end runs as this user. jj-daemon
/// makes the same checks on its side.
async fn connect_trusted(socket: &Path) -> std::io::Result<UnixStream> {
    // The path checked, not `socket` again: a link changed in between
    // can't lead elsewhere. Resolved on every reconnect, so a moved
    // jj-daemon is still found through the link.
    let real = {
        let socket = socket.to_owned();
        blocking(move || verify_socket_dir(&socket)).await?
    };
    let stream = UnixStream::connect(&real).await?;
    let peer_uid = stream.peer_cred()?.uid();
    if peer_uid != euid() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "the process listening on {} runs as another user (UID {peer_uid}), not as this \
                 user's jj-daemon; stop it, and start jj-daemon with a --socket in a directory \
                 only you can access",
                socket.display()
            ),
        ));
    }
    Ok(stream)
}

/// Checks that the directory of `socket`, with symlinks resolved, belongs
/// to this user and gives group and others no access, so that no other user
/// can have put a socket there. Returns the resolved path, to connect to.
fn verify_socket_dir(socket: &Path) -> std::io::Result<PathBuf> {
    let real = match std::fs::canonicalize(socket) {
        Ok(real) => real,
        // Nothing there yet (jj-daemon not started): an untrusted directory
        // is refused now, not after the start's wait. A dangling link is
        // left to fail as missing: its target may be trusted.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::symlink_metadata(socket).is_err()
                && let Some(parent) = socket.parent().filter(|p| !p.as_os_str().is_empty())
                && let Ok(dir) = std::fs::canonicalize(parent)
            {
                verify_dir(socket, &dir)?;
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    verify_dir(socket, real.parent().unwrap_or(Path::new("/")))?;
    Ok(real)
}

/// Checks that `dir`, the resolved directory of `socket`, belongs to this
/// user and gives group and others no access.
fn verify_dir(socket: &Path, dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let metadata = std::fs::metadata(dir)?;
    let problem = if metadata.uid() != euid() {
        "is owned by another user"
    } else if metadata.mode() & 0o077 != 0 {
        "is accessible to group or others (expected mode 0700)"
    } else {
        return Ok(());
    };
    Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        format!(
            "refusing jj-daemon's socket {}: its directory {} {problem}, so another user could be \
             listening there; start jj-daemon with a --socket in a directory only you can access, \
             such as under $XDG_RUNTIME_DIR",
            socket.display(),
            dir.display()
        ),
    ))
}

/// How long jjfsd waits at start for jj-daemon to listen on its socket, so
/// that both can be started together.
pub const SOCKET_WAIT: Duration = Duration::from_secs(5);

/// Whether a failed dial of jj-daemon's socket may work if tried again: an
/// `std::io::Error` in its causes says the socket is missing, refuses, or
/// was closed under us (jj-daemon not yet bound, or restarting), or there
/// is none (the connection ended during the HTTP/2 handshake, or another
/// failure of tonic's with no `std::io::Error` behind it). Any other
/// `std::io::Error`, such as an untrusted socket directory, is for good, and
/// so is a missed deadline.
fn dial_may_work_again(error: &VfsError) -> bool {
    if error.kind() == VfsErrorKind::DeadlineExceeded {
        return false;
    }
    let first: &(dyn std::error::Error + 'static) = error;
    std::iter::successors(Some(first), |cause| cause.source())
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
        .is_none_or(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            )
        })
}

/// This process's effective UID.
fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// A [`crate::cas::CasClient`] that talks to jj-daemon.
pub struct GrpcCasClient {
    channel: Channel,
    /// jj-daemon's socket as given: the content socket is derived from it on
    /// every handoff, so a moved jj-daemon is found as on a reconnect.
    socket: PathBuf,
    timeout: Duration,
    /// Data bytes every `write_file` has queued on its request stream.
    queued_upload_bytes: Arc<AtomicU64>,
}

impl GrpcCasClient {
    /// Connects to jj-daemon's socket and checks the protocol version with
    /// `Hello`.
    pub async fn connect(socket: &Path) -> VfsResult<Self> {
        Self::connect_with_timeout(socket, CALL_TIMEOUT).await
    }

    /// Like [`Self::connect`], with another per-call deadline (for tests).
    pub async fn connect_with_timeout(socket: &Path, timeout: Duration) -> VfsResult<Self> {
        let channel = Self::dial(socket, timeout).await?;
        Self::connect_over(channel, socket.to_owned(), timeout).await
    }

    /// Like [`Self::connect`], but while jj-daemon is not there yet, dials
    /// again for up to `wait`, so that both can be started together. A dial
    /// that may work again (see `dial_may_work_again`) is retried after
    /// 50 ms, doubling up to 250 ms, and passed to `on_retry` first, as is a
    /// `Hello` that fails as `Unavailable`. Any other error, and any other
    /// answer to `Hello`, is final.
    ///
    /// `wait` from the call bounds it all: no dial starts after it, and each
    /// dial with its HTTP/2 handshake and the `Hello` after it must end by
    /// then (and within [`CALL_TIMEOUT`]). A jj-daemon that accepts but does
    /// not answer by then fails with `DeadlineExceeded` (EIO); one that never
    /// listened fails with `Unavailable` (EIO). Both name `socket`; the
    /// second keeps the last dial's error as the source. A cancel leaves
    /// nothing behind: a dial that did not finish closes its connection.
    pub async fn connect_waiting(
        socket: &Path,
        wait: Duration,
        mut on_retry: impl FnMut(&VfsError),
    ) -> VfsResult<Self> {
        const FIRST_PAUSE: Duration = Duration::from_millis(50);
        const MAX_PAUSE: Duration = Duration::from_millis(250);
        let deadline = tokio::time::Instant::now() + wait;
        let mut pause = FIRST_PAUSE;
        let mut last_error = None;
        while tokio::time::Instant::now() < deadline {
            let attempt = async {
                let channel = Self::dial(socket, CALL_TIMEOUT).await?;
                match Self::connect_over(channel, socket.to_owned(), CALL_TIMEOUT).await {
                    // The connection closed before `Hello` was answered
                    // (whether the handshake noticed first is a race), or
                    // jj-daemon said it is unavailable: may work again.
                    Err(error) if error.kind() == VfsErrorKind::Unavailable => Err(error),
                    answered => Ok(answered),
                }
            };
            let attempt_deadline = (tokio::time::Instant::now() + CALL_TIMEOUT).min(deadline);
            let error = match tokio::time::timeout_at(attempt_deadline, attempt).await {
                Ok(Ok(answered)) => return answered,
                Ok(Err(error)) => error,
                // A retry cut short by the end of the wait: report what the
                // earlier tries found, not a silent jj-daemon.
                Err(_elapsed) if last_error.is_some() => break,
                Err(_elapsed) => {
                    return Err(VfsError::new(
                        VfsErrorKind::DeadlineExceeded,
                        format!(
                            "jj-daemon on {} did not answer in time (waiting up to {wait:?})",
                            socket.display()
                        ),
                    )
                    .with_errno(libc::EIO));
                }
            };
            if !dial_may_work_again(&error) {
                return Err(error);
            }
            on_retry(&error);
            last_error = Some(error);
            tokio::time::sleep_until((tokio::time::Instant::now() + pause).min(deadline)).await;
            pause = (pause * 2).min(MAX_PAUSE);
        }
        let error = VfsError::new(
            VfsErrorKind::Unavailable,
            format!(
                "no jj-daemon was ready on {} after waiting {wait:?} (the last error is below); \
                 start jj-daemon, or check --daemon-socket",
                socket.display()
            ),
        )
        .with_errno(libc::EIO);
        Err(match last_error {
            Some(last_error) => error.with_source(last_error),
            None => error,
        })
    }

    /// Opens the channel to jj-daemon's socket, within `timeout`. A failure
    /// keeps tonic's error, and so the `std::io::Error` behind it, as source.
    async fn dial(socket: &Path, timeout: Duration) -> VfsResult<Channel> {
        let connector_socket = socket.to_owned();
        // The URI is ignored: the connector always dials the socket.
        let endpoint = Endpoint::try_from("http://[::]:50051")
            .map_err(|err| VfsError::eio(format!("bad endpoint: {err}")))?;
        let connecting = endpoint.connect_with_connector(tower::service_fn(move |_: Uri| {
            let socket = connector_socket.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(connect_trusted(&socket).await?)) }
        }));
        tokio::time::timeout(timeout, connecting)
            .await
            .map_err(|_| {
                VfsError::new(
                    VfsErrorKind::DeadlineExceeded,
                    "timed out connecting to jj-daemon",
                )
                .with_errno(libc::EIO)
            })?
            .map_err(|err| {
                VfsError::eio(format!(
                    "cannot connect to jj-daemon on {}",
                    socket.display()
                ))
                .with_source(err)
            })
    }

    /// Like [`Self::connect_with_timeout`], over a `channel` that the caller
    /// made, for tests that serve a fake on in-memory pipes on a paused clock.
    /// `socket` is where a content handoff looks for the content socket.
    /// Makes none of the checks of `connect_trusted` (the socket's directory
    /// and the peer's uid): not for production use.
    #[doc(hidden)]
    pub async fn connect_over(
        channel: Channel,
        socket: PathBuf,
        timeout: Duration,
    ) -> VfsResult<Self> {
        let client = Self {
            channel,
            socket,
            timeout,
            queued_upload_bytes: Arc::default(),
        };
        let hello = client.hello().await?;
        if hello.major != PROTOCOL_VERSION.major {
            return Err(VfsError::failed_precondition(format!(
                "jj-daemon speaks jjfsd.v1alpha major version {}, this jjfsd speaks {}",
                hello.major, PROTOCOL_VERSION.major
            )));
        }
        Ok(client)
    }

    /// The data bytes all `write_file` calls have queued on their request
    /// streams so far, for tests that check what an upload has let go of.
    #[doc(hidden)]
    pub fn queued_upload_bytes(&self) -> u64 {
        self.queued_upload_bytes.load(Ordering::SeqCst)
    }

    /// The underlying channel, shared with the `Control` stream.
    pub fn channel(&self) -> Channel {
        self.channel.clone()
    }

    /// The `VfsObjects` client. Its calls carry the current trace context, such
    /// as that of a `Control` request (see [`telemetry`]).
    fn objects(&self) -> VfsObjectsClient<InterceptedService<Channel, TraceContextInterceptor>> {
        VfsObjectsClient::with_interceptor(
            self.channel.clone(),
            telemetry::with_trace_context as TraceContextInterceptor,
        )
        .max_decoding_message_size(MAX_MESSAGE_BYTES)
    }

    fn request<T>(&self, message: T) -> Request<T> {
        // The local deadline in `call` is authoritative. Not sending it as
        // `grpc-timeout` keeps tonic's own timeout from racing it and
        // surfacing as a different status.
        Request::new(message)
    }

    /// Runs one call under the deadline and maps a failure.
    async fn call<T>(&self, call: impl Future<Output = Result<T, Status>>) -> VfsResult<T> {
        match tokio::time::timeout(self.timeout, call).await {
            Ok(result) => result.map_err(|status| status_to_vfs_error(&status)),
            Err(_) => Err(deadline_error().with_source(Silent)),
        }
    }
}

impl GrpcCasClient {
    /// One handoff on the content socket (see the proto). `Ok(Ok(None))`
    /// when jj-daemon answers `use_read_file`; `Ok(Err)` when it answers
    /// `error` (with the errno of its status) or sends nothing for a whole
    /// call deadline after the request or a `pending` (`EIO`). The caller
    /// bounds the whole handoff with [`fetch_deadline`].
    async fn handoff(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
    ) -> std::io::Result<VfsResult<Option<std::fs::File>>> {
        use jjfsd_proto::v1alpha::open_content_response::Reply;

        let socket = self.socket.clone();
        let stream = within(self.timeout, async {
            let real = blocking(move || std::fs::canonicalize(socket)).await?;
            connect_trusted(&content::socket_path(&real)).await
        })
        .await?;
        let request = v1alpha::OpenContentRequest {
            workspace: proto_workspace(workspace),
            repo_path: repo_path.to_owned(),
            file_id: file_id.as_bytes().to_vec(),
        };
        within(self.timeout, content::write_frame(&stream, &request, None)).await?;
        loop {
            // Each frame has the deadline: a `pending` restarts it.
            // jj-daemon sends one within a tick of any progress, so
            // silence for a whole deadline is a download that doesn't
            // move, which `ReadFile` would fail on too.
            let frame = tokio::time::timeout(
                self.timeout,
                content::read_frame::<v1alpha::OpenContentResponse>(
                    &stream,
                    content::MAX_RESPONSE_BYTES,
                    1,
                ),
            );
            let Ok(frame) = frame.await else {
                return Ok(Err(deadline_error().with_source(Silent)));
            };
            let (response, fds) = frame?;
            let mut fds = fds.into_iter();
            match (response.reply, fds.next(), fds.next()) {
                (Some(Reply::Pending(_)), None, None) => {}
                (Some(Reply::UseReadFile(_)), None, None) => return Ok(Ok(None)),
                (Some(Reply::Error(error)), None, None) => {
                    let status = Status::new(Code::from(error.code), error.message);
                    return Ok(Err(status_to_vfs_error(&status)));
                }
                (Some(Reply::File(reply)), Some(fd), None) => {
                    let file = std::fs::File::from(fd);
                    // Under the handoff's deadline (see `open_content`).
                    let (file, length) = blocking(move || {
                        let length = file.metadata()?.len();
                        Ok((file, length))
                    })
                    .await?;
                    if length != reply.size {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!(
                                "a descriptor of {length} bytes for a file of {}",
                                reply.size
                            ),
                        ));
                    }
                    return Ok(Ok(Some(file)));
                }
                // The extra descriptors close when `fds` drops.
                (reply, first, second) => {
                    let count = usize::from(first.is_some()) + usize::from(second.is_some());
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("a reply {reply:?} with {count} or more descriptors"),
                    ));
                }
            }
        }
    }
}

/// `io` under `timeout`; a missed deadline is `TimedOut`.
async fn within<T>(
    timeout: Duration,
    io: impl Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    tokio::time::timeout(timeout, io)
        .await
        .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
}

/// The source of the error of a fetch during which jj-daemon sent nothing for a
/// whole call deadline. After any other error, a missed [`fetch_deadline`] or a
/// `DEADLINE_EXCEEDED` that jj-daemon answered with included, it is there.
#[derive(Clone, Copy, Debug)]
pub struct Silent;

impl Silent {
    /// Whether that is why a fetch failed with `error`.
    pub fn caused(error: &VfsError) -> bool {
        error.source_arc().is_some_and(|source| source.is::<Self>())
    }
}

impl std::fmt::Display for Silent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("jj-daemon sent nothing for a whole call deadline")
    }
}

impl std::error::Error for Silent {}

fn deadline_error() -> VfsError {
    VfsError::new(VfsErrorKind::DeadlineExceeded, "jj-daemon call timed out").with_errno(libc::EIO)
}

/// Maps a gRPC status to a `VfsError` as the proto documents. Every status
/// is errno `EIO`: jjfsd asks only for objects behind names that exist, and
/// a name that exists never fails with `ENOENT`, which the kernel would keep
/// as a negative entry, so the name would look absent to programs. Only
/// jjfsd itself, from a parent's tree, decides that a name is absent. The
/// cause stays in the kind and in the message, for the log.
pub fn status_to_vfs_error(status: &Status) -> VfsError {
    let message = format!("jj-daemon: {}: {}", status.code(), status.message());
    match status.code() {
        // The store lost an object a tree names: not transient, and not an
        // absent name.
        Code::NotFound => VfsError::data_loss(message).with_errno(libc::EIO),
        // A request jj-daemon refused: a bug on one side or the other.
        Code::InvalidArgument => VfsError::internal(message).with_errno(libc::EIO),
        // The proto reserves FAILED_PRECONDITION for Hello and unknown
        // workspaces, never an errno for a filesystem call: EIO.
        Code::FailedPrecondition => VfsError::failed_precondition(message).with_errno(libc::EIO),
        Code::DeadlineExceeded => {
            VfsError::new(VfsErrorKind::DeadlineExceeded, message).with_errno(libc::EIO)
        }
        // The connection to jj-daemon broke: transient, whatever the code.
        // tonic builds such a status from the local transport error and keeps
        // that error as its source (CANCELLED for a request hyper dropped
        // when the connection closed; INTERNAL, RESOURCE_EXHAUSTED or
        // PERMISSION_DENIED for an h2 reset or GOAWAY; UNKNOWN otherwise). A
        // status decoded from jj-daemon's trailers has no source
        // (`Status::from_header_map` in tonic 0.14).
        _ if std::error::Error::source(status).is_some() => VfsError::eio(message),
        // The object is corrupt.
        Code::DataLoss => VfsError::data_loss(message).with_errno(libc::EIO),
        // jj-daemon down or restarting: transient.
        Code::Unavailable => VfsError::eio(message),
        // A broken or refusing server: the same call would fail the same way.
        _ => VfsError::internal(message).with_errno(libc::EIO),
    }
}

fn proto_workspace(workspace: &WorkspaceRef) -> Option<v1alpha::WorkspaceRef> {
    Some(v1alpha::WorkspaceRef {
        repository_id: workspace.repository_id.clone(),
        workspace_name: workspace.workspace_name.clone(),
    })
}

fn workspace_from_proto(workspace: Option<v1alpha::WorkspaceRef>) -> VfsResult<WorkspaceRef> {
    let workspace =
        workspace.ok_or_else(|| VfsError::eio("jj-daemon sent a workspace without a name"))?;
    Ok(WorkspaceRef::new(
        workspace.repository_id,
        workspace.workspace_name,
    ))
}

/// Checks a ReadTree entry name before it becomes a directory entry. The
/// kernel fails a whole `readdir` with EIO on an empty name or one with `/`,
/// and `.` and `..` would be listed twice, so one bad entry from jj-daemon
/// would make its directory unusable; refusing the page says where it is.
fn check_entry_name(repo_path: &str, name: &str) -> VfsResult<()> {
    let problem = if name.is_empty() {
        "is empty"
    } else if name == "." || name == ".." {
        "is reserved"
    } else if name.contains('/') {
        "contains '/'"
    } else if name.contains('\0') {
        "contains NUL"
    } else {
        return Ok(());
    };
    let dir = if repo_path.is_empty() {
        "the workspace root"
    } else {
        repo_path
    };
    // Internal, not Unavailable: asking again gets the same tree.
    Err(VfsError::internal(format!(
        "jj-daemon sent an entry named {name:?} in {dir}: the name {problem}, which no directory \
         entry may have; the tree in jj-daemon's repository is corrupt, or jj-daemon is broken"
    )))
}

fn entry_from_proto(repo_path: &str, entry: v1alpha::TreeEntry) -> VfsResult<Option<TreeEntry>> {
    use v1alpha::tree_entry::Kind;
    check_entry_name(repo_path, &entry.name)?;
    let kind = match entry.kind {
        Some(Kind::File(file)) => TreeEntryKind::File {
            file_id: FileId::new(file.file_id),
            executable: file.executable,
            size: file.size,
        },
        Some(Kind::Symlink(symlink)) => TreeEntryKind::Symlink {
            symlink_id: SymlinkId::new(symlink.symlink_id),
            target: symlink.target,
        },
        Some(Kind::Tree(tree)) => TreeEntryKind::Tree {
            tree_id: TreeId::new(tree.tree_id),
        },
        None => {
            // A kind this version does not know (a later minor version).
            tracing::warn!(name = entry.name, "skipping a tree entry of unknown kind");
            return Ok(None);
        }
    };
    Ok(Some(TreeEntry {
        name: entry.name,
        kind,
    }))
}

#[async_trait]
impl CasClient for GrpcCasClient {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        let request = self.request(v1alpha::HelloRequest {
            version: Some(PROTOCOL_VERSION),
            features: vec![],
        });
        let response = self.call(self.objects().hello(request)).await?.into_inner();
        let version = response
            .version
            // An answer that breaks the protocol, not one to ask again for.
            .ok_or_else(|| {
                VfsError::internal("jj-daemon's Hello carries no version").with_errno(libc::EIO)
            })?;
        Ok(HelloInfo {
            major: version.major,
            minor: version.minor,
            features: response.features,
        })
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        self.list(None).await
    }

    async fn workspace_info(&self, workspace: &WorkspaceRef) -> VfsResult<Option<WorkspaceInfo>> {
        // A jj-daemon from before the filter answers with every workspace.
        Ok(self
            .list(Some(workspace))
            .await?
            .into_iter()
            .find(|info| info.workspace == *workspace))
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage> {
        let request = self.request(v1alpha::ReadTreeRequest {
            workspace: proto_workspace(workspace),
            repo_path: repo_path.to_owned(),
            tree_id: tree_id.as_bytes().to_vec(),
            page_token: page_token.to_owned(),
            page_size,
        });
        let response = self
            .call(self.objects().read_tree(request))
            .await?
            .into_inner();
        let sent = response.entries.len();
        let mut entries = Vec::with_capacity(sent);
        for entry in response.entries {
            entries.extend(entry_from_proto(repo_path, entry)?);
        }
        Ok(TreePage {
            skipped: sent - entries.len(),
            entries,
            next_page_token: Some(response.next_page_token).filter(|token| !token.is_empty()),
        })
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64> {
        let request = self.request(v1alpha::StatFileRequest {
            workspace: proto_workspace(workspace),
            repo_path: repo_path.to_owned(),
            file_id: file_id.as_bytes().to_vec(),
        });
        let response = self
            .call(self.objects().stat_file(request))
            .await?
            .into_inner();
        Ok(response.size)
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        self.read_file_sized(workspace, repo_path, file_id, offset, length, None)
            .await
    }

    async fn read_file_sized(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
        size: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let request = self.request(v1alpha::ReadFileRequest {
            workspace: proto_workspace(workspace),
            repo_path: repo_path.to_owned(),
            file_id: file_id.as_bytes().to_vec(),
            offset,
            length,
        });
        let mut client = self.objects();
        // An idle deadline: one for the response to arrive and one for each
        // chunk, so a big file, or one that jj-daemon fetches lazily, can take
        // longer than the deadline as long as it keeps coming; within the
        // fetch deadline, which empty chunks don't restart.
        let fetch = async {
            let mut stream = self.call(client.read_file(request)).await?.into_inner();
            let mut data = Vec::new();
            loop {
                let chunk = match tokio::time::timeout(self.timeout, stream.message()).await {
                    Err(_) => return Err(deadline_error().with_source(Silent)),
                    Ok(Err(status)) => return Err(status_to_vfs_error(&status)),
                    Ok(Ok(None)) => return Ok(data),
                    Ok(Ok(Some(chunk))) => chunk.data,
                };
                // Both checks bound the buffer: a server that sends too much,
                // or never ends the stream, gets an error, not all of our
                // memory.
                if chunk.len() > MAX_CHUNK_BYTES {
                    return Err(VfsError::internal(format!(
                        "jj-daemon sent a ReadFile chunk of {} bytes for {repo_path}, over the \
                         {MAX_CHUNK_BYTES}-byte limit",
                        chunk.len()
                    )));
                }
                if let Some(length) = length
                    && (data.len() + chunk.len()) as u64 > length
                {
                    return Err(VfsError::data_loss(format!(
                        "jj-daemon sent more than the {length} bytes asked for of {repo_path}"
                    ))
                    .with_errno(libc::EIO));
                }
                data.extend_from_slice(&chunk);
            }
        };
        tokio::time::timeout(fetch_deadline(self.timeout, size), fetch)
            .await
            .unwrap_or_else(|_| Err(deadline_error()))
    }

    async fn open_content(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        size: u64,
    ) -> VfsResult<Option<std::fs::File>> {
        let handoff = tokio::time::timeout(
            fetch_deadline(self.timeout, Some(size)),
            self.handoff(workspace, repo_path, file_id),
        );
        let handoff = handoff.await.unwrap_or_else(|_| Ok(Err(deadline_error())));
        match handoff {
            Ok(result) => result,
            Err(error) => {
                tracing::debug!(
                    "no descriptor of {repo_path} on jj-daemon's content socket: {error}"
                );
                Ok(None)
            }
        }
    }

    async fn write_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        length: Option<u64>,
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        use v1alpha::write_file_request::Msg;
        let (sender, receiver) = mpsc::channel(2);
        let (done_sender, done_receiver) = tokio::sync::oneshot::channel::<()>();
        // The request stream ends only after `done_sender` fired, and
        // `ended` records that it did. A server that follows the protocol
        // answers only after the end of the stream, so an answer that arrives
        // while `ended` is false was given for part of the content.
        //
        // If this call fails or is cancelled before, the stream is left
        // pending and dropping `upload` cancels the RPC. That is the best the
        // client can do, not a guarantee: hyper turns a cancelled stream into
        // a clean end of the body, so a server may still store the bytes that
        // arrived (under their own content id; the call returns no id). The
        // header's `length` lets a server refuse such a partial upload:
        // content that no longer matches `length` fails the call here while
        // the stream is still short of `length`.
        let ended = Arc::new(AtomicBool::new(false));
        let requests = ReceiverStream::new(receiver).chain(
            {
                let ended = ended.clone();
                async move {
                    if done_receiver.await.is_err() {
                        std::future::pending::<()>().await;
                    }
                    ended.store(true, Ordering::SeqCst);
                }
            }
            .into_stream()
            .filter_map(|()| std::future::ready(None::<v1alpha::WriteFileRequest>)),
        );
        let mut client = self.objects();
        // Aborted when dropped, so a cancelled or failed call never leaves an
        // upload running that could end as a complete file. In the current
        // span, and with the current trace context, which the call carries
        // (see `objects`).
        let upload = AbortOnDropHandle::new(tokio::spawn(
            {
                let ended = ended.clone();
                async move {
                    let result = client.write_file(Request::new(requests)).await;
                    // Read at the moment the answer arrived.
                    (result, ended.load(Ordering::SeqCst))
                }
            }
            .in_current_span()
            .with_current_context(),
        ));
        let header = v1alpha::WriteFileRequest {
            msg: Some(Msg::Header(v1alpha::WriteFileHeader {
                workspace: proto_workspace(workspace),
                repo_path: repo_path.to_owned(),
                length,
            })),
        };
        // Whether all of `content` was sent. An answer from the server before
        // that is not an answer for this content.
        let mut eof = false;
        // With a length of 0 the header alone completes the stream, so the
        // content must be known to be empty before it leaves (see below).
        if length == Some(0) {
            if read_upload(content, &mut [0u8]).await? > 0 {
                return Err(length_mismatch(repo_path, 0, "more"));
            }
            eof = true;
        }
        // A failed send means the call already ended; its status is below.
        let mut open = self.send(&sender, header).await?;
        let mut buffer = vec![0u8; MAX_CHUNK_BYTES];
        let mut sent: u64 = 0;
        while open && !eof {
            // Never read past the announced length into a chunk.
            let room = match length {
                Some(length) => usize::try_from(length - sent)
                    .unwrap_or(usize::MAX)
                    .min(buffer.len()),
                None => buffer.len(),
            };
            let mut filled = 0;
            while filled < room {
                let read = read_upload(content, &mut buffer[filled..room]).await?;
                if read == 0 {
                    eof = true;
                    break;
                }
                filled += read;
            }
            // Before the message that completes the announced length leaves,
            // make sure the content ends there. Content that goes on fails
            // the call with the stream still short of the length, which the
            // server refuses even when the cancel reaches it as a clean end.
            if let Some(length) = length
                && !eof
                && sent + filled as u64 == length
            {
                if read_upload(content, &mut [0u8]).await? > 0 {
                    return Err(length_mismatch(repo_path, length, "more"));
                }
                eof = true;
            }
            if filled > 0 {
                sent += filled as u64;
                let chunk = v1alpha::WriteFileRequest {
                    msg: Some(Msg::Data(buffer[..filled].to_vec())),
                };
                open = self.send(&sender, chunk).await?;
            }
        }
        if let Some(length) = length
            && eof
            && sent != length
        {
            return Err(length_mismatch(repo_path, length, "fewer"));
        }
        let mut upload = upload;
        // End the request stream, then wait for the answer.
        let _ = done_sender.send(());
        drop(sender);
        let joined = tokio::time::timeout(answer_deadline(self.timeout, sent), &mut upload)
            .await
            .map_err(|_| deadline_error())?;
        let (result, ended_before_answer) =
            joined.map_err(|err| VfsError::eio(format!("upload task failed: {err}")))?;
        let response = result
            .map_err(|status| status_to_vfs_error(&status))?
            .into_inner();
        if !eof || !ended_before_answer {
            return Err(VfsError::eio(
                "jj-daemon answered WriteFile before the whole content was sent",
            ));
        }
        Ok(FileId::new(response.file_id))
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        symlink_id: &SymlinkId,
    ) -> VfsResult<String> {
        let request = self.request(v1alpha::ReadSymlinkRequest {
            workspace: proto_workspace(workspace),
            repo_path: repo_path.to_owned(),
            symlink_id: symlink_id.as_bytes().to_vec(),
        });
        let response = self
            .call(self.objects().read_symlink(request))
            .await?
            .into_inner();
        Ok(response.target)
    }

    async fn write_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        target: &str,
    ) -> VfsResult<SymlinkId> {
        let request = self.request(v1alpha::WriteSymlinkRequest {
            workspace: proto_workspace(workspace),
            repo_path: repo_path.to_owned(),
            target: target.to_owned(),
        });
        let response = self
            .call(self.objects().write_symlink(request))
            .await?
            .into_inner();
        Ok(SymlinkId::new(response.symlink_id))
    }
}

/// Reads upload content into `buf`; 0 means its end.
async fn read_upload(
    content: &mut (dyn AsyncRead + Send + Unpin),
    buf: &mut [u8],
) -> VfsResult<usize> {
    content
        .read(buf)
        .await
        .map_err(|err| VfsError::eio(format!("cannot read upload content: {err}")))
}

/// The error for upload content that no longer matches the length announced
/// in its header, as when the file changed while it was read. The call ends
/// with the stream short of the length (longer content is caught before its
/// last announced byte is sent), so a server that checks the length refuses
/// it and stores nothing for this upload.
fn length_mismatch(repo_path: &str, length: u64, which: &str) -> VfsError {
    VfsError::eio(format!(
        "the content of {repo_path} changed during its upload: {which} bytes than the {length} \
         announced; run the command again to upload it anew"
    ))
}

impl GrpcCasClient {
    /// `ListWorkspaces`, for `workspace` only if set.
    async fn list(&self, workspace: Option<&WorkspaceRef>) -> VfsResult<Vec<WorkspaceInfo>> {
        let request = self.request(v1alpha::ListWorkspacesRequest {
            workspace: workspace.and_then(proto_workspace),
        });
        let response = self
            .call(self.objects().list_workspaces(request))
            .await?
            .into_inner();
        response
            .workspaces
            .into_iter()
            .map(|info| {
                Ok(WorkspaceInfo {
                    workspace: workspace_from_proto(info.workspace)?,
                    root_tree_id: TreeId::new(info.root_tree_id),
                    operation_id: info.operation_id,
                })
            })
            .collect()
    }

    /// Queues one upload message under the deadline. `Ok(false)` means the
    /// call has already ended and nothing more should be sent.
    async fn send(
        &self,
        sender: &mpsc::Sender<v1alpha::WriteFileRequest>,
        message: v1alpha::WriteFileRequest,
    ) -> VfsResult<bool> {
        let data = match &message.msg {
            Some(v1alpha::write_file_request::Msg::Data(data)) => data.len() as u64,
            _ => 0,
        };
        match tokio::time::timeout(self.timeout, sender.send(message)).await {
            Ok(result) => {
                if result.is_ok() {
                    self.queued_upload_bytes.fetch_add(data, Ordering::SeqCst);
                }
                Ok(result.is_ok())
            }
            Err(_) => Err(deadline_error()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deadline that has passed already ends the wait without a dial,
    /// naming the socket.
    #[tokio::test]
    async fn no_dial_starts_after_the_deadline() {
        let socket = Path::new("/nonexistent/jj-daemon.sock");
        let mut retried = 0;
        let error = match tokio::time::timeout(
            Duration::from_secs(5),
            GrpcCasClient::connect_waiting(socket, Duration::ZERO, |_| retried += 1),
        )
        .await
        .expect("the wait did not end")
        {
            Ok(_) => panic!("connected to a socket that does not exist"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), VfsErrorKind::Unavailable);
        assert!(
            error
                .message()
                .unwrap()
                .contains("/nonexistent/jj-daemon.sock")
        );
        assert_eq!(retried, 0);
        assert!(error.source_arc().is_none(), "{error}");
    }
}
