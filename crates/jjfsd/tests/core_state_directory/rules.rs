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

//! What is ignored after the rules have changed, and names that jj reserves.

use core_vfs::core_vfs::types::TimeOrNow;
use jj_lib::gitignore::GitIgnoreError;
use jjfsd::settings::IgnoreFile;

use super::exchange::SWAP;
use super::rename::*;
use super::*;

fn apply_excludes(target: &Target, rules: &str) {
    let file = IgnoreFile {
        origin: "excludes".to_owned(),
        content: rules.as_bytes().to_vec(),
    };
    target.overlay.classifier().apply_excludes(&[file]);
}

/// Asks the rules again for every ignored entry, as a snapshot does. The
/// `.gitignore` of the tree has `rules`, and `tracked` is what the tree has.
fn look_again(target: &Target, rules: &str, tracked: &[&str]) {
    let read = |_: &_, _: &str| Some(rules.as_bytes().to_vec());
    let classifier = target.overlay.classifier();
    classifier.reclassify(&read, &|path| Some(tracked.contains(&path)));
}

/// Whether a new file is ignored at each of the `paths`.
fn hides<const N: usize>(target: &Target, paths: [&str; N]) -> [bool; N] {
    paths.map(|path| {
        target.create(path, b"made");
        let hidden = target.is_ignored(path);
        target.unlink(path).unwrap();
        hidden
    })
}

/// However a `.gitignore` changes, the next new name goes by the new rules, and
/// the next snapshot asks them for what is ignored already.
#[test]
fn every_change_of_a_rule_file_counts_at_once_and_is_noted() {
    let _recording =
        set_aside::recording("every_change_of_a_rule_file_counts_at_once_and_is_noted");
    type Change = fn(&Target);
    let changes: [(&str, Change, [bool; 2]); 9] = [
        (
            "write",
            |t| t.write("newdir/.gitignore", 0, b"*.b"),
            [false, true],
        ),
        (
            "append",
            |t| t.write("newdir/.gitignore", 4, b"*.b\n"),
            [true, true],
        ),
        (
            "truncate",
            |t| t.truncate("newdir/.gitignore", 0),
            [false, false],
        ),
        (
            "remove",
            |t| t.unlink("newdir/.gitignore").unwrap(),
            [false, false],
        ),
        (
            "create",
            |t| t.create("newdir/deep/.gitignore", b"!*.a\n"),
            [false, false],
        ),
        (
            "rename away",
            |t| assert_eq!(t.mv("newdir/.gitignore", "newdir/x", PLAIN), 0),
            [false, false],
        ),
        (
            "rename over",
            |t| assert_eq!(t.mv("newdir/rules", "newdir/.gitignore", PLAIN), 0),
            [false, true],
        ),
        (
            "exchange",
            |t| assert_eq!(t.mv("newdir/rules", "newdir/.gitignore", SWAP), 0),
            [false, true],
        ),
        (
            "symlink",
            |t| {
                t.unlink("newdir/.gitignore").unwrap();
                t.symlink("newdir/.gitignore", "rules").unwrap();
            },
            [false, false],
        ),
    ];
    for (what, change, expected) in changes {
        let (cas, root) = fixture_with_rules("");
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        apply_excludes(&target, "");
        target.mkdir("newdir", 0o755).unwrap();
        target.mkdir("newdir/deep", 0o755).unwrap();
        target.create("newdir/.gitignore", b"*.a\n");
        target.create("newdir/rules", b"*.b\n");
        target.create("newdir/deep/kept.a", b"kept");
        assert!(target.is_ignored("newdir/deep/kept.a"), "{what}");
        look_again(&target, "", &[]);
        let classifier = target.overlay.classifier();
        assert!(!classifier.reclassify_pending(), "{what}");

        change(&target);
        assert!(classifier.reclassify_pending(), "{what}");
        let names = ["newdir/deep/n.a", "newdir/deep/n.b"];
        assert_eq!(hides(&target, names), expected, "{what}");
        let left = copy(state.path());
        look_again(&target, "", &[]);
        assert_eq!(
            target.is_ignored("newdir/deep/kept.a"),
            expected[0],
            "{what}"
        );
        for at in [state.path(), left.path()] {
            let shown = same_in_both(&cas, &root, copy(at).path());
            assert_eq!(shown["newdir/deep/kept.a"].3, b"kept", "{what}");
        }
    }
}

/// The same for one that is as in the tree, whose first change is another way
/// than any later one. A change that keeps the bytes is none of the rules.
#[test]
fn the_first_change_of_a_rule_file_of_the_tree_counts_at_once_and_is_noted() {
    type Change = fn(&Target);
    const RULES: &str = "*.a\n*.b\n";
    let changes: [(&str, Change, bool, [bool; 2]); 10] = [
        (
            "emptied",
            |t| t.truncate(".gitignore", 0),
            true,
            [false, false],
        ),
        ("cut", |t| t.truncate(".gitignore", 4), true, [true, false]),
        (
            "cut in a line",
            |t| t.truncate(".gitignore", 6),
            true,
            [true, false],
        ),
        (
            "longer",
            |t| t.truncate(".gitignore", 10),
            true,
            [true, true],
        ),
        (
            "one byte",
            |t| t.write(".gitignore", 1, b"x"),
            true,
            [false, true],
        ),
        (
            "emptied after a chmod",
            |t| {
                t.chmod(".gitignore", 0o755);
                t.truncate(".gitignore", 0);
            },
            true,
            [false, false],
        ),
        (
            "same length",
            |t| t.truncate(".gitignore", 8),
            false,
            [true, true],
        ),
        (
            "executable",
            |t| t.chmod(".gitignore", 0o755),
            false,
            [true, true],
        ),
        (
            "other mode",
            |t| t.chmod(".gitignore", 0o600),
            false,
            [true, true],
        ),
        (
            "other time",
            |t| {
                let changes = AttrChanges {
                    mtime: Some(TimeOrNow::Now),
                    ..Default::default()
                };
                t.set(".gitignore", changes);
            },
            false,
            [true, true],
        ),
    ];
    let mut wrong = Vec::new();
    for (what, change, noted, expected) in changes {
        let (cas, root) = fixture_with_rules(RULES);
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        apply_excludes(&target, "");
        target.create("kept.a", b"kept");
        target.create("kept.b", b"kept");
        assert!(target.is_ignored("kept.a"), "{what}");
        look_again(&target, RULES, &[]);
        let classifier = target.overlay.classifier();
        assert!(!classifier.reclassify_pending(), "{what}");

        change(&target);
        if classifier.reclassify_pending() != noted {
            wrong.push(what);
        }
        assert_eq!(hides(&target, ["n.a", "n.b"]), expected, "{what}");
        look_again(&target, RULES, &[]);
        let ignored = ["kept.a", "kept.b"].map(|path| target.is_ignored(path));
        assert_eq!(ignored, expected, "{what}");
    }
    assert!(
        wrong.is_empty(),
        "noted, or not, against the rule: {wrong:?}"
    );
}

/// The excludes of the user count before any `.gitignore`, from the moment they
/// change. What is a change stays one.
#[test]
fn excludes_that_change_count_at_once() {
    let _recording = set_aside::recording("excludes_that_change_count_at_once");
    let (cas, root) = fixture_with_rules("!keep.a\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let names = ["src/n.a", "src/n.b", "src/keep.a"];
    apply_excludes(&target, "*.a\n");
    assert_eq!(hides(&target, names), [true, false, false]);
    target.create("one.a", b"one");
    target.create("one.b", b"one");
    look_again(&target, "!keep.a\n", &[]);

    apply_excludes(&target, "*.b\n");
    let classifier = target.overlay.classifier();
    assert!(classifier.reclassify_pending());
    assert_eq!(hides(&target, names), [false, true, false]);
    let left = copy(state.path());
    look_again(&target, "!keep.a\n", &[]);
    assert!(!target.is_ignored("one.a"));
    assert!(!target.is_ignored("one.b"));
    for at in [state.path(), left.path()] {
        let shown = same_in_both(&cas, &root, copy(at).path());
        assert_eq!(shown["one.a"].3, b"one");
        assert_eq!(shown["one.b"].3, b"one");
    }

    // Excludes that cannot be parsed hide nothing new, and what is hidden
    // stays that until good ones come.
    target.create("two.b", b"two");
    let error = GitIgnoreError::ReadFile {
        path: "excludes".into(),
        source: std::io::Error::other("unreadable"),
    };
    classifier.apply_base(vec![b"unreadable".to_vec()], Err(error));
    assert_eq!(hides(&target, names), [false, false, false]);
    look_again(&target, "!keep.a\n", &[]);
    assert!(target.is_ignored("two.b"));
    assert!(classifier.reclassify_pending());
    apply_excludes(&target, "*.a\n");
    look_again(&target, "!keep.a\n", &[]);
    assert!(!target.is_ignored("two.b"));
}

/// jj records no `.git` and no `.jj`, so what is made there is ignored,
/// whatever the rules and the tree say, and stays that over a restart.
#[test]
fn reserved_names_are_ignored_whatever_the_rules_say() {
    let _recording = set_aside::recording("reserved_names_are_ignored_whatever_the_rules_say");
    let cas = Arc::new(FakeCas::new());
    let jj = cas.insert_tree(vec![file("x", cas.insert_file(b"of the tree"))]);
    let sub = cas.insert_tree(vec![tree(".jj", jj)]);
    let rules = "!.git\n!.git/**\n!.jj\n";
    let root = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(rules.as_bytes())),
        tree("sub", sub),
    ]);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    // Even as long as nobody can read the rules.
    cas.inject_error(
        Rpc::ReadFile,
        VfsError::new(VfsErrorKind::Unavailable, "away"),
    );
    let before = target.generation();
    target.mkdir(".git", 0o755).unwrap();
    target.mkdir(".git/refs", 0o755).unwrap();
    target.create(".git/refs/head", b"head");
    target.create("sub/.git", b"gitdir: elsewhere");
    target.create("sub/.jj/new", b"new");
    assert_eq!(target.generation(), before, "a change is announced");
    cas.clear_error(Rpc::ReadFile);
    target.mkdir("links", 0o755).unwrap();
    target.symlink("links/.git", "../.git").unwrap();
    target.symlink("links/.jj", "../sub/.jj").unwrap();
    // One that the tree had is removed for jj, and the new one is not its.
    target.unlink("sub/.jj/x").unwrap();
    target.create("sub/.jj/x", b"mine");
    // Programs replace files there, and git links them.
    target.create(".git/head.lock", b"new head");
    assert_eq!(target.mv(".git/head.lock", ".git/refs/head", PLAIN), 0);
    target.mkdir("sub/clone", 0o755).unwrap();
    target.mkdir("sub/clone/.git", 0o755).unwrap();
    assert_eq!(target.ln(".git/refs/head", "sub/clone/.git/head"), 0);

    let reserved = [
        ".git",
        ".git/refs",
        ".git/refs/head",
        "sub/.git",
        "sub/.jj/new",
        "sub/.jj/x",
        "links/.git",
        "links/.jj",
        "sub/clone/.git",
        "sub/clone/.git/head",
    ];
    let check = |target: &Target, when: &str| {
        for path in reserved {
            assert!(target.is_ignored(path), "{when}: {path}");
        }
    };
    check(&target, "made");
    // Names that only look like them are as any other.
    let others = ["git", ".gitx", "sub/.Git", "sub/x.jj"];
    assert_eq!(hides(&target, others), [false; 4]);

    let tracked = ["sub/.jj/x"];
    apply_excludes(&target, "");
    target.write(".gitignore", 0, b"!");
    look_again(&target, rules, &tracked);
    check(&target, "looked again");
    let shown = same_in_both(&cas, &root, copy(state.path()).path());
    assert_eq!(shown[".git/refs/head"].3, b"new head");
    assert_eq!(shown["sub/.jj/new"].3, b"new");
    let left = copy(state.path());
    let next = Target::start(&cas, &root, left.path());
    apply_excludes(&next, "");
    for path in ["sub/clone/.git/head", "sub/.jj/new", "links/.git"] {
        assert_eq!(next.ino(path), next.ino(path));
    }
    look_again(&next, rules, &tracked);
    for path in [".git/refs/head", "sub/.git", "sub/.jj/new", "links/.git"] {
        assert!(next.is_ignored(path), "after a restart: {path}");
    }
}

/// A repository moves with its `.git`, whose files may have several names. Once
/// a `.git` itself has another name, the usual rules hold for what is in it.
#[test]
fn a_reserved_directory_moves_and_is_ordinary_under_another_name() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    apply_excludes(&target, "");
    target.mkdir("repo", 0o755).unwrap();
    target.mkdir("repo/.git", 0o755).unwrap();
    target.create("repo/file", b"file");
    target.create("repo/.git/head", b"head");
    target.create("repo/.git/x.o", b"object");
    target.create("repo/.git/one", b"linked");
    assert_eq!(target.ln("repo/.git/one", "repo/.git/two"), 0);
    assert_eq!(target.mv("repo", "moved", PLAIN), 0);
    look_again(&target, "*.o\n", &[]);
    for path in ["moved/.git", "moved/.git/head", "moved/.git/two"] {
        assert!(target.is_ignored(path), "{path}");
    }
    assert!(!target.is_ignored("moved/file"));

    target.unlink("moved/.git/two").unwrap();
    let before = target.generation();
    assert_eq!(target.mv("moved/.git", "moved/old", PLAIN), 0);
    assert!(target.generation() > before);
    look_again(&target, "*.o\n", &[]);
    for path in ["moved/old", "moved/old/head", "moved/old/one"] {
        assert!(!target.is_ignored(path), "{path}");
    }
    assert!(target.is_ignored("moved/old/x.o"));
    let shown = same_in_both(&cas, &root, copy(state.path()).path());
    assert_eq!(shown["moved/old/head"].3, b"head");
    assert_eq!(shown["moved/old/one"].3, b"linked");
    assert_eq!(shown["moved/old/x.o"].3, b"object");
}

/// What jj has, or may record, does not become a reserved name by a rename: it
/// would be a change that jj-daemon refuses with everything else. `mv` makes a
/// copy then, which is ignored.
#[test]
fn a_change_does_not_move_to_a_reserved_name() {
    let (cas, root) = fixture_with_rules(RULES);
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    populate(&target);
    target.mkdir("newdir/.git", 0o755).unwrap();
    target.create("newdir/.git/head", b"head");
    let shown = target.show();
    for from in ["a.txt", "link", "src", "new.txt", "soft", "newdir", "empty"] {
        for to in [".git", "src/.jj", "target/.git"] {
            if !to.starts_with(&format!("{from}/")) {
                let answer = target.mv(from, to, PLAIN);
                assert_eq!(answer, libc::EXDEV, "{from} -> {to}");
            }
        }
    }
    for (one, other) in [("new.txt", "newdir/.git/head"), ("empty", "newdir/.git")] {
        assert_eq!(target.mv(one, other, SWAP), libc::EXDEV, "{one}");
        assert_eq!(target.mv(other, one, SWAP), libc::EXDEV, "{one}");
    }
    assert_eq!(target.show(), shown);
    // What is ignored already may.
    assert_eq!(target.mv("one.o", "newdir/.git/one", PLAIN), 0);
    assert_eq!(target.mv("target", ".git", PLAIN), 0);
    for path in ["newdir/.git/one", ".git", ".git/sub/deep"] {
        assert!(target.is_ignored(path), "{path}");
    }
}
