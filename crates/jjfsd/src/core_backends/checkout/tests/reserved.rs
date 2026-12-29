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

//! Trees with something at a name that jj reserves. jj-daemon refuses a
//! snapshot with such a path, so no commit ever has a change there: what the
//! snapshot leaves out, the checkout has to leave alone.

use std::path::Path;

use super::*;
use crate::settings::Settings;

fn directory(cas: &FakeCas, name: &str, entries: Vec<TreeEntry>) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::Tree {
            tree_id: cas.insert_tree(entries),
        },
    }
}

/// The directory `name` with the file `x` and a repository, whose `HEAD` is
/// `head`.
fn with_repository(cas: &FakeCas, name: &str, head: &str) -> TreeEntry {
    let repository = |name| {
        let files = [("HEAD", head), ("config", "config"), ("same", "same")];
        let files = files.map(|(name, content)| file(cas, name, content.as_bytes()));
        let mut entries = Vec::from(files);
        entries.push(directory(cas, "refs", vec![file(cas, "main", b"main")]));
        directory(cas, name, entries)
    };
    let entries = vec![repository(".git"), repository(".jj"), file(cas, "x", b"x")];
    directory(cas, name, entries)
}

fn start(state_dir: &Path) -> Files {
    let files = Files::start_with(state_dir, |cas| {
        vec![with_repository(cas, "sub", "old head")]
    });
    files.overlay.classifier().ignore_reserved_names();
    files.overlay.apply_settings(&Settings::default());
    files
}

/// The first tree again, with other entries than `sub`.
fn tree_with(files: &Files, more: Vec<TreeEntry>) -> TreeId {
    let cas = files.cas();
    let mut entries = vec![file(cas, "a", b"old a")];
    entries.push(directory(cas, "dir", vec![file(cas, "b", b"old b")]));
    entries.extend(more);
    cas.insert_tree(entries)
}

const REPOSITORIES: [&str; 2] = ["sub/.git", "sub/.jj"];

/// Changes, removes and replaces what the tree has.
fn change_all(files: &Files) {
    for repository in REPOSITORIES {
        files.write(&format!("{repository}/HEAD"), 0, b"NEW");
        files.unlink(repository, "config").unwrap();
        files.unlink(repository, "same").unwrap();
        files.create(repository, "same", b"made again");
        let refs = format!("{repository}/refs");
        files.unlink(&refs, "main").unwrap();
        let (ws, op, dir) = (&files.f.workspace, &files.f.op, files.find(repository));
        let name = OsStr::new("refs");
        ws.rmdir(op, dir, name).wait().unwrap();
        ws.mkdir(op, dir, name, 0o755).wait().unwrap();
        files.create(&refs, "other", b"other");
    }
}

fn check_bytes(files: &Files, dir: &str, when: &str) {
    for name in [".git", ".jj"] {
        let repository = format!("{dir}/{name}");
        let content = |name| files.content(&format!("{repository}/{name}"));
        assert_eq!(content("HEAD"), "NEW head", "{repository} {when}");
        assert_eq!(content("same"), "made again", "{repository} {when}");
        assert_eq!(content("refs/other"), "other", "{repository} {when}");
    }
}

fn check_all(files: &Files, dir: &str, when: &str) {
    check_bytes(files, dir, when);
    for repository in [".git", ".jj"].map(|name| format!("{dir}/{name}")) {
        for (dir, name) in [("", "config"), ("/refs", "main")] {
            let there = files.is_there(files.find(&format!("{repository}{dir}")), name);
            assert!(!there, "{repository}{dir}/{name} is back {when}");
        }
    }
}

#[test]
fn a_change_of_what_the_tree_has_at_a_reserved_name_is_not_reported() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    change_all(&files);
    let control = WorkspaceControl::new(
        files.f.workspace.clone(),
        files.overlay.clone(),
        Box::new(Kernel::default()),
    );
    assert!(!control.has_dirty_entries());
    files.write("sub/x", 0, b"X");
    assert!(control.has_dirty_entries());
    let taken = files.snapshot().unwrap();
    assert_eq!(files.reported(&taken), map([("sub/x", "X")]));
    assert_eq!(files.pins(), 0);
}

#[test]
fn a_checkout_leaves_a_change_at_a_reserved_name() {
    for strict in [false, true] {
        for (new, what) in [
            (Some("old head"), "the same"),
            (Some("other head"), "another one"),
            (None, "none"),
        ] {
            let when = format!("with {what} in the new tree, strict: {strict}");
            let dir = tempfile::tempdir().unwrap();
            let files = start(dir.path());
            change_all(&files);
            let taken = files.snapshot().unwrap();
            let keep_after = (!strict).then_some(taken.snapshot_gen);
            let sub = new.map(|head| with_repository(files.cas(), "sub", head));
            let root = tree_with(&files, sub.into_iter().collect());
            files.checkout(&root, keep_after).unwrap();
            check_all(&files, "sub", &when);
            assert_eq!(files.is_there(files.find("sub"), "x"), new.is_some());
            let after = files.snapshot().unwrap();
            assert_eq!(files.reported(&after), map([]), "{when}");

            // And back.
            let sub = with_repository(files.cas(), "sub", "old head");
            let root = tree_with(&files, vec![sub]);
            let keep_after = (!strict).then_some(after.snapshot_gen);
            files.checkout(&root, keep_after).unwrap();
            check_all(&files, "sub", &format!("{when}, and back"));
            assert_eq!(files.content("sub/x"), "x");
        }
    }
}

/// But for the removals, which no kill leaves, wherever the file was.
#[test]
fn a_change_at_a_reserved_name_is_there_after_a_checkout_and_a_kill() {
    for strict in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = start(dir.path());
        change_all(&files);
        let taken = files.snapshot().unwrap();
        let sub = with_repository(files.cas(), "sub", "old head");
        let root = tree_with(&files, vec![sub]);
        let keep_after = (!strict).then_some(taken.snapshot_gen);
        files.checkout(&root, keep_after).unwrap();
        drop(files);
        let files = start(dir.path());
        let when = format!("after a kill, strict: {strict}");
        check_bytes(&files, "sub", &when);
        let taken = files.snapshot().unwrap();
        assert_eq!(files.reported(&taken), map([]));
        files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
        check_bytes(&files, "sub", &format!("{when}, and a checkout"));
    }
}

/// The tree that it is reported as has the repository as it was.
#[test]
fn a_moved_directory_brings_its_repository_along() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    change_all(&files);
    files.create("sub", "new", b"new");
    files.rename("sub", "moved");
    let taken = files.snapshot().unwrap();
    let expected = [
        ("sub", "(deleted)"),
        ("moved", "(tree)"),
        ("moved/new", "new"),
    ];
    assert_eq!(files.reported(&taken), map(expected));
    let moved = with_repository(files.cas(), "moved", "old head");
    let root = tree_with(&files, vec![moved]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    check_all(&files, "moved", "after the checkout");
    assert!(!files.is_there(InodeId::ROOT, "sub"));
}

#[test]
fn a_change_between_a_snapshot_and_its_checkout_stays_too() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    files.write("sub/x", 0, b"X");
    let taken = files.snapshot().unwrap();
    change_all(&files);
    let sub = with_repository(files.cas(), "sub", "other head");
    let root = tree_with(&files, vec![sub]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    check_all(&files, "sub", "after the checkout");
}

/// With its directory, which jj goes on tracking there: alone a file that jj
/// has cannot be renamed to a name below a `.git`.
#[test]
fn a_repository_that_moves_to_an_ignored_name_stays_whole() {
    let dir = tempfile::tempdir().unwrap();
    let excludes = crate::settings::IgnoreFile {
        origin: "excludes".to_owned(),
        content: b"*.log\n".to_vec(),
    };
    let settings = Settings {
        excludes: vec![excludes],
        ..Settings::default()
    };
    let files = start(dir.path());
    files.overlay.apply_settings(&settings);
    for repository in REPOSITORIES {
        files.write(&format!("{repository}/HEAD"), 0, b"NEW");
        files.create(repository, "index", b"index");
        files.content(&format!("{repository}/config"));
    }
    files.rename("sub", "sub.log");
    let check = |files: &Files, names: &[(&str, &str)], when: &str| {
        for (repository, (name, bytes)) in [".git", ".jj"]
            .into_iter()
            .flat_map(|repository| names.iter().map(move |name| (repository, name)))
        {
            let content = files.content(&format!("sub.log/{repository}/{name}"));
            assert_eq!(content, *bytes, "{repository}/{name} {when}");
        }
    };
    let own = [("HEAD", "NEW head"), ("index", "index")];
    let of_the_tree = [
        ("config", "config"),
        ("same", "same"),
        ("refs/main", "main"),
    ];
    let expected = map([("sub", "(deleted)"), ("sub.log", "(tree)")]);
    for _ in 0..2 {
        let taken = files.snapshot().unwrap();
        assert_eq!(files.reported(&taken), expected);
        check(&files, &own, "after a snapshot");
        check(&files, &of_the_tree, "after a snapshot");
    }
    let taken = files.snapshot().unwrap();
    let moved = with_repository(files.cas(), "sub.log", "old head");
    let root = tree_with(&files, vec![moved]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    check(&files, &own, "after the commit");
    check(&files, &of_the_tree, "after the commit");
    assert_eq!(files.content("sub.log/x"), "x");
    drop(files);
    // The fake serves the first tree again.
    let files = start(dir.path());
    files.overlay.apply_settings(&settings);
    check(&files, &own, "after a kill");
    files.snapshot().unwrap();
    check(&files, &own, "after a kill and a snapshot");
}
