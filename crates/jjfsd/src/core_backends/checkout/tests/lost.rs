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

//! A commit with a directory whose tree jj-daemon does not have any more, after
//! a start that found something there.

use super::start::mkdir;
use super::*;

const ROOT: &[(&str, &str)] = &[(".gitignore", "*.o\n"), ("a", "old a")];

/// The workspace after a start, with what `left` made in it before. The tree of
/// `dir` can't be read.
fn after(state_dir: &Path, left: impl FnOnce(&Files), error: VfsError) -> Files {
    let files = Files::start_with_rules(state_dir, "*.o\n");
    left(&files);
    files.snapshot().unwrap();
    drop(files);
    let files = Files::start_with_rules(state_dir, "*.o\n");
    files.cas().inject_error_at(Rpc::ReadTree, "dir", error);
    files
}

fn lost() -> VfsError {
    VfsError::data_loss("no such tree").with_errno(libc::EIO)
}

fn lost_dirs(state_dir: &Path) -> usize {
    let entries = std::fs::read_dir(state_dir).unwrap().map(Result::unwrap);
    let names = entries.map(|entry| entry.file_name().into_string().unwrap());
    names.filter(|name| name.starts_with("lost-")).count()
}

/// As `jj new` does it: a snapshot, then a checkout that wants no change.
#[test]
fn ignored_files_stay_when_the_user_leaves_a_commit_whose_tree_is_lost() {
    for (looked, dir) in [(false, &[][..]), (true, &[]), (false, &[("c", "c")])] {
        let state = tempfile::tempdir().unwrap();
        let ignored = |files: &Files| {
            files.create("dir", "x.o", b"x");
            mkdir(files, "dir", "sub");
            files.create("dir/sub", "y.o", b"y");
        };
        let files = after(state.path(), ignored, lost());
        if looked {
            let ws = &files.f.workspace;
            let flags = OpenFlags::new(libc::O_RDONLY);
            let opened = ws.opendir(&files.f.op, files.find("dir"), flags);
            opened.wait().map(drop).unwrap_err();
        }
        assert_eq!(files.reported(&files.snapshot().unwrap()), map([]));
        let root = files.tree(ROOT, dir);
        files.checkout(&root, None).unwrap();
        files.cas().clear_error(Rpc::ReadTree);
        assert_eq!(files.content("dir/x.o"), "x");
        assert_eq!(files.content("dir/sub/y.o"), "y");
        let in_dir = |name| files.is_there(files.find("dir"), name);
        assert!(!in_dir("b"), "it is of the old commit");
        assert_eq!(in_dir("c"), !dir.is_empty());
        assert_eq!(files.reported(&files.snapshot().unwrap()), map([]));
        assert_eq!(lost_dirs(state.path()), 0);
        drop(files);
        // Their records are still there.
        let files = Files::start_with_rules(state.path(), "*.o\n");
        assert_eq!(files.content("dir/x.o"), "x");
        assert_eq!(files.content("dir/sub/y.o"), "y");
    }
}

/// Nobody can tell what is an edit of a file in the lost tree, so the snapshot
/// goes without it, and none counts as one that has seen all. Whatever comes
/// before the checkout, no checkout takes the edit away: it wins over the file
/// of the next commit, and the snapshot of that has it.
#[test]
fn an_edit_in_a_lost_tree_is_a_change_of_the_next_commit() {
    for dir in [&[("b", "other b")][..], &[]] {
        for restarts in [false, true] {
            let state = tempfile::tempdir().unwrap();
            let edit = |files: &Files| files.write("dir/b", 0, b"NEW");
            let mut files = after(state.path(), edit, lost());
            let mut taken = files.snapshot().unwrap();
            if restarts {
                drop(files);
                files = after(state.path(), |_| (), lost());
            }
            for _ in 0..2 {
                taken = files.snapshot().unwrap();
                assert_eq!(files.reported(&taken), map([]));
                assert!(files.f.workspace.has_changes().unwrap());
                // A stop says that it leaves an unknown number behind.
                assert!(files.f.workspace.changes_left().unwrap().is_none());
            }
            let root = files.tree(ROOT, dir);
            files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
            files.cas().clear_error(Rpc::ReadTree);
            assert_eq!(files.content("dir/b"), "NEW b");
            let taken = files.snapshot().unwrap();
            assert_eq!(files.reported(&taken), map([("dir/b", "NEW b")]));
        }
    }
}

/// A store that is being repaired can say for a moment that a tree is lost.
#[test]
fn a_tree_that_is_lost_for_a_moment_is_asked_for_again() {
    let state = tempfile::tempdir().unwrap();
    let edit = |files: &Files| files.write("dir/b", 0, b"NEW");
    let files = after(state.path(), edit, lost());
    let taken = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            files.cas().clear_error(Rpc::ReadTree);
        });
        files.snapshot().unwrap()
    });
    assert_eq!(files.reported(&taken), map([("dir/b", "NEW b")]));
}

/// The one before was of another commit, and says nothing about this one.
#[test]
fn a_tree_of_the_next_commit_that_is_lost_for_a_moment_is_asked_for_again() {
    let state = tempfile::tempdir().unwrap();
    let edit = |files: &Files| files.write("dir/b", 0, b"NEW");
    let files = after(state.path(), edit, lost());
    assert_eq!(files.reported(&files.snapshot().unwrap()), map([]));
    // Its `dir` cannot be read either.
    let next = files.tree(ROOT, &[("b", "old b"), ("c", "c")]);
    files.checkout(&next, Some(0)).unwrap();
    let taken = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(500));
            files.cas().clear_error(Rpc::ReadTree);
        });
        files.snapshot().unwrap()
    });
    assert_eq!(files.reported(&taken), map([("dir/b", "NEW b")]));
}

/// Only the first snapshot pays for the second look.
#[test]
fn each_snapshot_says_what_it_leaves_out_and_only_one_waits() {
    let state = tempfile::tempdir().unwrap();
    let left = |files: &Files| {
        files.create("dir", "x.o", b"x");
        mkdir(files, "dir", "sub");
        files.create("dir/sub", "y.o", b"y");
    };
    let files = after(state.path(), left, lost());
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt().with_writer(log.reopen().unwrap());
    let subscriber = tracing::Dispatch::new(subscriber.finish());
    // See `a_checkout_is_not_done_while_the_kernel_refuses_and_ends_with_its_stream`.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    tracing::dispatcher::with_default(&subscriber, || {
        files.snapshot().unwrap();
        let start = Instant::now();
        files.snapshot().unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));
    });
    let logged = std::fs::read_to_string(log.path()).unwrap();
    let errors: Vec<_> = logged.lines().filter(|l| l.contains("ERROR")).collect();
    assert_eq!(errors.len(), 2, "{logged}");
    for error in errors {
        assert!(error.contains(r#"["dir"]"#), "{error}");
        assert!(error.contains("check out another commit"), "{error}");
    }
}

/// What can be read is in the snapshot as ever.
#[test]
fn a_lost_tree_hides_no_change_elsewhere() {
    let state = tempfile::tempdir().unwrap();
    let ignored = |files: &Files| files.create("dir", "x.o", b"x");
    let files = after(state.path(), ignored, lost());
    files.write("a", 0, b"NEW");
    let root = files.tree(ROOT, &[]);
    let failed = files.checkout(&root, None).unwrap_err();
    assert!(matches!(failed, ControlFailure::Dirty(_)), "{failed:?}");
    let taken = files.snapshot().unwrap();
    assert_eq!(files.reported(&taken), map([("a", "NEW a")]));
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    assert_eq!(files.content("a"), "old a");
    assert_eq!(files.content("dir/x.o"), "x");
}

/// It is back, say after a repair of the store: nothing has to be checked out.
#[test]
fn a_snapshot_reports_the_edit_once_the_tree_is_back() {
    let state = tempfile::tempdir().unwrap();
    let edit = |files: &Files| files.write("dir/b", 0, b"NEW");
    let files = after(state.path(), edit, lost());
    assert_eq!(files.reported(&files.snapshot().unwrap()), map([]));
    files.cas().clear_error(Rpc::ReadTree);
    std::thread::sleep(Duration::from_millis(1100));
    let taken = files.snapshot().unwrap();
    assert_eq!(files.reported(&taken), map([("dir/b", "NEW b")]));
}

/// The name can't have both, as at a start.
#[test]
fn what_was_left_is_set_aside_if_the_next_commit_has_a_file_there() {
    let state = tempfile::tempdir().unwrap();
    let ignored = |files: &Files| files.create("dir", "x.o", b"x");
    let files = after(state.path(), ignored, lost());
    let root = files.tree(&[ROOT, &[("dir", "a file")]].concat(), &[]);
    files.snapshot().unwrap();
    files.checkout(&root, None).unwrap();
    assert_eq!(files.content("dir"), "a file");
    assert_eq!(lost_dirs(state.path()), 1);
    assert!(!files.overlay.has_restored_pending());
}

/// Perhaps jj-daemon only restarts: then nothing is left out.
#[test]
fn a_tree_that_cannot_be_read_now_fails_the_snapshot_and_the_checkout() {
    let state = tempfile::tempdir().unwrap();
    let ignored = |files: &Files| files.create("dir", "x.o", b"x");
    let away = VfsError::unavailable("no jj-daemon");
    let files = after(state.path(), ignored, away);
    let failed = files.snapshot().unwrap_err();
    assert!(failed.to_string().contains("\"dir\""), "{failed}");
    let root = files.tree(ROOT, &[]);
    files.checkout(&root, None).unwrap_err();
    assert_eq!(files.content("a"), "old a");
}

/// A symlink has no bytes file, so its record is all there is of it until its
/// target is written to a file.
#[test]
fn an_ignored_symlink_that_cannot_be_set_aside_is_not_dropped() {
    use std::os::unix::fs::PermissionsExt as _;
    if rustix::process::geteuid().is_root() {
        eprintln!("skipping: root writes to a directory without write permission");
        return;
    }
    let state = tempfile::tempdir().unwrap();
    let ignored = |files: &Files| {
        let (ws, op) = (&files.f.workspace, &files.f.op);
        let (name, target) = (OsStr::new("l.o"), OsStr::new("TARGET-TEXT"));
        let made = ws.symlink(op, files.find("dir"), name, target);
        made.wait().unwrap();
    };
    let files = after(state.path(), ignored, lost());
    let root = files.tree(&[ROOT, &[("dir", "a file")]].concat(), &[]);
    files.snapshot().unwrap();
    let data = state.path().join("overlay/data");
    let writable = std::fs::metadata(&data).unwrap().permissions();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o555)).unwrap();
    let checked_out = files.checkout(&root, None);
    std::fs::set_permissions(&data, writable).unwrap();
    checked_out.unwrap();
    drop(files);
    // The next start finds it: here in a tree that has the directory.
    let files = Files::start_with_rules(state.path(), "*.o\n");
    assert_eq!(files.link_target("dir/l.o"), "TARGET-TEXT");
}
