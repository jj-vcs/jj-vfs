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

//! Hard links between ignored (overlay) files: one inode with several names,
//! its bytes in one file under the overlay, through writes, unlinks, renames,
//! class changes (rules, checkouts), restarts, crashes and compactions. A
//! tracked or dirty file is never linked, and no name an ignored file has is
//! ever uploaded.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use core_vfs_reimpl::filesystem::Filesystem as _;
use jjfsd::cas::TreeId;
use jjfsd::control::ChangedEntry;
use jjfsd::control::ChangedEntryKind;
use jjfsd::control::ControlHandler as _;
use jjfsd::overlay::OVERLAY_DIR_NAME;
use write_support::owner;
use write_support_control::entry;
use write_support_dirs::Mount;

const RULES: &str = "*.o\ntarget/\n";

fn errno<T: std::fmt::Debug>(result: core_vfs_reimpl::error::VfsResult<T>) -> i32 {
    result.expect_err("expected an error").errno()
}

/// A mount whose committed root `.gitignore` holds [`RULES`], and its tree.
fn mount() -> (Mount, TreeId) {
    let (cas, root) = write_support_dirs::fixture_with_rules(RULES);
    (Mount::new(cas, root.clone()), root)
}

fn snap(m: &Mount) -> (Vec<ChangedEntry>, u64) {
    let outcome = m.handler().snapshot().unwrap();
    (outcome.entries, outcome.snapshot_gen)
}

fn paths(entries: &[ChangedEntry]) -> Vec<String> {
    entries.iter().map(|e| e.repo_path.clone()).collect()
}

fn data_files(m: &Mount) -> Vec<Vec<u8>> {
    let dir = m.env.state_dir.path().join(OVERLAY_DIR_NAME).join("data");
    let mut out: Vec<Vec<u8>> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
        .collect();
    out.sort();
    out
}

fn lost_files(m: &Mount) -> Vec<Vec<u8>> {
    fn walk(dir: &std::path::Path, out: &mut Vec<Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(m.env.state_dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("lost-")
        {
            walk(&path, &mut out);
        }
    }
    out
}

fn index(m: &Mount) -> String {
    std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap_or_default()
}

/// What the index holds, replayed.
fn records(m: &Mount) -> std::collections::BTreeMap<String, jjfsd::overlay_index::Persist> {
    jjfsd::overlay_index::load(&m.env.state_dir.path().join("overlay/index")).unwrap()
}

/// Overwrites `path` in place through an open handle, without truncating.
fn overwrite(m: &Mount, path: &str, bytes: &[u8]) {
    let (ino, fh) = m.open_write(path);
    m.fs.write(owner(), ino, fh, 0, bytes).unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
}

/// Like `committed_root` in the classify tests: the fixture's tree with
/// `rules` and extra root files.
fn root_with(m: &Mount, rules: &str, extra: &[(&str, &[u8])]) -> TreeId {
    use write_support_dirs::file;
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        write_support_dirs::tree("deep", deep),
    ]);
    let mut entries = vec![
        file(".gitignore", cas.insert_file(rules.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
        write_support_dirs::tree("src", src),
        write_support_dirs::symlink("link", cas.insert_symlink("a.txt")),
    ];
    for (name, bytes) in extra {
        entries.push(file(name, cas.insert_file(bytes)));
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    cas.insert_tree(entries)
}

// ------------------------------------------------------------------ basics

#[test]
fn a_link_between_ignored_names_is_one_inode() {
    let (mut m, _) = mount();
    m.write("a.o", b"object");
    m.env.drain_signals();
    let attr = m.link("a.o", "b.o").unwrap();
    let a = m.attr("a.o");
    let b = m.attr("b.o");
    assert_eq!(attr.ino, a.ino);
    assert_eq!(a.ino, b.ino);
    assert_eq!((a.nlink, b.nlink), (2, 2));
    assert_eq!(m.read("b.o"), b"object");
    // A write through one name shows through the other.
    overwrite(&m, "b.o", b"OBJECT");
    assert_eq!(m.read("a.o"), b"OBJECT");
    // One bytes file, nothing dirty, nothing reported.
    assert_eq!(data_files(&m), [b"OBJECT".to_vec()]);
    assert_eq!(m.env.drain_signals(), 0);
    assert!(snap(&m).0.is_empty());
}

#[test]
fn a_link_into_another_ignored_directory_is_one_inode() {
    let (m, _) = mount();
    m.mkdir("target");
    m.mkdir("target/deps");
    m.write("target/deps/app-1234", b"binary");
    m.link("target/deps/app-1234", "target/app").unwrap();
    assert_eq!(m.attr("target/app").ino, m.attr("target/deps/app-1234").ino);
    assert_eq!(m.attr("target/app").nlink, 2);
    assert_eq!(m.list("target"), ["app", "deps"]);
    assert!(snap(&m).0.is_empty());
}

#[test]
fn a_symlink_between_ignored_names_can_be_linked() {
    let (m, _) = mount();
    m.symlink("l.o", "a.txt");
    m.link("l.o", "m.o").unwrap();
    assert_eq!(m.attr("m.o").ino, m.attr("l.o").ino);
    assert_eq!(m.attr("l.o").nlink, 2);
    assert_eq!(
        m.fs.readlink(owner(), m.ino("m.o")).unwrap(),
        std::ffi::OsString::from("a.txt")
    );
    assert!(snap(&m).0.is_empty());
}

#[test]
fn tracked_dirty_and_visible_names_are_never_linked() {
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.write("new.rs", b"dirty");
    m.mkdir("target");
    // A tracked (clean) source, a dirty source.
    assert_eq!(errno(m.link("a.txt", "x.o")), libc::EPERM);
    assert_eq!(errno(m.link("new.rs", "y.o")), libc::EPERM);
    // An ignored source to a name no rule ignores, or a tracked one.
    assert_eq!(errno(m.link("a.o", "visible.rs")), libc::EPERM);
    assert_eq!(errno(m.link("a.o", "src/lib.rs")), libc::EEXIST);
    // A directory.
    assert_eq!(errno(m.link("target", "target2")), libc::EPERM);
    // A name that exists.
    m.write("b.o", b"other");
    assert_eq!(errno(m.link("a.o", "b.o")), libc::EEXIST);
    assert_eq!(m.attr("a.o").nlink, 1);
    let (entries, _) = snap(&m);
    assert_eq!(paths(&entries), ["new.rs"]);
}

#[test]
fn a_link_to_the_name_of_a_removed_tracked_file_is_refused() {
    // `a.txt` is tracked: once removed, a new file there is a change to the
    // tracked path, never an ignored one, whatever the rules say.
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n*.txt\n");
    let m = Mount::new(cas, root);
    m.write("a.o", b"object");
    m.unlink("a.txt");
    assert_eq!(errno(m.link("a.o", "a.txt")), libc::EPERM);
}

// ---------------------------------------------------------------- lifetime

#[test]
fn unlinking_one_name_keeps_the_bytes_for_the_other() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.unlink("a.o");
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.attr("b.o").nlink, 1);
    assert_eq!(data_files(&m), [b"object".to_vec()]);
    assert!(snap(&m).0.is_empty());
    assert!(lost_files(&m).is_empty());
    let m = m.restart(root);
    assert_eq!(m.read("b.o"), b"object");
    assert!(m.try_ino("a.o").is_err(), "index {}", index(&m));
    assert!(lost_files(&m).is_empty());
}

#[test]
fn unlinking_every_name_deletes_the_bytes_after_the_last_close() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let (ino, fh) = m.open_write("b.o");
    m.unlink("a.o");
    m.unlink("b.o");
    // Still open: the bytes stay.
    assert_eq!(data_files(&m), [b"object".to_vec()]);
    assert_eq!(m.fs.read(owner(), ino, fh, 0, 100).unwrap(), b"object");
    m.fs.release(owner(), ino, fh).unwrap();
    assert!(data_files(&m).is_empty());
    let m = m.restart(root);
    assert!(m.try_ino("a.o").is_err());
    assert!(m.try_ino("b.o").is_err());
    assert!(lost_files(&m).is_empty());
}

#[test]
fn renaming_over_one_name_keeps_the_other() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.write("c.o", b"other");
    m.rename("c.o", "b.o");
    assert_eq!(m.read("b.o"), b"other");
    assert_eq!(m.read("a.o"), b"object");
    assert_eq!(m.attr("a.o").nlink, 1);
    assert_eq!(data_files(&m), [b"object".to_vec(), b"other".to_vec()]);
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"object");
    assert_eq!(m.read("b.o"), b"other");
    assert_ne!(m.attr("a.o").ino, m.attr("b.o").ino);
}

#[test]
fn renaming_a_name_within_the_overlay_keeps_the_link() {
    let (m, root) = mount();
    m.mkdir("target");
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.rename("b.o", "target/b");
    assert_eq!(m.attr("target/b").ino, m.attr("a.o").ino);
    assert_eq!(m.attr("a.o").nlink, 2);
    let m = m.restart(root);
    assert_eq!(m.attr("target/b").ino, m.attr("a.o").ino);
    assert_eq!(m.attr("a.o").nlink, 2);
    overwrite(&m, "target/b", b"OBJECT");
    assert_eq!(m.read("a.o"), b"OBJECT");
}

#[test]
fn an_exchange_with_a_linked_name_moves_only_that_name() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.write("c.o", b"other");
    m.fs.rename(
        owner(),
        m.ino(""),
        "b.o".as_ref(),
        m.ino(""),
        "c.o".as_ref(),
        core_vfs_reimpl::types::RenameFlags::EXCHANGE,
    )
    .unwrap();
    assert_eq!(m.read("b.o"), b"other");
    assert_eq!(m.read("c.o"), b"object");
    assert_eq!(m.attr("c.o").ino, m.attr("a.o").ino);
    let m = m.restart(root);
    assert_eq!(m.read("b.o"), b"other");
    assert_eq!(m.attr("c.o").ino, m.attr("a.o").ino);
    assert_eq!(m.attr("a.o").nlink, 2);
}

#[test]
fn a_directory_that_held_one_name_can_be_removed() {
    let (m, root) = mount();
    m.mkdir("target");
    m.mkdir("target/one");
    m.mkdir("target/two");
    m.write("target/one/f", b"object");
    m.link("target/one/f", "target/two/f").unwrap();
    m.unlink("target/one/f");
    m.rmdir("target/one").unwrap();
    assert_eq!(m.read("target/two/f"), b"object");
    let m = m.restart(root);
    assert_eq!(m.list("target"), ["two"]);
    assert_eq!(m.read("target/two/f"), b"object");
}

// ----------------------------------------------------------------- restart

#[test]
fn a_restart_keeps_both_names_as_one_inode() {
    let (m, root) = mount();
    m.mkdir("target");
    m.write("target/build_script_build-1234", b"#!/bin/sh\n");
    m.link(
        "target/build_script_build-1234",
        "target/build-script-build",
    )
    .unwrap();
    m.write("a.o", b"object");
    m.link("a.o", "target/a.o").unwrap();
    let mut m = m.restart(root);
    // The second name first: both are there at once, one inode, two links.
    let b = m.attr("target/build-script-build");
    assert_eq!(b.nlink, 2);
    assert_eq!(b.ino, m.attr("target/build_script_build-1234").ino);
    assert_eq!(m.attr("target/a.o").ino, m.attr("a.o").ino);
    assert_eq!(m.attr("a.o").nlink, 2);
    overwrite(&m, "target/a.o", b"OBJECT");
    assert_eq!(m.read("a.o"), b"OBJECT");
    m.unlink("a.o");
    assert_eq!(m.read("target/a.o"), b"OBJECT");
    assert_eq!(m.env.drain_signals(), 0);
    assert!(snap(&m).0.is_empty());
    let tree = m.env.overlay.root_tree_id();
    let m = m.restart(tree);
    assert_eq!(m.read("target/a.o"), b"OBJECT");
    assert!(m.try_ino("a.o").is_err());
    assert!(lost_files(&m).is_empty());
}

#[test]
fn a_restart_keeps_a_link_whose_first_name_is_tracked_now() {
    // The tree tracks one name's path now: the tree wins for that name, the
    // other keeps the bytes.
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let tree = root_with(&m, RULES, &[("a.o", b"committed")]);
    let m = m.restart(tree);
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.attr("b.o").nlink, 1);
    assert_eq!(m.read("a.o"), b"committed");
    let (entries, _) = snap(&m);
    assert!(entries.is_empty(), "{entries:?}");
}

#[test]
fn a_restart_of_a_link_whose_every_name_is_tracked_keeps_the_bytes() {
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let tree = root_with(&m, RULES, &[("a.o", b"one"), ("b.o", b"two")]);
    let m = m.restart(tree);
    // The bytes show at one of the names, as a change, or are in lost-.
    let shown = [m.read("a.o"), m.read("b.o")];
    assert!(
        shown.contains(&b"object".to_vec()) || lost_files(&m).contains(&b"object".to_vec()),
        "{shown:?}"
    );
}

// ------------------------------------------------------------ class changes

#[test]
fn a_rule_change_that_shows_one_name_splits_it_off() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    // `b.o` stops being ignored, `a.o` stays ignored.
    m.write(".gitignore", b"a.o\ntarget/\n");
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("b.o", m.env.cas.insert_file(b"object"))),
        "{entries:?}"
    );
    assert!(!paths(&entries).contains(&"a.o".to_owned()), "{entries:?}");
    // Two inodes now: a write to one does not reach the other.
    assert_ne!(m.attr("a.o").ino, m.attr("b.o").ino);
    assert_eq!((m.attr("a.o").nlink, m.attr("b.o").nlink), (1, 1));
    overwrite(&m, "a.o", b"OBJECT");
    assert_eq!(m.read("b.o"), b"object");
    let (entries, _) = snap(&m);
    assert!(!paths(&entries).contains(&"a.o".to_owned()), "{entries:?}");
    assert!(!records(&m).contains_key("b.o"), "{}", index(&m));
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"OBJECT");
}

#[test]
fn a_rule_change_that_shows_every_name_makes_independent_files() {
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.write(".gitignore", b"target/\n");
    let (entries, _) = snap(&m);
    let object = m.env.cas.insert_file(b"object");
    assert!(
        entries.contains(&entry::file("a.o", object.clone())),
        "{entries:?}"
    );
    assert!(entries.contains(&entry::file("b.o", object)), "{entries:?}");
    assert_ne!(m.attr("a.o").ino, m.attr("b.o").ino);
    overwrite(&m, "a.o", b"OBJECT");
    assert_eq!(m.read("b.o"), b"object");
}

#[test]
fn a_checkout_that_tracks_one_name_gives_it_the_tree_and_keeps_the_other() {
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let (_, generation) = snap(&m);
    let tree = root_with(&m, RULES, &[("b.o", b"committed")]);
    m.handler().checkout(&tree, Some(generation)).unwrap();
    assert_eq!(m.read("b.o"), b"committed");
    assert_eq!(m.read("a.o"), b"object");
    assert_eq!(m.attr("a.o").nlink, 1);
    let (entries, _) = snap(&m);
    assert!(entries.is_empty(), "{entries:?}");
    let m = m.restart(tree);
    assert_eq!(m.read("a.o"), b"object");
    assert_eq!(m.read("b.o"), b"committed");
}

// ----------------------------------------------------- crashes and the index

#[test]
fn a_crash_after_a_link_keeps_both_names_as_one_inode() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let m = m.crash(root);
    assert_eq!(m.attr("a.o").ino, m.attr("b.o").ino);
    assert_eq!(m.attr("a.o").nlink, 2);
    assert_eq!(m.read("b.o"), b"object");
}

#[test]
fn a_crash_after_unlinking_one_name_keeps_the_other_and_never_brings_it_back() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.unlink("b.o");
    let m = m.crash(root);
    assert_eq!(m.read("a.o"), b"object");
    assert!(m.try_ino("b.o").is_err(), "index {}", index(&m));
}

#[test]
fn a_crash_after_unlinking_the_first_name_keeps_the_second() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.unlink("a.o");
    let m = m.crash(root);
    assert_eq!(m.read("b.o"), b"object");
    assert!(m.try_ino("a.o").is_err(), "index {}", index(&m));
}

/// The disk is full: a link is refused with `ENOSPC` and changes nothing (its
/// line is written first, never queued). With the link made while there is
/// room, the unlink of the first name waits in memory; a crash then cannot
/// bring back the first name, but the second keeps the bytes, and nothing
/// deletes them.
#[test]
fn a_link_refused_while_index_lines_fail_never_loses_the_bytes() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.env.overlay.fail_index_appends(100);
    assert_eq!(errno(m.link("a.o", "b.o")), libc::ENOSPC);
    assert!(m.try_ino("b.o").is_err(), "no second name was made");
    assert_eq!(m.attr("a.o").nlink, 1);
    m.env.overlay.fail_index_appends(0);
    m.link("a.o", "b.o").unwrap();
    m.env.overlay.fail_index_appends(100);
    m.unlink("a.o");
    assert_eq!(data_files(&m), [b"object".to_vec()]);
    let m = m.crash(root);
    let a = m.try_ino("a.o").is_ok() && m.read("a.o") == b"object";
    let b = m.try_ino("b.o").is_ok() && m.read("b.o") == b"object";
    assert!(
        a || b || lost_files(&m).contains(&b"object".to_vec()),
        "index {}",
        index(&m)
    );
}

/// A short write of the link's line fails the link with `ENOSPC`; the half
/// line is cut off, so the index holds whole lines only, and the same link
/// works once the disk has room.
#[test]
fn a_short_write_of_a_link_line_refuses_the_link_and_is_cut() {
    let (mut m, root) = mount();
    m.write("a.o", b"object");
    m.env.overlay.short_index_appends(1);
    assert_eq!(errno(m.link("a.o", "b.o")), libc::ENOSPC);
    assert!(m.try_ino("b.o").is_err());
    assert!(
        index(&m).ends_with('\n'),
        "a half line is left: {}",
        index(&m)
    );
    assert!(!index(&m).contains("link\t"), "{}", index(&m));
    m.link("a.o", "b.o").unwrap();
    m.env.drain_signals();
    snap(&m);
    let m = m.crash(root);
    assert_eq!(m.attr("a.o").ino, m.attr("b.o").ino, "index {}", index(&m));
}

#[test]
fn a_compaction_keeps_the_link() {
    let (m, root) = mount();
    m.env.overlay.set_compaction_slack(0);
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    for n in 0..20 {
        m.write(&format!("t{n}.o"), b"t");
        m.unlink(&format!("t{n}.o"));
    }
    snap(&m);
    let text = index(&m);
    assert!(text.lines().count() <= 3, "not compacted: {text}");
    let m = m.restart(root);
    assert_eq!(m.attr("a.o").ino, m.attr("b.o").ino, "index {text}");
    assert_eq!(m.attr("a.o").nlink, 2);
    let tree = m.env.overlay.root_tree_id();
    let m = m.crash(tree);
    assert_eq!(m.attr("a.o").ino, m.attr("b.o").ino);
}

#[test]
fn the_index_records_a_link_as_a_line_older_versions_skip() {
    // An older jjfsd drops a line it does not know: it then shows one name
    // of the file (or keeps the bytes in lost-), never two inodes that
    // share one bytes file.
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let text = index(&m);
    let link_lines: Vec<&str> = text.lines().filter(|l| l.starts_with("link\t")).collect();
    assert_eq!(link_lines.len(), 1, "{text}");
    assert!(link_lines[0].starts_with("link\tb.o\t"), "{text}");
}

#[test]
fn the_index_declares_version_two_before_its_first_link_line() {
    // An older jjfsd that reads `link` lines without that header drops them
    // (create `a.o`, link `b.o`, unlink `a.o`, downgrade: `b.o` is gone).
    let (m, _) = mount();
    m.write("a.o", b"object");
    assert!(!index(&m).contains("link\t"), "{}", index(&m));
    m.link("a.o", "b.o").unwrap();
    m.unlink("a.o");
    let text = index(&m);
    let first_link = text.lines().position(|l| l.starts_with("link\t")).unwrap();
    let version = text.lines().position(|l| l == "version\t2");
    assert_eq!(version, Some(0), "{text}");
    assert!(first_link > 0, "{text}");
    assert_eq!(m.read("b.o"), b"object");
}

#[test]
fn an_index_without_the_header_gets_it_before_its_first_link_line() {
    // What a jjfsd from before the header, or a start that rewrote nothing,
    // leaves: records and no version line.
    let (m, root) = mount();
    m.write("a.o", b"object");
    let m = m.crash(root);
    assert!(!index(&m).contains("version"), "{}", index(&m));
    m.link("a.o", "b.o").unwrap();
    let text = index(&m);
    assert_eq!(text.lines().next(), Some("version\t2"), "{text}");
    assert!(text.contains("link\tb.o\t"), "{text}");
    assert_eq!(m.attr("a.o").ino, m.attr("b.o").ino);
}

#[test]
fn a_split_whose_bytes_file_is_lost_never_becomes_an_empty_file() {
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    // The bytes file is lost outside jjfsd.
    let data = m.env.state_dir.path().join(OVERLAY_DIR_NAME).join("data");
    for entry in std::fs::read_dir(&data).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    // `b.o` stops being ignored, `a.o` stays ignored: `b.o` is split off.
    m.write(".gitignore", b"a.o\ntarget/\n");
    let (entries, _) = snap(&m);
    let empty = m.env.cas.insert_file(b"");
    assert!(
        !entries.contains(&entry::file("b.o", empty)),
        "the lost file was reported as an empty one: {entries:?}"
    );
    assert!(records(&m).contains_key("b.o"), "{}", index(&m));
}

// ------------------------------------------------------------------- cargo

#[test]
fn a_build_script_linked_like_cargo_runs_from_its_bytes() {
    // cargo hard-links `build_script_build-<hash>` to `build-script-build`
    // and runs the link. Here the link exists, needs no writable handle, and
    // reads the same bytes; the mount test runs it for real.
    let (m, _) = mount();
    m.mkdir("target");
    m.mkdir("target/build");
    m.write(
        "target/build/build_script_build-1234",
        b"#!/bin/sh\necho hi\n",
    );
    let attr = m
        .link(
            "target/build/build_script_build-1234",
            "target/build/build-script-build",
        )
        .unwrap();
    assert_eq!(attr.nlink, 2);
    let ino = m.ino("target/build/build-script-build");
    let opened =
        m.fs.open(
            owner(),
            ino,
            core_vfs_reimpl::types::OpenFlags::new(libc::O_RDONLY),
        )
        .unwrap();
    assert_eq!(
        m.fs.read(owner(), ino, opened.fh, 0, 100).unwrap(),
        b"#!/bin/sh\necho hi\n"
    );
    m.fs.release(owner(), ino, opened.fh).unwrap();
    let (entries, _) = snap(&m);
    assert!(entries.is_empty(), "{entries:?}");
}

#[test]
fn snapshots_never_report_a_linked_ignored_name() {
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.write("src/new.rs", b"new");
    let (entries, _) = snap(&m);
    assert_eq!(paths(&entries), ["src/new.rs"]);
    assert!(
        !entries.iter().any(
            |e| matches!(&e.kind, ChangedEntryKind::File { .. }) && e.repo_path.ends_with(".o")
        )
    );
}

#[test]
fn a_name_linked_late_after_a_restart_keeps_the_bytes_its_first_name_dropped() {
    // jj-daemon is down at the start, so the names of a linked file come
    // back one at a time, as their directories are read: the second waits,
    // hidden, for the next snapshot. The first one is unlinked meanwhile;
    // its bytes are the second name's and must stay.
    let (m, root) = mount();
    m.mkdir("target");
    m.write("target/a.o", b"object");
    m.link("target/a.o", "src/x.o").unwrap();
    m.env.cas.inject_error(
        jjfsd::fake_cas::Rpc::ReadTree,
        core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down"),
    );
    let m = m.restart(root);
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
    // A failed read is retried after a pause.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(m.read("target/a.o"), b"object");
    assert!(m.list("src").contains(&"lib.rs".to_owned()));
    m.unlink("target/a.o");
    assert_eq!(data_files(&m), [b"object".to_vec()], "index {}", index(&m));
    let (entries, _) = snap(&m);
    assert!(entries.is_empty(), "{entries:?}");
    assert_eq!(m.read("src/x.o"), b"object", "index {}", index(&m));
    assert_eq!(m.attr("src/x.o").nlink, 1);
    let tree = m.env.overlay.root_tree_id();
    let m = m.restart(tree);
    assert_eq!(m.read("src/x.o"), b"object");
    assert!(lost_files(&m).is_empty());
}

#[test]
fn a_name_linked_late_joins_the_inode_of_the_first() {
    let (m, root) = mount();
    m.mkdir("target");
    m.write("target/a.o", b"object");
    m.link("target/a.o", "src/x.o").unwrap();
    m.env.cas.inject_error(
        jjfsd::fake_cas::Rpc::ReadTree,
        core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down"),
    );
    let m = m.restart(root);
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(m.read("target/a.o"), b"object");
    m.list("src");
    snap(&m);
    assert_eq!(m.attr("src/x.o").ino, m.attr("target/a.o").ino);
    assert_eq!(m.attr("target/a.o").nlink, 2);
}

#[test]
fn a_checkout_that_puts_a_file_over_an_ignored_directory_keeps_a_link_outside_it() {
    // The tree's file wins over the ignored directory, whose entries go to
    // lost-; a file linked from outside keeps its bytes there instead.
    let (m, _) = mount();
    m.mkdir("target");
    m.write("target/a", b"object");
    m.link("target/a", "b.o").unwrap();
    let (_, generation) = snap(&m);
    let tree = root_with(&m, RULES, &[("target", b"a file now")]);
    m.handler().checkout(&tree, Some(generation)).unwrap();
    assert_eq!(m.read("target"), b"a file now");
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.attr("b.o").nlink, 1);
    assert_eq!(data_files(&m), [b"object".to_vec()]);
    let m = m.restart(tree);
    assert_eq!(m.read("b.o"), b"object");
}

#[test]
fn a_restart_on_a_tree_with_a_file_over_an_ignored_directory_keeps_a_link_outside_it() {
    let (m, _) = mount();
    m.mkdir("target");
    m.write("target/a", b"object");
    m.link("target/a", "b.o").unwrap();
    let tree = root_with(&m, RULES, &[("target", b"a file now")]);
    let m = m.restart(tree);
    assert_eq!(m.read("target"), b"a file now");
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.attr("b.o").nlink, 1);
    assert_eq!(data_files(&m), [b"object".to_vec()]);
}

#[test]
fn a_file_is_not_made_visible_while_a_name_of_it_waits_to_be_linked() {
    // After a restart, `src` cannot be read, so the name `src/x.o` of the
    // file waits, hidden, with its record. A rule change then shows
    // `target/a.o`: the file is not promoted whole while another name of it
    // waits, and once the wait is over that name is split off instead.
    let (m, root) = mount();
    m.mkdir("target");
    m.write("target/a.o", b"object");
    m.link("target/a.o", "src/x.o").unwrap();
    let unavailable = core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down");
    m.env
        .cas
        .inject_error_at(jjfsd::fake_cas::Rpc::ReadTree, "src", unavailable);
    let m = m.restart(root);
    assert_eq!(m.read("target/a.o"), b"object");
    m.write(".gitignore", b"x.o\n");
    let (entries, _) = snap(&m);
    assert!(
        !paths(&entries).contains(&"target/a.o".to_owned()),
        "promoted while a name waits: {entries:?}"
    );
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("target/a.o", m.env.cas.insert_file(b"object"))),
        "{entries:?}"
    );
    assert_eq!(m.read("src/x.o"), b"object");
    assert_ne!(m.attr("src/x.o").ino, m.attr("target/a.o").ino);
    let (entries, _) = snap(&m);
    assert!(
        !paths(&entries).contains(&"src/x.o".to_owned()),
        "{entries:?}"
    );
}

#[test]
fn a_linked_name_never_becomes_a_rule_file() {
    let (m, _) = mount();
    m.write("a.o", b"*.txt\n");
    m.link("a.o", "b.o").unwrap();
    let result = m.fs.rename(
        owner(),
        m.ino(""),
        "b.o".as_ref(),
        m.ino("src"),
        ".gitignore".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    assert_eq!(errno(result), libc::EXDEV);
    // Nothing moved.
    assert_eq!(m.attr("b.o").ino, m.attr("a.o").ino);
    assert!(m.try_ino("src/.gitignore").is_err());
    assert_eq!(m.attr("a.o").nlink, 2);
    assert!(errno(m.link("a.o", "src/.gitignore")) == libc::EPERM);
    let (entries, _) = snap(&m);
    assert!(entries.is_empty(), "{entries:?}");
}

#[test]
fn linked_symlinks_come_back_after_a_restart_with_their_target() {
    // A symlink's record holds its target, not a bytes file: the names come
    // back as symlinks of their own, to the same target.
    let (m, root) = mount();
    m.symlink("l.o", "a.txt");
    m.link("l.o", "m.o").unwrap();
    m.unlink("l.o");
    m.symlink("n.o", "src");
    m.link("n.o", "p.o").unwrap();
    let m = m.restart(root);
    assert!(m.try_ino("l.o").is_err());
    for (name, target) in [("m.o", "a.txt"), ("n.o", "src"), ("p.o", "src")] {
        assert_eq!(
            m.fs.readlink(owner(), m.ino(name)).unwrap(),
            std::ffi::OsString::from(target),
            "{name}"
        );
    }
    let (entries, _) = snap(&m);
    assert!(entries.is_empty(), "{entries:?}");
}

// ------------------------------------------- names waiting, held names

/// A restart whose tree cannot be read leaves `src/x.o` waiting to be
/// linked; returns the mount with the tree readable again.
fn restart_with_a_waiting_name() -> (Mount, TreeId) {
    let (m, root) = mount();
    m.mkdir("target");
    m.write("target/a.o", b"object");
    m.link("target/a.o", "src/x.o").unwrap();
    m.env.cas.inject_error(
        jjfsd::fake_cas::Rpc::ReadTree,
        core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down"),
    );
    let m = m.restart(root.clone());
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
    // A failed read is retried after a pause.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(m.list("src").contains(&"lib.rs".to_owned()));
    assert!(m.try_ino("src/x.o").is_err(), "the name is already visible");
    (m, root)
}

#[test]
fn a_waiting_name_never_deletes_bytes_an_open_unlinked_name_still_uses() {
    let (m, _) = restart_with_a_waiting_name();
    let (ino, fh) = m.open_write("target/a.o");
    m.unlink("target/a.o");
    // The snapshot brings the waiting name back, as a new inode on the same
    // bytes file (no live name of the old one is left to link to).
    let _ = snap(&m);
    assert_eq!(m.read("src/x.o"), b"object");
    m.unlink("src/x.o");
    // The handle is still open: the bytes stay.
    assert_eq!(m.fs.read(owner(), ino, fh, 0, 100).unwrap(), b"object");
    assert_eq!(data_files(&m), [b"object".to_vec()]);
    m.fs.release(owner(), ino, fh).unwrap();
    assert!(data_files(&m).is_empty());
}

#[test]
fn a_file_made_at_the_name_of_a_waiting_link_survives_the_link_pass_and_a_restart() {
    let (m, root) = restart_with_a_waiting_name();
    m.write("src/x.o", b"NEW");
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"NEW");
    assert_eq!(m.read("target/a.o"), b"object");
    let m = m.restart(root);
    assert_eq!(m.read("target/a.o"), b"object");
    assert!(
        m.try_ino("src/x.o").is_ok(),
        "the new src/x.o is gone; lost: {:?}",
        lost_files(&m)
    );
    assert_eq!(m.read("src/x.o"), b"NEW");
}

#[test]
fn a_link_made_again_at_the_name_of_a_waiting_link_survives_the_link_pass_and_a_restart() {
    let (m, root) = restart_with_a_waiting_name();
    m.link("target/a.o", "src/x.o").unwrap();
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"object");
    assert_eq!(m.attr("src/x.o").ino, m.attr("target/a.o").ino);
    let m = m.restart(root);
    assert!(
        m.try_ino("src/x.o").is_ok(),
        "the re-linked src/x.o is gone"
    );
    assert_eq!(m.attr("src/x.o").ino, m.attr("target/a.o").ino);
}

#[test]
fn a_directory_made_at_the_name_of_a_waiting_link_survives_the_link_pass() {
    let (m, root) = restart_with_a_waiting_name();
    m.mkdir("src/x.o");
    m.write("src/x.o/inner.o", b"inner");
    snap(&m);
    assert_eq!(m.read("src/x.o/inner.o"), b"inner");
    let m = m.restart(root);
    assert_eq!(m.read("src/x.o/inner.o"), b"inner");
    assert_eq!(m.read("target/a.o"), b"object");
}

#[test]
fn a_compaction_while_a_name_waits_keeps_its_record_and_bytes() {
    let (m, root) = mount();
    m.mkdir("target");
    m.write("target/a.o", b"object");
    m.link("target/a.o", "src/x.o").unwrap();
    let unavailable = core_vfs_reimpl::error::VfsError::unavailable("down");
    m.env
        .cas
        .inject_error_at(jjfsd::fake_cas::Rpc::ReadTree, "src", unavailable);
    let m = m.restart(root.clone());
    m.env.overlay.set_compaction_slack(0);
    assert_eq!(m.read("target/a.o"), b"object");
    for n in 0..20 {
        m.write(&format!("t{n}.o"), b"t");
        m.unlink(&format!("t{n}.o"));
    }
    snap(&m);
    m.unlink("target/a.o");
    snap(&m);
    let m = m.crash(root.clone());
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
    let m = m.restart(root);
    assert_eq!(m.read("src/x.o"), b"object", "lost: {:?}", lost_files(&m));
    assert!(
        m.try_ino("target/a.o").is_err(),
        "an unlinked name came back"
    );
}

#[test]
fn an_older_version_that_drops_link_lines_sees_no_second_inode() {
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.unlink("a.o");
    let path = m.env.state_dir.path().join("overlay/index");
    let text = std::fs::read_to_string(&path).unwrap();
    let old: String = text
        .lines()
        .filter(|l| !l.starts_with("link\t"))
        .map(|l| format!("{l}\n"))
        .collect();
    std::fs::write(&path, old).unwrap();
    let records = jjfsd::overlay_index::load(&path).unwrap();
    assert!(records.is_empty(), "{records:?} / {text}");
}

// -------------------------------- renames of linked names, splits, waits

/// A rename that would move a linked name to `to`: refused as across
/// filesystems (`mv` copies instead), and nothing changed.
fn assert_linked_rename_refused(m: &Mount, from: &str, to: &str) {
    let (from_parent, from_name) = from.rsplit_once('/').unwrap_or(("", from));
    let (to_parent, to_name) = to.rsplit_once('/').unwrap_or(("", to));
    let before = m.try_ino(to).ok().map(|_| m.read(to));
    let result = m.fs.rename(
        owner(),
        m.ino(from_parent),
        from_name.as_ref(),
        m.ino(to_parent),
        to_name.as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    assert_eq!(errno(result), libc::EXDEV, "rename {from} {to}");
    assert_eq!(m.attr(from).nlink, 2);
    assert_eq!(m.try_ino(to).ok().map(|_| m.read(to)), before);
}

#[test]
fn renaming_a_linked_name_to_a_visible_path_is_refused_as_across_filesystems() {
    // Before, the name moved and was split off at the next snapshot; now it
    // never lands on a visible path, so it never needs to be held there.
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let (ino, fh) = m.open_write("a.o");
    assert_linked_rename_refused(&m, "b.o", "visible.rs");
    m.fs.release(owner(), ino, fh).unwrap();
    let (entries, _) = snap(&m);
    assert!(entries.is_empty(), "{entries:?}");
    assert_eq!(m.attr("a.o").ino, m.attr("b.o").ino);
    // A rename to another ignored name still works.
    m.rename("b.o", "c.o");
    assert_eq!(m.attr("c.o").ino, m.attr("a.o").ino);
    let m = m.restart(root);
    assert_eq!(m.attr("c.o").ino, m.attr("a.o").ino);
    assert!(m.try_ino("visible.rs").is_err());
}

#[test]
fn renaming_a_linked_name_over_a_tracked_file_is_refused_and_the_file_survives_everything() {
    // A held name over a tracked file was reverted by a checkout or a
    // restart; now the rename is refused, the tracked file keeps its
    // content, and nothing is lost through any of them.
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let (_, generation) = snap(&m);
    let (ino, fh) = m.open_write("a.o");
    assert_linked_rename_refused(&m, "b.o", "a.txt");
    assert_eq!(m.read("a.txt"), b"alpha");
    // The refused rename put a.txt back as it was (vfs_core takes the target
    // out first): at most it is reported with its committed content.
    let (entries, generation2) = snap(&m);
    let alpha = m.env.cas.insert_file(b"alpha");
    assert!(
        entries
            .iter()
            .all(|e| *e == entry::file("a.txt", alpha.clone())),
        "{entries:?}"
    );
    assert!(generation2 >= generation);
    let tree = root_with(&m, RULES, &[("zz", b"z")]);
    m.handler().checkout(&tree, Some(generation2)).unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
    assert_eq!(m.read("a.txt"), b"alpha");
    assert_eq!(m.read("b.o"), b"object");
    // The user's way to get it there: a copy, which is a change.
    m.write("a.txt", b"object");
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("a.txt", m.env.cas.insert_file(b"object"))),
        "{entries:?}"
    );
    let m = m.restart(root);
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.attr("a.o").ino, m.attr("b.o").ino);
}

#[test]
fn a_split_that_fails_keeps_the_name_hidden_and_is_retried() {
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.write(".gitignore", b"a.o\ntarget/\n");
    // The split's copy fails, also as root: a directory is where the bytes
    // were.
    let data = m.env.state_dir.path().join("overlay/data");
    let bytes: Vec<_> = std::fs::read_dir(&data)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    let [bytes] = bytes.as_slice() else {
        panic!("one file has bytes: {bytes:?}");
    };
    let aside = m.env.state_dir.path().join("aside");
    std::fs::rename(bytes, &aside).unwrap();
    std::fs::create_dir(bytes).unwrap();
    let (entries, _) = snap(&m);
    std::fs::remove_dir(bytes).unwrap();
    std::fs::rename(&aside, bytes).unwrap();
    assert!(!paths(&entries).contains(&"b.o".to_owned()), "{entries:?}");
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.attr("a.o").ino, m.attr("b.o").ino);
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("b.o", m.env.cas.insert_file(b"object"))),
        "{entries:?}"
    );
    assert_ne!(m.attr("a.o").ino, m.attr("b.o").ino);
}

#[test]
fn a_handle_open_across_a_split_keeps_writing_to_the_other_names() {
    // The documented limit of a split (a rule change that shows one name of
    // a linked file that is open): the handle stays on the shared inode, so
    // its later writes reach the names that stay ignored, not the copy.
    // Nothing is lost: the bytes are in `a.o`.
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let (ino, fh) = m.open_write("b.o");
    m.write(".gitignore", b"a.o\ntarget/\n");
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("b.o", m.env.cas.insert_file(b"object"))),
        "{entries:?}"
    );
    m.fs.write(owner(), ino, fh, 0, b"LATE!!").unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
    assert_eq!(m.read("a.o"), b"LATE!!");
    assert_eq!(m.read("b.o"), b"object");
}

/// The fixture's tree, committed with `src/x.o` tracked.
fn tree_with_src_x(m: &Mount) -> TreeId {
    use write_support_dirs::file;
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        write_support_dirs::tree("deep", deep),
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        file("x.o", cas.insert_file(b"tracked")),
    ]);
    let mut entries = vec![
        file(".gitignore", cas.insert_file(RULES.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
        write_support_dirs::tree("src", src),
        write_support_dirs::symlink("link", cas.insert_symlink("a.txt")),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    cas.insert_tree(entries)
}

#[test]
fn a_file_made_at_the_last_waiting_name_sets_its_bytes_aside() {
    let (m, _) = restart_with_a_waiting_name();
    m.unlink("target/a.o");
    m.write("src/x.o", b"NEW");
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"NEW");
    assert!(
        lost_files(&m).contains(&b"object".to_vec()),
        "the waiting name's bytes are gone: lost {:?} data {:?}",
        lost_files(&m),
        data_files(&m)
    );
}

#[test]
fn a_checkout_that_tracks_the_last_waiting_name_shows_the_tree_and_sets_the_bytes_aside() {
    let (m, _) = restart_with_a_waiting_name();
    m.unlink("target/a.o");
    // A checkout that follows a snapshot runs no link pass: the name still
    // waits when the tree takes it.
    let tree = tree_with_src_x(&m);
    let generation = m.env.overlay.current_generation();
    m.handler().checkout(&tree, Some(generation)).unwrap();
    assert_eq!(m.read("src/x.o"), b"tracked");
    let (entries, _) = snap(&m);
    assert!(entries.is_empty(), "{entries:?}");
    assert_eq!(m.read("src/x.o"), b"tracked");
    let kept = lost_files(&m).contains(&b"object".to_vec())
        || (m.try_ino("src/x.o").is_ok() && m.read("src/x.o") == b"object");
    assert!(
        kept,
        "bytes gone: lost {:?} data {:?}",
        lost_files(&m),
        data_files(&m)
    );
}

#[test]
fn a_checkout_after_a_waiting_last_name_came_back_shows_its_bytes_as_a_change() {
    // A strict checkout first runs the link pass, which makes the waiting
    // name again (its file's other name is gone); the tree then tracks that
    // overlay file's path, and as for any overlay file the bytes on disk win
    // and show as a change, never an empty file.
    let (m, _) = restart_with_a_waiting_name();
    m.unlink("target/a.o");
    let tree = tree_with_src_x(&m);
    m.handler().checkout(&tree, None).unwrap();
    assert_eq!(m.read("src/x.o"), b"object");
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("src/x.o", m.env.cas.insert_file(b"object"))),
        "{entries:?}"
    );
}

#[test]
fn a_checkout_that_tracks_a_waiting_name_keeps_the_other_name() {
    let (m, _) = restart_with_a_waiting_name();
    let tree = tree_with_src_x(&m);
    m.handler().checkout(&tree, None).unwrap();
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"tracked");
    assert_eq!(m.read("target/a.o"), b"object");
    let m = m.restart(tree);
    assert_eq!(m.read("src/x.o"), b"tracked");
    assert_eq!(m.read("target/a.o"), b"object");
}

#[test]
fn a_refused_rename_puts_a_linked_name_back_even_after_a_rule_change() {
    // The rules show `b.o` now (no snapshot yet): the refused rename's
    // rollback still puts it back where it was, and the next snapshot
    // splits it off.
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.write(".gitignore", b"a.o\ntarget/\n");
    assert_linked_rename_refused(&m, "b.o", "visible.rs");
    assert_eq!(m.read("b.o"), b"object");
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("b.o", m.env.cas.insert_file(b"object"))),
        "{entries:?}"
    );
    assert_eq!(m.read("a.o"), b"object");
}

// ------------------------------------- renames refused before any change

/// `rename(from, to)` with `flags`, from the root.
fn rename_at_root(
    m: &Mount,
    from: &str,
    to: &str,
    flags: u32,
) -> core_vfs_reimpl::error::VfsResult<()> {
    m.fs.rename(
        owner(),
        m.ino(""),
        from.as_ref(),
        m.ino(""),
        to.as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(flags),
    )
}

/// Two linked files, `a.o`/`b.o` and `c.o`/`d.o`, and a rule change no
/// snapshot has seen yet that shows `b.o`.
fn two_links_and_a_pending_rule_change() -> (Mount, TreeId) {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.write("c.o", b"other");
    m.link("c.o", "d.o").unwrap();
    m.write(".gitignore", b"a.o\nc.o\nd.o\ntarget/\n");
    (m, root)
}

#[test]
fn a_refused_rename_over_a_linked_name_the_rules_show_keeps_that_name() {
    let (m, root) = two_links_and_a_pending_rule_change();
    assert_eq!(errno(rename_at_root(&m, "c.o", "b.o", 0)), libc::EXDEV);
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.read("c.o"), b"other");
    assert_eq!(m.attr("b.o").ino, m.attr("a.o").ino);
    // The snapshot splits the visible b.o off; it is reported, not
    // committed, so a restart sets its copy aside as any such write.
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("b.o", m.env.cas.insert_file(b"object"))),
        "{entries:?}"
    );
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"object");
    assert!(
        m.try_ino("b.o").is_ok() || lost_files(&m).contains(&b"object".to_vec()),
        "b.o vanished after a restart"
    );
    assert_eq!(m.read("c.o"), b"other");
    assert_eq!(m.attr("c.o").ino, m.attr("d.o").ino);
}

#[test]
fn a_refused_exchange_with_a_linked_name_the_rules_show_changes_nothing() {
    let (m, root) = two_links_and_a_pending_rule_change();
    assert_eq!(
        errno(rename_at_root(
            &m,
            "c.o",
            "b.o",
            core_vfs_reimpl::types::RenameFlags::EXCHANGE.bits()
        )),
        libc::EXDEV
    );
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.read("c.o"), b"other");
    let m = m.restart(root);
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.read("c.o"), b"other");
    assert_eq!(m.attr("c.o").ino, m.attr("d.o").ino);
}

#[test]
fn a_refused_rename_onto_an_ignored_file_the_rules_show_keeps_its_record() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    m.write("c.o", b"precious");
    snap(&m);
    // A rule change no snapshot has seen: c.o is visible, a.o and b.o not.
    m.write(".gitignore", b"a.o\nb.o\ntarget/\n");
    assert_eq!(errno(rename_at_root(&m, "b.o", "c.o", 0)), libc::EXDEV);
    assert_eq!(m.read("c.o"), b"precious");
    let m = m.restart(root);
    assert!(
        m.try_ino("c.o").is_ok() || lost_files(&m).contains(&b"precious".to_vec()),
        "c.o gone after a restart: lost {:?} data {:?}",
        lost_files(&m),
        data_files(&m)
    );
}

/// `target` holds a name linked to `a.o`; `src/deep` (tracked) is gone.
fn a_linked_name_in_target_and_src_deep_removed(m: &Mount) {
    m.write("a.o", b"object");
    m.mkdir("target");
    m.link("a.o", "target/x").unwrap();
    snap(m);
    m.unlink("src/deep/x");
    m.rmdir("src/deep").unwrap();
}

#[test]
fn a_directory_holding_a_linked_name_is_not_renamed_onto_a_tracked_path() {
    // `src/deep/x` is tracked: the linked `target/x` would stand there.
    let (m, _) = mount();
    a_linked_name_in_target_and_src_deep_removed(&m);
    assert_eq!(
        errno(m.fs.rename(
            owner(),
            m.ino(""),
            "target".as_ref(),
            m.ino("src"),
            "deep".as_ref(),
            core_vfs_reimpl::types::RenameFlags::new(0),
        )),
        libc::EXDEV
    );
    assert_eq!(m.read("target/x"), b"object");
    assert!(m.try_ino("src/deep").is_err());
    let (entries, generation) = snap(&m);
    assert!(
        entries
            .iter()
            .all(|e| e.repo_path.starts_with("src/deep")
                && matches!(e.kind, ChangedEntryKind::Deleted)),
        "{entries:?}"
    );
    let tree = root_with(&m, RULES, &[("zz", b"z")]);
    m.handler().checkout(&tree, Some(generation)).unwrap();
    assert_eq!(m.read("target/x"), b"object");
    assert_eq!(m.attr("a.o").ino, m.attr("target/x").ino);
}

#[test]
fn a_directory_holding_a_linked_name_is_not_renamed_to_a_visible_path() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.mkdir("target");
    m.link("a.o", "target/x").unwrap();
    assert_eq!(
        errno(rename_at_root(&m, "target", "newdir", 0)),
        libc::EXDEV
    );
    assert_eq!(m.read("target/x"), b"object");
    // Where the name stays ignored the directory moves: into another
    // ignored directory, or with a name that keeps it ignored.
    m.mkdir("target2");
    m.write(".gitignore", b"*.o\ntarget/\ntarget2/\nout.o/\n");
    m.rename("target", "out.o");
    assert_eq!(m.attr("out.o/x").ino, m.attr("a.o").ino);
    let m = m.restart(root);
    assert_eq!(m.read("out.o/x"), b"object");
    assert!(m.try_ino("newdir").is_err());
}

#[test]
fn a_waiting_last_name_whose_directory_a_checkout_removes_is_set_aside() {
    let (m, _) = restart_with_a_waiting_name();
    m.unlink("target/a.o");
    use write_support_dirs::file;
    let cas = &m.env.cas;
    let mut entries = vec![
        file(".gitignore", cas.insert_file(RULES.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    let generation = m.env.overlay.current_generation();
    m.handler().checkout(&tree, Some(generation)).unwrap();
    snap(&m);
    let shown = m.list("").contains(&"src".to_owned())
        && m.try_ino("src/x.o").is_ok()
        && m.read("src/x.o") == b"object";
    assert!(
        shown || lost_files(&m).contains(&b"object".to_vec()),
        "the waiting name's bytes are hidden or gone: lost {:?} data {:?}",
        lost_files(&m),
        data_files(&m)
    );
}

/// After a restart that could not read `src`, `src/x.o` waits to be linked
/// to `a.o` again. A checkout whose tree tracks `a.o` then gives the live
/// name to the tree, though it is the only live name: the waiting name still
/// names the bytes, so the live name must not become a dirty file over them
/// (a write to `a.o` would show in `src/x.o`, which links back later as a
/// new inode over the same bytes file).
#[test]
fn a_checkout_that_tracks_a_live_name_never_shares_bytes_with_a_waiting_one() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "src/x.o").unwrap();
    let unavailable = core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down");
    m.env
        .cas
        .inject_error_at(jjfsd::fake_cas::Rpc::ReadTree, "src", unavailable);
    let tree = root_with(&m, RULES, &[("a.o", b"committed")]);
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"object");
    let generation = m.env.overlay.current_generation();
    m.handler().checkout(&tree, Some(generation)).unwrap();
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"object");
    overwrite(&m, "a.o", b"TRACKED");
    assert_eq!(
        String::from_utf8_lossy(&m.read("src/x.o")),
        "object",
        "the ignored src/x.o shares its bytes with the tracked a.o"
    );
}

/// A rule file decides what is ignored: a `.gitignore` is never linked from,
/// whatever the new name. Otherwise, once a rule change shows its directory,
/// the snapshot splits one name off, and the directory's rules stay bound to
/// the old inode, which a write to the other name would replace.
#[test]
fn a_rule_file_is_never_linked_from() {
    let (m, _) = mount();
    m.mkdir("target");
    m.write("target/.gitignore", b"*.log\n");
    assert_eq!(
        errno(m.link("target/.gitignore", "target/g.log")),
        libc::EPERM
    );
    // `target/` is not ignored any more.
    m.write(".gitignore", b"*.o\n");
    snap(&m);
    m.write("target/y.log", b"y");
    let (entries, _) = snap(&m);
    assert_eq!(m.read("target/.gitignore"), b"*.log\n");
    assert!(
        !paths(&entries).iter().any(|path| path.ends_with(".log")),
        "ignored by target/.gitignore, yet reported: {:?}",
        paths(&entries)
    );
}

/// After a restart that could not read `src`, `src/x.o` waits to be linked
/// to `target/a.o`. Moving the one live name to a visible path would leave
/// the waiting name and the visible file sharing one bytes file once the
/// link pass runs: it is refused, as for a name that has its link.
#[test]
fn a_live_name_with_a_waiting_one_is_not_renamed_to_a_visible_path() {
    let (m, _) = restart_with_a_waiting_name();
    let result = m.fs.rename(
        owner(),
        m.ino("target"),
        "a.o".as_ref(),
        m.ino(""),
        "visible.rs".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    assert_eq!(errno(result), libc::EXDEV);
    assert_eq!(m.read("target/a.o"), b"object");
    assert!(m.try_ino("visible.rs").is_err());
}

/// `src/x.o` waits to be linked again after a restart. Renaming `src` moves
/// the record with it (the index's `mv` line), so the waiting name must come
/// back under its new place at the next snapshot, not be lost to a path that
/// no longer exists.
#[test]
fn a_waiting_name_comes_back_after_its_directory_is_renamed() {
    let (m, _) = restart_with_a_waiting_name();
    m.rename("src", "src2");
    snap(&m);
    assert!(m.try_ino("src2/x.o").is_ok(), "{:?}", m.list("src2"));
    assert_eq!(m.read("src2/x.o"), b"object");
    assert_eq!(m.attr("src2/x.o").ino, m.attr("target/a.o").ino);
}

/// A crate directory with its own `.gitignore` that ignores `/build` can be
/// renamed although `build/` holds hard links: its rule file moves with it,
/// so the names stay ignored at the new path. Refusing with `EXDEV` makes
/// `mv` copy the whole of `build/`.
#[test]
fn a_directory_whose_own_rule_file_ignores_its_linked_names_can_be_renamed() {
    let (m, root) = mount();
    m.mkdir("crate1");
    m.write("crate1/.gitignore", b"/build\n");
    m.mkdir("crate1/build");
    m.write("crate1/build/app", b"binary");
    m.link("crate1/build/app", "crate1/build/app-link").unwrap();
    m.rename("crate1", "crate2");
    assert_eq!(m.attr("crate2/build/app").nlink, 2);
    assert_eq!(
        m.attr("crate2/build/app").ino,
        m.attr("crate2/build/app-link").ino
    );
    let (entries, _) = snap(&m);
    assert!(
        !paths(&entries).iter().any(|path| path.contains("build")),
        "{:?}",
        paths(&entries)
    );
    let m = m.restart(root);
    assert_eq!(
        m.attr("crate2/build/app").ino,
        m.attr("crate2/build/app-link").ino
    );
}

/// Names that a rule file inside the moved directory ignores are not
/// accepted when the directory lands where that rule file no longer applies
/// to them (they would be visible): still refused.
#[test]
fn a_directory_is_not_renamed_where_its_own_rule_file_no_longer_ignores_a_linked_name() {
    let (m, _) = mount();
    m.mkdir("crate1");
    m.write("crate1/.gitignore", b"/build\n");
    m.mkdir("crate1/build");
    m.write("crate1/build/app", b"binary");
    m.link("crate1/build/app", "crate1/build/app-link").unwrap();
    m.mkdir("outer");
    m.write("outer/.gitignore", b"!*\n");
    // `crate1/.gitignore` anchors `/build` at crate1, so moving only `build`
    // elsewhere (out of its rule file's reach) is refused.
    let result = m.fs.rename(
        owner(),
        m.ino("crate1"),
        "build".as_ref(),
        m.ino("outer"),
        "build".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    assert_eq!(errno(result), libc::EXDEV);
    assert_eq!(m.attr("crate1/build/app").nlink, 2);
}

/// The index is rewritten when most of its lines are dead. A file with many
/// names has a line for each: the rewrite is not due while the lines are
/// all live, whatever the number of inodes.
#[test]
fn an_index_of_linked_names_is_not_rewritten_at_every_snapshot() {
    use std::os::unix::fs::MetadataExt as _;

    let (m, _) = mount();
    m.env.overlay.set_compaction_slack(0);
    m.write("a.o", b"object");
    for n in 0..6 {
        m.link("a.o", &format!("l{n}.o")).unwrap();
    }
    m.write("visible.txt", b"change");
    let index_file = m.env.state_dir.path().join("overlay/index");
    snap(&m);
    // A second name of the file keeps its inode number from being reused by
    // a rewrite's replacement.
    let held = index_file.with_extension("held");
    std::fs::hard_link(&index_file, &held).unwrap();
    let before = std::fs::metadata(&held).unwrap().ino();
    for n in 0..3 {
        // A snapshot of a clean workspace never looks at the index.
        m.write(&format!("visible{n}.txt"), b"change");
        snap(&m);
    }
    assert_eq!(
        std::fs::metadata(&index_file).unwrap().ino(),
        before,
        "the index was rewritten with nothing dead in it"
    );
}

/// `src/x.o` waits to be linked to `target/a.o` after a restart. Renaming
/// `target/a.o` onto it, the file's own other name, must give the waiting
/// name way before the move's lines are written, while the file still has
/// two records: otherwise its bytes go to `lost-` and its record is
/// removed, and the file reads empty.
#[test]
fn a_rename_onto_a_waiting_name_of_the_same_file_keeps_bytes_and_record() {
    let (m, root) = restart_with_a_waiting_name();
    m.rename("target/a.o", "src/x.o");
    assert_eq!(m.read("src/x.o"), b"object");
    assert!(records(&m).contains_key("src/x.o"), "{}", index(&m));
    let m = m.restart(root);
    assert_eq!(m.read("src/x.o"), b"object", "lost: {:?}", lost_files(&m));
}

/// A link onto a waiting name that fails afterwards leaves no visible name
/// without a record: the record of the waiting name is not taken back by the
/// failed link's `rm` line, and the name it still owed is not restored live
/// by the next snapshot.
#[test]
fn a_failed_link_onto_a_waiting_name_leaves_no_name_without_a_record() {
    let (m, root) = restart_with_a_waiting_name();
    jjfsd::backends::jj_directory::fail_add_child(true);
    let result = m.link("target/a.o", "src/x.o");
    jjfsd::backends::jj_directory::fail_add_child(false);
    assert!(result.is_err());
    snap(&m);
    let visible = m.try_ino("src/x.o").is_ok();
    assert_eq!(
        visible,
        records(&m).contains_key("src/x.o"),
        "{}",
        index(&m)
    );
    let m = m.restart(root);
    assert_eq!(m.try_ino("src/x.o").is_ok(), visible);
}

/// A rename of another file onto a waiting name fails after its lines were
/// written: the waiting name, which the rename was to replace, comes back
/// with its record, as the other entry a failed rename replaced does.
#[test]
fn a_failed_rename_onto_a_waiting_name_gives_the_waiting_name_back() {
    let (m, root) = restart_with_a_waiting_name();
    m.write("target/other.o", b"other");
    jjfsd::backends::jj_directory::fail_nth_add_child(0);
    let result = m.fs.rename(
        owner(),
        m.ino("target"),
        "other.o".as_ref(),
        m.ino("src"),
        "x.o".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    jjfsd::backends::jj_directory::fail_nth_add_child(-1);
    assert!(result.is_err());
    assert_eq!(m.read("target/other.o"), b"other");
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
    assert!(records(&m).contains_key("src/x.o"), "{}", index(&m));
    let m = m.restart(root);
    assert_eq!(m.read("src/x.o"), b"object", "lost: {:?}", lost_files(&m));
    assert_eq!(m.read("target/other.o"), b"other");
}

/// After a restart, linking a waiting name to its file again gives the file
/// a further name: the kernel's cached `nlink` must be refreshed.
#[test]
fn a_relink_after_a_restart_queues_the_attribute_invalidation() {
    let (m, _) = restart_with_a_waiting_name();
    let ino = m.ino("target/a.o");
    // Not through the handler, which sends what is queued at once.
    jjfsd::snapshot::snapshot(
        &m.fs,
        &m.env.overlay,
        &*m.env.cas,
        &write_support::workspace(),
    )
    .unwrap();
    assert_eq!(m.attr("target/a.o").nlink, 2);
    assert!(
        m.env
            .overlay
            .queued_attribute_invalidations()
            .contains(&ino),
        "no attribute invalidation for the relinked inode"
    );
}

#[test]
fn a_checkout_that_tracks_every_name_of_an_open_linked_file_keeps_its_bytes() {
    // A checkout whose tree tracks every name of a linked ignored file while a
    // handle is open on it. With one name the open inode keeps its bytes (a
    // change to the tracked file); here each name gives way, and when the
    // last one does, its bytes are moved to `lost-` from under the open
    // handle, whose reads and writes then fail with `EIO`. Passing means the
    // handle still reads the bytes it wrote, as with one name.
    let (m, _) = mount();
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let (ino, fh) = m.open_write("a.o");
    let (_, generation) = snap(&m);
    let tree = root_with(&m, RULES, &[("a.o", b"tracked a"), ("b.o", b"tracked b")]);
    m.handler().checkout(&tree, Some(generation)).unwrap();
    let read = m.fs.read(owner(), ino, fh, 0, 100);
    m.fs.release(owner(), ino, fh).unwrap();
    assert_eq!(
        read.map_err(|error| error.to_string()),
        Ok(b"object".to_vec()),
        "lost: {:?}",
        lost_files(&m)
    );
}

#[test]
fn an_index_headed_by_version_one_declares_version_two_before_its_first_link_line() {
    // The jjfsd before hard links writes `version\t1` first in every index it
    // rewrites (compaction, or a start that dropped something). Such an index
    // starts with a version line, but one that jjfsd accepts: it drops the
    // `link` lines, so after a downgrade the further names are gone. Passing
    // means the header says version 2 before the first `link` line.
    let (m, root) = mount();
    m.write("a.o", b"object");
    let path = m.env.state_dir.path().join("overlay/index");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("version"), "{text}");
    std::fs::write(&path, format!("version\t1\n{text}")).unwrap();
    // A start keeps an intact, short index as it is.
    let m = m.crash(root);
    assert!(index(&m).starts_with("version\t1\n"), "{}", index(&m));
    m.link("a.o", "b.o").unwrap();
    let text = index(&m);
    let first_link = text.lines().position(|l| l.starts_with("link\t")).unwrap();
    let version_two = text.lines().position(|l| l == "version\t2");
    assert!(
        version_two.is_some_and(|line| line < first_link),
        "a jjfsd of version 1 accepts this index and drops its link lines:\n{text}"
    );
}

#[test]
fn a_create_refused_on_a_full_disk_gives_the_waiting_name_back() {
    // `src/x.o` waits to be linked to `target/a.o` again. A create at
    // `src/x.o` claims the waiting name before it writes its `set` line; the
    // line cannot be written (full disk), so the create fails with `ENOSPC`
    // and must change nothing. Passing means the waiting name is still
    // linked by the next snapshot and survives a restart.
    let (m, root) = restart_with_a_waiting_name();
    m.env.overlay.fail_index_appends(100);
    let result = m.fs.create(
        owner(),
        m.ino("src"),
        "x.o".as_ref(),
        0o100644,
        0o022,
        core_vfs_reimpl::types::OpenFlags::new(libc::O_RDWR),
    );
    m.env.overlay.fail_index_appends(0);
    assert_eq!(result.err().map(|error| error.errno()), Some(libc::ENOSPC));
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
    let m = m.restart(root);
    assert_eq!(m.read("src/x.o"), b"object", "lost: {:?}", lost_files(&m));
}

#[test]
fn linking_an_open_unlinked_ignored_file_fails_with_enoent() {
    // POSIX `link(2)`: a source whose last name is gone fails with `ENOENT`.
    // `EPERM` tells a caller such as cargo's `link_or_copy` that links are
    // not supported here, not that the file is gone.
    let (m, _) = mount();
    m.write("a.o", b"object");
    let (ino, fh) = m.open_write("a.o");
    m.unlink("a.o");
    let linked = m.fs.link(owner(), ino, m.ino(""), "b.o".as_ref());
    m.fs.release(owner(), ino, fh).unwrap();
    assert_eq!(errno(linked), libc::ENOENT);
}

#[test]
fn a_failed_link_of_another_file_gives_the_waiting_name_back() {
    // Guard for the `restore_waiting` after a failed link: the link claims
    // the waiting `src/x.o`, then `add_child` fails. Passing means the
    // waiting name comes back, also after a restart.
    let (m, root) = restart_with_a_waiting_name();
    m.write("target/other.o", b"other");
    jjfsd::backends::jj_directory::fail_add_child(true);
    assert!(m.link("target/other.o", "src/x.o").is_err());
    jjfsd::backends::jj_directory::fail_add_child(false);
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
    let m = m.restart(root);
    assert_eq!(m.read("src/x.o"), b"object", "lost: {:?}", lost_files(&m));
}

#[test]
fn a_rename_refused_on_a_full_disk_gives_the_waiting_name_back() {
    // Guard for the `restore_waiting` when the move's line cannot be
    // written: the first append (the room check) passes, the move's line
    // fails. Passing means the waiting name comes back.
    let (m, root) = restart_with_a_waiting_name();
    m.write("target/other.o", b"other");
    m.env.overlay.fail_index_appends_after(1, 100);
    let result = m.fs.rename(
        owner(),
        m.ino("target"),
        "other.o".as_ref(),
        m.ino("src"),
        "x.o".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    m.env.overlay.fail_index_appends(0);
    assert!(result.is_err());
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
    let m = m.restart(root);
    assert_eq!(m.read("src/x.o"), b"object", "lost: {:?}", lost_files(&m));
}

/// The paths that `origins` in the `lost-*` directories name.
fn origins(m: &Mount) -> Vec<String> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(m.env.state_dir.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_string_lossy().starts_with("lost-") {
            let text = std::fs::read_to_string(entry.path().join("origins"));
            let text = text.unwrap_or_default();
            let path = |line: &str| line.rsplit('\t').next().unwrap_or_default().to_owned();
            paths.extend(text.lines().map(path));
        }
    }
    paths.sort();
    paths
}

/// The place of a waiting name, the last record of its bytes, is taken. If
/// `lost-*` cannot be written, the index still says which path the bytes had.
#[test]
fn a_waiting_name_whose_place_is_taken_keeps_its_path_on_a_full_disk() {
    for full in [false, true] {
        let (m, root) = restart_with_a_waiting_name();
        m.unlink("target/a.o");
        jjfsd::overlay::fail_lost_dirs(full);
        m.write("src/x.o", b"NEW");
        snap(&m);
        // Nothing but the index knows the path then.
        m.env.overlay.classifier().set_compaction_slack(0);
        m.env.overlay.compact_index();
        jjfsd::overlay::fail_lost_dirs(false);
        let m = m.restart(root);
        snap(&m);
        assert_eq!(m.read("src/x.o"), b"NEW", "full: {full}");
        assert_eq!(origins(&m), ["src/x.o"], "full: {full}, {}", index(&m));
        assert_eq!(bytes_set_aside(&m), [b"object".to_vec()], "full: {full}");
    }
}

/// The same, but what takes the place then fails: the name waits again.
#[test]
fn a_waiting_name_comes_back_after_a_failure_on_a_full_disk() {
    let (m, root) = restart_with_a_waiting_name();
    m.write("target/other.o", b"other");
    m.unlink("target/a.o");
    let before = records(&m);
    jjfsd::overlay::fail_lost_dirs(true);
    jjfsd::backends::jj_directory::fail_add_child(true);
    assert!(m.link("target/other.o", "src/x.o").is_err());
    jjfsd::backends::jj_directory::fail_add_child(false);
    jjfsd::overlay::fail_lost_dirs(false);
    assert_eq!(records(&m), before);
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
    let m = m.restart(root);
    assert_eq!(m.read("src/x.o"), b"object", "lost: {:?}", lost_files(&m));
}

/// The bytes that were set aside, without `origins`.
fn bytes_set_aside(m: &Mount) -> Vec<Vec<u8>> {
    let mut files = lost_files(m);
    files.retain(|bytes| !bytes.starts_with(b"overlay/"));
    files
}

/// The tree takes the names of a file one at a time. Only the last one moves
/// the bytes, but `origins` names both.
#[test]
fn names_that_give_way_one_at_a_time_are_all_in_origins() {
    let (m, _root) = mount();
    m.mkdir("one");
    m.mkdir("two");
    m.write("one/x.o", b"object");
    m.link("one/x.o", "two/x.o").unwrap();
    let mut extra: Vec<(&str, &[u8])> = Vec::new();
    for name in ["one", "two"] {
        extra.push((name, b"committed"));
        let root = root_with(&m, "*.o\n", &extra);
        let generation = snap(&m).1;
        m.handler().checkout(&root, Some(generation)).unwrap();
        assert_eq!(m.read(name), b"committed");
    }
    assert_eq!(bytes_set_aside(&m), [b"object".to_vec()]);
    assert_eq!(origins(&m), ["one/x.o", "two/x.o"]);
}

/// The same for a waiting name that gives way first.
#[test]
fn a_waiting_name_that_gave_way_is_in_origins_with_the_last_one() {
    let (m, _root) = restart_with_a_waiting_name();
    m.write("src/x.o", b"NEW");
    let root = root_with(&m, "*.o\n", &[("target", b"a file")]);
    let generation = snap(&m).1;
    m.handler().checkout(&root, Some(generation)).unwrap();
    assert_eq!(bytes_set_aside(&m), [b"object".to_vec()]);
    assert_eq!(origins(&m), ["src/x.o", "target/a.o"]);
}

/// A new entry takes the place of a waiting name and then fails. Meanwhile the
/// other name of the file is removed, and its bytes with it unless something
/// says that they may be needed again.
#[test]
fn a_claimed_name_keeps_the_bytes_that_another_name_leaves() {
    for fails in [true, false] {
        let (m, root) = restart_with_a_waiting_name();
        let overlay = &m.env.overlay;
        let claimed = overlay.claim_waiting("src", "x.o");
        assert_eq!(claimed.len(), 1);
        // Another thread, whose directory the claim does not lock.
        m.unlink("target/a.o");
        if fails {
            overlay.restore_waiting(claimed);
            snap(&m);
            assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
            let m = m.restart(root);
            assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
        } else {
            drop(claimed);
            assert!(data_files(&m).is_empty(), "nobody names them any more");
        }
    }
}

/// While a new entry takes the place of a waiting name, a checkout replaces the
/// directory with the file's other name. The bytes are the waiting name's, too,
/// if the new entry fails after all.
#[test]
fn a_claimed_name_keeps_the_bytes_that_a_checkout_takes_from_another_name() {
    for fails in [true, false] {
        let (m, _root) = restart_with_a_waiting_name();
        let overlay = &m.env.overlay;
        let claimed = overlay.claim_waiting("src", "x.o");
        assert_eq!(claimed.len(), 1);
        let root = root_with(&m, "*.o\n", &[("target", b"a file")]);
        let generation = snap(&m).1;
        m.handler().checkout(&root, Some(generation)).unwrap();
        assert_eq!(m.read("target"), b"a file");
        if fails {
            overlay.restore_waiting(claimed);
            snap(&m);
            assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
        } else {
            drop(claimed);
        }
        let m = m.restart(root);
        snap(&m);
        assert_eq!(m.read("target"), b"a file");
        assert_eq!(bytes_set_aside(&m), [b"object".to_vec()], "fails: {fails}");
        assert_eq!(origins(&m), ["target/a.o"], "fails: {fails}");
        if fails {
            assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
        } else {
            assert!(m.try_ino("src/x.o").is_err(), "{}", index(&m));
        }
    }
}

/// The tree takes the place of the last name of a file, which waits, and just
/// then nobody can look at its bytes. They are not gone, and `origins` has to
/// say where they were.
#[test]
fn bytes_of_a_waiting_name_that_cannot_be_looked_at_keep_their_path() {
    use std::os::unix::fs::PermissionsExt as _;

    let (m, _root) = restart_with_a_waiting_name();
    // Root reads through the mode. After the start, so that `on_core`, which
    // fails at it, fails for root too.
    if rustix::process::geteuid().is_root() {
        return;
    }
    m.unlink("target/a.o");
    let tree = tree_with_src_x(&m);
    let generation = m.env.overlay.current_generation();
    let data = m.env.state_dir.path().join("overlay/data");
    let set_mode = |mode| {
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o000);
    let checkout = m.handler().checkout(&tree, Some(generation));
    set_mode(0o700);
    checkout.unwrap();
    assert_eq!(data_files(&m), [b"object".to_vec()], "{}", index(&m));
    // The next start moves them.
    let m = m.restart(tree);
    assert_eq!(m.read("src/x.o"), b"tracked");
    assert_eq!(bytes_set_aside(&m), [b"object".to_vec()]);
    assert!(origins(&m).contains(&"src/x.o".to_owned()));
}

/// The place of a waiting name is taken just when a checkout has seen that the
/// file has that name left, and before the record of the other name is gone.
/// Neither may leave the bytes to the other.
#[test]
fn a_name_that_is_claimed_during_a_checkout_does_not_lose_the_bytes() {
    let (m, _root) = restart_with_a_waiting_name();
    // It has something to set aside, so that the checkout stops in between.
    m.write("target/other.o", b"other");
    let root = root_with(&m, "*.o\n", &[("target", b"a file")]);
    let overlay = m.env.overlay.clone();
    // Not that of a snapshot, which would link the waiting name again.
    let generation = overlay.current_generation();
    let claims = std::sync::Mutex::new(None);
    let claims = std::sync::Arc::new(claims);
    let claim = claims.clone();
    m.env
        .overlay
        .set_test_hook(Some(std::sync::Arc::new(move |point| {
            let mut claim = claim.lock().unwrap();
            if point != "lose:planned" || claim.is_some() {
                return;
            }
            let overlay = overlay.clone();
            let (done, ends) = std::sync::mpsc::channel();
            *claim = Some(std::thread::spawn(move || {
                let claimed = overlay.claim_waiting("src", "x.o");
                // The hook may have stopped waiting.
                let _ = done.send(());
                claimed.len()
            }));
            // It may have to wait for the checkout.
            let _ = ends.recv_timeout(std::time::Duration::from_secs(1));
        })));
    m.handler().checkout(&root, Some(generation)).unwrap();
    m.env.overlay.set_test_hook(None);
    let claim = claims.lock().unwrap().take().expect("the hook did not run");
    assert_eq!(claim.join().unwrap(), 1);
    assert_eq!(m.read("target"), b"a file");
    let mut kept = bytes_set_aside(&m);
    kept.sort();
    assert_eq!(kept, [b"object".to_vec(), b"other".to_vec()]);
    let mut origins = origins(&m);
    origins.sort();
    assert_eq!(origins, ["src/x.o", "target/a.o", "target/other.o"]);
}

/// Two new entries take the places of two waiting names, the last ones of their
/// file. The second one stays and the first one fails.
#[test]
fn a_claimed_name_keeps_the_bytes_that_another_claimed_name_leaves() {
    let (m, root) = mount();
    m.mkdir("target");
    m.write("target/a.o", b"object");
    m.link("target/a.o", "src/x.o").unwrap();
    m.link("target/a.o", "src/y.o").unwrap();
    m.env.cas.inject_error(
        jjfsd::fake_cas::Rpc::ReadTree,
        core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down"),
    );
    let m = m.restart(root.clone());
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert!(m.list("src").contains(&"lib.rs".to_owned()));
    let overlay = &m.env.overlay;
    let first = overlay.claim_waiting("src", "x.o");
    m.unlink("target/a.o");
    let second = overlay.claim_waiting("src", "y.o");
    assert_eq!((first.len(), second.len()), (1, 1));
    drop(second);
    overlay.restore_waiting(first);
    snap(&m);
    assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
    let m = m.restart(root);
    assert_eq!(m.read("src/x.o"), b"object", "{}", index(&m));
    assert_eq!(origins(&m), ["src/y.o"]);
}

/// The place of a waiting name is taken on a full disk, and what took it is
/// removed. The old content does not come back in its place.
#[test]
fn a_waiting_name_whose_place_was_taken_does_not_come_back_at_a_start() {
    let (m, root) = restart_with_a_waiting_name();
    m.unlink("target/a.o");
    jjfsd::overlay::fail_lost_dirs(true);
    m.write("src/x.o", b"NEW");
    snap(&m);
    jjfsd::overlay::fail_lost_dirs(false);
    m.unlink("src/x.o");
    let m = m.restart(root);
    snap(&m);
    assert!(m.try_ino("src/x.o").is_err(), "{}", index(&m));
    assert_eq!(origins(&m), ["src/x.o"]);
    assert_eq!(bytes_set_aside(&m), [b"object".to_vec()]);
}
