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

//! Ignored files survive a restart of jjfsd: they show again at their paths
//! with their bytes, and are still not dirty. Bytes that cannot come back (the
//! path is tracked now, or nothing records them) are moved to a `lost-`
//! directory, never deleted.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use jjfsd::control::ControlHandler as _;
use write_support_dirs::Mount;

/// The files moved to `lost-` directories, with their bytes. The `manifest`
/// and `origins` files that a restart moves along with the staging files
/// describe those files; they hold no bytes of their own and are left out.
fn lost_files(m: &Mount) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &std::path::Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push((
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    std::fs::read(&path).unwrap(),
                ));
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
    out.retain(|(name, _)| name != jjfsd::manifest::MANIFEST && name != jjfsd::manifest::ORIGINS);
    out
}

/// A mount on a tree whose committed `.gitignore` ignores build outputs and
/// `*.env`, with some made; and that tree.
fn with_build_outputs() -> (Mount, jjfsd::cas::TreeId) {
    let (cas, root) = write_support_dirs::fixture_with_rules("target/\n*.env\n");
    let m = Mount::new(cas, root.clone());
    m.mkdir("target");
    m.mkdir("target/debug");
    m.write("target/debug/app.o", b"object code");
    m.write("target/top.o", b"top");
    m.symlink("target/latest", "debug");
    m.write("src/local.env", b"SECRET=1");
    (m, root)
}

#[test]
fn ignored_files_are_served_again_after_a_restart() {
    let (m, root) = with_build_outputs();
    let mut m = m.restart(root);

    assert_eq!(m.read("target/debug/app.o"), b"object code");
    assert_eq!(m.read("target/top.o"), b"top");
    assert_eq!(m.read("src/local.env"), b"SECRET=1");
    assert_eq!(m.list("target"), ["debug", "latest", "top.o"]);
    assert_eq!(m.list("src"), ["deep", "lib.rs", "local.env", "main.rs"]);
    assert!(m.list("").contains(&"target".to_owned()));
    // And they are still not dirty.
    assert_eq!(m.env.overlay.current_generation(), 0);
    assert_eq!(m.env.drain_signals(), 0);
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
}

#[test]
fn a_restored_file_is_writable_and_stays_out_of_snapshots() {
    let (m, root) = with_build_outputs();
    let mut m = m.restart(root);
    m.write("target/top.o", b"rewritten");
    assert_eq!(m.read("target/top.o"), b"rewritten");
    m.write("target/new.o", b"created after the restart");
    assert_eq!(m.env.drain_signals(), 0);
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
}

#[test]
fn renames_and_removals_are_remembered() {
    let (m, root) = with_build_outputs();
    m.rename("target/top.o", "target/moved.o");
    m.unlink("target/debug/app.o");
    let m = m.restart(root);
    assert_eq!(m.list("target"), ["debug", "latest", "moved.o"]);
    assert_eq!(m.read("target/moved.o"), b"top");
    assert!(m.list("target/debug").is_empty());
}

#[test]
fn an_entry_that_became_visible_is_not_brought_back_as_ignored() {
    let (m, root) = with_build_outputs();
    m.rename("target/top.o", "top.o");
    let m = m.restart(root);
    assert!(!m.list("").contains(&"top.o".to_owned()));
}

#[test]
fn a_file_the_tree_tracks_now_shows_its_own_bytes_as_a_modification() {
    // As at a checkout: the on-disk bytes win and are a visible change.
    let (m, _root) = with_build_outputs();
    let cas = m.env.cas.clone();
    let tracked = cas.insert_tree(vec![
        write_support_dirs::file("a.txt", cas.insert_file(b"alpha")),
        write_support_dirs::tree("src", {
            cas.insert_tree(vec![write_support_dirs::file(
                "local.env",
                cas.insert_file(b"committed env"),
            )])
        }),
    ]);
    let m = m.restart(tracked);
    assert_eq!(m.read("src/local.env"), b"SECRET=1");
    let entries = m.handler().snapshot().unwrap().entries;
    assert!(
        entries.contains(&write_support_control::entry::file(
            "src/local.env",
            m.env.cas.insert_file(b"SECRET=1")
        )),
        "{entries:?}"
    );
    assert!(!lost_files(&m).iter().any(|(_, bytes)| bytes == b"SECRET=1"));
}

#[test]
fn two_restarts_in_a_row_keep_the_files() {
    let (m, root) = with_build_outputs();
    let m = m.restart(root.clone()).restart(root);
    assert_eq!(m.read("target/debug/app.o"), b"object code");
    assert_eq!(m.read("src/local.env"), b"SECRET=1");
}

#[test]
fn a_file_with_no_record_is_moved_to_lost() {
    let m = Mount::fixture();
    let data = m.env.state_dir.path().join("overlay");
    std::fs::create_dir_all(data.join("data")).unwrap();
    std::fs::write(data.join("data").join("stray"), b"unrecorded").unwrap();
    let root = m.env.overlay.root_tree_id();
    let m = m.restart(root);
    assert!(
        lost_files(&m)
            .iter()
            .any(|(_, bytes)| bytes == b"unrecorded"),
        "{:?}",
        lost_files(&m)
    );
}

fn snapshot_paths(m: &Mount) -> Vec<String> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.repo_path)
        .collect()
}

/// The fixture tree with `src` named `src_name`, a committed `.gitignore` of
/// `rules` and `extra` root entries.
fn tree_with(
    cas: &jjfsd::fake_cas::FakeCas,
    rules: &str,
    src_name: Option<&str>,
    extra: Vec<jjfsd::cas::TreeEntry>,
) -> jjfsd::cas::TreeId {
    use write_support_dirs::file;
    let mut entries = vec![
        file(".gitignore", cas.insert_file(rules.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
    ];
    if let Some(name) = src_name {
        let src = cas.insert_tree(vec![file("lib.rs", cas.insert_file(b"lib"))]);
        entries.push(write_support_dirs::tree(name, src));
    }
    entries.extend(extra);
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    cas.insert_tree(entries)
}

fn mount_on(rules: &str) -> (Mount, jjfsd::cas::TreeId) {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let root = tree_with(&cas, rules, Some("src"), vec![]);
    (Mount::new(cas, root.clone()), root)
}

#[test]
fn an_empty_ignored_file_survives_a_restart() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.lock\n");
    let (ino, fh) = m.open_write("build.lock");
    m.fs.release(write_support::owner(), ino, fh).unwrap();
    let m = m.restart(root);
    assert!(m.list("").contains(&"build.lock".to_owned()));
    assert_eq!(m.read("build.lock"), b"");
}

#[test]
fn ignored_files_under_a_renamed_tracked_directory_come_back_at_the_new_path() {
    let (m, _root) = mount_on("*.env\n");
    m.write("src/local.env", b"SECRET");
    m.rename("src", "src2");
    assert_eq!(m.read("src2/local.env"), b"SECRET");
    let committed = tree_with(&m.env.cas, "*.env\n", Some("src2"), vec![]);
    let m = m.restart(committed);
    assert_eq!(m.read("src2/local.env"), b"SECRET");
    assert!(!m.list("src2").is_empty());
}

#[test]
fn a_restart_onto_rules_that_no_longer_ignore_shows_the_file_to_snapshots() {
    let (m, _root) = mount_on("*.env\n");
    m.write("src/local.env", b"SECRET");
    let committed = tree_with(&m.env.cas, "# nothing\n", Some("src"), vec![]);
    let m = m.restart(committed);
    assert!(m.list("src").contains(&"local.env".to_owned()));
    assert!(snapshot_paths(&m).contains(&"src/local.env".to_owned()));
}

#[test]
fn rules_changed_after_a_restart_reach_entries_nobody_looked_up() {
    let (m, root) = mount_on("target/\n");
    m.mkdir("target");
    m.write("target/a.o", b"obj");
    let m = m.restart(root);
    let _ = m.ino("target");
    m.write(".gitignore", b"# nothing\n");
    // The very first snapshot must have it: a commit made now omits nothing.
    assert!(snapshot_paths(&m).contains(&"target/a.o".to_owned()));
}

/// Owner decision: a checkout that removes a tracked directory still holding
/// ignored files keeps the directory, visible at its path, with those files,
/// as stock jj does; nothing is set aside.
fn checkout_without_src(m: &Mount) -> jjfsd::cas::TreeId {
    let without_src = tree_with(&m.env.cas, "*.env\n", None, vec![]);
    let generation = m.env.overlay.current_generation();
    m.handler()
        .checkout(&without_src, Some(generation))
        .unwrap();
    without_src
}

#[test]
fn a_checkout_that_removes_the_parent_of_a_restored_entry_keeps_the_directory_visible() {
    let (m, root) = mount_on("*.env\n");
    m.write("src/local.env", b"SECRET");
    let m = m.restart(root);
    let without_src = checkout_without_src(&m);
    assert!(m.list("").contains(&"src".to_owned()));
    assert_eq!(m.read("src/local.env"), b"SECRET");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
    let m = m.restart(without_src);
    assert_eq!(m.read("src/local.env"), b"SECRET");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

#[test]
fn the_same_when_the_directory_was_listed_before_the_checkout() {
    let (m, root) = mount_on("*.env\n");
    m.write("src/local.env", b"SECRET");
    let m = m.restart(root);
    let _ = m.list("src");
    let without_src = checkout_without_src(&m);
    assert!(m.list("").contains(&"src".to_owned()));
    assert_eq!(m.read("src/local.env"), b"SECRET");
    let m = m.restart(without_src);
    assert_eq!(m.read("src/local.env"), b"SECRET");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

#[test]
fn ignored_build_output_in_a_tracked_directory_survives_a_checkout_and_a_restart() {
    let (m, _root) = mount_on("*.o\n");
    m.write("src/y.o", b"object");
    let generation = snapshot_paths_gen(&m);
    let committed = tree_with(&m.env.cas, "*.o\n", None, vec![]);
    m.handler().checkout(&committed, Some(generation)).unwrap();
    assert_eq!(m.read("src/y.o"), b"object");
    let m = m.restart(committed);
    assert_eq!(m.read("src/y.o"), b"object");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

fn snapshot_paths_gen(m: &Mount) -> u64 {
    m.handler().snapshot().unwrap().snapshot_gen
}

#[test]
fn a_kept_directory_record_survives_a_compaction() {
    let (m, _root) = mount_on("*.o\nbuild/\n");
    m.mkdir("build");
    m.write("build/x.o", b"object");
    m.write(".gitignore", b"*.o\n");
    snapshot_paths(&m);
    m.write("keep.o", b"k");
    for _ in 0..150 {
        m.rename("keep.o", "keep2.o");
        m.rename("keep2.o", "keep.o");
    }
    snapshot_paths(&m);
    let committed = tree_with(&m.env.cas, "*.o\n", Some("src"), vec![]);
    let m = m.restart(committed);
    assert_eq!(m.read("build/x.o"), b"object");
    assert_eq!(m.read("keep.o"), b"k");
    // The edited `.gitignore` was dirty and goes to `lost-`; nothing else
    // does.
    let lost = lost_files(&m);
    assert!(lost.iter().all(|(_, bytes)| bytes == b"*.o\n"), "{lost:?}");
}

/// A guard for a future change of the snapshot's clean shortcut, not red
/// today: overlay churn takes no generation, but every rename queues its
/// inode as an orphan, which keeps the next snapshot off the shortcut, so it
/// compacts. A shortcut that skipped the compaction after such churn would
/// let the index grow without bound.
#[test]
fn clean_snapshots_do_not_starve_the_compaction() {
    let (m, _root) = mount_on("*.env\n");
    m.write("keep.env", b"k");
    snapshot_paths(&m);
    for _ in 0..150 {
        m.rename("keep.env", "keep2.env");
        m.rename("keep2.env", "keep.env");
    }
    snapshot_paths(&m);
    snapshot_paths(&m);
    let index = std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap();
    assert!(
        index.lines().count() < 100,
        "{} lines",
        index.lines().count()
    );
}

#[test]
fn a_directory_renamed_before_its_children_were_looked_up_keeps_them() {
    let (m, root) = mount_on("build*/\n");
    m.mkdir("build");
    m.write("build/a.o", b"obj");
    let m = m.restart(root.clone());
    m.rename("build", "build2");
    assert!(snapshot_paths(&m).is_empty() || !snapshot_paths(&m).iter().any(|p| p == "build"));
    let m = m.restart(root);
    assert_eq!(m.list("build2"), ["a.o"]);
    assert!(!m.list("").contains(&"build".to_owned()));
}

#[test]
fn removing_and_remaking_a_restored_directory_reports_nothing() {
    let (m, root) = mount_on("target/\n");
    m.mkdir("target");
    m.write("target/a.o", b"obj");
    let m = m.restart(root);
    m.unlink("target/a.o");
    m.rmdir("target").unwrap();
    m.mkdir("target");
    m.write("target/b.o", b"obj2");
    let paths = snapshot_paths(&m);
    assert!(!paths.iter().any(|p| p.starts_with("target")), "{paths:?}");
}

#[test]
fn saving_a_restored_file_by_temp_and_rename_keeps_it_ignored() {
    let (m, root) = mount_on("*.env\n");
    m.write("src/local.env", b"SECRET=1");
    let m = m.restart(root);
    m.write("src/local.env.new.env", b"SECRET=2");
    m.rename("src/local.env.new.env", "src/local.env");
    let paths = snapshot_paths(&m);
    assert!(!paths.iter().any(|p| p.contains("local.env")), "{paths:?}");
    assert_eq!(m.read("src/local.env"), b"SECRET=2");
}

#[test]
fn the_executable_bit_of_an_ignored_file_survives_a_restart() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.sh\n");
    m.write("run.sh", b"#!/bin/sh\n");
    let ino = m.ino("run.sh");
    let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
        perm: Some(0o755),
        ..Default::default()
    };
    m.fs.setattr(write_support::owner(), ino, None, changes)
        .unwrap();
    let m = m.restart(root);
    let ino = m.ino("run.sh");
    let attr = m.fs.getattr(write_support::owner(), ino, None).unwrap();
    assert_eq!(attr.perm & 0o111, 0o111);
}

#[test]
fn the_index_is_rewritten_when_most_of_it_is_dead() {
    let (m, _root) = mount_on("*.o\n");
    for round in 0..40 {
        for i in 0..4 {
            m.write(&format!("x{round}-{i}.o"), b"o");
        }
        for i in 0..4 {
            m.unlink(&format!("x{round}-{i}.o"));
        }
    }
    snapshot_paths(&m);
    let index = std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap();
    assert!(
        index.lines().count() < 100,
        "{} lines",
        index.lines().count()
    );
}

#[test]
fn a_tracked_directory_renamed_before_it_is_listed_keeps_its_ignored_files() {
    let (m, root) = mount_on("*.env\n");
    m.write("src/local.env", b"SECRET");
    let m = m.restart(root);
    m.rename("src", "src2");
    assert!(m.list("src2").contains(&"local.env".to_owned()));
    assert_eq!(m.read("src2/local.env"), b"SECRET");
    snapshot_paths(&m);
    let committed = tree_with(&m.env.cas, "*.env\n", Some("src2"), vec![]);
    let m = m.restart(committed);
    assert_eq!(m.read("src2/local.env"), b"SECRET");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

#[test]
fn a_renamed_tracked_directory_with_an_ignored_directory_keeps_it_across_restarts() {
    let (m, root) = mount_on("out/\n");
    m.mkdir("src/out");
    m.write("src/out/x.o", b"obj");
    let m = m.restart(root);
    m.rename("src", "lib");
    assert_eq!(m.read("lib/out/x.o"), b"obj");
    snapshot_paths(&m);
    let committed = tree_with(&m.env.cas, "out/\n", Some("lib"), vec![]);
    let m = m.restart(committed);
    assert_eq!(m.read("lib/out/x.o"), b"obj");
}

#[test]
fn a_changed_rule_reaches_a_deep_restored_file_in_the_first_snapshot() {
    let (m, root) = mount_on("target/\n");
    m.mkdir("target");
    m.mkdir("target/debug");
    m.write("target/debug/x.o", b"obj");
    let m = m.restart(root);
    let _ = m.ino("target");
    m.write(".gitignore", b"# nothing\n");
    assert!(snapshot_paths(&m).contains(&"target/debug/x.o".to_owned()));
}

#[test]
fn a_restored_directory_renamed_to_a_visible_name_is_in_the_first_snapshot() {
    let (m, root) = mount_on("target/\n");
    m.mkdir("target");
    m.mkdir("target/debug");
    m.write("target/debug/x.o", b"obj");
    let m = m.restart(root);
    m.rename("target", "kept");
    assert!(snapshot_paths(&m).contains(&"kept/debug/x.o".to_owned()));
}

/// A mount after a restart, with enough index lines that a compaction runs.
fn restarted_with_a_long_index(rules: &str) -> (Mount, jjfsd::cas::TreeId) {
    let (m, root) = mount_on(rules);
    m.write("src/local.env", b"SECRET");
    m.write("keep.env", b"k");
    let m = m.restart(root.clone());
    for _ in 0..150 {
        m.rename("keep.env", "keep2.env");
        m.rename("keep2.env", "keep.env");
    }
    (m, root)
}

#[test]
fn a_compaction_in_the_middle_of_restoring_a_directory_loses_nothing() {
    let (m, root) = restarted_with_a_long_index("*.env\n");
    let overlay = m.env.overlay.clone();
    let seen = overlay.clone();
    overlay.set_test_hook(Some(std::sync::Arc::new(move |point| {
        if point == "restore:taken" {
            seen.compact_index();
        }
    })));
    assert!(m.list("src").contains(&"local.env".to_owned()));
    overlay.set_test_hook(None);
    drop(overlay);
    let m = m.restart(root);
    assert_eq!(m.read("src/local.env"), b"SECRET");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

#[test]
fn a_compaction_in_the_middle_of_a_directory_rename_loses_nothing() {
    let (m, root) = restarted_with_a_long_index("*.env\n");
    let overlay = m.env.overlay.clone();
    let seen = overlay.clone();
    overlay.set_test_hook(Some(std::sync::Arc::new(move |point| {
        if point == "rename:moved" {
            seen.compact_index();
        }
    })));
    m.rename("src", "src2");
    overlay.set_test_hook(None);
    drop(overlay);
    snapshot_paths(&m);
    let committed = tree_with(&m.env.cas, "*.env\n", Some("src2"), vec![]);
    let _ = root;
    let m = m.restart(committed);
    assert_eq!(m.read("src2/local.env"), b"SECRET");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

/// The overlay index as text.
fn index_text(m: &Mount) -> String {
    std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap()
}

/// Whether the overlay index holds a record at exactly `path`: its last line
/// naming the path is a `set`.
fn record_is_live(m: &Mount, path: &str) -> bool {
    index_text(m)
        .lines()
        .rfind(|line| line.split('\t').nth(1) == Some(path))
        .is_some_and(|line| line.starts_with("set\t"))
}

/// A file that a rule edit stops ignoring is promoted by the next snapshot,
/// which only reports it: until a checkout retires it, its record stays in the
/// index. A restart before that, onto a tree that lacks the file, still finds
/// it where it was: its bytes are nowhere else.
#[test]
fn a_promoted_ignored_file_survives_a_restart_before_its_checkout() {
    let (m, root) = mount_on("*.o\n");
    m.write("x.o", b"weeks of local state");
    let m = m.restart(root);
    m.write(".gitignore", b"out*/\n");
    m.handler().snapshot().unwrap();
    // The rule edit landed, the promoted file did not: the tree has the new
    // rules and no `x.o`.
    let landed = tree_with(&m.env.cas, "out*/\n", Some("src"), vec![]);
    let m = m.restart(landed);
    assert_eq!(m.read("x.o"), b"weeks of local state");
    assert!(
        lost_files(&m)
            .iter()
            .all(|(_, bytes)| bytes != b"weeks of local state"),
        "set aside: {:?}",
        lost_files(&m)
    );
}

/// A symlink is promoted like a file, and keeps its record the same way: a
/// restart before the checkout that retires it, onto a tree that lacks the
/// link, still finds it where it was, with its target.
#[test]
fn a_promoted_ignored_symlink_survives_a_restart_before_its_checkout() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.link\n");
    m.symlink("local.link", "elsewhere/target");
    let m = m.restart(root);
    m.write(".gitignore", b"out*/\n");
    m.handler().snapshot().unwrap();
    // The rule edit landed, the promoted link did not.
    let landed = tree_with(&m.env.cas, "out*/\n", Some("src"), vec![]);
    let m = m.restart(landed);
    assert_eq!(
        m.fs.readlink(write_support::owner(), m.ino("local.link"))
            .unwrap(),
        "elsewhere/target"
    );
}

/// The record a promoted symlink keeps goes when the user removes the link:
/// a restart does not bring it back.
#[test]
fn a_promoted_symlink_the_user_removed_does_not_come_back_after_a_restart() {
    let (m, root) = mount_on("*.link\n");
    m.symlink("local.link", "elsewhere/target");
    m.write(".gitignore", b"out*/\n");
    m.handler().snapshot().unwrap();
    m.unlink("local.link");
    assert!(!record_is_live(&m, "local.link"), "{:?}", index_text(&m));
    let m = m.restart(root);
    assert!(m.try_ino("local.link").is_err());
}

/// A tree with the committed rules, the symlinks `links` (all with the target
/// `elsewhere/target`) and the root entries `extra`.
fn tree_with_links(
    m: &Mount,
    links: &[&str],
    extra: Vec<jjfsd::cas::TreeEntry>,
) -> jjfsd::cas::TreeId {
    let cas = &m.env.cas;
    let mut entries: Vec<_> = links
        .iter()
        .map(|name| write_support_dirs::symlink(name, cas.insert_symlink("elsewhere/target")))
        .collect();
    entries.extend(extra);
    tree_with(cas, "out*/\n", Some("src"), entries)
}

/// Promotes the link `path` (made while `*.link` was ignored) with a rule edit
/// and snapshots it; returns the snapshot's generation.
fn promote_link(m: &Mount, path: &str) -> u64 {
    m.symlink(path, "elsewhere/target");
    m.write(".gitignore", b"out*/\n");
    m.handler().snapshot().unwrap().snapshot_gen
}

/// Once the checkout that covers the promotion lands, the kept record goes:
/// the tree has the link, and a restart must not set it aside as a stray one.
#[test]
fn a_promoted_symlink_loses_its_record_when_the_checkout_lands() {
    let (m, _root) = mount_on("*.link\n");
    let generation = promote_link(&m, "local.link");
    assert!(record_is_live(&m, "local.link"), "kept until then");
    let landed = tree_with_links(&m, &["local.link"], vec![]);
    m.handler().checkout(&landed, Some(generation)).unwrap();
    assert!(!record_is_live(&m, "local.link"), "{:?}", index_text(&m));
    let m = m.restart(landed);
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
    assert!(snapshot_paths(&m).is_empty());
}

/// The same, then the workspace moves to a tree without the link while jjfsd
/// is down: the link is gone, it does not come back from the index.
#[test]
fn a_promoted_symlink_does_not_come_back_on_a_tree_without_it_after_its_checkout() {
    let (m, _root) = mount_on("*.link\n");
    let generation = promote_link(&m, "local.link");
    let landed = tree_with_links(&m, &["local.link"], vec![]);
    m.handler().checkout(&landed, Some(generation)).unwrap();
    let without = tree_with_links(&m, &[], vec![]);
    let m = m.restart(without);
    assert!(m.try_ino("local.link").is_err());
    assert!(snapshot_paths(&m).is_empty());
}

/// A checkout that covers the promotion but has no such link removes it: the
/// kept record goes with it.
#[test]
fn a_promoted_symlink_a_checkout_removed_does_not_come_back() {
    let (m, _root) = mount_on("*.link\n");
    let generation = promote_link(&m, "local.link");
    let without = tree_with_links(&m, &[], vec![]);
    m.handler().checkout(&without, Some(generation)).unwrap();
    assert!(m.try_ino("local.link").is_err(), "the checkout removes it");
    assert!(!record_is_live(&m, "local.link"), "{:?}", index_text(&m));
    let m = m.restart(without);
    assert!(m.try_ino("local.link").is_err());
    assert!(snapshot_paths(&m).is_empty());
}

/// A checkout of an earlier snapshot does not cover the promotion: the record
/// stays, so a restart still finds the link.
#[test]
fn a_checkout_that_does_not_cover_the_promotion_keeps_the_record() {
    let (m, _root) = mount_on("*.link\n");
    let generation = promote_link(&m, "local.link");
    let earlier = tree_with_links(&m, &[], vec![]);
    m.handler()
        .checkout(&earlier, Some(generation.saturating_sub(1)))
        .unwrap();
    assert!(record_is_live(&m, "local.link"), "{:?}", index_text(&m));
}

/// The user renames a promoted link before its snapshot lands: after the
/// checkout and a restart the old name does not come back.
#[test]
fn a_promoted_symlink_renamed_before_its_snapshot_does_not_come_back_at_its_old_name() {
    let (m, _root) = mount_on("*.link\n");
    m.symlink("local.link", "elsewhere/target");
    m.write(".gitignore", b"out*/\n");
    m.rename("local.link", "moved.link");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let landed = tree_with_links(&m, &["moved.link"], vec![]);
    m.handler().checkout(&landed, Some(generation)).unwrap();
    let m = m.restart(landed);
    let names = m.list("");
    assert!(!names.contains(&"local.link".to_owned()), "{names:?}");
    assert!(snapshot_paths(&m).is_empty());
}

/// A rename after the promotion's snapshot: the record at the old name goes
/// with the checkout, and the old name does not come back.
#[test]
fn a_promoted_symlink_renamed_after_its_snapshot_does_not_come_back_at_its_old_name() {
    let (m, _root) = mount_on("*.link\n");
    promote_link(&m, "local.link");
    m.rename("local.link", "moved.link");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let landed = tree_with_links(&m, &["moved.link"], vec![]);
    m.handler().checkout(&landed, Some(generation)).unwrap();
    let m = m.restart(landed);
    let names = m.list("");
    assert!(!names.contains(&"local.link".to_owned()), "{names:?}");
    assert!(snapshot_paths(&m).is_empty());
}

/// Ordinary order: the checkout lands right after the promotion's snapshot,
/// and the link is renamed afterwards.
#[test]
fn a_promoted_symlink_renamed_after_its_checkout_does_not_come_back_at_its_old_name() {
    let (m, _root) = mount_on("*.link\n");
    let generation = promote_link(&m, "local.link");
    let landed = tree_with_links(&m, &["local.link"], vec![]);
    m.handler().checkout(&landed, Some(generation)).unwrap();
    m.rename("local.link", "moved.link");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let renamed = tree_with_links(&m, &["moved.link"], vec![]);
    m.handler().checkout(&renamed, Some(generation)).unwrap();
    let m = m.restart(renamed);
    let names = m.list("");
    assert!(!names.contains(&"local.link".to_owned()), "{names:?}");
    assert!(snapshot_paths(&m).is_empty());
}

/// The directory of a promoted link is renamed and the link removed: the kept
/// record moved with the directory, so the removal finds it, and the link does
/// not come back.
#[test]
fn a_removed_promoted_symlink_in_a_renamed_directory_stays_removed() {
    let (m, _root) = mount_on("*.link\n");
    m.mkdir("d");
    m.write("d/keep.txt", b"k");
    promote_link(&m, "d/local.link");
    m.rename("d", "e");
    m.unlink("e/local.link");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let cas = &m.env.cas;
    let e = cas.insert_tree(vec![write_support_dirs::file(
        "keep.txt",
        cas.insert_file(b"k"),
    )]);
    let landed = tree_with_links(&m, &[], vec![write_support_dirs::tree("e", e)]);
    m.handler().checkout(&landed, Some(generation)).unwrap();
    let m = m.restart(landed);
    assert_eq!(m.list("e"), ["keep.txt"]);
    assert!(snapshot_paths(&m).is_empty());
}

/// The same, with the link kept in the renamed directory: the checkout that
/// lands the promotion finds the record at the new path, and releases it, so a
/// later tree without the link does not get it back.
#[test]
fn a_promoted_symlink_in_a_renamed_directory_does_not_come_back_after_its_checkout() {
    let (m, _root) = mount_on("*.link\n");
    m.mkdir("d");
    m.write("d/keep.txt", b"k");
    promote_link(&m, "d/local.link");
    m.rename("d", "e");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let cas = &m.env.cas;
    let e = cas.insert_tree(vec![
        write_support_dirs::file("keep.txt", cas.insert_file(b"k")),
        write_support_dirs::symlink("local.link", cas.insert_symlink("elsewhere/target")),
    ]);
    let landed = tree_with_links(&m, &[], vec![write_support_dirs::tree("e", e)]);
    m.handler().checkout(&landed, Some(generation)).unwrap();
    // The workspace then moves to a tree without the link while jjfsd is down.
    let bare_e = cas.insert_tree(vec![write_support_dirs::file(
        "keep.txt",
        cas.insert_file(b"k"),
    )]);
    let without = tree_with_links(&m, &[], vec![write_support_dirs::tree("e", bare_e)]);
    let m = m.restart(without);
    assert_eq!(m.list("e"), ["keep.txt"]);
    assert!(snapshot_paths(&m).is_empty());
}

/// A promoted file that is renamed and edited before its checkout keeps its
/// record at the path the snapshot promoted it at (model seeds 460, 1172,
/// 1489 and others): a restart brings it back there, with its latest bytes.
/// The rename is not remembered, and no byte is lost or set aside.
#[test]
fn a_promoted_file_renamed_before_a_restart_comes_back_at_its_promoted_path() {
    let (m, root) = mount_on("*.o\n");
    m.write("x.o", b"first");
    m.write(".gitignore", b"");
    m.handler().snapshot().unwrap();
    m.rename("x.o", "moved.txt");
    m.write("moved.txt", b"latest");
    let m = m.restart(root);
    assert!(m.try_ino("moved.txt").is_err());
    assert_eq!(m.read("x.o"), b"latest");
    assert!(
        lost_files(&m).iter().all(|(_, bytes)| bytes != b"latest"),
        "set aside: {:?}",
        lost_files(&m)
    );
}

/// A checkout that tracks the path of an ignored file turns the file into a
/// change to a tracked file, and its record stays in the index until the
/// checkout retires it: a restart in between still finds the local bytes where
/// they were, instead of setting them aside and showing the committed ones.
#[test]
fn an_ignored_file_a_checkout_tracks_keeps_its_record_until_a_restart() {
    let (m, _root) = mount_on("*.log\n");
    m.write("debug.log", b"local state");
    let generation = snapshot_paths_gen(&m);
    let tracked = tree_with(
        &m.env.cas,
        "*.log\n",
        Some("src"),
        vec![write_support_dirs::file(
            "debug.log",
            m.env.cas.insert_file(b"committed"),
        )],
    );
    m.handler().checkout(&tracked, Some(generation)).unwrap();
    assert_eq!(m.read("debug.log"), b"local state");
    assert!(
        record_is_live(&m, "debug.log"),
        "index {:?}",
        index_text(&m)
    );
    let m = m.restart(tracked);
    assert_eq!(m.read("debug.log"), b"local state");
    assert!(
        lost_files(&m)
            .iter()
            .all(|(_, bytes)| bytes != b"local state"),
        "set aside: {:?}",
        lost_files(&m)
    );
}

/// Fixed regression (model seed 2207): a directory that no rule ignores any
/// more, whose ignored files all became ordinary changes, must not come back
/// as an ignored directory.
#[test]
fn a_directory_that_stopped_being_ignored_is_not_restored_as_one() {
    let (m, _root) = mount_on("t/\n");
    m.mkdir("t");
    m.write("t/lib.rs", b"mine");
    m.write(".gitignore", b"# nothing\n");
    assert!(snapshot_paths(&m).contains(&"t/lib.rs".to_owned()));
    // The snapshot landed: the tree holds the file that stopped being ignored.
    let committed = tree_with(
        &m.env.cas,
        "# nothing\n",
        Some("src"),
        vec![write_support_dirs::tree(
            "t",
            m.env.cas.insert_tree(vec![write_support_dirs::file(
                "lib.rs",
                m.env.cas.insert_file(b"mine"),
            )]),
        )],
    );
    let m = m.restart(committed);
    assert!(!record_is_live(&m, "t"), "index {:?}", index_text(&m));
}

/// Fixed regression (model seed 12672): an ignored directory renamed to a
/// visible name keeps its record while ignored files are below it; when the
/// last of them stops being ignored, the record must go too.
#[test]
fn a_renamed_ignored_directory_leaves_no_record_once_its_files_are_visible() {
    let (m, _root) = mount_on("t/\n");
    m.mkdir("t");
    m.write("t/lib.rs", b"mine");
    m.rename("t", "src2");
    m.write(".gitignore", b"# nothing\n");
    assert!(snapshot_paths(&m).contains(&"src2/lib.rs".to_owned()));
    // The snapshot landed: the tree holds the file that stopped being ignored.
    let committed = tree_with(
        &m.env.cas,
        "# nothing\n",
        Some("src"),
        vec![write_support_dirs::tree(
            "src2",
            m.env.cas.insert_tree(vec![write_support_dirs::file(
                "lib.rs",
                m.env.cas.insert_file(b"mine"),
            )]),
        )],
    );
    let m = m.restart(committed);
    assert!(!record_is_live(&m, "src2"), "index {:?}", index_text(&m));
}

/// Fixed regression (model seed 16232): a checkout removes an ignored
/// directory that held only a changed file; the directory made at the same
/// path later must not share a record with the removed one.
#[test]
fn a_directory_a_checkout_removed_does_not_take_a_later_one_s_record_with_it() {
    // `t` is an ordinary directory here: a clean file renamed into an ignored
    // directory moves into the overlay now, so the changed file `t` holds is
    // reported because nothing ignores `t` yet.
    let (m, _root) = mount_on("# nothing\n");
    m.mkdir("t");
    m.rename("a.txt", "t/lib.rs");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let bare = tree_with(&m.env.cas, "# nothing\n", None, vec![]);
    m.handler().checkout(&bare, Some(generation)).unwrap();
    assert!(!m.list("").contains(&"t".to_owned()));
    m.mkdir("t");
    m.write("t/y.o", b"object");
    m.write(".gitignore", b"*.o\n");
    snapshot_paths(&m);
    let committed = tree_with(&m.env.cas, "*.o\n", None, vec![]);
    let m = m.restart(committed);
    assert_eq!(m.read("t/y.o"), b"object");
    assert!(lost_files(&m).iter().all(|(_, bytes)| bytes != b"object"));
}

/// A tree with a committed `.gitignore` of `rules` and the directory `dir`
/// holding the committed file `name`.
fn tree_with_dir_file(
    cas: &jjfsd::fake_cas::FakeCas,
    rules: &str,
    dir: &str,
    name: &str,
    bytes: &[u8],
) -> jjfsd::cas::TreeId {
    use write_support_dirs::file;
    let sub = cas.insert_tree(vec![file(name, cas.insert_file(bytes))]);
    let mut entries = vec![
        file(".gitignore", cas.insert_file(rules.as_bytes())),
        write_support_dirs::tree(dir, sub),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    cas.insert_tree(entries)
}

/// Fixed regression (model seeds 1017230 and 3003454): in a tracked directory
/// renamed to an ignored path, an ignored file made at a name the directory's
/// tree has, then unlinked, stays deleted across a restart: by path the file
/// was an overlay entry, so its unlink removes its record although the base
/// tree has the name.
#[test]
fn an_unlinked_ignored_file_at_a_name_its_renamed_directory_tracked_stays_deleted() {
    for snapshots in 0..3 {
        let (m, root) = mount_on("t/\n");
        m.rename("src", "t");
        m.unlink("t/lib.rs");
        m.write("t/lib.rs", b"gone");
        m.unlink("t/lib.rs");
        for _ in 0..snapshots {
            snapshot_paths(&m);
        }
        let index = std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap();
        let m = m.restart(root);
        assert!(
            !m.list("").contains(&"t".to_owned()),
            "after {snapshots} snapshots the deleted t/lib.rs is back; index {index:?}"
        );
        assert_eq!(m.list("src"), ["lib.rs"]);
    }
}

/// The same with a rule on the file's name: `src/y.o` is untracked once its
/// directory was renamed from `u`.
#[test]
fn an_unlinked_output_at_a_name_its_renamed_directory_tracked_stays_deleted() {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let root = tree_with_dir_file(&cas, "*.o\n", "u", "y.o", b"committed");
    let m = Mount::new(cas, root.clone());
    m.rename("u", "src");
    m.unlink("src/y.o");
    m.write("src/y.o", b"gone");
    m.unlink("src/y.o");
    snapshot_paths(&m);
    let m = m.restart(root);
    assert!(!m.list("").contains(&"src".to_owned()), "{:?}", m.list(""));
    assert_eq!(m.read("u/y.o"), b"committed");
}

/// Fixed regression: the record of such a deleted file must not outlive it
/// and, after a restart onto a commit that adds a file at that path, read as
/// an empty modification of the committed file.
#[test]
fn a_deleted_ignored_file_never_overwrites_a_later_committed_file() {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let root = tree_with_dir_file(&cas, "*.o\n", "u", "y.o", b"committed");
    let m = Mount::new(cas.clone(), root);
    m.rename("u", "src");
    m.unlink("src/y.o");
    m.write("src/y.o", b"deleted bytes");
    m.unlink("src/y.o");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let next = tree_with_dir_file(&cas, "*.o\n", "src", "y.o", b"committed 2");
    m.handler().checkout(&next, Some(generation)).unwrap();
    assert_eq!(m.read("src/y.o"), b"committed 2");
    let m = m.restart(next);
    assert_eq!(m.read("src/y.o"), b"committed 2");
    assert!(snapshot_paths(&m).is_empty(), "{:?}", snapshot_paths(&m));
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

/// A dirty file renamed over an ignored file at a name the renamed tracked
/// directory's tree has: the ignored file is gone, and so is its record.
#[test]
fn a_dirty_file_renamed_over_an_ignored_one_at_a_tracked_name_leaves_no_record() {
    let (m, root) = mount_on("t/\n");
    m.rename("src", "t");
    m.unlink("t/lib.rs");
    m.write("t/lib.rs", b"ignored");
    m.write("new.txt", b"dirty");
    m.rename("new.txt", "t/lib.rs");
    assert_eq!(m.read("t/lib.rs"), b"dirty");
    snapshot_paths(&m);
    let index = std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap();
    let m = m.restart(root);
    // The dirty file is untracked and ignored at t/lib.rs and no snapshot
    // reported it, so the snapshot moved it into the overlay, and it comes
    // back; the ignored file it replaced never does.
    assert_eq!(m.read("t/lib.rs"), b"dirty", "index {index:?}");
    assert!(
        lost_files(&m).iter().all(|(_, bytes)| bytes != b"ignored"),
        "{:?}",
        lost_files(&m)
    );
}

fn exchange(m: &Mount, a: &str, b: &str) {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let root = m.ino("");
    m.fs.rename(
        write_support::owner(),
        root,
        a.as_ref(),
        root,
        b.as_ref(),
        core_vfs_reimpl::types::RenameFlags::EXCHANGE,
    )
    .unwrap();
}

/// `RENAME_EXCHANGE` of two ignored files: each record follows its file, so a
/// restart shows both with the swapped bytes.
#[test]
fn exchanging_two_ignored_files_keeps_both_across_a_restart() {
    let (m, root) = mount_on("*.o\n");
    m.write("a.o", b"A");
    m.write("b.o", b"B");
    exchange(&m, "a.o", "b.o");
    assert_eq!(m.read("a.o"), b"B");
    assert_eq!(m.read("b.o"), b"A");
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"B");
    assert_eq!(m.read("b.o"), b"A");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

/// The same for two ignored directories, and for an ignored directory and an
/// ignored file.
#[test]
fn exchanging_ignored_directories_keeps_their_files_across_a_restart() {
    let (m, root) = mount_on("*.o\n");
    m.mkdir("a.o");
    m.write("a.o/in-a", b"A");
    m.mkdir("b.o");
    m.write("b.o/in-b", b"B");
    m.write("c.o", b"C");
    exchange(&m, "a.o", "b.o");
    exchange(&m, "a.o", "c.o");
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"C");
    assert_eq!(m.read("b.o/in-a"), b"A");
    assert_eq!(m.read("c.o/in-b"), b"B");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

/// Two tracked directories that hold ignored outputs, exchanged: the outputs'
/// records move with their directories, before and after a restart (when
/// they wait for their directory's first hydration).
#[test]
fn exchanging_tracked_directories_keeps_their_ignored_outputs() {
    use write_support_dirs::file;
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let one = cas.insert_tree(vec![file("one.rs", cas.insert_file(b"1"))]);
    let two = cas.insert_tree(vec![file("two.rs", cas.insert_file(b"2"))]);
    let mut entries = vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("p", one.clone()),
        write_support_dirs::tree("q", two.clone()),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let root = cas.insert_tree(entries);
    let m = Mount::new(cas.clone(), root.clone());
    m.write("p/x.o", b"from p");
    m.write("q/x.o", b"from q");
    exchange(&m, "p", "q");
    assert_eq!(m.read("q/x.o"), b"from p");
    // Restarted on the tree a commit of the exchange would make, so the
    // outputs come back where their directories are now.
    let mut entries = vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("p", two),
        write_support_dirs::tree("q", one),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let swapped = cas.insert_tree(entries);
    let m = m.restart(swapped.clone());
    assert_eq!(m.read("p/x.o"), b"from q");
    assert_eq!(m.read("q/x.o"), b"from p");
    // Exchanged again before either directory was read: the pending entries
    // move with them too.
    let m = m.restart(swapped);
    exchange(&m, "p", "q");
    assert_eq!(m.read("p/x.o"), b"from p");
    assert_eq!(m.read("q/x.o"), b"from q");
    let m = m.restart(root);
    assert_eq!(m.read("p/x.o"), b"from p");
    assert_eq!(m.read("q/x.o"), b"from q");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

/// An ignored file unlinked while still open has lost its record: a
/// compaction while it is open must not write it back.
#[test]
fn a_compaction_writes_no_record_for_an_unlinked_open_ignored_file() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.o\n");
    m.env.overlay.set_compaction_slack(0);
    m.write("gone.o", b"gone");
    m.write("keep.o", b"keep");
    let (ino, fh) = m.open_write("gone.o");
    m.unlink("gone.o");
    for _ in 0..10 {
        m.rename("keep.o", "keep2.o");
        m.rename("keep2.o", "keep.o");
    }
    snapshot_paths(&m);
    m.fs.release(write_support::owner(), ino, fh).unwrap();
    let index = std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap();
    let m = m.restart(root);
    assert!(
        !m.list("").contains(&"gone.o".to_owned()),
        "the unlinked gone.o is back; index {index:?}"
    );
    assert_eq!(m.read("keep.o"), b"keep");
}

/// Nor must a change of its mode.
#[test]
fn a_mode_change_writes_no_record_for_an_unlinked_open_ignored_file() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.o\n");
    m.write("gone.o", b"gone");
    let (ino, fh) = m.open_write("gone.o");
    m.unlink("gone.o");
    let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
        perm: Some(0o755),
        ..Default::default()
    };
    m.fs.setattr(write_support::owner(), ino, Some(fh), changes)
        .unwrap();
    m.fs.release(write_support::owner(), ino, fh).unwrap();
    snapshot_paths(&m);
    let index = std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap();
    let m = m.restart(root);
    assert!(
        !m.list("").contains(&"gone.o".to_owned()),
        "the unlinked gone.o is back; index {index:?}"
    );
}

/// Names are UTF-8 (the protocol's paths are): renaming an ignored directory
/// to another name fails with `EINVAL` and leaves it, and its record, as they
/// were.
#[test]
fn renaming_an_ignored_directory_to_a_non_utf8_name_keeps_it() {
    use std::os::unix::ffi::OsStrExt as _;

    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("build/\n");
    m.env.overlay.set_compaction_slack(0);
    m.mkdir("build");
    m.write("build/x", b"X");
    let at = m.ino("");
    let result = m.fs.rename(
        write_support::owner(),
        at,
        "build".as_ref(),
        at,
        std::ffi::OsStr::from_bytes(b"b\xffd"),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    assert!(result.is_err());
    assert_eq!(m.list(""), [".gitignore", "a.txt", "build", "src"]);
    snapshot_paths(&m);
    let m = m.restart(root);
    assert_eq!(m.read("build/x"), b"X");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

/// The index jjfsd leaves when it crashes instead of stopping: an unlinked
/// ignored file must already be out of it, or a crash brings it back.
#[test]
fn an_unlinked_ignored_file_leaves_the_index_at_once() {
    let (m, _root) = mount_on("*.o\n");
    m.write("gone.o", b"gone");
    m.write("keep.o", b"keep");
    m.unlink("gone.o");
    let index_path = m.env.state_dir.path().join("overlay/index");
    let entries = jjfsd::overlay_index::load(&index_path).unwrap();
    assert_eq!(
        entries.keys().collect::<Vec<_>>(),
        ["keep.o"],
        "{:?}",
        std::fs::read_to_string(&index_path)
    );
}

/// The same for a removed empty ignored directory.
#[test]
fn a_removed_ignored_directory_leaves_the_index_at_once() {
    let (m, _root) = mount_on("build/\n");
    m.mkdir("build");
    m.rmdir("build").unwrap();
    let index_path = m.env.state_dir.path().join("overlay/index");
    let entries = jjfsd::overlay_index::load(&index_path).unwrap();
    assert!(
        entries.is_empty(),
        "{:?}",
        std::fs::read_to_string(&index_path)
    );
}

/// Fixed regression (model seed 9023788): a restored file that the rules no
/// longer ignore becomes a normal entry, but it is still not in the tree. A
/// directory's base entries come from its tree only, so the snapshot's report
/// of it is a file, never the deletion of a path the tree lacks. A snapshot
/// reported it, so the path is tracked until the next one, as in stock jj
/// (which reads "tracked" from the last snapshot): when the file is unlinked
/// and made again before that snapshot, whatever a rule says by now, the new
/// file is tracked too and is reported with its bytes.
#[test]
fn a_restored_file_recreated_under_a_rule_before_a_snapshot_stays_tracked() {
    let (m, root) = mount_on("");
    m.write(".gitignore", b"*.o\n");
    m.write("src/y.o", b"restored");
    let m = m.restart(root);
    assert_eq!(m.read("src/y.o"), b"restored");
    assert!(snapshot_paths(&m).contains(&"src/y.o".to_owned()));
    m.write(".gitignore", b"*.o\n");
    snapshot_paths(&m);
    m.unlink("src/y.o");
    m.write("src/y.o", b"ignored now");
    let entries = m.handler().snapshot().unwrap().entries;
    assert_eq!(
        entries,
        vec![
            write_support_control::entry::file(".gitignore", m.env.cas.insert_file(b"*.o\n")),
            write_support_control::entry::file("src/y.o", m.env.cas.insert_file(b"ignored now")),
        ],
        "the file is reported with its bytes, and no deletion"
    );
    assert_eq!(m.read("src/y.o"), b"ignored now");
}

fn attr(m: &Mount, path: &str) -> core_vfs_reimpl::filesystem::FileAttr {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    m.fs.getattr(write_support::owner(), m.ino(path), None)
        .unwrap()
}

fn data_files(m: &Mount) -> usize {
    std::fs::read_dir(m.env.state_dir.path().join("overlay/data"))
        .map_or(0, |entries| entries.count())
}

/// Build tools compare modification times: an ignored file keeps its times
/// across a restart, those its writes gave it and those set explicitly.
#[test]
fn an_ignored_file_keeps_its_times_across_a_restart() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.o\n");
    m.write("written.o", b"written");
    m.write("stamped.o", b"stamped");
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_500_000_000);
    let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
        atime: Some(stamp),
        mtime: Some(stamp),
        ..Default::default()
    };
    m.fs.setattr(write_support::owner(), m.ino("stamped.o"), None, changes)
        .unwrap();
    let written = attr(&m, "written.o");
    assert_eq!(attr(&m, "stamped.o").mtime, stamp);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let m = m.restart(root);
    assert_eq!(attr(&m, "written.o").mtime, written.mtime);
    assert_eq!(attr(&m, "stamped.o").mtime, stamp);
    assert_eq!(attr(&m, "stamped.o").atime, stamp);
}

/// An ignored file keeps its permission bits across a restart, not only the
/// executable bit: a secret made readable by its owner alone stays so.
#[test]
fn an_ignored_file_keeps_its_permission_bits_across_a_restart() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.env\n");
    for (name, perm) in [
        ("owner.env", 0o600),
        ("group.env", 0o640),
        ("tool.env", 0o750),
    ] {
        m.write(name, b"secret");
        let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
            perm: Some(perm),
            ..Default::default()
        };
        m.fs.setattr(write_support::owner(), m.ino(name), None, changes)
            .unwrap();
        assert_eq!(attr(&m, name).perm, perm);
    }
    let m = m.restart(root);
    assert_eq!(attr(&m, "owner.env").perm, 0o600);
    assert_eq!(attr(&m, "group.env").perm, 0o640);
    assert_eq!(attr(&m, "tool.env").perm, 0o750);
}

/// The bytes of an ignored file the user deleted are not kept: its bytes file
/// goes at once, and a restart finds nothing to set aside.
#[test]
fn an_unlinked_ignored_file_leaves_no_bytes_behind() {
    let (m, root) = mount_on("*.o\n");
    m.write("keep.o", b"keep");
    m.write("gone.o", b"gone");
    m.unlink("gone.o");
    assert_eq!(data_files(&m), 1);
    m.write("over.o", b"over");
    m.write("tmp.o", b"new");
    m.rename("tmp.o", "over.o");
    assert_eq!(data_files(&m), 2);
    let m = m.restart(root);
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
    assert_eq!(m.read("keep.o"), b"keep");
    assert_eq!(m.read("over.o"), b"new");
}

/// One unlinked while open keeps its bytes for its handles, and loses them at
/// the last close.
#[test]
fn an_unlinked_open_ignored_file_leaves_no_bytes_behind_once_closed() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.o\n");
    m.write("keep.o", b"keep");
    let (ino, fh) = m.open_write("gone.o");
    m.unlink("gone.o");
    m.fs.write(write_support::owner(), ino, fh, 0, b"still writing")
        .unwrap();
    assert_eq!(
        m.fs.read(write_support::owner(), ino, fh, 0, 64).unwrap(),
        b"still writing"
    );
    m.fs.release(write_support::owner(), ino, fh).unwrap();
    assert_eq!(data_files(&m), 1);
    let m = m.restart(root);
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

// --------------------------------------- dirty entries moved into the overlay

#[test]
fn a_self_ignoring_nested_gitignore_keeps_its_rules_across_a_restart() {
    let (m, root) = mount_on("*.o\n");
    m.mkdir("sub");
    m.write("sub/.gitignore", b"*\n");
    snapshot_paths(&m);
    m.write("sub/x", b"x");
    let p = snapshot_paths(&m);
    assert!(!p.iter().any(|p| p == "sub/x"), "{p:?}");
    let m = m.restart(root);
    assert_eq!(m.read("sub/.gitignore"), b"*\n");
    m.write("sub/y", b"y");
    let p = snapshot_paths(&m);
    assert!(!p.iter().any(|p| p.starts_with("sub/")), "{p:?}");
}

#[test]
fn a_symlink_moved_into_the_overlay_survives_a_restart() {
    let (m, root) = mount_on("*.o\n");
    m.symlink("l.tmp", "target-of-link");
    m.rename("l.tmp", "l.o");
    let p = snapshot_paths(&m);
    assert!(!p.iter().any(|p| p == "l.o"), "{p:?}");
    let m = m.restart(root);
    assert!(m.list("").contains(&"l.o".to_owned()), "{:?}", m.list(""));
}

#[test]
fn writes_through_a_handle_after_a_move_into_the_overlay_survive_a_restart() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.o\n");
    let (ino, fh) = m.open_write("a.tmp");
    m.fs.write(write_support::owner(), ino, fh, 0, b"first")
        .unwrap();
    m.rename("a.tmp", "a.o");
    let p = snapshot_paths(&m);
    assert!(!p.iter().any(|p| p == "a.o"), "{p:?}");
    m.fs.write(write_support::owner(), ino, fh, 5, b"-second")
        .unwrap();
    m.fs.release(write_support::owner(), ino, fh).unwrap();
    assert_eq!(m.read("a.o"), b"first-second");
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"first-second");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

#[test]
fn a_file_moved_into_the_overlay_keeps_its_permission_bits_and_times() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("*.o\n");
    m.write("s.tmp", b"secret");
    let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_400_000_000);
    m.fs.setattr(
        write_support::owner(),
        m.ino("s.tmp"),
        None,
        core_vfs_reimpl::filesystem::SetAttrRequest {
            perm: Some(0o600),
            mtime: Some(stamp),
            ..Default::default()
        },
    )
    .unwrap();
    m.rename("s.tmp", "s.o");
    snapshot_paths(&m);
    assert_eq!(attr(&m, "s.o").perm, 0o600);
    assert_eq!(attr(&m, "s.o").mtime, stamp);
    let m = m.restart(root);
    assert_eq!(attr(&m, "s.o").perm, 0o600);
    assert_eq!(attr(&m, "s.o").mtime, stamp);
    assert_eq!(m.read("s.o"), b"secret");
}

#[test]
fn a_file_moved_into_the_overlay_then_unlinked_stays_gone_after_a_restart() {
    let (m, root) = mount_on("*.o\n");
    m.write("a.tmp", b"aa");
    m.rename("a.tmp", "a.o");
    snapshot_paths(&m);
    m.unlink("a.o");
    let m = m.restart(root);
    assert!(!m.list("").contains(&"a.o".to_owned()));
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

/// Scenario: an untracked directory carries its own `.gitignore` of `*` (as
/// `.pytest_cache`, `.mypy_cache` or a virtualenv do), so stock jj leaves it
/// and everything in it untracked, and jjfsd keeps both files in the overlay.
/// After a restart a listing of the root brings `cache` back as a local
/// directory made from the index, but nothing tells the classifier where its
/// `.gitignore` is until a call reaches `cache` itself. The first snapshot's
/// re-evaluation must not read that unknown rule file as absent: both files
/// would stop being overlay entries and lose their index records, and a
/// second restart would move the bytes to `lost-`. Passing means the files are
/// still served, as ignored files, after both restarts, and nothing was set
/// aside.
#[test]
fn a_restored_directory_with_its_own_gitignore_survives_two_restarts() {
    let (m, root) = mount_on("# nothing\n");
    m.mkdir("cache");
    m.write("cache/.gitignore", b"*\n");
    m.write("cache/data.bin", b"cached");
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
    let m = m.restart(root.clone());
    // Any listing of the root (a shell prompt, `ls`) restores `cache`.
    assert!(m.list("").contains(&"cache".to_owned()));
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
    let m = m.restart(root);
    assert!(lost_files(&m).is_empty(), "set aside: {:?}", lost_files(&m));
    assert!(m.list("").contains(&"cache".to_owned()), "{:?}", m.list(""));
    assert_eq!(m.read("cache/data.bin"), b"cached");
}

/// Scenario: `d` is an ordinary (untracked, not ignored) directory holding
/// only the ignored `d/x.o`. After a restart a listing of the root brings `d`
/// back as a local directory made from the index. A rule change then stops
/// ignoring `x.o`: the first snapshot promotes it (dropping its index record),
/// and must report it, or a commit made now omits it and the next restart
/// moves its bytes to `lost-`. Passing means the first snapshot reports
/// `d/x.o`.
#[test]
fn a_file_promoted_below_an_unregistered_restored_directory_is_reported() {
    let (m, root) = mount_on("*.o\n");
    m.mkdir("d");
    m.write("d/x.o", b"object");
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
    let m = m.restart(root);
    assert!(m.list("").contains(&"d".to_owned()));
    m.write(".gitignore", b"# nothing\n");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"d/x.o".to_owned()), "{paths:?}");
}

/// The permission bits of the directory at `path`.
fn mode_of(m: &Mount, path: &str) -> u16 {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let ino = m.ino(path);
    m.fs.getattr(write_support::owner(), ino, None)
        .unwrap()
        .perm
        & 0o7777
}

/// An ignored directory made private (`mkdir -m 700`) must not come back
/// readable by others.
#[test]
fn an_ignored_directory_keeps_its_mode_over_a_restart() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("secret/\n");
    m.fs.mkdir(
        write_support::owner(),
        core_vfs_reimpl::types::INodeNo::ROOT,
        "secret".as_ref(),
        0o40700,
        0o022,
    )
    .unwrap();
    m.write("secret/key", b"k");
    assert_eq!(mode_of(&m, "secret"), 0o700);
    let m = m.restart(root);
    assert!(m.list("").contains(&"secret".to_owned()));
    assert_eq!(mode_of(&m, "secret"), 0o700);
    assert_eq!(m.read("secret/key"), b"k");
}

#[test]
fn a_chmod_of_an_ignored_directory_survives_a_restart() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, root) = mount_on("cache/\n");
    m.mkdir("cache");
    m.write("cache/x", b"x");
    let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
        perm: Some(0o750),
        ..Default::default()
    };
    m.fs.setattr(write_support::owner(), m.ino("cache"), None, changes)
        .unwrap();
    assert_eq!(mode_of(&m, "cache"), 0o750);
    let m = m.restart(root.clone());
    assert!(m.list("").contains(&"cache".to_owned()));
    assert_eq!(mode_of(&m, "cache"), 0o750);
    // And again, after the index was rewritten and the directory restored a
    // second time.
    let m = m.restart(root);
    assert!(m.list("").contains(&"cache".to_owned()));
    assert_eq!(mode_of(&m, "cache"), 0o750);
}

/// Counting what a stop leaves behind must not change what the files are: an
/// ignored file whose rule an unsnapshotted edit dropped stays an overlay
/// entry, with its record, so after the restart (which has the committed
/// rules back) it is where it was and not set aside.
#[test]
fn counting_the_changes_at_a_stop_keeps_an_ignored_file_whose_rule_was_edited_away() {
    let (m, root) = mount_on("keep.log\n");
    m.write("keep.log", b"log bytes");
    m.write(".gitignore", b"# nothing\n");
    assert!(m.handler().changed_entry_count().unwrap() >= 1);
    let m = m.restart(root);
    assert!(
        m.list("").contains(&"keep.log".to_owned()),
        "{:?}",
        m.list("")
    );
    assert_eq!(m.read("keep.log"), b"log bytes");
    assert!(
        !lost_files(&m)
            .iter()
            .any(|(_, bytes)| bytes == b"log bytes"),
        "{:?}",
        lost_files(&m)
    );
}

/// A clean tracked file renamed to an ignored name (`mv a.txt a.bak`) moves
/// into the overlay with its bytes: after a snapshot and a restart it is
/// still there, ignored, and the deletion of `a.txt` was what the snapshot
/// reported.
#[test]
fn a_clean_tracked_file_renamed_to_an_ignored_name_survives_a_restart() {
    let (m, root) = mount_on("*.bak\n");
    m.rename("a.txt", "a.bak");
    assert_eq!(snapshot_paths(&m), ["a.txt"]);
    let m = m.restart(root);
    assert!(m.list("").contains(&"a.bak".to_owned()), "{:?}", m.list(""));
    assert_eq!(m.read("a.bak"), b"alpha");
    assert!(lost_files(&m).is_empty(), "set aside: {:?}", lost_files(&m));
}

/// An edited tracked file renamed to an ignored name: the unsaved bytes land
/// in the overlay, never dropped, and come back after a restart.
#[test]
fn an_edited_tracked_file_renamed_to_an_ignored_name_keeps_its_bytes_over_a_restart() {
    let (m, root) = mount_on("*.bak\n");
    m.write("a.txt", b"edited, unsaved");
    m.rename("a.txt", "a.bak");
    assert_eq!(snapshot_paths(&m), ["a.txt"]);
    assert_eq!(m.read("a.bak"), b"edited, unsaved");
    let m = m.restart(root);
    assert_eq!(m.read("a.bak"), b"edited, unsaved");
    assert!(lost_files(&m).is_empty(), "set aside: {:?}", lost_files(&m));
}

fn index_path(m: &Mount) -> std::path::PathBuf {
    m.env.state_dir.path().join("overlay/index")
}

/// A start needs no room for a second copy of the index: on a full disk, where
/// the rewrite fails, jjfsd starts and serves the ignored files from the index
/// it has.
#[test]
fn jjfsd_starts_on_a_full_disk_and_serves_the_ignored_files() {
    let (m, root) = with_build_outputs();
    jjfsd::overlay_index::fill_disk_for_rewrites(true);
    let m = m.restart(root);
    jjfsd::overlay_index::fill_disk_for_rewrites(false);
    assert_eq!(m.read("target/debug/app.o"), b"object code");
    assert_eq!(m.read("target/top.o"), b"top");
    assert!(lost_files(&m).is_empty(), "set aside: {:?}", lost_files(&m));
}

/// Where the index has to be rewritten (a line that names nothing) and cannot
/// be, jjfsd starts anyway with the index it has, which drops the same line
/// at every start.
#[test]
fn jjfsd_starts_on_a_full_disk_when_the_index_has_a_stale_line() {
    let (m, root) = with_build_outputs();
    let stale = format!(
        "{}set\tghost.env\tf\t999-0\t644\n",
        std::fs::read_to_string(index_path(&m)).unwrap()
    );
    let path = index_path(&m);
    let m = m.restart(root.clone());
    std::fs::write(&path, stale).unwrap();
    jjfsd::overlay_index::fill_disk_for_rewrites(true);
    let m = m.restart(root.clone());
    jjfsd::overlay_index::fill_disk_for_rewrites(false);
    assert_eq!(m.read("target/top.o"), b"top");
    assert!(m.try_ino("ghost.env").is_err());
    let m = m.restart(root);
    assert_eq!(m.read("target/top.o"), b"top");
    assert!(m.try_ino("ghost.env").is_err());
}

/// The fragment of a line that a short write left at the end of the index
/// must not have the next line joined to it, also when the index cannot be
/// rewritten at the start.
#[test]
fn a_torn_last_line_is_not_joined_to_the_next_line_after_a_start_on_a_full_disk() {
    let (m, root) = with_build_outputs();
    let path = index_path(&m);
    let m = m.restart(root.clone());
    let mut text = std::fs::read_to_string(&path).unwrap();
    text.push_str("del\ttarget/to");
    std::fs::write(&path, text).unwrap();
    jjfsd::overlay_index::fill_disk_for_rewrites(true);
    let m = m.restart(root.clone());
    jjfsd::overlay_index::fill_disk_for_rewrites(false);
    assert_eq!(m.read("target/top.o"), b"top");
    m.write("target/later.o", b"later");
    let m = m.restart(root);
    assert_eq!(m.read("target/top.o"), b"top");
    assert_eq!(m.read("target/later.o"), b"later");
}

/// A start with nothing to drop leaves the index file as it is.
#[test]
fn a_start_with_nothing_to_drop_does_not_rewrite_the_index() {
    let (m, root) = with_build_outputs();
    let path = index_path(&m);
    let before = std::fs::read(&path).unwrap();
    let _m = m.restart(root);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// A recorded file whose path the restart's tree tracks shows its local bytes
/// as a change; its record stays, so a second restart before any snapshot
/// shows them again.
#[test]
fn an_ignored_file_whose_path_the_restart_tree_tracks_survives_a_second_restart() {
    let rules = "*.o\n";
    let (cas, root) = write_support_dirs::fixture_with_rules(rules);
    let m = Mount::new(cas.clone(), root);
    m.write("x.o", b"local bytes");
    let tracked = cas.insert_tree(vec![
        write_support_dirs::file(".gitignore", cas.insert_file(rules.as_bytes())),
        write_support_dirs::file("x.o", cas.insert_file(b"committed")),
    ]);
    let m = m.restart(tracked.clone());
    assert_eq!(m.read("x.o"), b"local bytes");
    let m = m.restart(tracked);
    assert_eq!(m.read("x.o"), b"local bytes");
    assert!(lost_files(&m).is_empty(), "set aside: {:?}", lost_files(&m));
}

/// The record that stayed for a file shown as a change to a tracked file goes
/// when the file does: the index does not keep naming bytes that are deleted.
#[test]
fn the_record_kept_for_a_file_over_a_tracked_path_goes_when_the_file_is_removed() {
    let rules = "*.o\n";
    let (cas, root) = write_support_dirs::fixture_with_rules(rules);
    let m = Mount::new(cas.clone(), root);
    m.write("x.o", b"local bytes");
    let tracked = cas.insert_tree(vec![
        write_support_dirs::file(".gitignore", cas.insert_file(rules.as_bytes())),
        write_support_dirs::file("x.o", cas.insert_file(b"committed")),
    ]);
    let m = m.restart(tracked.clone());
    assert_eq!(m.read("x.o"), b"local bytes");
    let records = || jjfsd::overlay_index::load(&index_path(&m)).unwrap();
    assert!(records().contains_key("x.o"));
    m.unlink("x.o");
    snapshot_paths(&m);
    assert!(!records().contains_key("x.o"), "{:?}", records());
}

#[test]
fn a_promoted_file_removed_after_its_directory_was_renamed_stays_removed() {
    // `d/x.o` is promoted by a rule edit. Before the checkout of that
    // snapshot is applied, `d` is renamed to `e` and `e/x.o` removed.
    // Passing means `e/x.o` stays removed after a restart, and is not
    // reported as a change.
    let (m, _root) = mount_on("*.o\n");
    m.mkdir("d");
    m.write("d/x.o", b"object");
    m.write("d/keep.txt", b"keep");
    m.write(".gitignore", b"");
    snapshot_paths(&m);
    m.rename("d", "e");
    m.unlink("e/x.o");
    let generation = snapshot_paths_gen(&m);
    let e = m.env.cas.insert_tree(vec![write_support_dirs::file(
        "keep.txt",
        m.env.cas.insert_file(b"keep"),
    )]);
    let landed = tree_with(
        &m.env.cas,
        "",
        Some("src"),
        vec![write_support_dirs::tree("e", e)],
    );
    m.handler().checkout(&landed, Some(generation)).unwrap();
    let m = m.restart(landed);
    assert!(
        m.try_ino("e/x.o").is_err(),
        "e/x.o is back: {:?}",
        m.read("e/x.o")
    );
    let paths = snapshot_paths(&m);
    assert!(paths.is_empty(), "{paths:?}");
}

/// A promoted link that is renamed and then removed before its checkout stays
/// removed: the kept record follows the link's inode, so the removal finds it
/// under the new name.
#[test]
fn a_renamed_then_removed_promoted_link_stays_removed_before_checkout() {
    let (m, root) = mount_on("*.link\n");
    promote_link(&m, "local.link");
    m.rename("local.link", "moved.link");
    m.unlink("moved.link");
    let index = index_text(&m);
    let m = m.restart(root);
    assert!(
        m.try_ino("local.link").is_err(),
        "local.link came back; index {index:?}"
    );
    assert!(m.try_ino("moved.link").is_err());
}

/// Two directories that each hold a promoted link are exchanged and both links
/// removed: neither comes back after a restart.
#[test]
fn exchanged_promoted_links_stay_removed_before_checkout() {
    use write_support_dirs::file;
    use write_support_dirs::tree;
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let p = cas.insert_tree(vec![file("one.rs", cas.insert_file(b"1"))]);
    let q = cas.insert_tree(vec![file("two.rs", cas.insert_file(b"2"))]);
    let root = tree_with(
        &cas,
        "*.link\n",
        Some("src"),
        vec![tree("p", p), tree("q", q)],
    );
    let m = Mount::new(cas, root.clone());
    m.symlink("p/x.link", "one");
    m.symlink("q/x.link", "two");
    m.write(".gitignore", b"out*/\n");
    m.handler().snapshot().unwrap();
    exchange(&m, "p", "q");
    m.unlink("p/x.link");
    m.unlink("q/x.link");
    let index = index_text(&m);
    let m = m.restart(root);
    assert!(
        m.try_ino("p/x.link").is_err(),
        "p/x.link came back; index {index:?}"
    );
    assert!(
        m.try_ino("q/x.link").is_err(),
        "q/x.link came back; index {index:?}"
    );
}
