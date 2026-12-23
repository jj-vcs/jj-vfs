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

//! What a start announces of what an earlier jjfsd left.

use super::*;
use crate::settings::IgnoreFile;
use crate::settings::Settings;

const LIMIT: Duration = Duration::from_secs(10);

pub(super) fn excluding(rules: &str) -> Settings {
    let excludes = IgnoreFile {
        origin: "excludes".to_owned(),
        content: rules.as_bytes().to_vec(),
    };
    Settings {
        excludes: vec![excludes],
        ..Settings::default()
    }
}

/// A tree that ignores `target` and `*.log`, but not `keep.log`.
fn rules(cas: &FakeCas) -> Vec<TreeEntry> {
    vec![file(cas, ".gitignore", b"target\n*.log\n!keep.log\n")]
}

/// Starts again after `change`, before anybody has looked at anything.
pub(super) fn after(state: &Path, change: impl FnOnce(&Files)) -> Files {
    let start = || {
        let files = Files::start_with(state, rules);
        files.overlay.classifier().ignore_reserved_names();
        files
    };
    let files = start();
    change(&files);
    drop(files);
    start()
}

/// How often the start announces a change, by the excludes `excludes`.
fn announced(files: &Files, excludes: &str) -> usize {
    files.overlay.apply_settings(&excluding(excludes));
    files.f.workspace.announce_what_was_left(LIMIT);
    files.announced()
}

pub(super) fn mkdir(files: &Files, dir: &str, name: &str) {
    let parent = match dir {
        "" => InodeId::ROOT,
        dir => files.find(dir),
    };
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let made = ws.mkdir(op, parent, OsStr::new(name), 0o755);
    made.wait().unwrap();
}

/// What was done before the restart, the excludes after it, and whether a
/// snapshot reports something then. The start says the same.
#[test]
fn a_start_announces_what_a_snapshot_reports() {
    type Change = fn(&Files);
    let cases: [(&str, Change, &str, bool); 17] = [
        ("nothing", |_| {}, "", false),
        (
            "an ignored directory",
            |f| mkdir(f, "", "target"),
            "",
            false,
        ),
        (
            "files in it",
            |f| {
                mkdir(f, "", "target");
                mkdir(f, "target", "debug");
                f.create("target/debug", "x", b"x");
            },
            "",
            false,
        ),
        (
            "an ignored file",
            |f| f.create("dir", "x.log", b"x"),
            "",
            false,
        ),
        ("an edit", |f| f.write("a", 0, b"new"), "", true),
        ("an edit below", |f| f.write("dir/b", 0, b"new"), "", true),
        (
            "an edit that rules ignore",
            |f| f.write("a", 0, b"new"),
            "a",
            true,
        ),
        ("a new file", |f| f.create("", "new", b"new"), "", true),
        (
            "a new file below",
            |f| f.create("dir", "new", b""),
            "",
            true,
        ),
        (
            "a re-included file",
            |f| f.create("", "keep.log", b""),
            "",
            true,
        ),
        ("a new symlink", |f| f.symlink("new", "a"), "", true),
        ("an ignored symlink", |f| f.symlink("x.log", "a"), "", false),
        ("an empty directory", |f| mkdir(f, "", "new"), "", false),
        (
            "ignored files in a new directory",
            |f| {
                mkdir(f, "", "new");
                f.create("new", "x.log", b"x");
            },
            "",
            false,
        ),
        (
            "a file ignored since",
            |f| f.create("", "new", b""),
            "new",
            false,
        ),
        (
            "an edited rule file",
            |f| f.write(".gitignore", 0, b"#arget"),
            "",
            true,
        ),
        (
            "a repository in a new directory",
            |f| {
                mkdir(f, "", "new");
                mkdir(f, "new", ".git");
                f.create("new/.git", "HEAD", b"x");
            },
            "",
            false,
        ),
    ];
    for (what, change, excludes, expected) in cases {
        let state = tempfile::tempdir().unwrap();
        let files = after(state.path(), change);
        assert_eq!(files.announced(), 0, "{what}: before the settings");
        let times = usize::from(expected);
        assert_eq!(announced(&files, excludes), times, "{what}");
        let outcome = files.snapshot().unwrap();
        assert_eq!(!outcome.entries.is_empty(), expected, "{what}: {outcome:?}");
    }
}

#[test]
fn a_file_that_the_rules_do_not_ignore_any_more_is_announced() {
    let state = tempfile::tempdir().unwrap();
    let files = Files::start_with(state.path(), rules);
    files.overlay.apply_settings(&excluding("*.user"));
    files.create("dir", "x.user", b"x");
    drop(files);
    let files = Files::start_with(state.path(), rules);
    assert_eq!(announced(&files, "*.user"), 0);
    assert_eq!(announced(&files, "*.other"), 1);
}

#[test]
fn a_hard_link_is_announced_if_one_name_is_not_ignored() {
    for (excludes, expected) in [("*.user", 0), ("", 1)] {
        let state = tempfile::tempdir().unwrap();
        let files = after(state.path(), |files| {
            files.overlay.apply_settings(&excluding("*.user"));
            files.create("", "x.log", b"x");
            files.link("x.log", "y.user");
        });
        assert_eq!(announced(&files, excludes), expected, "{excludes:?}");
    }
}

/// Each of these could hide a change, so the start announces one.
#[test]
fn a_start_in_doubt_announces() {
    let ignored = |files: &Files| files.create("dir", "x.log", b"x");
    let error = || VfsError::unavailable("no jj-daemon");
    for (rpc, path) in [
        (Rpc::ReadTree, ""),
        (Rpc::ReadTree, "dir"),
        (Rpc::ReadFile, ".gitignore"),
    ] {
        let state = tempfile::tempdir().unwrap();
        let files = after(state.path(), ignored);
        files.f.daemon.fake.inject_error_at(rpc, path, error());
        assert_eq!(announced(&files, ""), 1, "{rpc:?} {path:?}");
    }
    let state = tempfile::tempdir().unwrap();
    let files = after(state.path(), ignored);
    files.overlay.set_test_hook(Some(Arc::new(|point| {
        assert_ne!(point, "start:judges", "on purpose");
    })));
    files.overlay.apply_settings(&excluding(""));
    let ws = &files.f.workspace;
    let look = || ws.announce_what_was_left(LIMIT);
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(look)).unwrap_err();
    assert_eq!(files.announced(), 1, "after a panic");
}

/// The answer comes after the limit.
#[test]
fn a_slow_look_holds_up_nobody_and_announces() {
    let state = tempfile::tempdir().unwrap();
    let files = after(state.path(), |files| files.create("dir", "x.log", b"x"));
    let gate = files.f.daemon.fake.hold_read_file(".gitignore");
    std::thread::scope(|scope| {
        let ws = &files.f.workspace;
        let look = scope.spawn(|| ws.announce_what_was_left(Duration::from_secs(1)));
        assert!(gate.wait_held(1));
        // It holds up nobody.
        let begun = Instant::now();
        files.overlay.apply_settings(&excluding("*.user"));
        assert!(ws.has_changes().unwrap());
        ws.set_read_only(false);
        assert!(begun.elapsed() < Duration::from_millis(500));
        std::thread::sleep(Duration::from_secs(1));
        gate.open();
        assert_eq!(look.join().unwrap(), None);
    });
    assert_eq!(files.announced(), 1);
}

/// Its answer would be about rules or a tree of before.
#[test]
fn what_changes_during_the_look_counts() {
    // Ignored by the rule file of the tree, and by the excludes.
    for (name, by_checkout) in [("x.log", true), ("x.user", false)] {
        let state = tempfile::tempdir().unwrap();
        let files = after(state.path(), |files| files.create("dir", name, b"x"));
        let files = Arc::new(files);
        files.overlay.apply_settings(&excluding("*.user"));
        let (other, done) = (Arc::downgrade(&files), AtomicBool::new(false));
        files.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point != "start:judged" || done.swap(true, Ordering::SeqCst) {
                return;
            }
            let files = other.upgrade().unwrap();
            if by_checkout {
                let root = files.tree(&[("a", "old a")], &[("b", "old b")]);
                files.overlay.set_root_tree_id(root);
            } else {
                files.overlay.apply_settings(&excluding(""));
            }
        })));
        files.f.workspace.announce_what_was_left(LIMIT);
        assert_eq!(files.announced(), 1, "{name}");
    }
}

/// As `.venv/.gitignore` does with everything beside it.
#[test]
fn a_rule_file_that_was_left_counts() {
    for (rules, expected) in [("*", 0), ("*.o", 1)] {
        let state = tempfile::tempdir().unwrap();
        let files = after(state.path(), |files| {
            mkdir(files, "", "venv");
            files.create("venv", ".gitignore", rules.as_bytes());
            files.create("venv", "x.o", b"x");
        });
        assert_eq!(announced(&files, ""), expected, "{rules}");
    }
}

/// `leave` leaves something at the name of the rule file, and the tree has a
/// file there now. A look has to say what a snapshot finds.
fn rules_of_the_tree_count(leave: fn(&Files)) {
    for (excludes, now) in [
        ("*.o\n.gitignore\n", "!out.o\n"),
        ("*.o\n.gitignore\n", "#\n"),
        (".gitignore\n", "*.o\n"),
        (".gitignore\n", "#\n"),
    ] {
        let state = tempfile::tempdir().unwrap();
        let files = Files::start_with(state.path(), |_| Vec::new());
        files.overlay.apply_settings(&excluding(excludes));
        files.create("", "out.o", b"o");
        leave(&files);
        drop(files);
        let files = Files::start_with(state.path(), |cas| {
            vec![file(cas, ".gitignore", now.as_bytes())]
        });
        let times = announced(&files, excludes);
        let outcome = files.snapshot().unwrap();
        let is_change = !outcome.entries.is_empty();
        assert_eq!(times > 0, is_change, "{excludes:?}, {now:?}: {outcome:?}");
    }
}

/// Only a regular file takes the place of the one that the tree has now. What
/// else was left there is set aside, so the rules of the tree count.
#[test]
fn a_rule_file_of_the_tree_counts_if_a_symlink_was_left_there() {
    rules_of_the_tree_count(|files| files.symlink(".gitignore", "a"));
}

#[test]
fn a_rule_file_of_the_tree_counts_if_a_directory_was_left_there() {
    rules_of_the_tree_count(|files| {
        mkdir(files, "", ".gitignore");
        files.create(".gitignore", "x.o", b"x");
    });
}

/// The other name of the file keeps the bytes, and the tree has its own file at
/// this one.
#[test]
fn a_rule_file_of_the_tree_counts_if_a_name_of_a_hard_link_was_left_there() {
    let excludes = "*.o\n.gitignore\n";
    for (now, expected) in [("!out.o\n", 1), ("#\n", 0)] {
        let state = tempfile::tempdir().unwrap();
        let files = Files::start_with(state.path(), |_| Vec::new());
        files.overlay.apply_settings(&excluding(excludes));
        files.create("", "out.o", b"o");
        files.create("", "rules.o", b"#left\n");
        files.link("rules.o", "more.o");
        drop(files);
        // No jjfsd makes a rule file with hard links, but a start follows the
        // index.
        let index = state.path().join("overlay/index");
        let text = std::fs::read_to_string(&index).unwrap();
        let left = text.replace("\tmore.o\t", "\t.gitignore\t");
        assert_ne!(left, text);
        std::fs::write(&index, left).unwrap();
        let files = Files::start_with(state.path(), |cas| {
            vec![file(cas, ".gitignore", now.as_bytes())]
        });
        assert_eq!(announced(&files, excludes), expected, "{now:?}");
        let outcome = files.snapshot().unwrap();
        assert_eq!(outcome.entries.len(), expected, "{now:?}: {outcome:?}");
    }
}

/// One announcement at a time, and none is missing after a look.
#[test]
fn a_look_silences_no_later_change() {
    let state = tempfile::tempdir().unwrap();
    let files = after(state.path(), |files| files.create("dir", "x.log", b"x"));
    assert_eq!(announced(&files, ""), 0);
    files.write("a", 0, b"new");
    assert_eq!(files.announced(), 1);
    files.snapshot().unwrap();
    files.write("a", 0, b"NEW");
    assert_eq!(files.announced(), 1);
}

/// A look runs in the background, so its thread can start after writes of this
/// run that a snapshot has reported before the look comes to them.
#[test]
fn a_look_asks_no_second_snapshot_for_what_one_has_reported() {
    let state = tempfile::tempdir().unwrap();
    let files = Arc::new(after(state.path(), |_| {}));
    let control = WorkspaceControl::new(
        files.f.workspace.clone(),
        files.overlay.clone(),
        Box::new(Kernel::default()),
    );
    let other = Arc::downgrade(&files);
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point != "start:scheduled" {
            return;
        }
        let files = other.upgrade().unwrap();
        files.create("", "new", b"new");
        assert_eq!(files.announced(), 1, "by the write");
        files.snapshot().unwrap();
    })));
    control.apply_settings(&excluding("")).unwrap();
    let begun = Instant::now();
    while control.looks_at_the_start() {
        assert!(begun.elapsed() < SOON, "the look goes on");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(files.announced(), 0);
}

/// A snapshot without the rules leaves them out, so the look has to tell. A new
/// stream may not have heard of them, even if the snapshot did report them.
#[test]
fn a_snapshot_during_the_look_hides_no_change_that_it_left_out() {
    for (fails, is_new, times) in [
        (true, false, 1),
        (true, true, 1),
        (false, false, 1),
        // By the snapshot, and to the new stream.
        (false, true, 2),
    ] {
        let state = tempfile::tempdir().unwrap();
        let files = after(state.path(), |files| files.create("", "new", b"new"));
        let files = Arc::new(files);
        let control = Arc::new(WorkspaceControl::new(
            files.f.workspace.clone(),
            files.overlay.clone(),
            Box::new(Kernel::default()),
        ));
        let (other, stream) = (Arc::downgrade(&files), Arc::downgrade(&control));
        let done = AtomicBool::new(false);
        let heard = Arc::new(AtomicUsize::new(0));
        let told = heard.clone();
        files.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point != "start:judges" || done.swap(true, Ordering::SeqCst) {
                return;
            }
            let files = other.upgrade().unwrap();
            if fails {
                let error = VfsError::unavailable("no jj-daemon");
                let fake = &files.f.daemon.fake;
                fake.inject_error_at(Rpc::ReadFile, ".gitignore", error);
            }
            let entries = files.snapshot().unwrap().entries;
            let attaches = is_new && stream.upgrade().unwrap().attaches_with_changes();
            told.fetch_add(entries.len() + usize::from(attaches), Ordering::SeqCst);
            files.announced();
        })));
        control.apply_settings(&excluding("")).unwrap();
        let begun = Instant::now();
        while control.looks_at_the_start() {
            assert!(begun.elapsed() < SOON, "the look goes on");
            std::thread::sleep(Duration::from_millis(1));
        }
        let heard = heard.load(Ordering::SeqCst) + files.announced();
        assert_eq!(heard, times, "fails: {fails}, a new stream: {is_new}");
    }
}

/// Counted, as the time says little: the directory at the top decides.
#[test]
fn many_files_in_an_ignored_directory_are_not_looked_at() {
    let state = tempfile::tempdir().unwrap();
    let files = after(state.path(), |files| {
        mkdir(files, "", "target");
        for dir in ["one", "two", "three"] {
            mkdir(files, "target", dir);
            for n in 0..100 {
                files.create(&format!("target/{dir}"), &n.to_string(), b"");
            }
        }
    });
    let judged = Arc::new(AtomicUsize::new(0));
    let counted = judged.clone();
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        counted.fetch_add(usize::from(point == "start:judges"), Ordering::SeqCst);
    })));
    let left = files.overlay.restored_dirs();
    assert_eq!(announced(&files, ""), 0);
    assert_eq!(judged.load(Ordering::SeqCst), 1);
    // Nobody waits for them to be listed either.
    assert_eq!(files.overlay.restored_dirs(), left);
}

#[test]
fn an_attach_announces_only_what_the_look_found() {
    let looked = |control: &WorkspaceControl| {
        let begun = Instant::now();
        while control.looks_at_the_start() {
            assert!(begun.elapsed() < SOON, "the look goes on");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    for (name, expected) in [("x.log", false), ("new", true)] {
        let state = tempfile::tempdir().unwrap();
        let files = after(state.path(), |files| files.create("dir", name, b"x"));
        let control = WorkspaceControl::new(
            files.f.workspace.clone(),
            files.overlay.clone(),
            Box::new(Kernel::default()),
        );
        assert!(!control.attaches_with_changes(), "{name}: before it knows");
        // Whoever asks whether the mount may go gets the careful answer.
        assert!(control.has_dirty_entries(), "{name}");
        control.apply_settings(&excluding("")).unwrap();
        looked(&control);
        assert_eq!(files.announced(), usize::from(expected), "{name}");
        // The stream broke, perhaps with the announcement on it.
        assert_eq!(control.attaches_with_changes(), expected, "{name}");
        files.write("a", 0, b"new");
        assert!(control.attaches_with_changes(), "{name}: with an edit");
    }
}

/// Such a record brings nothing back: the file keeps its bytes at its other
/// name, or they go to `lost-*`.
#[test]
fn a_record_that_the_tree_has_replaced_is_no_change() {
    type Change = fn(&Files);
    let cases: [(&str, Change); 2] = [
        ("a link", |files| {
            files.create("", "x.log", b"x");
            files.link("x.log", "y.log");
        }),
        ("a symlink", |files| files.symlink("y.log", "a")),
    ];
    for (what, change) in cases {
        let state = tempfile::tempdir().unwrap();
        let files = Files::start_with(state.path(), rules);
        change(&files);
        drop(files);
        let files = Files::start_with(state.path(), |cas| {
            let mut entries = rules(cas);
            entries.push(file(cas, "y.log", b"tree"));
            entries
        });
        assert_eq!(announced(&files, ""), 0, "{what}");
        assert!(files.snapshot().unwrap().entries.is_empty(), "{what}");
    }
}

/// The last of them keeps the bytes, which are a change then.
#[test]
fn a_file_all_of_whose_names_the_tree_has_is_announced() {
    let state = tempfile::tempdir().unwrap();
    let files = Files::start_with(state.path(), rules);
    files.create("", "x.log", b"x");
    files.link("x.log", "y.log");
    drop(files);
    let files = Files::start_with(state.path(), |cas| {
        let mut entries = rules(cas);
        entries.extend(["x.log", "y.log"].map(|name| file(cas, name, b"tree")));
        entries
    });
    assert_eq!(announced(&files, ""), 1);
    assert_eq!(files.snapshot().unwrap().entries.len(), 1);
}

/// The rules ignore the directory, not each name in it.
#[test]
fn an_ignored_directory_with_a_tracked_file_ignores_the_others() {
    let with_tracked = |cas: &FakeCas| {
        let tree_id = cas.insert_tree(vec![file(cas, "tracked", b"tree")]);
        let kind = TreeEntryKind::Tree { tree_id };
        let name = "target".to_owned();
        let mut entries = rules(cas);
        entries.push(TreeEntry { name, kind });
        entries
    };
    for (edited, expected) in [(false, 0), (true, 1)] {
        let state = tempfile::tempdir().unwrap();
        let files = Files::start_with(state.path(), with_tracked);
        mkdir(&files, "target", "deep");
        files.create("target/deep", "x", b"x");
        files.create("target", "y", b"y");
        if edited {
            files.write("target/tracked", 0, b"new");
        }
        drop(files);
        let files = Files::start_with(state.path(), with_tracked);
        assert_eq!(announced(&files, ""), expected, "edited: {edited}");
        let entries = files.snapshot().unwrap().entries;
        assert_eq!(entries.len(), expected, "edited: {edited}");
    }
}

/// Not of what was made since the start, which nobody can miss.
#[test]
fn a_look_tells_that_files_are_back() {
    type Change = fn(&Files);
    let nothing: Change = |_| {};
    let cases: [(&str, Change, Change, bool); 9] = [
        ("nothing", nothing, nothing, false),
        (
            "an ignored file",
            |f| f.create("dir", "x.log", b"x"),
            nothing,
            false,
        ),
        ("a new file", |f| f.create("", "new", b"x"), nothing, true),
        ("an edit", |f| f.write("dir/b", 0, b"new"), nothing, true),
        ("a new symlink", |f| f.symlink("new", "a"), nothing, true),
        (
            "a file of this run",
            nothing,
            |f| f.create("", "new", b"x"),
            false,
        ),
        (
            "an edit of this run",
            nothing,
            |f| f.write("a", 0, b"new"),
            false,
        ),
        (
            "a symlink of this run",
            nothing,
            |f| f.symlink("new", "a"),
            false,
        ),
        (
            "one of this run and one from before",
            |f| f.create("", "new2", b"x"),
            |f| f.create("", "new1", b"x"),
            true,
        ),
    ];
    for (what, before, since, expected) in cases {
        let state = tempfile::tempdir().unwrap();
        let files = after(state.path(), before);
        since(&files);
        assert!(!files.overlay.has_told_of_files(), "{what}: at the start");
        announced(&files, "");
        assert_eq!(files.overlay.has_told_of_files(), expected, "{what}");
    }
}
