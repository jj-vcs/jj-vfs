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

//! Round-trip tests for the `jjfsd.v1alpha` messages: every message encodes
//! and decodes to an equal value, and optional fields keep their presence.

use jjfsd_proto::v1alpha::ChangedEntry;
use jjfsd_proto::v1alpha::CheckoutDone;
use jjfsd_proto::v1alpha::CheckoutRequest;
use jjfsd_proto::v1alpha::ControlAttach;
use jjfsd_proto::v1alpha::ControlError;
use jjfsd_proto::v1alpha::ControlErrorCode;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::ControlFromJjfsd;
use jjfsd_proto::v1alpha::FileEntry;
use jjfsd_proto::v1alpha::HelloRequest;
use jjfsd_proto::v1alpha::HelloResponse;
use jjfsd_proto::v1alpha::IgnoreFile;
use jjfsd_proto::v1alpha::ListWorkspacesResponse;
use jjfsd_proto::v1alpha::ProtocolVersion;
use jjfsd_proto::v1alpha::ReadFileRequest;
use jjfsd_proto::v1alpha::ReadFileResponse;
use jjfsd_proto::v1alpha::ReadSymlinkRequest;
use jjfsd_proto::v1alpha::ReadSymlinkResponse;
use jjfsd_proto::v1alpha::ReadTreeRequest;
use jjfsd_proto::v1alpha::ReadTreeResponse;
use jjfsd_proto::v1alpha::Settings;
use jjfsd_proto::v1alpha::SnapshotRequest;
use jjfsd_proto::v1alpha::SnapshotResult;
use jjfsd_proto::v1alpha::StatFileRequest;
use jjfsd_proto::v1alpha::StatFileResponse;
use jjfsd_proto::v1alpha::SymlinkEntry;
use jjfsd_proto::v1alpha::TreeEntry;
use jjfsd_proto::v1alpha::TreeRef;
use jjfsd_proto::v1alpha::WorkspaceDirty;
use jjfsd_proto::v1alpha::WorkspaceInfo;
use jjfsd_proto::v1alpha::WorkspaceRef;
use jjfsd_proto::v1alpha::WriteFileHeader;
use jjfsd_proto::v1alpha::WriteFileRequest;
use jjfsd_proto::v1alpha::WriteFileResponse;
use jjfsd_proto::v1alpha::WriteSymlinkRequest;
use jjfsd_proto::v1alpha::WriteSymlinkResponse;
use jjfsd_proto::v1alpha::changed_entry;
use jjfsd_proto::v1alpha::control_from_daemon;
use jjfsd_proto::v1alpha::control_from_jjfsd;
use jjfsd_proto::v1alpha::tree_entry;
use jjfsd_proto::v1alpha::write_file_request;
use prost::Message;

fn round_trip<M: Message + Default + PartialEq + std::fmt::Debug>(message: &M) {
    let bytes = message.encode_to_vec();
    let decoded = M::decode(bytes.as_slice()).expect("decode");
    assert_eq!(&decoded, message);
}

fn workspace() -> Option<WorkspaceRef> {
    Some(WorkspaceRef {
        repository_id: "repo-1".to_owned(),
        workspace_name: "default".to_owned(),
    })
}

#[test]
fn hello_round_trips() {
    round_trip(&HelloRequest {
        version: Some(ProtocolVersion { major: 1, minor: 0 }),
        features: vec!["stat-file".to_owned()],
    });
    round_trip(&HelloResponse {
        version: Some(ProtocolVersion { major: 1, minor: 3 }),
        features: vec![],
    });
}

#[test]
fn list_workspaces_round_trips_with_binary_ids() {
    round_trip(&ListWorkspacesResponse {
        workspaces: vec![WorkspaceInfo {
            workspace: workspace(),
            // Ids are opaque bytes, including non-UTF-8 values and zeros.
            root_tree_id: vec![0x00, 0xff, 0x80, 0x01],
            operation_id: vec![0xde, 0xad, 0xbe, 0xef],
        }],
    });
}

#[test]
fn read_tree_round_trips_every_entry_kind() {
    round_trip(&ReadTreeRequest {
        workspace: workspace(),
        repo_path: "src/lib".to_owned(),
        tree_id: vec![1, 2, 3],
        page_token: String::new(),
        page_size: 0,
    });
    round_trip(&ReadTreeResponse {
        entries: vec![
            TreeEntry {
                name: "a.txt".to_owned(),
                kind: Some(tree_entry::Kind::File(FileEntry {
                    file_id: vec![9; 32],
                    executable: true,
                    size: Some(0),
                })),
            },
            TreeEntry {
                name: "b".to_owned(),
                kind: Some(tree_entry::Kind::Symlink(SymlinkEntry {
                    symlink_id: vec![7],
                    target: Some("../a.txt".to_owned()),
                })),
            },
            TreeEntry {
                name: "c".to_owned(),
                kind: Some(tree_entry::Kind::Tree(TreeRef {
                    tree_id: vec![5, 5],
                })),
            },
        ],
        next_page_token: "next".to_owned(),
    });
}

#[test]
fn optional_size_and_target_keep_presence() {
    let absent = FileEntry {
        file_id: vec![1],
        executable: false,
        size: None,
    };
    let zero = FileEntry {
        size: Some(0),
        ..absent.clone()
    };
    assert_ne!(absent.encode_to_vec(), zero.encode_to_vec());
    round_trip(&absent);
    round_trip(&zero);

    let no_target = SymlinkEntry {
        symlink_id: vec![1],
        target: None,
    };
    let empty_target = SymlinkEntry {
        target: Some(String::new()),
        ..no_target.clone()
    };
    assert_ne!(no_target.encode_to_vec(), empty_target.encode_to_vec());
    round_trip(&no_target);
    round_trip(&empty_target);
}

#[test]
fn file_rpcs_round_trip() {
    round_trip(&StatFileRequest {
        workspace: workspace(),
        repo_path: "a.txt".to_owned(),
        file_id: vec![1, 2],
    });
    round_trip(&StatFileResponse { size: u64::MAX });
    round_trip(&ReadFileRequest {
        workspace: workspace(),
        repo_path: "a.txt".to_owned(),
        file_id: vec![1, 2],
        offset: 4096,
        length: Some(1 << 20),
    });
    round_trip(&ReadFileRequest {
        workspace: workspace(),
        repo_path: "a.txt".to_owned(),
        file_id: vec![1, 2],
        offset: 0,
        length: None,
    });
    round_trip(&ReadFileResponse {
        data: b"hello".to_vec(),
    });
    round_trip(&WriteFileRequest {
        msg: Some(write_file_request::Msg::Header(WriteFileHeader {
            workspace: workspace(),
            repo_path: "new.txt".to_owned(),
            length: Some(10),
        })),
    });
    round_trip(&WriteFileRequest {
        msg: Some(write_file_request::Msg::Data(vec![0; 10])),
    });
    round_trip(&WriteFileResponse { file_id: vec![3] });
}

#[test]
fn symlink_rpcs_round_trip() {
    round_trip(&ReadSymlinkRequest {
        workspace: workspace(),
        repo_path: "link".to_owned(),
        symlink_id: vec![4],
    });
    round_trip(&ReadSymlinkResponse {
        target: "target/dir".to_owned(),
    });
    round_trip(&WriteSymlinkRequest {
        workspace: workspace(),
        repo_path: "link".to_owned(),
        target: "target/dir".to_owned(),
    });
    round_trip(&WriteSymlinkResponse {
        symlink_id: vec![4],
    });
}

#[test]
fn control_messages_from_jjfsd_round_trip() {
    let messages = [
        control_from_jjfsd::Msg::Attach(ControlAttach {
            workspace: workspace(),
            root_tree_id: vec![3, 0, 3],
            instance_id: "0123456789abcdef0123456789abcdef".to_owned(),
            capabilities: vec!["checkout.keep_paths".to_owned()],
        }),
        control_from_jjfsd::Msg::WorkspaceDirty(WorkspaceDirty {
            workspace: workspace(),
            stopping: false,
        }),
        control_from_jjfsd::Msg::WorkspaceDirty(WorkspaceDirty {
            workspace: workspace(),
            stopping: true,
        }),
        control_from_jjfsd::Msg::SnapshotResult(SnapshotResult {
            request_id: 17,
            snapshot_gen: 42,
            base_root_tree_id: vec![0xab; 20],
            entries: vec![
                ChangedEntry {
                    repo_path: "dir".to_owned(),
                    kind: Some(changed_entry::Kind::Tree(TreeRef { tree_id: vec![1] })),
                },
                ChangedEntry {
                    repo_path: "dir/file".to_owned(),
                    kind: Some(changed_entry::Kind::File(changed_entry::File {
                        file_id: vec![2],
                        executable: true,
                    })),
                },
                ChangedEntry {
                    repo_path: "link".to_owned(),
                    kind: Some(changed_entry::Kind::Symlink(changed_entry::Symlink {
                        target: "dir/file".to_owned(),
                    })),
                },
                ChangedEntry {
                    repo_path: "gone".to_owned(),
                    kind: Some(changed_entry::Kind::Deleted(changed_entry::Deleted {})),
                },
            ],
        }),
        control_from_jjfsd::Msg::CheckoutDone(CheckoutDone { request_id: 18 }),
        control_from_jjfsd::Msg::Error(ControlError {
            request_id: 19,
            code: ControlErrorCode::Dirty.into(),
            message: "files changed during the command; retry".to_owned(),
        }),
    ];
    for msg in messages {
        round_trip(&ControlFromJjfsd { msg: Some(msg) });
    }
}

#[test]
fn control_messages_from_daemon_round_trip() {
    round_trip(&ControlFromDaemon {
        msg: Some(control_from_daemon::Msg::SnapshotRequest(SnapshotRequest {
            request_id: 1,
            workspace: workspace(),
        })),
        ..Default::default()
    });
    for keep in [None, Some(0), Some(42)] {
        round_trip(&ControlFromDaemon {
            msg: Some(control_from_daemon::Msg::CheckoutRequest(CheckoutRequest {
                request_id: 2,
                workspace: workspace(),
                root_tree_id: vec![8, 8],
                keep_entries_after_gen: keep,
                keep_paths: vec![],
            })),
            ..Default::default()
        });
    }
}

#[test]
fn control_request_trace_context_round_trips() {
    round_trip(&ControlFromDaemon {
        msg: Some(control_from_daemon::Msg::SnapshotRequest(SnapshotRequest {
            request_id: 3,
            workspace: workspace(),
        })),
        trace_context: [
            (
                "traceparent".to_owned(),
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_owned(),
            ),
            ("tracestate".to_owned(), "vendor=value".to_owned()),
        ]
        .into(),
    });
}

#[test]
fn checkout_request_keep_paths_round_trip() {
    round_trip(&ControlFromDaemon {
        msg: Some(control_from_daemon::Msg::CheckoutRequest(CheckoutRequest {
            request_id: 3,
            workspace: workspace(),
            root_tree_id: vec![9],
            keep_entries_after_gen: Some(7),
            keep_paths: vec!["target/a.o".to_owned(), "x y/z".to_owned()],
        })),
        ..Default::default()
    });
}

#[test]
fn settings_round_trips_with_binary_excludes() {
    round_trip(&ControlFromDaemon {
        msg: Some(control_from_daemon::Msg::Settings(Settings {
            excludes: vec![
                IgnoreFile {
                    origin: "/home/u/.config/git/ignore".to_owned(),
                    content: b".idea/\n\xff\x00binary\n".to_vec(),
                },
                IgnoreFile {
                    origin: "/repo/.git/info/exclude".to_owned(),
                    content: Vec::new(),
                },
            ],
            jj_lib_version: "0.48.0".to_owned(),
        })),
        ..Default::default()
    });
    // An empty Settings is a message, not an absent one: it replaces the
    // previous settings with "no excludes".
    let empty = ControlFromDaemon {
        msg: Some(control_from_daemon::Msg::Settings(Settings::default())),
        ..Default::default()
    };
    round_trip(&empty);
    assert_ne!(empty.encode_to_vec().len(), 0);
}

#[test]
fn deleted_entry_is_distinct_from_an_entry_without_kind() {
    let deleted = ChangedEntry {
        repo_path: "x".to_owned(),
        kind: Some(changed_entry::Kind::Deleted(changed_entry::Deleted {})),
    };
    let missing = ChangedEntry {
        repo_path: "x".to_owned(),
        kind: None,
    };
    let decoded = ChangedEntry::decode(deleted.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded, deleted);
    assert_ne!(decoded, missing);
}

#[test]
fn unknown_control_error_code_decodes_as_raw_value() {
    let error = ControlError {
        request_id: 1,
        code: 999,
        message: String::new(),
    };
    let decoded = ControlError::decode(error.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.code, 999);
    assert!(ControlErrorCode::try_from(decoded.code).is_err());
}
