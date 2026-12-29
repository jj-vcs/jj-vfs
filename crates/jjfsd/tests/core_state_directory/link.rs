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

//! Hard links on the target dispatcher, compared with the default jjfsd.

use super::rename::*;
use super::*;

const STEPS: [&str; 3] = ["link:begin", "link:recorded", "link:listed"];

/// Names that exist.
const TAKEN: [&str; 5] = ["two.o", "a.txt", "target", ".gitignore", "one.o"];

/// Every kind of entry to every kind of name: the same answer, names, link
/// counts and announcement, and all names after a crash.
#[test]
fn every_link_is_as_with_the_default_jjfsd_and_survives_a_crash() {
    let (cas, root) = fixture_with_rules(RULES);
    let (mut done, mut wrong) = (0, Vec::new());
    let mut texts = [String::new(), String::new()];
    for from in [
        "one.o",
        "soft.o",
        "target/out",
        "src/keep.o",
        "target",
        "new.txt",
        "soft",
        "a.txt",
        "link",
        "src/lib.rs",
        "src",
    ] {
        for to in [
            "free.o",
            "target/free",
            "target/sub/free.txt",
            "src/deep/free.o",
            "newdir/free.o",
            "free.txt",
            "two.o",
            "a.txt",
            "target",
            ".gitignore",
            "target/.gitignore",
            "newdir/.gitignore",
            "one.o",
        ] {
            // The kernel says that before it asks for the link.
            if TAKEN.contains(&to) && ["target", "src"].contains(&from) {
                continue;
            }
            let legacy = Mount::new(cas.clone(), root.clone());
            let state = tempfile::tempdir().unwrap();
            let ours = Target::start(&cas, &root, state.path());
            let mut sides = texts.iter_mut();
            let seen = [&legacy as &dyn Side, &ours].map(|side| {
                populate(side);
                let (old, changes) = (lines(side), side.changes());
                let answer = side.ln(from, to);
                if answer == 0 {
                    assert_eq!(side.number(to), side.number(from), "{from} -> {to}");
                }
                let changed = side.changes() > changes;
                let text = sides.next().unwrap();
                *text += &format!("# {from} -> {to}: {answer}, a change: {changed}\n");
                *text += &difference(&old, &lines(side));
                (answer, side.view(), changed)
            });
            if seen[0] != seen[1] {
                wrong.push(format!("{from} -> {to}: {} / {}", seen[0].0, seen[1].0));
                continue;
            }
            if seen[1].0 != 0 {
                continue;
            }
            done += 1;
            let left = copy(state.path());
            let after = Target::start(&cas, &root, left.path());
            // No record says that two symlinks are one, so each has one name
            // then, as with the default jjfsd.
            let mut expected = without_empty(&seen[1].1);
            if from == "soft.o" {
                for path in [from, to] {
                    expected.get_mut(path).unwrap().2 = 1;
                }
            } else {
                assert_eq!(after.ino(from), after.ino(to));
            }
            if after.show() != expected {
                wrong.push(format!(
                    "{from} -> {to}: it shows something else after a crash"
                ));
            }
            same_in_both(&cas, &root, state.path());
        }
    }
    both_as_recorded("links", &texts);
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    assert!(done >= 16, "{done}");
}

/// What is written through one name is there under all, and stays until the
/// last one goes.
#[test]
fn a_linked_file_is_one_file_and_lives_as_long_as_its_last_name() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    populate(&target);
    let bytes = bytes_files(state.path());
    assert_eq!(target.ln("one.o", "target/again"), 0);
    assert_eq!(target.ln("target/again", "src/third.o"), 0);
    assert_eq!(bytes_files(state.path()), bytes);
    target.write("target/again", 0, b"ONE");
    target.chmod("src/third.o", 0o600);
    assert_eq!(target.show()["one.o"], target.show()["src/third.o"]);
    assert_eq!(target.read("one.o").unwrap(), b"ONE.o");
    assert_eq!(target.show()["one.o"].2, 3);

    // An editor's save gives one name a file of its own.
    assert_eq!(target.mv("two.o", "target/again", PLAIN), 0);
    assert_eq!(target.show()["one.o"].2, 2);
    target.unlink("one.o").unwrap();
    let shown = same_in_both(&cas, &root, state.path());
    assert_eq!(shown["src/third.o"].3, b"ONE.o");
    assert_eq!((shown["src/third.o"].1, shown["src/third.o"].2), (0o600, 1));
    let ino = target.ino("src/third.o");
    target.unlink("src/third.o").unwrap();
    target.forget(ino);
    until_bytes_files(state.path(), bytes - 1);
}

/// A file without a name gets none again, or a restart would find a name
/// without bytes. Who has it open keeps the bytes.
#[test]
fn a_removed_file_gets_no_new_name() {
    let _recording = set_aside::recording("a_removed_file_gets_no_new_name");
    let (cas, root) = fixture_with_rules(RULES);
    let legacy = Mount::new(cas.clone(), root.clone());
    let state = tempfile::tempdir().unwrap();
    let ours = Target::start(&cas, &root, state.path());
    populate(&legacy);
    populate(&ours);
    for path in ["one.o", "soft.o", "new.txt", "a.txt"] {
        let theirs = legacy.ino(path);
        legacy.unlink(path);
        let new = legacy
            .fs
            .link(owner(), theirs, legacy.ino(""), "again.o".as_ref());
        assert!(new.is_err(), "the default, {path}");

        let ino = ours.ino(path);
        let read = path != "soft.o";
        let fh = read.then(|| ours.workspace.open(&ours.op, ino, READ).unwrap().fh);
        ours.unlink(path).unwrap();
        let before = ours.show();
        assert_eq!(errno(ours.link(ino, "again.o")), libc::ENOENT, "{path}");
        assert_eq!(ours.show(), before, "{path}");
        if let Some(fh) = fh {
            let bytes = wait(ours.workspace.read(&ours.op, ino, fh, 0, 99)).unwrap();
            assert!(!bytes.is_empty());
            ours.workspace.release(&ours.op, ino, fh).unwrap();
        }
        assert_eq!(same_in_both(&cas, &root, state.path()).get("again.o"), None);
    }
}

/// The last name goes while another program links the file: the new name has
/// the bytes, or there is none.
#[test]
fn a_file_that_is_linked_while_its_name_goes_is_whole_or_gone() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let (mut linked, mut gone) = (0, Vec::new());
    for n in 0..200 {
        let (from, to) = (format!("f{n}.o"), format!("g{n}.o"));
        target.create(&from, from.as_bytes());
        let ino = target.ino(&from);
        let barrier = std::sync::Barrier::new(2);
        let answer = std::thread::scope(|scope| {
            let remove = scope.spawn(|| {
                barrier.wait();
                target.unlink(&from).unwrap();
            });
            barrier.wait();
            if n % 2 == 0 {
                std::thread::yield_now();
            }
            let answer = target
                .link(ino, &to)
                .map_or_else(|error| error.errno(), |_| 0);
            remove.join().unwrap();
            answer
        });
        target.forget(ino);
        match answer {
            0 => {
                linked += 1;
                assert_eq!(target.read(&to).unwrap(), from.as_bytes());
            }
            libc::ENOENT => gone.push(from),
            other => panic!("{other}"),
        }
    }
    let (shown, set_aside) = set_aside::during(|| same_in_both(&cas, &root, state.path()));
    // The bytes of removed files are deleted in the background, so any number
    // of them may still be there.
    let set_aside: Vec<_> = set_aside.split('"').skip(1).step_by(2).collect();
    eprintln!(
        "MEASURED {linked} linked, {} gone, {} set aside",
        gone.len(),
        set_aside.len()
    );
    assert!(
        set_aside
            .iter()
            .all(|bytes| gone.iter().any(|it| it == bytes)),
        "{set_aside:?}, but only these are gone: {gone:?}"
    );
    let names = shown.keys().filter(|name| name.starts_with('g')).count();
    assert_eq!(names, linked);
    assert!(
        shown
            .iter()
            .all(|(name, (.., bytes))| !name.starts_with('g') || bytes[0] == b'f')
    );
}

#[test]
fn a_link_that_cannot_be_recorded_is_not_made() {
    let (cas, root) = fixture_with_rules(RULES);
    for short in [false, true] {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        populate(&target);
        let before = target.show();
        if short {
            target.overlay.short_index_appends(1);
        } else {
            target.overlay.fail_index_appends(1);
        }
        assert_eq!(target.ln("one.o", "target/again"), libc::ENOSPC);
        target.overlay.fail_index_appends(0);
        assert_eq!(target.show(), before);
        assert_eq!(
            same_in_both(&cas, &root, state.path()),
            without_empty(&before)
        );
        assert_eq!(target.ln("one.o", "target/again"), 0);
        assert_eq!(target.read("target/again").unwrap(), b"one.o");
    }
}

/// Cut at every byte of its line, or ended by a panic at each step: the file
/// has the new name or not, and always its bytes.
#[test]
fn a_link_that_ends_early_is_there_or_not() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    populate(&target);
    // The first link writes the whole index again, with another version.
    assert_eq!(target.ln("src/keep.o", "src/kept.o"), 0);
    let index = |dir: &Path| dir.join("overlay/index");
    let (before, old) = (target.show(), fs::read(index(state.path())).unwrap());
    assert_eq!(target.ln("one.o", "target/again"), 0);
    let new = fs::read(index(state.path())).unwrap();
    let (before, after) = (without_empty(&before), without_empty(&target.show()));
    for cut in old.len()..=new.len() {
        let left = copy(state.path());
        fs::write(index(left.path()), &new[..cut]).unwrap();
        let shown = same_in_both(&cas, &root, left.path());
        let expected = if cut < new.len() { &before } else { &after };
        assert_eq!(shown, *expected, "at {cut} of {}", new.len());
    }
    for (at, step) in STEPS.into_iter().enumerate() {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        populate(&target);
        assert_eq!(target.ln("src/keep.o", "src/kept.o"), 0);
        target.overlay.set_test_hook(Some(Arc::new(move |point| {
            assert!(point != step, "on purpose");
        })));
        assert_eq!(target.ln("one.o", "target/again"), libc::EIO, "{step}");
        target.overlay.set_test_hook(None);
        assert_eq!(target.ln("one.o", "free.o"), libc::EROFS);
        assert_eq!(target.read("src/deep/x").unwrap(), b"x");
        drop(target);
        let shown = same_in_both(&cas, &root, state.path());
        assert_eq!(
            shown,
            if at == 0 {
                before.clone()
            } else {
                after.clone()
            },
            "{step}"
        );
    }
}

/// Names made before a crash and after it are of one file.
#[test]
fn a_file_that_came_back_can_be_linked_again() {
    for (cas, root, state) in left() {
        let target = Target::start(&cas, &root, state.path());
        assert_eq!(
            target.ln("target/debug/top-again.o", "target/debug/deep/new.o"),
            0
        );
        let names = [
            "target/top.o",
            "target/debug/top-again.o",
            "src/deep/top.env",
        ];
        for name in names {
            assert_eq!(target.ino(name), target.ino("target/debug/deep/new.o"));
            assert_eq!(target.show()[name].2, 4, "{name}");
        }
        target.write("target/debug/deep/new.o", 0, b"TOP");
        assert_eq!(target.read("src/deep/top.env").unwrap(), b"TOP");
        let shown = same_in_both(&cas, &root, state.path());
        assert_eq!(shown["target/debug/deep/new.o"].2, 4);
    }
}
