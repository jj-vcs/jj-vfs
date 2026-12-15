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

//! The `Control` stream client (C-A). Owner: package A4; the types, the
//! [`ControlHandler`] trait and [`DirtySignal`] are the contract with package
//! A6, and [`run_control`] the one with the binary (A5).
//!
//! * Opens `VfsControl.Control` once per workspace after `Hello` and sends
//!   `ControlAttach` with [`ControlHandler::current_root`] and the
//!   [`instance_id`], the same on every reconnect until a restart or a checkout
//!   that failed halfway. If jjfsd holds dirty entries
//!   ([`ControlHandler::has_dirty_entries`]), it sends `WorkspaceDirty` right
//!   after attaching, whatever the overlay's `dirty_announced` flag says.
//! * Serves requests one at a time, in the order they arrive (jj-daemon sends
//!   at most one at a time). Each `SnapshotRequest` and `CheckoutRequest` is
//!   answered exactly once, with the same request id: the handler's result, or
//!   `ControlError`.
//! * On a broken stream it reconnects for as long as it takes, with a backoff
//!   from 200 ms doubling to 2 s (30 s after errors jj-daemon itself returns),
//!   and attaches again after a fresh `Hello`; requests in flight are void. The
//!   mount keeps serving meanwhile: losing it would lose the writes not yet
//!   snapshotted. Only `FAILED_PRECONDITION` (jj-daemon does not serve the
//!   workspace, cannot reconcile its root, or speaks another major version) is
//!   final, and only while no write is unsnapshotted; with one, it is retried
//!   every 30 s. A request that names another workspace is answered with
//!   `ControlError`.
//! * **Threads.** Messages arrive on tokio. The handler is called inside
//!   `tokio::task::spawn_blocking`, never on a runtime thread, because it locks
//!   the inode store; it may call `Handle::block_on` for uploads, after
//!   releasing the store lock.
//! * `WorkspaceDirty` is sent whenever the overlay raises its [`DirtySignal`];
//!   the overlay decides when (the `dirty_announced` flag rule in the proto).
//!   Once the binary's stop begins ([`DirtySignal::mark_stopping`]), each one
//!   carries `stopping`, so jj-daemon snapshots without its throttle.
//!   [`DirtySignal::is_attached`] tells whether a stream is attached to carry
//!   it, and [`DirtySignal::unanswered_requests`] how many requests it received
//!   whose answer the transport has not yet taken, and
//!   [`DirtySignal::checkout_due`] whether a snapshot that reported changes
//!   still waits for its checkout, so the binary's shutdown can wait for a
//!   snapshot without dropping the answer jj-daemon publishes on.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use jjfsd_proto::MAX_MESSAGE_BYTES;
use jjfsd_proto::PROTOCOL_VERSION;
use jjfsd_proto::check_compatible;
use jjfsd_proto::v1alpha;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as FromDaemon;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;
use jjfsd_proto::v1alpha::vfs_control_client::VfsControlClient;
use jjfsd_proto::v1alpha::vfs_objects_client::VfsObjectsClient;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Code;
use tonic::Request;

use crate::cas::FileId;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::telemetry;

/// What changed at one path, as reported by a snapshot (proto
/// `ChangedEntry`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ChangedEntryKind {
    File {
        file_id: FileId,
        executable: bool,
    },
    Symlink {
        target: String,
    },
    /// A whole clean subtree that moved, for example after a directory
    /// rename. Later entries below it apply on top.
    Tree {
        tree_id: TreeId,
    },
    /// Removes a file, a symlink or, recursively, a directory. A directory
    /// rename is `Deleted` at the old path plus `Tree` (or the entries) at
    /// the new one.
    Deleted,
}

/// One changed path: the current mount path, from the snapshot walk.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ChangedEntry {
    pub repo_path: String,
    pub kind: ChangedEntryKind,
}

/// The result of a snapshot (proto `SnapshotResult` without the request id).
/// Never contains `.jj`, ignore-filtered paths (v1alpha filters nothing) or
/// empty directories.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SnapshotOutcome {
    /// The `gen` counter at the start of the walk.
    pub snapshot_gen: u64,
    /// The root tree the entries apply to: the root served when the walk
    /// started.
    pub base_root_tree_id: TreeId,
    /// In walk order: a directory's entry before the entries below it.
    pub entries: Vec<ChangedEntry>,
}

/// Why a snapshot or checkout failed (proto `ControlErrorCode`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ControlFailure {
    /// The workspace changed beyond what the request allows.
    Dirty(String),
    /// Anything else.
    Internal(String),
}

/// jjfsd's side of snapshot and checkout, implemented by package A6. Every
/// method is called on a blocking thread, one at a time.
pub trait ControlHandler: Send + Sync + 'static {
    /// Walks the overlay, uploads dirty files, and reports the changes.
    /// Clears nothing.
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure>;

    /// Swaps the root to `root_tree_id`. With `keep_entries_after_gen`,
    /// drops dirty entries with `gen <= value` and keeps the rest; without
    /// it, fails with [`ControlFailure::Dirty`] if any dirty entry exists.
    fn checkout(
        &self,
        root_tree_id: &TreeId,
        keep_entries_after_gen: Option<u64>,
    ) -> Result<(), ControlFailure>;

    /// The root tree currently served, for `ControlAttach`.
    fn current_root(&self) -> TreeId;

    /// Whether any dirty entry exists, to re-announce after attaching.
    fn has_dirty_entries(&self) -> bool;
}

/// Raised by the overlay to send `WorkspaceDirty`. Cheap, non-blocking and
/// infallible, so it may be called with the store locked.
#[derive(Clone, Debug)]
pub struct DirtySignal {
    sender: mpsc::UnboundedSender<()>,
    stream: Arc<StreamState>,
}

/// The `Control` stream's end of a [`DirtySignal`].
#[derive(Debug)]
pub struct DirtyReceiver {
    receiver: mpsc::UnboundedReceiver<()>,
    stream: Arc<StreamState>,
}

impl DirtySignal {
    /// A signal and the receiver that [`run_control`] consumes.
    pub fn new() -> (DirtySignal, DirtyReceiver) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let stream = Arc::new(StreamState::default());
        (
            DirtySignal {
                sender,
                stream: stream.clone(),
            },
            DirtyReceiver { receiver, stream },
        )
    }

    /// Whether a `Control` stream is attached now, so that a raised signal
    /// reaches jj-daemon without waiting for a reconnect.
    pub fn is_attached(&self) -> bool {
        self.stream.session().is_some()
    }

    /// The requests the attached stream received whose answer the transport
    /// has not taken yet: a running snapshot or checkout, or an answer still
    /// queued. 0 when no stream is attached, since what an old stream had in
    /// flight is void.
    pub fn unanswered_requests(&self) -> usize {
        self.stream
            .session()
            .map_or(0, |session| session.unanswered.load(Ordering::SeqCst))
    }

    /// Whether the transport took the answer to the last `CheckoutRequest`
    /// received; `true` before any. `false` from the request on, and still
    /// `false` on later streams if its stream broke first, until the next
    /// `CheckoutRequest`: jj-daemon publishes a checkout's operation only on
    /// that answer, and drops it on the next attach. It turns `true` before
    /// [`Self::unanswered_requests`] counts the answer as taken.
    pub fn checkout_answer_sent(&self) -> bool {
        self.stream.owed_checkout().is_none()
    }

    /// Whether the attached stream answered a snapshot that reported changes
    /// and has received no `CheckoutRequest` since: jj-daemon is committing
    /// that snapshot, and the checkout that retires its entries is due.
    pub fn checkout_due(&self) -> bool {
        self.stream
            .session()
            .is_some_and(|session| session.checkout_due.load(Ordering::SeqCst))
    }

    /// Marks jjfsd as stopping: every `WorkspaceDirty` sent from now on, on
    /// this stream or a later one, carries `stopping`, so that jj-daemon
    /// snapshots at once instead of after its interval or a retry's backoff,
    /// which could outlast the stop's wait.
    pub fn mark_stopping(&self) {
        self.stream.stopping.store(true, Ordering::SeqCst);
    }

    /// Queues one `WorkspaceDirty` message. Does nothing once the stream is
    /// gone.
    pub fn raise(&self) {
        // A closed receiver means jjfsd is shutting down; nothing to tell.
        let _ = self.sender.send(());
    }
}

impl DirtyReceiver {
    /// Waits for the next signal. Returns `false` once every
    /// [`DirtySignal`] is dropped.
    pub async fn recv(&mut self) -> bool {
        self.receiver.recv().await.is_some()
    }

    /// A pending signal, if any, without waiting.
    pub fn try_recv(&mut self) -> Option<()> {
        self.receiver.try_recv().ok()
    }
}

/// What a [`DirtySignal`] tells about the `Control` stream.
#[derive(Debug)]
struct StreamState {
    /// The attached stream's exchange; `None` while no stream is attached.
    session: Mutex<Option<Arc<SessionState>>>,
    /// The request id of the `CheckoutRequest` whose answer the transport
    /// has not taken; see [`DirtySignal::checkout_answer_sent`]. Outlives
    /// the streams: an answer lost with its stream stays owed.
    owed_checkout: Mutex<Option<u64>>,
    /// See [`DirtySignal::mark_stopping`].
    stopping: AtomicBool,
}

impl Default for StreamState {
    fn default() -> Self {
        Self {
            session: Mutex::new(None),
            owed_checkout: Mutex::new(None),
            stopping: AtomicBool::new(false),
        }
    }
}

impl StreamState {
    fn owed_checkout(&self) -> std::sync::MutexGuard<'_, Option<u64>> {
        self.owed_checkout
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Where the attached stream stands with jj-daemon's requests.
#[derive(Debug, Default)]
struct SessionState {
    /// Requests received whose answer the transport has not taken yet.
    unanswered: AtomicUsize,
    /// See [`DirtySignal::checkout_due`].
    checkout_due: AtomicBool,
}

impl StreamState {
    fn session(&self) -> Option<Arc<SessionState>> {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn set(&self, session: Option<Arc<SessionState>>) {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = session;
    }
}

/// Marks a stream attached for as long as it lives, however the session ends
/// (an abort included).
struct AttachedGuard(Arc<StreamState>);

impl AttachedGuard {
    fn new(state: &Arc<StreamState>, session: &Arc<SessionState>) -> Self {
        state.set(Some(session.clone()));
        Self(state.clone())
    }
}

impl Drop for AttachedGuard {
    fn drop(&mut self) {
        self.0.set(None);
    }
}

/// Whether `message` answers a request.
fn is_answer(message: &v1alpha::ControlFromJjfsd) -> bool {
    matches!(
        message.msg,
        Some(FromJjfsd::SnapshotResult(_) | FromJjfsd::CheckoutDone(_) | FromJjfsd::Error(_))
    )
}

/// Timing of [`run_control`]'s reconnects and deadlines. The defaults are what
/// the binary uses; tests shorten them.
#[derive(Clone, Debug)]
pub struct ControlOptions {
    /// A stream must have lasted this long, counted from its attach, for the
    /// backoff to start over after it breaks. Without it a daemon that
    /// accepts the stream and then breaks it at once would be retried every
    /// `backoff_initial`.
    pub stable_after: Duration,
    /// How long to wait for a request still running in the handler: after a
    /// break, and on each later attempt before attaching. A longer one is
    /// left running and its answer is dropped; no stream attaches until it is
    /// done.
    pub handler_wait: Duration,
    /// The first wait before a retry; it doubles up to `backoff_max`.
    pub backoff_initial: Duration,
    /// The longest wait after jj-daemon could not be reached (no socket,
    /// `UNAVAILABLE`, `DEADLINE_EXCEEDED`, a deadline of ours, a closed
    /// stream).
    pub backoff_max: Duration,
    /// The longest wait after an error jj-daemon itself answered with, or a
    /// failing handler: each attempt makes jj-daemon load the repository, so
    /// a failure that persists is not retried every `backoff_max`. Also the
    /// interval of retries after `FAILED_PRECONDITION` while writes are not
    /// yet snapshotted.
    pub error_backoff_max: Duration,
    /// The deadline for `Hello`.
    pub open_timeout: Duration,
    /// The deadline for opening the `Control` stream once `Hello` answered:
    /// jj-daemon reconciles the workspace first (under its command lock, with
    /// a repository load), which can take longer than `Hello`, and an attempt
    /// given up too early would only queue another reconcile.
    pub attach_timeout: Duration,
}

impl Default for ControlOptions {
    fn default() -> Self {
        Self {
            stable_after: Duration::from_secs(2),
            handler_wait: Duration::from_secs(5),
            backoff_initial: Duration::from_millis(200),
            backoff_max: Duration::from_secs(2),
            error_backoff_max: Duration::from_secs(30),
            open_timeout: Duration::from_secs(10),
            attach_timeout: Duration::from_secs(120),
        }
    }
}

/// Runs the `Control` stream for `workspace` until it ends for good: attach,
/// serve requests through `handler`, forward `dirty` signals, and reconnect
/// after a break. The binary spawns it on the runtime after mounting.
///
/// * **Reconnecting.** After a break, and also if the first attach fails, it
///   retries for as long as jj-daemon stays away, with a backoff from 200 ms
///   doubling to 2 s, so a restarting jj-daemon is picked up however long the
///   restart takes. Every new connection calls `Hello` again and attaches
///   again. The backoff starts over only when the stream that broke had lasted
///   at least 2 s from its attach, so a daemon that accepts and then drops the
///   stream at once is retried every 2 s, not in a busy loop. After an error
///   jj-daemon itself answered with (`INTERNAL`, `UNIMPLEMENTED`...) or a
///   panicking handler, the backoff keeps doubling up to 30 s. `Hello` has a
///   deadline of 10 s and opening the stream one of 120 s (jj-daemon reconciles
///   the workspace before it answers); past it, the attempt counts as failed.
/// * **Logging.** The first failure of an outage is a warning, then one warning
///   every 30 s while it lasts, and an info line at each attach after a
///   failure; streams that break within 2 s of their attach belong to the
///   outage.
/// * **A request still running** when the stream breaks is void and its answer
///   is dropped. A new stream does not attach until it has finished, because
///   the attach root tells jj-daemon whether a checkout was applied: each
///   attempt waits for it at most 5 s and is then retried. Known limit: the
///   handler runs on `spawn_blocking`, which cannot be cancelled or bounded, so
///   a stuck handler keeps its thread, and holds back the attach, until the
///   process exits.
/// * **Ending.** Only `FAILED_PRECONDITION` (a workspace jj-daemon does not
///   serve, a root it cannot reconcile, or a different major version) ends it,
///   with that error, and only if the handler holds no dirty entry: the binary
///   unmounts when this returns, and the writes not yet snapshotted would be
///   lost, though jj-daemon's own hint tells users to copy them out of the
///   mount. With dirty entries it logs an error and asks again every 30 s,
///   until jj-daemon accepts or the workspace is clean. Every other failure,
///   including a panicking handler, is retried. It never returns `Ok`.
/// * **Shutdown.** There is no shutdown parameter, to keep this signature. On a
///   signal the binary first lets the stream run while it waits, bounded, for a
///   snapshot of unsnapshotted writes; then it aborts the task and calls
///   `Runtime::shutdown_timeout`, which bounds a handler still running on a
///   blocking thread. Aborting drops a request in flight, and an answer not yet
///   taken by the transport: jj-daemon then drops that operation. So the binary
///   first stops checkouts from retiring anything and waits, bounded, for one
///   that did to answer ([`DirtySignal::checkout_answer_sent`]).
pub async fn run_control(
    channel: tonic::transport::Channel,
    workspace: WorkspaceRef,
    handler: Arc<dyn ControlHandler>,
    dirty: DirtyReceiver,
) -> VfsResult<()> {
    run_control_with(
        channel,
        workspace,
        handler,
        dirty,
        ControlOptions::default(),
    )
    .await
}

/// [`run_control`] with other timing.
pub async fn run_control_with(
    channel: tonic::transport::Channel,
    workspace: WorkspaceRef,
    handler: Arc<dyn ControlHandler>,
    dirty: DirtyReceiver,
    options: ControlOptions,
) -> VfsResult<()> {
    let mut carried = Carried {
        dirty,
        dirty_open: true,
        lingering: None,
        outage: None,
    };
    let mut backoff = options.backoff_initial;
    loop {
        let end = run_session(&channel, &workspace, &handler, &mut carried, &options).await;
        let (error, attached_at, broke_at, slow) = match end {
            SessionEnd::Final(Ok(())) => return Ok(()),
            SessionEnd::Final(Err(error)) => {
                if !holds_dirty_entries(&handler).await {
                    return Err(error);
                }
                record_failure(&mut carried.outage, tokio::time::Instant::now());
                tracing::error!(
                    %workspace,
                    %error,
                    retry_in = ?options.error_backoff_max,
                    "jj-daemon refuses this workspace, so it cannot be synced. jjfsd keeps the \
                     mount: the files written since the last snapshot can still be read and \
                     copied out of it. It asks jj-daemon again later."
                );
                tokio::time::sleep(options.error_backoff_max).await;
                continue;
            }
            SessionEnd::Broken {
                error,
                attached_at,
                at,
                slow,
            } => (error, attached_at, at, slow),
        };
        if is_stable(attached_at, broke_at, &options) {
            backoff = options.backoff_initial;
            // The last outage is over; a stream that broke sooner counts as
            // part of it, so a flapping daemon is not warned about at every
            // flap.
            carried.outage = None;
        }
        let outage = record_failure(&mut carried.outage, broke_at);
        let now = tokio::time::Instant::now();
        let down_for = now.duration_since(outage.since);
        if now >= outage.next_warning {
            outage.next_warning = now + OUTAGE_WARNING_INTERVAL;
            tracing::warn!(
                %workspace,
                %error,
                ?down_for,
                attempts = outage.attempts,
                "jj-daemon's Control stream is down; the mount keeps serving and jjfsd keeps \
                 reconnecting"
            );
        } else {
            tracing::debug!(%workspace, %error, ?backoff, "Control stream is down; retrying");
        }
        let cap = if slow {
            options.error_backoff_max
        } else {
            options.backoff_max
        };
        let wait = backoff.min(cap);
        tokio::time::sleep(wait).await;
        backoff = (wait * 2).min(cap);
    }
}

/// Counts a failed attempt in the outage in progress, starting one at `at` if
/// there is none.
fn record_failure(outage: &mut Option<Outage>, at: tokio::time::Instant) -> &mut Outage {
    let outage = outage.get_or_insert(Outage {
        since: at,
        attempts: 0,
        next_warning: at,
        attached: false,
    });
    outage.attempts += 1;
    // The next attach is logged again, even after a stream that flapped.
    outage.attached = false;
    outage
}

/// Whether the handler holds entries no snapshot has seen. A handler that
/// panics is taken to hold some: that keeps the mount, the safe side.
async fn holds_dirty_entries(handler: &Arc<dyn ControlHandler>) -> bool {
    let handler = handler.clone();
    tokio::task::spawn_blocking(move || handler.has_dirty_entries())
        .await
        .unwrap_or(true)
}

/// How often a lasting outage is logged as a warning.
const OUTAGE_WARNING_INTERVAL: Duration = Duration::from_secs(30);

/// A run of failed attempts, from a break to the next stream that lasts.
struct Outage {
    since: tokio::time::Instant,
    attempts: u64,
    next_warning: tokio::time::Instant,
    /// Whether a stream attached since the last failure, and was logged.
    attached: bool,
}

/// What outlives a stream.
struct Carried {
    dirty: DirtyReceiver,
    dirty_open: bool,
    /// A request that outlived its stream.
    lingering: Option<JoinHandle<v1alpha::ControlFromJjfsd>>,
    /// The outage in progress, if the last stream did not last.
    outage: Option<Outage>,
}

enum SessionEnd {
    /// Stop for good, with this result.
    Final(VfsResult<()>),
    /// The stream broke or never opened; retry.
    Broken {
        error: VfsError,
        /// When the stream opened, if it did: the stream's age counts from
        /// the attach, not from the start of `Hello`.
        attached_at: Option<tokio::time::Instant>,
        /// When it broke.
        at: tokio::time::Instant,
        /// jj-daemon answered with an error, or the handler failed: retry
        /// up to `error_backoff_max` rather than `backoff_max`.
        slow: bool,
    },
}

/// jj-daemon could not be reached, or the stream broke.
fn broken(error: VfsError, attached_at: Option<tokio::time::Instant>) -> SessionEnd {
    SessionEnd::Broken {
        error,
        attached_at,
        at: tokio::time::Instant::now(),
        slow: false,
    }
}

/// jj-daemon answered with an error, or the handler failed.
fn failed(error: VfsError, attached_at: Option<tokio::time::Instant>) -> SessionEnd {
    SessionEnd::Broken {
        error,
        attached_at,
        at: tokio::time::Instant::now(),
        slow: true,
    }
}

/// Whether a stream that attached at `attached_at` and broke at `broke_at`
/// lasted long enough to start the backoff over.
fn is_stable(
    attached_at: Option<tokio::time::Instant>,
    broke_at: tokio::time::Instant,
    options: &ControlOptions,
) -> bool {
    attached_at
        .is_some_and(|attached_at| broke_at.duration_since(attached_at) >= options.stable_after)
}

fn proto_workspace(workspace: &WorkspaceRef) -> Option<v1alpha::WorkspaceRef> {
    Some(v1alpha::WorkspaceRef {
        repository_id: workspace.repository_id.clone(),
        workspace_name: workspace.workspace_name.clone(),
    })
}

/// A request from jj-daemon, queued until its turn.
enum PendingRequest {
    Snapshot {
        request_id: u64,
        /// `ControlFromDaemon.trace_context`.
        trace_context: HashMap<String, String>,
    },
    Checkout {
        request_id: u64,
        root: TreeId,
        keep: Option<u64>,
        /// `ControlFromDaemon.trace_context`.
        trace_context: HashMap<String, String>,
    },
    /// Answered with `ControlError(INTERNAL)` without calling the handler.
    Reject {
        /// What was asked for, as its span names it.
        kind: &'static str,
        request_id: u64,
        message: String,
        /// `ControlFromDaemon.trace_context`.
        trace_context: HashMap<String, String>,
    },
}

fn error_message(request_id: u64, failure: ControlFailure) -> v1alpha::ControlFromJjfsd {
    let (code, message) = match failure {
        ControlFailure::Dirty(message) => (v1alpha::ControlErrorCode::Dirty, message),
        ControlFailure::Internal(message) => (v1alpha::ControlErrorCode::Internal, message),
    };
    v1alpha::ControlFromJjfsd {
        msg: Some(FromJjfsd::Error(v1alpha::ControlError {
            request_id,
            code: code as i32,
            message,
        })),
    }
}

fn outcome_to_proto(request_id: u64, outcome: SnapshotOutcome) -> v1alpha::ControlFromJjfsd {
    use v1alpha::changed_entry::Kind;
    let entries = outcome
        .entries
        .into_iter()
        .map(|entry| v1alpha::ChangedEntry {
            repo_path: entry.repo_path,
            kind: Some(match entry.kind {
                ChangedEntryKind::File {
                    file_id,
                    executable,
                } => Kind::File(v1alpha::changed_entry::File {
                    file_id: file_id.into_bytes(),
                    executable,
                }),
                ChangedEntryKind::Symlink { target } => {
                    Kind::Symlink(v1alpha::changed_entry::Symlink { target })
                }
                ChangedEntryKind::Tree { tree_id } => Kind::Tree(v1alpha::TreeRef {
                    tree_id: tree_id.into_bytes(),
                }),
                ChangedEntryKind::Deleted => Kind::Deleted(v1alpha::changed_entry::Deleted {}),
            }),
        })
        .collect();
    v1alpha::ControlFromJjfsd {
        msg: Some(FromJjfsd::SnapshotResult(v1alpha::SnapshotResult {
            request_id,
            snapshot_gen: outcome.snapshot_gen,
            entries,
            base_root_tree_id: outcome.base_root_tree_id.into_bytes(),
        })),
    }
}

/// Runs one request on a blocking thread and builds the answer. A panic in the
/// handler becomes `ControlError(INTERNAL)`.
fn spawn_request(
    handler: &Arc<dyn ControlHandler>,
    request: PendingRequest,
) -> JoinHandle<v1alpha::ControlFromJjfsd> {
    let handler = handler.clone();
    tokio::task::spawn_blocking(move || match request {
        PendingRequest::Reject {
            kind,
            request_id,
            message,
            trace_context,
        } => {
            let span = telemetry::request_span(kind, request_id, &trace_context);
            telemetry::record_failure(&span, "rejected");
            error_message(request_id, ControlFailure::Internal(message))
        }
        PendingRequest::Snapshot {
            request_id,
            trace_context,
        } => {
            // In the trace of the jj command that asked, the uploads included.
            let span = telemetry::request_span("snapshot", request_id, &trace_context);
            span.in_scope(
                || match catch_unwind(AssertUnwindSafe(|| handler.snapshot())) {
                    Ok(Ok(outcome)) => outcome_to_proto(request_id, outcome),
                    Ok(Err(failure)) => {
                        telemetry::record_failure(&span, failure_kind(&failure));
                        error_message(request_id, failure)
                    }
                    Err(_) => {
                        telemetry::record_failure(&span, "panic");
                        error_message(
                            request_id,
                            ControlFailure::Internal("snapshot handler panicked".to_owned()),
                        )
                    }
                },
            )
        }
        PendingRequest::Checkout {
            request_id,
            root,
            keep,
            trace_context,
        } => {
            let span = telemetry::request_span("checkout", request_id, &trace_context);
            span.in_scope(|| {
                match catch_unwind(AssertUnwindSafe(|| handler.checkout(&root, keep))) {
                    Ok(Ok(())) => v1alpha::ControlFromJjfsd {
                        msg: Some(FromJjfsd::CheckoutDone(v1alpha::CheckoutDone {
                            request_id,
                        })),
                    },
                    Ok(Err(failure)) => {
                        telemetry::record_failure(&span, failure_kind(&failure));
                        error_message(request_id, failure)
                    }
                    Err(_) => {
                        // It may have panicked halfway through retiring
                        // entries.
                        renew_instance_id();
                        telemetry::record_failure(&span, "panic");
                        error_message(
                            request_id,
                            ControlFailure::Internal("checkout handler panicked".to_owned()),
                        )
                    }
                }
            })
        }
    })
}

/// The instance id sent in every `ControlAttach`: 32 lowercase hex digits,
/// drawn at the first call and kept on every reconnect, so that jj-daemon
/// can tell that jjfsd still holds every write it hasn't retired. A
/// restart draws another (the overlay keeps no dirty entry across one), and
/// so does a checkout whose apply pass failed or panicked
/// ([`renew_instance_id`]): it may have retired some entries, and the next
/// attach must not claim they are still held.
pub fn instance_id() -> String {
    instance_id_slot()
        .lock()
        .expect("instance id lock")
        .get_or_insert_with(draw_instance_id)
        .clone()
}

/// Draws a new instance id, which the next attach carries: called when a
/// checkout may have retired some dirty entries but failed or panicked, so
/// that jj-daemon no longer takes this process as the one holding the
/// writes it reported.
pub fn renew_instance_id() {
    let new = draw_instance_id();
    tracing::info!(instance_id = %new, "a checkout failed halfway: new instance id");
    *instance_id_slot().lock().expect("instance id lock") = Some(new);
}

fn instance_id_slot() -> &'static Mutex<Option<String>> {
    static ID: Mutex<Option<String>> = Mutex::new(None);
    &ID
}

fn draw_instance_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the OS random source");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The failure's kind, for the request's span.
fn failure_kind(failure: &ControlFailure) -> &'static str {
    match failure {
        ControlFailure::Dirty(_) => "dirty",
        ControlFailure::Internal(_) => "internal",
    }
}

/// One `Control` stream, from attach to its end.
async fn run_session(
    channel: &tonic::transport::Channel,
    workspace: &WorkspaceRef,
    handler: &Arc<dyn ControlHandler>,
    carried: &mut Carried,
    options: &ControlOptions,
) -> SessionEnd {
    let dirty = &mut carried.dirty;
    let dirty_open = &mut carried.dirty_open;
    let lingering = &mut carried.lingering;
    // Every new connection starts with Hello. A different major version is
    // final, like an unknown workspace.
    match tokio::time::timeout(options.open_timeout, hello(channel)).await {
        Ok(Ok(())) => {}
        Ok(Err(status)) => return end_for_status(&status, None),
        Err(_) => return broken(VfsError::unavailable("Hello timed out"), None),
    }

    // A request that outlived the last stream may be a checkout: the attach
    // root tells jj-daemon whether it was applied, so wait for it first; if
    // it is still running, this attempt fails and a later one waits again.
    if let Some(mut stuck) = lingering.take()
        && tokio::time::timeout(options.handler_wait, &mut stuck)
            .await
            .is_err()
    {
        *lingering = Some(stuck);
        return broken(
            VfsError::unavailable("a request is still running in the handler"),
            None,
        );
    }

    // The handler locks the inode store, so even these two calls leave the
    // runtime threads.
    let (root, has_dirty) = {
        let handler = handler.clone();
        match tokio::task::spawn_blocking(move || {
            (handler.current_root(), handler.has_dirty_entries())
        })
        .await
        {
            Ok(state) => state,
            // A panic. Ending here would unmount and lose the writes not yet
            // snapshotted, so retry like any other failure.
            Err(error) => {
                return failed(
                    VfsError::internal(format!("control handler failed: {error}")),
                    None,
                );
            }
        }
    };

    let (sender, receiver) = mpsc::channel::<v1alpha::ControlFromJjfsd>(16);
    let attach = v1alpha::ControlFromJjfsd {
        msg: Some(FromJjfsd::Attach(v1alpha::ControlAttach {
            workspace: proto_workspace(workspace),
            root_tree_id: root.into_bytes(),
            instance_id: instance_id(),
        })),
    };
    // The attach is queued before the call, so it is the first message.
    sender.try_send(attach).expect("an empty channel has room");

    let mut client =
        VfsControlClient::new(channel.clone()).max_decoding_message_size(MAX_MESSAGE_BYTES);
    // An answer counts as sent once the transport takes it from the stream:
    // from then on, aborting this task no longer drops it.
    let session = Arc::new(SessionState::default());
    let outbound = ReceiverStream::new(receiver).map({
        let session = session.clone();
        let stream = dirty.stream.clone();
        move |message| {
            // Before the count below, so that a reader that sees the answer
            // counted also sees it sent.
            let answered = match &message.msg {
                Some(FromJjfsd::CheckoutDone(done)) => Some(done.request_id),
                Some(FromJjfsd::Error(error)) => Some(error.request_id),
                _ => None,
            };
            if let Some(answered) = answered {
                let mut owed = stream.owed_checkout();
                if *owed == Some(answered) {
                    *owed = None;
                }
            }
            if let Some(FromJjfsd::SnapshotResult(result)) = &message.msg
                && !result.entries.is_empty()
            {
                session.checkout_due.store(true, Ordering::SeqCst);
            }
            if is_answer(&message) {
                session.unanswered.fetch_sub(1, Ordering::SeqCst);
            }
            message
        }
    });
    let opening = client.control(Request::new(outbound));
    let mut inbound = match tokio::time::timeout(options.attach_timeout, opening).await {
        Ok(Ok(response)) => response.into_inner(),
        Ok(Err(status)) => return end_for_status(&status, None),
        Err(_) => {
            return broken(
                VfsError::unavailable("opening the Control stream timed out"),
                None,
            );
        }
    };

    let attached_at = tokio::time::Instant::now();
    let attached = AttachedGuard::new(&dirty.stream, &session);
    if let Some(outage) = carried.outage.as_mut()
        && !outage.attached
    {
        outage.attached = true;
        tracing::info!(
            %workspace,
            down_for = ?attached_at.duration_since(outage.since),
            attempts = outage.attempts,
            "Control stream attached again"
        );
    }
    if has_dirty {
        // One announcement covers every signal queued so far.
        while dirty.try_recv().is_some() {}
        if sender
            .send(dirty_message(workspace, &dirty.stream))
            .await
            .is_err()
        {
            return broken(
                VfsError::unavailable("Control stream closed"),
                Some(attached_at),
            );
        }
    }

    let mut queue: VecDeque<PendingRequest> = VecDeque::new();
    let mut running: Option<JoinHandle<v1alpha::ControlFromJjfsd>> = None;
    let end = loop {
        if running.is_none()
            && let Some(request) = queue.pop_front()
        {
            running = Some(spawn_request(handler, request));
        }
        tokio::select! {
            joined = async { running.as_mut().expect("guarded").await }, if running.is_some() => {
                running = None;
                match joined {
                    Ok(answer) => {
                        if sender.send(answer).await.is_err() {
                            break broken(VfsError::unavailable("Control stream closed"), Some(attached_at));
                        }
                    }
                    Err(error) => {
                        break failed(
                            VfsError::internal(format!("control handler task failed: {error}")),
                            Some(attached_at),
                        );
                    }
                }
            }
            message = inbound.message() => match message {
                Ok(Some(message)) => match message.msg {
                    Some(FromDaemon::SnapshotRequest(request)) => {
                        session.unanswered.fetch_add(1, Ordering::SeqCst);
                        queue.push_back(match check_workspace(workspace, &request.workspace) {
                            Ok(()) => PendingRequest::Snapshot {
                                request_id: request.request_id,
                                trace_context: message.trace_context,
                            },
                            Err(error) => PendingRequest::Reject {
                                kind: "snapshot",
                                request_id: request.request_id,
                                message: error,
                                trace_context: message.trace_context,
                            },
                        });
                    }
                    Some(FromDaemon::CheckoutRequest(request)) => {
                        session.unanswered.fetch_add(1, Ordering::SeqCst);
                        session.checkout_due.store(false, Ordering::SeqCst);
                        *dirty.stream.owed_checkout() = Some(request.request_id);
                        queue.push_back(match check_workspace(workspace, &request.workspace) {
                            Ok(()) => PendingRequest::Checkout {
                                request_id: request.request_id,
                                root: TreeId::new(request.root_tree_id),
                                keep: request.keep_entries_after_gen,
                                trace_context: message.trace_context,
                            },
                            Err(error) => PendingRequest::Reject {
                                kind: "checkout",
                                request_id: request.request_id,
                                message: error,
                                trace_context: message.trace_context,
                            },
                        });
                    }
                    None => tracing::warn!("ignoring a Control message of unknown kind"),
                },
                Ok(None) => {
                    break broken(VfsError::unavailable("Control stream closed"), Some(attached_at));
                }
                Err(status) => break end_for_status(&status, Some(attached_at)),
            },
            signal = dirty.recv(), if *dirty_open => {
                if !signal {
                    *dirty_open = false;
                } else if sender.send(dirty_message(workspace, &dirty.stream)).await.is_err() {
                    break broken(VfsError::unavailable("Control stream closed"), Some(attached_at));
                }
            }
        }
    };
    // Detached from here on, so that a shutdown waiting on this stream sees
    // at once that it broke.
    drop(attached);
    // A request in flight is void, but the handler cannot be interrupted: wait
    // for it, within limits, so that the next attach sees a settled
    // workspace. One that takes longer is left for the next stream to wait
    // for before it attaches.
    if let Some(mut running) = running
        && tokio::time::timeout(options.handler_wait, &mut running)
            .await
            .is_err()
    {
        *lingering = Some(running);
    }
    end
}

fn dirty_message(workspace: &WorkspaceRef, stream: &StreamState) -> v1alpha::ControlFromJjfsd {
    v1alpha::ControlFromJjfsd {
        msg: Some(FromJjfsd::WorkspaceDirty(v1alpha::WorkspaceDirty {
            workspace: proto_workspace(workspace),
            stopping: stream.stopping.load(Ordering::SeqCst),
        })),
    }
}

fn end_for_status(status: &tonic::Status, attached_at: Option<tokio::time::Instant>) -> SessionEnd {
    let error = crate::cas_grpc::status_to_vfs_error(status);
    match status.code() {
        Code::FailedPrecondition => SessionEnd::Final(Err(error)),
        // jj-daemon unreachable: a status tonic built from a transport error
        // (it keeps that error as its source), or one meaning "try again".
        Code::Unavailable | Code::DeadlineExceeded => broken(error, attached_at),
        _ if std::error::Error::source(status).is_some() => broken(error, attached_at),
        _ => failed(error, attached_at),
    }
}

/// `Hello` on a fresh connection: a different major version is
/// `FAILED_PRECONDITION`, like the server's own refusal.
async fn hello(channel: &tonic::transport::Channel) -> Result<(), tonic::Status> {
    let mut client = VfsObjectsClient::new(channel.clone());
    let response = client
        .hello(v1alpha::HelloRequest {
            version: Some(PROTOCOL_VERSION),
            features: vec![],
        })
        .await?
        .into_inner();
    let version = response
        .version
        .ok_or_else(|| tonic::Status::unavailable("Hello carries no version"))?;
    check_compatible(&version)
}

/// A request must name the workspace this stream is attached to. A request
/// without a workspace is taken to mean it.
fn check_workspace(
    attached: &WorkspaceRef,
    requested: &Option<v1alpha::WorkspaceRef>,
) -> Result<(), String> {
    match requested {
        Some(requested)
            if requested.repository_id != attached.repository_id
                || requested.workspace_name != attached.workspace_name =>
        {
            Err(format!(
                "request for workspace {}/{}, but this stream serves {attached}",
                requested.repository_id, requested.workspace_name
            ))
        }
        _ => Ok(()),
    }
}
