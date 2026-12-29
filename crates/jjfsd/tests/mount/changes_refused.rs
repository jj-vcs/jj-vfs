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

//! A mount for reading only: every change is refused, jj-daemon hears of none
//! and cannot make one, and nothing is left behind anywhere.

use std::fs;
use std::fs::File;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jjfsd_proto::v1alpha::CheckoutDone;
use jjfsd_proto::v1alpha::CheckoutRequest;
use jjfsd_proto::v1alpha::ControlErrorCode;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::SnapshotRequest;
use jjfsd_proto::v1alpha::SnapshotResult;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToJjfsd;
use jjfsd_proto::v1alpha::control_from_jjfsd::Msg as FromJjfsd;

use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::contents;
use crate::subject::stop;

/// Tries every kind of change below `mount` that moves, makes and removes no
/// name.
pub fn attempts(mount: &Path) -> Vec<(&'static str, io::Result<()>)> {
    let at = |name: &str| mount.join(name);
    let open = |options: &mut fs::OpenOptions, name| options.open(at(name)).map(drop);
    vec![
        ("write", open(File::options().write(true), "a.txt")),
        (
            "read and write",
            open(File::options().read(true).write(true), "a.txt"),
        ),
        ("append", open(File::options().append(true), "a.txt")),
        (
            "truncating open",
            open(File::options().write(true).truncate(true), "a.txt"),
        ),
        (
            "chmod",
            fs::set_permissions(at("a.txt"), fs::Permissions::from_mode(0o755)),
        ),
        ("hard link", fs::hard_link(at("a.txt"), at("hard"))),
        (
            "set times",
            File::open(at("a.txt")).and_then(|file| file.set_modified(std::time::UNIX_EPOCH)),
        ),
        (
            "write into .jj",
            open(File::options().write(true), ".jj/working_copy/type"),
        ),
        ("create in .jj", File::create_new(at(".jj/new")).map(drop)),
    ]
}

/// Those that move, make or remove a name.
fn attempts_with_new_and_old_names(mount: &Path) -> Vec<(&'static str, io::Result<()>)> {
    let at = |name: &str| mount.join(name);
    vec![
        ("rename", fs::rename(at("a.txt"), at("b.txt"))),
        ("rename over", fs::rename(at("a.txt"), at("src/lib.rs"))),
        ("create", File::create_new(at("new")).map(drop)),
        ("create below", File::create_new(at("src/new")).map(drop)),
        ("unlink", fs::remove_file(at("a.txt"))),
        ("unlink a symlink", fs::remove_file(at("link"))),
        ("symlink", std::os::unix::fs::symlink("a.txt", at("soft"))),
        ("mkdir", fs::create_dir(at("dir"))),
        ("rmdir", fs::remove_dir(at("src/deep"))),
    ]
}

#[test]
fn every_change_is_refused_and_nothing_is_left_behind() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let mut state = None;
    let mut shown = None;
    // The second time in the state directory of the first.
    for start in ["first", "second"] {
        let jjfsd = place.start(Which::CoreVfs, &server);
        let read = |name: &str| fs::read(place.mount().join(name)).unwrap();
        let mut all = attempts(&place.mount());
        all.extend(attempts_with_new_and_old_names(&place.mount()));
        for (what, result) in all {
            let error = result.expect_err(what);
            assert_eq!(error.raw_os_error(), Some(libc::EROFS), "{start}: {what}");
        }
        assert_eq!(read("a.txt"), b"alpha", "{start}");
        let now: Vec<_> = contents(&place.mount())
            .into_iter()
            .map(|(path, (bytes, _))| (path, bytes))
            .collect();
        assert_eq!(*shown.get_or_insert_with(|| now.clone()), now, "{start}");
        stop(jjfsd);
        assert_eq!(fs::read_dir(place.mount()).unwrap().count(), 0, "{start}");
        // The second one shows the times of the first, and adds none.
        let now = contents(&place.state());
        assert_eq!(*state.get_or_insert_with(|| now.clone()), now, "{start}");
    }
    let state: Vec<_> = state.unwrap().into_keys().collect();
    assert_eq!(
        state,
        ["clean-times", "lock"].map(|name| place.state().join(name))
    );
    let fake = &server.daemon.fake;
    assert_eq!(fake.writes_started.load(Ordering::SeqCst), 0);
    let seen = fake.seen.lock().unwrap();
    assert!(
        !seen.iter().any(|call| call.starts_with("write")),
        "{seen:?}"
    );
}

/// Each answer is about the tree that is shown, however often jj-daemon asks
/// for another one.
#[test]
fn a_snapshot_finds_nothing_and_another_tree_is_refused() {
    if !can_mount() {
        return;
    }
    let tree = workspace_tree();
    let mut server = Server::new(&tree);
    let shown = tree.load(&server.daemon.fake);
    let other = Tree::new().file("other", "other").load(&server.daemon.fake);
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    // The first look at a file stores its time. After it nothing changes.
    assert_eq!(fs::read(place.mount().join("a.txt")).unwrap(), b"alpha");
    let before = contents(&place.state());

    let checkout = |root: &Vec<u8>, keep_entries_after_gen, keep_paths: &[&str]| {
        ToJjfsd::CheckoutRequest(CheckoutRequest {
            request_id: 7,
            root_tree_id: root.clone(),
            keep_entries_after_gen,
            keep_paths: keep_paths.iter().map(|path| (*path).to_owned()).collect(),
            ..Default::default()
        })
    };
    let snapshot = ToJjfsd::SnapshotRequest(SnapshotRequest {
        request_id: 7,
        workspace: None,
    });
    let nothing = FromJjfsd::SnapshotResult(SnapshotResult {
        request_id: 7,
        snapshot_gen: 0,
        entries: Vec::new(),
        base_root_tree_id: shown.clone(),
    });
    let done = FromJjfsd::CheckoutDone(CheckoutDone { request_id: 7 });
    let requests = [
        (snapshot.clone(), Some(&nothing)),
        (checkout(&shown, None, &[]), Some(&done)),
        (checkout(&shown, Some(0), &[]), Some(&done)),
        (checkout(&other, None, &[]), None),
        (snapshot.clone(), Some(&nothing)),
        (checkout(&other, Some(0), &[]), None),
        (checkout(&other, None, &["a.txt"]), None),
        (snapshot, Some(&nothing)),
    ];
    server.runtime.block_on(async {
        let mut session = server.daemon.next_session().await;
        let Some(FromJjfsd::Attach(attach)) = session.next().await.msg else {
            panic!("no attach");
        };
        assert_eq!(attach.root_tree_id, shown);
        // So jj-daemon never asks it to keep a file.
        assert!(attach.capabilities.is_empty(), "{attach:?}");
        for (request, expected) in requests {
            session.send(ControlFromDaemon {
                msg: Some(request.clone()),
                ..Default::default()
            });
            let answer = session.next().await.msg;
            if let Some(expected) = expected {
                assert_eq!(answer.as_ref(), Some(expected), "{request:?}");
                continue;
            }
            let Some(FromJjfsd::Error(error)) = answer else {
                panic!("{request:?} got {answer:?}");
            };
            assert_eq!(error.request_id, 7);
            // After `Dirty`, jj-daemon asks again every second.
            assert_eq!(error.code(), ControlErrorCode::Internal);
            assert!(error.message.contains("read-only"), "{}", error.message);
        }
        // Nor does it say anything on its own, like `WorkspaceDirty`.
        assert!(session.silent_for(Duration::from_millis(500)).await);
    });
    assert_eq!(fs::read(place.mount().join("a.txt")).unwrap(), b"alpha");
    assert!(!place.mount().join("other").exists());
    stop(jjfsd);
    assert_eq!(contents(&place.state()), before);
}
