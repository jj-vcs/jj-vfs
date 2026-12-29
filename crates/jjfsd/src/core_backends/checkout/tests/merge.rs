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

//! What the protocol and the default jjfsd require of a checkout.

use std::ffi::OsString;
use std::path::Path;

use core_vfs::core_vfs::vfs_core::AttrResult;

use super::*;
use crate::settings::Settings;

impl Files {
    /// With the excludes of the user known: there are none.
    pub(super) fn start_with_rules(state_dir: &Path, rules: &str) -> Self {
        let files = Self::start_with(state_dir, |cas| {
            vec![file(cas, ".gitignore", rules.as_bytes())]
        });
        files.overlay.apply_settings(&Settings::default());
        files
    }

    fn attr(&self, ino: InodeId) -> AttrResult {
        let ws = &self.f.workspace;
        ws.getattr(&self.f.op, ino).wait().unwrap()
    }

    fn append(&self, path: &str, data: &str) {
        let length = self.content(path).len() as u64;
        self.write(path, length, data.as_bytes());
    }

    pub(super) fn link_target(&self, path: &str) -> OsString {
        let ino = self.find(path);
        let ws = &self.f.workspace;
        ws.readlink(&self.f.op, ino).wait().unwrap()
    }
}

/// jj has its bytes. After a kill the old tree is back until jj-daemon checks
/// out again, but the change must not be.
#[test]
fn a_change_that_a_checkout_removed_does_not_come_back_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("a", 0, b"NEW");
    files.write("dir/b", 0, b"NEW");
    files.create("dir", "made", b"made");
    files.create("", "top", b"made");
    let taken = files.snapshot().unwrap();
    let root = files.tree(&[("other", "other")], &[]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    drop(files);
    let files = Files::start(dir.path());
    assert_eq!(files.content("a"), "old a");
    assert_eq!(files.content("dir/b"), "old b");
    assert!(!files.is_there(InodeId::ROOT, "top"));
    assert!(!files.is_there(files.find("dir"), "made"));
    assert!(files.snapshot().unwrap().entries.is_empty());
}

/// It has a record in the index until a checkout applies the snapshot.
#[test]
fn a_file_that_was_ignored_once_does_not_come_back_after_a_checkout_removed_it() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "*.o\n");
    files.create("", "x.o", b"built");
    files.create("dir", "y.o", b"built");
    assert!(files.snapshot().unwrap().entries.is_empty());
    files.write(".gitignore", 0, b"*.p");
    let taken = files.snapshot().unwrap();
    let expected = map([
        (".gitignore", "*.p\n"),
        ("dir/y.o", "built"),
        ("x.o", "built"),
    ]);
    assert_eq!(files.reported(&taken), expected);
    let root = files.tree(&[("other", "other")], &[]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    drop(files);
    let files = Files::start_with_rules(dir.path(), "*.o\n");
    assert!(!files.is_there(InodeId::ROOT, "x.o"));
    assert!(!files.is_there(files.find("dir"), "y.o"));
}

/// jj-daemon was away for a moment. A checkout that has no other reason to
/// read the directory makes the next request ask again, at once.
#[test]
fn a_directory_whose_read_failed_is_read_again_after_a_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let same = files.snapshot().unwrap().base_root_tree_id;
    let sub = files.find("dir");
    let error = VfsError::unavailable("no jj-daemon");
    files.cas().inject_error_at(Rpc::ReadTree, "dir", error);
    let ws = &files.f.workspace;
    let look = || ws.lookup(&files.f.op, sub, OsStr::new("b")).wait();
    look().unwrap_err();
    files.cas().clear_error(Rpc::ReadTree);
    look().expect_err("the failure stands for a moment");
    let reads = files.cas().calls().read_tree;
    files.checkout(&same, None).unwrap();
    assert_eq!(files.cas().calls().read_tree, reads);
    assert!(matches!(look().unwrap(), LookupResult::Found(_)));
}

#[test]
fn the_ignore_rules_are_those_of_the_new_tree() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "*.o\n");
    files.create("", "one.o", b"built");
    assert!(files.snapshot().unwrap().entries.is_empty());
    let root = files.tree(
        &[(".gitignore", "*.p\n"), ("a", "old a")],
        &[("b", "old b")],
    );
    files.checkout(&root, None).unwrap();
    files.create("", "two.o", b"o");
    files.create("dir", "three.p", b"p");
    let after = files.snapshot().unwrap();
    // The one that was ignored is tracked from now on.
    let expected = map([("one.o", "built"), ("two.o", "o")]);
    assert_eq!(files.reported(&after), expected);
}

/// The first try to fetch it fails, and it still has to be there in the end.
#[test]
fn the_content_to_keep_is_asked_for_again() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let error = VfsError::unavailable("no jj-daemon");
    files.cas().inject_error(Rpc::ReadFile, error);
    let back = Arc::downgrade(&files);
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "checkout:lacks" {
            back.upgrade().unwrap().cas().clear_error(Rpc::ReadFile);
            std::thread::sleep(crate::content::FAILURE_HOLD);
        }
    })));
    let root = files.tree(&[("a", "old a")], &[]);
    let kernel = Kernel::default();
    files
        .checkout_with(&root, None, &["dir/b"], &kernel)
        .unwrap();
    assert_eq!(files.content("dir/b"), "old b");
}

/// jj trees have no empty directories, so only the user removes one.
#[test]
fn a_directory_that_was_emptied_stays_and_is_no_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.unlink("dir", "b").unwrap();
    let taken = files.snapshot().unwrap();
    let sub = files.find("dir");
    let root = files.tree(&[("a", "old a")], &[]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    assert_eq!(files.find("dir"), sub);
    assert!(!files.is_there(sub, "b"));
    let next = files.tree(&[("a", "next")], &[]);
    files.checkout(&next, None).unwrap();
    assert_eq!(files.find("dir"), sub);
    files.create("dir", "new", b"new");
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("dir/new", "new")]));
}

#[test]
fn an_unlink_after_the_snapshot_survives_the_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("a", 0, b"NEW");
    let taken = files.snapshot().unwrap();
    files.unlink("", "a").unwrap();
    let root = files.tree(&[("a", "NEW a")], &[("b", "old b")]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    assert!(!files.is_there(InodeId::ROOT, "a"));
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("a", "(deleted)")]));
}

#[test]
fn a_change_after_the_snapshot_wins_over_another_kind_in_the_new_tree() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let generation = files.snapshot().unwrap().snapshot_gen;
    files.write("a", 0, b"NEW");
    let inside = files.tree(&[("x", "x")], &[]);
    let root = files.cas().insert_tree(vec![TreeEntry {
        name: "a".to_owned(),
        kind: TreeEntryKind::Tree { tree_id: inside },
    }]);
    files.checkout(&root, Some(generation)).unwrap();
    assert_eq!(files.content("a"), "NEW a");
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("a", "NEW a")]));
}

#[test]
fn a_change_of_only_the_executable_bit_is_shown_and_told() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let a = files.find("a");
    assert_eq!(files.attr(a).attr.perm & 0o111, 0);
    for executable in [true, false] {
        let mut entry = file(files.cas(), "a", b"old a");
        if let TreeEntryKind::File { executable: it, .. } = &mut entry.kind {
            *it = executable;
        }
        let root = files.cas().insert_tree(vec![entry]);
        let kernel = Kernel::default();
        files.checkout_with(&root, None, &[], &kernel).unwrap();
        assert_eq!(files.attr(a).attr.perm & 0o111 != 0, executable);
        let told = kernel.told();
        let about = [format!("inode {a}"), format!("attributes {a}")];
        assert!(told.iter().any(|told| about.contains(told)), "{told:?}");
    }
}

/// `make` compares times.
#[test]
fn a_file_with_other_content_is_newer_and_one_with_the_same_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("a", 0, b"NEW");
    let a = files.find("a");
    let written = files.attr(a).attr.mtime;
    let taken = files.snapshot().unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let committed = files.tree(&[("a", "NEW a")], &[]);
    files
        .checkout(&committed, Some(taken.snapshot_gen))
        .unwrap();
    assert_eq!(files.attr(a).attr.mtime, written);
    let other = files.tree(&[("a", "other")], &[]);
    files.checkout(&other, None).unwrap();
    assert!(files.attr(a).attr.mtime > written);
}

/// The kernel has the pages, and they are right.
#[test]
fn a_file_that_is_committed_as_written_keeps_its_pages() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("a", 0, b"NEW");
    files.write("dir/b", 0, b"NEW");
    let (a, b) = (files.find("a"), files.find("dir/b"));
    let taken = files.snapshot().unwrap();
    let root = files.tree(&[("a", "NEW a")], &[("b", "of the tree")]);
    let kernel = Kernel::default();
    let keep = Some(taken.snapshot_gen);
    files.checkout_with(&root, keep, &[], &kernel).unwrap();
    let told = kernel.told();
    assert!(told.contains(&format!("attributes {a}")), "{told:?}");
    assert!(!told.contains(&format!("inode {a}")), "{told:?}");
    assert!(told.contains(&format!("inode {b}")), "{told:?}");
}

#[test]
fn a_checkout_reads_only_the_trees_that_it_needs() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let reads = || files.cas().calls().read_tree;
    let start = reads();
    // Nobody has looked at anything.
    let first = files.tree(&[("a", "one")], &[("b", "one")]);
    files.checkout(&first, None).unwrap();
    assert_eq!(reads(), start);
    // The root is read, `dir` is not.
    files.find("dir");
    let before = reads();
    let second = files.tree(&[("a", "two")], &[("b", "two")]);
    files.checkout(&second, None).unwrap();
    assert_eq!(reads(), before + 1);
    // Both are, and only the root is another one.
    files.find("dir/b");
    let before = reads();
    let third = files.tree(&[("a", "three")], &[("b", "two")]);
    files.checkout(&third, None).unwrap();
    assert_eq!(reads(), before + 1);
    assert_eq!(files.content("dir/b"), "two");
}

/// jj-daemon would never hear that the changes are in the commit.
#[test]
fn a_checkout_during_the_stop_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("a", 0, b"NEW");
    let taken = files.snapshot().unwrap();
    files.overlay.close_checkouts();
    let root = files.tree(&[("a", "NEW a")], &[]);
    let refused = files.checkout(&root, Some(taken.snapshot_gen)).unwrap_err();
    assert!(
        matches!(refused, ControlFailure::Internal(_)),
        "{refused:?}"
    );
    assert_eq!(files.overlay.root_tree_id(), taken.base_root_tree_id);
    assert!(files.f.workspace.has_changes().unwrap());
    assert_eq!(files.content("dir/b"), "old b");
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("a", "NEW a")]));
}

/// A checkout that began to change things and fails has no clean workspace
/// behind it, so the next snapshot looks at everything.
#[test]
fn a_checkout_that_fails_halfway_says_so_and_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let before = files.snapshot().unwrap().base_root_tree_id;
    files.overlay.fail_index_appends(2);
    let root = files.tree(&[("a", "old a")], &[]);
    let kernel = Kernel::default();
    files
        .checkout_with(&root, None, &["dir/b"], &kernel)
        .unwrap_err();
    assert_eq!(files.overlay.root_tree_id(), before);
    assert_eq!(files.content("dir/b"), "old b");
    files.append("dir/b", "!");
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("dir/b", "old b!")]));
}

/// With the bytes it has now, not those of the snapshot, and as the same inode.
#[test]
fn a_kept_file_has_what_was_written_last_and_an_open_file_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "b\n");
    files.write("dir/b", 0, b"NEW");
    let taken = files.snapshot().unwrap();
    files.write("dir/b", 0, b"TWO");
    let open = files.open("dir/b");
    let root = files.tree(&[(".gitignore", "b\n"), ("a", "old a")], &[]);
    let keep = Some(taken.snapshot_gen);
    for _again in 0..2 {
        let kernel = Kernel::default();
        files
            .checkout_with(&root, keep, &["dir/b"], &kernel)
            .unwrap();
        assert_eq!(files.find("dir/b"), open.0);
        assert_eq!(files.content("dir/b"), "TWO b");
        assert!(files.snapshot().unwrap().entries.is_empty());
    }
    files.write_open(open, "END").unwrap();
    assert_eq!(files.content("dir/b"), "END b");
    assert!(files.snapshot().unwrap().entries.is_empty());
    drop(files);
    let files = Files::start(dir.path());
    assert_eq!(files.content("dir/b"), "END b");
}

/// Never deleted, never hidden.
#[test]
fn a_kept_file_that_no_rule_ignores_is_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "*.o\n");
    let root = files.tree(&[(".gitignore", "*.o\n"), ("a", "old a")], &[]);
    let kernel = Kernel::default();
    files
        .checkout_with(&root, None, &["dir/b"], &kernel)
        .unwrap();
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("dir/b", "old b")]));
}

#[test]
fn a_path_to_keep_that_the_new_tree_has_is_as_in_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "b\n");
    let root = files.tree(&[(".gitignore", "b\n")], &[("b", "of the tree")]);
    let kernel = Kernel::default();
    files
        .checkout_with(&root, None, &["dir/b", "a"], &kernel)
        .unwrap();
    assert_eq!(files.content("dir/b"), "of the tree");
    assert_eq!(files.content("a"), "old a");
}

/// Nobody has read its target.
#[test]
fn a_kept_symlink_stays_one() {
    let dir = tempfile::tempdir().unwrap();
    let start = || {
        let files = Files::start_with(dir.path(), |cas| {
            let kind = TreeEntryKind::Symlink {
                symlink_id: cas.insert_symlink("a"),
                target: None,
            };
            vec![
                file(cas, ".gitignore", b"link\n"),
                TreeEntry {
                    name: "link".to_owned(),
                    kind,
                },
            ]
        });
        files.overlay.apply_settings(&Settings::default());
        files
    };
    let files = start();
    let root = files.tree(&[(".gitignore", "link\n"), ("a", "old a")], &[]);
    let kernel = Kernel::default();
    files
        .checkout_with(&root, None, &["link"], &kernel)
        .unwrap();
    assert_eq!(files.link_target("link"), "a");
    assert!(files.snapshot().unwrap().entries.is_empty());
    drop(files);
    assert_eq!(start().link_target("link"), "a");
}

/// As [`a_file_that_a_checkout_removed_can_still_be_opened`], below a directory
/// that goes with it.
#[test]
fn a_file_in_a_directory_that_a_checkout_removed_can_still_be_opened() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("dir/b", 0, b"NEW");
    let generation = files.snapshot().unwrap().snapshot_gen;
    let b = files.find("dir/b");
    let root = files.tree(&[("a", "old a")], &[]);
    files.checkout(&root, Some(generation)).unwrap();
    assert!(!files.is_there(InodeId::ROOT, "dir"));
    let flags = OpenFlags::new(libc::O_RDWR);
    let fh = files.f.workspace.open(&files.f.op, b, flags).unwrap().fh;
    assert_eq!(files.read_open((b, fh)).unwrap(), "NEW b");
}

/// A `.gitignore` that comes or goes, not only one that changes.
#[test]
fn a_checkout_brings_and_takes_ignore_rules() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "*.o\n");
    files.find("dir/b");
    let root = files.tree(
        &[("a", "old a")],
        &[("b", "old b"), (".gitignore", "*.p\n")],
    );
    files.checkout(&root, None).unwrap();
    files.create("", "one.o", b"o");
    files.create("dir", "two.p", b"p");
    let taken = files.snapshot().unwrap();
    assert_eq!(files.reported(&taken), map([("one.o", "o")]));
}

pub(super) fn lost(files: &Files) -> Vec<String> {
    let mut found = Vec::new();
    let mut open = vec![files.overlay.state_dir().to_owned()];
    while let Some(dir) = open.pop() {
        for entry in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                open.push(path);
            } else if !path.to_string_lossy().contains("/lost-") {
                // In use.
            } else if path.to_string_lossy().contains("-symlink-") {
                let target = std::fs::read_to_string(path).unwrap();
                found.push(format!("-> {target}"));
            } else {
                found.push(std::fs::read_to_string(path).unwrap_or_default());
            }
        }
    }
    found
}

/// Its bytes are the user's, and nobody else has them.
#[test]
fn an_ignored_file_that_the_new_tree_tracks_stays_as_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "*.o\n");
    files.create("", "one.o", b"mine");
    let ino = files.find("one.o");
    let rules = (".gitignore", "*.o\n");
    let root = files.tree(&[rules, ("one.o", "of the tree")], &[]);
    files.checkout(&root, None).unwrap();
    assert_eq!(files.content("one.o"), "mine");
    assert_eq!(files.find("one.o"), ino);
    assert!(files.f.workspace.has_changes().unwrap());
    // A checkout without a snapshot before it must not take it for clean.
    let next = files.tree(&[rules, ("one.o", "another")], &[]);
    let refused = files.checkout(&next, None).unwrap_err();
    assert!(matches!(refused, ControlFailure::Dirty(_)), "{refused:?}");
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("one.o", "mine")]));
}

/// The tree wins, and the ignored file is moved aside.
#[test]
fn an_ignored_file_where_the_new_tree_has_a_directory_is_not_lost() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "one\n");
    files.create("", "one", b"mine");
    let inside = files.tree(&[("x", "x")], &[]);
    let root = files.cas().insert_tree(vec![TreeEntry {
        name: "one".to_owned(),
        kind: TreeEntryKind::Tree { tree_id: inside },
    }]);
    files.checkout(&root, None).unwrap();
    assert_eq!(files.content("one/x"), "x");
    assert!(files.snapshot().unwrap().entries.is_empty());
    let kept = |files: &Files| lost(files).iter().any(|bytes| bytes == "mine");
    assert!(kept(&files), "{:?}", lost(&files));
}

/// An inode that nobody uses may leave the store. It is made again from what
/// the tree has now.
#[test]
fn an_inode_that_is_made_again_after_a_checkout_is_of_the_new_tree() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let old = files.find("a");
    files.find("dir/b");
    let root = files.tree(&[("a", "other")], &[("b", "other b")]);
    files.checkout(&root, None).unwrap();
    drop(files.f.store.remove_inode(old).unwrap());
    drop(files.f.store.remove_inode(files.find("dir/b")).unwrap());
    assert_eq!(files.content("a"), "other");
    assert_eq!(files.content("dir/b"), "other b");
}

/// The checkout of the commit without them comes after the snapshot.
#[test]
fn a_file_renamed_to_an_ignored_name_stays_after_the_checkout_and_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "*.log\n");
    files.rename("a", "a.log");
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([("a", "(deleted)")]));
    let root = files.tree(&[(".gitignore", "*.log\n")], &[("b", "old b")]);
    files.checkout(&root, Some(outcome.snapshot_gen)).unwrap();
    assert_eq!(files.content("a.log"), "old a");
    assert!(files.snapshot().unwrap().entries.is_empty());
    drop(files);
    let files = Files::start_with_rules(dir.path(), "*.log\n");
    assert_eq!(files.content("a.log"), "old a");
    let ino = files.find("a.log").into();
    assert!(files.overlay.classifier().is_ignored_node(ino));
}

/// Without a generation to keep, a checkout refuses any change.
#[test]
fn a_strict_checkout_refuses_a_file_renamed_to_an_ignored_name() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with_rules(dir.path(), "*.log\n");
    files.rename("a", "a.log");
    let root = files.tree(&[(".gitignore", "*.log\n")], &[("b", "old b")]);
    let refused = files.checkout(&root, None);
    assert!(
        matches!(refused, Err(ControlFailure::Dirty(_))),
        "{refused:?}"
    );
    assert_eq!(files.content("a.log"), "old a");
}
