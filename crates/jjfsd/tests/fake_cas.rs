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

//! Tests of `FakeCas`, the in-memory `CasClient` that unit tests of the
//! backends use instead of jj-daemon. It must behave like `VfsObjects` as
//! the proto describes it.

use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsErrorKind;
use jjfsd::cas::CasClient;
use jjfsd::cas::FileId;
use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::fake_cas::CallRecord;
use jjfsd::fake_cas::FakeCas;
use jjfsd::fake_cas::Rpc;
use jjfsd_proto::PROTOCOL_VERSION;

fn ws() -> WorkspaceRef {
    WorkspaceRef::new("repo", "default")
}

fn file(name: &str, file_id: &FileId) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: file_id.clone(),
            executable: false,
            size: None,
        },
    }
}

async fn names(cas: &FakeCas, tree: &TreeId, page_size: u32) -> (Vec<String>, usize) {
    let mut names = Vec::new();
    let mut pages = 0;
    let mut token = String::new();
    loop {
        let page = cas
            .read_tree(&ws(), "", tree, &token, page_size)
            .await
            .unwrap();
        pages += 1;
        names.extend(page.entries.into_iter().map(|entry| entry.name));
        match page.next_page_token {
            Some(next) => token = next,
            None => return (names, pages),
        }
    }
}

#[tokio::test]
async fn hello_reports_the_protocol_version() {
    let cas = FakeCas::new();
    let hello = cas.hello().await.unwrap();
    assert_eq!(hello.major, PROTOCOL_VERSION.major);
    assert_eq!(hello.minor, PROTOCOL_VERSION.minor);
}

#[tokio::test]
async fn list_workspaces_returns_added_workspaces() {
    let cas = FakeCas::new();
    assert!(cas.list_workspaces().await.unwrap().is_empty());
    let root = cas.insert_tree(vec![]);
    cas.add_workspace(ws(), root.clone(), vec![7]);
    let workspaces = cas.list_workspaces().await.unwrap();
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0].workspace, ws());
    assert_eq!(workspaces[0].root_tree_id, root);
    assert_eq!(workspaces[0].operation_id, vec![7]);
}

#[tokio::test]
async fn workspace_info_finds_the_workspace() {
    let cas = FakeCas::new();
    let root = cas.insert_tree(vec![]);
    cas.add_workspace(ws(), root.clone(), vec![7]);
    let info = cas.workspace_info(&ws()).await.unwrap().unwrap();
    assert_eq!(info.root_tree_id, root);
    let missing = WorkspaceRef::new("repo", "missing");
    assert_eq!(cas.workspace_info(&missing).await.unwrap(), None);
}

#[tokio::test]
async fn read_tree_sorts_entries_by_name() {
    let cas = FakeCas::new();
    let id = cas.insert_file(b"x");
    let tree = cas.insert_tree(vec![
        file("b", &id),
        file("a", &id),
        file("C", &id),
        file("aa", &id),
    ]);
    let (names, pages) = names(&cas, &tree, 0).await;
    // Byte order: uppercase before lowercase, prefixes first.
    assert_eq!(names, vec!["C", "a", "aa", "b"]);
    assert_eq!(pages, 1);
}

#[tokio::test]
async fn read_tree_pages_through_every_entry_once() {
    let cas = FakeCas::new();
    let id = cas.insert_file(b"x");
    let entries: Vec<TreeEntry> = (0..10).rev().map(|i| file(&format!("f{i}"), &id)).collect();
    let tree = cas.insert_tree(entries);
    for page_size in [1, 3, 10, 11] {
        let (names, pages) = names(&cas, &tree, page_size).await;
        let expected: Vec<String> = (0..10).map(|i| format!("f{i}")).collect();
        assert_eq!(names, expected, "page_size {page_size}");
        assert_eq!(
            pages,
            10usize.div_ceil(page_size as usize).max(1),
            "page_size {page_size}"
        );
    }
}

#[tokio::test]
async fn read_tree_of_an_empty_tree_is_one_empty_page() {
    let cas = FakeCas::new();
    let tree = cas.insert_tree(vec![]);
    let page = cas.read_tree(&ws(), "", &tree, "", 5).await.unwrap();
    assert!(page.entries.is_empty());
    assert_eq!(page.next_page_token, None);
}

#[tokio::test]
async fn read_tree_errors() {
    let cas = FakeCas::new();
    let missing = TreeId::new(vec![0xff; 4]);
    let error = cas.read_tree(&ws(), "", &missing, "", 0).await.unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
    let tree = cas.insert_tree(vec![]);
    let error = cas
        .read_tree(&ws(), "", &tree, "not-a-token", 0)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::InvalidArgument);
}

#[tokio::test]
async fn trees_keep_every_entry_kind() {
    let cas = FakeCas::new();
    let file_id = cas.insert_file(b"hello");
    let symlink_id = cas.insert_symlink("hello.txt");
    let sub = cas.insert_tree(vec![]);
    let tree = cas.insert_tree(vec![
        TreeEntry {
            name: "exe".to_owned(),
            kind: TreeEntryKind::File {
                file_id: file_id.clone(),
                executable: true,
                size: Some(5),
            },
        },
        TreeEntry {
            name: "link".to_owned(),
            kind: TreeEntryKind::Symlink {
                symlink_id: symlink_id.clone(),
                target: None,
            },
        },
        TreeEntry {
            name: "sub".to_owned(),
            kind: TreeEntryKind::Tree {
                tree_id: sub.clone(),
            },
        },
    ]);
    let page = cas.read_tree(&ws(), "", &tree, "", 0).await.unwrap();
    assert_eq!(
        page.entries
            .iter()
            .map(|e| e.kind.clone())
            .collect::<Vec<_>>(),
        vec![
            TreeEntryKind::File {
                file_id,
                executable: true,
                size: Some(5)
            },
            TreeEntryKind::Symlink {
                symlink_id,
                target: None
            },
            TreeEntryKind::Tree { tree_id: sub },
        ]
    );
}

#[tokio::test]
async fn read_file_returns_the_requested_range() {
    let cas = FakeCas::new();
    let id = cas.insert_file(b"0123456789");
    let read = |offset, length| {
        let cas = &cas;
        let id = &id;
        async move { cas.read_file(&ws(), "f", id, offset, length).await.unwrap() }
    };
    assert_eq!(read(0, None).await, b"0123456789");
    assert_eq!(read(3, None).await, b"3456789");
    assert_eq!(read(3, Some(4)).await, b"3456");
    assert_eq!(read(8, Some(100)).await, b"89");
    assert_eq!(read(10, None).await, b"");
    assert_eq!(read(25, Some(3)).await, b"");
    assert_eq!(read(0, Some(0)).await, b"");
}

#[tokio::test]
async fn read_file_of_an_unknown_id_is_not_found() {
    let cas = FakeCas::new();
    let error = cas
        .read_file(&ws(), "f", &FileId::new(vec![1, 2, 3]), 0, None)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
}

#[tokio::test]
async fn write_file_returns_stable_content_ids() {
    let cas = FakeCas::new();
    let a1 = cas
        .write_file(&ws(), "a", Some(10), &mut &b"same bytes"[..])
        .await
        .unwrap();
    let a2 = cas
        .write_file(&ws(), "other/path", Some(10), &mut &b"same bytes"[..])
        .await
        .unwrap();
    let b = cas
        .write_file(&ws(), "a", Some(11), &mut &b"other bytes"[..])
        .await
        .unwrap();
    assert_eq!(a1, a2);
    assert_ne!(a1, b);
    assert_eq!(cas.insert_file(b"same bytes"), a1);
    assert_eq!(
        cas.read_file(&ws(), "a", &a1, 0, None).await.unwrap(),
        b"same bytes"
    );
}

#[tokio::test]
async fn write_file_refuses_content_that_differs_from_its_length() {
    let cas = FakeCas::new();
    for announced in [3, 5] {
        let error = cas
            .write_file(&ws(), "a", Some(announced), &mut &b"four"[..])
            .await
            .unwrap_err();
        assert_eq!(error.kind(), VfsErrorKind::InvalidArgument);
    }
}

#[tokio::test]
async fn write_file_accepts_more_than_one_chunk() {
    let cas = FakeCas::new();
    let big: Vec<u8> = (0..3 * 1024 * 1024 + 17).map(|i| (i % 251) as u8).collect();
    let id = cas
        .write_file(&ws(), "big", Some(big.len() as u64), &mut big.as_slice())
        .await
        .unwrap();
    assert_eq!(
        cas.stat_file(&ws(), "big", &id).await.unwrap(),
        big.len() as u64
    );
    assert_eq!(
        cas.read_file(&ws(), "big", &id, 0, None).await.unwrap(),
        big
    );
}

#[tokio::test]
async fn stat_file_returns_the_size() {
    let cas = FakeCas::new();
    let empty = cas.insert_file(b"");
    let five = cas.insert_file(b"12345");
    assert_eq!(cas.stat_file(&ws(), "e", &empty).await.unwrap(), 0);
    assert_eq!(cas.stat_file(&ws(), "f", &five).await.unwrap(), 5);
    let error = cas
        .stat_file(&ws(), "g", &FileId::new(vec![9]))
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
}

#[tokio::test]
async fn symlinks_round_trip_with_stable_ids() {
    let cas = FakeCas::new();
    let id = cas.write_symlink(&ws(), "l", "../target").await.unwrap();
    assert_eq!(
        cas.write_symlink(&ws(), "m", "../target").await.unwrap(),
        id
    );
    assert_ne!(
        cas.write_symlink(&ws(), "l", "elsewhere").await.unwrap(),
        id
    );
    assert_eq!(
        cas.read_symlink(&ws(), "l", &id).await.unwrap(),
        "../target"
    );
}

#[tokio::test]
async fn ids_of_different_kinds_never_collide() {
    let cas = FakeCas::new();
    let file = cas.insert_file(b"x");
    let symlink = cas.insert_symlink("x");
    let tree = cas.insert_tree(vec![]);
    assert_ne!(file.as_bytes(), symlink.as_bytes());
    assert_ne!(file.as_bytes(), tree.as_bytes());
    assert_ne!(symlink.as_bytes(), tree.as_bytes());
}

#[tokio::test]
async fn calls_are_counted_per_rpc() {
    let cas = FakeCas::new();
    let id = cas.insert_file(b"abc");
    let tree = cas.insert_tree(vec![file("f", &id)]);
    // Fixture inserts are not calls.
    assert_eq!(cas.calls().total(), 0);
    cas.read_tree(&ws(), "", &tree, "", 0).await.unwrap();
    cas.stat_file(&ws(), "f", &id).await.unwrap();
    cas.read_file(&ws(), "f", &id, 0, None).await.unwrap();
    cas.read_file(&ws(), "f", &id, 1, None).await.unwrap();
    let calls = cas.calls();
    assert_eq!(calls.read_tree, 1);
    assert_eq!(calls.stat_file, 1);
    assert_eq!(calls.read_file, 2);
    assert_eq!(calls.write_file, 0);
    assert_eq!(calls.total(), 4);
}

#[test]
fn ids_display_as_hex() {
    assert_eq!(FileId::new(vec![0x00, 0xab, 0x10]).to_string(), "00ab10");
    assert_eq!(TreeId::new(vec![]).to_string(), "");
}

#[tokio::test]
async fn every_call_is_logged_with_its_workspace_and_path() {
    let cas = FakeCas::new();
    let id = cas.insert_file(b"abc");
    let tree = cas.insert_tree(vec![file("f", &id)]);
    cas.hello().await.unwrap();
    cas.read_tree(&ws(), "src", &tree, "", 0).await.unwrap();
    cas.read_file(&ws(), "src/f", &id, 0, None).await.unwrap();
    // Failed calls are logged too.
    cas.stat_file(&ws(), "src/missing", &FileId::new(vec![1]))
        .await
        .unwrap_err();
    assert_eq!(
        cas.call_log(),
        vec![
            CallRecord {
                rpc: Rpc::Hello,
                workspace: None,
                repo_path: None,
            },
            CallRecord {
                rpc: Rpc::ReadTree,
                workspace: Some(ws()),
                repo_path: Some("src".to_owned()),
            },
            CallRecord {
                rpc: Rpc::ReadFile,
                workspace: Some(ws()),
                repo_path: Some("src/f".to_owned()),
            },
            CallRecord {
                rpc: Rpc::StatFile,
                workspace: Some(ws()),
                repo_path: Some("src/missing".to_owned()),
            },
        ]
    );
}

#[tokio::test]
async fn injected_errors_fail_one_rpc_until_cleared() {
    let cas = FakeCas::new();
    let id = cas.insert_file(b"abc");
    cas.inject_error(Rpc::ReadFile, VfsError::unavailable("jj-daemon is down"));
    let error = cas.read_file(&ws(), "f", &id, 0, None).await.unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::Unavailable);
    // Only that RPC fails, and it keeps failing.
    assert_eq!(cas.stat_file(&ws(), "f", &id).await.unwrap(), 3);
    assert!(cas.read_file(&ws(), "f", &id, 0, None).await.is_err());
    assert_eq!(cas.calls().read_file, 2);
    cas.clear_error(Rpc::ReadFile);
    assert_eq!(
        cas.read_file(&ws(), "f", &id, 0, None).await.unwrap(),
        b"abc"
    );
}

#[tokio::test]
async fn injected_errors_cover_writes_and_hello() {
    let cas = FakeCas::new();
    cas.inject_error(Rpc::WriteFile, VfsError::internal("disk full"));
    cas.inject_error(Rpc::Hello, VfsError::failed_precondition("major version 2"));
    assert_eq!(
        cas.write_file(&ws(), "a", Some(1), &mut &b"x"[..])
            .await
            .unwrap_err()
            .kind(),
        VfsErrorKind::Internal
    );
    assert_eq!(
        cas.hello().await.unwrap_err().kind(),
        VfsErrorKind::FailedPrecondition
    );
    // A failed write stores nothing.
    let error = cas
        .read_file(
            &ws(),
            "a",
            &FileId::new(b"f\0\0\0\0\0\0\0\0".to_vec()),
            0,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::NotFound);
}
