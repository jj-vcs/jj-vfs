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

//! `Settings`, the first message of a `Control` stream, against the fake
//! jj-daemon: validation, the timeout, replacement on re-attach, and the rule
//! that a settings failure never gives up a mount that holds writes.

mod grpc_common;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use core_vfs_reimpl::error::VfsResult;
use grpc_common::Daemon;
use grpc_common::SettingsReply;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::control::ControlFailure;
use jjfsd::control::ControlHandler;
use jjfsd::control::ControlOptions;
use jjfsd::control::DirtySignal;
use jjfsd::control::SnapshotOutcome;
use jjfsd::control::run_control_with;
use jjfsd::settings::JJ_LIB_VERSION;
use jjfsd::settings::SettingsHandle;
use jjfsd_proto::v1alpha;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToClient;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromClient;
use tokio::task::JoinHandle;

/// A handler that records what it is asked, and whether it holds writes.
#[derive(Default)]
struct Handler {
    dirty: AtomicBool,
    snapshots: AtomicUsize,
    /// What the settings handle held when the last snapshot ran.
    settings_seen_by_snapshot: std::sync::Mutex<Option<bool>>,
    handle: std::sync::Mutex<Option<SettingsHandle>>,
}

impl ControlHandler for Handler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        self.snapshots.fetch_add(1, Ordering::SeqCst);
        let stored = self
            .handle
            .lock()
            .unwrap()
            .as_ref()
            .map(|handle| handle.current().is_some());
        *self.settings_seen_by_snapshot.lock().unwrap() = stored;
        Ok(SnapshotOutcome {
            snapshot_gen: 1,
            base_root_tree_id: TreeId::new(b"root0".to_vec()),
            entries: vec![],
        })
    }

    fn checkout(&self, _: &TreeId, _: Option<u64>) -> Result<(), ControlFailure> {
        Ok(())
    }

    fn current_root(&self) -> TreeId {
        TreeId::new(b"root0".to_vec())
    }

    fn has_dirty_entries(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }
}

struct Rig {
    daemon: Daemon,
    handler: Arc<Handler>,
    settings: SettingsHandle,
    task: JoinHandle<VfsResult<()>>,
    _signal: DirtySignal,
}

fn options(settings: &SettingsHandle, give_up_before_settings: bool) -> ControlOptions {
    ControlOptions {
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_millis(100),
        error_backoff_max: Duration::from_millis(300),
        open_timeout: Duration::from_secs(2),
        attach_timeout: Duration::from_secs(2),
        stable_after: Duration::from_millis(100),
        handler_wait: Duration::from_secs(2),
        settings_timeout: Duration::from_millis(300),
        settings: settings.clone(),
        give_up_before_settings,
        ..ControlOptions::default()
    }
}

/// Starts the control loop against a fake daemon whose next attaches are
/// answered with `replies`, in order.
async fn start(replies: Vec<SettingsReply>, dirty: bool, give_up_before_settings: bool) -> Rig {
    let daemon = Daemon::start();
    daemon.fake.settings_replies.lock().unwrap().extend(replies);
    let channel = GrpcCasClient::connect(&daemon.socket)
        .await
        .unwrap()
        .channel();
    let settings = SettingsHandle::new();
    let handler = Arc::new(Handler::default());
    handler.dirty.store(dirty, Ordering::SeqCst);
    *handler.handle.lock().unwrap() = Some(settings.clone());
    let (signal, receiver) = DirtySignal::new();
    let task = tokio::spawn(run_control_with(
        channel,
        WorkspaceRef::new("repo", "default"),
        handler.clone(),
        receiver,
        options(&settings, give_up_before_settings),
    ));
    Rig {
        daemon,
        handler,
        settings,
        task,
        _signal: signal,
    }
}

async fn ends_with_error(task: &mut JoinHandle<VfsResult<()>>) -> String {
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the control loop did not end")
        .expect("the control task panicked");
    result
        .expect_err("the control loop ended without an error")
        .to_string()
}

async fn still_running(task: &mut JoinHandle<VfsResult<()>>, for_how_long: Duration) -> bool {
    tokio::time::timeout(for_how_long, task).await.is_err()
}

/// Waits for the stored settings to satisfy `check`, or fails after 5 s.
async fn wait_for_settings(
    settings: &SettingsHandle,
    check: impl Fn(&jjfsd::settings::Settings) -> bool,
) {
    let mut changes = settings.subscribe();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if changes.borrow_and_update().as_deref().is_some_and(&check) {
                return;
            }
            changes.changed().await.expect("the handle is alive");
        }
    })
    .await
    .expect("the settings did not arrive");
}

fn settings_message(version: &str, content: &str) -> v1alpha::ControlFromDaemon {
    v1alpha::ControlFromDaemon {
        msg: Some(ToClient::Settings(v1alpha::Settings {
            excludes: vec![v1alpha::IgnoreFile {
                origin: "later".to_owned(),
                content: content.as_bytes().to_vec(),
            }],
            jj_lib_version: version.to_owned(),
        })),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_settings_of_the_attach_are_stored() {
    let mut rig = start(
        vec![SettingsReply::good(&[(
            "/home/u/.config/git/ignore",
            ".idea/\n",
        )])],
        false,
        true,
    )
    .await;
    let mut session = rig.daemon.next_session().await;
    assert!(matches!(
        session.next().await.msg,
        Some(FromClient::Attach(_))
    ));
    wait_for_settings(&rig.settings, |settings| {
        settings.jj_lib_version == JJ_LIB_VERSION
            && settings.excludes.len() == 1
            && settings.excludes[0].origin == "/home/u/.config/git/ignore"
            && settings.excludes[0].content == b".idea/\n"
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_with_another_jj_lib_version_fails_naming_both_versions() {
    let mut rig = start(vec![SettingsReply::version("0.0.1")], false, true).await;
    let error = ends_with_error(&mut rig.task).await;
    assert!(error.contains("0.0.1"), "{error}");
    assert!(error.contains(JJ_LIB_VERSION), "{error}");
    assert!(
        rig.settings.current().is_none(),
        "mismatched settings stored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_that_do_not_arrive_fail_the_attach_naming_message_and_timeout() {
    let mut rig = start(vec![SettingsReply::Never], false, true).await;
    let error = ends_with_error(&mut rig.task).await;
    assert!(error.contains("Settings"), "{error}");
    assert!(error.contains("300ms"), "{error}");
    assert!(error.contains("older"), "{error}");
    assert!(error.contains("restart"), "{error}");
    assert!(rig.settings.current().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_message_other_than_settings_is_a_protocol_error() {
    let mut rig = start(vec![SettingsReply::SnapshotFirst], false, true).await;
    let error = ends_with_error(&mut rig.task).await;
    assert!(error.contains("Settings"), "{error}");
    assert!(error.contains("protocol"), "{error}");
    // The request that came first was not served.
    assert_eq!(rig.handler.snapshots.load(Ordering::SeqCst), 0);
    assert!(rig.settings.current().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_are_stored_before_the_first_request_is_served() {
    let mut rig = start(vec![SettingsReply::good(&[])], false, true).await;
    let mut session = rig.daemon.next_session().await;
    session.next().await;
    session.send(v1alpha::ControlFromDaemon {
        msg: Some(ToClient::SnapshotRequest(v1alpha::SnapshotRequest {
            request_id: 9,
            workspace: None,
        })),
        ..Default::default()
    });
    assert!(matches!(
        session.next().await.msg,
        Some(FromClient::SnapshotResult(_))
    ));
    assert_eq!(
        *rig.handler.settings_seen_by_snapshot.lock().unwrap(),
        Some(true),
        "a request was served before the settings were stored"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_sent_again_on_the_stream_replace_the_old_ones() {
    let mut rig = start(vec![SettingsReply::good(&[("a", "a\n")])], false, true).await;
    let mut session = rig.daemon.next_session().await;
    session.next().await;
    wait_for_settings(&rig.settings, |s| s.excludes[0].content == b"a\n").await;
    session.send(settings_message(JJ_LIB_VERSION, "b\n"));
    wait_for_settings(&rig.settings, |s| {
        s.excludes.len() == 1 && s.excludes[0].content == b"b\n"
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_stream_with_unsaved_writes_keeps_the_loop_and_the_new_settings_replace_the_old() {
    // The loop is what keeps a mount alive: if it ends, jjfsd unmounts.
    let mut rig = start(
        vec![
            SettingsReply::good(&[("first", "one\n")]),
            SettingsReply::good(&[("second", "two\n")]),
        ],
        true,
        true,
    )
    .await;
    let mut session = rig.daemon.next_session().await;
    session.next().await;
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "first").await;
    session.break_stream();
    let mut second = rig.daemon.next_session().await;
    assert!(matches!(
        second.next().await.msg,
        Some(FromClient::Attach(_))
    ));
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "second").await;
    assert!(still_running(&mut rig.task, Duration::from_millis(500)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_timeout_on_reattach_with_unsaved_writes_keeps_the_loop() {
    let mut rig = start(
        vec![
            SettingsReply::good(&[("first", "one\n")]),
            SettingsReply::Never,
            SettingsReply::Never,
            SettingsReply::good(&[("third", "three\n")]),
        ],
        true,
        false,
    )
    .await;
    let mut session = rig.daemon.next_session().await;
    session.next().await;
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "first").await;
    session.break_stream();
    // Two attaches get no settings. The streams are held open, so that only
    // the wait for Settings can end each attempt: the second attach only comes
    // after the first one timed out. The loop keeps going, and the settings of
    // the first stay in use meanwhile.
    let mut held = vec![];
    for _ in 0..2 {
        held.push(rig.daemon.next_session().await);
        assert_eq!(rig.settings.current().unwrap().excludes[0].origin, "first");
    }
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "third").await;
    assert!(still_running(&mut rig.task, Duration::from_millis(300)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_mismatch_on_reattach_with_unsaved_writes_keeps_the_loop() {
    let mut rig = start(
        vec![
            SettingsReply::good(&[("first", "one\n")]),
            SettingsReply::version("0.0.1"),
            // Answers nothing, so that nothing replaces the old settings
            // before the check below.
            SettingsReply::Never,
            SettingsReply::good(&[("third", "three\n")]),
        ],
        true,
        false,
    )
    .await;
    let mut session = rig.daemon.next_session().await;
    session.next().await;
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "first").await;
    session.break_stream();
    // The second attach got the mismatch; jjfsd attaches again after it
    // (after the 30 s rule, shortened here), so by the third it has handled it.
    // Both streams stay open: only the mismatch can make jjfsd give the
    // second one up.
    let _second = rig.daemon.next_session().await;
    let second_at = tokio::time::Instant::now();
    let _third = rig.daemon.next_session().await;
    // It waited the slow backoff, not the short one (50 ms to 100 ms here).
    assert!(
        second_at.elapsed() >= Duration::from_millis(250),
        "attached again after only {:?}",
        second_at.elapsed()
    );
    // The mismatched settings were not stored.
    assert_eq!(rig.settings.current().unwrap().excludes[0].origin, "first");
    assert!(!rig.task.is_finished());
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "third").await;
    assert!(still_running(&mut rig.task, Duration::from_millis(200)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_first_message_on_reattach_backs_off_to_the_slow_maximum() {
    // An older jj-daemon never sends Settings: jjfsd must not reconcile the
    // workspace every few seconds, without end.
    let mut replies = vec![SettingsReply::good(&[("first", "one\n")])];
    replies.extend((0..5).map(|_| SettingsReply::Never));
    let mut rig = start(replies, true, false).await;
    let mut session = rig.daemon.next_session().await;
    session.next().await;
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "first").await;
    session.break_stream();
    // Each attach waits 300 ms for Settings, then the backoff doubles from
    // 50 ms: 50, 100, 200, 300. With the short maximum (100 ms) the last
    // would be 100 ms.
    let mut held = vec![rig.daemon.next_session().await];
    let mut gap = Duration::ZERO;
    for _ in 0..4 {
        let before = tokio::time::Instant::now();
        held.push(rig.daemon.next_session().await);
        gap = before.elapsed();
    }
    assert!(
        gap >= Duration::from_millis(550),
        "the last attach came after only {gap:?}"
    );
    assert!(still_running(&mut rig.task, Duration::from_millis(100)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_message_other_than_settings_on_reattach_backs_off_to_the_slow_maximum() {
    let mut replies = vec![SettingsReply::good(&[("first", "one\n")])];
    replies.extend((0..6).map(|_| SettingsReply::SnapshotFirst));
    let mut rig = start(replies, true, false).await;
    let mut session = rig.daemon.next_session().await;
    session.next().await;
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "first").await;
    session.break_stream();
    // The backoff doubles from 50 ms: 50, 100, 200, 300. With the short
    // maximum (100 ms) the last would be 100 ms.
    let mut held = vec![rig.daemon.next_session().await];
    let mut gap = Duration::ZERO;
    for _ in 0..4 {
        let before = tokio::time::Instant::now();
        held.push(rig.daemon.next_session().await);
        gap = before.elapsed();
    }
    assert!(
        gap >= Duration::from_millis(250),
        "the last attach came after only {gap:?}"
    );
    assert!(still_running(&mut rig.task, Duration::from_millis(100)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_mismatch_mid_stream_with_unsaved_writes_keeps_the_loop_and_the_old_settings() {
    let mut rig = start(
        vec![
            SettingsReply::good(&[("first", "one\n")]),
            SettingsReply::Never,
        ],
        true,
        false,
    )
    .await;
    let mut session = rig.daemon.next_session().await;
    session.next().await;
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "first").await;
    session.send(settings_message("0.0.1", "bad\n"));
    // The stream is given up and attached again (this attach gets no reply, so
    // nothing replaces the old settings); the loop lives on.
    rig.daemon.next_session().await;
    assert_eq!(rig.settings.current().unwrap().excludes[0].origin, "first");
    assert!(still_running(&mut rig.task, Duration::from_millis(100)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_version_mismatch_on_reattach_without_unsaved_writes_ends_with_the_error() {
    let mut rig = start(
        vec![
            SettingsReply::good(&[("first", "one\n")]),
            SettingsReply::version("0.0.1"),
        ],
        false,
        false,
    )
    .await;
    let mut session = rig.daemon.next_session().await;
    session.next().await;
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "first").await;
    session.break_stream();
    let error = ends_with_error(&mut rig.task).await;
    assert!(
        error.contains("0.0.1") && error.contains(JJ_LIB_VERSION),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_startup_flag_a_missing_first_settings_is_retried() {
    // Existing behaviour is kept for callers that do not ask to give up: the
    // loop keeps trying, and the settings arrive with a later attach.
    let mut rig = start(
        vec![
            SettingsReply::Never,
            SettingsReply::good(&[("late", "x\n")]),
        ],
        false,
        false,
    )
    .await;
    wait_for_settings(&rig.settings, |s| s.excludes[0].origin == "late").await;
    assert!(still_running(&mut rig.task, Duration::from_millis(200)).await);
}
