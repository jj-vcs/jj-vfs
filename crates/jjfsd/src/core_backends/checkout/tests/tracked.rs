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

//! What a checkout does to the mark that jj tracks an ignored path.

use super::*;
use crate::settings::Settings;

const RULES: &str = "*.env\n";
const V2: &str = "version\t2\n";
const V3: &str = "version\t3\n";

fn start(state_dir: &std::path::Path) -> Files {
    let files = Files::start_with(state_dir, |cas| {
        vec![file(cas, ".gitignore", RULES.as_bytes())]
    });
    files.overlay.apply_settings(&Settings::default());
    files
}

fn index(files: &Files) -> String {
    std::fs::read_to_string(files.overlay.state_dir().join("overlay/index")).unwrap()
}

/// Once the commit has the file, its tree says that it is tracked. A file that
/// comes to the path after a commit without it is ignored, also after a
/// restart.
#[test]
fn the_mark_goes_with_the_commit_of_the_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    files.rename("dir", "g.env");
    files.snapshot().unwrap();
    files.write("g.env/b", 0, b"NEW");
    let marked = index(&files);
    assert!(marked.starts_with(V3), "{marked:?}");
    assert!(marked.contains("\ntracked\tg.env/b\t"), "{marked:?}");
    let outcome = files.snapshot().unwrap();
    let cas = files.cas();
    let root = |entries: Vec<TreeEntry>| {
        let mut all = vec![file(cas, ".gitignore", RULES.as_bytes())];
        all.extend(entries);
        cas.insert_tree(all)
    };
    let tree_id = cas.insert_tree(vec![file(cas, "b", b"NEW b")]);
    let moved = TreeEntry {
        name: "g.env".to_owned(),
        kind: crate::cas::TreeEntryKind::Tree { tree_id },
    };
    let committed = root(vec![moved]);
    files
        .checkout(&committed, Some(outcome.snapshot_gen))
        .unwrap();
    assert!(files.snapshot().unwrap().entries.is_empty());
    assert_eq!(files.content("g.env/b"), "NEW b");
    // Nothing is marked, so that an older jjfsd can read it again.
    files.create("", "x.env", b"x");
    files.write("g.env/b", 0, b"two");
    files.snapshot().unwrap();
    let after = index(&files);
    assert!(after.starts_with(V2), "{after:?}");
    assert!(!after.contains("tracked"), "{after:?}");

    let outcome = files.snapshot().unwrap();
    files
        .checkout(&root(Vec::new()), Some(outcome.snapshot_gen))
        .unwrap();
    files.create("", "y.env", b"secret");
    drop(files);
    let files = start(dir.path());
    files.snapshot().unwrap();
    let classifier = files.overlay.classifier();
    for path in ["x.env", "y.env"] {
        assert!(
            classifier.is_ignored_node(files.find(path).into()),
            "{path}"
        );
    }
}

/// The user goes to another commit right after the restart, before any
/// snapshot. The edit stays a change on top of that.
#[test]
fn a_checkout_before_the_first_snapshot_keeps_the_mark() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    files.rename("dir", "g.env");
    files.snapshot().unwrap();
    files.write("g.env/b", 0, b"NEW");
    drop(files);
    let files = start(dir.path());
    let other = files.tree(&[(".gitignore", RULES), ("a", "other")], &[]);
    files.checkout(&other, Some(0)).unwrap();
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([("g.env/b", "NEW b")]));
}

/// The commit has the file, so the checkout itself takes the mark back: a kill
/// can come before the next snapshot.
#[test]
fn a_checkout_takes_the_mark_back() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    files.rename("dir", "g.env");
    let outcome = files.snapshot().unwrap();
    files.write("g.env/b", 0, b"NEW");
    assert!(index(&files).contains("\ntracked\tg.env/b\t"));
    // Without the edit, which stays on top.
    let other = files.tree(&[(".gitignore", RULES), ("a", "other")], &[]);
    files.checkout(&other, Some(outcome.snapshot_gen)).unwrap();
    drop(files);
    let files = start(dir.path());
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([]));
    assert_eq!(files.content("g.env/b"), "NEW b");
}

/// jj commits the edit while no jjfsd runs, so the first thing that the next
/// one does is to go to that commit. No snapshot reports the file any more.
/// The mark goes all the same, and with it version 3 of the index.
#[test]
fn the_mark_goes_when_the_commit_comes_before_any_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    files.rename("dir", "g.env");
    files.snapshot().unwrap();
    files.write("g.env/b", 0, b"NEW");
    drop(files);
    let files = start(dir.path());
    let cas = files.cas();
    let root = |entries: Vec<TreeEntry>| {
        let mut all = vec![file(cas, ".gitignore", RULES.as_bytes())];
        all.extend(entries);
        cas.insert_tree(all)
    };
    let tree_id = cas.insert_tree(vec![file(cas, "b", b"NEW b")]);
    let committed = root(vec![TreeEntry {
        name: "g.env".to_owned(),
        kind: crate::cas::TreeEntryKind::Tree { tree_id },
    }]);
    files.checkout(&committed, Some(0)).unwrap();
    let outcome = files.snapshot().unwrap();
    files
        .checkout(&committed, Some(outcome.snapshot_gen))
        .unwrap();
    files.snapshot().unwrap();
    files.snapshot().unwrap();
    let after = index(&files);
    assert!(!after.contains("tracked"), "{after:?}");
    assert!(!after.starts_with(V3), "{after:?}");

    // What comes to the path after a commit without it is ignored.
    let without = root(Vec::new());
    let outcome = files.snapshot().unwrap();
    files
        .checkout(&without, Some(outcome.snapshot_gen))
        .unwrap();
    files.create("", "s.env", b"secret");
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let made = ws.mkdir(op, InodeId::ROOT, OsStr::new("g.env"), 0o755);
    made.wait().unwrap();
    files.rename("s.env", "g.env/b");
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([]));
}
