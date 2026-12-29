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

//! Ignored files are private: no snapshot reports one, whatever moved it or
//! came to its name, and no other name shows its bytes. The linked tests in
//! `write_classify`, `write_overlay_kinds` and `write_overlay_recovery` say so,
//! too, but fail here at checks of other things before they get that far.

use std::collections::BTreeMap;

use crate::cas::TreeId;
use crate::control::ControlHandler as _;
use crate::fake_cas::FakeCas;
use crate::filesystem::Filesystem as _;
use crate::overlay_index::aside_path;
use crate::types::INodeNo;
use crate::types::RenameFlags;
use crate::write_support::owner;
use crate::write_support_dirs::Mount;
use crate::write_support_dirs::file;
use crate::write_support_dirs::fixture_with_rules;
use crate::write_support_dirs::tree;

fn with_rules(rules: &str) -> (Mount, TreeId) {
    let (cas, root) = fixture_with_rules(rules);
    (Mount::new(cas, root.clone()), root)
}

/// The paths of the next snapshot.
fn reported(m: &Mount) -> Vec<String> {
    let entries = m.handler().snapshot().unwrap().entries;
    entries.into_iter().map(|entry| entry.repo_path).collect()
}

/// `RENAME_EXCHANGE` of two names in the root. The errno, or 0.
fn exchange(m: &Mount, one: &str, other: &str) -> i32 {
    let (top, flags) = (INodeNo::ROOT, RenameFlags::EXCHANGE);
    let (one, other) = (one.as_ref(), other.as_ref());
    let done = m.fs.rename(owner(), top, one, top, other, flags);
    done.map_or_else(|error| error.errno(), |()| 0)
}

/// Every path below `dir` with its bytes, or its target.
fn shown(m: &Mount, dir: &str) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    for name in m.list(dir) {
        let path = [dir, &name].join("/").trim_start_matches('/').to_owned();
        let bytes = match m.attr(&path).kind {
            crate::types::FileType::Directory => {
                found.extend(shown(m, &path));
                Vec::new()
            }
            crate::types::FileType::Symlink => {
                let target = m.fs.readlink(owner(), m.ino(&path)).unwrap();
                target.into_encoded_bytes()
            }
            _ => m.read(&path),
        };
        found.insert(path, bytes);
    }
    found
}

/// No snapshot has seen it at its old name, so none may say anything of it.
#[test]
fn a_new_file_that_moves_to_an_ignored_name_is_not_reported() {
    let (m, root) = with_rules("target/\n*.o\n");
    m.mkdir("target");
    m.write("notes.txt", b"notes");
    m.rename("notes.txt", "target/notes.txt");
    m.write("main.tmp", b"object");
    m.rename("main.tmp", "main.o");
    m.symlink("soft", "somewhere");
    m.rename("soft", "soft.o");
    let not_reported = |m: &Mount| {
        assert_eq!(reported(m), [""; 0]);
        assert_eq!(m.read("target/notes.txt"), b"notes");
        assert_eq!(m.read("main.o"), b"object");
    };
    not_reported(&m);
    not_reported(&m.crash(root));
}

#[test]
fn what_a_build_makes_in_a_renamed_directory_is_not_reported() {
    let (m, root) = with_rules("*.o\n");
    m.rename("src", "src2");
    let renamed = reported(&m);
    assert!(renamed.contains(&"src2".to_owned()), "{renamed:?}");
    m.write("src2/new.o", b"object");
    m.write("src2/deep/new.o", b"object");
    let not_reported = |m: &Mount| {
        let paths = reported(m);
        assert!(!paths.iter().any(|it| it.ends_with(".o")), "{paths:?}");
        assert_eq!(m.read("src2/new.o"), b"object");
        assert_eq!(m.read("src2/deep/new.o"), b"object");
    };
    not_reported(&m);
    not_reported(&m.crash(root));
}

/// Two directories of the tree, `p` and `q`, each with a file in it.
fn two_directories() -> (Mount, TreeId) {
    let cas = std::sync::Arc::new(FakeCas::new());
    let of = |bytes: &[u8]| cas.insert_tree(vec![file("keep.rs", cas.insert_file(bytes))]);
    let root = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        tree("p", of(b"of p")),
        tree("q", of(b"of q")),
    ]);
    (Mount::new(cas, root.clone()), root)
}

/// No record says that two directories of the tree were exchanged. After a
/// crash both are back, and what is ignored in one would be in the other.
#[test]
fn directories_with_only_an_ignored_entry_are_not_exchanged() {
    type Fill = fn(&Mount);
    let fills: [(&str, Fill); 4] = [
        ("a file in one", |m| m.write("p/x.o", b"FROM P")),
        ("a file in the other", |m| m.write("q/x.o", b"FROM Q")),
        ("a symlink", |m| m.symlink("p/x.o", "FROM P")),
        ("a hard link", |m| {
            m.write("y.o", b"FROM P");
            m.link("y.o", "p/x.o").unwrap();
        }),
    ];
    type Before = fn(&Mount);
    let before: [(&str, &str, Before); 3] = [
        ("at once", "p", |_| ()),
        ("after a rename", "r", |m| m.rename("p", "r")),
        ("after a compaction", "p", |m| {
            m.env.overlay.set_compaction_slack(0);
            m.env.overlay.compact_index();
        }),
    ];
    for (what, fill) in fills {
        for (when, p, before) in before {
            let (m, root) = two_directories();
            fill(&m);
            before(&m);
            let old = shown(&m, "");
            assert_eq!(exchange(&m, p, "q"), libc::EXDEV, "{what}, {when}");
            assert_eq!(shown(&m, ""), old, "{what}, {when}");
            let paths = reported(&m);
            assert!(!paths.iter().any(|it| it.ends_with(".o")), "{paths:?}");
            if p == "p" {
                assert_eq!(shown(&m.crash(root), ""), old, "{what}, {when}");
            }
        }
    }
    // It is what is ignored that is in the way.
    let (m, _) = two_directories();
    assert_eq!(exchange(&m, "p", "q"), 0);
    assert_eq!(m.read("p/keep.rs"), b"of q");
}

/// An older jjfsd exchanged two names in steps, and set the records of the
/// first aside under the number of its inode alone. If it was killed between
/// the steps, nothing says where they belong.
#[test]
fn what_an_older_exchange_set_aside_is_never_at_a_visible_name() {
    // The later form says where it was, but not that it may be at `vis`.
    let forms = ["/aside-7".to_owned(), aside_path(7, "out1", None)];
    for form in forms {
        let (m, root) = with_rules("*.o\nout*/\n");
        m.mkdir("out1");
        m.write("out1/secret.txt", b"SECRET");
        m.mkdir("vis");
        m.write("vis/x.o", b"X");
        let at = m.env.state_dir.path().join("overlay/index");
        let before = std::fs::read_to_string(&at).unwrap();
        let steps = [
            format!("mv\tout1\t{form}\n"),
            "mv\tvis\tout1\n".to_owned(),
            format!("mv\t{form}\tvis\n"),
        ];
        // The last step makes the directory visible as the user asked, so the
        // steps before it are of interest.
        for done in 1..steps.len() {
            let dir = tempfile::tempdir().unwrap();
            crate::write_support_crash::copy(m.env.state_dir.path(), dir.path());
            let text = before.clone() + &steps[..done].concat();
            std::fs::write(dir.path().join("overlay/index"), text).unwrap();
            let after = Mount::over(m.env.cas.clone(), root.clone(), dir);
            let everything = shown(&after, "");
            let secret =
                |(path, bytes): (&String, &Vec<u8>)| (bytes == b"SECRET").then(|| path.clone());
            let at: Vec<_> = everything.iter().filter_map(secret).collect();
            let hidden = at.iter().all(|path| path.starts_with("out"));
            assert!(hidden, "{form:?}, {done} done: at {at:?}");
            let paths = reported(&after);
            let private = |path: &String| path.contains("secret") || path == "vis";
            assert!(
                !paths.iter().any(private),
                "{form:?}, {done} done: {paths:?}"
            );
            // Nor is it gone.
            let state = after.env.state_dir.path();
            let kept = !at.is_empty() || files_below(state).contains(&b"SECRET".to_vec());
            assert!(kept, "{form:?}, {done} done");
        }
    }
}

fn files_below(dir: &std::path::Path) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_below(&path));
        } else {
            found.push(std::fs::read(&path).unwrap());
        }
    }
    found
}

/// A symlink stood in its place, so nobody has read the rules before.
#[test]
fn rules_that_a_checkout_uncovers_count_for_the_next_new_file() {
    let cas = std::sync::Arc::new(FakeCas::new());
    let top = |sub: Vec<crate::cas::TreeEntry>| {
        cas.insert_tree(vec![
            file(".gitignore", cas.insert_file(b"sub/.gitignore\n")),
            tree("sub", cas.insert_tree(sub)),
        ])
    };
    let a = || file("a", cas.insert_file(b"a"));
    let m = Mount::new(cas.clone(), top(vec![a()]));
    m.symlink("sub/.gitignore", "somewhere");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let rules = file(".gitignore", cas.insert_file(b"*.o\n"));
    let next = top(vec![a(), rules]);
    m.handler().checkout(&next, Some(generation)).unwrap();
    m.write("sub/x.o", b"object");
    m.write("sub/x.rs", b"source");
    assert_eq!(reported(&m), ["sub/x.rs"]);
}
