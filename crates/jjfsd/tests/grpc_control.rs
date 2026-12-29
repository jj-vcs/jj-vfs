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

//! `run_control` against an in-process fake jj-daemon.

mod grpc_common;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use grpc_common::Daemon;
use grpc_common::MemoryDaemon;
use grpc_common::Session;
use jjfsd::cas::CasClient as _;
use jjfsd::cas::FileId;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::control::ChangedEntry;
use jjfsd::control::ChangedEntryKind;
use jjfsd::control::ControlFailure;
use jjfsd::control::ControlHandler;
use jjfsd::control::ControlOptions;
use jjfsd::control::DirtyReceiver;
use jjfsd::control::DirtySignal;
use jjfsd::control::SnapshotOutcome;
use jjfsd::control::run_control;
use jjfsd::control::run_control_with;
use jjfsd_proto::v1alpha::CheckoutRequest;
use jjfsd_proto::v1alpha::ControlErrorCode;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::SnapshotRequest;
use jjfsd_proto::v1alpha::changed_entry;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToClient;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromClient;
use tokio::task::JoinHandle;
use tonic::Code;

fn ws() -> WorkspaceRef {
    WorkspaceRef::new("repo", "default")
}

fn proto_ws() -> Option<jjfsd_proto::v1alpha::WorkspaceRef> {
    Some(jjfsd_proto::v1alpha::WorkspaceRef {
        repository_id: "repo".to_owned(),
        workspace_name: "default".to_owned(),
    })
}

fn snapshot_request(request_id: u64) -> ControlFromDaemon {
    ControlFromDaemon {
        msg: Some(ToClient::SnapshotRequest(SnapshotRequest {
            request_id,
            workspace: proto_ws(),
        })),
        ..Default::default()
    }
}

fn checkout_request(request_id: u64, root: &[u8], keep: Option<u64>) -> ControlFromDaemon {
    ControlFromDaemon {
        msg: Some(ToClient::CheckoutRequest(CheckoutRequest {
            request_id,
            workspace: proto_ws(),
            root_tree_id: root.to_vec(),
            keep_entries_after_gen: keep,
            keep_paths: vec![],
        })),
        ..Default::default()
    }
}

/// A handler that records its calls and checks the threading rules.
#[derive(Default)]
struct Handler {
    log: Mutex<Vec<String>>,
    in_flight: AtomicBool,
    overlapped: AtomicBool,
    dirty: AtomicBool,
    checkout_fails_dirty: AtomicBool,
    /// Whether the handler says it keeps files (`ControlAttach.capabilities`).
    keeps: AtomicBool,
    root: Mutex<Vec<u8>>,
    /// Makes the next snapshot take this much longer.
    slow_next_snapshot: Mutex<Option<Duration>>,
    /// Makes the next checkout take this much longer.
    slow_next_checkout: Mutex<Option<Duration>>,
    /// Each snapshot and checkout makes one `StatFile` call with it.
    calls_with: Mutex<Option<GrpcCasClient>>,
}

impl Handler {
    fn enter(&self, what: String) {
        // Allowed on a blocking thread, panics on a runtime worker thread: the
        // contract is that handlers never run on the runtime's threads.
        tokio::runtime::Handle::current().block_on(async {});
        if self.in_flight.swap(true, Ordering::SeqCst) {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        self.log.lock().unwrap().push(what);
        let client = self.calls_with.lock().unwrap().take();
        if let Some(client) = client {
            let id = FileId::new(b"none".to_vec());
            // The fake notes the trace context, and has no such file.
            let _ = tokio::runtime::Handle::current().block_on(client.stat_file(&ws(), "f", &id));
            *self.calls_with.lock().unwrap() = Some(client);
        }
        std::thread::sleep(Duration::from_millis(30));
    }

    fn leave(&self) {
        self.in_flight.store(false, Ordering::SeqCst);
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl ControlHandler for Handler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        self.enter("snapshot".to_owned());
        let slow = self.slow_next_snapshot.lock().unwrap().take();
        if let Some(slow) = slow {
            std::thread::sleep(slow);
        }
        self.leave();
        Ok(SnapshotOutcome {
            snapshot_gen: 7,
            base_root_tree_id: TreeId::new(self.root.lock().unwrap().clone()),
            entries: vec![
                ChangedEntry {
                    repo_path: "a".to_owned(),
                    kind: ChangedEntryKind::Tree {
                        tree_id: TreeId::new(b"ta".to_vec()),
                    },
                },
                ChangedEntry {
                    repo_path: "a/f".to_owned(),
                    kind: ChangedEntryKind::File {
                        file_id: FileId::new(b"ff".to_vec()),
                        executable: true,
                    },
                },
                ChangedEntry {
                    repo_path: "l".to_owned(),
                    kind: ChangedEntryKind::Symlink {
                        target: "a/f".to_owned(),
                    },
                },
                ChangedEntry {
                    repo_path: "gone".to_owned(),
                    kind: ChangedEntryKind::Deleted,
                },
            ],
        })
    }

    fn keeps_paths(&self) -> bool {
        self.keeps.load(Ordering::SeqCst)
    }

    fn checkout_keeping(
        &self,
        root_tree_id: &TreeId,
        keep_entries_after_gen: Option<u64>,
        keep_paths: &[String],
    ) -> Result<(), ControlFailure> {
        if keep_paths.is_empty() {
            return self.checkout(root_tree_id, keep_entries_after_gen);
        }
        self.log
            .lock()
            .unwrap()
            .push(format!("keep {keep_paths:?} {root_tree_id}"));
        self.checkout(root_tree_id, keep_entries_after_gen)
    }

    fn checkout(
        &self,
        root_tree_id: &TreeId,
        keep_entries_after_gen: Option<u64>,
    ) -> Result<(), ControlFailure> {
        self.enter(format!(
            "checkout {root_tree_id} {keep_entries_after_gen:?}"
        ));
        let slow = self.slow_next_checkout.lock().unwrap().take();
        if let Some(slow) = slow {
            std::thread::sleep(slow);
        }
        self.leave();
        if self.checkout_fails_dirty.load(Ordering::SeqCst) {
            return Err(ControlFailure::Dirty("dirty entries".to_owned()));
        }
        // The root served is the checked-out one from now on.
        *self.root.lock().unwrap() = root_tree_id.as_bytes().to_vec();
        Ok(())
    }

    fn current_root(&self) -> TreeId {
        TreeId::new(self.root.lock().unwrap().clone())
    }

    fn has_dirty_entries(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }
}

struct Rig<D = Daemon> {
    daemon: D,
    handler: Arc<Handler>,
    signal: DirtySignal,
    task: JoinHandle<core_vfs_reimpl::error::VfsResult<()>>,
}

/// Short waits, so that reconnecting tests stay fast.
fn fast() -> ControlOptions {
    ControlOptions {
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        error_backoff_max: Duration::from_secs(1),
        open_timeout: Duration::from_secs(2),
        attach_timeout: Duration::from_secs(2),
        stable_after: Duration::from_millis(100),
        handler_wait: Duration::from_secs(2),
        ..ControlOptions::default()
    }
}

async fn start_with(handler: Handler) -> Rig {
    start_with_options(handler, fast()).await
}

async fn start_with_options(handler: Handler, options: ControlOptions) -> Rig {
    start_on(Daemon::start(), handler, options).await
}

async fn start_on(daemon: Daemon, handler: Handler, options: ControlOptions) -> Rig {
    let channel = GrpcCasClient::connect(&daemon.socket)
        .await
        .unwrap()
        .channel();
    rig_on(daemon, channel, handler, options)
}

/// Like [`start_with_options`], on the in-memory fake: for tests on a paused
/// clock, which count the waits `run_control` asks for instead of measuring
/// how long a busy machine took.
async fn start_paused(handler: Handler, options: ControlOptions) -> Rig<MemoryDaemon> {
    let (daemon, channel) = MemoryDaemon::start().await;
    rig_on(daemon, channel, handler, options)
}

fn rig_on<D>(
    daemon: D,
    channel: tonic::transport::Channel,
    handler: Handler,
    options: ControlOptions,
) -> Rig<D> {
    let handler = Arc::new(handler);
    *handler.root.lock().unwrap() = b"root0".to_vec();
    let (signal, receiver): (DirtySignal, DirtyReceiver) = DirtySignal::new();
    let task = tokio::spawn(run_control_with(
        channel,
        ws(),
        handler.clone(),
        receiver,
        options,
    ));
    Rig {
        daemon,
        handler,
        signal,
        task,
    }
}

async fn start() -> Rig {
    start_with(Handler::default()).await
}

/// Whether `wait` is the one asked for, `expected` milliseconds. Exactly: the
/// clock is paused and every wait here starts on a whole millisecond, so
/// tokio's rounding of timers to milliseconds leaves nothing to absorb.
fn is_wait(wait: Duration, expected: u64) -> bool {
    wait == Duration::from_millis(expected)
}

/// Checks every wait from `start` to the first of `times` and between each
/// of them and the next: the first ones are `expected`, in milliseconds, and
/// every later one is `then`.
fn expect_waits(
    start: tokio::time::Instant,
    times: &[tokio::time::Instant],
    expected: &[u64],
    then: u64,
) {
    let waits: Vec<Duration> = std::iter::once(start)
        .chain(times.iter().copied())
        .zip(times)
        .map(|(from, to)| to.duration_since(from))
        .collect();
    let wanted = expected.iter().copied().chain(std::iter::repeat(then));
    let right = waits.len() >= expected.len()
        && waits
            .iter()
            .zip(wanted)
            .all(|(wait, wanted)| is_wait(*wait, wanted));
    assert!(
        right,
        "waits {waits:?}, expected {expected:?} ms and then {then} ms"
    );
}

fn expect_attach(message: jjfsd_proto::v1alpha::ControlFromJjfsd, root: &[u8]) {
    match message.msg {
        Some(FromClient::Attach(attach)) => {
            assert_eq!(attach.workspace, proto_ws());
            assert_eq!(attach.root_tree_id, root);
        }
        other => panic!("expected attach, got {other:?}"),
    }
}

fn expect_dirty(message: jjfsd_proto::v1alpha::ControlFromJjfsd) {
    assert!(!dirty_stopping(message), "an ordinary workspace_dirty");
}

/// The `stopping` flag of a `WorkspaceDirty`.
fn dirty_stopping(message: jjfsd_proto::v1alpha::ControlFromJjfsd) -> bool {
    match message.msg {
        Some(FromClient::WorkspaceDirty(dirty)) => {
            assert_eq!(dirty.workspace, proto_ws());
            dirty.stopping
        }
        other => panic!("expected workspace_dirty, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_is_the_first_message_with_the_current_root() {
    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    // Nothing dirty: nothing else is sent.
    assert!(session.silent_for(Duration::from_millis(200)).await);
}

/// The attach tells jj-daemon whether this jjfsd keeps files at a checkout, so
/// that jj-daemon never sends `keep_paths` to one that would delete them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_attach_carries_the_capabilities_of_the_handler() {
    let mut rig = start_with(Handler {
        keeps: AtomicBool::new(true),
        ..Handler::default()
    })
    .await;
    let mut session = rig.daemon.next_session().await;
    match session.next().await.msg {
        Some(FromClient::Attach(attach)) => {
            assert_eq!(attach.capabilities, [jjfsd::control::CAP_KEEP_PATHS]);
            assert_eq!(jjfsd::control::CAP_KEEP_PATHS, "checkout.keep_paths");
        }
        other => panic!("expected attach, got {other:?}"),
    }
    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    match session.next().await.msg {
        Some(FromClient::Attach(attach)) => assert!(attach.capabilities.is_empty()),
        other => panic!("expected attach, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_signals_are_forwarded() {
    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    rig.signal.raise();
    expect_dirty(session.next().await);
    rig.signal.raise();
    expect_dirty(session.next().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_entries_are_announced_right_after_attaching() {
    let handler = Handler::default();
    handler.dirty.store(true, Ordering::SeqCst);
    let mut rig = start_with(handler).await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    expect_dirty(session.next().await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_request_reaches_the_handler_and_the_result_returns() {
    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    session.send(snapshot_request(41));
    let result = match session.next().await.msg {
        Some(FromClient::SnapshotResult(result)) => result,
        other => panic!("expected snapshot_result, got {other:?}"),
    };
    assert_eq!(result.request_id, 41);
    assert_eq!(result.snapshot_gen, 7);
    assert_eq!(result.base_root_tree_id, b"root0");
    let kinds: Vec<_> = result
        .entries
        .iter()
        .map(|entry| (entry.repo_path.as_str(), entry.kind.clone().unwrap()))
        .collect();
    assert_eq!(kinds.len(), 4);
    assert_eq!(kinds[0].0, "a");
    assert!(matches!(&kinds[0].1, changed_entry::Kind::Tree(tree) if tree.tree_id == b"ta"));
    assert_eq!(kinds[1].0, "a/f");
    assert!(matches!(
        &kinds[1].1,
        changed_entry::Kind::File(file) if file.file_id == b"ff" && file.executable
    ));
    assert!(matches!(
        &kinds[2].1,
        changed_entry::Kind::Symlink(link) if link.target == "a/f"
    ));
    assert!(matches!(&kinds[3].1, changed_entry::Kind::Deleted(_)));
    assert_eq!(rig.handler.log(), ["snapshot"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_request_is_answered_with_done() {
    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    session.send(checkout_request(5, b"\x01\x02", Some(9)));
    match session.next().await.msg {
        Some(FromClient::CheckoutDone(done)) => assert_eq!(done.request_id, 5),
        other => panic!("expected checkout_done, got {other:?}"),
    }
    session.send(checkout_request(6, b"\x03", None));
    match session.next().await.msg {
        Some(FromClient::CheckoutDone(done)) => assert_eq!(done.request_id, 6),
        other => panic!("expected checkout_done, got {other:?}"),
    }
    assert_eq!(
        rig.handler.log(),
        ["checkout 0102 Some(9)", "checkout 03 None"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_keep_paths_of_a_checkout_request_reach_the_handler() {
    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    let mut request = checkout_request(5, b"\x01", Some(9));
    if let Some(ToClient::CheckoutRequest(checkout)) = &mut request.msg {
        checkout.keep_paths = vec!["target/a.o".to_owned(), "x".to_owned()];
    }
    session.send(request);
    match session.next().await.msg {
        Some(FromClient::CheckoutDone(done)) => assert_eq!(done.request_id, 5),
        other => panic!("expected checkout_done, got {other:?}"),
    }
    session.send(checkout_request(6, b"\x02", Some(9)));
    let _ = session.next().await;
    assert_eq!(
        rig.handler.log(),
        [
            "keep [\"target/a.o\", \"x\"] 01",
            "checkout 01 Some(9)",
            "checkout 02 Some(9)"
        ],
        "a request without keep_paths is an ordinary checkout"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_checkout_is_answered_with_an_error() {
    let mut rig = start().await;
    rig.handler
        .checkout_fails_dirty
        .store(true, Ordering::SeqCst);
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    session.send(checkout_request(8, b"x", None));
    match session.next().await.msg {
        Some(FromClient::Error(error)) => {
            assert_eq!(error.request_id, 8);
            assert_eq!(error.code, ControlErrorCode::Dirty as i32);
            assert!(!error.message.is_empty());
        }
        other => panic!("expected error, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_are_handled_one_at_a_time_in_order() {
    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    // A real daemon waits for each answer; sending all at once is harsher.
    session.send(snapshot_request(1));
    session.send(checkout_request(2, b"\x0a", Some(7)));
    session.send(snapshot_request(3));
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(match session.next().await.msg {
            Some(FromClient::SnapshotResult(result)) => result.request_id,
            Some(FromClient::CheckoutDone(done)) => done.request_id,
            other => panic!("unexpected {other:?}"),
        });
    }
    assert_eq!(ids, [1, 2, 3]);
    assert_eq!(
        rig.handler.log(),
        ["snapshot", "checkout 0a Some(7)", "snapshot"]
    );
    assert!(!rig.handler.overlapped.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dirty_signals_are_forwarded_while_the_handler_runs() {
    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    session.send(snapshot_request(1));
    rig.signal.raise();
    // The handler sleeps 30 ms; both messages arrive, in either order.
    let first = session.next().await;
    let second = session.next().await;
    let kinds =
        [&first, &second].map(|message| matches!(message.msg, Some(FromClient::WorkspaceDirty(_))));
    assert_eq!(kinds.iter().filter(|dirty| **dirty).count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_stream_reconnects_and_attaches_again() {
    let mut rig = start().await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    *rig.handler.root.lock().unwrap() = b"root1".to_vec();
    first.break_stream();

    let mut second = rig.daemon.next_session().await;
    // The new attach carries the root served now.
    expect_attach(second.next().await, b"root1");
    // And the new stream works.
    second.send(snapshot_request(9));
    match second.next().await.msg {
        Some(FromClient::SnapshotResult(result)) => assert_eq!(result.request_id, 9),
        other => panic!("expected snapshot_result, got {other:?}"),
    }
}

/// The instance id of an attach message.
fn attach_instance_id(message: jjfsd_proto::v1alpha::ControlFromJjfsd) -> String {
    match message.msg {
        Some(FromClient::Attach(attach)) => attach.instance_id,
        other => panic!("expected attach, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_instance_id_is_the_same_on_every_reconnect() {
    // jj-daemon tells a broken stream (the same process, which still holds
    // its dirty entries) from a restart by this id.
    let mut rig = start().await;
    let mut first = rig.daemon.next_session().await;
    let id = attach_instance_id(first.next().await);
    assert_eq!(id.len(), 32, "{id:?}");
    assert!(
        id.bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "{id:?}"
    );
    first.break_stream();
    let mut second = rig.daemon.next_session().await;
    assert_eq!(attach_instance_id(second.next().await), id);
    drop(second);
    let mut third = rig.daemon.next_session().await;
    assert_eq!(attach_instance_id(third.next().await), id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_control_client_of_a_process_sends_its_instance_id() {
    let mut one = start().await;
    let mut two = start().await;
    let first = attach_instance_id(one.daemon.next_session().await.next().await);
    let second = attach_instance_id(two.daemon.next_session().await.next().await);
    assert!(!first.is_empty());
    assert_eq!(first, second, "one id per process");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_close_also_reconnects() {
    let mut rig = start().await;
    let first = rig.daemon.next_session().await;
    drop(first);
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnecting_resends_dirty_when_entries_exist() {
    let mut rig = start().await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    assert!(first.silent_for(Duration::from_millis(100)).await);
    rig.handler.dirty.store(true, Ordering::SeqCst);
    first.break_stream();
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root0");
    expect_dirty(second.next().await);
}

/// Once the stop begins, every `WorkspaceDirty` says so, also the one sent
/// on a new stream after attaching.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announcements_after_the_stop_begins_are_marked_stopping() {
    let mut rig = start().await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    rig.signal.raise();
    expect_dirty(first.next().await);
    rig.signal.mark_stopping();
    rig.signal.raise();
    assert!(dirty_stopping(first.next().await));

    rig.handler.dirty.store(true, Ordering::SeqCst);
    first.break_stream();
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root0");
    assert!(dirty_stopping(second.next().await));
}

#[tokio::test(start_paused = true)]
async fn the_backoff_starts_over_after_every_stable_stream() {
    // Each stream lasts 400 ms, past `stable_after`, so each reconnect waits
    // the first 50 ms again; a growing backoff would wait 100, 200 and 400 ms.
    let options = ControlOptions {
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_secs(1),
        ..fast()
    };
    let mut rig = start_paused(Handler::default(), options).await;
    let mut session = rig.daemon.next_session().await;
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        session.break_stream();
        let broke = tokio::time::Instant::now();
        session = rig.daemon.next_session().await;
        let gap = broke.elapsed();
        assert!(is_wait(gap, 50), "{gap:?}");
    }
    expect_attach(session.next().await, b"root0");
    assert!(!rig.task.is_finished());
    // The fake's connections close with it; stop the client too.
    rig.task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_attaches_and_breaks_before_stable_after_keeps_the_backoff_growing() {
    // Each stream attaches and breaks 60 ms later, under `stable_after`
    // (100 ms), so the backoff grows: 50, 100, 200 and 400 ms.
    let options = ControlOptions {
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_secs(1),
        ..fast()
    };
    let mut rig = start_paused(Handler::default(), options).await;
    let mut session = rig.daemon.next_session().await;
    for expected in [50, 100, 200, 400] {
        expect_attach(session.next().await, b"root0");
        tokio::time::sleep(Duration::from_millis(60)).await;
        session.break_stream();
        let broke = tokio::time::Instant::now();
        session = rig.daemon.next_session().await;
        let gap = broke.elapsed();
        assert!(is_wait(gap, expected), "{gap:?}, expected {expected} ms");
    }
    assert!(!rig.task.is_finished());
    // The fake's connections close with it; stop the client too.
    rig.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_different_major_version_on_reconnect_is_final() {
    let mut rig = start().await;
    let first = rig.daemon.next_session().await;
    *rig.daemon.fake.hello_major.lock().unwrap() = jjfsd_proto::PROTOCOL_VERSION.major + 1;
    first.break_stream();
    let result = tokio::time::timeout(Duration::from_secs(5), rig.task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        result.unwrap_err().kind(),
        core_vfs_reimpl::error::VfsErrorKind::FailedPrecondition
    );
}

/// The handler runs in the trace that the request names, a rejected request is
/// in its trace too, and a failure's span says what kind it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_are_handled_in_the_trace_they_name() {
    use opentelemetry::trace::TracerProvider as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    const TRACES: [&str; 3] = [
        "11111111111111111111111111111111",
        "22222222222222222222222222222222",
        "33333333333333333333333333333333",
    ];
    let in_trace = |mut request: ControlFromDaemon, trace: &str| {
        request.trace_context.insert(
            "traceparent".to_owned(),
            format!("00-{trace}-00f067aa0ba902b7-01"),
        );
        request
    };

    let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    // The handlers run on threads of the runtime, so for the whole process: the
    // other tests' requests name no trace, and only add spans of their own.
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test"))),
    )
    .unwrap();

    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    *rig.handler.calls_with.lock().unwrap() =
        Some(GrpcCasClient::connect(&rig.daemon.socket).await.unwrap());

    session.send(in_trace(snapshot_request(1), TRACES[0]));
    let answer = session.next().await.msg;
    assert!(
        matches!(answer, Some(FromClient::SnapshotResult(_))),
        "{answer:?}"
    );
    rig.handler
        .checkout_fails_dirty
        .store(true, Ordering::SeqCst);
    session.send(in_trace(checkout_request(2, b"r", None), TRACES[1]));
    let answer = session.next().await.msg;
    assert!(matches!(answer, Some(FromClient::Error(_))), "{answer:?}");
    let mut elsewhere = snapshot_request(3);
    if let Some(ToClient::SnapshotRequest(request)) = &mut elsewhere.msg {
        request.workspace.as_mut().unwrap().workspace_name = "other".to_owned();
    }
    session.send(in_trace(elsewhere, TRACES[2]));
    let answer = session.next().await.msg;
    assert!(matches!(answer, Some(FromClient::Error(_))), "{answer:?}");

    // The calls carry the trace and the request's span, not jj-daemon's.
    provider.force_flush().unwrap();
    let spans = exporter.get_finished_spans().unwrap();
    let span_of = |trace: &str| {
        let mut found = spans
            .iter()
            .filter(|span| span.span_context.trace_id().to_string() == trace);
        let span = found.next().expect("no span in the trace");
        assert!(found.next().is_none(), "more than one span in {trace}");
        span
    };
    let attribute = |trace: &str, key: &str| {
        span_of(trace)
            .attributes
            .iter()
            .find(|attribute| attribute.key.as_str() == key)
            .map(|attribute| attribute.value.to_string())
    };
    let calls: Vec<_> = TRACES[..2]
        .iter()
        .map(|trace| {
            let span_id = span_of(trace).span_context.span_id();
            format!("stat_file 00-{trace}-{span_id}-01")
        })
        .collect();
    assert_eq!(*rig.daemon.fake.traceparents.lock().unwrap(), calls);
    let requests = TRACES.map(|trace| {
        (
            attribute(trace, "control.request").unwrap(),
            attribute(trace, "error.type"),
        )
    });
    assert_eq!(
        requests,
        [
            ("snapshot".to_owned(), None),
            ("checkout".to_owned(), Some("dirty".to_owned())),
            ("snapshot".to_owned(), Some("rejected".to_owned())),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_for_another_workspace_is_answered_with_an_error() {
    let mut rig = start().await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    session.send(ControlFromDaemon {
        msg: Some(ToClient::SnapshotRequest(SnapshotRequest {
            request_id: 12,
            workspace: Some(jjfsd_proto::v1alpha::WorkspaceRef {
                repository_id: "repo".to_owned(),
                workspace_name: "other".to_owned(),
            }),
        })),
        ..Default::default()
    });
    // A good request after it still works, and the answers keep their order.
    session.send(snapshot_request(13));
    match session.next().await.msg {
        Some(FromClient::Error(error)) => {
            assert_eq!(error.request_id, 12);
            assert_eq!(error.code, ControlErrorCode::Internal as i32);
        }
        other => panic!("expected error, got {other:?}"),
    }
    match session.next().await.msg {
        Some(FromClient::SnapshotResult(result)) => assert_eq!(result.request_id, 13),
        other => panic!("expected snapshot_result, got {other:?}"),
    }
    // The handler ran only for the good one.
    assert_eq!(rig.handler.log(), ["snapshot"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_workspace_stops_it() {
    let daemon = Daemon::start();
    *daemon.fake.control_status.lock().unwrap() = Some(Code::FailedPrecondition);
    let channel = GrpcCasClient::connect(&daemon.socket)
        .await
        .unwrap()
        .channel();
    let handler = Arc::new(Handler::default());
    let (_signal, receiver) = DirtySignal::new();
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        run_control(channel, ws(), handler, receiver),
    )
    .await
    .unwrap();
    let error = result.unwrap_err();
    assert_eq!(
        error.kind(),
        core_vfs_reimpl::error::VfsErrorKind::FailedPrecondition
    );
    // No second attempt.
    let mut daemon = daemon;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), daemon.sessions.recv())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_in_flight_on_a_broken_stream_are_void() {
    let mut rig = start().await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    first.send(snapshot_request(1));
    first.break_stream();
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root0");
    // The answer to request 1 never appears on the new stream.
    assert!(
        drain_until_silent(&mut second)
            .await
            .iter()
            .all(|message| !matches!(message.msg, Some(FromClient::SnapshotResult(_))))
    );
}

async fn drain_until_silent(session: &mut Session) -> Vec<jjfsd_proto::v1alpha::ControlFromJjfsd> {
    let mut out = Vec::new();
    while let Ok(Some(message)) =
        tokio::time::timeout(Duration::from_millis(300), session.from_client.recv()).await
    {
        out.push(message);
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_outlived_its_stream_is_void_and_the_next_one_waits() {
    let options = ControlOptions {
        handler_wait: Duration::from_millis(100),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    *rig.handler.slow_next_snapshot.lock().unwrap() = Some(Duration::from_millis(700));
    first.send(snapshot_request(1));
    tokio::time::sleep(Duration::from_millis(100)).await;
    first.break_stream();

    // The new stream attaches once the old request is done.
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root0");
    second.send(snapshot_request(2));
    // The only answer is for request 2, and the handler never ran twice at a
    // time.
    match second.next().await.msg {
        Some(FromClient::SnapshotResult(result)) => assert_eq!(result.request_id, 2),
        other => panic!("expected snapshot_result, got {other:?}"),
    }
    assert!(second.silent_for(Duration::from_millis(200)).await);
    assert_eq!(rig.handler.log(), ["snapshot", "snapshot"]);
    assert!(!rig.handler.overlapped.load(Ordering::SeqCst));
}

/// A checkout that waits for what only its answer needs, for as long as
/// somebody waits for that.
struct WaitingHandler {
    root: Mutex<Vec<u8>>,
    awaited: AtomicBool,
    waits: AtomicBool,
}

impl ControlHandler for WaitingHandler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        Ok(SnapshotOutcome {
            snapshot_gen: 1,
            base_root_tree_id: self.current_root(),
            entries: vec![],
        })
    }

    fn checkout(&self, root: &TreeId, _keep: Option<u64>) -> Result<(), ControlFailure> {
        *self.root.lock().unwrap() = root.as_bytes().to_vec();
        let start = Instant::now();
        // The limit is for a loop that says nothing: the test fails then.
        while self.waits.load(Ordering::SeqCst)
            && self.awaited.load(Ordering::SeqCst)
            && start.elapsed() < Duration::from_secs(20)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    fn current_root(&self) -> TreeId {
        TreeId::new(self.root.lock().unwrap().clone())
    }

    fn has_dirty_entries(&self) -> bool {
        false
    }

    fn answers_are_awaited(&self, awaited: bool) {
        self.awaited.store(awaited, Ordering::SeqCst);
    }
}

/// Otherwise it would hold back the attach for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_hears_that_its_stream_is_gone() {
    let mut daemon = Daemon::start();
    let client = GrpcCasClient::connect(&daemon.socket).await.unwrap();
    let handler = Arc::new(WaitingHandler {
        root: Mutex::new(b"root0".to_vec()),
        awaited: AtomicBool::new(false),
        waits: AtomicBool::new(true),
    });
    let (_signal, receiver) = DirtySignal::new();
    let run = run_control_with(client.channel(), ws(), handler.clone(), receiver, fast());
    let task = tokio::spawn(run);
    let mut session = daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    session.send(checkout_request(1, b"root1", None));
    // While the stream is there, it waits.
    assert!(session.silent_for(Duration::from_millis(500)).await);
    session.break_stream();
    let mut session = daemon.next_session().await;
    expect_attach(session.next().await, b"root1");
    // The answers to the new stream are awaited again.
    session.send(checkout_request(2, b"root2", None));
    assert!(session.silent_for(Duration::from_millis(500)).await);
    handler.waits.store(false, Ordering::SeqCst);
    assert!(matches!(
        session.next().await.msg,
        Some(FromClient::CheckoutDone(done)) if done.request_id == 2
    ));
    session.send(snapshot_request(3));
    assert!(matches!(
        session.next().await.msg,
        Some(FromClient::SnapshotResult(result)) if result.request_id == 3
    ));
    task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_that_outlives_the_wait_is_applied_before_the_next_attach() {
    // The attach root tells jj-daemon whether a checkout was applied, so a new
    // stream must not attach while the old checkout is still running.
    let options = ControlOptions {
        handler_wait: Duration::from_millis(100),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    *rig.handler.slow_next_checkout.lock().unwrap() = Some(Duration::from_millis(800));
    first.send(checkout_request(1, b"root9", None));
    tokio::time::sleep(Duration::from_millis(150)).await;
    first.break_stream();

    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root9");
    // Its answer was void: nothing for request 1 on the new stream.
    assert!(second.silent_for(Duration::from_millis(200)).await);
}

/// Breaks every stream the daemon opens for `window`, and returns how many
/// there were. Fails if `run_control` ends meanwhile.
async fn break_every_stream_for(rig: &mut Rig, window: Duration) -> usize {
    let mut sessions = 0;
    let window_ends = tokio::time::sleep(window);
    tokio::pin!(window_ends);
    loop {
        tokio::select! {
            session = rig.daemon.sessions.recv() => {
                session.unwrap().break_stream();
                sessions += 1;
            }
            result = &mut rig.task => panic!("run_control ended: {:?}", result.unwrap()),
            () = &mut window_ends => return sessions,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn it_keeps_reconnecting_through_a_long_outage_with_a_capped_backoff() {
    // jj-daemon refuses every stream with UNAVAILABLE for 10.5 s: longer than
    // any fixed budget these tests would give (`fast()` once gave up after
    // 10 s), so a budget coming back fails here.
    let mut rig = start_paused(Handler::default(), fast()).await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    tokio::time::sleep(Duration::from_millis(200)).await;
    *rig.daemon.fake.control_fail.lock().unwrap() = Some(Code::Unavailable);
    let before = rig.daemon.fake.control_calls.load(Ordering::SeqCst);
    first.break_stream();
    let broke = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(10_500)).await;
    assert!(
        !rig.task.is_finished(),
        "run_control gave up during the outage: {:?}",
        (&mut rig.task).await
    );
    // A backoff from 50 ms doubling to 200 ms: attempts at 50, 150, 350 ms and
    // then every 200 ms, 53 in 10.5 s; neither a busy loop nor a stop, and
    // an uncapped backoff would make 7.
    let attempts = rig.daemon.fake.control_calls.load(Ordering::SeqCst) - before;
    assert!((50..=56).contains(&attempts), "{attempts} attempts");
    let times = rig.daemon.fake.control_times.lock().unwrap()[before..].to_vec();
    expect_waits(broke, &times, &[50, 100], 200);

    // jj-daemon is back: the stream attaches again and serves.
    *rig.daemon.fake.control_fail.lock().unwrap() = None;
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root0");
    second.send(snapshot_request(4));
    match second.next().await.msg {
        Some(FromClient::SnapshotResult(result)) => assert_eq!(result.request_id, 4),
        other => panic!("expected snapshot_result, got {other:?}"),
    }
    // The fake's connections close with it; stop the client too.
    rig.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_stopped_for_long_is_picked_up_when_it_returns() {
    let handler = Handler::default();
    handler.dirty.store(true, Ordering::SeqCst);
    let mut rig = start_with(handler).await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    expect_dirty(first.next().await);
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The daemon dies and its socket is gone for 10.5 s, longer than any
    // fixed budget these tests would give.
    rig.daemon.stop();
    tokio::time::sleep(Duration::from_millis(10_500)).await;
    assert!(
        !rig.task.is_finished(),
        "run_control gave up while jj-daemon was stopped: {:?}",
        (&mut rig.task).await
    );
    rig.daemon.restart();

    // The new attach announces the writes still unsnapshotted.
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root0");
    expect_dirty(second.next().await);
}

#[tokio::test(start_paused = true)]
async fn a_hung_hello_or_open_is_retried_until_the_daemon_answers() {
    // Different deadlines, so that each wait shows which one ended it.
    let options = ControlOptions {
        open_timeout: Duration::from_millis(300),
        attach_timeout: Duration::from_millis(700),
        ..fast()
    };
    for hang_hello in [true, false] {
        let (mut daemon, channel) = MemoryDaemon::start().await;
        if hang_hello {
            *daemon.fake.hello_hang.lock().unwrap() = true;
        } else {
            *daemon.fake.control_hang.lock().unwrap() = true;
        }
        let handler = Arc::new(Handler::default());
        *handler.root.lock().unwrap() = b"root0".to_vec();
        let (_signal, receiver) = DirtySignal::new();
        let mut task = tokio::spawn(run_control_with(
            channel,
            ws(),
            handler,
            receiver,
            options.clone(),
        ));
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            !task.is_finished(),
            "hang_hello {hang_hello}: run_control gave up: {:?}",
            (&mut task).await
        );
        // The hung call gave up at its own deadline and was retried after
        // the first backoff: Hello after 300 + 50 ms, the open after
        // 700 + 50 ms.
        if hang_hello {
            let times = daemon.fake.hello_times.lock().unwrap().clone();
            expect_waits(times[0], &times[1..], &[350, 400], 500);
        } else {
            let times = daemon.fake.control_times.lock().unwrap().clone();
            expect_waits(times[0], &times[1..], &[750, 800], 900);
            // Calls at 0, 750 and 1550 ms.
            let calls = daemon.fake.control_calls.load(Ordering::SeqCst);
            assert!((3..=4).contains(&calls), "{calls} Control calls");
        }
        *daemon.fake.hello_hang.lock().unwrap() = false;
        *daemon.fake.control_hang.lock().unwrap() = false;
        let mut session = daemon.next_session().await;
        expect_attach(session.next().await, b"root0");
        task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_that_drops_every_stream_at_once_is_retried_with_a_growing_backoff() {
    // Streams that last under `stable_after` do not start the backoff over:
    // 50, 100, 200, 400, 400... ms, about 9 streams in 3 s, not 50.
    let options = ControlOptions {
        stable_after: Duration::from_secs(5),
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_millis(400),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    let sessions = break_every_stream_for(&mut rig, Duration::from_secs(3)).await;
    assert!((4..=14).contains(&sessions), "{sessions} streams");
    // Once the daemon keeps a stream, it is attached.
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_hello_does_not_make_a_flapping_stream_stable() {
    // Hello takes 400 ms, longer than `stable_after`, and the stream then
    // breaks at once. Its age counts from the attach, so it is not stable and
    // the backoff keeps growing: streams at about 0.4, 0.85, 1.35, 1.95 and
    // 2.75 s, where a backoff started over would make 8 in 3.5 s.
    let options = ControlOptions {
        stable_after: Duration::from_millis(300),
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_secs(1),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    *rig.daemon.fake.hello_delay.lock().unwrap() = Duration::from_millis(400);
    let sessions = break_every_stream_for(&mut rig, Duration::from_millis(3500)).await;
    assert!((3..=6).contains(&sessions), "{sessions} streams");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_handler_holds_back_the_attach_but_does_not_end_the_stream() {
    // The checkout takes 3 s, many `handler_wait`s. Until it is done, no
    // stream attaches (its root would be stale), and the stream keeps
    // retrying; then one attaches with the checked-out root.
    let options = ControlOptions {
        handler_wait: Duration::from_millis(100),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    *rig.handler.slow_next_checkout.lock().unwrap() = Some(Duration::from_secs(3));
    first.send(checkout_request(1, b"root9", None));
    tokio::time::sleep(Duration::from_millis(200)).await;
    first.break_stream();
    assert!(
        tokio::time::timeout(Duration::from_millis(1500), rig.daemon.sessions.recv())
            .await
            .is_err(),
        "attached while the checkout was still running"
    );
    assert!(
        !rig.task.is_finished(),
        "run_control gave up on a slow handler: {:?}",
        (&mut rig.task).await
    );
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root9");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_after_a_long_outage_ends_it() {
    // UNAVAILABLE for 1.5 s is retried; FAILED_PRECONDITION after it is final.
    let mut rig = start().await;
    let first = rig.daemon.next_session().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    *rig.daemon.fake.control_fail.lock().unwrap() = Some(Code::Unavailable);
    first.break_stream();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    *rig.daemon.fake.control_status.lock().unwrap() = Some(Code::FailedPrecondition);
    *rig.daemon.fake.control_fail.lock().unwrap() = None;
    let result = tokio::time::timeout(Duration::from_secs(5), &mut rig.task)
        .await
        .expect("FAILED_PRECONDITION must end run_control")
        .unwrap();
    assert_eq!(
        result.unwrap_err().kind(),
        core_vfs_reimpl::error::VfsErrorKind::FailedPrecondition
    );
    // No further attempt.
    assert!(
        tokio::time::timeout(Duration::from_millis(300), rig.daemon.sessions.recv())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_attach_is_waited_for_longer_than_hello() {
    // jj-daemon reconciles the workspace before it answers the Control call,
    // which may take longer than `open_timeout`: one attempt, not a retry loop.
    let options = ControlOptions {
        open_timeout: Duration::from_millis(300),
        ..fast()
    };
    let daemon = Daemon::start();
    *daemon.fake.control_delay.lock().unwrap() = Duration::from_millis(800);
    let mut rig = start_on(daemon, Handler::default(), options).await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    assert_eq!(rig.daemon.fake.control_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_persistent_daemon_error_is_retried_more_slowly() {
    // INTERNAL, unlike UNAVAILABLE, says jj-daemon is up but failing (each
    // attempt reloads the repository there): the backoff grows past
    // `backoff_max` to a slower cap. 50, 100, 200, 400, 800 ms...: about 6
    // attempts in 2 s, where the 200 ms cap would make 12.
    let mut rig = start().await;
    let first = rig.daemon.next_session().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    *rig.daemon.fake.control_fail.lock().unwrap() = Some(Code::Internal);
    let before = rig.daemon.fake.control_calls.load(Ordering::SeqCst);
    first.break_stream();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!rig.task.is_finished());
    let attempts = rig.daemon.fake.control_calls.load(Ordering::SeqCst) - before;
    assert!((3..=8).contains(&attempts), "{attempts} attempts");
}

#[tokio::test(start_paused = true)]
async fn a_refusal_with_unsnapshotted_writes_keeps_retrying_slowly() {
    // FAILED_PRECONDITION is final only for a clean workspace: with writes
    // not yet snapshotted, ending would unmount and lose them, so jjfsd keeps
    // the mount and retries at the slow pace until the refusal clears.
    let handler = Handler::default();
    handler.dirty.store(true, Ordering::SeqCst);
    let mut rig = start_paused(handler, fast()).await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    expect_dirty(first.next().await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    *rig.daemon.fake.control_fail.lock().unwrap() = Some(Code::FailedPrecondition);
    let before = rig.daemon.fake.control_calls.load(Ordering::SeqCst);
    first.break_stream();
    let broke = tokio::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        !rig.task.is_finished(),
        "run_control ended with writes unsnapshotted: {:?}",
        (&mut rig.task).await
    );
    // Attempts at 50 and 1050 ms, `error_backoff_max` apart; retrying at
    // `backoff_max` would make 8.
    let attempts = rig.daemon.fake.control_calls.load(Ordering::SeqCst) - before;
    assert!((2..=3).contains(&attempts), "{attempts} attempts");
    let times = rig.daemon.fake.control_times.lock().unwrap()[before..].to_vec();
    expect_waits(broke, &times, &[50, 1000], 1000);

    // The refusal clears (say, jj-daemon's disk is back): it attaches again
    // and announces the writes.
    *rig.daemon.fake.control_fail.lock().unwrap() = None;
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root0");
    expect_dirty(second.next().await);
    // The fake's connections close with it; stop the client too.
    rig.task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_ends_it_once_the_workspace_is_clean() {
    let handler = Handler::default();
    handler.dirty.store(true, Ordering::SeqCst);
    let mut rig = start_with(handler).await;
    let first = rig.daemon.next_session().await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    *rig.daemon.fake.control_fail.lock().unwrap() = Some(Code::FailedPrecondition);
    first.break_stream();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!rig.task.is_finished());
    rig.handler.dirty.store(false, Ordering::SeqCst);
    let result = tokio::time::timeout(Duration::from_secs(3), &mut rig.task)
        .await
        .expect("a clean workspace must end on FAILED_PRECONDITION")
        .unwrap();
    assert_eq!(
        result.unwrap_err().kind(),
        core_vfs_reimpl::error::VfsErrorKind::FailedPrecondition
    );
}

/// The binary's shutdown waits on these: a stream is attached, and every
/// request it received has an answer the transport took, so aborting the
/// task cannot drop one (a `CheckoutDone` jj-daemon publishes only on
/// receipt).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_signal_tells_attachment_and_unanswered_requests() {
    let handler = Handler::default();
    *handler.slow_next_checkout.lock().unwrap() = Some(Duration::from_millis(500));
    let mut rig = start_with(handler).await;
    assert!(!rig.signal.is_attached());
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    // The attach leaves before jjfsd sees jj-daemon's answer to the call.
    eventually(|| rig.signal.is_attached(), "attached").await;
    assert_eq!(rig.signal.unanswered_requests(), 0);

    session.send(checkout_request(5, b"root1", Some(3)));
    eventually(|| !rig.handler.log().is_empty(), "checkout started").await;
    // The handler is done with the state it changes only when its answer
    // leaves.
    assert_eq!(rig.signal.unanswered_requests(), 1);
    match session.next().await.msg {
        Some(FromClient::CheckoutDone(done)) => assert_eq!(done.request_id, 5),
        other => panic!("expected checkout_done, got {other:?}"),
    }
    assert_eq!(rig.signal.unanswered_requests(), 0);

    session.break_stream();
    eventually(|| !rig.signal.is_attached(), "detached").await;
}

/// A checkout's answer counts as sent only once the transport takes it. One
/// lost with its stream stays unsent on later streams, since jj-daemon drops
/// that operation: a shutdown must not take its retired writes as recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_checkout_answer_lost_with_its_stream_stays_unsent() {
    let handler = Handler::default();
    *handler.slow_next_checkout.lock().unwrap() = Some(Duration::from_millis(500));
    let options = ControlOptions {
        handler_wait: Duration::from_millis(100),
        ..fast()
    };
    let mut rig = start_with_options(handler, options).await;
    assert!(rig.signal.checkout_answer_sent(), "none owed yet");
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");

    first.send(checkout_request(5, b"root1", Some(3)));
    eventually(|| !rig.handler.log().is_empty(), "checkout started").await;
    assert!(!rig.signal.checkout_answer_sent());
    first.break_stream();
    eventually(|| !rig.signal.is_attached(), "detached").await;
    // The checkout finishes; its answer is void.
    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root1");
    assert!(
        !rig.signal.checkout_answer_sent(),
        "an answer lost with its stream counts as sent"
    );
    // An error answering another request is not that answer.
    second.send(ControlFromDaemon {
        msg: Some(ToClient::SnapshotRequest(SnapshotRequest {
            request_id: 7,
            workspace: Some(jjfsd_proto::v1alpha::WorkspaceRef {
                repository_id: "repo".to_owned(),
                workspace_name: "other".to_owned(),
            }),
        })),
        ..Default::default()
    });
    match second.next().await.msg {
        Some(FromClient::Error(error)) => assert_eq!(error.request_id, 7),
        other => panic!("expected error, got {other:?}"),
    }
    assert!(
        !rig.signal.checkout_answer_sent(),
        "an error for another request counts as the checkout's answer"
    );

    second.send(checkout_request(6, b"root2", Some(4)));
    match second.next().await.msg {
        Some(FromClient::CheckoutDone(done)) => assert_eq!(done.request_id, 6),
        other => panic!("expected checkout_done, got {other:?}"),
    }
    assert!(rig.signal.checkout_answer_sent());
}

/// Waits up to 5 s for `condition`.
async fn eventually(condition: impl Fn() -> bool, what: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(tokio::time::Instant::now() < deadline, "not {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}
