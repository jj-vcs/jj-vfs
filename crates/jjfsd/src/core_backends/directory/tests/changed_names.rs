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

//! The stored time of a directory while names in it change.

use super::super::super::inode_states::Node;
use super::super::super::snapshot::tests::Files;
use super::*;
use crate::settings::Settings;

fn start(state_dir: &std::path::Path) -> Files {
    let files = Files::start_with(state_dir, |cas| {
        let rules = TreeEntryKind::File {
            file_id: cas.insert_file(b"*.log\n"),
            executable: false,
            size: Some(6),
        };
        vec![TreeEntry {
            name: ".gitignore".to_owned(),
            kind: rules,
        }]
    });
    files.overlay.apply_settings(&Settings::default());
    files
}

fn state(files: &Files, ino: InodeId) -> Arc<DirectoryState> {
    match files.f.states.node(ino) {
        Some(Node::Directory(state)) => state,
        _ => panic!("not a directory"),
    }
}

fn look(files: &Files, ino: InodeId) -> SystemTime {
    let shown = files.f.workspace.getattr(&files.f.op, ino);
    wait(shown).unwrap().attr.mtime
}

/// So that a kill at any moment cannot leave the change with the old time.
#[test]
fn the_time_is_forgotten_before_a_change_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    let places = [ROOT, files.find("dir")];
    let trees = places.map(|ino| state(&files, ino).lock().unwrap().tree.clone().unwrap());
    // In memory, and what a restart after a kill would find.
    let stored = {
        let overlay = Arc::downgrade(&files.overlay);
        let state_dir = dir.path().to_owned();
        move || {
            let overlay = overlay.upgrade().unwrap();
            let count = |times: &CleanTimes| {
                let time =
                    |tree: &TreeDirectory| times.get_directory(&tree.origin_path, &tree.tree_id);
                trees.iter().filter_map(time).count()
            };
            let on_disk = CleanTimes::open_read_only(&state_dir);
            [count(overlay.clean_times()), count(&on_disk)]
        }
    };
    let changes: [(&str, usize, &dyn Fn()); 8] = [
        ("create:recorded", 1, &|| files.create("dir", "x.log", b"x")),
        ("create:recorded", 1, &|| files.create("dir", "y.log", b"y")),
        ("symlink:recorded", 1, &|| files.symlink("s.log", "a")),
        ("link:recorded", 1, &|| files.link("dir/x.log", "dir/z.log")),
        ("rename:recorded", 0, &|| files.rename("dir/x.log", "x.log")),
        ("rename:recorded", 1, &|| {
            files.exchange("dir/y.log", "dir/z.log");
        }),
        ("remove:listed", 1, &|| {
            files.unlink("dir", "z.log").unwrap()
        }),
        ("mkdir:recorded", 1, &|| {
            let (ws, op) = (&files.f.workspace, &files.f.op);
            ws.mkdir(op, ROOT, "d.log".as_ref(), 0o755).wait().unwrap();
        }),
    ];
    for (at, left, change) in changes {
        for ino in places {
            look(&files, ino);
        }
        assert_eq!(stored(), [2; 2], "before {at}");
        let seen = Arc::new(Mutex::new(None));
        let (stored_then, note) = (stored.clone(), seen.clone());
        files.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point == at {
                *note.lock().unwrap() = Some(stored_then());
            }
        })));
        change();
        files.overlay.set_test_hook(None);
        assert_eq!(*seen.lock().unwrap(), Some([left; 2]), "at {at}");
        assert_eq!(stored(), [left; 2], "after {at}");
    }
}

/// A look takes the time, a name changes, and only then the time is stored.
#[test]
fn a_time_from_before_a_change_is_not_kept_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    let ino = files.find("dir");
    let state = state(&files, ino);
    files.create("dir", "x.log", b"x");
    let (tree, before) = state.time_to_record().unwrap().unwrap();
    files.create("dir", "y.log", b"y");
    assert!(!state.time_recorded(&tree, before).unwrap());

    // Also while it changes: the core has not set the new time yet.
    let shown = look(&files, ino);
    let seen = Arc::new(Mutex::new(None));
    let (note, there, stored) = (seen.clone(), state.clone(), tree.clone());
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "create:recorded" {
            let to_store = there.time_to_record().unwrap();
            let is_kept = there.time_recorded(&stored, shown).unwrap();
            *note.lock().unwrap() = Some((to_store.is_some(), is_kept));
        }
    })));
    files.create("dir", "z.log", b"z");
    files.overlay.set_test_hook(None);
    assert_eq!(*seen.lock().unwrap(), Some((false, false)));

    // The new one is stored as ever.
    let shown = look(&files, ino);
    let times = files.overlay.clean_times();
    assert_eq!(times.get_directory("dir", &tree.tree_id), Some(shown));
}

/// The slow look ends when another one has stored a newer time.
#[test]
fn a_slow_look_does_not_lose_the_newer_time() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    let ino = files.find("dir");
    let state = state(&files, ino);
    let times = files.overlay.clean_times();
    files.create("dir", "x.log", b"x");
    // The slow look has taken the time.
    let (tree, old) = state.time_to_record().unwrap().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    files.create("dir", "y.log", b"y");
    let new = look(&files, ino);
    assert_ne!(old, new);
    assert_eq!(times.get_directory("dir", &tree.tree_id), Some(new));
    // It goes on, as in `record_time`.
    times.put_directory("dir", &tree.tree_id, old);
    if !state.time_recorded(&tree, old).unwrap() {
        times.forget("dir");
        state.time_forgotten().unwrap();
    }
    assert_eq!(look(&files, ino), new);
    assert_eq!(times.get_directory("dir", &tree.tree_id), Some(new));
}

/// The look has stored the old time, but has not noted that, when a name
/// changes.
#[test]
fn a_change_forgets_what_a_slow_look_has_stored() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    let ino = files.find("dir");
    let state = state(&files, ino);
    let times = files.overlay.clean_times();
    files.create("dir", "x.log", b"x");
    let (tree, old) = state.time_to_record().unwrap().unwrap();
    times.put_directory("dir", &tree.tree_id, old);
    let seen = Arc::new(Mutex::new(None));
    let (note, overlay, id) = (seen.clone(), Arc::downgrade(&files.overlay), tree.tree_id);
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "mkdir:recorded" {
            let stored = overlay
                .upgrade()
                .unwrap()
                .clean_times()
                .get_directory("dir", &id);
            *note.lock().unwrap() = Some(stored);
        }
    })));
    let (ws, op) = (&files.f.workspace, &files.f.op);
    ws.mkdir(op, ino, "y.log".as_ref(), 0o755).wait().unwrap();
    files.overlay.set_test_hook(None);
    assert_eq!(
        *seen.lock().unwrap(),
        Some(None),
        "a kill here keeps {old:?}"
    );
}

/// Creates the ignored file `name` in `dir` without a look at `dir`, which a
/// lookup of it would be, as `Files::create` does.
fn new_ignored(files: &Files, dir: InodeId, name: &str) {
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let flags = OpenFlags::new(libc::O_RDWR);
    let made = ws.create(op, dir, name.as_ref(), 0o644, flags);
    let (entry, fh) = made.wait().unwrap();
    ws.release(op, entry.attr.ino, fh).unwrap();
}

/// How many lines the file with the times has for the directory `dir`.
fn lines_of_dir(state_dir: &std::path::Path) -> usize {
    let text = std::fs::read_to_string(state_dir.join("clean-times")).unwrap();
    text.lines().filter(|l| l.starts_with("dir\t")).count()
}

#[test]
fn a_look_after_each_new_file_writes_one_time_and_each_file_forgets_it() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    let ino = files.find("dir");
    let tree_id = state(&files, ino)
        .lock()
        .unwrap()
        .tree
        .clone()
        .unwrap()
        .tree_id;
    let times = files.overlay.clean_times();
    look(&files, ino);
    for number in 0..5 {
        let before = lines_of_dir(dir.path());
        new_ignored(&files, ino, &format!("{number}.log"));
        assert_eq!(times.get_directory("dir", &tree_id), None, "{number}");
        assert_eq!(lines_of_dir(dir.path()), before + 1, "{number}");
        for again in [false, true] {
            let shown = look(&files, ino);
            let stored = times.get_directory("dir", &tree_id);
            assert_eq!(stored, Some(shown), "{number}, {again}");
            assert_eq!(lines_of_dir(dir.path()), before + 2, "{number}, {again}");
        }
    }
}

/// So that a build that creates many ignored files does not fill the file.
#[test]
fn without_a_look_only_the_first_new_file_writes_a_line() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    let ino = files.find("dir");
    look(&files, ino);
    let before = lines_of_dir(dir.path());
    for number in 0..20 {
        new_ignored(&files, ino, &format!("{number}.log"));
        assert_eq!(lines_of_dir(dir.path()), before + 1, "{number}");
    }
}
