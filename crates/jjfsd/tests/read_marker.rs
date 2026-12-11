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

//! The `.jj` marker: its contents, and that every write under it is `EPERM`.

mod read_support;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::OpenFlags;
use jjfsd::cas::WorkspaceRef;
use jjfsd::fake_cas::FakeCas;
use jjfsd::marker::MarkerConfig;
use jjfsd::marker::workspace_toml;
use read_support::Env;
use read_support::Node;
use read_support::walk;

fn config() -> MarkerConfig {
    MarkerConfig {
        daemon_socket: PathBuf::from("/run/user/1000/jj-daemon/daemon.sock"),
        workspace: WorkspaceRef::new("repo-1", "default"),
    }
}

fn env_with_marker() -> Env {
    Env::with_marker(Arc::new(FakeCas::new()), Some(config()))
}

#[test]
fn the_workspace_file_is_toml() {
    assert_eq!(
        workspace_toml(&WorkspaceRef::new("repo-1", "default")),
        "repository_id = \"repo-1\"\nworkspace_name = \"default\"\n"
    );
    assert_eq!(
        workspace_toml(&WorkspaceRef::new("a\"b", "c\\d")),
        "repository_id = \"a\\\"b\"\nworkspace_name = \"c\\\\d\"\n"
    );
}

#[test]
fn the_marker_holds_the_documented_files() {
    let env = env_with_marker();
    let root_id = env.cas.insert_tree(vec![]);
    let mut root = env.root(root_id);
    let ctx = env.context();
    let Some(NewChild::Directory(mut marker)) =
        root.lookup(&ctx, OsStr::new(".jj")).unwrap().new_child
    else {
        panic!(".jj is a directory");
    };
    let mut found = BTreeMap::new();
    walk(&mut *marker, &ctx, "", &mut found);
    let file = |text: &str| Node::File {
        content: text.as_bytes().to_vec(),
        size: text.len() as u64,
        perm: 0o444,
    };
    assert_eq!(
        found,
        BTreeMap::from([
            ("working_copy".to_owned(), Node::Dir),
            ("working_copy/type".to_owned(), file("jj_daemon")),
            (
                "working_copy/workspace".to_owned(),
                file(&workspace_toml(&config().workspace))
            ),
            (
                "daemon.sock".to_owned(),
                Node::Symlink("/run/user/1000/jj-daemon/daemon.sock".to_owned())
            ),
            ("repo".to_owned(), Node::Dir),
            ("repo/store".to_owned(), Node::Dir),
            ("repo/store/type".to_owned(), file("jj_daemon")),
        ])
    );
}

#[test]
fn every_write_under_the_marker_is_eperm() {
    let env = env_with_marker();
    let root_id = env.cas.insert_tree(vec![]);
    let mut root = env.root(root_id);
    let ctx = env.context();
    let Some(NewChild::Directory(mut marker)) =
        root.lookup(&ctx, OsStr::new(".jj")).unwrap().new_child
    else {
        panic!(".jj is a directory");
    };
    let ino = core_vfs_reimpl::types::INodeNo::new(999);
    let eperm = |result: Result<(), core_vfs_reimpl::error::VfsError>| {
        assert_eq!(result.unwrap_err().errno(), libc::EPERM);
    };
    eperm(
        marker
            .mknod(&ctx, "x".as_ref(), ino, FileType::RegularFile, 0o644, 0)
            .map(drop),
    );
    eperm(marker.mkdir(&ctx, "x".as_ref(), ino, 0o755).map(drop));
    eperm(
        marker
            .symlink(&ctx, "x".as_ref(), ino, "t".as_ref())
            .map(drop),
    );
    eperm(marker.remove_child(&ctx, "repo".as_ref()).map(drop));
    eperm(marker.add_child(&ctx, "x".as_ref(), ino, FileType::RegularFile));
    eperm(
        marker
            .setattr(&ctx, None, None, None, None, Some(0o777))
            .map(drop),
    );

    let Some(NewChild::Directory(mut working_copy)) = marker
        .lookup(&ctx, "working_copy".as_ref())
        .unwrap()
        .new_child
    else {
        panic!("working_copy is a directory");
    };
    eperm(working_copy.mkdir(&ctx, "x".as_ref(), ino, 0o755).map(drop));
    let Some(NewChild::File(mut type_file)) = working_copy
        .lookup(&ctx, "type".as_ref())
        .unwrap()
        .new_child
    else {
        panic!("type is a file");
    };
    eperm(type_file.write(&ctx, None, 0, b"x").map(drop));
    eperm(
        type_file
            .setattr(&ctx, None, Some(0), None, None, None, None)
            .map(drop),
    );
    eperm(type_file.open(&ctx, OpenFlags::new(libc::O_RDWR)).map(drop));
    eperm(
        type_file
            .open(&ctx, OpenFlags::new(libc::O_WRONLY))
            .map(drop),
    );
}

#[test]
fn the_marker_is_in_the_root_but_a_committed_dot_jj_is_ignored() {
    let env = env_with_marker();
    let (root_id, _) = read_support::fixture(&env.cas);
    // A committed entry named .jj is reserved and never shown.
    let impostor = env.cas.insert_file(b"impostor");
    let mut entries = vec![jjfsd::cas::TreeEntry {
        name: ".jj".to_owned(),
        kind: jjfsd::cas::TreeEntryKind::File {
            file_id: impostor,
            executable: false,
            size: Some(8),
        },
    }];
    entries.push(jjfsd::cas::TreeEntry {
        name: "rest".to_owned(),
        kind: jjfsd::cas::TreeEntryKind::Tree { tree_id: root_id },
    });
    let root_id = env.cas.insert_tree(entries);
    let mut root = env.root(root_id);
    let mut found = BTreeMap::new();
    walk(&mut root, &env.context(), "", &mut found);
    assert_eq!(found[".jj"], Node::Dir);
    assert_eq!(found[".jj/working_copy/type"], found_file("jj_daemon"));
    assert!(found.contains_key("rest/a.txt"));
    assert!(found.contains_key("rest/sub/deep/lnk"));
}

fn found_file(text: &str) -> Node {
    Node::File {
        content: text.as_bytes().to_vec(),
        size: text.len() as u64,
        perm: 0o444,
    }
}
