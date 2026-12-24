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

//! A state directory is of one workspace. In another one, what it keeps would
//! show as changes of the files there, and the next snapshot would commit them.

use jjfsd::cas::WorkspaceRef;
use jjfsd::settling::NextStart;

use super::*;

/// What a start for `workspace` finds.
fn open(state: &Path, workspace: &WorkspaceRef, root: &TreeId) -> std::io::Result<Overlay> {
    let (signal, _receiver) = DirtySignal::new();
    let shows = NextStart::ShowsThem;
    Overlay::open_of(workspace, state, root.clone(), signal, shows)
}

/// Every file below `dir`, but for the directories themselves.
fn all_files(dir: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(next) = todo.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                todo.push(path);
            } else {
                found.insert(path.clone(), fs::read(&path).unwrap());
            }
        }
    }
    found
}

/// Both trees have `a.txt`, so nothing about the edit itself tells whose it is.
#[test]
fn an_edit_is_never_shown_in_another_workspace_and_stays_for_its_own() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let ours = WorkspaceRef::new("repo", "a");
    drop(open(state.path(), &ours, &root).unwrap());
    let target = Target::start(&cas, &root, state.path());
    target.write("a.txt", 0, b"OURS!");
    target.create("secret.o", b"ignored");
    drop(target);

    let other_tree = cas.insert_tree(vec![file("a.txt", cas.insert_file(b"theirs"))]);
    let before = all_files(state.path());
    for theirs in [
        WorkspaceRef::new("repo", "b"),
        WorkspaceRef::new("other", "a"),
        WorkspaceRef::new("rep", "oa"),
    ] {
        let refused = open(state.path(), &theirs, &other_tree).err();
        let refused = refused.expect("it was taken").to_string();
        for part in ["\"repo/a\"", &theirs.to_string(), "--state-dir"] {
            assert!(refused.contains(part), "{refused}");
        }
        assert_eq!(all_files(state.path()), before, "{theirs}");
    }

    // The commit of a workspace changes, and it is still the same one.
    drop(open(state.path(), &ours, &other_tree).unwrap());
    let target = Target::start(&cas, &other_tree, state.path());
    assert_eq!(target.read("a.txt").unwrap(), b"OURS!");
    assert_eq!(target.read("secret.o").unwrap(), b"ignored");
}

/// No jjfsd has noted the workspace before, so nobody can say whose it is.
#[test]
fn a_state_directory_of_nobody_is_that_of_the_first_who_starts() {
    for (cas, root, state) in left() {
        let shown = Target::start(&cas, &root, state.path()).show();
        let ours = WorkspaceRef::new("repo", "a");
        drop(open(state.path(), &ours, &root).unwrap());
        assert_eq!(same_in_both(&cas, &root, state.path()), shown);
        let theirs = WorkspaceRef::new("repo", "b");
        assert!(open(state.path(), &theirs, &root).is_err());
        drop(open(state.path(), &ours, &root).unwrap());
    }
}

/// Its changes go to `lost-*` at the next start, so they show in no workspace.
/// It keeps away from what another one marked all the same.
#[test]
fn the_default_jjfsd_marks_no_state_directory_and_respects_the_mark() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let open_default = |name: &str| {
        let (signal, _receiver) = DirtySignal::new();
        let (theirs, moves) = (WorkspaceRef::new("repo", name), NextStart::MovesThem);
        Overlay::open_of(&theirs, state.path(), root.clone(), signal, moves).map(drop)
    };
    open_default("a").unwrap();
    open_default("b").unwrap();
    drop(open(state.path(), &WorkspaceRef::new("repo", "a"), &root).unwrap());
    Target::start(&cas, &root, state.path()).write("a.txt", 0, b"OURS!");
    let before = all_files(state.path());
    assert!(open_default("b").is_err());
    assert_eq!(all_files(state.path()), before);
    open_default("a").unwrap();
}

/// Such a start may say that a newer jjfsd is needed, or that a disk is broken.
#[test]
fn a_start_that_fails_does_not_take_a_state_directory() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    Target::start(&cas, &root, state.path()).create("x.o", b"bytes");
    let index = state.path().join("overlay/index");
    let good = fs::read(&index).unwrap();
    fs::write(&index, "version\t99\n").unwrap();
    let before = all_files(state.path());
    assert!(open(state.path(), &WorkspaceRef::new("repo", "a"), &root).is_err());
    assert_eq!(all_files(state.path()), before);
    fs::write(&index, good).unwrap();
    drop(open(state.path(), &WorkspaceRef::new("repo", "b"), &root).unwrap());
}
