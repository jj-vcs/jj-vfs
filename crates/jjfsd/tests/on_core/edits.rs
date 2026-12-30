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

//! What a program wrote is reported with its bytes and never lost, also when
//! an operation in between is refused. The linked tests in
//! `write_overlay_kinds`, `write_overlay_restart`, `write_overlay_write_ahead`,
//! `write_symlink_restart`, `write_manifest` and `write_untrack_keep` say so,
//! too, but fail here at checks of other things before they get that far.

use std::path::PathBuf;
use std::sync::Arc;

use crate::cas::TreeEntry;
use crate::cas::TreeId;
use crate::control::ChangedEntryKind;
use crate::control::ControlHandler as _;
use crate::error::VfsError;
use crate::error::VfsResult;
use crate::fake_cas::FakeCas;
use crate::fake_cas::Rpc;
use crate::filesystem::Filesystem as _;
use crate::types::RenameFlags;
use crate::write_support::owner;
use crate::write_support_control::entry;
use crate::write_support_dirs::Mount;
use crate::write_support_dirs::file;
use crate::write_support_dirs::fixture;
use crate::write_support_dirs::fixture_with_rules;
use crate::write_support_dirs::symlink;
use crate::write_support_dirs::tree;

fn with_rules(rules: &str) -> (Mount, TreeId) {
    let (cas, root) = fixture_with_rules(rules);
    (Mount::new(cas, root.clone()), root)
}

fn reported(m: &Mount) -> Vec<String> {
    let entries = m.handler().snapshot().unwrap().entries;
    entries.into_iter().map(|entry| entry.repo_path).collect()
}

/// A rename in the root.
fn rename(m: &Mount, from: &str, to: &str) -> VfsResult<()> {
    let (top, flags) = (crate::types::INodeNo::ROOT, RenameFlags::new(0));
    m.fs.rename(owner(), top, from.as_ref(), top, to.as_ref(), flags)
}

fn data_files(m: &Mount) -> usize {
    let data = m.env.state_dir.path().join("overlay/data");
    std::fs::read_dir(data).map_or(0, Iterator::count)
}

/// The text of every file in the state directory outside the ignored files.
fn mentions(m: &Mount, text: &str) -> bool {
    fn look(dir: PathBuf, text: &[u8]) -> bool {
        std::fs::read_dir(dir).unwrap().any(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() {
                return look(path, text);
            }
            let bytes = std::fs::read(path).unwrap();
            bytes.windows(text.len()).any(|part| part == text)
        })
    }
    look(m.env.state_dir.path().to_owned(), text.as_bytes())
}

/// A snapshot has seen the file at its new name, so jj tracks it there.
#[test]
fn an_edit_in_a_renamed_directory_is_reported_whatever_a_new_rule_says() {
    let (m, root) = with_rules("");
    m.rename("src", "src2");
    assert!(reported(&m).contains(&"src2".to_owned()));
    m.write(".gitignore", b"*.rs\nsrc2/\n");
    m.write("src2/lib.rs", b"edited");
    let object = m.env.cas.insert_file(b"edited");
    let entries = m.handler().snapshot().unwrap().entries;
    let edit = entry::file("src2/lib.rs", object);
    assert!(entries.contains(&edit), "{entries:?}");
    assert_eq!(m.read("src2/lib.rs"), b"edited");
    let m = m.crash(root);
    assert_eq!(m.read("src2/lib.rs"), b"edited");
}

/// No snapshot has seen it there, so the rule counts as for a new file.
#[test]
fn an_edit_that_becomes_ignored_in_a_renamed_directory_stays_on_the_mount() {
    let (m, root) = with_rules("");
    m.rename("src", "src2");
    m.write(".gitignore", b"*.rs\n");
    m.write("src2/lib.rs", b"edited");
    // The rename, and the new rules. The edited file is in the tree of `src2`
    // that a rename brings, and is taken out of it, not uploaded.
    let entries = m.handler().snapshot().unwrap().entries;
    let paths: Vec<_> = entries.iter().map(|it| it.repo_path.as_str()).collect();
    assert_eq!(paths, [".gitignore", "src", "src2", "src2/lib.rs"]);
    let rules = m.env.cas.insert_file(b"*.rs\n");
    assert_eq!(entries[0], entry::file(".gitignore", rules));
    assert!(matches!(entries[1].kind, ChangedEntryKind::Deleted));
    assert!(matches!(entries[2].kind, ChangedEntryKind::Tree { .. }));
    assert!(matches!(entries[3].kind, ChangedEntryKind::Deleted));
    assert_eq!(m.read("src2/lib.rs"), b"edited");
    let m = m.crash(root);
    assert_eq!(m.read("src2/lib.rs"), b"edited");
}

/// The ignored directory `out` stands where the next tree has one, too, whose
/// listing does not come.
#[test]
fn a_checkout_that_cannot_read_what_it_uncovers_changes_nothing() {
    let (m, root) = with_rules("out/\n");
    m.mkdir("out");
    m.mkdir("out/sub");
    m.write("out/sub/a.txt", b"mine");
    m.write("a.txt", b"edited");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let cas = &m.env.cas;
    let sub = cas.insert_tree(vec![file("b.txt", cas.insert_file(b"theirs"))]);
    let out = cas.insert_tree(vec![tree("sub", sub)]);
    let rules = file(".gitignore", cas.insert_file(b"out/\n"));
    let next = cas.insert_tree(vec![rules, tree("out", out)]);
    cas.inject_error_at(Rpc::ReadTree, "out", VfsError::unavailable("it is down"));
    let failed = m.handler().checkout(&next, Some(generation));
    assert!(failed.is_err());
    let unchanged = |m: &Mount| {
        assert_eq!(m.handler().current_root(), root);
        assert_eq!(m.read("out/sub/a.txt"), b"mine");
        assert_eq!(m.read("a.txt"), b"edited");
        assert_eq!(m.list("out/sub"), ["a.txt"]);
        assert_eq!(reported(m), ["a.txt"]);
    };
    unchanged(&m);
    m.env.cas.clear_error(Rpc::ReadTree);
    unchanged(&m);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let generation = m.env.overlay.current_generation();
    m.handler().checkout(&next, Some(generation)).unwrap();
    assert_eq!(m.read("out/sub/a.txt"), b"mine");
    assert_eq!(m.read("out/sub/b.txt"), b"theirs");
}

#[test]
fn a_removal_that_could_not_be_written_holds_after_a_compaction_and_a_crash() {
    let (m, root) = with_rules("*.o\n");
    m.env.overlay.set_compaction_slack(0);
    m.write("keep.o", b"KEEP");
    m.write("gone.o", b"gone");
    m.write("a.txt", b"edited");
    m.env.overlay.fail_index_appends(1);
    let top = crate::types::INodeNo::ROOT;
    let is_gone = m.fs.unlink(owner(), top, "gone.o".as_ref()).is_ok();
    m.env.overlay.fail_index_appends(0);
    m.write("new.o", b"NEW");
    m.env.overlay.compact_index();
    let m = m.crash(root);
    assert_eq!(m.list("").contains(&"gone.o".to_owned()), !is_gone);
    assert_eq!(m.read("keep.o"), b"KEEP");
    assert_eq!(m.read("new.o"), b"NEW");
    assert_eq!(m.read("a.txt"), b"edited");
}

const ENV_RULES: &[u8] = b"*.env\n";

/// The tree with the ignored files `names` in `src`, each with its name as its
/// bytes.
fn with_envs(cas: &FakeCas, names: &[&str]) -> TreeId {
    let named = |name: &&str| file(name, cas.insert_file(name.as_bytes()));
    let mut src: Vec<TreeEntry> = names.iter().map(named).collect();
    src.push(file("lib.rs", cas.insert_file(b"lib")));
    src.sort_by(|a, b| a.name.cmp(&b.name));
    cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(ENV_RULES)),
        tree("src", cas.insert_tree(src)),
    ])
}

fn keep(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

/// `jj file untrack` right after a write that no snapshot has.
#[test]
fn a_strict_checkout_that_keeps_a_file_is_refused_while_a_write_is_not_reported() {
    let cas = Arc::new(FakeCas::new());
    let root = with_envs(&cas, &["a.env"]);
    let m = Mount::new(cas, root.clone());
    m.handler().snapshot().unwrap();
    m.write("src/a.env", b"late");
    let untracked = with_envs(&m.env.cas, &[]);
    let keeps = keep(&["src/a.env"]);
    let refused = m.handler().checkout_keeping(&untracked, None, &keeps);
    assert!(refused.is_err());
    assert_eq!(m.handler().current_root(), root);
    assert_eq!(m.read("src/a.env"), b"late");
    assert_eq!(reported(&m), ["src/a.env"]);
}

#[test]
fn a_file_that_was_edited_committed_and_untracked_keeps_its_last_bytes() {
    let cas = Arc::new(FakeCas::new());
    let root = with_envs(&cas, &["a.env"]);
    let m = Mount::new(cas, root);
    let commit = |m: &Mount, bytes: &[u8]| {
        m.write("src/a.env", bytes);
        let generation = m.handler().snapshot().unwrap().snapshot_gen;
        let cas = &m.env.cas;
        let src = cas.insert_tree(vec![
            file("a.env", cas.insert_file(bytes)),
            file("lib.rs", cas.insert_file(b"lib")),
        ]);
        let rules = file(".gitignore", cas.insert_file(ENV_RULES));
        let next = cas.insert_tree(vec![rules, tree("src", src)]);
        m.handler().checkout(&next, Some(generation)).unwrap();
    };
    commit(&m, b"first");
    commit(&m, b"second, longer");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let untracked = with_envs(&m.env.cas, &[]);
    let keeps = keep(&["src/a.env"]);
    let checkout = m.handler();
    checkout
        .checkout_keeping(&untracked, Some(generation), &keeps)
        .unwrap();
    let kept = |m: &Mount| {
        assert_eq!(m.read("src/a.env"), b"second, longer");
        assert_eq!(reported(m), [""; 0]);
    };
    kept(&m);
    let m = m.crash(untracked.clone());
    kept(&m);
    kept(&m.restart(untracked));
}

/// The copy of the first is made before the content of the second is asked
/// for.
#[test]
fn a_checkout_that_fails_at_the_second_file_to_keep_leaves_no_copy_of_the_first() {
    let cas = Arc::new(FakeCas::new());
    let root = with_envs(&cas, &["a.env", "b.env"]);
    let m = Mount::new(cas, root.clone());
    m.write("src/a.env", b"edited");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let before = data_files(&m);
    let down = || VfsError::unavailable("it is down");
    m.env.cas.inject_error(Rpc::ReadFile, down());
    let untracked = with_envs(&m.env.cas, &[]);
    let keeps = keep(&["src/a.env", "src/b.env"]);
    let failed = m
        .handler()
        .checkout_keeping(&untracked, Some(generation), &keeps);
    assert!(failed.is_err());
    m.env.cas.clear_error(Rpc::ReadFile);
    assert_eq!(data_files(&m), before);
    assert_eq!(m.handler().current_root(), root);
    let m = m.crash(root);
    assert_eq!(m.read("src/a.env"), b"edited");
    assert_eq!(m.read("src/b.env"), b"b.env");
    assert_eq!(reported(&m), ["src/a.env"]);
}

/// The tree does not have the file, so there is no deletion to report.
#[test]
fn a_file_that_came_back_and_is_made_again_under_a_rule_is_reported_as_a_file() {
    let (m, root) = with_rules("");
    m.write(".gitignore", b"*.o\n");
    m.write("src/y.o", b"restored");
    let m = m.restart(root);
    assert_eq!(m.read("src/y.o"), b"restored");
    m.write(".gitignore", b"");
    assert!(reported(&m).contains(&"src/y.o".to_owned()));
    m.write(".gitignore", b"*.o\n");
    reported(&m);
    m.unlink("src/y.o");
    m.write("src/y.o", b"made again");
    let entries = m.handler().snapshot().unwrap().entries;
    let of = |path: &str, bytes: &[u8]| entry::file(path, m.env.cas.insert_file(bytes));
    let expected = [of(".gitignore", b"*.o\n"), of("src/y.o", b"made again")];
    assert_eq!(entries, expected);
}

#[test]
fn a_rename_to_a_visible_name_on_a_full_disk_happens_or_changes_nothing() {
    let (m, root) = with_rules("*.o\n");
    m.write("x.o", b"moves out");
    m.write("a.txt", b"edited");
    // No reserve helps.
    m.env.overlay.fail_index_appends(1000);
    let refused = rename(&m, "x.o", "x.txt").unwrap_err();
    assert_eq!(refused.errno(), libc::ENOSPC);
    let refused = rename(&m, "x.o", "a.txt").unwrap_err();
    assert_eq!(refused.errno(), libc::ENOSPC);
    let unchanged = |m: &Mount| {
        assert_eq!(m.read("x.o"), b"moves out");
        assert_eq!(m.read("a.txt"), b"edited");
        assert!(m.try_ino("x.txt").is_err());
        assert_eq!(reported(m), ["a.txt"]);
    };
    unchanged(&m);
    m.env.overlay.fail_index_appends(0);
    let m = m.crash(root.clone());
    unchanged(&m);
    // The room that is kept free for removals is enough, or it is refused.
    m.env.overlay.fill_disk_until_reserve_released();
    let moved = rename(&m, "x.o", "x.txt");
    let (is, is_not) = match &moved {
        Ok(()) => ("x.txt", "x.o"),
        Err(error) => {
            assert_eq!(error.errno(), libc::ENOSPC);
            ("x.o", "x.txt")
        }
    };
    let m = m.crash(root);
    assert_eq!(m.read(is), b"moves out");
    assert!(m.try_ino(is_not).is_err());
}

#[test]
fn a_symlink_that_is_refused_leaves_nothing() {
    let (m, root) = with_rules("*.o\n");
    m.symlink("old.o", "OLD_TARGET");
    m.write("a.txt", b"edited");
    let top = crate::types::INodeNo::ROOT;
    m.env.overlay.fail_index_appends(1000);
    for name in ["plain", "new.o"] {
        let made =
            m.fs.symlink(owner(), top, name.as_ref(), "USER_TARGET".as_ref());
        assert_eq!(made.unwrap_err().errno(), libc::ENOSPC, "{name}");
    }
    for to in ["plain", "new.o", "a.txt"] {
        let moved = rename(&m, "old.o", to);
        assert_eq!(moved.unwrap_err().errno(), libc::ENOSPC, "{to}");
    }
    let unchanged = |m: &Mount| {
        let target = m.fs.readlink(owner(), m.ino("old.o")).unwrap();
        assert_eq!(target, "OLD_TARGET");
        assert!(m.try_ino("plain").is_err());
        assert!(m.try_ino("new.o").is_err());
        assert_eq!(m.read("a.txt"), b"edited");
        assert_eq!(reported(m), ["a.txt"]);
        assert!(!mentions(m, "USER_TARGET"));
    };
    unchanged(&m);
    m.env.overlay.fail_index_appends(0);
    let m = m.crash(root);
    unchanged(&m);
    m.symlink("plain", "USER_TARGET");
    m.rename("old.o", "new.o");
}

/// All kinds of changes at once, as a snapshot of them leaves the list. What a
/// person finds by it is in `records`.
#[test]
fn the_manifest_lists_every_kind_of_change_and_goes_with_the_last() {
    let (cas, root) = fixture();
    let m = Mount::new(cas, root);
    m.write(".gitignore", b"*.o\n");
    m.write("once.o", b"was ignored");
    m.handler().snapshot().unwrap();
    m.write(".gitignore", b"");
    m.symlink("new-link", "somewhere");
    m.unlink("a.txt");
    m.rename("src/lib.rs", "src/moved.rs");
    let outcome = m.handler().snapshot().unwrap();
    let manifest = m.env.state_dir.path().join("manifest");
    let text = std::fs::read_to_string(&manifest).unwrap();
    for change in &outcome.entries {
        let path = &change.repo_path;
        let mut lines = text.lines().filter(|line| !line.starts_with('#'));
        let is_listed = lines.any(|line| line.split('\t').any(|field| field == path));
        assert!(is_listed, "no {path} in {text}");
    }
    let names: Vec<_> = outcome.entries.iter().map(|it| &*it.repo_path).collect();
    for name in ["a.txt", "new-link", "once.o", "src/lib.rs", "src/moved.rs"] {
        assert!(names.contains(&name), "{names:?}");
    }
    for line in [
        "deleted\ta.txt",
        "symlink\tnew-link\tsomewhere",
        "deleted\tsrc/lib.rs",
    ] {
        assert!(text.lines().any(|it| it == line), "no {line:?} in {text}");
    }
    let bytes_of = |path: &str| {
        let end = format!("\t{path}");
        let line = text.lines().find(|line| line.ends_with(&end)).unwrap();
        std::fs::read(
            m.env
                .state_dir
                .path()
                .join(line.split('\t').nth(1).unwrap()),
        )
        .unwrap()
    };
    assert_eq!(bytes_of("once.o"), b"was ignored");

    // Nothing is a change any more, so nothing may say that there is one.
    for path in [".gitignore", "new-link", "once.o"] {
        m.unlink(path);
    }
    m.rename("src/moved.rs", "src/lib.rs");
    let cas = &m.env.cas;
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let src = cas.insert_tree(vec![file("lib.rs", cas.insert_file(b"lib"))]);
    let next = cas.insert_tree(vec![tree("src", src)]);
    m.handler().checkout(&next, Some(generation)).unwrap();
    assert_eq!(reported(&m), [""; 0]);
    assert!(!manifest.exists());
}

/// A checkout lets go of the bytes of an edit that is in its tree. On a full
/// disk they wait for the next snapshot, which rewrites the index. Until the
/// directory of the index is synced, a loss of power can bring the old one
/// back, and its record must find them.
#[test]
fn the_bytes_of_a_committed_edit_stay_while_the_old_index_can_come_back() {
    let (m, _) = with_rules("*.o\n");
    m.write("a.txt", b"edited");
    let edited = m.handler().snapshot().unwrap();
    // No record has a deletion, so that the disk can be full.
    m.unlink("link");
    let cas = &m.env.cas;
    let tree = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        file("a.txt", cas.insert_file(b"edited")),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    m.env.overlay.fail_index_appends(1000);
    let generation = Some(edited.snapshot_gen);
    m.handler().checkout(&tree, generation).unwrap();
    assert_eq!(data_files(&m), 1, "deleted by the checkout");
    let index = m.env.state_dir.path().join("overlay/index");
    let recorded = || std::fs::read_to_string(&index).unwrap().contains("a.txt");
    assert!(recorded());

    crate::overlay_index::at_directory_sync(Some(Box::new(|| {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    })));
    assert_eq!(reported(&m), ["link"]);
    crate::overlay_index::at_directory_sync(None);
    assert!(!recorded(), "not rewritten");
    assert_eq!(data_files(&m), 1, "deleted by the snapshot");
    // The next one can sync the directory.
    assert_eq!(reported(&m), ["link"]);
    assert_eq!(data_files(&m), 0);
}

/// The committed rules are back after a restart, as no record says that they
/// are gone. What they ignore is still there, but not in the next commit, also
/// if jj had it from a snapshot.
#[test]
fn a_new_file_is_ignored_again_when_the_rules_are_back_after_a_restart() {
    for (is_renamed, is_reported) in [(false, false), (false, true), (true, false), (true, true)] {
        let what = format!("renamed: {is_renamed}, reported: {is_reported}");
        let (m, root) = with_rules("*.o\n");
        if is_renamed {
            rename(&m, ".gitignore", "rules").unwrap();
        } else {
            m.unlink(".gitignore");
        }
        m.write("y.o", b"new");
        if is_reported {
            assert!(reported(&m).contains(&"y.o".to_owned()), "{what}");
        }
        let m = m.crash(root);
        assert_eq!(m.read(".gitignore"), b"*.o\n", "{what}");
        assert_eq!(m.read("y.o"), b"new", "{what}");
        assert_eq!(reported(&m), [""; 0], "{what}");
        assert_eq!(m.read("y.o"), b"new", "{what}");
    }
}
