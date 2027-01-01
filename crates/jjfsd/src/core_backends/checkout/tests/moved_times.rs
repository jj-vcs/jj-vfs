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

//! The times of what a rename moved, after the kernel forgot it.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

use super::*;

const PAUSE: Duration = Duration::from_millis(20);

const OLD: [&str; 3] = ["d", "one", "l"];
const NEW: [&str; 3] = ["m", "two", "k"];

fn tree(cas: &FakeCas, name: &str, entries: Vec<TreeEntry>) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::Tree {
            tree_id: cas.insert_tree(entries),
        },
    }
}

const MOVED: [(&str, &str); 7] = [
    ("d", "m"),
    ("d/f", "m/f"),
    ("d/l", "m/l"),
    ("d/deep", "m/deep"),
    ("d/deep/f", "m/deep/f"),
    ("one", "two"),
    ("l", "k"),
];

fn entries(cas: &FakeCas, names: [&str; 3]) -> Vec<TreeEntry> {
    let link = |name: &str| TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::Symlink {
            symlink_id: cas.insert_symlink("target"),
            target: None,
        },
    };
    let deep = tree(cas, "deep", vec![file(cas, "f", b"deep")]);
    let dir = vec![deep, file(cas, "f", b"f"), link("l")];
    vec![
        tree(cas, names[0], dir),
        file(cas, names[1], b"one"),
        link(names[2]),
    ]
}

fn times(files: &Files, new: bool) -> BTreeMap<&'static str, SystemTime> {
    let time = |(old, name): (&'static str, &'static str)| {
        let ino = files.find(if new { name } else { old });
        let attr = files.f.workspace.getattr(&files.f.op, ino).wait();
        (old, attr.unwrap().attr.mtime)
    };
    MOVED.into_iter().map(time).collect()
}

fn forget_all(files: &Files, new: bool) {
    for (old, name) in MOVED.into_iter().rev() {
        files.forget(files.find(if new { name } else { old }));
    }
}

fn start(dir: &Path, names: [&str; 3]) -> Files {
    Files::start_with(dir, |cas| entries(cas, names))
}

fn move_all(files: &Files) {
    for (from, to) in [("d", "m"), ("one", "two"), ("l", "k")] {
        files.rename(from, to);
    }
}

/// What jj does after a rename: a snapshot, and a checkout of its tree.
fn commit(files: &Files) -> Result<(), ControlFailure> {
    let taken = files.snapshot().unwrap();
    let cas = files.cas();
    let dir = tree(cas, "dir", vec![file(cas, "b", b"old b")]);
    let mut root = vec![file(cas, "a", b"old a"), dir];
    root.extend(entries(cas, NEW));
    files.checkout(&cas.insert_tree(root), Some(taken.snapshot_gen))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Forgotten {
    Never,
    BeforeTheMove,
    AfterTheMove,
}

/// Which of the moved entries show the time from before.
fn kept(forgotten: Forgotten, commits: bool, restarts: bool) -> [(&'static str, bool); 7] {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), OLD);
    let first = times(&files, false);
    std::thread::sleep(PAUSE);
    if forgotten == Forgotten::BeforeTheMove {
        forget_all(&files, false);
    }
    move_all(&files);
    if forgotten == Forgotten::AfterTheMove {
        forget_all(&files, true);
    }
    if commits {
        commit(&files).unwrap();
    }
    let files = if restarts {
        drop(files);
        // Without a commit, a restart undoes the renames.
        start(dir.path(), if commits { NEW } else { OLD })
    } else {
        files
    };
    std::thread::sleep(PAUSE);
    let last = times(&files, commits || !restarts);
    MOVED.map(|(old, _)| (old, last[old] == first[old]))
}

/// Otherwise each build after `mv` compiles all of it once more, some time
/// later.
#[test]
fn what_was_moved_shows_the_same_times_whether_the_kernel_forgot_it_or_not() {
    let mut wrong = String::new();
    for (commits, restarts) in [(false, false), (true, false), (false, true), (true, true)] {
        let never = kept(Forgotten::Never, commits, restarts);
        for forgotten in [Forgotten::BeforeTheMove, Forgotten::AfterTheMove] {
            let now = kept(forgotten, commits, restarts);
            // One that nobody has listed can keep more.
            let loses = never.iter().zip(&now).any(|(never, now)| never.1 && !now.1);
            if loses {
                wrong += &format!(
                    "{forgotten:?}, commit {commits}, restart {restarts}:\n  {now:?}\n  \
                     {never:?}\n"
                );
            }
        }
        // A rename alone changes no time.
        let same = never.iter().all(|(_, same)| *same);
        assert!(commits || restarts || same, "{never:?}");
    }
    assert!(wrong.is_empty(), "\n{wrong}");
}

/// They would fill the memory after a `mv` of a large directory.
#[test]
fn what_was_moved_leaves_memory_when_the_kernel_forgets_it() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), OLD);
    times(&files, false);
    move_all(&files);
    let below: Vec<_> = MOVED[1..5].iter().map(|(_, new)| files.find(new)).collect();
    forget_all(&files, true);
    for ino in below {
        assert!(files.f.store.get_inode(ino).is_none(), "{ino}");
    }
}

fn time(files: &Files, path: &str) -> SystemTime {
    let attr = files
        .f
        .workspace
        .getattr(&files.f.op, files.find(path))
        .wait();
    attr.unwrap().attr.mtime
}

/// A build has seen other content at `d/f` meanwhile. With the time from before
/// that, the next one would not notice that the old content is back.
#[test]
fn what_a_checkout_brings_back_never_has_the_time_of_what_was_moved_away() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), OLD);
    let first = time(&files, "d/f");
    files.rename("d", "x");
    let (ws, op) = (&files.f.workspace, &files.f.op);
    ws.mkdir(op, InodeId::ROOT, "d".as_ref(), 0o755)
        .wait()
        .unwrap();
    std::thread::sleep(PAUSE);
    files.create("d", "f", b"other");
    let other = time(&files, "d/f");
    let taken = files.snapshot().unwrap();
    // Newer than the snapshot, so it stays.
    files.rename("x", "m");
    let cas = files.cas();
    let root = cas.insert_tree(entries(cas, OLD));
    std::thread::sleep(PAUSE);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();

    assert_eq!(files.content("d/f"), "f");
    assert!(time(&files, "d/f") > other);
    // Nor does the one that is still moved lose its own.
    assert_eq!(time(&files, "m/f"), first);
    files.forget(files.find("m/f"));
    std::thread::sleep(PAUSE);
    assert_eq!(time(&files, "m/f"), first);
    assert!(time(&files, "d/f") > other);
}

/// The first look is after the rename, or between two.
#[test]
fn a_time_that_is_first_shown_after_a_rename_stays() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), OLD);
    files.rename("d", "x");
    let first = time(&files, "x/f");
    files.rename("x", "m");
    let deep = time(&files, "m/deep/f");
    for path in ["m/f", "m/deep/f", "m/deep"] {
        let ino = files.find(path);
        files.forget(ino);
        assert!(files.f.store.get_inode(ino).is_none(), "{path}");
    }
    std::thread::sleep(PAUSE);
    let last = (time(&files, "m/f"), time(&files, "m/deep/f"));
    assert_eq!(last, (first, deep));
}

#[test]
fn what_an_exchange_moved_keeps_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), OLD);
    let first = (time(&files, "d/f"), time(&files, "dir/b"));
    exchange(&files, "d", "dir");
    for path in ["dir/f", "d/b"] {
        files.forget(files.find(path));
    }
    std::thread::sleep(PAUSE);
    assert_eq!((time(&files, "dir/f"), time(&files, "d/b")), first);
}

/// A long session without a commit.
#[test]
fn many_renames_need_no_more_memory_than_one() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), OLD);
    let first = times(&files, false);
    let entries = || files.overlay.clean_times().moved_entries();
    files.rename("d", "m");
    let (looked, one) = (times_below(&files, "m"), entries());
    assert_eq!(one, [5, 1, 1]);
    for n in 0..1000 {
        // In a circle, back to where it was, and each time to a new name.
        let new = format!("n{n}");
        for (from, to) in [("m", "e"), ("e", "d"), ("d", &new), (&new, "m")] {
            files.rename(from, to);
        }
        if n % 100 == 0 {
            assert_eq!(times_below(&files, "m"), looked);
            files.forget(files.find("m/f"));
        }
    }
    assert_eq!(entries(), one);
    // What is moved within it adds its own path, once. The time of the outer
    // one goes, as its names have changed.
    for _ in 0..100 {
        files.rename("m/deep", "q");
        files.rename("q", "m/deep");
    }
    assert_eq!(entries(), [4, 2, 2]);
    assert_eq!(time(&files, "m/deep/f"), first["d/deep/f"]);
}

fn times_below(files: &Files, dir: &str) -> Vec<SystemTime> {
    let names = ["f", "l", "deep", "deep/f"].into_iter();
    names
        .map(|name| time(files, &format!("{dir}/{name}")))
        .collect()
}

/// Where `path` is, without a look that would make its inode.
fn is_in_memory(files: &Files, dir: InodeId, name: &str) -> bool {
    let Some(Node::Directory(state)) = files.f.states.node(dir) else {
        return false;
    };
    let ino = state.number_of(name).unwrap();
    ino.is_some_and(|ino| files.f.store.get_inode(ino).is_some())
}

/// It gives each entry of the directory its new path. For a large one the
/// inodes would take much memory, until somebody looks at each file.
#[test]
fn a_commit_leaves_no_inode_in_memory_that_nobody_uses() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), OLD);
    times(&files, false);
    move_all(&files);
    let top = files.find("m");
    let link = files.find("m/l");
    for path in ["m/deep/f", "m/deep", "m/f"] {
        files.forget(files.find(path));
        // Its listing stays, so the commit walks through it.
        assert!(!is_in_memory(&files, top, "f") || path != "m/f");
    }
    commit(&files).unwrap();
    files.wait_for_the_job();
    let here = ["f", "deep", "l"].map(|name| is_in_memory(&files, top, name));
    assert_eq!(here, [false, false, false]);
    // What somebody uses stays, although the checkout has replaced it.
    assert!(files.f.store.get_inode(link).is_some());
    assert_eq!(files.content("m/f"), "f");
}

fn exchange(files: &Files, one: &str, other: &str) {
    let (ws, op, root) = (&files.f.workspace, &files.f.op, InodeId::ROOT);
    let flags = core_vfs::core_vfs::types::RenameFlags::EXCHANGE;
    let exchanged = ws.rename(op, root, one.as_ref(), root, other.as_ref(), flags);
    exchanged.wait().unwrap();
}

/// Each file goes to a path that another one had, some with the same content.
#[test]
fn a_commit_of_an_exchange_keeps_all_times() {
    let pair = |cas: &FakeCas, names: [&str; 2]| {
        let mut root = Vec::new();
        for (name, own) in names.into_iter().zip([b"p", b"q"]) {
            let below = vec![file(cas, "f", b"same"), file(cas, "g", own)];
            root.push(tree(cas, name, below));
        }
        root
    };
    for (forgets, restarts) in [(false, false), (true, false), (false, true), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::start_with(dir.path(), |cas| pair(cas, ["p", "q"]));
        let first = ["p/f", "p/g", "q/f", "q/g"].map(|path| {
            std::thread::sleep(PAUSE);
            time(&files, path)
        });
        exchange(&files, "p", "q");
        if forgets {
            for path in ["p/f", "p/g", "q/f", "q/g", "p", "q"] {
                files.forget(files.find(path));
            }
        }
        let taken = files.snapshot().unwrap();
        let cas = files.cas();
        let dir_entry = tree(cas, "dir", vec![file(cas, "b", b"old b")]);
        let mut root = vec![file(cas, "a", b"old a"), dir_entry];
        root.extend(pair(cas, ["q", "p"]));
        let root = cas.insert_tree(root);
        files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
        let files = if restarts {
            drop(files);
            Files::start_with(dir.path(), |cas| pair(cas, ["q", "p"]))
        } else {
            files
        };
        std::thread::sleep(PAUSE);
        let now = ["q/f", "q/g", "p/f", "p/g"].map(|path| time(&files, path));
        assert_eq!(now, first, "forgets: {forgets}, restarts: {restarts}");
    }
}

/// It has put everything in place before it fails, so what stands at the old
/// path has a new inode. A build has seen other content there meanwhile.
#[test]
fn what_a_failed_checkout_brings_back_has_no_time_from_before() {
    let mut brought_back = [0, 0];
    // At which write of the index the disk is full, or a panic at the end.
    for fails_at in [Some(0), Some(1), Some(2), None] {
        let dir = tempfile::tempdir().unwrap();
        let files = start(dir.path(), OLD);
        time(&files, "d/f");
        files.rename("d", "x");
        let (ws, op) = (&files.f.workspace, &files.f.op);
        let made = ws.mkdir(op, InodeId::ROOT, "n".as_ref(), 0o755);
        made.wait().unwrap();
        std::thread::sleep(PAUSE);
        files.create("n", "f", b"other");
        files.rename("n", "d");
        let seen = time(&files, "d/f");
        files.rename("d", "n");
        let taken = files.snapshot().unwrap();
        files.rename("x", "m");
        let root = files.cas().insert_tree(entries(files.cas(), OLD));
        std::thread::sleep(PAUSE);
        match fails_at {
            // The second one is of the repair.
            Some(pass) => files.overlay.fail_index_appends_after(pass, 2),
            None => files.overlay.set_test_hook(Some(Arc::new(|point| {
                assert_ne!(point, "checkout:placed", "on purpose");
            }))),
        }
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let keep = Some(taken.snapshot_gen);
            files.checkout_with(&root, keep, &["a"], &Kernel::default())
        }));
        files.overlay.fail_index_appends_after(0, 0);
        files.overlay.set_test_hook(None);
        assert_eq!(done.is_err(), fails_at.is_none());
        let failed = !matches!(done, Ok(Ok(_)));
        if failed && files.is_there(InodeId::ROOT, "d") {
            brought_back[usize::from(fails_at.is_none())] += 1;
            assert_eq!(files.content("d/f"), "f");
            assert!(time(&files, "d/f") > seen, "{fails_at:?}");
        }
    }
    assert!(brought_back.iter().all(|times| *times > 0));
}

/// `l` to `k`, a snapshot, then `k` to `k2`: the checkout of the old tree
/// keeps the symlink at `k2`, which still carries the origin `l`, so `l` stays
/// moved away (see `CleanTimes::placed_again`).
#[test]
fn a_symlink_renamed_twice_around_a_snapshot_keeps_its_origin_moved_away() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), OLD);
    time(&files, "l");
    files.rename("l", "k");
    let taken = files.snapshot().unwrap();
    files.rename("k", "k2");
    let root = files.cas().insert_tree(entries(files.cas(), OLD));
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    assert!(files.overlay.clean_times().is_moved_away("l"));
}

/// The checkout keeps only `new`, written after the snapshot and unrelated to
/// the renamed `d`, so `d/l` is placed again.
#[test]
fn a_checkout_keeping_only_an_unrelated_file_places_the_old_path_again() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), OLD);
    time(&files, "d/l");
    files.rename("d", "x");
    assert!(files.overlay.clean_times().is_moved_away("d/l"));
    let taken = files.snapshot().unwrap();
    files.create("", "new", b"built");
    let root = files.cas().insert_tree(entries(files.cas(), OLD));
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    assert!(!files.overlay.clean_times().is_moved_away("d/l"));
}
