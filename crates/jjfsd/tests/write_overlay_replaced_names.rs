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

const MINE: &str = "MINE";

/// `source` over the user's symlink at `target`, which only its record keeps.
fn rename_over(m: &Mount, source: &str, target: &str) -> core_vfs_reimpl::error::VfsResult<()> {
    let top = core_vfs_reimpl::types::INodeNo::ROOT;
    m.fs.rename(
        write_support::owner(),
        top,
        source.as_ref(),
        top,
        target.as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    )
}

/// The user's target is shown at one of `names`, or a person can find it.
fn has_mine(m: &Mount, names: &[&str]) -> bool {
    let link = write_support_crash::Node::Link(MINE.into());
    names.iter().any(|name| node(m, name) == link) || findable(m).contains(MINE)
}

/// A rename over the symlink that fails, by an ignored entry (`new.o`) and by
/// a visible one, at each step, also when the link has moved to `y.o`, where
/// the ignored one needs a line in the index. The link has its name back, and
/// its target is there after a crash.
#[test]
fn a_refused_rename_over_an_unmarked_symlink_keeps_its_target() {
    type Fail = fn(&Mount, bool);
    let at_source: Fail = |_, on| {
        jjfsd::backends::jj_directory::fail_nth_move_removal(if on { 0 } else { -1 });
    };
    let at_target: Fail = |_, on| {
        jjfsd::backends::jj_directory::fail_nth_add_child(if on { 0 } else { -1 });
    };
    // The room check passes, the line of the move does not.
    let at_index: Fail = |m, on| {
        if on {
            m.env.overlay.fail_index_appends_after(1, 1)
        } else {
            m.env.overlay.fail_index_appends(0)
        }
    };
    for (step, fail, source, target) in [
        ("source", at_source, "new.o", "x.o"),
        ("source", at_source, "new", "x.o"),
        ("source", at_source, "new.o", "y.o"),
        ("target", at_target, "new.o", "x.o"),
        ("target", at_target, "new", "x.o"),
        ("target", at_target, "new.o", "y.o"),
        ("index", at_index, "new.o", "y.o"),
    ] {
        let what = format!("{step}: {source} over {target}");
        let (m, root) = unmarked_link();
        if target != "x.o" {
            m.rename("x.o", target);
        }
        m.write(source, b"NEW");
        fail(&m, true);
        let refused = rename_over(&m, source, target);
        fail(&m, false);
        assert!(refused.is_err(), "{what}");
        let link = write_support_crash::Node::Link(MINE.into());
        assert_eq!(node(&m, target), link, "{what}");
        assert_eq!(m.read(source), b"NEW", "{what}");
        let m = m.crash(root);
        assert!(has_mine(&m, &["x.o", target]), "{what}: {}", findable(&m));
    }
}

/// Once a rename over the symlink is done, neither a rewrite of the index nor
/// a crash brings the link back.
#[test]
fn a_finished_rename_over_an_unmarked_symlink_does_not_bring_it_back() {
    for (source, target) in [("new.o", "x.o"), ("new", "x.o"), ("new.o", "y.o")] {
        let what = format!("{source} over {target}");
        let (m, root) = unmarked_link();
        if target != "x.o" {
            m.rename("x.o", target);
        }
        m.write(source, b"NEW");
        rename_over(&m, source, target).unwrap();
        assert!(!has_mine(&m, &["x.o", target]), "{what}: {}", findable(&m));
        let after = start_with(&m, &index(&m), &root);
        assert!(!has_mine(&after, &["x.o", target]), "{what}, after a crash");
        m.env.overlay.set_compaction_slack(0);
        for _ in 0..20 {
            m.write("t.o", b"T");
            m.unlink("t.o");
        }
        reported(&m);
        let after = start_with(&m, &index(&m), &root);
        assert!(!has_mine(&after, &["x.o", target]), "{what}, rewritten");
    }
}

/// The tree tracked the path of the user's symlink for a while, so the link is
/// a visible change, and its record is kept. No snapshot saw it, and now the
/// tree has nothing there. An ignored symlink with the same target takes the
/// name: the record there is equal to the one that was kept, but it is the new
/// link's.
#[test]
fn an_equal_symlink_over_an_unmarked_one_keeps_its_own_record() {
    let (m, _, cas) = mount("*.o\n");
    m.symlink("x.o", MINE);
    let snap = m.handler().snapshot().unwrap().snapshot_gen;
    let theirs = symlink("x.o", cas.insert_symlink("THEIRS"));
    let tracks = tree_of(&cas, "*.o\n", vec![theirs]);
    m.handler().checkout(&tracks, Some(snap)).unwrap();
    let without = tree_of(&cas, "*.o\n", vec![file("a", cas.insert_file(b"a"))]);
    m.handler().checkout(&without, Some(snap)).unwrap();
    let link = write_support_crash::Node::Link(MINE.into());
    assert_eq!(node(&m, "x.o"), link);
    m.symlink("new.o", MINE);
    rename_over(&m, "new.o", "x.o").unwrap();
    assert_eq!(node(&m, "x.o"), link);
    let m = m.crash(without);
    assert_eq!(node(&m, "x.o"), link, "{}", findable(&m));
}

/// What a rename took from one name is not settled by another name: the old
/// file's record stays. No rename does this; the directory is called directly.
#[test]
fn another_name_does_not_settle_what_a_rename_replaced() {
    use core_vfs_reimpl::types::FileType::RegularFile;
    let (m, landed) = promoted();
    m.write("new", b"NEW");
    let (old, new) = (m.ino("x.o"), m.ino("new"));
    {
        let context = m.env.context();
        let mut locked = core_vfs_reimpl::locking::lock_all(m.fs.store()).unwrap();
        let top = core_vfs_reimpl::types::INodeNo::ROOT;
        let inode = locked.get_mut(top).unwrap();
        let core_vfs_reimpl::inode::InodeKind::Directory { backend } = &mut inode.kind else {
            panic!("the root is not a directory");
        };
        let took = backend
            .remove_child_to_replace(&context, "x.o".as_ref(), new, RegularFile)
            .unwrap();
        assert_eq!(took, old);
        backend
            .add_child(&context, "other".as_ref(), new, RegularFile)
            .unwrap();
    }
    let m = m.crash(landed);
    assert_eq!(m.try_ino("x.o").map(|_| m.read("x.o")).unwrap(), b"OLD");
}

/// The symlink was renamed to `y`; its record stays at `x.o`. What happens to
/// another entry at `x.o` is not about it.
#[test]
fn a_later_entry_at_the_old_name_leaves_the_record_of_a_moved_symlink() {
    for replace in [false, true] {
        let (m, root) = unmarked_link();
        m.rename("x.o", "y");
        m.write("other", b"OTHER");
        m.rename("other", "x.o");
        if replace {
            m.write("new", b"NEW");
            rename_over(&m, "new", "x.o").unwrap();
        } else {
            m.unlink("x.o");
        }
        assert_mine_somewhere(&format!("replace {replace}"), m, root, &["x.o", "y"]);
    }
}

/// The tree takes the name of an ignored file whose bytes cannot be looked at:
/// they cannot be moved to `lost-*` then, so the record has to stay.
#[test]
fn a_file_that_gives_way_keeps_its_record_if_its_bytes_cannot_be_looked_at() {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::geteuid().is_root() {
        return;
    }
    let (m, _root, cas) = mount("*.o\n");
    m.write("x.o", b"bytes");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let inside = cas.insert_tree(vec![file("f", cas.insert_file(b"committed"))]);
    let taken = vec![write_support_dirs::tree("x.o", inside)];
    let taken = tree_of(&cas, "*.o\n", taken);
    let data = m.env.state_dir.path().join("overlay/data");
    let set_mode = |mode| {
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o000);
    let checkout = m.handler().checkout(&taken, Some(generation));
    let names = m.list("x.o");
    set_mode(0o700);
    checkout.unwrap();
    assert_eq!(names, ["f"]);
    assert!(index(&m).contains("\tx.o\t"), "{}", index(&m));
    let found = findable(&m);
    assert!(found.contains("record \"x.o\""), "{found}");
}

/// Such a record is no part of the directory that is there now. A rename takes
/// what is in the directory along, but not that: under a name that is not
/// ignored, the next snapshot would upload the bytes.
#[test]
fn a_rename_takes_no_file_along_that_gave_way_to_a_directory() {
    for (old, new, kept) in [("d/x.o", "d/new", "d/new/k.o"), ("d", "e", "e/x.o/k.o")] {
        let (m, _root, cas) = mount("*.o\n");
        m.mkdir("d");
        m.write("d/x.o", b"SECRET");
        let generation = m.handler().snapshot().unwrap().snapshot_gen;
        let inside = cas.insert_tree(vec![file("f", cas.insert_file(b"committed"))]);
        let inside = cas.insert_tree(vec![write_support_dirs::tree("x.o", inside)]);
        let taken = tree_of(&cas, "*.o\n", vec![write_support_dirs::tree("d", inside)]);
        jjfsd::overlay::fail_lost_dirs(true);
        let checkout = m.handler().checkout(&taken, Some(generation));
        jjfsd::overlay::fail_lost_dirs(false);
        checkout.unwrap();
        m.write("d/x.o/k.o", b"kept");
        m.rename(old, new);
        let m = m.restart(taken);
        assert_eq!(reported(&m), Vec::<String>::new(), "{new}: {}", index(&m));
        assert_eq!(m.read(kept), b"kept", "{new}");
        let dir = m.env.state_dir.path();
        let lost = write_support_crash::lost(dir);
        let lost: String = lost
            .iter()
            .map(|name| everything(&dir.join(name)))
            .collect();
        assert!(lost.contains("SECRET"), "{new}: {}", findable(&m));
    }
}

/// The record of such a file goes when the user makes another one at its name.
/// Then nothing but the checkout knows that the bytes are not to be deleted
/// with the last handle.
#[test]
fn bytes_that_could_not_be_looked_at_outlive_their_record_and_the_last_handle() {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::geteuid().is_root() {
        return;
    }
    let (m, _root, cas) = mount("*.o\n");
    m.write("x.o", b"bytes");
    let (ino, fh) = m.open_write("x.o");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let inside = cas.insert_tree(vec![file("f", cas.insert_file(b"committed"))]);
    let taken = vec![write_support_dirs::tree("x.o", inside)];
    let taken = tree_of(&cas, "*.o\n", taken);
    let data = m.env.state_dir.path().join("overlay/data");
    let set_mode = |mode| {
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o000);
    let checkout = m.handler().checkout(&taken, Some(generation));
    set_mode(0o700);
    checkout.unwrap();
    m.unlink("x.o/f");
    m.rmdir("x.o").unwrap();
    m.write("x.o", b"another");
    m.fs.release(write_support::owner(), ino, fh).unwrap();
    m.handler().snapshot().unwrap();
    let files = std::fs::read_dir(&data).unwrap();
    let files = files.map(|file| std::fs::read(file.unwrap().path()).unwrap());
    let mut files: Vec<_> = files.collect();
    files.sort();
    assert_eq!(files, [b"another".to_vec(), b"bytes".to_vec()]);
}
