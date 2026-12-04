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
//!   `ControlAttach` with [`ControlHandler::current_root`]. If jjfsd holds
//!   dirty entries ([`ControlHandler::has_dirty_entries`]), it sends
//!   `WorkspaceDirty` right after attaching, whatever the overlay's
//!   `dirty_announced` flag says.
//! * Serves requests one at a time, in the order they arrive (jj-daemon sends
//!   at most one at a time). Each `SnapshotRequest` and `CheckoutRequest` is
//!   answered exactly once, with the same request id: the handler's result, or
//!   `ControlError`.
//! * On a broken stream it reconnects with a backoff (200 ms to 2 s, for 30 s
//!   per break) and attaches again, after a fresh `Hello`; requests in flight
//!   are void. `FAILED_PRECONDITION` (jj-daemon does not serve the workspace)
//!   is final. A request that names another workspace is answered with
//!   `ControlError`.
//! * **Threads.** Messages arrive on tokio. The handler is called inside
//!   `tokio::task::spawn_blocking`, never on a runtime thread, because it locks
//!   the inode store; it may call `Handle::block_on` for uploads, after
//!   releasing the store lock.
//! * `WorkspaceDirty` is sent whenever the overlay raises its [`DirtySignal`];
//!   the overlay decides when (the `dirty_announced` flag rule in the proto).

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::time::Duration;

use core_vfs::error::VfsError;
use core_vfs::error::VfsResult;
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
use tokio_stream::wrappers::ReceiverStream;
use tonic::Code;
use tonic::Request;

use crate::cas::FileId;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;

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
}

/// The `Control` stream's end of a [`DirtySignal`].
#[derive(Debug)]
pub struct DirtyReceiver {
    receiver: mpsc::UnboundedReceiver<()>,
}

impl DirtySignal {
    /// A signal and the receiver that [`run_control`] consumes.
    pub fn new() -> (DirtySignal, DirtyReceiver) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (DirtySignal { sender }, DirtyReceiver { receiver })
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

/// Timing of [`run_control`]'s reconnects and deadlines. The defaults are what
/// the binary uses; tests shorten them.
#[derive(Clone, Debug)]
pub struct ControlOptions {
    /// How long to keep retrying, counted from the start or from the last
    /// break of a stable stream, before giving up. `Hello` and opening the
    /// stream are cut short to fit in what is left of it.
    pub reconnect_budget: Duration,
    /// A stream must have lasted this long, counted from its attach, for the
    /// budget and the backoff to start over after it breaks. Without it a
    /// daemon that accepts the stream and then breaks it at once would be
    /// retried for ever.
    pub stable_after: Duration,
    /// How long, after a break, to wait for a request still running in the
    /// handler, cut short to what is left of the budget. A longer one is left
    /// running and its answer is dropped; the next stream waits for it
    /// before it attaches.
    pub handler_wait: Duration,
    /// The first wait before a retry; it doubles up to `backoff_max`.
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    /// The deadline for `Hello` and for opening the `Control` stream.
    pub open_timeout: Duration,
}

impl Default for ControlOptions {
    fn default() -> Self {
        Self {
            reconnect_budget: Duration::from_secs(30),
            stable_after: Duration::from_secs(2),
            handler_wait: Duration::from_secs(5),
            backoff_initial: Duration::from_millis(200),
            backoff_max: Duration::from_secs(2),
            open_timeout: Duration::from_secs(10),
        }
    }
}

/// Runs the `Control` stream for `workspace` until it ends for good: attach,
/// serve requests through `handler`, forward `dirty` signals, and reconnect
/// after a break. The binary spawns it on the runtime after mounting.
///
/// * **Reconnecting.** After a break, and also if the first attach fails, it
///   retries with a backoff from 200 ms to 2 s for 30 s, so a restarting
///   jj-daemon is picked up. Every new connection calls `Hello` again and
///   attaches again. The 30 s start over, counted from the break, only when the
///   stream that broke had lasted at least 2 s; a daemon that accepts and then
///   drops the stream at once is not retried for ever.
/// * **Time to give up.** At most the budget (30 s) after the break, plus
///   scheduling: `Hello`, opening the stream and each wait are cut short to
///   what is left of it, and the wait for a request still running in the
///   handler (at most 5 s) falls inside it.
/// * **A request still running** when the stream breaks is void and its answer
///   is dropped. A new stream does not attach until it has finished, because
///   the attach root tells jj-daemon whether a checkout was applied; that wait
///   counts against the budget, so a handler stuck for good ends this with an
///   error. Known limit: the handler runs on `spawn_blocking`, which cannot be
///   cancelled or bounded, so a stuck handler keeps its thread until the
///   process exits.
/// * **Ending.** `FAILED_PRECONDITION` (a workspace jj-daemon does not serve,
///   or a different major version) ends it at once with that error; so does
///   running out of the budget. It never returns `Ok` while jj-daemon is up.
/// * **Shutdown.** There is no shutdown parameter, to keep this signature. The
///   binary aborts the task and calls `Runtime::shutdown_timeout`, which bounds
///   a handler still running on a blocking thread. Aborting loses nothing:
///   requests in flight are void on the daemon's side anyway.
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
    };
    let mut give_up_at = tokio::time::Instant::now() + options.reconnect_budget;
    let mut backoff = options.backoff_initial;
    loop {
        let end = run_session(
            &channel,
            &workspace,
            &handler,
            &mut carried,
            &options,
            give_up_at,
        )
        .await;
        let (error, attached_at, broke_at) = match end {
            SessionEnd::Final(result) => return result,
            SessionEnd::Broken {
                error,
                attached_at,
                at,
            } => (error, attached_at, at),
        };
        if is_stable(attached_at, broke_at, &options) {
            give_up_at = broke_at + options.reconnect_budget;
            backoff = options.backoff_initial;
        }
        let now = tokio::time::Instant::now();
        if now >= give_up_at {
            return Err(error);
        }
        tracing::warn!(%workspace, %error, ?backoff, "Control stream is down; retrying");
        tokio::time::sleep(backoff.min(give_up_at - now)).await;
        backoff = (backoff * 2).min(options.backoff_max);
        if tokio::time::Instant::now() >= give_up_at {
            return Err(error);
        }
    }
}

/// What outlives a stream.
struct Carried {
    dirty: DirtyReceiver,
    dirty_open: bool,
    /// A request that outlived its stream.
    lingering: Option<JoinHandle<v1alpha::ControlFromJjfsd>>,
}

enum SessionEnd {
    /// Stop for good, with this result.
    Final(VfsResult<()>),
    /// The stream broke or never opened; retry if the budget allows.
    Broken {
        error: VfsError,
        /// When the stream opened, if it did: the stream's age counts from
        /// the attach, not from the start of `Hello`.
        attached_at: Option<tokio::time::Instant>,
        /// When it broke.
        at: tokio::time::Instant,
    },
}

fn broken(error: VfsError, attached_at: Option<tokio::time::Instant>) -> SessionEnd {
    SessionEnd::Broken {
        error,
        attached_at,
        at: tokio::time::Instant::now(),
    }
}

/// Whether a stream that attached at `attached_at` and broke at `broke_at`
/// lasted long enough to renew the budget.
fn is_stable(
    attached_at: Option<tokio::time::Instant>,
    broke_at: tokio::time::Instant,
    options: &ControlOptions,
) -> bool {
    attached_at
        .is_some_and(|attached_at| broke_at.duration_since(attached_at) >= options.stable_after)
}

fn remaining(deadline: tokio::time::Instant) -> Duration {
    deadline.saturating_duration_since(tokio::time::Instant::now())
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
    },
    Checkout {
        request_id: u64,
        root: TreeId,
        keep: Option<u64>,
    },
    /// Answered with `ControlError(INTERNAL)` without calling the handler.
    Reject {
        request_id: u64,
        message: String,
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
            request_id,
            message,
        } => error_message(request_id, ControlFailure::Internal(message)),
        PendingRequest::Snapshot { request_id } => {
            match catch_unwind(AssertUnwindSafe(|| handler.snapshot())) {
                Ok(Ok(outcome)) => outcome_to_proto(request_id, outcome),
                Ok(Err(failure)) => error_message(request_id, failure),
                Err(_) => error_message(
                    request_id,
                    ControlFailure::Internal("snapshot handler panicked".to_owned()),
                ),
            }
        }
        PendingRequest::Checkout {
            request_id,
            root,
            keep,
        } => match catch_unwind(AssertUnwindSafe(|| handler.checkout(&root, keep))) {
            Ok(Ok(())) => v1alpha::ControlFromJjfsd {
                msg: Some(FromJjfsd::CheckoutDone(v1alpha::CheckoutDone {
                    request_id,
                })),
            },
            Ok(Err(failure)) => error_message(request_id, failure),
            Err(_) => error_message(
                request_id,
                ControlFailure::Internal("checkout handler panicked".to_owned()),
            ),
        },
    })
}

/// One `Control` stream, from attach to its end.
async fn run_session(
    channel: &tonic::transport::Channel,
    workspace: &WorkspaceRef,
    handler: &Arc<dyn ControlHandler>,
    carried: &mut Carried,
    options: &ControlOptions,
    deadline: tokio::time::Instant,
) -> SessionEnd {
    let dirty = &mut carried.dirty;
    let dirty_open = &mut carried.dirty_open;
    let lingering = &mut carried.lingering;
    // Every new connection starts with Hello. A different major version is
    // final, like an unknown workspace.
    match tokio::time::timeout(
        options.open_timeout.min(remaining(deadline)),
        hello(channel),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(status)) => return end_for_status(&status, None),
        Err(_) => return broken(VfsError::unavailable("Hello timed out"), None),
    }

    // A request that outlived the last stream may be a checkout: the attach
    // root tells jj-daemon whether it was applied, so wait for it first. The
    // wait counts against the budget; if it runs out, give up the attempt.
    if let Some(mut stuck) = lingering.take()
        && tokio::time::timeout(remaining(deadline), &mut stuck)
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
            Err(error) => {
                return SessionEnd::Final(Err(VfsError::internal(format!(
                    "control handler failed: {error}"
                ))));
            }
        }
    };

    let (sender, receiver) = mpsc::channel::<v1alpha::ControlFromJjfsd>(16);
    let attach = v1alpha::ControlFromJjfsd {
        msg: Some(FromJjfsd::Attach(v1alpha::ControlAttach {
            workspace: proto_workspace(workspace),
            root_tree_id: root.into_bytes(),
        })),
    };
    // The attach is queued before the call, so it is the first message.
    sender.try_send(attach).expect("an empty channel has room");

    let mut client =
        VfsControlClient::new(channel.clone()).max_decoding_message_size(MAX_MESSAGE_BYTES);
    let opening = client.control(Request::new(ReceiverStream::new(receiver)));
    let mut inbound =
        match tokio::time::timeout(options.open_timeout.min(remaining(deadline)), opening).await {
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
    if has_dirty {
        // One announcement covers every signal queued so far.
        while dirty.try_recv().is_some() {}
        if sender.send(dirty_message(workspace)).await.is_err() {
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
                        break SessionEnd::Final(Err(VfsError::internal(format!(
                            "control handler task failed: {error}"
                        ))));
                    }
                }
            }
            message = inbound.message() => match message {
                Ok(Some(message)) => match message.msg {
                    Some(FromDaemon::SnapshotRequest(request)) => {
                        queue.push_back(match check_workspace(workspace, &request.workspace) {
                            Ok(()) => PendingRequest::Snapshot {
                                request_id: request.request_id,
                            },
                            Err(message) => PendingRequest::Reject {
                                request_id: request.request_id,
                                message,
                            },
                        });
                    }
                    Some(FromDaemon::CheckoutRequest(request)) => {
                        queue.push_back(match check_workspace(workspace, &request.workspace) {
                            Ok(()) => PendingRequest::Checkout {
                                request_id: request.request_id,
                                root: TreeId::new(request.root_tree_id),
                                keep: request.keep_entries_after_gen,
                            },
                            Err(message) => PendingRequest::Reject {
                                request_id: request.request_id,
                                message,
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
                } else if sender.send(dirty_message(workspace)).await.is_err() {
                    break broken(VfsError::unavailable("Control stream closed"), Some(attached_at));
                }
            }
        }
    };
    // A request in flight is void, but the handler cannot be interrupted: wait
    // for it, within limits and within what is left of the budget, so that
    // the next attach sees a settled workspace. One that takes longer is left
    // for the next stream to wait for before it attaches.
    let wait = match &end {
        SessionEnd::Broken {
            attached_at, at, ..
        } => {
            let budget_end = if is_stable(*attached_at, *at, options) {
                *at + options.reconnect_budget
            } else {
                deadline
            };
            options.handler_wait.min(remaining(budget_end))
        }
        SessionEnd::Final(_) => options.handler_wait,
    };
    if let Some(mut running) = running
        && tokio::time::timeout(wait, &mut running).await.is_err()
    {
        *lingering = Some(running);
    }
    end
}

fn dirty_message(workspace: &WorkspaceRef) -> v1alpha::ControlFromJjfsd {
    v1alpha::ControlFromJjfsd {
        msg: Some(FromJjfsd::WorkspaceDirty(v1alpha::WorkspaceDirty {
            workspace: proto_workspace(workspace),
        })),
    }
}

fn end_for_status(status: &tonic::Status, attached_at: Option<tokio::time::Instant>) -> SessionEnd {
    let error = crate::cas_grpc::status_to_vfs_error(status);
    if status.code() == Code::FailedPrecondition {
        SessionEnd::Final(Err(error))
    } else {
        broken(error, attached_at)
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
