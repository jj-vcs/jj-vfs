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

//! A directory with something ignored in it, where the next commit has a file.

use std::io::Write as _;

use super::merge::lost;
use super::start::mkdir;
use super::*;
use crate::classify::is_aside;
use crate::overlay::fail_lost_dirs;
use crate::settings::Settings;

/// `.gitignore`, and `deep`: a directory with a file, or a file.
fn entries(cas: &FakeCas, rules: &str, is_dir: bool) -> Vec<TreeEntry> {
    let deep = if is_dir {
        let tree_id = cas.insert_tree(vec![file(cas, "x", b"x")]);
        TreeEntry {
            name: "deep".to_owned(),
            kind: TreeEntryKind::Tree { tree_id },
        }
    } else {
        file(cas, "deep", b"of the tree")
    };
    vec![file(cas, ".gitignore", rules.as_bytes()), deep]
}

fn start(state: &Path, rules: &str, is_dir: bool) -> Files {
    let files = Files::start_with(state, |cas| entries(cas, rules, is_dir));
    files.overlay.apply_settings(&Settings::default());
    files
}

/// Commits what there is, and checks out a tree where `deep` is a file.
fn check_out_the_file(files: &Files, rules: &str) {
    let taken = files.snapshot().unwrap();
    let cas = files.cas();
    let root = cas.insert_tree(entries(cas, rules, false));
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    assert_eq!(files.content("deep"), "of the tree");
}

/// The paths in the index at `deep` and below it.
fn records(files: &Files) -> Vec<String> {
    let records = files.overlay.classifier().records().into_keys();
    records.filter(|path| path.starts_with("deep")).collect()
}

fn is_set_aside(files: &Files, bytes: &str) -> bool {
    lost(files).iter().any(|lost| lost == bytes)
}

const RULES: &str = "sub\n*.o\n";

struct Case {
    what: &'static str,
    make: fn(&Files),
    /// The rules of the next commit.
    rules: &'static str,
    /// Whether a file with the bytes `built` was in it.
    has_file: bool,
}

const CASES: [Case; 4] = [
    Case {
        what: "an empty directory",
        make: |files| mkdir(files, "deep", "sub"),
        rules: RULES,
        has_file: false,
    },
    Case {
        what: "directories in each other",
        make: |files| {
            mkdir(files, "deep", "sub");
            mkdir(files, "deep/sub", "one");
            mkdir(files, "deep/sub/one", "two");
        },
        rules: RULES,
        has_file: false,
    },
    Case {
        what: "a file in directories",
        make: |files| {
            mkdir(files, "deep", "sub");
            mkdir(files, "deep/sub", "one");
            files.create("deep/sub/one", "out", b"built");
        },
        rules: RULES,
        has_file: true,
    },
    Case {
        // It keeps its record for the file.
        what: "a directory that is not ignored any more, with a file that is",
        make: |files| {
            mkdir(files, "deep", "sub");
            files.create("deep/sub", "y.o", b"built");
            files.write(".gitignore", 0, b"#ub");
        },
        rules: "#ub\n*.o\n",
        has_file: true,
    },
];

/// The paths of changed files, with their bytes.
type Reported = &'static [(&'static str, &'static str)];

/// What is done to the file, and what a snapshot reports after a restart.
type Change = (&'static str, fn(&Files), Reported);

const CHANGES: [Change; 5] = [
    ("nothing", |_| {}, &[]),
    (
        "written",
        |files| files.write("deep", 0, b"MY"),
        &[("deep", "MY the tree")],
    ),
    // The tree has its content: it is back at its old name.
    ("renamed", |files| files.rename("deep", "new"), &[]),
    (
        "written and renamed",
        |files| {
            files.write("deep", 0, b"MY");
            files.rename("deep", "new");
        },
        &[("new", "MY the tree")],
    ),
    (
        "replaced",
        |files| {
            files.create("", "other", b"mine");
            files.rename("other", "deep");
        },
        &[("deep", "mine")],
    ),
];

#[test]
fn a_file_that_took_the_place_of_a_directory_is_one_after_a_restart() {
    for case in &CASES {
        for (how, change, expected) in CHANGES {
            let what = format!("{}, {how}", case.what);
            let dir = tempfile::tempdir().unwrap();
            let files = start(dir.path(), RULES, true);
            (case.make)(&files);
            check_out_the_file(&files, case.rules);
            assert_eq!(records(&files), Vec::<String>::new(), "{what}");
            change(&files);
            drop(files);
            for restart in 1..=2 {
                let files = start(dir.path(), case.rules, false);
                let taken = files.snapshot();
                let taken = taken.unwrap_or_else(|error| panic!("{what}, {restart}: {error}"));
                let expected = expected.iter();
                let expected = expected.map(|(path, bytes)| ((*path).into(), (*bytes).into()));
                assert_eq!(
                    files.reported(&taken),
                    expected.collect(),
                    "{what}, {restart}"
                );
                let is_new = files.is_there(InodeId::ROOT, "new");
                assert_eq!(is_new, how == "written and renamed", "{what}, {restart}");
                assert_eq!(is_set_aside(&files, "built"), case.has_file, "{what}");
                assert!(!files.overlay.has_restored_pending(), "{what}, {restart}");
            }
        }
    }
}

/// An earlier version left the record of the directory in the index, and
/// renamed it with the file.
#[test]
fn what_an_index_has_below_a_file_is_set_aside() {
    let edited: fn(&Files) = |files| files.write("deep", 0, b"MY");
    type Left = (&'static str, fn(&Files), &'static str);
    let changes: [Left; 4] = [
        ("deep", edited, "MY the tree"),
        ("new", |files| files.create("", "new", b"mine"), "mine"),
        (
            "ignored.o",
            |files| files.create("", "ignored.o", b"mine"),
            "",
        ),
        ("link", |files| files.symlink("link", "target"), "-> target"),
    ];
    for (name, change, reported) in changes {
        let dir = tempfile::tempdir().unwrap();
        let files = start(dir.path(), RULES, false);
        change(&files);
        mkdir(&files, "", "sub");
        mkdir(&files, "sub", "empty");
        files.create("sub", "out", b"built");
        drop(files);
        let index = dir.path().join("overlay/index");
        let mut index = std::fs::File::options().append(true).open(index).unwrap();
        writeln!(index, "mv\tsub\t{name}/sub").unwrap();
        drop(index);
        for restart in 1..=2 {
            let files = start(dir.path(), RULES, false);
            let taken = files.snapshot();
            let taken = taken.unwrap_or_else(|error| panic!("{name}, {restart}: {error}"));
            let expected = [(name, reported)].into_iter();
            let expected = expected.filter(|(_, bytes)| !bytes.is_empty());
            let expected = expected.map(|(path, bytes)| (path.to_owned(), bytes.to_owned()));
            assert_eq!(
                files.reported(&taken),
                expected.collect(),
                "{name}, {restart}"
            );
            if name == "ignored.o" {
                assert_eq!(files.content(name), "mine");
            }
            assert!(is_set_aside(&files, "built"), "{name}, {restart}");
            assert!(!files.overlay.has_restored_pending(), "{name}, {restart}");
        }
    }
}

/// The records that are set aside: where each entry was.
fn set_aside(files: &Files) -> Vec<String> {
    let records = files.overlay.classifier().records().into_keys();
    let records = records.filter(|path| is_aside(path));
    // `/aside-<number>`, where it was, where else it may go, and what is below.
    let origin = |path: String| {
        let fields: Vec<&str> = path.split('\0').collect();
        format!("{}{}", fields[1], fields[3])
    };
    records.map(origin).collect()
}

/// The records say what the bytes were until these are in `lost-*`. They name
/// no path of the mount, where the file is now.
#[test]
fn an_ignored_file_that_cannot_be_set_aside_keeps_its_record() {
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path(), RULES, true);
    mkdir(&files, "deep", "sub");
    files.create("deep/sub", "out", b"built");
    fail_lost_dirs(true);
    check_out_the_file(&files, RULES);
    fail_lost_dirs(false);
    assert_eq!(records(&files), Vec::<String>::new());
    assert_eq!(set_aside(&files), ["deep/sub/out"]);
    assert!(!is_set_aside(&files, "built"));
    let data = files.overlay.state_dir().join("overlay/data");
    let data = std::fs::read_dir(data).unwrap();
    let bytes = data.map(|file| std::fs::read(file.unwrap().path()).unwrap());
    assert!(bytes.into_iter().any(|bytes| bytes == b"built"));
    files.write("deep", 0, b"MY");
    drop(files);
    let files = start(dir.path(), RULES, false);
    let taken = files.snapshot().unwrap();
    assert_eq!(files.reported(&taken), map([("deep", "MY the tree")]));
    assert!(is_set_aside(&files, "built"));
    assert_eq!(records(&files), ["deep"]);
}

/// What could not be set aside belongs to its old path alone, whatever is done
/// to the file that is there now. A start keeps it in `lost-*`, or shows it
/// where it was if nothing else is there any more.
#[test]
fn what_could_not_be_set_aside_follows_no_other_name() {
    /// Commits what there is, without `deep`.
    fn remove(files: &Files) {
        files.unlink("", "deep").unwrap();
        let taken = files.snapshot().unwrap();
        let cas = files.cas();
        let root = cas.insert_tree(vec![file(cas, ".gitignore", RULES.as_bytes())]);
        files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    }
    /// `deep` is a directory again, with the same names in it.
    fn remake(files: &Files) {
        remove(files);
        mkdir(files, "", "deep");
        mkdir(files, "deep", "sub");
        files.create("deep/sub", "out", b"again");
    }
    type Done = (&'static str, fn(&Files), bool, Reported);
    let changes: [Done; 6] = [
        ("nothing", |_| {}, true, &[]),
        // The tree has its content: it is back at its old name.
        ("renamed", |files| files.rename("deep", "new"), true, &[]),
        (
            "written and exchanged",
            |files| {
                files.write("deep", 0, b"MY");
                files.create("", "other", b"mine");
                files.exchange("deep", "other");
            },
            true,
            &[("deep", "mine"), ("other", "MY the tree")],
        ),
        (
            // Refused, as for every file that is as in the tree: the old
            // records do not count as a change of it.
            "not exchanged",
            |files| {
                files.create("", "other", b"mine");
                assert_eq!(files.try_exchange("deep", "other"), libc::EXDEV);
            },
            true,
            &[("other", "mine")],
        ),
        ("removed", remove, false, &[]),
        ("made again", remake, false, &[]),
    ];
    for (how, change, has_file, expected) in changes {
        for compact in [false, true] {
            let what = format!("{how}, compacted: {compact}");
            let dir = tempfile::tempdir().unwrap();
            let files = start(dir.path(), RULES, true);
            mkdir(&files, "deep", "sub");
            files.create("deep/sub", "out", b"built");
            fail_lost_dirs(true);
            check_out_the_file(&files, RULES);
            fail_lost_dirs(false);
            change(&files);
            if compact {
                for _ in 0..5 {
                    files.create("", "gone.o", b"");
                    files.unlink("", "gone.o").unwrap();
                }
                let index = dir.path().join("overlay/index");
                let lines = || std::fs::read_to_string(&index).unwrap().lines().count();
                let before = lines();
                files.overlay.classifier().set_compaction_slack(0);
                files.overlay.compact_index();
                assert!(lines() < before, "{what}: {} of {before}", lines());
            }
            drop(files);
            for restart in 1..=2 {
                let what = format!("{what}, restart {restart}");
                let files = Files::start_with(dir.path(), |cas| {
                    let mut entries = entries(cas, RULES, false);
                    entries.truncate(if has_file { 2 } else { 1 });
                    entries
                });
                files.overlay.apply_settings(&Settings::default());
                let taken = files.snapshot();
                let taken = taken.unwrap_or_else(|error| panic!("{what}: {error}"));
                let expected = expected.iter();
                let expected = expected.map(|(path, bytes)| ((*path).into(), (*bytes).into()));
                assert_eq!(files.reported(&taken), expected.collect(), "{what}");
                assert!(!files.is_there(InodeId::ROOT, "new"), "{what}: `new`");
                match how {
                    "removed" => assert_eq!(files.content("deep/sub/out"), "built", "{what}"),
                    "made again" => assert_eq!(files.content("deep/sub/out"), "again", "{what}"),
                    "written and exchanged" => assert_eq!(files.content("deep"), "mine", "{what}"),
                    _ => assert_eq!(files.content("deep"), "of the tree", "{what}"),
                }
                assert_eq!(is_set_aside(&files, "built"), how != "removed", "{what}");
                assert!(!files.overlay.has_restored_pending(), "{what}");
            }
        }
    }
}

/// The same for a symlink, of which nothing but the record is there: the start
/// keeps its target, and says where it was.
#[test]
fn a_symlink_that_could_not_be_set_aside_is_kept_with_its_path() {
    for write in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = start(dir.path(), RULES, true);
        mkdir(&files, "deep", "sub");
        files.symlink("link.o", "TARGET");
        files.rename("link.o", "deep/sub/link.o");
        fail_lost_dirs(true);
        check_out_the_file(&files, RULES);
        fail_lost_dirs(false);
        assert_eq!(records(&files), Vec::<String>::new());
        assert_eq!(set_aside(&files), ["deep/sub/link.o"]);
        if write {
            files.write("deep", 0, b"MY");
        }
        drop(files);
        let files = start(dir.path(), RULES, false);
        files.snapshot().unwrap();
        assert_eq!(set_aside(&files), Vec::<String>::new());
        let lost = std::fs::read_dir(dir.path()).unwrap().map(Result::unwrap);
        let lost = lost.filter(|entry| entry.file_name().to_string_lossy().starts_with("lost-"));
        let origins = lost.map(|lost| std::fs::read_to_string(lost.path().join("origins")));
        let origins: Vec<String> = origins.map(Result::unwrap).collect();
        let line = "symlink\tdeep/sub/link.o\tTARGET\t0\n";
        assert_eq!(origins, [line], "written: {write}");
    }
}
