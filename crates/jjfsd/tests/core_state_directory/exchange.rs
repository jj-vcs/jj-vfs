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

//! Exchanges of two names on the target dispatcher, compared with the default
//! jjfsd.

use core_vfs::core_vfs::types::RenameFlags;

use super::rename::*;
use super::*;

pub(super) const SWAP: RenameFlags = RenameFlags::EXCHANGE;

const ENTRIES: [&str; 16] = [
    "one.o",
    "soft.o",
    "target",
    "target/sub",
    "target/empty",
    "new.txt",
    "soft",
    "newdir",
    "empty",
    "src/keep.o",
    "src/lib.rs",
    "src/main.rs",
    "a.txt",
    "link",
    "src/deep",
    "src",
];

/// As in the tree, so in no record: after a crash it is where the tree has it.
const OF_THE_TREE: [&str; 5] = ["src/main.rs", "a.txt", "link", "src/deep", "src"];

/// Every entry with every other one: as with the default jjfsd, but what the
/// tree has is not exchanged with what only this mount has. After a crash one
/// of them would be at neither name.
#[test]
fn every_exchange_is_as_with_the_default_jjfsd_and_survives_a_crash() {
    let _recording =
        set_aside::recording("every_exchange_is_as_with_the_default_jjfsd_and_survives_a_crash");
    let (cas, root) = fixture_with_rules(RULES);
    let (mut done, mut refused, mut wrong) = (0, 0, Vec::new());
    let mut texts = [String::new(), String::new()];
    for a in ENTRIES {
        for b in ENTRIES.into_iter().filter(|b| *b != a) {
            let legacy = Mount::new(cas.clone(), root.clone());
            let state = tempfile::tempdir().unwrap();
            let ours = Target::start(&cas, &root, state.path());
            let mut before = Shown::new();
            let mixed = OF_THE_TREE.contains(&a) != OF_THE_TREE.contains(&b);
            // The one difference, on purpose: the default exchanges these.
            let on_purpose = format!("# {a} <-> {b}: only the default exchanges them\n");
            let mut sides = texts.iter_mut();
            let seen = [&legacy as &dyn Side, &ours].map(|side| {
                populate(side);
                let old = lines(side);
                before = side.view();
                let (numbers, changes) = ([a, b].map(|it| side.number(it)), side.changes());
                let answer = side.mv(a, b, SWAP);
                if answer == 0 {
                    assert_eq!([b, a].map(|it| side.number(it)), numbers, "{a} <-> {b}");
                }
                let shown = side.view();
                let hidden: Vec<_> = shown.keys().map(|path| side.hidden(path)).collect();
                let changed = side.changes() > changes;
                let (text, is_ours) = (sides.next().unwrap(), sides.len() == 0);
                if mixed && answer == if is_ours { libc::EXDEV } else { 0 } {
                    *text += &on_purpose;
                } else {
                    *text += &format!("# {a} <-> {b}: {answer}, a change: {changed}\n");
                    *text += &difference(&old, &lines(side));
                }
                (answer, shown, hidden, changed)
            });
            if mixed && seen[0].0 == 0 {
                refused += 1;
                if (seen[1].0, &seen[1].1, seen[1].3) != (libc::EXDEV, &before, false) {
                    wrong.push(format!("{a} <-> {b}: {}, not EXDEV", seen[1].0));
                }
                continue;
            }
            if seen[0] != seen[1] {
                wrong.push(format!("{a} <-> {b}: {} / {}", seen[0].0, seen[1].0));
                continue;
            }
            if seen[1].0 != 0 {
                continue;
            }
            done += 1;
            let left = copy(state.path());
            let after = Target::start(&cas, &root, left.path()).show();
            for (path, (kind, _, _, bytes)) in &seen[1].1 {
                // The tree's own file is back at its name. What was below that
                // name, and a symlink there, is set aside, as by the default.
                let mut above = path.match_indices('/').map(|(end, _)| &path[..end]);
                let of_a_file = |path: &str| ["src/lib.rs", "a.txt", "link"].contains(&path);
                if in_tree(bytes) || kind == "Symlink" && of_a_file(path) {
                    continue;
                }
                let there = after.get(path).map(|(.., found)| found) == Some(bytes);
                let aside = above.any(of_a_file) && lost(left.path()).contains(bytes);
                if !there && !aside {
                    wrong.push(format!("{a} <-> {b}: {path} is not there after a crash"));
                }
            }
            let after = same_in_both(&cas, &root, state.path());
            let after = after_a_crash(&seen[1].1, &after);
            texts.iter_mut().for_each(|text| *text += &after);
        }
    }
    both_as_recorded("exchanges", &texts);
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    assert!(done > 80 && refused > 60, "{done}, {refused}");
}

#[test]
fn a_refused_exchange_changes_nothing() {
    let (cas, root) = fixture_with_rules(RULES);
    let legacy = Mount::new(cas.clone(), root.clone());
    let state = tempfile::tempdir().unwrap();
    let ours = Target::start(&cas, &root, state.path());
    populate(&legacy);
    populate(&ours);
    let index = fs::read(state.path().join("overlay/index")).unwrap();
    let (before, changes) = (ours.show(), ours.generation());
    for (a, b, flags, errno) in [
        ("none", "new.txt", SWAP, libc::ENOENT),
        ("new.txt", "none", SWAP, libc::ENOENT),
        (
            "new.txt",
            "new2.txt",
            SWAP | RenameFlags::NOREPLACE,
            libc::EINVAL,
        ),
        (
            "new.txt",
            "new2.txt",
            SWAP | RenameFlags::WHITEOUT,
            libc::EINVAL,
        ),
        ("src", "src/deep", SWAP, libc::EINVAL),
        ("src/deep", "src", SWAP, libc::EINVAL),
        ("src", "src/lib.rs", SWAP, libc::EINVAL),
        ("src/lib.rs", "src", SWAP, libc::EINVAL),
        ("new.txt", "new.txt", SWAP, 0),
    ] {
        let what = format!("{a} <-> {b}, {flags:?}");
        assert_eq!(ours.mv(a, b, flags), errno, "{what}");
        assert_eq!(ours.show(), before, "{what}");
        assert_eq!(legacy.mv(a, b, flags), errno, "the default, {what}");
    }
    assert_eq!(ours.generation(), changes);
    let now = fs::read(state.path().join("overlay/index")).unwrap();
    assert_eq!(now, index);
}

/// After a crash a directory of the tree is back at its name, but an edit below
/// it would stay where it moved to: on the file of the other directory.
#[test]
fn directories_of_the_tree_with_an_edit_below_are_not_exchanged() {
    use super::write_support_dirs::file;
    use super::write_support_dirs::tree;
    let cas = Arc::new(FakeCas::new());
    let of = |bytes: &[u8]| {
        let (f, g) = (cas.insert_file(bytes), cas.insert_file(b"g"));
        let below = cas.insert_tree(vec![file("f", f)]);
        cas.insert_tree(vec![tree("below", below), file("g", g)])
    };
    let (x, y) = (of(b"xf"), of(b"yf"));
    let rules = file(".gitignore", cas.insert_file(RULES.as_bytes()));
    let root = cas.insert_tree(vec![rules, tree("x", x), tree("y", y)]);
    let edits: [&[&str]; 3] = [&["x/below/f"], &["y/g"], &["x/below/f", "y/g"]];
    for edited in edits {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        for path in edited {
            target.write(path, 0, path.as_bytes());
        }
        let (before, changes) = (target.show(), target.generation());
        assert_eq!(target.mv("x", "y", SWAP), libc::EXDEV, "{edited:?}");
        assert_eq!(
            (target.show(), target.generation()),
            (before.clone(), changes)
        );
        let left = copy(state.path());
        let after = Target::start(&cas, &root, left.path());
        assert_eq!(content(&after.show()), content(&before), "{edited:?}");
    }
    // Without one nothing moves that a crash could leave behind.
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let before = target.show();
    assert_eq!(target.mv("x", "y", SWAP), 0);
    assert_eq!(target.read("x/below/f").unwrap(), b"yf");
    let left = copy(state.path());
    let after = Target::start(&cas, &root, left.path());
    assert_eq!(content(&after.show()), content(&before));
}

/// Pairs of which each has a record, or holds what has, and so is found after a
/// crash.
const RECORDED: [(&str, &str); 9] = [
    ("one.o", "two.o"),
    ("one.o", "soft.o"),
    ("one.o", "new.txt"),
    ("new.txt", "new2.txt"),
    ("new.txt", "src/lib.rs"),
    ("target", "one.o"),
    ("target/sub", "newdir"),
    ("target/sub", "target/out"),
    ("newdir", "target"),
];

fn exchanged(before: &Shown, (a, b): (&str, &str)) -> Shown {
    let moved = |path: &str| {
        for (from, to) in [(a, b), (b, a)] {
            if path == from {
                return to.to_owned();
            }
            if let Some(rest) = path.strip_prefix(&format!("{from}/")) {
                return format!("{to}/{rest}");
            }
        }
        path.to_owned()
    };
    before
        .iter()
        .map(|(path, it)| (moved(path), it.clone()))
        .collect()
}

/// The one append is cut, as a power loss can. Each program finds
/// the old names or the new ones.
#[test]
fn an_exchange_that_is_cut_anywhere_happened_or_not() {
    let (cas, root) = fixture_with_rules(RULES);
    for pair in RECORDED {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        populate(&target);
        let index = |dir: &Path| dir.join("overlay/index");
        let (before, old) = (target.show(), fs::read(index(state.path())).unwrap());
        assert_eq!(target.mv(pair.0, pair.1, SWAP), 0, "{pair:?}");
        assert_eq!(target.show(), exchanged(&before, pair), "{pair:?}");
        let new = fs::read(index(state.path())).unwrap();
        assert!(new.starts_with(&old));
        // A file at a name of the tree brings the old content back, if it left.
        let with_tree = |shown: &Shown| content(&without_empty(shown));
        let (before, after) = (with_tree(&before), with_tree(&target.show()));
        let (mut olds, mut news) = (0, 0);
        let line_ends =
            |cut: &usize| new[..*cut].ends_with(b"\n") || new[*cut..].starts_with(b"\n");
        // Every byte of one of them: another cut in a line is like these.
        let every = pair == RECORDED[0];
        for cut in (old.len()..=new.len()).filter(|cut| every || line_ends(cut)) {
            let left = copy(state.path());
            fs::write(index(left.path()), &new[..cut]).unwrap();
            let shown = content(&same_in_both(&cas, &root, left.path()));
            let what = format!("{pair:?} at {cut} of {}..{}", old.len(), new.len());
            assert!(shown == before || shown == after, "{what}: {shown:#?}");
            olds += usize::from(shown == before);
            news += usize::from(shown == after);
        }
        assert!(olds > 0 && news > 0, "{pair:?}: {olds} old, {news} new");
    }
}

/// Names and bytes: jj has no modes, but whether a file can be run.
fn content(shown: &Shown) -> Vec<(String, Vec<u8>)> {
    let entries = shown.iter();
    entries
        .map(|(path, (.., bytes))| (path.clone(), bytes.clone()))
        .collect()
}

#[test]
fn an_exchange_that_cannot_be_recorded_does_not_happen() {
    let (cas, root) = fixture_with_rules(RULES);
    for pair in RECORDED {
        for short in [false, true] {
            let state = tempfile::tempdir().unwrap();
            let target = Target::start(&cas, &root, state.path());
            populate(&target);
            let before = (target.show(), target.generation());
            if short {
                target.overlay.short_index_appends(1);
            } else {
                target.overlay.fail_index_appends(1);
            }
            assert_eq!(target.mv(pair.0, pair.1, SWAP), libc::ENOSPC, "{pair:?}");
            target.overlay.fail_index_appends(0);
            assert_eq!((target.show(), target.generation()), before, "{pair:?}");
            let shown = same_in_both(&cas, &root, state.path());
            assert_eq!(
                content(&shown),
                content(&without_empty(&before.0)),
                "{pair:?}"
            );
            assert_eq!(target.mv(pair.0, pair.1, SWAP), 0, "{pair:?}");
            assert_eq!(target.show(), exchanged(&before.0, pair), "{pair:?}");
        }
    }
}

#[test]
fn a_panic_in_an_exchange_ends_the_changes_and_loses_nothing() {
    let (cas, root) = fixture_with_rules(RULES);
    for pair in RECORDED {
        for (at, step) in STEPS.into_iter().enumerate() {
            let state = tempfile::tempdir().unwrap();
            let target = Target::start(&cas, &root, state.path());
            populate(&target);
            let before = target.show();
            target.overlay.set_test_hook(Some(Arc::new(move |point| {
                assert!(point != step, "on purpose");
            })));
            let what = format!("{pair:?} at {step}");
            assert_eq!(target.mv(pair.0, pair.1, SWAP), libc::EIO, "{what}");
            target.overlay.set_test_hook(None);
            assert_eq!(target.mv("a.txt", "b.txt", PLAIN), libc::EROFS);
            assert_eq!(target.read("src/deep/x").unwrap(), b"x");
            drop(target);
            let whole = if at == 0 {
                before
            } else {
                exchanged(&before, pair)
            };
            let shown = same_in_both(&cas, &root, state.path());
            assert_eq!(content(&shown), content(&without_empty(&whole)), "{what}");
        }
    }
}

/// A handle, and every later change, stays with the file and not the name.
#[test]
fn exchanged_files_are_changed_where_they_are_now() {
    let (cas, root) = fixture_with_rules(RULES);
    let flags = OpenFlags::new(libc::O_RDWR);
    // What is exchanged, and two files with where they are then.
    for (a, b, files) in [
        (
            "one.o",
            "new.txt",
            [("one.o", "new.txt"), ("new.txt", "one.o")],
        ),
        (
            "a.txt",
            "src/main.rs",
            [("a.txt", "src/main.rs"), ("src/main.rs", "a.txt")],
        ),
        (
            "new.txt",
            "src/lib.rs",
            [("new.txt", "src/lib.rs"), ("src/lib.rs", "new.txt")],
        ),
        (
            "newdir",
            "target",
            [
                ("newdir/in.txt", "target/in.txt"),
                ("target/out", "newdir/out"),
            ],
        ),
        (
            "src",
            "a.txt",
            [("src/main.rs", "a.txt/main.rs"), ("a.txt", "src")],
        ),
    ] {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        populate(&target);
        let (ws, op) = (&target.workspace, &target.op);
        let open = files.map(|(path, now)| {
            let (ino, bytes) = (target.ino(path), target.read(path).unwrap());
            (ino, ws.open(op, ino, flags).unwrap().fh, bytes, now)
        });
        assert_eq!(target.mv(a, b, SWAP), 0, "{a} <-> {b}");
        let mut expected = Vec::new();
        for (ino, fh, mut bytes, now) in open {
            wait(ws.write(op, ino, fh, 0, b"H", flags)).unwrap();
            ws.release(op, ino, fh).unwrap();
            assert_eq!(target.ino(now), ino);
            target.write(now, bytes.len() as u64, b"more");
            bytes[0] = b'H';
            bytes.extend(b"more");
            expected.push((now, bytes));
        }
        let left = copy(state.path());
        let after = Target::start(&cas, &root, left.path()).show();
        for (now, bytes) in &expected {
            assert_eq!(target.read(now).unwrap(), *bytes, "{now}");
            // Below a file of the tree, or where it has a directory, they are
            // set aside.
            let found = after
                .get::<str>(now)
                .is_some_and(|(.., found)| found == bytes);
            let aside = b == "a.txt" && lost(left.path()).contains(bytes);
            assert!(found || aside, "{now} in {a} <-> {b}");
        }
    }
}

#[test]
fn exchanged_directories_have_their_new_parents_and_rules() {
    let (cas, root) = fixture_with_rules(RULES);
    let legacy = Mount::new(cas.clone(), root.clone());
    let state = tempfile::tempdir().unwrap();
    let ours = Target::start(&cas, &root, state.path());
    let seen = [&legacy as &dyn Side, &ours].map(|side| {
        populate(side);
        side.make("newdir/.gitignore", b"*.log\n");
        side.make_dir("newdir/far");
        side.make("target/sub/.gitignore", b"*.txt\n");
        assert_eq!(side.mv("newdir/far", "target/sub", SWAP), 0);
        let mut hidden = Vec::new();
        for dir in ["newdir", "newdir/far", "target", "target/sub"] {
            for name in ["m.log", "m.txt", "m.o", "m"] {
                let path = join(dir, name);
                side.make(&path, b"made");
                hidden.push((side.hidden(&path), path));
            }
        }
        let text = ignored(&hidden) + &difference(&Lines::new(), &lines(side));
        (hidden, side.view(), text)
    });
    assert_eq!(seen[1], seen[0]);
    both_as_recorded("exchanged-directories", &seen.map(|(.., text)| text));
    for dir in ["newdir/far", "target/sub"] {
        let handle = core_vfs::core_vfs::types::FileHandle::new(0);
        let entries = ours
            .workspace
            .readdir(&ours.op, ours.ino(dir), handle, 0, 2);
        let numbers: Vec<_> = wait(entries)
            .unwrap()
            .iter()
            .map(|entry| entry.ino)
            .collect();
        let parent = ours.ino(dir.split_once('/').unwrap().0);
        assert_eq!(numbers, [ours.ino(dir), parent], "{dir}");
    }
}

/// A name of a file with others stays among the ignored ones.
#[test]
fn a_name_of_a_hard_linked_file_is_exchanged_only_where_it_is_ignored() {
    for (cas, root, state) in left() {
        let mut texts = [String::new(), String::new()];
        for (a, b) in [
            ("target/top.o", "target/secret"),
            ("target/top.o", "target/debug/top-again.o"),
            ("target/top.o", "a.txt"),
            ("a.txt", "target/top.o"),
            ("target/debug", "target/secret"),
            ("target/debug", "src"),
            ("src/deep/top.env", "target/secret"),
        ] {
            let dir = copy(state.path());
            let legacy = Mount::over(cas.clone(), root.clone(), copy(state.path()));
            let ours = Target::start(&cas, &root, dir.path());
            let before = ours.show();
            let mut sides = texts.iter_mut();
            let answers = [&legacy as &dyn Side, &ours].map(|side| {
                let old = lines(side);
                let answer = side.mv(a, b, SWAP);
                let text = sides.next().unwrap();
                *text += &format!("# {a} <-> {b}: {answer}\n");
                *text += &difference(&old, &lines(side));
                answer
            });
            assert_eq!(answers[1], answers[0], "{a} <-> {b}");
            assert_eq!(ours.show(), legacy.view(), "{a} <-> {b}");
            if answers[1] != 0 {
                assert_eq!(ours.show(), before, "{a} <-> {b}");
            }
            let after = same_in_both(&cas, &root, dir.path());
            let after = after_a_crash(&ours.show(), &after);
            texts.iter_mut().for_each(|text| *text += &after);
        }
        both_as_recorded("exchanges-of-hard-links", &texts);
    }
}

/// Rules count in the directory that the file with them is in now.
#[test]
fn rules_that_are_exchanged_count_at_once() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let ours = Target::start(&cas, &root, state.path());
    populate(&ours);
    ours.mkdir("other", 0o755).unwrap();
    ours.create("newdir/.gitignore", b"*.log\n");
    ours.create("other/.gitignore", b"*.tmp\n");
    ours.create("other/rules", b"*.one\n");
    let hides = |dir: &str| {
        let names = ["m.log", "m.tmp", "m.one"];
        names.map(|name| {
            let path = join(dir, name);
            ours.create(&path, b"made");
            let hidden = ours.is_ignored(&path);
            ours.unlink(&path).unwrap();
            hidden
        })
    };
    assert_eq!(hides("newdir"), [true, false, false]);
    assert_eq!(ours.mv("newdir/.gitignore", "other/.gitignore", SWAP), 0);
    assert_eq!(hides("newdir"), [false, true, false]);
    assert_eq!(hides("other"), [true, false, false]);
    assert_eq!(ours.mv("other/.gitignore", "other/rules", SWAP), 0);
    assert_eq!(hides("other"), [false, false, true]);
    assert_eq!(ours.mv("newdir/in.txt", "newdir/.gitignore", SWAP), 0);
    assert_eq!(hides("newdir"), [false, false, false]);
}

/// The same names are ignored as with the default jjfsd, and each entry is on
/// the same side after the exchange.
#[test]
fn exchanged_rules_do_what_they_do_with_the_default_jjfsd() {
    let mut texts = [String::new(), String::new()];
    for (a, b) in [
        ("newdir/.gitignore", "newdir/in.txt"),
        ("newdir/in.txt", "newdir/.gitignore"),
        ("newdir/.gitignore", "one.o"),
        ("newdir/.gitignore", "other/.gitignore"),
        ("newdir/.gitignore", "other/dir"),
    ] {
        let (cas, root) = fixture_with_rules(RULES);
        let legacy = Mount::new(cas.clone(), root.clone());
        let state = tempfile::tempdir().unwrap();
        let ours = Target::start(&cas, &root, state.path());
        let seen = [&legacy as &dyn Side, &ours].map(|side| {
            populate(side);
            side.make_dir("other");
            side.make_dir("other/dir");
            side.make("newdir/in.txt", b"*.log\n");
            side.make("one.o", b"*.one\n");
            side.make("newdir/.gitignore", b"*.txt\n");
            side.make("other/.gitignore", b"*.other\n");
            assert_eq!(side.mv(a, b, SWAP), 0, "{a} <-> {b}");
            // The default one reads rules that came by a rename only at the
            // next snapshot, or when the file is made.
            for dir in ["newdir", "other"] {
                let rules = join(dir, ".gitignore");
                if side
                    .view()
                    .get(&rules)
                    .is_some_and(|(kind, ..)| kind != "Directory")
                {
                    let bytes = side.view()[&rules].3.clone();
                    side.delete(&rules);
                    side.make(&rules, &bytes);
                }
            }
            let mut hidden = Vec::new();
            for dir in ["newdir", "other"] {
                for name in ["m.log", "m.one", "m.txt", "m.other", "m"] {
                    let path = join(dir, name);
                    side.make(&path, b"made");
                    hidden.push((side.hidden(&path), path));
                }
            }
            (hidden, side.view())
        });
        assert_eq!(seen[1], seen[0], "{a} <-> {b}");
        let sides = [&legacy as &dyn Side, &ours];
        for ((text, side), (hidden, _)) in texts.iter_mut().zip(sides).zip(&seen) {
            let shown = difference(&Lines::new(), &lines(side));
            *text += &format!("# {a} <-> {b}\n{}{shown}", ignored(hidden));
        }
    }
    both_as_recorded("exchanged-rules", &texts);
}
