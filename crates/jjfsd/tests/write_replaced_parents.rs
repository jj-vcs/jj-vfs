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

//! The user put a directory in the place of a tracked file, and no commit has
//! it yet. After a restart the file is back, as nothing on disk says that it is
//! gone. What was in the directory has no place then. It goes to `lost-*`,
//! where `origins` has the path of each, and nothing fails because of it.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::types::FileType;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use write_support_dirs::Mount;

const RULES: &str = "*.env\n";

/// Every file under a `lost-` directory of `state_dir`, by its path there, with
/// its text.
fn lost(state_dir: &Path) -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut open: Vec<_> = std::fs::read_dir(state_dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("lost-"))
        .map(|entry| (entry.path(), String::new()))
        .collect();
    while let Some((dir, above)) = open.pop() {
        for entry in std::fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let path = format!("{above}{}", entry.file_name().to_string_lossy());
            if entry.file_type().unwrap().is_dir() {
                open.push((entry.path(), format!("{path}/")));
            } else {
                found.push((path, std::fs::read_to_string(entry.path()).unwrap()));
            }
        }
    }
    found
}

/// The bytes in `lost-*` that `origins` says were at `path`.
fn lost_at(state_dir: &Path, path: &str) -> Vec<String> {
    let lost = lost(state_dir);
    let origins = lost.iter().filter(|(name, _)| name == "origins");
    let lines = origins.flat_map(|(_, text)| text.lines());
    let fields = lines.map(|line| line.split('\t').collect::<Vec<_>>());
    let here = fields.filter_map(|fields| match fields[..] {
        ["symlink", at, target, _] if at == path => Some(format!("-> {target}")),
        [file, _, at] if at == path => {
            let kept = lost.iter().find(|(name, _)| name == file);
            kept.map(|(_, text)| text.clone())
        }
        _ => None,
    });
    here.collect()
}

fn state_dir(m: &Mount) -> &Path {
    m.env.state_dir.path()
}

/// `a.txt`, a file of the tree, is a directory with what `fill` makes in it.
fn replaced(fill: impl FnOnce(&Mount)) -> (Mount, TreeId) {
    let (cas, root) = write_support_dirs::fixture_with_rules(RULES);
    let m = Mount::new(cas, root.clone());
    m.unlink("a.txt");
    m.mkdir("a.txt");
    fill(&m);
    (m, root)
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap().map(Result::unwrap) {
        let (path, to) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&path, &to);
        } else if entry.file_type().unwrap().is_file() {
            std::fs::copy(path, to).unwrap();
        }
    }
}

type Fill = fn(&Mount);

/// What was made, where, and as [`lost_at`] shows it.
const LEFT: [(Fill, &str, &str); 4] = [
    (|m| m.write("a.txt/h.env", b"H"), "a.txt/h.env", "H"),
    (
        |m| {
            m.mkdir("a.txt/sub");
            m.mkdir("a.txt/sub/deep");
            m.write("a.txt/sub/deep/h.env", b"H");
        },
        "a.txt/sub/deep/h.env",
        "H",
    ),
    // An ignored directory has a record, too.
    (
        |m| {
            m.mkdir("a.txt/d.env");
            m.write("a.txt/d.env/file", b"H");
        },
        "a.txt/d.env/file",
        "H",
    ),
    (|m| m.symlink("a.txt/l.env", "T"), "a.txt/l.env", "-> T"),
];

#[test]
fn a_snapshot_after_the_restart_goes_on_and_the_path_is_kept() {
    for (fill, path, expected) in LEFT {
        for snapshot_before in [false, true] {
            let (m, root) = replaced(fill);
            if snapshot_before {
                m.handler().snapshot().unwrap();
            }
            let m = m.crash(root);
            for _ in 0..3 {
                let taken = m.handler().snapshot();
                let taken = taken.unwrap_or_else(|error| panic!("{path}: {error:?}"));
                assert_eq!(taken.entries, [], "{path}");
            }
            assert_eq!(m.read("a.txt"), b"alpha");
            let dir = state_dir(&m);
            assert_eq!(lost_at(dir, path), [expected], "{path}: {:?}", lost(dir));
            assert_eq!(m.handler().changed_entry_count().unwrap(), 0);
        }
    }
}

/// The tree has a symlink there, to a directory.
#[test]
fn nothing_is_looked_for_behind_a_symlink_of_the_tree() {
    let (cas, _) = write_support_dirs::fixture();
    let dir = cas.insert_tree(vec![write_support_dirs::file("x", cas.insert_file(b"x"))]);
    let root = cas.insert_tree(vec![
        write_support_dirs::file(".gitignore", cas.insert_file(RULES.as_bytes())),
        write_support_dirs::tree("dir", dir),
        write_support_dirs::symlink("link", cas.insert_symlink("dir")),
    ]);
    let m = Mount::new(cas, root.clone());
    m.unlink("link");
    m.mkdir("link");
    m.write("link/h.env", b"H");
    let m = m.crash(root);
    for _ in 0..2 {
        assert_eq!(m.handler().snapshot().unwrap().entries, []);
    }
    assert_eq!(m.list("dir"), ["x"]);
    assert_eq!(lost_at(state_dir(&m), "link/h.env"), ["H"]);
}

/// Nothing has looked at the workspace before it. The new commit has the
/// directory, but it is too late: the start is on the old one.
#[test]
fn a_checkout_after_the_restart_goes_on_and_the_path_is_kept() {
    for (fill, path, expected) in LEFT {
        for as_directory in [false, true] {
            let (m, root) = replaced(fill);
            let cas = m.env.cas.clone();
            let other = if as_directory {
                let new = write_support_dirs::file("new", cas.insert_file(b"new"));
                let dir = cas.insert_tree(vec![new]);
                cas.insert_tree(vec![write_support_dirs::tree("a.txt", dir)])
            } else {
                let new = write_support_dirs::file("a.txt", cas.insert_file(b"other"));
                cas.insert_tree(vec![new])
            };
            let m = m.crash(root);
            let done = m.handler().checkout(&other, None);
            done.unwrap_or_else(|error| panic!("{path}: {error:?}"));
            if as_directory {
                assert_eq!(m.list("a.txt"), ["new"]);
            } else {
                assert_eq!(m.read("a.txt"), b"other");
            }
            let dir = state_dir(&m);
            assert_eq!(lost_at(dir, path), [expected], "{path}: {:?}", lost(dir));
        }
    }
}

/// The other name has a place, and the bytes stay with it.
#[test]
fn a_linked_file_stays_where_it_still_has_a_name() {
    let (m, root) = replaced(|m| {
        m.write("keep.env", b"H");
        m.link("keep.env", "a.txt/h.env").unwrap();
    });
    let m = m.crash(root.clone());
    m.handler().snapshot().unwrap();
    assert_eq!(m.read("keep.env"), b"H");
    assert_eq!(lost(state_dir(&m)), []);
    let m = m.restart(root);
    assert_eq!(m.read("keep.env"), b"H");
}

/// One file with two paths.
#[test]
fn a_linked_file_without_any_place_is_kept_with_both_names() {
    let (m, root) = replaced(|m| {
        m.write("a.txt/h.env", b"H");
        m.mkdir("a.txt/sub");
        m.link("a.txt/h.env", "a.txt/sub/i.env").unwrap();
    });
    let m = m.crash(root);
    m.handler().snapshot().unwrap();
    let dir = state_dir(&m);
    for path in ["a.txt/h.env", "a.txt/sub/i.env"] {
        assert_eq!(lost_at(dir, path), ["H"], "{path}: {:?}", lost(dir));
    }
    assert_eq!(lost(dir).len(), 2, "{:?}", lost(dir));
}

/// jjfsd is killed at each step. Then the next start still finds it.
#[test]
fn a_kill_while_it_is_set_aside_loses_neither_bytes_nor_path() {
    for (fill, path, expected) in LEFT {
        let (m, root) = replaced(fill);
        let m = m.crash(root.clone());
        let copies = Arc::new(Mutex::new(Vec::new()));
        let (made, from) = (copies.clone(), state_dir(&m).to_owned());
        m.env.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point.starts_with("lose:") {
                let copy = tempfile::tempdir().unwrap();
                copy_dir(&from, copy.path());
                made.lock().unwrap().push((point.to_owned(), copy));
            }
        })));
        m.handler().snapshot().unwrap();
        m.env.overlay.set_test_hook(None);
        let copies = std::mem::take(&mut *copies.lock().unwrap());
        let points: Vec<_> = copies.iter().map(|(point, _)| point.clone()).collect();
        assert_eq!(
            points,
            ["lose:planned", "lose:noted", "lose:moved", "lose:forgotten"]
        );
        for (point, copy) in copies {
            let m = Mount::over(m.env.cas.clone(), root.clone(), copy);
            m.handler().snapshot().unwrap();
            let kept = lost_at(state_dir(&m), path);
            assert!(!kept.is_empty(), "{point}: {:?}", lost(state_dir(&m)));
            assert!(
                kept.iter().all(|kept| kept == expected),
                "{point}: {kept:?}"
            );
        }
    }
}

/// Nothing can be put into `lost-*`. The work goes on, the record stays, and
/// the next start with room keeps it.
#[test]
fn a_full_disk_removes_nothing() {
    for (fill, path, expected) in LEFT {
        let (m, root) = replaced(fill);
        let m = m.crash(root.clone());
        m.env.overlay.set_compaction_slack(0);
        jjfsd::overlay::fail_lost_dirs(true);
        let taken = m.handler().snapshot();
        // Rewritten, the index still has it.
        for n in 0..20 {
            m.write(&format!("{n}.env"), b"t");
            m.unlink(&format!("{n}.env"));
        }
        m.write("visible", b"new");
        let again = m.handler().snapshot();
        jjfsd::overlay::fail_lost_dirs(false);
        assert_eq!(taken.unwrap().entries, [], "{path}");
        again.unwrap();
        assert_eq!(lost(state_dir(&m)), []);
        let m = m.crash(root);
        m.handler().snapshot().unwrap();
        let dir = state_dir(&m);
        assert_eq!(lost_at(dir, path), [expected], "{path}: {:?}", lost(dir));
    }
}

/// A checkout brings something else for each of these names. `(what was there,
/// where, as [`lost_at`] shows it)`.
const TAKEN: [(Fill, &str, &str); 5] = [
    (|m| m.symlink("x.env", "T"), "x.env", "-> T"),
    (|m| m.write("y.env", b"H"), "y.env", "H"),
    (
        |m| {
            m.mkdir("z.env");
            m.symlink("z.env/link", "T");
        },
        "z.env/link",
        "-> T",
    ),
    (
        |m| {
            m.mkdir("z.env");
            m.mkdir("z.env/sub");
            m.write("z.env/sub/file", b"H");
        },
        "z.env/sub/file",
        "H",
    ),
    // One file with two names below.
    (
        |m| {
            m.mkdir("z.env");
            m.write("z.env/one", b"H");
            m.link("z.env/one", "z.env/two").unwrap();
        },
        "z.env/two",
        "H",
    ),
];

/// With what `fill` makes, and a tree that has something else for each name.
fn about_to_be_taken(fill: Fill) -> (Mount, [TreeId; 2]) {
    let (cas, root) = write_support_dirs::fixture_with_rules(RULES);
    let other = cas.insert_tree(vec![
        write_support_dirs::file(".gitignore", cas.insert_file(RULES.as_bytes())),
        write_support_dirs::file("x.env", cas.insert_file(b"x")),
        write_support_dirs::tree("y.env", {
            cas.insert_tree(vec![write_support_dirs::file("in", cas.insert_file(b"y"))])
        }),
        write_support_dirs::file("z.env", cas.insert_file(b"z")),
    ]);
    let m = Mount::new(cas, root.clone());
    fill(&m);
    m.handler().snapshot().unwrap();
    (m, [root, other])
}

/// What is at `path` now, as [`lost_at`] shows it.
fn in_place(m: &Mount, path: &str) -> Option<String> {
    let mut at = String::new();
    for name in path.split('/') {
        if !at.is_empty() && m.attr(&at).kind != FileType::Directory {
            return None;
        }
        if !m.list(&at).contains(&name.to_owned()) {
            return None;
        }
        at = if at.is_empty() {
            name.to_owned()
        } else {
            format!("{at}/{name}")
        };
    }
    let ino = m.ino(path);
    match m.attr(path).kind {
        FileType::Symlink => {
            let target = m.fs.readlink(write_support::owner(), ino).unwrap();
            Some(format!("-> {}", target.to_str().unwrap()))
        }
        FileType::RegularFile => Some(String::from_utf8(m.read(path)).unwrap()),
        _ => None,
    }
}

/// jjfsd is killed at each step of a checkout that takes the place. The next
/// start is on the old commit or on the new one.
#[test]
fn a_kill_in_a_checkout_that_takes_a_place_loses_neither_bytes_nor_path() {
    for (fill, path, expected) in TAKEN {
        let (m, roots) = about_to_be_taken(fill);
        let copies = Arc::new(Mutex::new(Vec::new()));
        let (made, from) = (copies.clone(), state_dir(&m).to_owned());
        m.env.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point.starts_with("lose:") {
                let copy = [(); 2].map(|()| {
                    let copy = tempfile::tempdir().unwrap();
                    copy_dir(&from, copy.path());
                    copy
                });
                made.lock().unwrap().push((point.to_owned(), copy));
            }
        })));
        m.handler().checkout(&roots[1], None).unwrap();
        m.env.overlay.set_test_hook(None);
        assert_eq!(lost_at(state_dir(&m), path), [expected], "{path}");
        let copies = std::mem::take(&mut *copies.lock().unwrap());
        assert!(copies.len() >= 3, "{path}: {}", copies.len());
        for (point, copy) in copies {
            for (root, copy) in roots.iter().zip(copy) {
                let m = Mount::over(m.env.cas.clone(), root.clone(), copy);
                m.handler().snapshot().unwrap();
                let mut kept = lost_at(state_dir(&m), path);
                let there = in_place(&m, path);
                let what = format!(
                    "{path}, {point}, {root:?}: {there:?}, {:?}",
                    lost(state_dir(&m))
                );
                // The new commit can have a file of its own there.
                if root == &roots[0] {
                    assert!(
                        there.as_deref().is_none_or(|there| there == expected),
                        "{what}"
                    );
                }
                kept.extend(there.filter(|there| there == expected));
                assert!(!kept.is_empty(), "{what}");
                assert!(kept.iter().all(|kept| kept == expected), "{what}");
            }
        }
    }
}

/// Nothing can be put into `lost-*` during the checkout. The next start with
/// room does it.
#[test]
fn a_checkout_on_a_full_disk_that_takes_a_place_loses_nothing() {
    for (fill, path, expected) in TAKEN {
        let (m, [_, other]) = about_to_be_taken(fill);
        jjfsd::overlay::fail_lost_dirs(true);
        let done = m.handler().checkout(&other, None);
        let after = m.handler().snapshot();
        jjfsd::overlay::fail_lost_dirs(false);
        done.unwrap();
        assert_eq!(after.unwrap().entries, [], "{path}");
        assert_eq!(lost(state_dir(&m)), [], "{path}");
        let m = m.crash(other);
        m.handler().snapshot().unwrap();
        let dir = state_dir(&m);
        assert_eq!(lost_at(dir, path), [expected], "{path}: {:?}", lost(dir));
    }
}
