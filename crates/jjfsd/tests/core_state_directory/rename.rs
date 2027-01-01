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

//! Renames on the target dispatcher, compared with the default jjfsd.

use core_vfs::core_vfs::types::RenameFlags;

use super::*;

pub(super) const PLAIN: RenameFlags = RenameFlags::empty();
pub(super) const RULES: &str = "*.o\ntarget/\n";

/// What both programs can do.
pub(super) trait Side {
    fn make(&self, path: &str, data: &[u8]);
    fn make_dir(&self, path: &str);
    fn make_link(&self, path: &str, target: &str);
    fn delete(&self, path: &str);
    fn set_mode(&self, path: &str, mode: u16);
    /// The errno, or 0.
    fn mv(&self, from: &str, to: &str, flags: RenameFlags) -> i32;
    /// The errno, or 0.
    fn ln(&self, from: &str, to: &str) -> i32;
    fn number(&self, path: &str) -> u64;
    fn view(&self) -> Shown;
    fn hidden(&self, path: &str) -> bool;
    fn changes(&self) -> u64;
}

pub(super) fn code<E>(result: Result<(), E>, errno: impl Fn(E) -> i32) -> i32 {
    result.map_or_else(errno, |()| 0)
}

impl Side for Mount {
    fn make(&self, path: &str, data: &[u8]) {
        self.write(path, data);
    }

    fn make_dir(&self, path: &str) {
        self.mkdir(path);
    }

    fn make_link(&self, path: &str, target: &str) {
        self.symlink(path, target);
    }

    fn delete(&self, path: &str) {
        self.unlink(path);
    }

    fn set_mode(&self, path: &str, mode: u16) {
        let mode = SetAttrRequest {
            perm: Some(mode),
            ..Default::default()
        };
        let set = self.fs.setattr(owner(), self.ino(path), None, mode);
        set.unwrap();
    }

    fn mv(&self, from: &str, to: &str, flags: RenameFlags) -> i32 {
        let split = |path: &str| {
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            (self.ino(dir), name.to_owned())
        };
        let ((dir, name), (new_dir, new_name)) = (split(from), split(to));
        let flags = core_vfs_reimpl::types::RenameFlags::new(flags.bits());
        let (name, new_name) = (name.as_ref(), new_name.as_ref());
        let done = self.fs.rename(owner(), dir, name, new_dir, new_name, flags);
        code(done, |error| error.errno())
    }

    fn ln(&self, from: &str, to: &str) -> i32 {
        code(self.link(from, to).map(drop), |error| error.errno())
    }

    fn number(&self, path: &str) -> u64 {
        self.ino(path).as_u64()
    }

    fn view(&self) -> Shown {
        show_legacy(self)
    }

    fn hidden(&self, path: &str) -> bool {
        let classifier = self.env.overlay.classifier();
        classifier.is_ignored_node(self.ino(path))
    }

    fn changes(&self) -> u64 {
        self.env.overlay.current_generation()
    }
}

impl Side for Target {
    fn make(&self, path: &str, data: &[u8]) {
        let there = {
            let (dir, name) = self.split(path);
            wait(self.workspace.lookup(&self.op, dir, name)).unwrap()
        };
        if matches!(there, LookupResult::Found(_)) {
            self.truncate(path, 0);
            self.write(path, 0, data);
        } else {
            self.create(path, data);
        }
    }

    fn make_dir(&self, path: &str) {
        self.mkdir(path, 0o755).unwrap();
    }

    fn make_link(&self, path: &str, target: &str) {
        self.symlink(path, target).unwrap();
    }

    fn delete(&self, path: &str) {
        self.unlink(path).unwrap();
    }

    fn set_mode(&self, path: &str, mode: u16) {
        self.chmod(path, mode);
    }

    fn mv(&self, from: &str, to: &str, flags: RenameFlags) -> i32 {
        code(self.rename(from, to, flags), |error| error.errno())
    }

    fn ln(&self, from: &str, to: &str) -> i32 {
        code(self.link(self.ino(from), to).map(drop), |error| {
            error.errno()
        })
    }

    fn number(&self, path: &str) -> u64 {
        core_vfs_reimpl::types::INodeNo::from(self.ino(path)).as_u64()
    }

    fn view(&self) -> Shown {
        self.show()
    }

    fn hidden(&self, path: &str) -> bool {
        self.is_ignored(path)
    }

    fn changes(&self) -> u64 {
        self.generation()
    }
}

impl Target {
    pub(super) fn rename(&self, from: &str, to: &str, flags: RenameFlags) -> VfsResult<()> {
        let ((dir, name), (new_dir, new_name)) = (self.split(from), self.split(to));
        let ws = &self.workspace;
        wait(ws.rename(&self.op, dir, name, new_dir, new_name, flags))
    }

    pub(super) fn link(&self, ino: InodeId, to: &str) -> VfsResult<InodeId> {
        let (dir, name) = self.split(to);
        let linked = wait(self.workspace.link(&self.op, ino, dir, name))?;
        Ok(linked.attr.ino)
    }
}

/// A line for each path.
pub(super) type Lines = BTreeMap<String, String>;

fn line(path: &str, (kind, mode, links, bytes): &(String, u16, u32, Vec<u8>)) -> String {
    let bytes = String::from_utf8_lossy(bytes);
    format!("{path:?} {kind} {mode:o} {links} {bytes:?}")
}

/// What `side` shows, and what of it is ignored.
pub(super) fn lines(side: &dyn Side) -> Lines {
    let shown = side.view().into_iter();
    let lines = shown.map(|(path, it)| {
        let ignored = if side.hidden(&path) { ", ignored" } else { "" };
        let line = line(&path, &it) + ignored;
        (path, line)
    });
    lines.collect()
}

/// What went, with `-`, and what came, with `+`.
pub(super) fn difference(before: &Lines, after: &Lines) -> String {
    let without = |some: &Lines, other: &Lines, sign: &str| {
        let gone = some
            .iter()
            .filter(|(path, it)| other.get(*path) != Some(it));
        gone.map(|(_, line)| format!("{sign} {line}\n"))
            .collect::<String>()
    };
    without(before, after, "-") + &without(after, before, "+")
}

/// Compares what [`same_in_both`] found with the recording `name`.
#[track_caller]
pub(super) fn as_recorded(name: &str, found: &str) {
    both_as_recorded(name, &[found.to_owned(), found.to_owned()]);
}

/// All that a start on `state` shows, and what it sets aside.
pub(super) fn shown_and_lost(shown: &Shown, lost: &[Vec<u8>]) -> String {
    let shown = shown.iter().map(|(path, it)| line(path, it) + "\n");
    let lost = lost.iter().map(|bytes| String::from_utf8_lossy(bytes));
    let lost = lost.map(|bytes| format!("set aside: {bytes:?}\n"));
    shown.chain(lost).collect()
}

/// How the next start differs from what was shown last.
pub(super) fn after_a_crash(before: &Shown, after: &Shown) -> String {
    let [before, after] = [before, after].map(|shown| {
        let lines = shown
            .iter()
            .map(|(path, it)| (path.clone(), line(path, it)));
        lines.collect()
    });
    format!("after a crash:\n{}", difference(&before, &after))
}

/// A line for each path that was made.
pub(super) fn ignored(made: &[(bool, String)]) -> String {
    let lines = made.iter();
    lines
        .map(|(ignored, path)| format!("{path}: ignored {ignored}\n"))
        .collect()
}

/// Compares the answers of both, the default first, with the recording `name`.
#[track_caller]
pub(super) fn both_as_recorded(name: &str, [default, ours]: &[String; 2]) {
    let dir = "tests/core_state_directory/recorded";
    crate::recorded::both_as_recorded(dir, name, default, ours);
}

/// Entries of every class. What was made here has its path as its content.
pub(super) fn populate(side: &dyn Side) {
    for dir in ["target", "target/sub", "newdir", "empty", "target/empty"] {
        side.make_dir(dir);
    }
    for file in [
        "target/out",
        "target/sub/deep",
        "one.o",
        "two.o",
        "new.txt",
        "new2.txt",
        "newdir/in.txt",
        "newdir/in.o",
        "src/keep.o",
        "src/lib.rs",
    ] {
        side.make(file, file.as_bytes());
    }
    side.make_link("soft.o", "x");
    side.make_link("soft", "x");
}

const SOURCES: [&str; 12] = [
    "one.o",
    "soft.o",
    "target",
    "target/sub",
    "new.txt",
    "soft",
    "newdir",
    "src/lib.rs",
    "a.txt",
    "link",
    "src/deep",
    "src",
];

const TARGETS: [&str; 17] = [
    "free.o",
    "free.txt",
    "target/free",
    "src/free.txt",
    "src/deep/free",
    "two.o",
    "target/out",
    "new2.txt",
    "src/main.rs",
    "src/lib.rs",
    "soft",
    "link",
    "empty",
    "target/empty",
    "newdir",
    "target",
    "src",
];

pub(super) fn in_tree(bytes: &[u8]) -> bool {
    [&b"alpha"[..], b"main", b"x", b"a.txt", b""].contains(&bytes) || bytes == RULES.as_bytes()
}

/// Every source over every target, each on a fresh pair: the same answer, the
/// same names, content, class and announcement. After a crash whatever was made
/// or edited here is at its new path.
#[test]
fn every_rename_is_as_with_the_default_jjfsd_and_survives_a_crash() {
    let _recording =
        set_aside::recording("every_rename_is_as_with_the_default_jjfsd_and_survives_a_crash");
    let (cas, root) = fixture_with_rules(RULES);
    let mut done = 0;
    let mut wrong = Vec::new();
    let mut texts = [String::new(), String::new()];
    for from in SOURCES {
        for to in TARGETS.into_iter().filter(|to| *to != from) {
            let legacy = Mount::new(cas.clone(), root.clone());
            let state = tempfile::tempdir().unwrap();
            let ours = Target::start(&cas, &root, state.path());
            let mut sides = texts.iter_mut();
            let seen = [&legacy as &dyn Side, &ours].map(|side| {
                populate(side);
                let old = lines(side);
                let (number, before) = (side.number(from), side.changes());
                let answer = side.mv(from, to, PLAIN);
                if answer == 0 {
                    assert_eq!(side.number(to), number, "{from} -> {to}");
                }
                let shown = side.view();
                let hidden: Vec<_> = shown.keys().map(|path| side.hidden(path)).collect();
                let changed = side.changes() > before;
                let text = sides.next().unwrap();
                *text += &format!("# {from} -> {to}: {answer}, a change: {changed}\n");
                *text += &difference(&old, &lines(side));
                (answer, shown, hidden, changed)
            });
            let [theirs, ours_now] = &seen;
            if theirs != ours_now {
                wrong.push(format!("{from} -> {to}: {} / {}", theirs.0, ours_now.0));
                continue;
            }
            done += usize::from(theirs.0 == 0);
            let left = copy(state.path());
            let after = Target::start(&cas, &root, left.path()).show();
            for (path, (kind, _, _, bytes)) in &ours_now.1 {
                let link_in_place = kind == "Symlink" && ["src/main.rs", "link"].contains(&&**path);
                if in_tree(bytes) || link_in_place {
                    continue;
                }
                if after.get(path).map(|(.., found)| found) != Some(bytes) {
                    wrong.push(format!("{from} -> {to}: {path} is not there after a crash"));
                }
            }
            let everything = populated();
            for bytes in lost(left.path()) {
                if everything.contains(&bytes) && ours_now.1.values().any(|(.., b)| *b == bytes) {
                    wrong.push(format!("{from} -> {to}: {bytes:?} was set aside"));
                }
            }
            let after = same_in_both(&cas, &root, state.path());
            let after = after_a_crash(&ours_now.1, &after);
            texts.iter_mut().for_each(|text| *text += &after);
        }
    }
    both_as_recorded("renames", &texts);
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());
    assert!(done > 80, "{done}");
}

/// jj has no empty directories, so a restart does not bring one back.
pub(super) fn without_empty(shown: &Shown) -> Shown {
    let mut shown = shown.clone();
    if !shown.keys().any(|path| path.starts_with("empty/")) {
        shown.remove("empty");
    }
    shown
}

/// The content of every file that `populate` makes.
fn populated() -> Vec<Vec<u8>> {
    let made = std::cell::RefCell::new(Vec::new());
    struct Notes<'a>(&'a std::cell::RefCell<Vec<Vec<u8>>>);
    impl Side for Notes<'_> {
        fn make(&self, _: &str, data: &[u8]) {
            self.0.borrow_mut().push(data.to_vec());
        }
        fn make_dir(&self, _: &str) {}
        fn make_link(&self, _: &str, _: &str) {}
        fn delete(&self, _: &str) {}
        fn set_mode(&self, _: &str, _: u16) {}
        fn mv(&self, _: &str, _: &str, _: RenameFlags) -> i32 {
            0
        }
        fn ln(&self, _: &str, _: &str) -> i32 {
            0
        }
        fn number(&self, _: &str) -> u64 {
            0
        }
        fn view(&self) -> Shown {
            Shown::new()
        }
        fn hidden(&self, _: &str) -> bool {
            false
        }
        fn changes(&self) -> u64 {
            0
        }
    }
    populate(&Notes(&made));
    made.into_inner()
}

#[test]
fn a_refused_rename_changes_nothing() {
    let (cas, root) = fixture_with_rules(RULES);
    let legacy = Mount::new(cas.clone(), root.clone());
    let state = tempfile::tempdir().unwrap();
    let ours = Target::start(&cas, &root, state.path());
    populate(&legacy);
    populate(&ours);
    let index = fs::read(state.path().join("overlay/index")).unwrap();
    let files = bytes_files(state.path());
    let before = ours.show();
    let changes = ours.generation();
    let both = RenameFlags::NOREPLACE | RenameFlags::EXCHANGE;
    let long = "n".repeat(256);
    let cases = [
        ("none", "b", PLAIN, libc::ENOENT),
        ("none", "new.txt", PLAIN, libc::ENOENT),
        ("new.txt", "none", RenameFlags::EXCHANGE, libc::ENOENT),
        ("new.txt", "a.txt", RenameFlags::NOREPLACE, libc::EEXIST),
        ("new.txt", "src", RenameFlags::NOREPLACE, libc::EEXIST),
        ("new.txt", "a.txt", both, libc::EINVAL),
        ("new.txt", "b", RenameFlags::WHITEOUT, libc::EINVAL),
        ("empty", "newdir", PLAIN, libc::ENOTEMPTY),
        ("empty", "src/deep", PLAIN, libc::ENOTEMPTY),
        ("new.txt", "empty", PLAIN, libc::EISDIR),
        ("soft", "src", PLAIN, libc::EISDIR),
        ("empty", "new.txt", PLAIN, libc::ENOTDIR),
        ("src", "link", PLAIN, libc::ENOTDIR),
        ("src", "src/self", PLAIN, libc::EINVAL),
        ("src", "src/deep/loop", PLAIN, libc::EINVAL),
        ("target", "target/sub/loop", PLAIN, libc::EINVAL),
        ("src/deep", "src", PLAIN, libc::ENOTEMPTY),
        ("new.txt", ".jj", PLAIN, libc::EPERM),
        // There is none here. The tests on a mount have one.
        (".jj", "new", PLAIN, libc::ENOENT),
        ("new.txt", &long, PLAIN, libc::ENAMETOOLONG),
    ];
    for (from, to, flags, errno) in cases {
        let what = format!("{from} -> {to}, {flags:?}");
        assert_eq!(ours.mv(from, to, flags), errno, "{what}");
        assert_eq!(ours.show(), before, "{what}");
        // It leaves a name of this length to the kernel.
        if to != long {
            assert_eq!(legacy.mv(from, to, flags), errno, "the default, {what}");
        }
    }
    assert_eq!(ours.generation(), changes);
    // Two names of one file, or one: nothing to do.
    assert_eq!(ours.mv("new.txt", "new.txt", PLAIN), 0);
    assert_eq!(ours.show(), before);
    assert_eq!(fs::read(state.path().join("overlay/index")).unwrap(), index);
    assert_eq!(bytes_files(state.path()), files);
}

/// The kernel holds both directories, so only its cached view can be old.
#[test]
fn nothing_moves_into_a_removed_directory() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let dir = target.mkdir("gone", 0o755).unwrap();
    target.rmdir("gone").unwrap();
    let (ws, op) = (&target.workspace, &target.op);
    let name = "a.txt".as_ref();
    let moved = ws.rename(op, InodeId::ROOT, name, dir, name, PLAIN);
    assert_eq!(errno(wait(moved)), libc::ENOENT);
    assert_eq!(target.read("a.txt").unwrap(), b"alpha");
}

#[test]
fn a_file_renamed_over_lives_on_for_who_has_it_open() {
    let (cas, root) = fixture_with_rules(RULES);
    let flags = OpenFlags::new(libc::O_RDWR);
    for (from, to) in [
        ("one.o", "two.o"),
        ("one.o", "new2.txt"),
        ("new.txt", "two.o"),
        ("new.txt", "src/lib.rs"),
        ("a.txt", "src/lib.rs"),
    ] {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        populate(&target);
        let (ws, op, old) = (&target.workspace, &target.op, target.ino(to));
        let (files, expected) = (bytes_files(state.path()), target.read(from).unwrap());
        let fh = ws.open(op, old, flags).unwrap().fh;
        assert_eq!(target.mv(from, to, PLAIN), 0);
        assert_eq!(target.read(to).unwrap(), expected);
        target.forget(old);
        a_while();
        assert_eq!(
            wait(ws.read(op, old, fh, 0, 100)).unwrap(),
            to.as_bytes(),
            "{from} -> {to}"
        );
        assert_eq!(wait(ws.getattr(op, old)).unwrap().attr.nlink, 0);
        wait(ws.write(op, old, fh, 0, b"OLD", flags)).unwrap();
        assert_eq!(target.read(to).unwrap(), expected, "{from} -> {to}");
        assert_eq!(bytes_files(state.path()), files);
        ws.release(op, old, fh).unwrap();
        until_bytes_files(state.path(), files - 1);
        assert!(!target.is_there(old));
        assert_eq!(target.read(to).unwrap(), expected);
    }
}

/// Its record must follow, and the old name is free for another file.
#[test]
fn a_renamed_file_is_changed_where_it_is_now() {
    let (cas, root) = fixture_with_rules(RULES);
    // The file, what moves, and where the file is then.
    for (path, from, to, now) in [
        ("one.o", "one.o", "moved.o", "moved.o"),
        ("one.o", "one.o", "moved.txt", "moved.txt"),
        ("new.txt", "new.txt", "moved.txt", "moved.txt"),
        ("new.txt", "new.txt", "moved.o", "moved.o"),
        ("src/lib.rs", "src/lib.rs", "moved.rs", "moved.rs"),
        ("a.txt", "a.txt", "src/moved.txt", "src/moved.txt"),
        ("src/lib.rs", "src", "moved", "moved/lib.rs"),
        ("src/main.rs", "src", "moved", "moved/main.rs"),
        ("src/deep/x", "src", "moved", "moved/deep/x"),
        ("src/keep.o", "src", "moved", "moved/keep.o"),
        ("newdir/in.txt", "newdir", "moved", "moved/in.txt"),
        ("target/sub/deep", "target/sub", "moved", "moved/deep"),
        ("target/sub/deep", "target", "newdir/t", "newdir/t/sub/deep"),
    ] {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        populate(&target);
        let (ws, op, ino) = (&target.workspace, &target.op, target.ino(path));
        let mut expected = target.read(path).unwrap();
        let flags = OpenFlags::new(libc::O_RDWR);
        let fh = ws.open(op, ino, flags).unwrap().fh;
        assert_eq!(target.mv(from, to, PLAIN), 0, "{from} -> {to}");
        // Through the old handle, then by the new path.
        wait(ws.write(op, ino, fh, 0, b"H", flags)).unwrap();
        ws.release(op, ino, fh).unwrap();
        let end = expected.len() as u64;
        target.write(now, end, b"more");
        target.chmod(now, 0o755);
        expected[0] = b'H';
        expected.extend(b"more");
        if from == path {
            target.create(path, b"another");
            assert_ne!(target.ino(path), ino);
        }
        for shown in [
            target.show(),
            Target::start(&cas, &root, copy(state.path()).path()).show(),
        ] {
            let (_, mode, _, bytes) = &shown[now];
            assert_eq!(
                (*mode, bytes),
                (0o755, &expected),
                "{path} in {from} -> {to}"
            );
            if from == path {
                assert_eq!(shown[path].3, b"another");
            }
        }
    }
}

/// The rules that decide about a new name are those of now. The default jjfsd
/// knows those of a file that was renamed to `.gitignore` only after the next
/// snapshot, and ignores nothing until then. So there the file is made again.
#[test]
fn a_rule_file_that_moves_takes_its_rules_along() {
    let _recording = set_aside::recording("a_rule_file_that_moves_takes_its_rules_along");
    let (cas, root) = fixture_with_rules(RULES);
    let moves: [&[(&str, &str)]; 6] = [
        &[(".gitignore", "rules")],
        &[("rules", ".gitignore")],
        &[("rules", "src/.gitignore")],
        &[
            ("rules", "src/.gitignore"),
            ("src/.gitignore", "src/deep/.gitignore"),
        ],
        &[
            ("rules", "newdir/.gitignore"),
            ("newdir", "src/deep/newdir"),
        ],
        &[("rules", "src/deep/.gitignore"), ("src/deep", "deep")],
    ];
    let mut texts = [String::new(), String::new()];
    for moves in moves {
        let legacy = Mount::new(cas.clone(), root.clone());
        let state = tempfile::tempdir().unwrap();
        let ours = Target::start(&cas, &root, state.path());
        let seen = [(0, &legacy as &dyn Side), (1, &ours)].map(|(n, side)| {
            populate(side);
            side.make("rules", b"*.log\n");
            for (from, to) in moves {
                assert_eq!(side.mv(from, to, PLAIN), 0, "{moves:?}");
            }
            let shown = side.view();
            if n == 0 {
                if moves.len() == 1 && moves[0].1 == ".gitignore" {
                    side.make("unknown.log", b"made");
                    assert!(!side.hidden("unknown.log"));
                    side.delete("unknown.log");
                }
                for (path, (.., rules)) in &shown {
                    if path.ends_with(".gitignore") {
                        side.delete(path);
                        side.make(path, rules);
                    }
                }
            }
            let dirs = shown.iter().filter(|(_, (kind, ..))| kind == "Directory");
            let mut hidden = Vec::new();
            for dir in dirs.map(|(path, _)| &**path).chain([""]) {
                for name in ["made.o", "made.log", "made.txt"] {
                    let path = join(dir, name);
                    side.make(&path, b"made");
                    hidden.push((side.hidden(&path), path));
                }
            }
            hidden
        });
        assert_eq!(seen[1], seen[0], "{moves:?}");
        let after = same_in_both(&cas, &root, copy(state.path()).path());
        let after = after_a_crash(&ours.show(), &after);
        for (text, seen) in texts.iter_mut().zip(&seen) {
            *text += &format!("# {moves:?}\n{}{after}", ignored(seen));
        }
    }
    both_as_recorded("rule-files-that-move", &texts);
}

#[test]
fn a_moved_directory_has_its_new_parent() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    populate(&target);
    for (from, to) in [
        ("src/deep", "deep"),
        ("newdir", "src/newdir"),
        ("target/sub", "sub"),
    ] {
        assert_eq!(target.mv(from, to, PLAIN), 0, "{from}");
        let ino = target.ino(to);
        let entries = target.workspace.readdir(
            &target.op,
            ino,
            core_vfs::core_vfs::types::FileHandle::new(0),
            0,
            2,
        );
        let numbers: Vec<_> = wait(entries)
            .unwrap()
            .iter()
            .map(|entry| entry.ino)
            .collect();
        let parent = target.ino(to.rsplit_once('/').map_or("", |(dir, _)| dir));
        assert_eq!(numbers, [ino, parent], "{from}");
    }
}

/// The disk refuses the line: `ENOSPC`, and it works once there is room.
#[test]
fn a_rename_that_cannot_be_recorded_does_not_happen() {
    let (cas, root) = fixture_with_rules(RULES);
    for (from, to) in [
        ("one.o", "moved.o"),
        ("one.o", "two.o"),
        ("soft.o", "moved.o"),
        ("target", "newdir/target"),
        ("new.txt", "moved.txt"),
        ("new.txt", "new2.txt"),
        ("new.txt", "src/main.rs"),
        ("src/lib.rs", "src/main.rs"),
        ("src", "moved"),
        ("newdir", "empty"),
    ] {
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
            assert_eq!(target.mv(from, to, PLAIN), libc::ENOSPC, "{from} -> {to}");
            target.overlay.fail_index_appends(0);
            assert_eq!(
                (target.show(), target.generation()),
                before,
                "{from} -> {to}"
            );
            let left = copy(state.path());
            let restarted = Target::start(&cas, &root, left.path()).show();
            assert_eq!(restarted, without_empty(&before.0), "{from} -> {to}");
            assert_eq!(target.mv(from, to, PLAIN), 0, "{from} -> {to}");
            let after = target.show();
            assert_eq!(after[to].3, before.0[from].3);
            assert!(!after.contains_key(from));
        }
    }
}

pub(super) const STEPS: [&str; 3] = ["rename:begin", "rename:recorded", "rename:moved"];

/// Killed at each step, or ended by a panic there: the old names or the new
/// ones, whole, and never neither.
#[test]
fn a_rename_that_ends_early_happens_or_not() {
    let _recording = set_aside::recording("a_rename_that_ends_early_happens_or_not");
    let (cas, root) = fixture_with_rules(RULES);
    for (from, to) in [
        ("one.o", "moved.o"),
        ("one.o", "two.o"),
        ("one.o", "moved.txt"),
        ("soft.o", "moved.o"),
        ("target", "newdir/target"),
        ("new.txt", "moved.txt"),
        ("new.txt", "new2.txt"),
        // An editor saves a file of the tree, edited before or not.
        ("new.txt", "src/main.rs"),
        ("new.txt", "src/lib.rs"),
        ("src/lib.rs", "moved.rs"),
        ("newdir", "empty"),
    ] {
        for (at, step) in STEPS.into_iter().enumerate() {
            let state = tempfile::tempdir().unwrap();
            let target = Target::start(&cas, &root, state.path());
            populate(&target);
            let before = target.show();
            let expected = {
                let state = tempfile::tempdir().unwrap();
                let target = Target::start(&cas, &root, state.path());
                populate(&target);
                assert_eq!(target.mv(from, to, PLAIN), 0, "{from} -> {to}");
                let mut shown = target.show();
                if from == "src/lib.rs" {
                    // No record says that a name of the tree went.
                    let tree = ("RegularFile".to_owned(), 0o644, 1, b"lib".to_vec());
                    shown.insert(from.to_owned(), tree);
                }
                shown
            };
            let killed = Arc::new(Mutex::new(None));
            target.overlay.set_test_hook(Some(Arc::new({
                let (killed, state) = (killed.clone(), state.path().to_owned());
                move |point| {
                    if point == step {
                        *killed.lock().unwrap() = Some(copy(&state));
                        panic!("on purpose");
                    }
                }
            })));
            let what = format!("{from} -> {to} at {step}");
            assert_eq!(target.mv(from, to, PLAIN), libc::EIO, "{what}");
            target.overlay.set_test_hook(None);
            // Reads go on where nothing was half done, changes nowhere.
            assert_eq!(target.read("src/deep/x").unwrap(), b"x");
            assert_eq!(errno(target.create_with("more", 0o644, NEW)), libc::EROFS);
            assert_eq!(target.mv("a.txt", "b.txt", PLAIN), libc::EROFS);
            assert_eq!(errno(target.unlink("a.txt")), libc::EROFS);
            drop(target);
            let killed = killed.lock().unwrap().take().unwrap();
            for left in [killed.path(), state.path()] {
                let shown = same_in_both(&cas, &root, left);
                let whole = if at == 0 { &before } else { &expected };
                assert_eq!(shown, without_empty(whole), "{what}");
            }
        }
    }
}

/// What a rename needs of jj-daemon is asked first. Without it nothing changes.
#[test]
fn a_rename_that_lacks_something_changes_nothing() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    target.mkdir("empty", 0o755).unwrap();
    // Whether the directory is empty only its tree tells.
    let deep = target.ino("src/deep");
    let away = || VfsError::new(VfsErrorKind::Unavailable, "away");
    let reads = cas.calls().read_tree;
    cas.inject_error(Rpc::ReadTree, away());
    assert_eq!(target.mv("empty", "src/deep", PLAIN), libc::EIO);
    assert_eq!(cas.calls().read_tree, reads + 1);
    cas.clear_error(Rpc::ReadTree);
    assert_eq!(target.ino("src/deep"), deep);
    // A failed read of a tree stands for `FAILURE_HOLD`, one second.
    std::thread::sleep(Duration::from_millis(1100));
    assert_eq!(target.mv("empty", "src/deep", PLAIN), libc::ENOTEMPTY);
    assert_eq!(target.show().len(), 9);
    // One that nobody has listed moves without its tree.
    cas.inject_error(Rpc::ReadTree, away());
    assert_eq!(target.mv("src/deep", "deep", PLAIN), 0);
    cas.clear_error(Rpc::ReadTree);
    assert_eq!(target.read("deep/x").unwrap(), b"x");
}

/// A directory of a tree can be empty on the mount: jj-daemon leaves git
/// submodules out of its listing, and a git tree can hold an empty tree. The
/// target's tree tells, whether the kernel has looked it up or not.
#[test]
fn a_directory_can_replace_one_whose_tree_shows_nothing() {
    let (cas, _) = fixture_with_rules(RULES);
    let hollow = cas.insert_tree(Vec::new());
    let full = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let root = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(RULES.as_bytes())),
        tree("hollow", hollow),
        tree("full", full),
    ]);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    target.mkdir("one", 0o755).unwrap();
    target.mkdir("two", 0o755).unwrap();
    // Not looked up: only the listing of the root names it.
    assert_eq!(target.mv("one", "full", PLAIN), libc::ENOTEMPTY);
    let hollow = target.ino("hollow");
    assert_eq!(target.mv("one", "hollow", PLAIN), 0);
    assert_ne!(target.ino("hollow"), hollow);
    assert_eq!(target.mv("two", "full", PLAIN), libc::ENOTEMPTY);
}

/// What the kernel checks before it asks, for callers that call directly.
#[test]
fn a_rename_of_a_directory_is_checked_in_the_order_of_the_kernel() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let before = target.show();
    // A name onto itself: nothing to do.
    assert_eq!(target.mv("src", "src", PLAIN), 0);
    assert_eq!(target.show(), before);
    // Below itself, over a directory that is not empty.
    target.mkdir("src/deep/full", 0o755).unwrap();
    target.create("src/deep/full/f", b"f");
    let full = target.show();
    assert_eq!(target.mv("src", "src/deep/full", PLAIN), libc::EINVAL);
    assert_eq!(target.show(), full);
}

/// Only an ignored entry needs the rules, to tell whether it stays one.
#[test]
fn a_rename_that_waits_holds_up_nobody() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    Target::start(&cas, &root, state.path()).create("one.o", b"one");
    let target = Target::start(&cas, &root, state.path());
    let gate = cas.hold_read_file(".gitignore");
    std::thread::scope(|scope| {
        let moved = scope.spawn(|| target.mv("one.o", "two.o", PLAIN));
        assert!(gate.wait_held(1));
        assert_eq!(target.list("src").unwrap().len(), 3);
        target.unlink("src/lib.rs").unwrap();
        assert_eq!(target.mv("a.txt", "b.o", PLAIN), 0);
        assert!(!moved.is_finished());
        gate.open();
        assert_eq!(moved.join().unwrap(), 0);
    });
    assert_eq!(target.read("two.o").unwrap(), b"one");
    assert_eq!(target.read("b.o").unwrap(), b"alpha");
    assert!(target.is_ignored("two.o") && !target.is_ignored("b.o"));
}

/// A name of a file with others stays among the ignored ones, or `mv` copies.
#[test]
fn a_name_of_a_hard_linked_file_moves_only_where_it_is_ignored() {
    let _recording =
        set_aside::recording("a_name_of_a_hard_linked_file_moves_only_where_it_is_ignored");
    for (cas, root, state) in left() {
        let mut texts = [String::new(), String::new()];
        for (from, to) in [
            ("target/top.o", "target/moved.o"),
            ("target/top.o", "target/secret"),
            ("target/top.o", "moved.txt"),
            ("target/top.o", "a.txt"),
            ("target/top.o", "target/debug/top-again.o"),
            ("target/debug", "target/moved"),
            ("target/debug", "moved"),
            ("target/secret", "target/top.o"),
            ("a.txt", "target/top.o"),
            ("src/deep/top.env", "src/moved.env"),
            ("src/deep", "moved"),
        ] {
            let (legacy, dir) = (
                Mount::over(cas.clone(), root.clone(), copy(state.path())),
                copy(state.path()),
            );
            let ours = Target::start(&cas, &root, dir.path());
            let mut sides = texts.iter_mut();
            let seen = [&legacy as &dyn Side, &ours].map(|side| {
                let old = lines(side);
                let answer = side.mv(from, to, PLAIN);
                let text = sides.next().unwrap();
                *text += &format!("# {from} -> {to}: {answer}\n");
                *text += &difference(&old, &lines(side));
                (answer, side.view())
            });
            assert_eq!(seen[1], seen[0], "{from} -> {to}");
            let after = same_in_both(&cas, &root, dir.path());
            let after = after_a_crash(&seen[1].1, &after);
            texts.iter_mut().for_each(|text| *text += &after);
        }
        both_as_recorded("renames-of-hard-links", &texts);
    }
}

#[test]
fn a_renamed_file_keeps_its_time_and_the_old_name_does_not_get_it_back() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let time = |path: &str| {
        let ino = target.ino(path);
        let attr = wait(target.workspace.getattr(&target.op, ino))
            .unwrap()
            .attr;
        attr.mtime
    };
    let (file, from, into) = (time("src/lib.rs"), time("src"), time(""));
    std::thread::sleep(Duration::from_millis(10));
    assert_eq!(target.mv("src/lib.rs", "moved.rs", PLAIN), 0);
    assert_eq!(time("moved.rs"), file);
    assert!(time("src") > from && time("") > into);
    // After a crash the old name is back, as a new file to whoever compares.
    // A checkout ends what the store of the times knows of old paths, also if
    // it leaves this file where it is.
    let times = target.overlay.clean_times();
    times.placed_again(&std::collections::HashSet::new());
    assert_eq!(time("moved.rs"), file);
    let left = copy(state.path());
    let next = Target::start(&cas, &root, left.path());
    let ino = next.ino("src/lib.rs");
    let again = wait(next.workspace.getattr(&next.op, ino)).unwrap().attr;
    assert!(again.mtime > file);
}

/// What moved is known to memory alone.
#[test]
fn what_was_renamed_is_the_same_after_the_kernel_forgot_it() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    populate(&target);
    for (from, to) in [
        ("a.txt", "moved.txt"),
        ("src/deep", "deep"),
        ("link", "src/link"),
        ("src", "s"),
    ] {
        assert_eq!(target.mv(from, to, PLAIN), 0);
    }
    let before = target.show();
    let times = || -> Vec<_> {
        let of = |path| wait(target.workspace.getattr(&target.op, target.ino(path)));
        before
            .keys()
            .map(|path| of(path).unwrap().attr.mtime)
            .collect()
    };
    let shown = times();
    let mut numbers: Vec<_> = before.keys().map(|path| target.ino(path)).collect();
    numbers.reverse();
    for ino in numbers {
        target.forget(ino);
    }
    a_while();
    assert_eq!(target.show(), before);
    assert_eq!(times(), shown);
}

/// Renames in every direction at once, with lookups. No directory gets below
/// itself, and no file is lost or there twice.
#[test]
fn renames_at_the_same_time_lose_nothing() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    for dir in ["p", "q", "p/x", "q/y"] {
        target.mkdir(dir, 0o755).unwrap();
        target.create(
            &format!("{dir}/{}.txt", dir.replace('/', "-")),
            dir.as_bytes(),
        );
    }
    let (p, q) = (target.ino("p"), target.ino("q"));
    let (x, y) = (target.ino("p/x"), target.ino("q/y"));
    let (ws, op) = (&target.workspace, &target.op);
    let moved = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let moved = &moved;
        let step = |from: InodeId, name: &'static str, to: InodeId, new: &'static str| {
            scope.spawn(move || {
                for _ in 0..300 {
                    let there = ws.rename(op, from, name.as_ref(), to, new.as_ref(), PLAIN);
                    if wait(there).is_ok() {
                        moved.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    let _ = wait(ws.rename(op, to, new.as_ref(), from, name.as_ref(), PLAIN));
                    let _ = wait(ws.lookup(op, to, new.as_ref()));
                }
            });
        };
        let top = InodeId::ROOT;
        step(top, "p", y, "p");
        step(top, "q", x, "q");
        step(p, "p.txt", q, "p.txt");
        step(q, "q.txt", p, "q.txt");
        step(p, "x", q, "x");
    });
    assert!(moved.into_inner() > 300);
    let shown = target.show();
    let mut found: Vec<_> = shown
        .iter()
        .filter(|(path, (kind, ..))| kind == "RegularFile" && path.contains(".txt"))
        .map(|(_, (.., bytes))| bytes.clone())
        .collect();
    found.sort();
    assert_eq!(
        found,
        [&b"alpha"[..], b"p", b"p/x", b"q", b"q/y"],
        "{shown:?}"
    );
    assert_eq!(same_in_both(&cas, &root, state.path()).len(), shown.len());
}

/// Two names of one file: with `NOREPLACE` the target exists. Without it there
/// is nothing to do, and both names stay.
#[test]
fn a_rename_onto_another_name_of_the_file_changes_nothing() {
    for (cas, root, state) in left() {
        let dir = copy(state.path());
        let legacy = Mount::over(cas.clone(), root.clone(), copy(state.path()));
        let ours = Target::start(&cas, &root, dir.path());
        let names = ["target/top.o", "target/debug/top-again.o"];
        let index = || fs::read(dir.path().join("overlay/index")).unwrap();
        let written = index();
        for side in [&legacy as &dyn Side, &ours] {
            let before = (side.view(), side.changes());
            assert_eq!(side.number(names[0]), side.number(names[1]));
            for (from, to) in [(0, 1), (1, 0), (0, 0)] {
                let (from, to) = (names[from], names[to]);
                assert_eq!(side.mv(from, to, PLAIN), 0, "{from} -> {to}");
                // The default one leaves this to the kernel.
                let answer = ours.mv(from, to, RenameFlags::NOREPLACE);
                assert_eq!(answer, libc::EEXIST, "{from} -> {to}");
                assert_eq!((side.view(), side.changes()), before, "{from} -> {to}");
            }
            assert_eq!(side.number(names[0]), side.number(names[1]));
        }
        assert_eq!(index(), written);
    }
}

/// Every write is in the file it was made to, wherever its name went.
#[test]
fn writes_go_on_while_the_file_is_renamed_and_renamed_over() {
    const ROUNDS: usize = 60;
    let (cas, root) = fixture_with_rules(RULES);
    let flags = OpenFlags::new(libc::O_RDWR);
    for (name, other) in [
        ("one.o", "two.o"),
        ("new.txt", "src/moved"),
        ("a.txt", "b.txt"),
    ] {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        populate(&target);
        let (ws, op, ino) = (&target.workspace, &target.op, target.ino(name));
        let done = std::sync::atomic::AtomicBool::new(false);
        let (begun, begins) = std::sync::mpsc::channel();
        let written = std::thread::scope(|scope| {
            let done = &done;
            let writer = scope.spawn(move || {
                let fh = ws.open(op, ino, flags).unwrap().fh;
                let mut at = 0;
                while !done.load(std::sync::atomic::Ordering::SeqCst) && at < 800_000 {
                    let line = format!("{at:08}");
                    let wrote = wait(ws.write(op, ino, fh, at, line.as_bytes(), flags));
                    assert_eq!(wrote.unwrap(), 8, "{name}");
                    at += 8;
                    let _ = begun.send(());
                }
                ws.release(op, ino, fh).unwrap();
                at
            });
            // It may get to run only after all the renames.
            begins.recv_timeout(SOON).expect("nothing is written");
            for _ in 0..ROUNDS {
                assert_eq!(target.mv(name, other, PLAIN), 0);
                assert_eq!(target.mv(other, name, PLAIN), 0);
            }
            assert_eq!(target.mv(name, other, PLAIN), 0);
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            writer.join().unwrap()
        });
        let expected: String = (0..written / 8).map(|n| format!("{:08}", n * 8)).collect();
        assert!(written > 0);
        let left = copy(state.path());
        for bytes in [
            target.read(other).unwrap(),
            Target::start(&cas, &root, left.path()).read(other).unwrap(),
        ] {
            assert_eq!(bytes[..written as usize], *expected.as_bytes(), "{name}");
        }

        // Another file takes the name while this one is written.
        let fh = ws.open(op, ino, flags).unwrap().fh;
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for n in 0..200 {
                    let line = format!("{n:08}");
                    let wrote = wait(ws.write(op, ino, fh, n * 8, line.as_bytes(), flags));
                    assert_eq!(wrote.unwrap(), 8, "{name}");
                }
            });
            target.create("over.o", b"over");
            assert_eq!(target.mv("over.o", other, PLAIN), 0);
            writer.join().unwrap();
        });
        let expected: String = (0..200).map(|n| format!("{n:08}")).collect();
        let bytes = wait(ws.read(op, ino, fh, 0, 1600)).unwrap();
        assert_eq!(bytes, expected.as_bytes(), "{name}");
        assert_eq!(target.read(other).unwrap(), b"over", "{name}");
        ws.release(op, ino, fh).unwrap();
        let left = copy(state.path());
        let after = Target::start(&cas, &root, left.path());
        assert_eq!(after.read(other).unwrap(), b"over", "{name}");
    }
}

/// The kernel may look a name up, and open what it found only after the rename.
#[test]
fn a_file_renamed_over_that_was_looked_up_can_still_be_opened() {
    let (cas, root) = fixture_with_rules(RULES);
    for (from, to) in [
        ("one.o", "two.o"),
        ("new.txt", "new2.txt"),
        ("one.o", "a.txt"),
    ] {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        populate(&target);
        let (ws, op, old) = (&target.workspace, &target.op, target.ino(to));
        let content = target.read(to).unwrap();
        assert_eq!(target.mv(from, to, PLAIN), 0);
        a_while();
        let fh = ws.open(op, old, READ).unwrap().fh;
        let found = wait(ws.read(op, old, fh, 0, 100)).unwrap();
        assert_eq!(found, content, "{from} -> {to}");
        ws.release(op, old, fh).unwrap();
    }
}

/// What ignores the new name is asked once both names are free, as with the
/// default jjfsd.
#[test]
fn a_rule_file_that_goes_does_not_judge_what_takes_its_name() {
    let _recording =
        set_aside::recording("a_rule_file_that_goes_does_not_judge_what_takes_its_name");
    let (cas, root) = fixture_with_rules("*.o\n.gitignore\n");
    let mut texts = [String::new(), String::new()];
    // Rules in `src`, what moves, and whether it is ignored then.
    for (rules, from, to, ignored) in [
        ("*.log\n", "src/.gitignore", "src/rules.log", false),
        ("*.log\n", "src/.gitignore", "src/rules.o", true),
        ("*.log\n", "one.o", "src/one.log", true),
        ("!.gitignore\n", "one.o", "src/.gitignore", true),
        ("*.log\n", "src/.gitignore", "src/deep/rules.log", false),
    ] {
        let legacy = Mount::new(cas.clone(), root.clone());
        let state = tempfile::tempdir().unwrap();
        let ours = Target::start(&cas, &root, state.path());
        for side in [&legacy as &dyn Side, &ours] {
            side.make("one.o", b"one");
            side.make("src/.gitignore", rules.as_bytes());
            assert!(side.hidden("src/.gitignore"));
            assert_eq!(side.mv(from, to, PLAIN), 0);
            assert_eq!(side.hidden(to), ignored, "{from} -> {to}");
        }
        assert_eq!(ours.show(), legacy.view(), "{from} -> {to}");
        let after = same_in_both(&cas, &root, state.path());
        let after = after_a_crash(&ours.show(), &after);
        for (text, side) in texts.iter_mut().zip([&legacy as &dyn Side, &ours]) {
            let shown = difference(&Lines::new(), &lines(side));
            *text += &format!("# {from} -> {to}\n{shown}{after}");
        }
    }
    both_as_recorded("rule-files-that-go", &texts);
}

/// An edit from before the rename. The default jjfsd sets it aside. Both show
/// the old name again, as no record says that it went.
#[test]
fn an_edited_file_that_was_renamed_is_at_its_new_name_after_a_crash() {
    let (cas, root) = fixture_with_rules(RULES);
    let legacy = Mount::new(cas.clone(), root.clone());
    let state = tempfile::tempdir().unwrap();
    let ours = Target::start(&cas, &root, state.path());
    for side in [&legacy as &dyn Side, &ours] {
        side.make("src/lib.rs", b"edited");
        assert_eq!(side.mv("src/lib.rs", "moved.rs", PLAIN), 0);
    }
    let left = copy(state.path());
    let shown = Target::start(&cas, &root, left.path()).show();
    assert_eq!(shown["moved.rs"].3, b"edited");
    assert_eq!(shown["src/lib.rs"].3, b"lib");
    assert!(lost(left.path()).is_empty());

    let legacy = legacy.crash(root);
    assert!(!legacy.view().contains_key("moved.rs"));
    assert_eq!(legacy.read("src/lib.rs"), b"lib");
    let state = legacy.env.state_dir.path();
    assert!(lost(state).contains(&b"edited".to_vec()));
}
