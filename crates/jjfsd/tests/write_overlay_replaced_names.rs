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

//! What a rename over a name may take out of the overlay index: only the
//! records of the entry it replaced.
#![cfg(feature = "test-hooks")]

mod write_support;
mod write_support_control;
mod write_support_crash;
mod write_support_dirs;

use std::sync::Arc;

use core_vfs_reimpl::filesystem::Filesystem as _;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use write_support_crash::copy;
use write_support_crash::node;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::symlink;

fn tree_of(cas: &FakeCas, rules: &str, extra: Vec<jjfsd::cas::TreeEntry>) -> TreeId {
    let mut entries = vec![file(".gitignore", cas.insert_file(rules.as_bytes()))];
    entries.extend(extra);
    cas.insert_tree(entries)
}
fn mount(rules: &str) -> (Mount, TreeId, Arc<FakeCas>) {
    let cas = Arc::new(FakeCas::new());
    let root = tree_of(&cas, rules, vec![]);
    (Mount::new(cas.clone(), root.clone()), root, cas)
}
fn index(m: &Mount) -> String {
    std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap()
}
fn reported(m: &Mount) -> Vec<String> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|e| e.repo_path)
        .collect()
}
/// Every byte and symlink target below the state directory.
fn everything(dir: &std::path::Path) -> String {
    let mut out = String::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_symlink() {
            out.push_str(&format!(
                "{} -> {}\n",
                path.display(),
                std::fs::read_link(&path).unwrap().display()
            ));
        } else if path.is_dir() {
            out.push_str(&everything(&path));
        } else {
            out.push_str(&format!(
                "{}: {}\n",
                path.display(),
                String::from_utf8_lossy(&std::fs::read(&path).unwrap())
            ));
        }
    }
    out
}
/// What a person or the next start can still find: the live records and the
/// `lost-` directories. A dead line of the index is not that.
fn findable(m: &Mount) -> String {
    let dir = m.env.state_dir.path();
    let mut out: String = jjfsd::overlay_index::load(&dir.join("overlay/index"))
        .unwrap()
        .into_iter()
        .map(|(path, entry)| format!("record {path:?} {}\n", entry.data))
        .collect();
    for name in write_support_crash::lost(dir) {
        out.push_str(&everything(&dir.join(name)));
    }
    out
}
/// A start on a copy of the state directory with the index `text`.
fn start_with(m: &Mount, text: &str, root: &TreeId) -> Mount {
    let dir = tempfile::tempdir().unwrap();
    copy(m.env.state_dir.path(), dir.path());
    std::fs::write(dir.path().join("overlay/index"), text).unwrap();
    Mount::over(m.env.cas.clone(), root.clone(), dir)
}
fn show(what: &str, m: &Mount, names: &[&str]) {
    for name in names {
        println!("{what}: {name} = {:?}", node(m, name));
    }
    println!("{what}: findable\n{}", findable(m));
}

/// The file was promoted by a rule edit and a snapshot; it is renamed away and
/// back.
#[test]
fn a_promoted_file_renamed_away_and_back_keeps_its_record() {
    let (m, _, cas) = mount("*.o\n");
    m.write("x.o", b"MINE");
    m.write(".gitignore", b"out*/\n");
    println!("{:?}", reported(&m));
    m.rename("x.o", "y");
    m.rename("y", "x.o");
    println!("index {:?}", index(&m));
    let landed = tree_of(&cas, "out*/\n", vec![]);
    let m = m.crash(landed);
    show("away and back", &m, &["x.o", "y"]);
    assert_eq!(
        m.try_ino("x.o").map(|_| m.read("x.o")).unwrap_or_default(),
        b"MINE"
    );
}

#[test]
fn a_promoted_symlink_renamed_away_and_back_is_not_lost() {
    let (m, _, cas) = mount("*.o\n");
    m.symlink("x.o", "MINE");
    m.write(".gitignore", b"out*/\n");
    println!("{:?}", reported(&m));
    m.rename("x.o", "y");
    m.rename("y", "x.o");
    println!("index {:?}", index(&m));
    let landed = tree_of(&cas, "out*/\n", vec![]);
    let m = m.crash(landed);
    show("link", &m, &["x.o", "y"]);
    assert!(
        node(&m, "x.o") == write_support_crash::Node::Link("MINE".into())
            || findable(&m).contains("MINE")
    );
}

/// The tree starts to track the path of an ignored symlink: the user's one
/// shows as a change no snapshot has seen, and only its record holds it.
fn unmarked_link() -> (Mount, TreeId) {
    let (m, _, cas) = mount("*.o\n");
    m.symlink("x.o", "MINE");
    let snap = m.handler().snapshot().unwrap().snapshot_gen;
    let tracks = tree_of(
        &cas,
        "*.o\n",
        vec![symlink("x.o", cas.insert_symlink("THEIRS"))],
    );
    m.handler().checkout(&tracks, Some(snap)).unwrap();
    assert_eq!(
        node(&m, "x.o"),
        write_support_crash::Node::Link("MINE".into())
    );
    println!("after the checkout {:?}", index(&m));
    (m, tracks)
}
fn assert_mine_somewhere(what: &str, m: Mount, root: TreeId, names: &[&str]) {
    println!("{what}: index {:?}", index(&m));
    let m = m.crash(root);
    show(what, &m, names);
    let shown = names
        .iter()
        .any(|n| node(&m, n) == write_support_crash::Node::Link("MINE".into()));
    assert!(
        shown || findable(&m).contains("MINE"),
        "{what}: the user's target is gone"
    );
}
#[test]
fn an_unmarked_symlink_survives_a_crash() {
    let (m, root) = unmarked_link();
    assert_mine_somewhere("kept", m, root, &["x.o"]);
}
#[test]
fn an_unmarked_symlink_renamed_away_survives_a_crash() {
    let (m, root) = unmarked_link();
    m.rename("x.o", "y");
    assert_mine_somewhere("renamed away", m, root, &["x.o", "y"]);
}
#[test]
fn an_unmarked_symlink_renamed_away_and_back_is_not_lost() {
    let (m, root) = unmarked_link();
    m.rename("x.o", "y");
    m.rename("y", "x.o");
    assert_mine_somewhere("away and back", m, root, &["x.o", "y"]);
}
#[test]
fn a_visible_file_saved_where_an_unmarked_symlink_was_loses_nothing() {
    let (m, root) = unmarked_link();
    m.rename("x.o", "y");
    m.write("new", b"NEW");
    m.rename("new", "x.o");
    assert_mine_somewhere("saved over", m, root, &["x.o", "y"]);
}
/// A visible file over a promoted one, cut at every line; then the commit,
/// a checkout, and an untrack.
#[test]
fn a_visible_file_over_a_promoted_one() {
    for open in [false, true] {
        for reopen_rules in [false, true] {
            let at = format!("open {open} rules back {reopen_rules}");
            let (m, _, cas) = mount("*.o\n");
            m.write("x.o", b"OLD");
            m.write(".gitignore", b"out*/\n");
            reported(&m);
            let handle = open.then(|| m.open_write("x.o"));
            m.write("new", b"NEW");
            let before = tempfile::tempdir().unwrap();
            copy(m.env.state_dir.path(), before.path());
            let start = index(&m).len();
            m.rename("new", "x.o");
            if let Some((ino, fh)) = handle {
                assert_eq!(
                    m.fs.read(write_support::owner(), ino, fh, 0, 9).unwrap(),
                    b"OLD"
                );
            }
            let text = index(&m);
            println!("{at}: {:?}", &text[start..]);
            let landed = tree_of(&cas, "out*/\n", vec![]);
            for cut in start..=text.len() {
                let after = start_with(&m, &text[..cut], &landed);
                let here = after
                    .try_ino("x.o")
                    .map(|_| after.read("x.o"))
                    .unwrap_or_default();
                let all = findable(&after);
                assert!(
                    here == b"NEW" || all.contains("NEW"),
                    "{at} cut {}: NEW gone",
                    cut - start
                );
            }
            // The user commits it.
            let generation = m.handler().snapshot().unwrap().snapshot_gen;
            let rules = if reopen_rules { "*.o\n" } else { "out*/\n" };
            let committed = tree_of(&cas, rules, vec![file("x.o", cas.insert_file(b"NEW"))]);
            m.handler().checkout(&committed, Some(generation)).unwrap();
            m.env.overlay.set_compaction_slack(0);
            for _ in 0..20 {
                m.mkdir("outz");
                m.rmdir("outz").unwrap();
            }
            assert_eq!(m.read("x.o"), b"NEW", "{at}");
            let after = start_with(&m, &index(&m), &committed);
            assert_eq!(after.read("x.o"), b"NEW", "{at} committed, restarted");
            assert_eq!(reported(&after), Vec::<String>::new(), "{at}");
            // Untracked.
            let generation = m.handler().snapshot().unwrap().snapshot_gen;
            let untracked = tree_of(&cas, rules, vec![]);
            m.handler().checkout(&untracked, Some(generation)).unwrap();
            println!(
                "{at} untracked: {:?} index {:?}",
                node(&m, "x.o"),
                index(&m)
            );
            let after = start_with(&m, &index(&m), &untracked);
            println!("{at} untracked, restarted: {:?}", node(&after, "x.o"));
            assert!(
                !matches!(node(&after, "x.o"), write_support_crash::Node::File{content, ..} if content == b"OLD"),
                "{at}: OLD is back"
            );
        }
    }
}

/// Committed over a promoted file that is still open, then a compaction
/// and a crash: the committed content must stand.
#[test]
fn a_compaction_does_not_bring_a_replaced_promoted_file_back() {
    for compact in [false, true] {
        let (m, _, cas) = mount("*.o\n");
        m.write("x.o", b"OLD");
        m.write(".gitignore", b"out*/\n");
        reported(&m);
        let _open = m.open_write("x.o");
        m.write("new", b"NEW");
        m.rename("new", "x.o");
        if compact {
            m.env.overlay.set_compaction_slack(0);
            for _ in 0..20 {
                m.mkdir("outz");
                m.rmdir("outz").unwrap();
            }
        }
        let generation = m.handler().snapshot().unwrap().snapshot_gen;
        let committed = tree_of(&cas, "out*/\n", vec![file("x.o", cas.insert_file(b"NEW"))]);
        m.handler().checkout(&committed, Some(generation)).unwrap();
        assert_eq!(m.read("x.o"), b"NEW");
        println!("compact {compact}: {:?}", index(&m));
        let m = m.crash(committed);
        let shown = String::from_utf8_lossy(&m.read("x.o")).into_owned();
        let r = reported(&m);
        println!("compact {compact}: shows {shown:?}, reported {r:?}");
        assert!(
            shown == "NEW" && r.is_empty(),
            "compact {compact}: shows {shown:?}, reported {r:?}"
        );
    }
}

/// The promoted file lives on at another name while a new file takes its
/// old one; compaction must not bring its record back over the new file.
#[test]
fn a_compaction_after_the_old_name_was_taken() {
    let (m, _, cas) = mount("*.o\n");
    m.write("x.o", b"MINE");
    m.write(".gitignore", b"out*/\n");
    reported(&m);
    m.rename("x.o", "y");
    m.write("new", b"NEW");
    m.rename("new", "x.o");
    println!("before {:?}", index(&m));
    m.env.overlay.set_compaction_slack(0);
    for _ in 0..20 {
        m.mkdir("outz");
        m.rmdir("outz").unwrap();
    }
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    println!("compacted {:?}", index(&m));
    let committed = tree_of(
        &cas,
        "out*/\n",
        vec![
            file("x.o", cas.insert_file(b"NEW")),
            file("y", cas.insert_file(b"MINE")),
        ],
    );
    let _open = m.open_write("y");
    m.handler().checkout(&committed, Some(generation)).unwrap();
    println!("checked out {:?}", index(&m));
    let m = m.crash(committed);
    show("old name", &m, &["x.o", "y"]);
    assert_eq!(m.read("x.o"), b"NEW");
    assert_eq!(reported(&m), Vec::<String>::new());
}

fn self_ignoring() -> (Mount, TreeId) {
    let (m, root, _) = mount("*.o\n");
    m.mkdir("d");
    m.write("d/.gitignore", b"*\n#RULES\n");
    reported(&m);
    (m, root)
}
/// The replaced entry has another ignored name.
#[test]
fn a_replaced_hard_linked_entry_keeps_its_other_name() {
    for open in [false, true] {
        let (m, root) = self_ignoring();
        m.write("d/x", b"LINKED");
        m.link("d/x", "d/h").unwrap();
        m.link("d/x", "k.o").unwrap();
        let _open = open.then(|| m.open_write("d/h"));
        m.rename("d/.gitignore", "d/x");
        assert_eq!(m.read("d/h"), b"LINKED");
        println!("{:?}", index(&m));
        let m = m.crash(root);
        assert_eq!(m.read("k.o"), b"LINKED");
        assert_eq!(m.read("d/h"), b"LINKED");
        assert_ne!(
            m.try_ino("d/x").map(|_| m.read("d/x")).unwrap_or_default(),
            b"LINKED"
        );
    }
}
/// The removal does not fit, then a second entry takes the name.
#[test]
fn a_full_disk_then_a_second_rename_over_the_name() {
    for short in [false, true] {
        let (m, root) = self_ignoring();
        m.symlink("d/x", "OLD");
        if short {
            m.env.overlay.short_index_appends(1000)
        } else {
            m.env.overlay.fail_index_appends(1000)
        }
        let top = m.ino("d");
        let made = m.fs.rename(
            write_support::owner(),
            top,
            ".gitignore".as_ref(),
            top,
            "x".as_ref(),
            core_vfs_reimpl::types::RenameFlags::new(0),
        );
        println!(
            "short {short}: rename on a full disk {made:?}, d/x {:?}",
            node(&m, "d/x")
        );
        let mid = start_with(&m, &index(&m), &root);
        println!("  crash now: {:?}", node(&mid, "d/x"));
        m.env.overlay.fail_index_appends(0);
        m.write("t.o", b"SECOND");
        m.write("d/.gitignore", b"*\n");
        reported(&m);
        m.rename("t.o", "d/x");
        println!("  index {:?}", index(&m));
        let m = m.crash(root);
        assert_eq!(m.read("d/x"), b"SECOND");
    }
}

/// `x.o` holding `OLD`, promoted by a rule edit and a snapshot: only its
/// record keeps it.
fn promoted() -> (Mount, TreeId) {
    let (m, _, cas) = mount("*.o\n");
    m.write("x.o", b"OLD");
    m.write(".gitignore", b"out*/\n");
    assert!(reported(&m).contains(&"x.o".to_owned()));
    let landed = tree_of(&cas, "out*/\n", vec![]);
    (m, landed)
}

/// The old file gets its name back, so nothing of it may go. `fail` makes
/// one step of the rename over `x.o` fail: `-1` ends the failure.
fn a_refused_rename_keeps_the_record(fail: fn(i64)) {
    let (m, landed) = promoted();
    m.write("new", b"NEW");
    fail(0);
    let top = core_vfs_reimpl::types::INodeNo::ROOT;
    let refused = m.fs.rename(
        write_support::owner(),
        top,
        "new".as_ref(),
        top,
        "x.o".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    fail(-1);
    assert!(refused.is_err());
    let m = m.crash(landed);
    assert_eq!(m.try_ino("x.o").map(|_| m.read("x.o")).unwrap(), b"OLD");
}

/// The old file is put back before the new one has left its name.
#[test]
fn a_rename_refused_at_the_source_keeps_the_replaced_record() {
    a_refused_rename_keeps_the_record(jjfsd::backends::jj_directory::fail_nth_move_removal);
}

#[test]
fn a_rename_refused_at_the_target_keeps_the_replaced_record() {
    a_refused_rename_keeps_the_record(jjfsd::backends::jj_directory::fail_nth_add_child);
}

/// The record at `x.o` belongs to the file now at `y`: replacing another file
/// at `x.o` leaves it.
#[test]
fn a_rename_over_a_later_file_keeps_the_moved_files_record() {
    let (m, landed) = promoted();
    m.rename("x.o", "y");
    m.write("x.o", b"OTHER");
    m.write("new", b"NEW");
    m.rename("new", "x.o");
    let m = m.crash(landed);
    assert_eq!(m.read("x.o"), b"OLD");
}
