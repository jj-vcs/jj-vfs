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

//! A name of a hard link that is not ignored any more. A snapshot gives it a
//! file of its own, which is as safe as any other change.

use std::path::Path;
use std::time::SystemTime;

use super::super::super::workspace::AttrChanges;
use super::*;
use crate::settings::IgnoreFile;
use crate::settings::Settings;

fn excluding(rules: &str) -> Settings {
    let excludes = IgnoreFile {
        origin: "excludes".to_owned(),
        content: rules.as_bytes().to_vec(),
    };
    Settings {
        excludes: vec![excludes],
        ..Settings::default()
    }
}

/// What a name shows.
#[derive(Clone, Debug, PartialEq)]
struct Shown {
    content: String,
    mode: u16,
    links: u32,
    mtime: SystemTime,
}

const FILES: [&str; 3] = ["x.o", "dir/x.user", "dir/y.o"];

/// `x.o`, `dir/x.user` and `dir/y.o` are one file, `s.o` and `s.user` one
/// symlink. The rules ignore all of them, until they are `*.o` alone.
pub(super) fn linked(state_dir: &Path) -> Arc<Files> {
    let files = Arc::new(Files::start(state_dir));
    files.overlay.apply_settings(&excluding("*.o\n*.user\n"));
    files.create("", "x.o", b"built");
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let mode = AttrChanges {
        perm: Some(0o750),
        ..AttrChanges::default()
    };
    ws.setattr(op, files.find("x.o"), None, mode)
        .wait()
        .unwrap();
    files.symlink("s.o", "built");
    for (from, to) in [("x.o", "dir/x.user"), ("x.o", "dir/y.o"), ("s.o", "s.user")] {
        files.link(from, to);
    }
    assert_eq!(files.reported(&files.snapshot().unwrap()), map([]));
    files.overlay.apply_settings(&excluding("*.o\n"));
    files
}

fn start_again(state_dir: &Path) -> Arc<Files> {
    let files = Arc::new(Files::start(state_dir));
    files.overlay.apply_settings(&excluding("*.o\n"));
    files.f.workspace.restore_links();
    files
}

impl Files {
    fn shown(&self) -> [Shown; 3] {
        FILES.map(|path| {
            let ino = self.find(path);
            let attr = self.f.workspace.getattr(&self.f.op, ino);
            let attr = attr.wait().unwrap().attr;
            Shown {
                content: self.content(path),
                mode: attr.perm,
                links: attr.nlink,
                mtime: attr.mtime,
            }
        })
    }
}

pub(super) fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().map(Result::unwrap) {
        let (path, to) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&path, &to);
        } else {
            std::fs::copy(&path, &to).unwrap();
        }
    }
}

pub(super) const SPLIT: [(&str, &str); 2] = [("dir/x.user", "built"), ("s.user", "-> built")];

#[test]
fn a_link_that_is_not_ignored_any_more_is_there_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let files = linked(dir.path());
    let before = files.shown();
    let taken = files.snapshot().unwrap();
    assert_eq!(files.reported(&taken), map(SPLIT));
    let after = files.shown();
    let same = |one: &Shown| (one.content.clone(), one.mode, one.mtime);
    assert_eq!(after.each_ref().map(same), before.each_ref().map(same));
    assert_eq!(after.each_ref().map(|shown| shown.links), [2, 1, 2]);
    drop(files);

    let files = start_again(dir.path());
    let restarted = files.shown();
    assert_eq!(restarted, after);
    assert_eq!(files.link_target("s.user"), "built");
    assert_eq!(files.reported(&files.snapshot().unwrap()), map(SPLIT));
    files.write("dir/x.user", 0, b"OWN");
    files.write("x.o", 0, b"MANY");
    drop(files);

    let files = start_again(dir.path());
    let contents = FILES.map(|path| files.content(path));
    assert_eq!(contents, ["MANYt", "OWNlt", "MANYt"]);
    // The other names go, and take nothing with them.
    for (dir, name) in [("", "x.o"), ("dir", "y.o"), ("", "s.o")] {
        files.unlink(dir, name).unwrap();
    }
    drop(files);
    let files = start_again(dir.path());
    let expected = map([("dir/x.user", "OWNlt"), ("s.user", "-> built")]);
    assert_eq!(files.reported(&files.snapshot().unwrap()), expected);
}

/// Each copy of the state directory is what a kill leaves at that point.
#[test]
fn a_kill_during_the_split_of_a_link_loses_no_name() {
    let dir = tempfile::tempdir().unwrap();
    let files = linked(dir.path());
    let copies = tempfile::tempdir().unwrap();
    let (state, to) = (dir.path().to_owned(), copies.path().to_owned());
    let points = Arc::new(Mutex::new(Vec::new()));
    let seen = points.clone();
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point.starts_with("split:") {
            let mut seen = seen.lock().unwrap();
            copy_dir(&state, &to.join(seen.len().to_string()));
            seen.push(point.to_owned());
        }
    })));
    files.snapshot().unwrap();
    files.overlay.set_test_hook(None);
    let points = std::mem::take(&mut *points.lock().unwrap());
    let each = ["split:begin", "split:kept", "split:recorded", "split:done"];
    for point in each {
        assert!(points.iter().any(|seen| seen == point), "{points:?}");
    }
    for (n, point) in points.iter().enumerate() {
        let what = format!("{point}, number {n}");
        let files = start_again(&copies.path().join(n.to_string()));
        let shown = files.shown();
        for one in shown {
            assert_eq!((&*one.content, one.mode), ("built", 0o750), "{what}");
        }
        for name in ["s.o", "s.user"] {
            assert_eq!(files.link_target(name), "built", "{name}, {what}");
        }
        let taken = files.snapshot().unwrap();
        assert_eq!(files.reported(&taken), map(SPLIT), "{what}");
    }
}

#[test]
fn a_split_that_cannot_be_recorded_fails_the_snapshot_and_changes_nothing() {
    for pass in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let files = linked(dir.path());
        let before = files.shown();
        files.overlay.fail_index_appends_after(pass, 1);
        let error = files.snapshot().unwrap_err();
        assert_eq!(error.errno(), libc::ENOSPC, "{error}");
        let text = error.to_string();
        let names = ["dir/x.user", "s.user"];
        assert!(names.iter().any(|name| text.contains(name)), "{text}");
        let after = files.shown();
        for (before, after) in before.iter().zip(&after) {
            assert_eq!((&after.content, after.mode), (&before.content, before.mode));
        }
        if pass == 0 {
            // With the one that failed nothing else may be half done.
            assert!(files.f.workspace.has_changes().unwrap());
        }
        // There is room again.
        let taken = files.snapshot().unwrap();
        assert_eq!(files.reported(&taken), map(SPLIT));
        drop(files);
        let files = start_again(dir.path());
        assert_eq!(files.reported(&files.snapshot().unwrap()), map(SPLIT));
    }
}

/// Whatever the reason, the error says which name to remove, and then the
/// workspace goes on.
#[test]
fn a_link_whose_bytes_are_gone_blocks_snapshots_only_while_it_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let files = linked(dir.path());
    files.write("a", 0, b"NEW");
    let data = std::fs::read_dir(dir.path().join("overlay/data")).unwrap();
    for bytes in data.map(|entry| entry.unwrap().path()) {
        if std::fs::read(&bytes).unwrap() == b"built" {
            std::fs::remove_file(bytes).unwrap();
        }
    }
    for _ in 0..2 {
        let error = files.snapshot().unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "{error}");
        assert!(error.to_string().contains("dir/x.user"), "{error}");
    }
    files.unlink("dir", "x.user").unwrap();
    let taken = files.snapshot().unwrap();
    let expected = map([("a", "NEW a"), ("s.user", "-> built")]);
    assert_eq!(files.reported(&taken), expected);
}

/// The checkout of the snapshot that made the split.
#[test]
fn a_split_link_that_was_committed_is_no_change_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let files = linked(dir.path());
    let taken = files.snapshot().unwrap();
    let cas = files.cas();
    let link = TreeEntry {
        name: "s.user".to_owned(),
        kind: TreeEntryKind::Symlink {
            symlink_id: cas.insert_symlink("built"),
            target: None,
        },
    };
    let mut committed = file(cas, "x.user", b"built");
    if let TreeEntryKind::File { executable, .. } = &mut committed.kind {
        *executable = true;
    }
    let sub = TreeEntry {
        name: "dir".to_owned(),
        kind: TreeEntryKind::Tree {
            tree_id: cas.insert_tree(vec![file(cas, "b", b"old b"), committed]),
        },
    };
    let root = cas.insert_tree(vec![file(cas, "a", b"old a"), sub, link]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    assert_eq!(files.reported(&files.snapshot().unwrap()), map([]));
    files.wait_for_the_job();
    drop(files);
    // This one starts with the tree from before: whatever is reported has a
    // record that the checkout has left.
    let files = start_again(dir.path());
    assert_eq!(files.reported(&files.snapshot().unwrap()), map([]));
    assert!(!files.is_there(files.find("dir"), "x.user"));
    assert_eq!(files.content("x.o"), "built");
    assert_eq!(files.content("dir/y.o"), "built");
}

/// Before the snapshot that would split it, when it stays a link, and after the
/// commit, when it leaves that again as a file of its own.
#[test]
fn a_name_renamed_to_an_ignored_one_keeps_its_bytes() {
    for split in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = linked(dir.path());
        let mut expected = map([]);
        if split {
            let taken = files.snapshot().unwrap();
            let cas = files.cas();
            let entries = vec![file(cas, "b", b"old b"), file(cas, "x.user", b"built")];
            let tree = TreeEntry {
                name: "dir".to_owned(),
                kind: TreeEntryKind::Tree {
                    tree_id: cas.insert_tree(entries),
                },
            };
            let root = cas.insert_tree(vec![file(cas, "a", b"old a"), tree]);
            files.unlink("", "s.user").unwrap();
            files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
            expected = map([("dir/x.user", "(deleted)")]);
        } else {
            files.unlink("", "s.user").unwrap();
        }
        files.rename("dir/x.user", "dir/z.o");
        for _ in 0..2 {
            let taken = files.snapshot().unwrap();
            assert_eq!(files.reported(&taken), expected, "split: {split}");
        }
        files.write("x.o", 0, b"MANY");
        let check = |files: &Files, when: &str| {
            let own = if split { "built" } else { "MANYt" };
            for (path, bytes) in [("x.o", "MANYt"), ("dir/y.o", "MANYt"), ("dir/z.o", own)] {
                assert_eq!(files.content(path), bytes, "{path} {when}, split: {split}");
            }
        };
        check(&files, "at once");
        drop(files);
        check(&start_again(dir.path()), "after a kill");
    }
}

/// The kernel still takes the name for the other file then, and a write to it
/// would go there.
#[test]
fn a_snapshot_that_splits_a_link_fails_until_the_kernel_knows() {
    let dir = tempfile::tempdir().unwrap();
    let files = linked(dir.path());
    let kernel = Arc::new(Kernel::late(usize::MAX));
    let (workspace, overlay) = (files.f.workspace.clone(), files.overlay.clone());
    let control = WorkspaceControl::new(workspace, overlay, Box::new(kernel.clone()));
    let control = control.with_splits_that_take(Duration::from_millis(20));
    for name in SPLIT.map(|(name, _)| name) {
        files.find(name);
    }
    let mut own = None;
    // Also the second, which finds nothing to split.
    for _ in 0..2 {
        let failed = control.snapshot().unwrap_err();
        // One of the two is named.
        assert!(format!("{failed:?}").contains(".user: "), "{failed:?}");
        let ino = files.find("dir/x.user");
        assert_eq!(*own.get_or_insert(ino), ino, "it was split twice");
        kernel.told();
    }
    kernel.late.store(0, Ordering::SeqCst);
    let taken = control.snapshot().unwrap();
    assert_eq!(files.reported(&taken), map(SPLIT));
    assert_eq!(Some(files.find("dir/x.user")), own);
    assert_eq!(files.shown().map(|shown| shown.links), [2, 1, 2]);
    let name = format!("{}/x.user", files.find("dir"));
    assert!(kernel.told().contains(&name));

    // One that splits nothing does not wait for the kernel.
    kernel.late.store(usize::MAX, Ordering::SeqCst);
    control.snapshot().unwrap();
    assert_eq!(kernel.told(), Vec::<String>::new());
}
