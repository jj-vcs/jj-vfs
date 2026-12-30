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
//! * Waits for `Settings`, the first message jj-daemon sends, the reply to the
//!   attach, for [`ControlOptions::settings_timeout`]. Until it has arrived and
//!   passed (its jj-lib version equals jjfsd's) the stream is not attached and
//!   no request is served. A stream that closes first ends the attempt like a
//!   broken stream (retried, at most 2 s apart); a wrong or missing first
//!   message is a failure that backs off up to 30 s, like an error jj-daemon
//!   returns. Another jj-lib version is an error by design (jj-daemon and jjfsd
//!   are upgraded and restarted together) that jjfsd never loses a write to: it
//!   first makes the mount read-only (every change fails with `EROFS`,
//!   in-flight ones finish and count), then, if no write is unsnapshotted, ends
//!   with the error, and otherwise keeps the mount read-only and asks again
//!   every 30 s; good `Settings` lift the read-only state. Good `Settings`
//!   replace the stored ones, also when sent again later on the stream; bad
//!   ones are never stored. The handler applies them
//!   ([`ControlHandler::apply_settings`]): those of an attach before they are
//!   stored and before the stream counts as attached, those sent again in turn
//!   with the requests, so a request queued behind them runs with them. One
//!   that cannot be applied ends the stream, and the next attach applies the
//!   settings again; so do queued ones a broken stream drops (the handle and
//!   the classifier converge then). With
//!   [`ControlOptions::give_up_before_settings`], a failure before the first
//!   `Settings` ends [`run_control_with`] with its error: at startup nothing is
//!   mounted yet.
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

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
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
use crate::settings::JJ_LIB_VERSION;
use crate::settings::Settings;
use crate::settings::SettingsHandle;
use crate::settling::NextStart;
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

    /// Like [`Self::checkout`], and also keeps the files and symlinks at
    /// `keep_paths` that the new tree has nothing at, as overlay entries
    /// instead of deleting them (proto `CheckoutRequest.keep_paths`, set by
    /// `jj file untrack`). The default refuses a non-empty list: a handler
    /// that cannot keep must not silently delete what was asked to be kept.
    fn checkout_keeping(
        &self,
        root_tree_id: &TreeId,
        keep_entries_after_gen: Option<u64>,
        keep_paths: &[String],
    ) -> Result<(), ControlFailure> {
        if keep_paths.is_empty() {
            self.checkout(root_tree_id, keep_entries_after_gen)
        } else {
            Err(ControlFailure::Internal(
                "this handler cannot keep files across a checkout".to_owned(),
            ))
        }
    }

    /// Whether an attach announces changes. Unlike [`Self::has_dirty_entries`]
    /// it may leave out what the handler still looks at and then announces
    /// itself.
    fn attaches_with_changes(&self) -> bool {
        self.has_dirty_entries()
    }

    /// Whether jj-daemon waits for the answers: a stream attached, or one ended
    /// while a request still ran. The next stream attaches only once that has
    /// finished, so a handler can stop waiting for what only the answer needs.
    /// Must not block: called on a runtime thread.
    fn answers_are_awaited(&self, _awaited: bool) {}

    /// Whether [`Self::checkout_keeping`] keeps files. Announced to jj-daemon
    /// in `ControlAttach.capabilities` as [`CAP_KEEP_PATHS`]. `false` by
    /// default, like the refusing default of `checkout_keeping`.
    fn keeps_paths(&self) -> bool {
        false
    }

    /// The root tree currently served, for `ControlAttach`.
    fn current_root(&self) -> TreeId;

    /// Whether any dirty entry exists, to re-announce after attaching.
    fn has_dirty_entries(&self) -> bool;

    /// How many changes no snapshot has seen, if it can tell, for messages.
    fn unsaved_changes(&self) -> Option<usize> {
        None
    }

    /// Makes the mount refuse every change with `EROFS` (`true`), or take
    /// them again (`false`). Returns once the changes in flight have finished,
    /// so a [`Self::has_dirty_entries`] that follows counts them, and none
    /// that starts later is acknowledged. Blocking, like every method here. A
    /// handler with no mount to switch does nothing.
    fn set_read_only(&self, _read_only: bool) {}

    /// What becomes of unsaved changes if jjfsd stops, for messages.
    fn at_the_next_start(&self) -> NextStart {
        NextStart::MovesThem
    }

    /// Applies the `Settings` of an attach, or ones jj-daemon sent again.
    /// Called on a blocking thread, in order with the requests: one that
    /// arrived before a request has been applied when the request starts.
    /// An error (or a panic) ends the stream like a failed request, so that
    /// the next attach applies the settings again. Does nothing by default.
    fn apply_settings(&self, _settings: &Settings) -> Result<(), ControlFailure> {
        Ok(())
    }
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
    /// `CheckoutRequest`: jj-daemon publishes a checkout's operation on that
    /// answer. Without it, the current jj-daemon keeps the checkout pending:
    /// it publishes it once a jjfsd serves the checkout's tree, and merges a
    /// snapshot's unpublished operation after a jjfsd restart. A reconnect of
    /// the same jjfsd leaves that to the next snapshot, and a command's
    /// checkout that jjfsd did not apply is dropped. An older jj-daemon drops
    /// it. It turns `true` before [`Self::unanswered_requests`] counts the
    /// answer as taken.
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

    /// Has a stream attached for a test, with `unanswered` requests.
    #[cfg(feature = "test-hooks")]
    pub fn attach_for_tests(&self, unanswered: usize) {
        let session = SessionState::default();
        session.unanswered.store(unanswered, Ordering::SeqCst);
        self.stream.set(Some(Arc::new(session)));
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

/// How long jjfsd waits for `Settings` after the stream is open.
pub const SETTINGS_TIMEOUT: Duration = Duration::from_secs(3);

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
    /// How long to wait for `Settings`, the first message jj-daemon sends as
    /// the reply to the attach, once the stream is open. A stream that sends
    /// nothing in that time, or another message first, or `Settings` of
    /// another jj-lib version, is a failed attach.
    pub settings_timeout: Duration,
    /// Where the `Settings` of each attach are stored.
    pub settings: SettingsHandle,
    /// The jj-lib version `Settings` must name.
    pub jj_lib_version: String,
    /// Ends [`run_control_with`] with the error of a failed attach while no
    /// `Settings` has ever arrived, instead of retrying: nothing is mounted
    /// before them, so there is no write to keep a mount for. For startup.
    pub give_up_before_settings: bool,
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
            settings_timeout: SETTINGS_TIMEOUT,
            settings: SettingsHandle::new(),
            jj_lib_version: JJ_LIB_VERSION.to_owned(),
            give_up_before_settings: false,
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
/// * **jj-lib mismatch.** `Settings` of another jj-lib version stop the mount
///   from taking writes ([`ControlHandler::set_read_only`]) before anything
///   else, so that none is acknowledged and then lost. With no dirty entry the
///   loop then ends with the error (the binary unmounts). With dirty entries it
///   logs an error and asks again every 30 s, read-only, until a matching
///   jj-daemon sends good `Settings`, which lift it.
/// * **Ending.** Otherwise only `FAILED_PRECONDITION` (a workspace jj-daemon
///   does not serve, a root it cannot reconcile, or a different major version)
///   ends it, with that error, and only if the handler holds no dirty entry:
///   the binary unmounts when this returns, and the writes not yet snapshotted
///   would be lost, though jj-daemon's own hint tells users to copy them out of
///   the mount. With dirty entries it logs an error and asks again every 30 s,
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
        read_only: false,
    };
    let mut backoff = options.backoff_initial;
    loop {
        let end = run_session(&channel, &workspace, &handler, &mut carried, &options).await;
        // Before the first Settings nothing is mounted, so nothing is lost by
        // giving up: the caller wants the error, not a retry.
        if options.give_up_before_settings && options.settings.current().is_none() {
            match end {
                SessionEnd::Final(Err(error))
                | SessionEnd::Mismatch(error)
                | SessionEnd::Broken { error, .. } => {
                    return Err(error);
                }
                SessionEnd::Final(Ok(())) => return Ok(()),
            }
        }
        let (error, attached_at, broke_at, slow) = match end {
            SessionEnd::Final(Ok(())) => return Ok(()),
            SessionEnd::Mismatch(error) => {
                // Stop taking writes first, then look: a write that lands
                // after the look would be acknowledged and then lost with the
                // unmount. A refused one is the application's to see.
                set_read_only(&handler, true).await;
                carried.read_only = true;
                if !holds_dirty_entries(&handler).await {
                    return Err(error);
                }
                record_failure(&mut carried.outage, tokio::time::Instant::now());
                let unsaved = match unsaved_changes(&handler).await {
                    Some(1) => "its 1 unsaved change is".to_owned(),
                    Some(count) => format!("its {count} unsaved changes are"),
                    None => "its unsaved changes are".to_owned(),
                };
                let after_a_stop = match handler.at_the_next_start() {
                    NextStart::MovesThem => "moves the unsaved changes to lost-*",
                    NextStart::ShowsThem => {
                        "leaves them behind: the next start shows new and edited files again, but \
                         renames and deletions of files that jj has may be undone"
                    }
                };
                tracing::error!(
                    %workspace,
                    %error,
                    retry_in = ?options.error_backoff_max,
                    "this workspace cannot be synced while jj-daemon and jjfsd run different \
                     jj-lib versions. jjfsd keeps the mount, but it is read-only now: new \
                     writes, creates, renames and deletes fail with EROFS, files can still be \
                     read, and {unsaved} kept. To keep them: start the jj-daemon that matches \
                     this jjfsd (same jj-lib version) and let it take the snapshot, which \
                     lifts the read-only state; jjfsd asks jj-daemon again every 30 s. Only \
                     then stop jjfsd and then jj-daemon, upgrade both, and restart them \
                     together. Stopping jjfsd before that snapshot {after_a_stop}. With no unsaved changes, it is simpler: Upgrade jj-daemon and jjfsd \
                     together and restart them together."
                );
                tokio::time::sleep(options.error_backoff_max).await;
                continue;
            }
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

/// Switches the handler's mount to read-only or back; see
/// [`ControlHandler::set_read_only`]. A handler that panics is left as it is.
async fn set_read_only(handler: &Arc<dyn ControlHandler>, read_only: bool) {
    let handler = handler.clone();
    if let Err(error) = tokio::task::spawn_blocking(move || handler.set_read_only(read_only)).await
    {
        tracing::error!(%error, read_only, "cannot switch the mount's read-only state");
    }
}

/// See [`ControlHandler::unsaved_changes`].
async fn unsaved_changes(handler: &Arc<dyn ControlHandler>) -> Option<usize> {
    let handler = handler.clone();
    tokio::task::spawn_blocking(move || handler.unsaved_changes())
        .await
        .ok()
        .flatten()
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
    lingering: Option<JoinHandle<Completed>>,
    /// The outage in progress, if the last stream did not last.
    outage: Option<Outage>,
    /// The mount was made read-only by a jj-lib mismatch; the next good
    /// `Settings` lifts it.
    read_only: bool,
}

enum SessionEnd {
    /// Stop for good, with this result.
    Final(VfsResult<()>),
    /// jj-daemon runs another jj-lib than jjfsd. Not retried like a refusal:
    /// jjfsd makes the mount read-only first, and only then decides whether
    /// it may exit.
    Mismatch(VfsError),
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
        keep_paths: Vec<String>,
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
    /// `Settings` jj-daemon sent again on the stream: applied through the
    /// handler in turn, so every request queued behind it sees them. Has no
    /// answer.
    Settings(Settings),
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
) -> JoinHandle<Completed> {
    let handler = handler.clone();
    if let PendingRequest::Settings(settings) = request {
        return tokio::task::spawn_blocking(move || apply(&*handler, &settings).map(|()| None));
    }
    tokio::task::spawn_blocking(move || {
        Ok(Some(match request {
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
            PendingRequest::Settings(_) => unreachable!("handled above"),
            PendingRequest::Snapshot {
                request_id,
                trace_context,
            } => {
                // In the trace of the jj command that asked, the uploads
                // included.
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
                keep_paths,
                trace_context,
            } => {
                let span = telemetry::request_span("checkout", request_id, &trace_context);
                span.in_scope(|| {
                    match catch_unwind(AssertUnwindSafe(|| {
                        handler.checkout_keeping(&root, keep, &keep_paths)
                    })) {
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
        }))
    })
}

/// What a queued item completes with: an answer to send, nothing to send, or
/// the reason the stream must end.
type Completed = Result<Option<v1alpha::ControlFromJjfsd>, String>;

/// Applies `settings` through the handler; a failure or a panic is an error.
fn apply(handler: &dyn ControlHandler, settings: &Settings) -> Result<(), String> {
    match catch_unwind(AssertUnwindSafe(|| handler.apply_settings(settings))) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(failure)) => Err(format!(
            "the handler failed to apply the settings: {failure:?}"
        )),
        Err(_) => Err("the handler panicked while applying the settings".to_owned()),
    }
}

/// The instance id sent in every `ControlAttach`: 32 lowercase hex digits,
/// drawn at the first call and kept on every reconnect, so that jj-daemon
/// can tell that jjfsd still holds every write it hasn't retired. A
/// restart draws another, also if it brings writes back: the generations start
/// again, and a machine that crashed may have lost some writes. And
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

/// The capability name of `ControlAttach.capabilities` for keeping files at a
/// checkout (`CheckoutRequest.keep_paths`).
pub const CAP_KEEP_PATHS: &str = "checkout.keep_paths";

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
            (handler.current_root(), handler.attaches_with_changes())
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
            capabilities: handler
                .keeps_paths()
                .then(|| CAP_KEEP_PATHS.to_owned())
                .into_iter()
                .collect(),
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

    // The first message is the reply to the attach: Settings, before any
    // request. Until it has arrived and passed, nothing is served from this
    // stream and it does not count as attached.
    let first = match tokio::time::timeout(options.settings_timeout, inbound.message()).await {
        Ok(Ok(Some(message))) => message,
        Ok(Ok(None)) => {
            return broken(
                VfsError::unavailable(
                    "the Control stream closed before jj-daemon sent Settings, the reply to the \
                     attach",
                ),
                None,
            );
        }
        Ok(Err(status)) => return end_for_status(&status, None),
        Err(_) => {
            // An older jj-daemon never sends Settings: retrying at the short
            // backoff would make it reconcile the workspace every few seconds,
            // so this backs off like a refusal.
            return failed(
                VfsError::deadline_exceeded(format!(
                    "jj-daemon sent no Settings message, the reply to the attach, within {:?}. \
                     jj-daemon is probably older than this jjfsd: upgrade it and restart it.",
                    options.settings_timeout
                )),
                None,
            );
        }
    };
    match first.msg {
        Some(FromDaemon::Settings(message)) => {
            match Settings::from_proto(message, &options.jj_lib_version) {
                Ok(settings) => {
                    // Applied before the handle shows them: startup mounts as
                    // soon as it does, and the mount must classify with them.
                    let applied = {
                        let handler = handler.clone();
                        let settings = settings.clone();
                        tokio::task::spawn_blocking(move || apply(&*handler, &settings)).await
                    };
                    if let Err(reason) = applied
                        .map_err(|error| format!("the settings task failed: {error}"))
                        .and_then(|result| result)
                    {
                        return failed(VfsError::internal(reason), None);
                    }
                    options.settings.replace(settings);
                }
                Err(error) => return SessionEnd::Mismatch(error),
            }
            if carried.read_only {
                set_read_only(handler, false).await;
                carried.read_only = false;
                tracing::info!(
                    %workspace,
                    "jj-daemon runs the same jj-lib as jjfsd again: the mount takes writes again"
                );
            }
        }
        other => {
            // Like the timeout above: most likely an older jj-daemon.
            return failed(
                VfsError::internal(format!(
                    "protocol error: the first message on the Control stream must be Settings, \
                     the reply to the attach, but jj-daemon sent {}. jj-daemon is probably older \
                     than this jjfsd: upgrade it and restart it.",
                    describe(other.as_ref())
                )),
                None,
            );
        }
    }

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
    let mut running: Option<JoinHandle<Completed>> = None;
    handler.answers_are_awaited(true);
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
                    Ok(Ok(Some(answer))) => {
                        if sender.send(answer).await.is_err() {
                            break broken(VfsError::unavailable("Control stream closed"), Some(attached_at));
                        }
                    }
                    Ok(Ok(None)) => {}
                    // Settings that could not be applied: the handle holds
                    // them but the classifier does not, so end the stream and
                    // let the next attach apply them again.
                    Ok(Err(reason)) => {
                        break failed(VfsError::internal(reason), Some(attached_at));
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
                                keep_paths: request.keep_paths,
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
                    Some(FromDaemon::Settings(message)) => {
                        // jj-daemon sends them again when a setting changes, and
                        // queues them before the request that depends on them.
                        // One that cannot be used is never stored: the old ones
                        // stay until a new attach brings good ones. A good one
                        // is applied in turn with the requests, so the one
                        // behind it runs with it; the handle shows it at once.
                        match Settings::from_proto(message, &options.jj_lib_version) {
                            Ok(settings) => {
                                options.settings.replace(settings.clone());
                                queue.push_back(PendingRequest::Settings(settings));
                            }
                            Err(error) => break SessionEnd::Mismatch(error),
                        }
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
    handler.answers_are_awaited(false);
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

/// Names a message kind for the protocol error of a wrong first message.
fn describe(message: Option<&FromDaemon>) -> &'static str {
    match message {
        Some(FromDaemon::SnapshotRequest(_)) => "a SnapshotRequest",
        Some(FromDaemon::CheckoutRequest(_)) => "a CheckoutRequest",
        Some(FromDaemon::Settings(_)) => "Settings",
        None => "a message of unknown kind",
    }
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
