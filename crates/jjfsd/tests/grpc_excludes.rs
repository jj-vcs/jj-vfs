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

//! `Settings` reach the handler in order with the requests of the `Control`
//! stream: jj-daemon queues a resent `Settings` before the `SnapshotRequest`
//! that follows it, and that snapshot must walk with the new excludes.

mod grpc_common;
mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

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
use jjfsd::settings::Settings;
use jjfsd::settings::SettingsHandle;
use jjfsd_proto::v1alpha;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToClient;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromClient;
use write_support_dirs::Mount;

fn options(settings: &SettingsHandle) -> ControlOptions {
    ControlOptions {
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_millis(100),
        open_timeout: Duration::from_secs(2),
        attach_timeout: Duration::from_secs(2),
        settings_timeout: Duration::from_secs(2),
        handler_wait: Duration::from_secs(2),
        settings: settings.clone(),
        ..ControlOptions::default()
    }
}

fn settings_message(content: &str) -> v1alpha::ControlFromDaemon {
    v1alpha::ControlFromDaemon {
        msg: Some(ToClient::Settings(v1alpha::Settings {
            excludes: vec![v1alpha::IgnoreFile {
                origin: "resent".to_owned(),
                content: content.as_bytes().to_vec(),
            }],
            jj_lib_version: JJ_LIB_VERSION.to_owned(),
        })),
        ..Default::default()
    }
}

fn snapshot_request(request_id: u64) -> v1alpha::ControlFromDaemon {
    v1alpha::ControlFromDaemon {
        msg: Some(ToClient::SnapshotRequest(v1alpha::SnapshotRequest {
            request_id,
            workspace: None,
        })),
        ..Default::default()
    }
}

async fn wait_for_settings(settings: &SettingsHandle, check: impl Fn(&Settings) -> bool) {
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

/// Applies settings slowly on demand and records what each snapshot saw.
#[derive(Default)]
struct Slow {
    /// While set, `apply_settings` does not return.
    hold: AtomicBool,
    applied: AtomicUsize,
    /// Calls of `apply_settings`, failed ones included.
    attempts: AtomicUsize,
    /// 1: the next `apply_settings` returns an error; 2: it panics.
    fail_next: AtomicUsize,
    snapshots: AtomicUsize,
    applied_at_last_snapshot: AtomicUsize,
}

impl ControlHandler for Slow {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        self.applied_at_last_snapshot
            .store(self.applied.load(Ordering::SeqCst), Ordering::SeqCst);
        self.snapshots.fetch_add(1, Ordering::SeqCst);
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
        false
    }

    fn apply_settings(&self, _settings: &Settings) -> Result<(), ControlFailure> {
        while self.hold.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.attempts.fetch_add(1, Ordering::SeqCst);
        match self.fail_next.swap(0, Ordering::SeqCst) {
            1 => return Err(ControlFailure::Internal("cannot apply".to_owned())),
            2 => panic!("cannot apply"),
            _ => {}
        }
        self.applied.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_waits_for_the_settings_sent_before_it() {
    let mut daemon = Daemon::start();
    daemon
        .fake
        .settings_replies
        .lock()
        .unwrap()
        .push_back(SettingsReply::good(&[("first", "*.swp\n")]));
    let channel = GrpcCasClient::connect(&daemon.socket)
        .await
        .unwrap()
        .channel();
    let settings = SettingsHandle::new();
    let handler = Arc::new(Slow::default());
    let (_signal, receiver) = DirtySignal::new();
    let _task = tokio::spawn(run_control_with(
        channel,
        WorkspaceRef::new("repo", "default"),
        handler.clone(),
        receiver,
        options(&settings),
    ));
    let mut session = daemon.next_session().await;
    session.next().await;
    wait_for_settings(&settings, |_| true).await;
    assert_eq!(
        handler.applied.load(Ordering::SeqCst),
        1,
        "the settings of the attach are applied before they are stored"
    );

    // jj-daemon resends the settings and, right behind them, asks for the
    // snapshot. Applying the new settings takes a while.
    handler.hold.store(true, Ordering::SeqCst);
    session.send(settings_message("*.bak\n"));
    session.send(snapshot_request(7));
    assert!(
        session.silent_for(Duration::from_millis(300)).await,
        "the snapshot was answered before the settings were applied"
    );
    assert_eq!(
        handler.snapshots.load(Ordering::SeqCst),
        0,
        "the snapshot started while the settings were still being applied"
    );
    handler.hold.store(false, Ordering::SeqCst);
    match session.next().await.msg {
        Some(FromClient::SnapshotResult(result)) => assert_eq!(result.request_id, 7),
        other => panic!("expected a snapshot result, got {other:?}"),
    }
    assert_eq!(
        handler.applied_at_last_snapshot.load(Ordering::SeqCst),
        2,
        "the snapshot ran before the new settings were applied"
    );
}

/// Settings the handler cannot apply (an error, then a panic) end the
/// stream, so that the next attach applies them again; the stored settings
/// and the handler never stay apart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_that_cannot_be_applied_end_the_stream_and_the_next_attach_applies_them() {
    for mode in [1, 2] {
        let mut daemon = Daemon::start();
        {
            let mut replies = daemon.fake.settings_replies.lock().unwrap();
            replies.push_back(SettingsReply::good(&[("first", "*.swp\n")]));
            replies.push_back(SettingsReply::good(&[("resent", "*.bak\n")]));
        }
        let channel = GrpcCasClient::connect(&daemon.socket)
            .await
            .unwrap()
            .channel();
        let settings = SettingsHandle::new();
        let handler = Arc::new(Slow::default());
        let (_signal, receiver) = DirtySignal::new();
        let task = tokio::spawn(run_control_with(
            channel,
            WorkspaceRef::new("repo", "default"),
            handler.clone(),
            receiver,
            options(&settings),
        ));
        let mut session = daemon.next_session().await;
        session.next().await;
        wait_for_settings(&settings, |_| true).await;
        assert_eq!(handler.applied.load(Ordering::SeqCst), 1);

        handler.fail_next.store(mode, Ordering::SeqCst);
        session.send(settings_message("*.bak\n"));
        // The stream ends visibly: jjfsd attaches again, and that attach's
        // settings are applied.
        let mut second = daemon.next_session().await;
        second.next().await;
        // The handle already held the resent settings; the handler gets them
        // with the attach.
        tokio::time::timeout(Duration::from_secs(5), async {
            while handler.applied.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the next attach did not apply the settings");
        assert_eq!(handler.attempts.load(Ordering::SeqCst), 3, "mode {mode}");
        assert_eq!(handler.applied.load(Ordering::SeqCst), 2, "mode {mode}");
        task.abort();
    }
}

/// The paths of the next snapshot answer, past any `WorkspaceDirty`.
async fn next_snapshot_paths(session: &mut grpc_common::Session) -> Vec<String> {
    loop {
        match session.next().await.msg {
            Some(FromClient::WorkspaceDirty(_)) => {}
            Some(FromClient::SnapshotResult(result)) => {
                return result.entries.into_iter().map(|e| e.repo_path).collect();
            }
            other => panic!("expected a snapshot result, got {other:?}"),
        }
    }
}

/// A mount with `a.swp` hidden by the excludes `*.swp`, the same the attach
/// will bring, and its handler.
fn mount_with_hidden_file() -> (Mount, Arc<dyn ControlHandler>) {
    let m = Mount::fixture();
    let handler: Arc<dyn ControlHandler> = Arc::new(m.handler());
    handler
        .apply_settings(&Settings {
            excludes: vec![jjfsd::settings::IgnoreFile {
                origin: "first".to_owned(),
                content: b"*.swp\n".to_vec(),
            }],
            jj_lib_version: JJ_LIB_VERSION.to_owned(),
        })
        .unwrap();
    m.write("a.swp", b"swap bytes");
    (m, handler)
}

#[test]
fn the_snapshot_right_behind_resent_settings_reports_the_file_they_unhide() {
    let (_mount, handler) = mount_with_hidden_file();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut daemon = Daemon::start();
        daemon
            .fake
            .settings_replies
            .lock()
            .unwrap()
            .push_back(SettingsReply::good(&[("first", "*.swp\n")]));
        let channel = GrpcCasClient::connect(&daemon.socket)
            .await
            .unwrap()
            .channel();
        let settings = SettingsHandle::new();
        let (_signal, receiver) = DirtySignal::new();
        let task = tokio::spawn(run_control_with(
            channel,
            WorkspaceRef::new("repo", "default"),
            handler,
            receiver,
            options(&settings),
        ));
        let mut session = daemon.next_session().await;
        session.next().await;
        wait_for_settings(&settings, |_| true).await;
        session.send(snapshot_request(1));
        assert!(
            next_snapshot_paths(&mut session).await.is_empty(),
            "hidden so far"
        );

        session.send(settings_message("*.bak\n"));
        session.send(snapshot_request(2));
        assert!(
            next_snapshot_paths(&mut session)
                .await
                .contains(&"a.swp".to_owned())
        );
        task.abort();
    });
}

#[test]
fn the_settings_of_a_new_attach_apply_before_its_first_snapshot() {
    let (_mount, handler) = mount_with_hidden_file();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let mut daemon = Daemon::start();
        {
            let mut replies = daemon.fake.settings_replies.lock().unwrap();
            replies.push_back(SettingsReply::good(&[("first", "*.swp\n")]));
            // The new attach brings other excludes.
            replies.push_back(SettingsReply::good(&[("second", "*.bak\n")]));
        }
        let channel = GrpcCasClient::connect(&daemon.socket)
            .await
            .unwrap()
            .channel();
        let settings = SettingsHandle::new();
        let (_signal, receiver) = DirtySignal::new();
        let task = tokio::spawn(run_control_with(
            channel,
            WorkspaceRef::new("repo", "default"),
            handler,
            receiver,
            options(&settings),
        ));
        let mut session = daemon.next_session().await;
        session.next().await;
        wait_for_settings(&settings, |s| s.excludes[0].origin == "first").await;
        session.send(snapshot_request(1));
        assert!(
            next_snapshot_paths(&mut session).await.is_empty(),
            "hidden so far"
        );
        session.break_stream();

        let mut second = daemon.next_session().await;
        second.next().await;
        second.send(snapshot_request(3));
        assert!(
            next_snapshot_paths(&mut second)
                .await
                .contains(&"a.swp".to_owned())
        );
        task.abort();
    });
}
