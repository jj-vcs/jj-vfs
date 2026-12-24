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
//! Names that jj reserves, as programs make them.

use std::fs;
use std::process::Command;

use crate::checkouts::checkout;
use crate::fixture::workspace_tree;
use crate::grpc_common::Session;
use crate::naming::kill;
use crate::snapshots::attached;
use crate::snapshots::reported;
use crate::snapshots::snapshot;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::can_mount;
use crate::subject::stop_with;
use crate::writable::command;
use crate::writable::start;

/// `mv` gives something that jj has the name `.git`: it copies, as the rename
/// is refused. The copy is the only one, and it is there after a kill.
#[test]
fn mv_makes_a_repository_of_what_jj_has() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let at = |name: &str| place.mount().join(name);
    let main = fs::read(at("src/main.rs")).unwrap();
    fs::write(at("src/new"), "new").unwrap();
    let error = fs::rename(at("src"), at(".git")).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EXDEV));
    let mv = Command::new("mv").args([at("src"), at(".git")]).status();
    assert!(mv.unwrap().success());
    assert!(!at("src").exists());
    let check = || {
        assert_eq!(fs::read(at(".git/main.rs")).unwrap(), main);
        assert_eq!(fs::read(at(".git/new")).unwrap(), b"new");
    };
    check();
    kill(ours);
    let ours = start(&place, &server);
    check();
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

/// A program makes repositories in directories of the tree, which then move,
/// one of them into a new directory.
#[test]
fn a_moved_directory_takes_its_repository_along_and_no_snapshot_has_it() {
    if !can_mount() {
        return;
    }
    let base = workspace_tree();
    let mut server = Server::new(&base);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    let repositories = ["src/.git", "src/deep/.git", "src/deep/.jj"];
    for repository in repositories {
        fs::create_dir_all(at(repository).join("refs")).unwrap();
        fs::write(at(repository).join("HEAD"), repository).unwrap();
        fs::write(at(repository).join("refs/main"), repository).unwrap();
    }
    let check = |place: [&str; 3], when: &str| {
        for (repository, old) in place.into_iter().zip(repositories) {
            for name in ["HEAD", "refs/main"] {
                let bytes = fs::read_to_string(at(repository).join(name));
                assert_eq!(bytes.ok().as_deref(), Some(old), "{repository} {when}");
            }
        }
    };
    let take = |session: &mut Session, expected: &[&str]| {
        let result = snapshot(&server, session).unwrap();
        let reported = reported(&server, &result);
        assert_eq!(reported.keys().collect::<Vec<_>>(), expected);
        result
    };
    take(&mut session, &[]);
    fs::rename(at("src/deep"), at("src/below")).unwrap();
    let moved = ["src/.git", "src/below/.git", "src/below/.jj"];
    check(moved, "after a rename");
    take(&mut session, &["src/below", "src/deep"]);
    fs::create_dir(at("new")).unwrap();
    fs::rename(at("src"), at("new/src")).unwrap();
    let moved = ["new/src/.git", "new/src/below/.git", "new/src/below/.jj"];
    check(moved, "after another one");
    let result = take(
        &mut session,
        &["new/src", "new/src/below", "new/src/deep", "src"],
    );
    let root = base
        .without("src")
        .file("new/src/lib.rs", "lib")
        .file("new/src/below/x", "x")
        .load(&server.daemon.fake);
    let keep = Some(result.snapshot_gen);
    checkout(&server, &mut session, &root, keep, &[]).unwrap();
    check(moved, "after the checkout");
    kill(ours);
    let ours = start(&place, &server);
    check(moved, "after a kill");
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}

/// As above for what a commit has there: jj makes none, but other tools do.
#[test]
fn a_checkout_keeps_a_change_of_what_the_tree_has_at_a_reserved_name() {
    if !can_mount() {
        return;
    }
    let base = workspace_tree()
        .file("sub/.git/HEAD", "old head")
        .file("sub/.git/config", "config")
        .file("sub/x", "x");
    let mut server = Server::new(&base);
    let place = Place::new();
    let ours = start(&place, &server);
    let mut session = attached(&mut server);
    let at = |name: &str| place.mount().join(name);
    // The kernel has the pages of what the tree has.
    assert_eq!(fs::read(at("sub/.git/HEAD")).unwrap(), b"old head");
    fs::write(at("sub/.git/HEAD"), "new head").unwrap();
    // As git writes: another file takes the name.
    fs::write(at("sub/.git/config.lock"), "new config").unwrap();
    fs::rename(at("sub/.git/config.lock"), at("sub/.git/config")).unwrap();
    fs::write(at("sub/x"), "X").unwrap();
    let check = |when: &str| {
        for (name, bytes) in [("HEAD", "new head"), ("config", "new config")] {
            let now = fs::read_to_string(at("sub/.git").join(name));
            assert_eq!(now.ok().as_deref(), Some(bytes), "{name} {when}");
        }
    };
    let result = snapshot(&server, &mut session).unwrap();
    let names: Vec<_> = reported(&server, &result).into_keys().collect();
    assert_eq!(names, ["sub/x"]);
    let mut keep = Some(result.snapshot_gen);
    let committed = base.without("sub/x").file("sub/x", "X");
    let other = committed
        .clone()
        .without("sub/.git/HEAD")
        .file("sub/.git/HEAD", "another head");
    let without = committed.clone().without("sub");
    for (tree, when) in [
        (&committed, "after the commit"),
        (&other, "after another one"),
        (&without, "after one without it"),
        (&committed, "back"),
    ] {
        let root = tree.load(&server.daemon.fake);
        checkout(&server, &mut session, &root, keep, &[]).unwrap();
        check(when);
        // The others are strict: nothing here counts as a change.
        keep = None;
    }
    kill(ours);
    let ours = start(&place, &server);
    check("after a kill");
    stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);
}
