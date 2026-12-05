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

use grpc_common::Daemon;
use grpc_common::Session;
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
    }
}

fn checkout_request(request_id: u64, root: &[u8], keep: Option<u64>) -> ControlFromDaemon {
    ControlFromDaemon {
        msg: Some(ToClient::CheckoutRequest(CheckoutRequest {
            request_id,
            workspace: proto_ws(),
            root_tree_id: root.to_vec(),
            keep_entries_after_gen: keep,
        })),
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
    root: Mutex<Vec<u8>>,
    /// Makes the next snapshot take this much longer.
    slow_next_snapshot: Mutex<Option<Duration>>,
    /// Makes the next checkout take this much longer.
    slow_next_checkout: Mutex<Option<Duration>>,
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

struct Rig {
    daemon: Daemon,
    handler: Arc<Handler>,
    signal: DirtySignal,
    task: JoinHandle<core_vfs::error::VfsResult<()>>,
}

/// Short waits, so that reconnecting tests stay fast.
fn fast() -> ControlOptions {
    ControlOptions {
        reconnect_budget: Duration::from_secs(10),
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        open_timeout: Duration::from_secs(2),
        stable_after: Duration::from_millis(100),
        handler_wait: Duration::from_secs(2),
    }
}

async fn start_with(handler: Handler) -> Rig {
    start_with_options(handler, fast()).await
}

async fn start_with_options(handler: Handler, options: ControlOptions) -> Rig {
    let daemon = Daemon::start();
    let channel = GrpcCasClient::connect(&daemon.socket)
        .await
        .unwrap()
        .channel();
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
    match message.msg {
        Some(FromClient::WorkspaceDirty(dirty)) => assert_eq!(dirty.workspace, proto_ws()),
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_gives_up_when_the_budget_runs_out() {
    let options = ControlOptions {
        reconnect_budget: Duration::from_millis(800),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    let first = rig.daemon.next_session().await;
    // Long enough to count as stable: the budget runs from the break.
    tokio::time::sleep(Duration::from_millis(200)).await;
    *rig.daemon.fake.control_fail.lock().unwrap() = Some(Code::Unavailable);
    first.break_stream();
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(10), rig.task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err());
    assert!(started.elapsed() >= Duration::from_millis(700));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn it_keeps_retrying_while_the_daemon_is_down_and_attaches_when_it_returns() {
    let handler = Handler::default();
    handler.dirty.store(true, Ordering::SeqCst);
    let mut rig = start_with(handler).await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    expect_dirty(first.next().await);

    // The daemon dies, stays down for a second, and comes back.
    rig.daemon.stop();
    *rig.handler.root.lock().unwrap() = b"root1".to_vec();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!rig.task.is_finished());
    rig.daemon.restart();

    let mut second = rig.daemon.next_session().await;
    expect_attach(second.next().await, b"root1");
    expect_dirty(second.next().await);
    // And it serves again.
    second.send(snapshot_request(3));
    match second.next().await.msg {
        Some(FromClient::SnapshotResult(result)) => assert_eq!(result.request_id, 3),
        other => panic!("expected snapshot_result, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_budget_starts_over_after_every_successful_attach() {
    // Three breaks, 400 ms apart, each followed by a quick attach: over a
    // 600 ms budget in total, but never 600 ms without an attach.
    let options = ControlOptions {
        reconnect_budget: Duration::from_millis(600),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    for _ in 0..3 {
        let session = rig.daemon.next_session().await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        session.break_stream();
    }
    let mut last = rig.daemon.next_session().await;
    expect_attach(last.next().await, b"root0");
    assert!(!rig.task.is_finished());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn opening_the_stream_has_a_deadline() {
    let options = ControlOptions {
        reconnect_budget: Duration::from_millis(900),
        open_timeout: Duration::from_millis(300),
        ..fast()
    };
    let daemon = Daemon::start();
    *daemon.fake.control_hang.lock().unwrap() = true;
    let channel = GrpcCasClient::connect(&daemon.socket)
        .await
        .unwrap()
        .channel();
    let (_signal, receiver) = DirtySignal::new();
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        run_control_with(
            channel,
            ws(),
            Arc::new(Handler::default()),
            receiver,
            options,
        ),
    )
    .await
    .expect("a hung open must not hang run_control");
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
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
        core_vfs::error::VfsErrorKind::FailedPrecondition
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
        core_vfs::error::VfsErrorKind::FailedPrecondition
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
async fn a_daemon_that_accepts_and_drops_at_once_is_not_retried_for_ever() {
    // Streams that last under `stable_after` do not restart the budget.
    let options = ControlOptions {
        reconnect_budget: Duration::from_millis(1500),
        stable_after: Duration::from_secs(5),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    let started = std::time::Instant::now();
    let mut sessions = 0;
    let give_up_waiting = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(give_up_waiting);
    let result = loop {
        tokio::select! {
            session = rig.daemon.sessions.recv() => {
                session.unwrap().break_stream();
                sessions += 1;
            }
            result = &mut rig.task => break result.unwrap(),
            () = &mut give_up_waiting => panic!("retried for ever"),
        }
    };
    assert!(result.is_err());
    assert!(sessions >= 2, "{sessions}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_and_open_are_cut_short_to_the_budget() {
    // Both deadlines are 10 s, the budget 800 ms: giving up takes the budget,
    // not a deadline.
    let options = ControlOptions {
        reconnect_budget: Duration::from_millis(800),
        open_timeout: Duration::from_secs(10),
        ..fast()
    };
    for hang_hello in [true, false] {
        let daemon = Daemon::start();
        let channel = GrpcCasClient::connect(&daemon.socket)
            .await
            .unwrap()
            .channel();
        if hang_hello {
            *daemon.fake.hello_hang.lock().unwrap() = true;
        } else {
            *daemon.fake.control_hang.lock().unwrap() = true;
        }
        let (_signal, receiver) = DirtySignal::new();
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_control_with(
                channel,
                ws(),
                Arc::new(Handler::default()),
                receiver,
                options.clone(),
            ),
        )
        .await
        .expect("must give up within the budget, not the 10 s deadline");
        assert!(result.is_err());
        assert!(started.elapsed() >= Duration::from_millis(700));
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_handler_does_not_hold_up_giving_up() {
    let options = ControlOptions {
        reconnect_budget: Duration::from_millis(800),
        handler_wait: Duration::from_millis(100),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    *rig.handler.slow_next_snapshot.lock().unwrap() = Some(Duration::from_secs(3));
    session.send(snapshot_request(1));
    tokio::time::sleep(Duration::from_millis(200)).await;
    *rig.daemon.fake.control_fail.lock().unwrap() = Some(Code::Unavailable);
    session.break_stream();
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(2), rig.task)
        .await
        .expect("the 3 s handler must not delay giving up")
        .unwrap();
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_millis(1500));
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_handler_makes_it_give_up_instead_of_attaching() {
    let options = ControlOptions {
        reconnect_budget: Duration::from_millis(800),
        handler_wait: Duration::from_millis(100),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    let mut first = rig.daemon.next_session().await;
    expect_attach(first.next().await, b"root0");
    *rig.handler.slow_next_checkout.lock().unwrap() = Some(Duration::from_secs(5));
    first.send(checkout_request(1, b"root9", None));
    tokio::time::sleep(Duration::from_millis(200)).await;
    first.break_stream();
    let result = tokio::time::timeout(Duration::from_secs(3), rig.task)
        .await
        .expect("must give up within the budget")
        .unwrap();
    assert!(result.is_err());
    // It never attached with the stale root.
    assert!(
        tokio::time::timeout(Duration::from_millis(200), rig.daemon.sessions.recv())
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_handler_wait_is_cut_short_to_the_budget() {
    // `handler_wait` is 10 s and the handler needs 3 s; giving up still takes
    // about the 800 ms budget.
    let options = ControlOptions {
        reconnect_budget: Duration::from_millis(800),
        handler_wait: Duration::from_secs(10),
        ..fast()
    };
    let mut rig = start_with_options(Handler::default(), options).await;
    let mut session = rig.daemon.next_session().await;
    expect_attach(session.next().await, b"root0");
    *rig.handler.slow_next_snapshot.lock().unwrap() = Some(Duration::from_secs(3));
    session.send(snapshot_request(1));
    tokio::time::sleep(Duration::from_millis(200)).await;
    *rig.daemon.fake.control_fail.lock().unwrap() = Some(Code::Unavailable);
    session.break_stream();
    let started = std::time::Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(2), rig.task)
        .await
        .expect("the wait for the handler must fit in the budget")
        .unwrap();
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_millis(1500));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_hello_does_not_make_a_flapping_stream_stable() {
    // Hello takes 400 ms, longer than `stable_after`, and the stream then
    // breaks at once. Its age counts from the attach, so it is not stable and
    // the budget is not renewed.
    let options = ControlOptions {
        reconnect_budget: Duration::from_millis(1500),
        stable_after: Duration::from_millis(300),
        ..fast()
    };
    let mut daemon = Daemon::start();
    let channel = GrpcCasClient::connect(&daemon.socket)
        .await
        .unwrap()
        .channel();
    *daemon.fake.hello_delay.lock().unwrap() = Duration::from_millis(400);
    let (_signal, receiver) = DirtySignal::new();
    let mut task = tokio::spawn(run_control_with(
        channel,
        ws(),
        Arc::new(Handler::default()),
        receiver,
        options,
    ));
    let started = std::time::Instant::now();
    let give_up_waiting = tokio::time::sleep(Duration::from_secs(8));
    tokio::pin!(give_up_waiting);
    let result = loop {
        tokio::select! {
            session = daemon.sessions.recv() => session.unwrap().break_stream(),
            result = &mut task => break result.unwrap(),
            () = &mut give_up_waiting => panic!("retried for ever"),
        }
    };
    assert!(result.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
}
