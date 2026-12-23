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

//! Files and symlinks of the tree that a rename brings to an ignored name. As
//! in a directory without jj, they leave the commit and stay on disk.

use super::*;
use crate::cas::SymlinkId;
use crate::fake_cas::CallRecord;

const RULES: &str = "*.log\n";

/// Also with the symlink `link` in the tree.
fn with_rules(state_dir: &Path) -> Files {
    let files = Files::start_with(state_dir, |cas| {
        let link = TreeEntry {
            name: "link".to_owned(),
            kind: TreeEntryKind::Symlink {
                symlink_id: SymlinkId::new(b"link".to_vec()),
                target: Some("a".to_owned()),
            },
        };
        vec![file(cas, ".gitignore", RULES.as_bytes()), link]
    });
    files.overlay.apply_settings(&Settings::default());
    files
}

fn read(files: &Files, path: &str) -> String {
    let (ws, op, ino) = (&files.f.workspace, &files.f.op, files.find(path));
    let fh = ws.open(op, ino, OpenFlags::new(libc::O_RDONLY)).unwrap().fh;
    let read = ws.read(op, ino, fh, 0, 99).wait().unwrap();
    ws.release(op, ino, fh).unwrap();
    String::from_utf8(read.to_vec()).unwrap()
}

fn paths(outcome: &SnapshotOutcome) -> Vec<&str> {
    outcome.entries.iter().map(|e| &*e.repo_path).collect()
}

#[test]
fn they_are_reported_as_deleted_and_stay() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_rules(dir.path());
    files.rename("a", "a.log");
    files.rename("link", "link.log");
    files.write("dir/b", 0, b"NEW");
    files.rename("dir/b", "dir/b.log");
    let gone = map([
        ("a", "(deleted)"),
        ("dir/b", "(deleted)"),
        ("link", "(deleted)"),
    ]);
    for _ in 0..2 {
        let outcome = files.snapshot().unwrap();
        assert_eq!(files.reported(&outcome), gone);
    }
    assert_eq!(read(&files, "a.log"), "old a");
    assert_eq!(read(&files, "dir/b.log"), "NEW b");
    // They are no changes any more, whatever is written.
    files.write("a.log", 0, b"NEW");
    drop(files);
    let files = with_rules(dir.path());
    files.snapshot().unwrap();
    assert_eq!(read(&files, "a.log"), "NEW a");
    assert_eq!(read(&files, "dir/b.log"), "NEW b");
    files.find("link.log");
    let classifier = files.overlay.classifier();
    for path in ["a.log", "dir/b.log", "link.log"] {
        assert!(
            classifier.is_ignored_node(files.find(path).into()),
            "{path}"
        );
    }
}

/// Without an answer the fetching ends, so that a jj-daemon that stands still
/// does not cost one deadline for each file.
#[test]
fn one_whose_content_cannot_be_read_stays_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_rules(dir.path());
    files.rename("a", "a.log");
    files.rename("dir/b", "dir/b.log");
    // So that a snapshot asks for no rules any more.
    files.create("", "other.log", b"ignored");
    files.create("dir", "other.log", b"ignored");
    let cas = &files.f.daemon.fake;
    cas.inject_error(Rpc::ReadFile, VfsError::unavailable("no jj-daemon"));
    let before = cas.calls().read_file;
    let outcome = files.snapshot().unwrap();
    assert_eq!(paths(&outcome), ["a", "a.log", "dir/b", "dir/b.log"]);
    assert_eq!(cas.calls().read_file - before, 1);
    cas.clear_error(Rpc::ReadFile);
    // jj has them now, so it goes on tracking them.
    let outcome = files.snapshot().unwrap();
    assert_eq!(paths(&outcome), ["a", "a.log", "dir/b", "dir/b.log"]);
    assert_eq!(read(&files, "a.log"), "old a");
}

/// Between the fetch and the next walk, which has to look again.
#[test]
fn a_write_while_the_content_is_fetched_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(with_rules(dir.path()));
    files.rename("a", "a.log");
    files.rename("dir/b", "dir/b.log");
    let (writer, done) = (Arc::downgrade(&files), AtomicBool::new(false));
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "snapshot:fetched" && !done.swap(true, Ordering::SeqCst) {
            let files = writer.upgrade().unwrap();
            files.write("a.log", 0, b"NEW");
            files.rename("dir/b.log", "dir/b");
        }
    })));
    let outcome = files.snapshot().unwrap();
    // `dir/b` is as in the tree, which jj sees by its id.
    let expected = map([("a", "(deleted)"), ("dir/b", "old b")]);
    assert_eq!(files.reported(&outcome), expected);
    assert_eq!(read(&files, "a.log"), "NEW a");
    assert_eq!(read(&files, "dir/b"), "old b");
}

/// jj-daemon answers, and does not have just this one.
fn not_there() -> VfsError {
    VfsError::data_loss("jj-daemon does not have it")
}

#[test]
fn one_content_that_is_not_there_does_not_keep_the_others_in_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_rules(dir.path());
    files.rename("a", "a.log");
    files.rename("dir/b", "dir/b.log");
    let cas = &files.f.daemon.fake;
    cas.inject_error_at(Rpc::ReadFile, "a", not_there());
    let outcome = files.snapshot().unwrap();
    assert_eq!(paths(&outcome), ["a", "a.log", "dir/b"]);
    assert_eq!(read(&files, "dir/b.log"), "old b");
}

/// With the directory `sub`, whose rules nobody has read when the file `out`
/// is made in it: jj-daemon does not answer then.
fn with_unread_rules(state_dir: &Path) -> Files {
    let files = Files::start_with(state_dir, |cas| {
        let rules = file(cas, ".gitignore", b"out\n");
        let sub = TreeEntry {
            name: "sub".to_owned(),
            kind: TreeEntryKind::Tree {
                tree_id: cas.insert_tree(vec![rules]),
            },
        };
        vec![file(cas, ".gitignore", RULES.as_bytes()), sub]
    });
    files.overlay.apply_settings(&Settings::default());
    // The rules of the root are here.
    files.create("", "other.log", b"ignored");
    files
}

fn make_in_doubt(files: &Files) {
    let cas = &files.f.daemon.fake;
    let error = VfsError::unavailable("no jj-daemon");
    cas.inject_error_at(Rpc::ReadFile, "sub/.gitignore", error);
    files.create("sub", "out", b"built");
    cas.clear_error(Rpc::ReadFile);
}

/// The other way round: a rule file that is not there.
#[test]
fn a_content_is_fetched_although_a_rule_file_is_not_there() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_unread_rules(dir.path());
    make_in_doubt(&files);
    files.rename("a", "a.log");
    let cas = &files.f.daemon.fake;
    cas.inject_error_at(Rpc::ReadFile, "sub/.gitignore", not_there());
    let outcome = files.snapshot().unwrap();
    assert_eq!(paths(&outcome), ["a", "sub/out"]);
}

/// Else what a build made would be in the commit. The file comes while the
/// snapshot fetches, so that its rules are asked for after the content.
#[test]
fn rules_are_fetched_although_a_content_is_not_there() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(with_unread_rules(dir.path()));
    files.rename("a", "a.log");
    let cas = &files.f.daemon.fake;
    cas.inject_error_at(Rpc::ReadFile, "a", not_there());
    let (builder, done) = (Arc::downgrade(&files), AtomicBool::new(false));
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        let files = builder.upgrade().unwrap();
        let calls = files.f.daemon.fake.call_log();
        let is_a = |call: &CallRecord| call.repo_path.as_deref() == Some("a");
        let asked = point == "snapshot:fetched" && calls.iter().any(is_a);
        if asked && !done.swap(true, Ordering::SeqCst) {
            make_in_doubt(&files);
        }
    })));
    let outcome = files.snapshot().unwrap();
    files.overlay.set_test_hook(None);
    let sub = files.find("sub/out").into();
    assert!(files.overlay.classifier().is_ignored_node(sub));
    assert_eq!(paths(&outcome), ["a", "a.log"]);
}

#[test]
fn nothing_more_is_fetched_once_jj_daemon_does_not_answer() {
    for kind in [VfsErrorKind::Unavailable, VfsErrorKind::DeadlineExceeded] {
        let dir = tempfile::tempdir().unwrap();
        let files = with_unread_rules(dir.path());
        make_in_doubt(&files);
        files.rename("a", "a.log");
        files.rename("dir/b", "dir/b.log");
        let cas = &files.f.daemon.fake;
        cas.inject_error(Rpc::ReadFile, VfsError::new(kind, "no answer"));
        let before = cas.calls().read_file;
        let outcome = files.snapshot().unwrap();
        let all = ["a", "a.log", "dir/b", "dir/b.log", "sub/out"];
        assert_eq!(paths(&outcome), all, "{kind:?}");
        assert_eq!(cas.calls().read_file - before, 1, "{kind:?}");
    }
}
