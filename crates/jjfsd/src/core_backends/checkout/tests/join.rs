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

//! Checkouts, renames, and inodes that leave memory.

use std::collections::BTreeMap;
use std::path::Path;

use core_vfs::core_vfs::types::FileType;

use super::super::super::directory::DIRECTORY_HANDLE;
use super::merge::lost;
use super::*;
use crate::settings::Settings;

type Content = BTreeMap<String, String>;

impl Files {
    fn is_in_memory(&self, ino: InodeId) -> bool {
        self.f.states.is_in_store(ino)
    }

    /// Every file and symlink below the directory `path`, with its content.
    fn all(&self, path: &str) -> Content {
        let dir = match path {
            "" => InodeId::ROOT,
            path => self.find(path),
        };
        let ws = &self.f.workspace;
        let listed = ws.readdir(&self.f.op, dir, DIRECTORY_HANDLE, 0, 1000);
        let mut all = Content::new();
        for entry in listed.wait().unwrap() {
            let name = entry.name.to_str().unwrap();
            let below = match path {
                "" => name.to_owned(),
                path => format!("{path}/{name}"),
            };
            match entry.kind {
                _ if [".", "..", ".jj"].contains(&name) => {}
                FileType::Directory => all.extend(self.all(&below)),
                FileType::Symlink => {
                    let target = self.link_target(&below);
                    all.insert(below, format!("-> {}", target.display()));
                }
                _ => {
                    let content = self.content(&below);
                    all.insert(below, content);
                }
            }
        }
        all
    }

    /// What is there after a kill.
    fn started_again(self: Arc<Self>, state_dir: &Path) -> Self {
        self.overlay.set_test_hook(None);
        drop(self);
        let files = Self::start(state_dir);
        // Until the excludes of the user are here, what no tree has is in
        // doubt.
        files.overlay.apply_settings(&Settings::default());
        files
    }

    /// Calls `then` once, at the test point `at`.
    fn once_at(self: &Arc<Self>, at: &'static str, then: impl Fn(&Self) + Send + Sync + 'static) {
        let (files, done) = (Arc::downgrade(self), AtomicBool::new(false));
        self.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point == at && !done.swap(true, Ordering::SeqCst) {
                then(&files.upgrade().unwrap());
            }
        })));
    }
}

#[test]
fn the_bytes_of_a_removed_file_go_with_a_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    for path in ["a", "dir/b"] {
        files.write(path, 0, b"NEW");
    }
    let taken = files.snapshot().unwrap();
    let (a, b) = (files.find("a"), files.open("dir/b"));
    files.forget(a);
    files.forget(b.0);
    assert_eq!(files.bytes_files(), 2);
    let root = files.tree(&[("other", "other")], &[]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    files.wait_for_the_job();
    assert!(!files.is_in_memory(a));
    // As long as somebody has it open.
    assert_eq!(files.bytes_files(), 1);
    assert_eq!(files.read_open(b).unwrap(), "NEW b");
    let ws = &files.f.workspace;
    ws.release(&files.f.op, b.0, b.1).unwrap();
    files.wait_for_the_job();
    assert_eq!(files.bytes_files(), 0);
}

/// A directory with other names than before stays: it shows a new `mtime` with
/// the old `atime`, which nothing else has.
#[test]
fn what_a_checkout_brought_leaves_memory() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let inodes = ["a", "dir/b", "dir"].map(|path| files.find(path));
    let root = files.tree(&[("a", "other a")], &[("b", "other b")]);
    files.checkout(&root, None).unwrap();
    let expected = [("a", "other a"), ("dir/b", "other b")];
    assert_eq!(files.all(""), map(expected));
    for path in ["a", "dir/b"] {
        let ino = files.find(path);
        files.f.workspace.getattr(&files.f.op, ino).wait().unwrap();
        files.forget(ino);
    }
    files.forget(inodes[2]);
    assert_eq!(inodes.map(|ino| files.is_in_memory(ino)), [false; 3]);
    assert_eq!(files.all(""), map(expected));
}

/// The kernel may still know a directory that a checkout has removed.
#[test]
fn nothing_can_be_made_in_a_directory_that_a_checkout_removed() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let (sub, b) = (files.find("dir"), files.find("dir/b"));
    let root = files.tree(&[("a", "old a")], &[]);
    files.checkout(&root, None).unwrap();
    assert!(!files.is_there(InodeId::ROOT, "dir"));
    let flags = OpenFlags::new(libc::O_RDWR);
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let made = ws.create(op, sub, OsStr::new("new"), 0o644, flags);
    let error = made.wait().map(|_| ()).unwrap_err();
    assert_eq!(error.errno(), libc::ENOENT, "{error}");
    let made = ws.mkdir(op, sub, OsStr::new("new"), 0o755);
    let error = made.wait().map(|_| ()).unwrap_err();
    assert_eq!(error.errno(), libc::ENOENT, "{error}");
    // They go with the last use.
    assert!(files.is_in_memory(sub) && files.is_in_memory(b));
    files.forget(b);
    files.forget(sub);
    assert!(!files.is_in_memory(sub) && !files.is_in_memory(b));
    assert!(files.snapshot().unwrap().entries.is_empty());
}

/// What was renamed while a checkout fetches, or between the snapshot and its
/// checkout, is a change that no snapshot has seen. The tree brings the old
/// name back only if that is not part of the change.
#[test]
fn a_rename_that_no_snapshot_has_seen_survives_the_checkout() {
    let cases: [(&str, &str, Content); 5] = [
        (
            "a",
            "dir/moved",
            map([
                ("dir/b", "NEW b"),
                ("dir/moved", "NEW a"),
                ("link", "-> a"),
                ("made", "made"),
            ]),
        ),
        (
            "made",
            "a",
            map([("a", "made"), ("dir/b", "NEW b"), ("link", "-> a")]),
        ),
        (
            "made",
            "dir/made",
            map([
                ("a", "NEW a"),
                ("dir/b", "NEW b"),
                ("dir/made", "made"),
                ("link", "-> a"),
            ]),
        ),
        (
            "link",
            "dir/link",
            map([
                ("a", "NEW a"),
                ("dir/b", "NEW b"),
                ("dir/link", "-> a"),
                ("made", "made"),
            ]),
        ),
        (
            "dir",
            "moved",
            map([
                ("a", "NEW a"),
                ("link", "-> a"),
                ("made", "made"),
                ("moved/b", "NEW b"),
            ]),
        ),
    ];
    for during in [false, true] {
        for (from, to, expected) in &cases {
            let what = format!("{from} to {to}, during the checkout: {during}");
            let dir = tempfile::tempdir().unwrap();
            let files = Arc::new(Files::start(dir.path()));
            files.write("a", 0, b"NEW");
            files.write("dir/b", 0, b"NEW");
            files.create("", "made", b"made");
            files.symlink("link", "a");
            let taken = files.snapshot().unwrap();
            let link = TreeEntry {
                name: "link".to_owned(),
                kind: TreeEntryKind::Symlink {
                    symlink_id: files.cas().insert_symlink("a"),
                    target: None,
                },
            };
            let tree_id = (files.cas()).insert_tree(vec![file(files.cas(), "b", b"NEW b")]);
            let sub = TreeEntry {
                name: "dir".to_owned(),
                kind: TreeEntryKind::Tree { tree_id },
            };
            // The commit of the snapshot.
            let root = files.cas().insert_tree(vec![
                file(files.cas(), "a", b"NEW a"),
                sub,
                link,
                file(files.cas(), "made", b"made"),
            ]);
            if during {
                let (from, to) = (*from, *to);
                files.once_at("checkout:lacks", move |files| files.rename(from, to));
            } else {
                files.rename(from, to);
            }
            let keep = Some(taken.snapshot_gen);
            files.checkout(&root, keep).unwrap();
            assert_eq!(&files.all(""), expected, "{what}");
            assert!(files.f.workspace.has_changes().unwrap(), "{what}");
            let after = files.snapshot().unwrap();
            let after = files.reported(&after);
            assert_eq!(after.get(*from).unwrap(), "(deleted)", "{what}");
            let below = |path: &str| path == *to || path.starts_with(&format!("{to}/"));
            for (path, content) in expected.iter().filter(|(path, _)| below(path)) {
                let whole = after.get(*to).is_some_and(|what| what == "(tree)");
                let reported = after.get(path);
                assert!(whole || reported == Some(content), "{what}: {after:?}");
            }
        }
    }
}

/// Two names that a snapshot has seen change places before its checkout ends.
/// What is under each was never uploaded for that name, so both are changes.
#[test]
fn an_exchange_that_the_snapshot_has_not_seen_survives_the_checkout() {
    let changed = [
        ("a", "NEW a"),
        ("dir/b", "NEW b"),
        ("link", "-> a"),
        ("made", "made"),
        ("sub/c", "NEW c"),
    ];
    let cases = [
        ("a", "dir/b", 0, [("a", "NEW b"), ("dir/b", "NEW a")]),
        ("a", "made", 0, [("a", "made"), ("made", "NEW a")]),
        ("link", "dir/b", 0, [("link", "NEW b"), ("dir/b", "-> a")]),
        // After a crash each edit would be in the other directory.
        (
            "dir",
            "sub",
            libc::EXDEV,
            [("dir/b", "NEW b"), ("sub/c", "NEW c")],
        ),
    ];
    for at in ["snapshot:walked", "", "checkout:lacks"] {
        for (one, other, errno, moved) in cases {
            let what = format!("{one} and {other} at {at:?}");
            let dir = tempfile::tempdir().unwrap();
            let directory = |cas: &FakeCas, name: &str, entries| TreeEntry {
                name: name.to_owned(),
                kind: TreeEntryKind::Tree {
                    tree_id: cas.insert_tree(entries),
                },
            };
            let more = |cas: &FakeCas| vec![directory(cas, "sub", vec![file(cas, "c", b"old c")])];
            let files = Arc::new(Files::start_with(dir.path(), more));
            files.overlay.apply_settings(&Settings::default());
            files.write("a", 0, b"NEW");
            files.write("dir/b", 0, b"NEW");
            files.write("sub/c", 0, b"NEW");
            files.create("", "made", b"made");
            files.symlink("link", "a");
            let exchange = move |files: &Files| {
                assert_eq!(files.try_exchange(one, other), errno, "{one} and {other}");
            };
            if at == "snapshot:walked" {
                files.once_at(at, exchange);
            }
            let taken = files.snapshot().unwrap();
            assert_eq!(files.reported(&taken), map(changed), "{what}");
            match at {
                "" => exchange(&files),
                "checkout:lacks" => files.once_at(at, exchange),
                _ => {}
            }
            let cas = files.cas();
            let link = TreeEntry {
                name: "link".to_owned(),
                kind: TreeEntryKind::Symlink {
                    symlink_id: cas.insert_symlink("a"),
                    target: None,
                },
            };
            let root = cas.insert_tree(vec![
                file(cas, "a", b"NEW a"),
                directory(cas, "dir", vec![file(cas, "b", b"NEW b")]),
                link,
                file(cas, "made", b"made"),
                directory(cas, "sub", vec![file(cas, "c", b"NEW c")]),
            ]);
            files.checkout(&root, Some(taken.snapshot_gen)).unwrap();

            let mut expected = map(changed);
            let below = |path: &str, at: &str| path == at || path.starts_with(&format!("{at}/"));
            expected.retain(|path, _| !below(path, one) && !below(path, other));
            let moved = map(moved);
            expected.extend(moved.clone());
            assert_eq!(files.all(""), expected, "{what}");
            if errno != 0 {
                // Nothing has moved, and the checkout has all of it.
                assert!(files.snapshot().unwrap().entries.is_empty(), "{what}");
                continue;
            }
            let after = files.snapshot().unwrap();
            let after = files.reported(&after);
            for (path, content) in &moved {
                let whole = [one, other].iter().any(|name| {
                    path != name && after.get(*name).is_some_and(|what| what == "(tree)")
                });
                let reported = after.get(path) == Some(content);
                assert!(whole || reported, "{what}: {path} in {after:?}");
            }
            // The tree that comes back is the one from the start, but what no
            // snapshot has seen at its place is there. A symlink where the tree
            // has a file is set aside, wherever it comes from.
            let files = files.started_again(dir.path());
            let mut after: Vec<_> = files.all("").into_values().collect();
            after.extend(lost(&files).into_iter().filter(|kept| kept == "-> a"));
            for bytes in moved.values() {
                let there = after.contains(bytes);
                assert!(there, "{what}: {bytes} in {after:?}");
            }
        }
    }
}

/// Without a generation a checkout keeps nothing, so it must not begin.
#[test]
fn an_exchange_while_a_strict_checkout_fetches_refuses_it() {
    for (one, other) in [("a", "dir/b"), ("a", "dir")] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        files.overlay.apply_settings(&Settings::default());
        files.find("a");
        files.once_at("checkout:lacks", move |files| files.exchange(one, other));
        let root = files.tree(&[("a", "other")], &[("b", "other b")]);
        let refused = files.checkout(&root, None).unwrap_err();
        assert!(matches!(refused, ControlFailure::Dirty(_)), "{refused:?}");
        let contents: Vec<_> = files.all("").into_values().collect();
        assert_eq!(contents, ["old b", "old a"]);
        assert_eq!(files.content(other), "old a");
    }
}

/// Without a generation a checkout keeps nothing, so it must not begin.
#[test]
fn a_rename_while_a_strict_checkout_fetches_refuses_it() {
    for (from, to) in [("a", "moved"), ("dir", "moved"), ("a", "dir/b")] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        files.find("a");
        files.once_at("checkout:lacks", move |files| files.rename(from, to));
        let before = files.snapshot().unwrap().base_root_tree_id;
        let root = files.tree(&[("a", "other")], &[("b", "other b")]);
        let refused = files.checkout(&root, None).unwrap_err();
        assert!(matches!(refused, ControlFailure::Dirty(_)), "{refused:?}");
        assert!(files.all("").keys().any(|path| path.starts_with(to)));
        let after = files.snapshot().unwrap();
        assert_eq!(after.base_root_tree_id, before);
        assert_eq!(files.reported(&after)[from], "(deleted)");
    }
}

/// A changed file and a new symlink have a record, which says where they are.
/// It may not go with the checkout of a snapshot from before the rename.
#[test]
fn a_rename_that_no_snapshot_has_seen_survives_a_kill_after_the_checkout() {
    for (from, to, path, content) in [
        ("a", "moved", "moved", "NEW a"),
        ("link", "moved", "moved", "-> a"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        files.write("a", 0, b"NEW");
        files.symlink("link", "a");
        let taken = files.snapshot().unwrap();
        files.rename(from, to);
        let root = files.tree(&[("a", "NEW a")], &[("b", "old b")]);
        files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
        assert_eq!(files.all("")[path], content);
        let files = files.started_again(dir.path());
        assert_eq!(files.all("").get(path), Some(&content.to_owned()));
    }
}

/// The record of a new symlink has done its job once a checkout has applied
/// the snapshot of it. Later it would bring an old target back. The workspace
/// starts again with a tree that has no link.
#[test]
fn a_symlink_that_was_committed_has_no_record() {
    for committed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        files.symlink("link", "a");
        let taken = files.snapshot().unwrap();
        assert_eq!(files.reported(&taken), map([("link", "-> a")]));
        let mut entries = vec![file(files.cas(), "a", b"old a")];
        if committed {
            entries.push(TreeEntry {
                name: "link".to_owned(),
                kind: TreeEntryKind::Symlink {
                    symlink_id: files.cas().insert_symlink("a"),
                    target: None,
                },
            });
        }
        let root = files.cas().insert_tree(entries);
        files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
        assert_eq!(files.is_there(InodeId::ROOT, "link"), committed);
        let files = files.started_again(dir.path());
        assert!(!files.is_there(InodeId::ROOT, "link"), "{committed}");
    }
}

/// The path to keep gets a symlink that nobody has looked up, so that its
/// target is not here.
#[test]
fn a_symlink_that_a_rename_brings_to_a_path_to_keep_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start_with(dir.path(), |cas| {
        let link = TreeEntry {
            name: "link".to_owned(),
            kind: TreeEntryKind::Symlink {
                symlink_id: cas.insert_symlink("a"),
                target: None,
            },
        };
        let tree_id = cas.insert_tree(vec![link, file(cas, "more", b"more")]);
        vec![TreeEntry {
            name: "from".to_owned(),
            kind: TreeEntryKind::Tree { tree_id },
        }]
    }));
    files.overlay.apply_settings(&Settings::default());
    let generation = files.snapshot().unwrap().snapshot_gen;
    let from = files.find("from");
    let ws = &files.f.workspace;
    let listed = ws.readdir(&files.f.op, from, DIRECTORY_HANDLE, 0, 9);
    assert_eq!(listed.wait().unwrap().len(), 4);
    files.once_at("checkout:lacks", |files| files.rename("from", "to"));
    let root = files.tree(&[("a", "other")], &[]);
    let kernel = Kernel::default();
    files
        .checkout_with(&root, Some(generation), &["to/link"], &kernel)
        .unwrap();
    assert_eq!(files.all("")["to/link"], "-> a");
}

/// A checkout looks up what it keeps, as the kernel does.
#[test]
fn a_checkout_gives_back_what_it_looked_up() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let inodes = [files.find("dir"), files.find("dir/b"), files.find("a")];
    for ino in inodes {
        files.f.workspace.forgotten(ino, 1);
    }
    files.f.workspace.forgotten(inodes[0], 1);
    files.wait_for_the_job();
    let root = files.tree(&[("a", "other")], &[]);
    let kernel = Kernel::default();
    let keep = ["dir/b", "a", "dir/no"];
    files.checkout_with(&root, None, &keep, &kernel).unwrap();
    files.wait_for_the_job();
    let uses = &files.f.workspace.uses;
    assert!(!inodes.iter().any(|ino| uses.is_used(*ino)));
    assert_eq!(files.content("dir/b"), "old b");
}
