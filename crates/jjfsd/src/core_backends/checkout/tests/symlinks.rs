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

//! A symlink that is renamed while the checkout that published it still has the
//! kernel forget the old one. The kernel renames by what it has cached, so
//! nobody has looked the new node up, and its target is not in memory.

use std::path::Path;

use super::*;

/// A tree like that of [`Files::start`], with `.gitignore` and the symlinks
/// `names` to `target`, which do not say their target.
fn with_links(files: &Files, names: &[&str], target: &str) -> TreeId {
    let cas = files.cas();
    let link = |name: &&str| TreeEntry {
        name: (*name).to_owned(),
        kind: TreeEntryKind::Symlink {
            symlink_id: cas.insert_symlink(target),
            target: None,
        },
    };
    let dir = TreeEntry {
        name: "dir".to_owned(),
        kind: TreeEntryKind::Tree {
            tree_id: cas.insert_tree(vec![file(cas, "b", b"old b")]),
        },
    };
    let mut entries = vec![
        file(cas, ".gitignore", b"*.o\n"),
        file(cas, "a", b"old a"),
        dir,
    ];
    entries.extend(names.iter().map(link));
    cas.insert_tree(entries)
}

/// Makes the new symlink `s`, has a snapshot report it, and checks out the
/// commit of that snapshot. `s` is renamed to `to` between the publish and the
/// kernel's forget.
fn renamed_during_the_checkout(state_dir: &Path, to: &'static str) -> Arc<Files> {
    let files = Arc::new(Files::start(state_dir));
    files.symlink("s", "built");
    let generation = files.snapshot().unwrap().snapshot_gen;
    let root = with_links(&files, &["s"], "built");
    rename_when_published(&files, to);
    files.checkout(&root, Some(generation)).unwrap();
    files
}

fn rename_when_published(files: &Arc<Files>, to: &'static str) {
    let renamer = Arc::downgrade(files);
    let done = AtomicBool::new(false);
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "checkout:published" && !done.swap(true, Ordering::SeqCst) {
            renamer.upgrade().unwrap().rename("s", to);
        }
    })));
}

#[test]
fn a_symlink_renamed_during_a_checkout_is_in_the_next_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let files = renamed_during_the_checkout(dir.path(), "t");
    for _ in 0..2 {
        let outcome = files.snapshot().unwrap();
        let expected = map([("s", "(deleted)"), ("t", "-> built")]);
        assert_eq!(files.reported(&outcome), expected);
    }
}

/// The snapshot moves it into the overlay then, which needs the target too.
#[test]
fn one_renamed_to_an_ignored_name_is_kept_as_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let files = renamed_during_the_checkout(dir.path(), "t.o");
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([("s", "(deleted)")]));
    let ino = files.find("t.o");
    assert_eq!(
        files.f.workspace.readlink(&files.f.op, ino).wait().unwrap(),
        "built"
    );
}

/// The checkout gives a symlink of the tree another target, which jjfsd never
/// had.
#[test]
fn one_whose_target_the_checkout_changed_is_reported_with_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    files
        .checkout(&with_links(&files, &["s"], "one"), None)
        .unwrap();
    rename_when_published(&files, "t");
    files
        .checkout(&with_links(&files, &["s"], "two"), None)
        .unwrap();
    let outcome = files.snapshot().unwrap();
    let expected = map([("s", "(deleted)"), ("t", "-> two")]);
    assert_eq!(files.reported(&outcome), expected);
}

/// Has the tree of [`with_links`] with `s` checked out, and returns a tree
/// without `s` and the generation to keep. `s` is renamed to `t` after the
/// first round of the next checkout.
fn renamed_before_a_checkout_keeps_it(files: &Arc<Files>) -> (TreeId, u64) {
    files
        .checkout(&with_links(files, &["s"], "built"), None)
        .unwrap();
    let generation = files.overlay.current_generation();
    let next = with_links(files, &[], "built");
    let renamer = Arc::downgrade(files);
    let renamed = AtomicBool::new(false);
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "checkout:lacks" && !renamed.swap(true, Ordering::SeqCst) {
            renamer.upgrade().unwrap().rename("s", "t");
        }
    })));
    (next, generation)
}

/// The checkout keeps it, for which it needs the target at once.
#[test]
fn a_checkout_fetches_the_target_of_a_symlink_renamed_into_a_keep_path() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let (next, generation) = renamed_before_a_checkout_keeps_it(&files);

    let asked = files.cas().calls().read_symlink;
    files
        .checkout_with(&next, Some(generation), &["t"], &Kernel::default())
        .unwrap();
    assert_eq!(files.cas().calls().read_symlink, asked + 1);
    let ino = files.find("t");
    assert_eq!(
        files.f.workspace.readlink(&files.f.op, ino).wait().unwrap(),
        "built"
    );
}

#[test]
fn a_checkout_that_cannot_fetch_that_target_fails_until_it_can() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let (next, generation) = renamed_before_a_checkout_keeps_it(&files);
    let error = VfsError::unavailable("no jj-daemon");
    files.cas().inject_error(Rpc::ReadSymlink, error);

    let checkout = || files.checkout_with(&next, Some(generation), &["t"], &Kernel::default());
    let failed = checkout().unwrap_err();
    assert!(
        matches!(&failed, ControlFailure::Internal(text) if text.contains("no jj-daemon")),
        "{failed:?}"
    );
    files.cas().clear_error(Rpc::ReadSymlink);
    checkout().unwrap();
}

/// Left out, the commit of the snapshot would delete it. The failure does not
/// outlive its cause.
#[test]
fn a_snapshot_that_cannot_fetch_the_target_fails_until_it_can() {
    for to in ["t", "t.o"] {
        let dir = tempfile::tempdir().unwrap();
        let files = renamed_during_the_checkout(dir.path(), to);
        let error = VfsError::unavailable("no jj-daemon");
        files.cas().inject_error(Rpc::ReadSymlink, error);
        let failed = files.snapshot().unwrap_err();
        assert_eq!(failed.kind(), VfsErrorKind::Unavailable);
        assert!(failed.to_string().contains("no jj-daemon"), "{failed}");
        files.cas().clear_error(Rpc::ReadSymlink);
        files.snapshot().unwrap();
    }
}

/// Each fetch could wait for a deadline.
#[test]
fn a_jj_daemon_that_does_not_answer_is_asked_once() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let root = with_links(&files, &["s", "u"], "built");
    files.checkout(&root, None).unwrap();
    // Without a lookup, as above.
    files.rename("s", "t");
    files.rename("u", "v");
    let error = VfsError::unavailable("no jj-daemon");
    files.cas().inject_error(Rpc::ReadSymlink, error);
    let asked = files.cas().calls().read_symlink;
    files.snapshot().unwrap_err();
    assert_eq!(files.cas().calls().read_symlink, asked + 1);
}
