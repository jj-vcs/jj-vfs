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

//! The instance id after a checkout that panicked. A test binary of its own:
//! the id is process-wide, and the panic changes it, which the tests of the
//! id's stability in `grpc_control.rs` must not see.

mod grpc_common;

use std::sync::Arc;

use grpc_common::Daemon;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::cas_grpc::GrpcCasClient;
use jjfsd::control::ControlFailure;
use jjfsd::control::ControlHandler;
use jjfsd::control::ControlOptions;
use jjfsd::control::DirtySignal;
use jjfsd::control::SnapshotOutcome;
use jjfsd::control::run_control_with;
use jjfsd_proto::v1alpha::CheckoutRequest;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToClient;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromClient;

/// A handler whose checkout panics, as one whose apply pass panicked
/// halfway would.
struct PanickingCheckout;

impl ControlHandler for PanickingCheckout {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        Err(ControlFailure::Internal(
            "no snapshot in this test".to_owned(),
        ))
    }

    fn checkout(&self, _: &TreeId, _: Option<u64>) -> Result<(), ControlFailure> {
        panic!("the apply pass panicked halfway");
    }

    fn current_root(&self) -> TreeId {
        TreeId::new(b"root0".to_vec())
    }

    fn has_dirty_entries(&self) -> bool {
        false
    }
}

fn instance_id_of(message: jjfsd_proto::v1alpha::ControlFromJjfsd) -> String {
    match message.msg {
        Some(FromClient::Attach(attach)) => attach.instance_id,
        other => panic!("expected attach, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panicked_checkout_changes_the_instance_id() {
    // The checkout may have retired some entries before it panicked: jjfsd
    // no longer holds every write it held, which the same id would claim.
    let mut daemon = Daemon::start();
    let channel = GrpcCasClient::connect(&daemon.socket)
        .await
        .unwrap()
        .channel();
    let (_signal, receiver) = DirtySignal::new();
    let options = ControlOptions {
        backoff_initial: std::time::Duration::from_millis(50),
        backoff_max: std::time::Duration::from_millis(200),
        stable_after: std::time::Duration::from_millis(100),
        ..ControlOptions::default()
    };
    let _task = tokio::spawn(run_control_with(
        channel,
        WorkspaceRef::new("repo", "default"),
        Arc::new(PanickingCheckout),
        receiver,
        options,
    ));
    let mut first = daemon.next_session().await;
    let before = instance_id_of(first.next().await);
    first.send(ControlFromDaemon {
        msg: Some(ToClient::CheckoutRequest(CheckoutRequest {
            request_id: 1,
            workspace: Some(jjfsd_proto::v1alpha::WorkspaceRef {
                repository_id: "repo".to_owned(),
                workspace_name: "default".to_owned(),
            }),
            root_tree_id: b"root1".to_vec(),
            keep_entries_after_gen: Some(3),
            keep_paths: vec![],
        })),
        ..Default::default()
    });
    match first.next().await.msg {
        Some(FromClient::Error(error)) => assert_eq!(error.request_id, 1),
        other => panic!("expected an error, got {other:?}"),
    }
    first.break_stream();
    let mut second = daemon.next_session().await;
    let after = instance_id_of(second.next().await);
    assert!(!after.is_empty());
    assert_ne!(
        before, after,
        "the id is the same after a panicked checkout"
    );
}
