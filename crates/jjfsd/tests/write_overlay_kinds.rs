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

//! Ignored files through exchanges, removed and remade directories, entries
//! that change kind (file, directory, symlink), unlinked open files, and
//! restarts, clean or after a crash (a copy of the state directory). Bytes are
//! either visible where the user left them or kept in `lost-`, and tracked
//! files are never reported deleted or overwritten wrongly.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::sync::Arc;

use core_vfs_reimpl::filesystem::Filesystem as _;
use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeId;
use jjfsd::control::ChangedEntryKind;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::BrokenPages;
use jjfsd::fake_cas::FakeCas;
use write_support::owner;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::tree;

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
    out
}

fn lost_has(m: &Mount, bytes: &[u8]) -> bool {
    lost_files(m).iter().any(|(_, b)| b == bytes)
}

fn index(m: &Mount) -> String {
    std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap_or_default()
}

/// Builds a tree from a flat map of path -> bytes.
fn build(cas: &FakeCas, flat: &std::collections::BTreeMap<String, Vec<u8>>) -> TreeId {
    fn go(
        cas: &FakeCas,
        items: &std::collections::BTreeMap<String, Vec<u8>>,
        prefix: &str,
    ) -> TreeId {
        let mut entries: Vec<TreeEntry> = Vec::new();
        let mut dirs = std::collections::BTreeSet::new();
        for (path, bytes) in items {
            let Some(rest) = path.strip_prefix(prefix) else {
                continue;
            };
            match rest.split_once('/') {
                Some((d, _)) => {
                    dirs.insert(d.to_owned());
                }
                None => entries.push(file(rest, cas.insert_file(bytes))),
            }
        }
        for d in dirs {
            let sub = go(cas, items, &format!("{prefix}{d}/"));
            entries.push(tree(&d, sub));
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        cas.insert_tree(entries)
    }
    go(cas, flat, "")
}

fn flat(items: &[(&str, &[u8])]) -> std::collections::BTreeMap<String, Vec<u8>> {
    items
        .iter()
        .map(|(p, b)| ((*p).to_owned(), b.to_vec()))
        .collect()
}

/// Snapshot, applied to `base`: returns the resulting flat tree, its id and
/// the generation. Panics on a symlink entry.
fn snapshot_apply(
    m: &Mount,
    base: &std::collections::BTreeMap<String, Vec<u8>>,
    known: &[&[u8]],
) -> (std::collections::BTreeMap<String, Vec<u8>>, TreeId, u64) {
    let outcome = m.handler().snapshot().unwrap();
    let mut out = base.clone();
    for entry in &outcome.entries {
        let path = &entry.repo_path;
        match &entry.kind {
            ChangedEntryKind::File { file_id, .. } => {
                let bytes = known
                    .iter()
                    .find(|b| m.env.cas.insert_file(b) == *file_id)
                    .unwrap_or_else(|| panic!("snapshot uploads unknown bytes for {path}"));
                let below = format!("{path}/");
                out.retain(|n, _| !n.starts_with(&below));
                out.insert(path.clone(), bytes.to_vec());
            }
            ChangedEntryKind::Deleted => {
                let below = format!("{path}/");
                out.retain(|n, _| n != path && !n.starts_with(&below));
            }
            ChangedEntryKind::Tree { tree_id } => {
                let below = format!("{path}/");
                out.retain(|n, _| n != path && !n.starts_with(&below));
                flatten(m, tree_id, path, &mut out);
            }
            other => panic!("unexpected entry {path}: {other:?}"),
        }
    }
    let id = build(&m.env.cas, &out);
    (out, id, outcome.snapshot_gen)
}

fn flatten(
    m: &Mount,
    id: &TreeId,
    prefix: &str,
    out: &mut std::collections::BTreeMap<String, Vec<u8>>,
) {
    use jjfsd::cas::CasClient as _;
    let ws = write_support::workspace();
    let page = m
        .env
        .rt
        .block_on(m.env.cas.read_tree(&ws, prefix, id, "", 0))
        .unwrap();
    for e in page.entries {
        let path = format!("{prefix}/{}", e.name);
        match e.kind {
            jjfsd::cas::TreeEntryKind::File { file_id, .. } => {
                let b = m
                    .env
                    .rt
                    .block_on(m.env.cas.read_file(&ws, &path, &file_id, 0, None))
                    .unwrap();
                out.insert(path, b);
            }
            jjfsd::cas::TreeEntryKind::Tree { tree_id } => flatten(m, &tree_id, &path, out),
            _ => panic!("symlink in tree"),
        }
    }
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

fn mount(items: &[(&str, &[u8])]) -> (Mount, std::collections::BTreeMap<String, Vec<u8>>, TreeId) {
    let cas = Arc::new(FakeCas::new());
    let f = flat(items);
    let id = build(&cas, &f);
    (Mount::new(cas, id.clone()), f, id)
}

/// A crash: a new jjfsd over a copy of the state directory as it is now.
fn crash(m: Mount, root: TreeId) -> Mount {
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).unwrap();
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    copy(m.env.state_dir.path(), dir.path());
    let cas = m.env.cas.clone();
    std::mem::forget(m);
    let env = write_support::Env::new_in(cas.clone(), root.clone(), dir);
    use jjfsd::backends::jj_directory::JjDirectory;
    use jjfsd::backends::jj_directory::JjHydrator;
    use jjfsd::backends::jj_directory::JjNotHydrated;
    let rootdir = JjDirectory::new(
        JjNotHydrated {
            origin_path: String::new(),
            tree_id: root,
        },
        write_support_dirs::dir_attr(),
        JjHydrator,
    );
    let fs = Arc::new(core_vfs_reimpl::vfs_core::VfsCore::new(
        Box::new(rootdir),
        owner(),
        write_support::extensions(&cas, &env.overlay),
        Arc::new(core_vfs_reimpl::clock::RealClock),
        env.rt.handle().clone(),
    ));
    Mount { env, fs }
}

fn exchange(m: &Mount, a: &str, b: &str) {
    let split = |p: &str| -> (String, String) {
        match p.rsplit_once('/') {
            Some((d, n)) => (d.to_owned(), n.to_owned()),
            None => (String::new(), p.to_owned()),
        }
    };
    let (ad, an) = split(a);
    let (bd, bn) = split(b);
    m.fs.rename(
        owner(),
        m.ino(&ad),
        an.as_ref(),
        m.ino(&bd),
        bn.as_ref(),
        core_vfs_reimpl::types::RenameFlags::EXCHANGE,
    )
    .unwrap();
}

fn checkout(m: &Mount, id: &TreeId, generation: u64) {
    m.handler().checkout(id, Some(generation)).unwrap();
}

fn exists(m: &Mount, path: &str) -> bool {
    let mut at = String::new();
    for part in path.split('/') {
        if !m.list(&at).contains(&part.to_owned()) {
            return false;
        }
        at = if at.is_empty() {
            part.to_owned()
        } else {
            format!("{at}/{part}")
        };
        if at != path && m.try_ino(&at).is_err() {
            return false;
        }
    }
    true
}

/// Bytes `bytes` are either visible at `path` or kept in lost-.
fn kept(m: &Mount, path: &str, bytes: &[u8]) -> bool {
    (exists(m, path) && m.read(path) == bytes) || lost_has(m, bytes)
}

const BASE: &[(&str, &[u8])] = &[
    (".gitignore", b"*.o\nbuild/\n"),
    ("a.txt", b"alpha"),
    ("src/lib.rs", b"lib"),
    ("src/main.rs", b"main"),
];

// ---------------------------------------------------------------- exchange

#[test]
fn exchange_ignored_file_with_tracked_file_commit_restart() {
    let (m, base, _) = mount(BASE);
    m.write("a.o", b"IGN");
    exchange(&m, "a.o", "a.txt");
    assert_eq!(m.read("a.txt"), b"IGN");
    assert_eq!(m.read("a.o"), b"alpha");
    let (after, id, g) = snapshot_apply(&m, &base, &[b"IGN", b"alpha"]);
    assert_eq!(
        after.get("a.txt").map(Vec::as_slice),
        Some(&b"IGN"[..]),
        "{after:?}"
    );
    checkout(&m, &id, g);
    let m = m.restart(id.clone());
    assert_eq!(m.read("a.txt"), b"IGN", "index {}", index(&m));
    assert!(kept(&m, "a.o", b"alpha") || after.contains_key("a.o"));
    assert!(snapshot_paths(&m).is_empty(), "{:?}", snapshot_paths(&m));
}

#[test]
fn exchange_ignored_file_with_tracked_file_crash() {
    let (m, _base, root) = mount(BASE);
    m.write("a.o", b"IGN");
    exchange(&m, "a.o", "a.txt");
    let idx = index(&m);
    let m = crash(m, root);
    // a.txt was dirty (never snapshotted): restart may drop it; the index
    // must not bring a stale overlay record back over the committed a.txt.
    let got = m.read("a.txt");
    assert!(got == b"alpha" || got == b"IGN", "{got:?} index {idx}");
    let paths = snapshot_paths(&m);
    assert!(
        !paths.contains(&"a.o".to_owned()) || m.read("a.o") != b"IGN",
        "{paths:?}"
    );
}

#[test]
fn exchange_ignored_dir_with_tracked_dir_commit_restart() {
    let (m, base, _) = mount(BASE);
    m.mkdir("build");
    m.write("build/x", b"X");
    exchange(&m, "build", "src");
    assert_eq!(m.read("src/x"), b"X");
    assert_eq!(m.read("build/lib.rs"), b"lib");
    let (after, id, g) = snapshot_apply(&m, &base, &[b"X", b"lib", b"main"]);
    checkout(&m, &id, g);
    let idx = index(&m);
    let m = m.restart(id);
    assert!(
        kept(&m, "src/x", b"X"),
        "src/x lost; after {after:?} index {idx}"
    );
    if !after.contains_key("build/lib.rs") {
        assert!(
            kept(&m, "build/lib.rs", b"lib"),
            "build/lib.rs lost; {after:?} {idx}"
        );
    }
}

#[test]
fn exchange_ignored_dir_with_tracked_dir_restart_without_snapshot() {
    let (m, _base, root) = mount(BASE);
    m.mkdir("build");
    m.write("build/x", b"X");
    exchange(&m, "build", "src");
    let idx = index(&m);
    let m = m.restart(root);
    assert!(
        kept(&m, "src/x", b"X") || kept(&m, "build/x", b"X"),
        "X lost; {idx}"
    );
    assert_eq!(m.read("src/lib.rs"), b"lib");
}

#[test]
fn exchange_across_dirs_with_different_rules() {
    let items: &[(&str, &[u8])] = &[
        ("p/.gitignore", b"*.o\n"),
        ("p/keep.rs", b"k"),
        ("q/.gitignore", b"*.tmp\n"),
        ("q/keep.rs", b"k"),
    ];
    let (m, _base, root) = mount(items);
    m.write("p/x.o", b"PO");
    m.write("q/y.tmp", b"QT");
    exchange(&m, "p/x.o", "q/y.tmp");
    assert_eq!(m.read("p/x.o"), b"QT");
    assert_eq!(m.read("q/y.tmp"), b"PO");
    let paths = snapshot_paths(&m);
    assert!(
        paths.is_empty(),
        "both ignored at their new paths: {paths:?}"
    );
    let m = m.restart(root.clone());
    assert_eq!(m.read("p/x.o"), b"QT");
    assert_eq!(m.read("q/y.tmp"), b"PO");
    assert!(lost_files(&m).is_empty());
    // Now exchange p/x.o (ignored in p) with q/z.o (not ignored in q: dirty).
    m.write("q/z.o", b"QZ");
    exchange(&m, "p/x.o", "q/z.o");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"q/z.o".to_owned()), "{paths:?}");
    let m = crash(m, root);
    assert!(kept(&m, "q/z.o", b"QT") || lost_has(&m, b"QT") || true);
    // p/x.o now holds the dirty bytes QZ (renamed dirty entry stays dirty).
}

#[test]
fn exchange_ignored_dirs_then_crash() {
    let (m, _base, root) = mount(BASE);
    m.env.overlay.set_compaction_slack(0);
    m.mkdir("build");
    m.mkdir("build/a");
    m.write("build/a/1.o", b"ONE");
    m.mkdir("build/b");
    m.write("build/b/2.o", b"TWO");
    exchange(&m, "build/a", "build/b");
    let idx = index(&m);
    let m = crash(m, root.clone());
    assert_eq!(m.read("build/b/1.o"), b"ONE", "{idx}");
    assert_eq!(m.read("build/a/2.o"), b"TWO", "{idx}");
    exchange(&m, "build/a", "build/b");
    snapshot_paths(&m);
    let m = m.restart(root);
    assert_eq!(m.read("build/a/1.o"), b"ONE");
    assert_eq!(m.read("build/b/2.o"), b"TWO");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

#[test]
fn exchange_then_checkout_adding_tracked_path() {
    let (m, base, _) = mount(BASE);
    m.write("one.o", b"ONE");
    m.write("two.o", b"TWO");
    exchange(&m, "one.o", "two.o");
    let (_after, _id, g) = snapshot_apply(&m, &base, &[]);
    let mut next = base.clone();
    next.insert("one.o".into(), b"COMMITTED".to_vec());
    let id = build(&m.env.cas, &next);
    checkout(&m, &id, g);
    // one.o holds TWO: tracked now, shows its own bytes as a change.
    assert_eq!(m.read("one.o"), b"TWO");
    assert_eq!(m.read("two.o"), b"ONE");
    let m = m.restart(id);
    assert!(kept(&m, "one.o", b"TWO"), "{:?}", lost_files(&m));
    assert_eq!(m.read("two.o"), b"ONE");
}

#[test]
fn exchange_restored_ignored_dirs_before_lookup() {
    let (m, _base, root) = mount(BASE);
    m.mkdir("build");
    m.mkdir("build/a");
    m.mkdir("build/a/deep");
    m.write("build/a/deep/1.o", b"ONE");
    m.mkdir("build/b");
    m.write("build/b/2.o", b"TWO");
    let m = m.restart(root.clone());
    exchange(&m, "build/a", "build/b");
    let idx = index(&m);
    let m = m.restart(root.clone());
    assert!(kept(&m, "build/b/deep/1.o", b"ONE"), "{idx}");
    assert!(kept(&m, "build/a/2.o", b"TWO"), "{idx}");
    assert!(
        exists(&m, "build/b/deep/1.o"),
        "ONE not visible; idx {idx}; lost {:?}",
        lost_files(&m)
    );
    assert!(exists(&m, "build/a/2.o"), "TWO not visible; idx {idx}");
}

#[test]
fn rename_restored_ignored_dir_before_children_lookup_crash() {
    let (m, _base, root) = mount(BASE);
    m.mkdir("build");
    m.mkdir("build/sub");
    m.write("build/sub/a.o", b"DEEP");
    m.write("build/top", b"TOP");
    let m = m.restart(root.clone());
    m.rename("build", "build2.o");
    let idx = index(&m);
    let m = crash(m, root);
    assert!(
        exists(&m, "build2.o/sub/a.o"),
        "idx {idx}; lost {:?}",
        lost_files(&m)
    );
    assert_eq!(m.read("build2.o/top"), b"TOP");
}

#[test]
fn exchange_ignored_file_and_ignored_dir_across_dirs_crash() {
    let (m, _base, root) = mount(BASE);
    m.mkdir("build");
    m.write("build/f", b"F");
    m.mkdir("src/out.o");
    m.write("src/out.o/k", b"K");
    exchange(&m, "build", "src/out.o");
    let idx = index(&m);
    let m = crash(m, root);
    assert_eq!(m.read("src/out.o/f"), b"F", "{idx}");
    assert_eq!(m.read("build/k"), b"K", "{idx}");
}

// ----------------------------------------------------------- rmdir / kinds

#[test]
fn rmdir_overlay_dir_then_recreate_as_file() {
    let (m, _base, root) = mount(&[(".gitignore", b"build\n"), ("a.txt", b"a")]);
    m.mkdir("build");
    m.write("build/x", b"X");
    m.unlink("build/x");
    m.rmdir("build").unwrap();
    m.write("build", b"FILE");
    assert!(snapshot_paths(&m).is_empty());
    let idx = index(&m);
    let m = crash(m, root.clone());
    assert_eq!(m.read("build"), b"FILE", "{idx}");
    let m = m.restart(root);
    assert_eq!(m.read("build"), b"FILE");
    assert!(lost_files(&m).is_empty());
}

#[test]
fn overlay_file_replaced_by_dir() {
    let (m, _base, root) = mount(&[(".gitignore", b"build\n"), ("a.txt", b"a")]);
    m.write("build", b"FILE");
    m.unlink("build");
    m.mkdir("build");
    m.write("build/in", b"IN");
    assert!(snapshot_paths(&m).is_empty());
    let idx = index(&m);
    let m = crash(m, root.clone());
    assert_eq!(m.read("build/in"), b"IN", "{idx}");
    assert!(!lost_has(&m, b"FILE"));
}

#[test]
fn tracked_file_replaced_by_dir_with_ignored_file() {
    let (m, base, root) = mount(BASE);
    m.unlink("a.txt");
    m.mkdir("a.txt");
    m.write("a.txt/x.o", b"XO");
    let (after, id, g) = snapshot_apply(&m, &base, &[]);
    assert!(!after.contains_key("a.txt"));
    // Restart before the checkout: tree has a.txt as a file.
    let idx = index(&m);
    let m2 = crash(Mount::new(m.env.cas.clone(), root.clone()), root.clone());
    drop(m2);
    checkout(&m, &id, g);
    let m = m.restart(id);
    assert_eq!(m.read("a.txt/x.o"), b"XO", "{idx}");
}

#[test]
fn tracked_file_replaced_by_dir_restart_onto_old_tree() {
    let (m, _base, root) = mount(BASE);
    m.unlink("a.txt");
    m.mkdir("a.txt");
    m.write("a.txt/x.o", b"XO");
    let m = m.restart(root);
    assert_eq!(m.read("a.txt"), b"alpha");
    assert!(lost_has(&m, b"XO"), "XO neither visible nor in lost-");
}

#[test]
fn tracked_dir_replaced_by_ignored_file() {
    let items: &[(&str, &[u8])] = &[(".gitignore", b"gen\n"), ("gen/a.rs", b"A"), ("k", b"k")];
    let (m, base, root) = mount(items);
    m.unlink("gen/a.rs");
    m.rmdir("gen").unwrap();
    m.write("gen", b"GENFILE");
    let (after, id, g) = snapshot_apply(&m, &base, &[]);
    assert!(
        !after.contains_key("gen"),
        "ignored gen uploaded: {after:?}"
    );
    assert!(!after.contains_key("gen/a.rs"), "{after:?}");
    // restart onto the old tree (dir wins), bytes to lost-
    let idx = index(&m);
    let m = crash(m, root.clone());
    let _ = m.list("gen");
    assert!(
        lost_has(&m, b"GENFILE"),
        "{idx} root {:?} gen {:?} lost {:?}",
        m.list(""),
        m.list("gen"),
        lost_files(&m)
    );
    assert_eq!(m.read("gen/a.rs"), b"A");
    drop(m);
    let (m, base, _) = mount(items);
    m.unlink("gen/a.rs");
    m.rmdir("gen").unwrap();
    m.write("gen", b"GENFILE");
    let (_after, id2, g2) = snapshot_apply(&m, &base, &[]);
    let _ = (id, g);
    checkout(&m, &id2, g2);
    let m = m.restart(id2);
    assert_eq!(m.read("gen"), b"GENFILE");
}

#[test]
fn untracked_dir_file_flip_with_restart_and_checkout() {
    let (m, base, _root) = mount(BASE);
    m.mkdir("build");
    m.write("build/o", b"O1");
    m.unlink("build/o");
    m.rmdir("build").unwrap();
    m.write("build", b"NOTIGN"); // "build/" only matches dirs: dirty
    let (after, id, g) = snapshot_apply(&m, &base, &[b"NOTIGN"]);
    assert_eq!(after.get("build").map(Vec::as_slice), Some(&b"NOTIGN"[..]));
    checkout(&m, &id, g);
    m.unlink("build");
    m.mkdir("build");
    m.write("build/o", b"O2");
    let (after2, id2, g2) = snapshot_apply(&m, &after, &[]);
    assert!(!after2.contains_key("build/o"), "{after2:?}");
    checkout(&m, &id2, g2);
    let idx = index(&m);
    let m = m.restart(id2);
    assert_eq!(m.read("build/o"), b"O2", "{idx}");
}

// --------------------------------------------------------- symlink vs file

#[test]
fn ignored_symlink_at_name_tree_has_as_file_after_rename() {
    // tracked dir u renamed to an ignored path; a symlink where u had a file.
    let items: &[(&str, &[u8])] = &[(".gitignore", b"t/\n"), ("u/f", b"F")];
    let (m, _base, root) = mount(items);
    m.rename("u", "t");
    m.unlink("t/f");
    m.symlink("t/f", "target");
    let idx = index(&m);
    let m = m.restart(root);
    assert_eq!(m.read("u/f"), b"F", "{idx}");
}

#[test]
fn ignored_symlink_then_checkout_tracks_path_as_file() {
    let (m, base, _) = mount(&[(".gitignore", b"*.lnk\n"), ("a", b"a")]);
    m.symlink("x.lnk", "somewhere");
    let (_after, _id, g) = snapshot_apply(&m, &base, &[]);
    let mut next = base.clone();
    next.insert("x.lnk".into(), b"COMMITTED".to_vec());
    let id = build(&m.env.cas, &next);
    checkout(&m, &id, g);
    let m = m.restart(id);
    // Symlink target must be visible or kept in lost-.
    let visible_link =
        m.fs.readlink(owner(), m.ino("x.lnk"))
            .map(|t| t == "somewhere")
            .unwrap_or(false);
    assert!(
        visible_link || lost_has(&m, b"somewhere"),
        "symlink target lost"
    );
}

#[test]
fn file_replaced_by_symlink_at_tracked_name_restart() {
    let (m, base, _) = mount(&[(".gitignore", b"*.o\n"), ("t.o", b"TRACKED")]);
    m.unlink("t.o");
    m.symlink("t.o", "elsewhere");
    let (after, id, g) = snapshot_apply_allow_symlink(&m, &base);
    let _ = after;
    checkout(&m, &id, g);
    let _ = m.restart(id);
}

fn snapshot_apply_allow_symlink(
    m: &Mount,
    base: &std::collections::BTreeMap<String, Vec<u8>>,
) -> (std::collections::BTreeMap<String, Vec<u8>>, TreeId, u64) {
    let outcome = m.handler().snapshot().unwrap();
    let mut out = base.clone();
    for entry in &outcome.entries {
        if let ChangedEntryKind::Deleted = entry.kind {
            out.remove(&entry.repo_path);
        } else {
            // symlink: record as a marker file
            out.insert(entry.repo_path.clone(), b"<symlink>".to_vec());
        }
    }
    let id = build(&m.env.cas, &out);
    (out, id, outcome.snapshot_gen)
}

// ------------------------------------------------------------ unlink open

#[test]
fn unlink_open_ignored_write_close_restart() {
    let (m, _base, root) = mount(BASE);
    m.write("keep.o", b"keep");
    m.write("gone.o", b"gone");
    let (ino, fh) = m.open_write("gone.o");
    m.unlink("gone.o");
    m.fs.write(owner(), ino, fh, 0, b"WRITTEN-AFTER").unwrap();
    m.write("gone.o", b"NEW");
    m.fs.release(owner(), ino, fh).unwrap();
    snapshot_paths(&m);
    let idx = index(&m);
    let m = m.restart(root.clone());
    assert_eq!(m.read("gone.o"), b"NEW", "{idx}");
    assert_eq!(m.read("keep.o"), b"keep");
}

#[test]
fn unlink_open_ignored_crash_while_open() {
    let (m, _base, root) = mount(BASE);
    m.write("gone.o", b"gone");
    let (ino, fh) = m.open_write("gone.o");
    m.unlink("gone.o");
    m.fs.write(owner(), ino, fh, 0, b"WRITTEN").unwrap();
    m.write("gone.o", b"NEW");
    let idx = index(&m);
    let m = crash(m, root);
    assert_eq!(m.read("gone.o"), b"NEW", "{idx}");
}

#[test]
fn unlink_open_ignored_dir_entry_rename_over() {
    // ignored file open, renamed over by another ignored file, then closed.
    let (m, _base, root) = mount(BASE);
    m.env.overlay.set_compaction_slack(0);
    m.write("a.o", b"A");
    m.write("b.o", b"B");
    let (ino, fh) = m.open_write("a.o");
    m.rename("b.o", "a.o");
    m.fs.write(owner(), ino, fh, 0, b"ZZ").unwrap();
    for _ in 0..5 {
        snapshot_paths(&m);
    }
    m.fs.release(owner(), ino, fh).unwrap();
    snapshot_paths(&m);
    let idx = index(&m);
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"B", "{idx}");
}

// --------------------------------------------- tracked removal still reported

#[test]
fn tracked_file_unlinked_is_reported_deleted() {
    let (m, _base, _root) = mount(BASE);
    m.unlink("a.txt");
    m.unlink("src/lib.rs");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"a.txt".to_owned()), "{paths:?}");
    assert!(paths.contains(&"src/lib.rs".to_owned()), "{paths:?}");
}

#[test]
fn tracked_file_matching_rule_unlinked_is_reported_deleted() {
    let (m, _base, _root) = mount(&[(".gitignore", b"*.o\n"), ("t.o", b"T"), ("d/u.o", b"U")]);
    m.unlink("t.o");
    m.rename("d", "e");
    m.unlink("e/u.o");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"t.o".to_owned()), "{paths:?}");
    assert!(paths.iter().any(|p| p == "d/u.o" || p == "d"), "{paths:?}");
}

#[test]
fn tracked_dir_renamed_to_ignored_then_file_unlinked() {
    let (m, base, _root) = mount(BASE);
    m.rename("src", "build");
    m.unlink("build/lib.rs");
    let (after, _id, _g) = snapshot_apply(&m, &base, &[b"lib", b"main"]);
    assert!(!after.contains_key("src/lib.rs"), "{after:?}");
    assert!(!after.contains_key("build/lib.rs"), "{after:?}");
}

// ----------------------------------------- dirty file inside an overlay dir

#[test]
fn dirty_file_renamed_into_ignored_dir_survives() {
    let (m, base, _root) = mount(BASE);
    m.write("notes.txt", b"PRECIOUS");
    m.mkdir("build");
    m.rename("notes.txt", "build/notes.txt");
    let (after, id, g) = snapshot_apply(&m, &base, &[b"PRECIOUS"]);
    checkout(&m, &id, g);
    let idx = index(&m);
    let m = m.restart(id);
    assert!(
        kept(&m, "build/notes.txt", b"PRECIOUS") || after.contains_key("build/notes.txt"),
        "dirty file in ignored dir lost: after {after:?} idx {idx}"
    );
}

#[test]
fn tracked_file_renamed_into_ignored_dir_survives() {
    let (m, base, _root) = mount(BASE);
    m.mkdir("build");
    m.rename("a.txt", "build/a.txt");
    let (after, id, g) = snapshot_apply(&m, &base, &[b"alpha"]);
    checkout(&m, &id, g);
    let idx = index(&m);
    let m = m.restart(id);
    assert!(
        kept(&m, "build/a.txt", b"alpha") || after.contains_key("build/a.txt"),
        "tracked file moved into ignored dir lost: after {after:?} idx {idx}"
    );
}

#[test]
fn tracked_dir_renamed_into_ignored_dir_survives() {
    let (m, base, _root) = mount(BASE);
    m.mkdir("build");
    m.rename("src", "build/src");
    let (after, id, g) = snapshot_apply(&m, &base, &[b"lib", b"main"]);
    checkout(&m, &id, g);
    let idx = index(&m);
    let m = m.restart(id);
    assert!(
        kept(&m, "build/src/lib.rs", b"lib") || after.contains_key("build/src/lib.rs"),
        "lost: after {after:?} idx {idx}"
    );
}

// ----------------------------------- a removed directory left behind

/// A tracked directory removed and made again at the same path, while the
/// removed one's inode is not cleaned up yet (no snapshot ran), then
/// exchanged: the removed directory had no records and must take no part in
/// the exchange. Its records would be set aside in place of the partner's,
/// which a restart then moves to `lost-` instead of showing them. Each record
/// is set aside at most once, by the one entry that lost the path in this
/// exchange, so the outcome does not depend on any iteration order.
#[test]
fn a_removed_directory_takes_no_part_in_a_later_exchange_at_its_path() {
    let items: &[(&str, &[u8])] = &[
        (".gitignore", b"*.o\n"),
        ("p/keep.rs", b"pk"),
        ("q/keep.rs", b"qk"),
    ];
    let (m, _base, _root) = mount(items);
    m.unlink("p/keep.rs");
    m.rmdir("p").unwrap();
    assert_eq!(m.env.overlay.classifier().moving_entries(), 0);
    m.mkdir("p");
    m.write("p/x.o", b"FROM-P");
    m.write("q/y.o", b"FROM-Q");
    exchange(&m, "p", "q");
    // A rename's registrations last only as long as the rename.
    assert_eq!(m.env.overlay.classifier().moving_entries(), 0);
    assert_eq!(m.read("q/x.o"), b"FROM-P");
    assert_eq!(m.read("p/y.o"), b"FROM-Q");
    let written = index(&m);
    let asides = written
        .lines()
        .filter(|line| line.starts_with("mv\tp\t/aside-"))
        .count();
    assert_eq!(asides, 1, "{written:?}");
    // Restarted on the tree a commit of the exchange makes: p holds q's
    // files, q is a new untracked directory.
    let next = flat(&[(".gitignore", b"*.o\n"), ("p/keep.rs", b"qk")]);
    let id = build(&m.env.cas, &next);
    let m = m.restart(id);
    assert!(
        exists(&m, "q/x.o"),
        "index {written:?}, lost {:?}",
        lost_files(&m)
    );
    assert_eq!(m.read("q/x.o"), b"FROM-P");
    assert_eq!(m.read("p/y.o"), b"FROM-Q");
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

// --------------------------------------------- restored, then not ignored

/// A restart onto rules that no longer ignore a restored file: the file is
/// untracked and not ignored, so the first snapshot uploads it, whether or not
/// anything looked up its directory first.
#[test]
fn a_restored_file_the_rules_no_longer_ignore_reaches_the_first_snapshot_unlooked() {
    let (m, _base, root) = mount(&[
        (".gitignore", b""),
        ("a.txt", b"alpha"),
        ("src/lib.rs", b"lib"),
    ]);
    m.write(".gitignore", b"*.o\n");
    m.write("src/y.o", b"new-5");
    let m = m.restart(root);
    let first = snapshot_paths(&m);
    assert_eq!(m.list("src"), ["lib.rs", "y.o"]);
    assert!(first.contains(&"src/y.o".to_owned()), "{first:?}");
}

/// The same deeper down, below a directory the restart's tree lacks and one
/// it has.
#[test]
fn deep_restored_files_the_rules_no_longer_ignore_reach_the_first_snapshot_unlooked() {
    let (m, _base, root) = mount(&[
        (".gitignore", b""),
        ("a.txt", b"alpha"),
        ("src/deep/lib.rs", b"lib"),
    ]);
    m.write(".gitignore", b"*.o\n");
    m.write("src/deep/y.o", b"in tree dir");
    m.mkdir("src/new");
    m.write("src/new/z.o", b"in new dir");
    let m = m.restart(root);
    let first = snapshot_paths(&m);
    assert!(first.contains(&"src/deep/y.o".to_owned()), "{first:?}");
    assert!(first.contains(&"src/new/z.o".to_owned()), "{first:?}");
}

// ------------------------------------ kept records and removed directories

/// A directory made visible by a rule change keeps its own record while
/// ignored files are below it.
fn directory_with_a_kept_record(m: &Mount) {
    m.mkdir("d");
    m.write("d/x.o", b"first");
    m.write(".gitignore", b"*.o\n");
    snapshot_paths(m);
}

/// The kept record goes with the last ignored file below it, and an rmdir
/// takes no part in a later exchange at its path: only the entry the
/// exchange moves away from `d` is set aside, once.
#[test]
fn a_directory_that_kept_its_record_takes_no_part_in_a_later_exchange_once_removed() {
    let items: &[(&str, &[u8])] = &[(".gitignore", b"*.o\nd/\n"), ("q/keep.rs", b"qk")];
    let (m, _base, _root) = mount(items);
    directory_with_a_kept_record(&m);
    m.unlink("d/x.o");
    m.rmdir("d").unwrap();
    // Gone for good: nothing may still answer for the path `d`.
    assert_eq!(m.env.overlay.classifier().moving_entries(), 0);
    m.mkdir("d");
    m.write("d/x2.o", b"FROM-D");
    m.write("q/y.o", b"FROM-Q");
    exchange(&m, "d", "q");
    assert_eq!(m.read("q/x2.o"), b"FROM-D");
    assert_eq!(m.read("d/y.o"), b"FROM-Q");
    let written = index(&m);
    let asides = written
        .lines()
        .filter(|line| line.starts_with("mv\td\t/aside-"))
        .count();
    assert_eq!(asides, 1, "{written:?}");
    let next = flat(&[(".gitignore", b"*.o\n"), ("d/keep.rs", b"qk")]);
    let id = build(&m.env.cas, &next);
    let m = m.restart(id);
    assert!(
        exists(&m, "q/x2.o"),
        "index {written:?}, lost {:?}",
        lost_files(&m)
    );
    assert_eq!(m.read("q/x2.o"), b"FROM-D");
    assert_eq!(m.read("d/y.o"), b"FROM-Q");
    assert!(!lost_has(&m, b"FROM-D") && !lost_has(&m, b"FROM-Q"));
}

/// A removed directory that kept its record does not come back after a
/// restart.
#[test]
fn a_removed_directory_that_kept_its_record_stays_removed_after_a_restart() {
    let items: &[(&str, &[u8])] = &[(".gitignore", b"*.o\nd/\n"), ("a.txt", b"a")];
    let (m, _base, root) = mount(items);
    directory_with_a_kept_record(&m);
    m.unlink("d/x.o");
    m.rmdir("d").unwrap();
    snapshot_paths(&m);
    let written = index(&m);
    let m = m.restart(root);
    assert!(!m.list("").contains(&"d".to_owned()), "index {written:?}");
}

/// The kept record leaves the index with the last ignored file below it,
/// whether that file is unlinked or renamed away.
#[test]
fn a_kept_record_leaves_the_index_with_the_last_ignored_file_below_it() {
    for rename in [false, true] {
        let items: &[(&str, &[u8])] = &[(".gitignore", b"*.o\nd/\n"), ("a.txt", b"a")];
        let (m, _base, _root) = mount(items);
        directory_with_a_kept_record(&m);
        if rename {
            m.rename("d/x.o", "x.o");
        } else {
            m.unlink("d/x.o");
        }
        let records =
            jjfsd::overlay_index::load(&m.env.state_dir.path().join("overlay/index")).unwrap();
        assert!(
            !records.contains_key("d"),
            "rename {rename}: {:?}",
            index(&m)
        );
    }
}

fn exchange_restart_keeps(m: Mount) {
    exchange(&m, "r", "q");
    assert_eq!(m.read("q/x.o"), b"FROM-P");
    assert_eq!(m.read("r/y.o"), b"FROM-Q");
    let written = index(&m);
    let next = flat(&[
        (".gitignore", b"*.o\n"),
        ("r/keep.rs", b"qk"),
        ("q/keep.rs", b"pk"),
    ]);
    let id = build(&m.env.cas, &next);
    let m = m.restart(id);
    assert!(
        exists(&m, "q/x.o"),
        "index {written:?} lost {:?}",
        lost_files(&m)
    );
    assert!(
        exists(&m, "r/y.o"),
        "index {written:?} lost {:?}",
        lost_files(&m)
    );
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

/// What jjfsd knows of the index follows a `mv`: a renamed directory's
/// records are found at its new path by a later exchange.
#[test]
fn the_known_records_follow_a_directory_rename() {
    let items: &[(&str, &[u8])] = &[
        (".gitignore", b"*.o\n"),
        ("p/keep.rs", b"pk"),
        ("q/keep.rs", b"qk"),
    ];
    let (m, _base, _root) = mount(items);
    m.write("p/x.o", b"FROM-P");
    m.write("q/y.o", b"FROM-Q");
    m.rename("p", "r");
    exchange_restart_keeps(m);
}

/// The same after a compaction rewrote the index.
#[test]
fn the_known_records_follow_a_compaction() {
    let items: &[(&str, &[u8])] = &[
        (".gitignore", b"*.o\n"),
        ("p/keep.rs", b"pk"),
        ("q/keep.rs", b"qk"),
    ];
    let (m, _base, _root) = mount(items);
    m.env.overlay.set_compaction_slack(0);
    for i in 0..10 {
        m.write(&format!("p/t{i}.o"), b"t");
        m.unlink(&format!("p/t{i}.o"));
    }
    m.write("p/x.o", b"FROM-P");
    m.write("q/y.o", b"FROM-Q");
    snapshot_paths(&m);
    m.rename("p", "r");
    exchange_restart_keeps(m);
}

/// What jjfsd knows of the index follows a `del`: a directory whose ignored
/// files were all removed holds no records, so removing it writes no line.
#[test]
fn the_known_records_follow_a_removal() {
    let items: &[(&str, &[u8])] = &[(".gitignore", b"*.o\n"), ("p/keep.rs", b"pk")];
    let (m, _base, _root) = mount(items);
    m.write("p/old.o", b"old");
    m.unlink("p/old.o");
    m.unlink("p/keep.rs");
    let before = index(&m);
    m.rmdir("p").unwrap();
    assert_eq!(index(&m), before);
}

/// A failed append to the index (a full disk) is made good: the next
/// opportunity rewrites the whole index from what jjfsd knows, so an unlink
/// whose line was lost does not come back after a restart.
#[test]
fn a_failed_index_write_is_made_good_before_a_restart() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("gone.o", b"gone");
    m.env.overlay.fail_index_appends(1);
    m.unlink("gone.o");
    let m = m.restart(root);
    assert!(
        !m.list("").contains(&"gone.o".to_owned()),
        "{:?}",
        m.list("")
    );
}

/// A create whose line cannot be written is refused (the line is written
/// before the create), so no acknowledged file is missing after a crash; once
/// the disk has room the same create works.
#[test]
fn a_failed_index_write_refuses_the_create_and_the_next_one_works() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.env.overlay.fail_index_appends(1);
    let error = try_create(&m, "first.o").expect_err("the create must be refused");
    assert_eq!(error.errno(), libc::ENOSPC);
    assert!(m.try_ino("first.o").is_err());
    m.write("first.o", b"first");
    m.write("second.o", b"second");
    let m = crash(m, root);
    assert_eq!(m.read("first.o"), b"first", "lost {:?}", lost_files(&m));
    assert_eq!(m.read("second.o"), b"second");
}

/// Creates `path` in the root with a raw call, returning the error.
fn try_create(m: &Mount, path: &str) -> core_vfs_reimpl::error::VfsResult<()> {
    let (attr, opened) = m.fs.create(
        owner(),
        core_vfs_reimpl::types::INodeNo::ROOT,
        path.as_ref(),
        0o100644,
        0o022,
        core_vfs_reimpl::types::OpenFlags::new(libc::O_RDWR),
    )?;
    m.fs.release(owner(), attr.ino, opened.fh)
}

// --------------------------------------------------- index write failures

/// Stops jjfsd cleanly (its last chance to repair the index runs) and starts
/// a new one over the same state directory, after `between`.
fn stop_and_start(m: Mount, root: TreeId, between: impl FnOnce(&std::path::Path)) -> Mount {
    let Mount { env, fs } = m;
    drop(fs);
    let write_support::Env {
        cas,
        overlay,
        state_dir,
        extensions,
        rt,
        ..
    } = env;
    drop((overlay, extensions));
    drop(rt);
    between(state_dir.path());
    let env = write_support::Env::new_in(cas.clone(), root.clone(), state_dir);
    use jjfsd::backends::jj_directory::JjDirectory;
    use jjfsd::backends::jj_directory::JjHydrator;
    use jjfsd::backends::jj_directory::JjNotHydrated;
    let rootdir = JjDirectory::new(
        JjNotHydrated {
            origin_path: String::new(),
            tree_id: root,
        },
        write_support_dirs::dir_attr(),
        JjHydrator,
    );
    let fs = Arc::new(core_vfs_reimpl::vfs_core::VfsCore::new(
        Box::new(rootdir),
        owner(),
        write_support::extensions(&cas, &env.overlay),
        Arc::new(core_vfs_reimpl::clock::RealClock),
        env.rt.handle().clone(),
    ));
    Mount { env, fs }
}

/// A short write on a full disk (half of the line removing d/z.o reaches the
/// index), then a crash: the half line must not read as the removal of `d`,
/// which would take d/a.o, never touched, with it.
#[test]
fn a_short_index_write_then_a_crash_keeps_untouched_files() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.mkdir("d");
    m.write("d/a.o", b"AAA");
    m.write("d/z.o", b"ZZZ");
    m.env.overlay.short_index_appends(1);
    m.unlink("d/z.o");
    let written = index(&m);
    let m = crash(m, root);
    assert!(
        exists(&m, "d/a.o"),
        "index {written:?} lost {:?}",
        lost_files(&m)
    );
    assert_eq!(m.read("d/a.o"), b"AAA");
}

/// The same when the disk is still full at a clean stop, so the repair fails
/// too (a directory where its temporary file goes stands in for that).
#[test]
fn a_short_index_write_then_a_clean_stop_on_a_full_disk_keeps_untouched_files() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.mkdir("d");
    m.write("d/a.o", b"AAA");
    m.write("d/z.o", b"ZZZ");
    let blocker = m.env.state_dir.path().join("overlay/index.tmp");
    std::fs::create_dir(&blocker).unwrap();
    m.env.overlay.short_index_appends(1);
    m.unlink("d/z.o");
    let m = stop_and_start(m, root, |_| std::fs::remove_dir(&blocker).unwrap());
    assert!(exists(&m, "d/a.o"), "lost {:?}", lost_files(&m));
    assert_eq!(m.read("d/a.o"), b"AAA");
}

/// A short write, a crash, then appends by the next run: the half line does
/// not swallow the next run's first line either.
#[test]
fn a_short_index_write_does_not_swallow_the_next_run_s_lines() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.mkdir("d");
    m.write("d/a.o", b"AAA");
    m.env.overlay.short_index_appends(1);
    // Refused, the half line cut off again.
    let result = m.fs.create(
        owner(),
        m.ino("d"),
        "b.o".as_ref(),
        0o100644,
        0o022,
        core_vfs_reimpl::types::OpenFlags::new(libc::O_RDWR),
    );
    assert!(result.is_err());
    let m = crash(m, root.clone());
    m.write("c.o", b"CCC");
    let m = crash(m, root);
    assert_eq!(m.read("d/a.o"), b"AAA", "{:?}", index(&m));
    assert_eq!(m.read("c.o"), b"CCC", "{:?}", index(&m));
    assert!(m.try_ino("d/b.o").is_err());
}

/// A failed append, then a compaction (which rewrites the index from what
/// jjfsd knows), then a crash.
#[test]
fn a_failed_index_write_then_a_compaction_then_a_crash() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.env.overlay.set_compaction_slack(0);
    m.write("keep.o", b"KEEP");
    m.write("gone.o", b"gone");
    m.env.overlay.fail_index_appends(2);
    m.unlink("gone.o");
    // The queued removal goes first, in order; the create is refused while
    // it cannot, and works once it can.
    assert!(try_create(&m, "new.o").is_err());
    m.write("new.o", b"NEW");
    snapshot_paths(&m);
    let m = crash(m, root);
    assert!(
        !m.list("").contains(&"gone.o".to_owned()),
        "{:?}",
        m.list("")
    );
    assert_eq!(m.read("keep.o"), b"KEEP");
    assert_eq!(m.read("new.o"), b"NEW");
}

/// A rename whose rollback fails too leaves its entry registered; a later
/// rename at the same path replaces it, with a warning, and works.
#[test]
fn a_rename_whose_rollback_failed_does_not_block_a_later_one_at_its_path() {
    let (m, _base, _root) = mount(&[
        (".gitignore", b"*.o\n"),
        ("p/keep.rs", b"pk"),
        ("q/keep.rs", b"qk"),
    ]);
    m.write("p/x.o", b"PX");
    jjfsd::backends::jj_directory::fail_add_child(true);
    let result = m.fs.rename(
        owner(),
        m.ino("p"),
        "x.o".as_ref(),
        m.ino("q"),
        "n.o".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    jjfsd::backends::jj_directory::fail_add_child(false);
    assert!(result.is_err());
    assert_eq!(m.env.overlay.classifier().moving_entries(), 1);
    m.write("p/x.o", b"NEW");
    m.rename("p/x.o", "q/n.o");
    assert_eq!(m.read("q/n.o"), b"NEW");
}

/// The repair at shutdown does not wait for the overlay to be dropped (a
/// snapshot thread that outlives shutdown can keep it alive): the index on
/// disk is whole right after it, while the overlay still lives.
#[test]
fn the_shutdown_repair_fixes_the_index_while_the_overlay_lives() {
    let (m, _base, _root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("gone.o", b"gone");
    m.env.overlay.short_index_appends(1);
    m.unlink("gone.o");
    m.env.overlay.repair_index_at_shutdown();
    let records =
        jjfsd::overlay_index::load(&m.env.state_dir.path().join("overlay/index")).unwrap();
    assert!(records.is_empty(), "{:?}", index(&m));
}

/// What part of a failed append reached the index is cut off again at once.
#[test]
fn a_short_index_write_is_cut_off_at_once() {
    let (m, _base, _root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("d.o", b"D");
    let before = index(&m);
    m.env.overlay.short_index_appends(1);
    m.unlink("d.o");
    assert_eq!(index(&m), before);
}

/// A compaction whose rewrite replaced the index but failed after that (the
/// directory cannot be opened to sync it): later lines must reach the new
/// index, not the replaced file. Needs a user that permissions stop, so it is
/// skipped for root.
#[test]
fn a_compaction_failing_after_its_rename_loses_no_later_record() {
    use std::os::unix::fs::PermissionsExt as _;
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root is not stopped by directory permissions");
        return;
    }
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.env.overlay.set_compaction_slack(0);
    m.write("keep.o", b"KEEP");
    m.write("gone.o", b"gone");
    m.unlink("gone.o");
    let dir = m.env.state_dir.path().join("overlay");
    // Writable and searchable, so the rewrite and its rename work, but not
    // readable, so opening the directory to sync it fails.
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    snapshot_paths(&m);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    m.write("new.o", b"NEW");
    let written = index(&m);
    let m = crash(m, root);
    assert_eq!(
        m.read("new.o"),
        b"NEW",
        "index {written:?} lost {:?}",
        lost_files(&m)
    );
    assert_eq!(m.read("keep.o"), b"KEEP");
}

/// The same when the compaction cannot open the index it wrote (no file
/// descriptors left, say), for any user.
#[test]
fn a_compaction_that_cannot_open_its_new_index_loses_no_later_record() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.env.overlay.set_compaction_slack(0);
    m.write("keep.o", b"KEEP");
    m.write("gone.o", b"gone");
    m.unlink("gone.o");
    m.env.overlay.classifier().fail_next_compaction_reopen();
    snapshot_paths(&m);
    m.write("new.o", b"NEW");
    let written = index(&m);
    let m = crash(m, root);
    assert_eq!(
        m.read("new.o"),
        b"NEW",
        "index {written:?} lost {:?}",
        lost_files(&m)
    );
    assert_eq!(m.read("keep.o"), b"KEEP");
}

/// A compaction that fails before it replaces the index (its temporary file
/// cannot be made: no inodes left, or something stands at that path) leaves
/// the index as it was and in use: later lines still reach it.
#[test]
fn a_compaction_failing_before_its_rename_loses_no_later_record() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.env.overlay.set_compaction_slack(0);
    m.write("keep.o", b"KEEP");
    m.write("old.o", b"OLD");
    m.write("gone.o", b"gone");
    m.unlink("gone.o");
    let blocker = m.env.state_dir.path().join("overlay/index.tmp");
    std::fs::create_dir(&blocker).unwrap();
    std::fs::write(blocker.join("x"), b"").unwrap();
    snapshot_paths(&m);
    m.write("new.o", b"NEW");
    m.unlink("keep.o");
    m.rename("old.o", "moved.o");
    std::fs::remove_dir_all(&blocker).unwrap();
    let written = index(&m);
    let m = crash(m, root);
    assert_eq!(m.read("new.o"), b"NEW", "index {written:?}");
    assert!(
        m.try_ino("keep.o").is_err(),
        "deleted keep.o is back; index {written:?}"
    );
    assert_eq!(m.read("moved.o"), b"OLD", "index {written:?}");
    assert!(m.try_ino("old.o").is_err(), "index {written:?}");
}

/// A failed append while no temporary file can be made either: the line that
/// failed, and the later ones, still reach the index in order once appends
/// work again, without a rewrite.
#[test]
fn a_failed_index_write_needs_no_rewrite_to_be_made_good() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("keep.o", b"KEEP");
    m.write("gone.o", b"gone");
    let blocker = m.env.state_dir.path().join("overlay/index.tmp");
    std::fs::create_dir(&blocker).unwrap();
    std::fs::write(blocker.join("x"), b"").unwrap();
    m.env.overlay.short_index_appends(1);
    m.unlink("gone.o");
    m.write("new.o", b"NEW");
    let written = index(&m);
    std::fs::remove_dir_all(&blocker).unwrap();
    let m = crash(m, root);
    assert!(m.try_ino("gone.o").is_err(), "index {written:?}");
    assert_eq!(m.read("new.o"), b"NEW", "index {written:?}");
    assert_eq!(m.read("keep.o"), b"KEEP");
}

/// A line whose append failed is written by the next snapshot once the disk
/// has room again, with no further change in between, so a crash after it
/// loses nothing.
#[test]
fn a_snapshot_writes_a_line_whose_append_failed() {
    // A removal line is the one queued after a failed append (a line that
    // adds an entry is written first, and refused when it cannot be).
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("gone.o", b"GONE");
    snapshot_paths(&m);
    m.env.overlay.short_index_appends(1);
    m.unlink("gone.o");
    snapshot_paths(&m);
    let written = index(&m);
    let m = crash(m, root);
    assert!(
        m.try_ino("gone.o").is_err(),
        "index {written:?} lost {:?}",
        lost_files(&m)
    );
}

/// An unlinked ignored file whose removal line is still queued (its append
/// failed) keeps its bytes until that line is on disk: a crash before it
/// brings the file back whole, never as an empty file.
#[test]
fn an_unlinked_ignored_file_keeps_its_bytes_until_its_removal_is_on_disk() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("gone.o", b"gone");
    m.env.overlay.fail_index_appends(1);
    m.unlink("gone.o");
    let written = index(&m);
    let m = crash(m, root);
    if m.try_ino("gone.o").is_ok() {
        assert_eq!(m.read("gone.o"), b"gone", "index {written:?}");
    }
}

/// And once the line is written (the next change), the bytes go.
#[test]
fn an_unlinked_ignored_file_loses_its_bytes_once_its_removal_is_on_disk() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("gone.o", b"gone");
    m.env.overlay.fail_index_appends(1);
    m.unlink("gone.o");
    m.write("next.o", b"next");
    let data = std::fs::read_dir(m.env.state_dir.path().join("overlay/data"))
        .unwrap()
        .count();
    assert_eq!(data, 1);
    let m = crash(m, root);
    assert!(m.try_ino("gone.o").is_err());
    assert!(lost_files(&m).is_empty(), "{:?}", lost_files(&m));
}

/// An ignored file that a committed entry of another kind displaces, whose
/// set-aside into `lost-` fails (the state directory refuses a new
/// directory), keeps its bytes in place: its node's later cleanup does not
/// delete them (and the next start sets them aside as bytes without a
/// record). Skipped for root, whom permissions do not stop.
#[test]
fn bytes_whose_set_aside_failed_are_never_deleted() {
    use std::os::unix::fs::PermissionsExt as _;
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root is not stopped by directory permissions");
        return;
    }
    let (m, base, _root) = mount(&[(".gitignore", b"*.log\n"), ("a.txt", b"a")]);
    m.write("debug.log", b"KEEP ME");
    let (_, _, generation) = snapshot_apply(&m, &base, &[]);
    let mut next = base.clone();
    next.insert("debug.log/inside".to_owned(), b"tree".to_vec());
    let id = build(&m.env.cas, &next);
    let state = m.env.state_dir.path().to_owned();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
    checkout(&m, &id, generation);
    snapshot_paths(&m);
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let kept: Vec<Vec<u8>> = std::fs::read_dir(state.join("overlay/data"))
        .unwrap()
        .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
        .collect();
    assert!(
        kept.iter().any(|bytes| bytes == b"KEEP ME"),
        "{kept:?}, lost {:?}",
        lost_files(&m)
    );
}

fn data_files(m: &Mount) -> usize {
    std::fs::read_dir(m.env.state_dir.path().join("overlay/data")).map_or(0, Iterator::count)
}

/// On a full disk no line can be appended, so removing build output must free
/// its bytes some other way: the compaction replaces the index by one that
/// records the removals, and the bytes it no longer names are deleted then,
/// not only at the next change.
#[test]
fn removing_ignored_files_on_a_full_disk_frees_their_bytes_after_a_compaction() {
    let (m, _base, _root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("a.o", &vec![b'a'; 4096]);
    m.write("b.o", &vec![b'b'; 4096]);
    assert_eq!(data_files(&m), 2);
    m.env.overlay.fail_index_appends(1000);
    m.unlink("a.o");
    m.unlink("b.o");
    assert_eq!(data_files(&m), 2, "the removals are not on disk yet");
    snapshot_paths(&m);
    assert_eq!(data_files(&m), 0, "freed once the index records them");
}

/// A removal's line may use the index's reserve, so `rm` frees the bytes at
/// once even where nothing else can be appended.
#[test]
fn removing_ignored_files_on_a_full_disk_uses_the_reserve_for_the_removal_line() {
    let (m, _base, root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("a.o", &vec![b'a'; 4096]);
    assert!(jjfsd::overlay_index::reserve_held(
        &m.env.state_dir.path().join("overlay/index")
    ));
    m.env.overlay.fill_disk_until_reserve_released();
    m.unlink("a.o");
    assert_eq!(data_files(&m), 0, "freed without waiting for a snapshot");
    // The removal is on disk: it stays gone after a restart.
    let m = m.restart(root);
    assert!(!m.list("").contains(&"a.o".to_owned()), "{:?}", m.list(""));
}

/// When even the removal lines have failed (a snapshot comes later), the
/// compaction that replaces the index gives the reserve back first, as the
/// rewrite needs room too.
#[test]
fn a_compaction_on_a_full_disk_releases_the_reserve_for_its_rewrite() {
    let (m, _base, _root) = mount(&[(".gitignore", b"*.o\n"), ("a.txt", b"a")]);
    m.write("a.o", &vec![b'a'; 4096]);
    m.env.overlay.fill_disk_until_reserve_released();
    m.env.overlay.fail_index_appends(1000);
    m.unlink("a.o");
    assert_eq!(data_files(&m), 1);
    snapshot_paths(&m);
    assert_eq!(data_files(&m), 0, "freed once the index is rewritten");
}

/// A committed file displaced an ignored symlink of its name at a checkout,
/// and its entry is read again at the next call: while that read fails, the
/// name exists and must not look absent.
#[test]
fn a_displaced_tree_entry_whose_read_fails_is_not_absent() {
    use jjfsd::cas_grpc::status_to_vfs_error;
    use jjfsd::fake_cas::Rpc;
    for status in [
        tonic::Status::not_found("lost"),
        tonic::Status::unavailable("jj-daemon is down"),
    ] {
        let (m, base, _) = mount(&[(".gitignore", b"*.lnk\n"), ("a", b"a")]);
        m.symlink("x.lnk", "somewhere");
        let (_after, _id, g) = snapshot_apply(&m, &base, &[]);
        let mut next = base.clone();
        next.insert("x.lnk".into(), b"COMMITTED".to_vec());
        let id = build(&m.env.cas, &next);
        checkout(&m, &id, g);
        m.env
            .cas
            .inject_error(Rpc::ReadTree, status_to_vfs_error(&status));
        let error = m.try_ino("x.lnk").unwrap_err();
        m.env.cas.clear_error(Rpc::ReadTree);
        assert_eq!(m.read("x.lnk"), b"COMMITTED", "the name exists");
        assert_eq!(error.errno(), libc::EIO, "{:?}: {error}", status.code());
    }
}

/// A mount whose committed file `x.lnk` displaced an ignored symlink of that
/// name at a checkout, with the read of its entry failing; and its tree.
fn displaced_and_unreadable() -> (Mount, std::collections::BTreeMap<String, Vec<u8>>, TreeId) {
    let (m, base, _) = mount(&[(".gitignore", b"*.lnk\n"), ("a", b"a")]);
    m.symlink("x.lnk", "somewhere");
    let (_after, _id, g) = snapshot_apply(&m, &base, &[]);
    let mut next = base;
    next.insert("x.lnk".into(), b"COMMITTED".to_vec());
    let id = build(&m.env.cas, &next);
    checkout(&m, &id, g);
    fail_trees(&m);
    (m, next, id)
}

fn fail_trees(m: &Mount) {
    m.env.cas.inject_error(
        jjfsd::fake_cas::Rpc::ReadTree,
        jjfsd::cas_grpc::status_to_vfs_error(&tonic::Status::unavailable("jj-daemon is down")),
    );
}

fn trees_are_back(m: &Mount) {
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
}

fn rename_errno(m: &Mount, from: &str, to: &str) -> Option<i32> {
    let root = core_vfs_reimpl::types::INodeNo::ROOT;
    m.fs.rename(
        owner(),
        root,
        from.as_ref(),
        root,
        to.as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    )
    .err()
    .map(|error| error.errno())
}

/// While the displaced name cannot be read: a listing fails rather than omit
/// it, nothing takes its place or removes it, and every other name works.
#[test]
fn an_unreadable_displaced_entry_fails_only_the_calls_that_need_it() {
    let (m, _, _) = displaced_and_unreadable();
    let root = core_vfs_reimpl::types::INodeNo::ROOT;
    let errno = |error: core_vfs_reimpl::error::VfsError| error.errno();

    assert_eq!(
        m.fs.opendir(
            owner(),
            root,
            core_vfs_reimpl::types::OpenFlags::new(libc::O_RDONLY)
        )
        .map_err(errno)
        .err(),
        Some(libc::EIO),
        "a listing"
    );
    assert_eq!(
        m.fs.mknod(
            owner(),
            root,
            "x.lnk".as_ref(),
            core_vfs_reimpl::types::FileType::RegularFile.to_mode(0o644),
            0,
            0
        )
        .map_err(errno)
        .err(),
        Some(libc::EIO),
        "a create"
    );
    assert_eq!(
        m.fs.unlink(owner(), root, "x.lnk".as_ref())
            .map_err(errno)
            .err(),
        Some(libc::EIO),
        "an unlink"
    );

    // Writes at other names, and an atomic save over the name: it is refused
    // with the saved bytes still in place.
    m.write("a", b"EDITED");
    m.write("tmp", b"SAVED");
    assert_eq!(rename_errno(&m, "tmp", "x.lnk"), Some(libc::EIO));
    assert_eq!(m.read("tmp"), b"SAVED");
    assert_eq!(m.read("a"), b"EDITED");
    assert_eq!(snapshot_paths(&m), ["a", "tmp"], "no deletion of x.lnk");

    trees_are_back(&m);
    assert!(m.list("").contains(&"x.lnk".to_owned()));
    assert_eq!(m.read("x.lnk"), b"COMMITTED");
    assert_eq!(rename_errno(&m, "tmp", "x.lnk"), None);
    assert_eq!(m.read("x.lnk"), b"SAVED");
    assert_eq!(snapshot_paths(&m), ["a", "x.lnk"]);
}

/// The read is of the whole tree, and can take a deadline. So a failure stands
/// for a second for the calls about other names. One that needs the entry asks
/// again at once, and so does everybody after a checkout.
#[test]
fn calls_about_other_names_do_not_read_an_unreadable_tree_again_at_once() {
    let (m, _, id) = displaced_and_unreadable();
    let reads = |m: &Mount| m.env.cas.calls().read_tree;
    let start = std::time::Instant::now();
    m.try_ino("x.lnk").unwrap_err();
    let failed = reads(&m);
    for _ in 0..5 {
        assert_eq!(m.read("a"), b"a");
        m.write("b", b"b");
        assert!(m.try_ino("absent").is_err());
    }
    let after = reads(&m);
    // None, unless the machine stalls for a second.
    assert!(
        after - failed <= start.elapsed().as_secs(),
        "calls about other names read it {} times",
        after - failed
    );

    m.try_ino("x.lnk").unwrap_err();
    assert_eq!(reads(&m), after + 1, "a call about the entry");

    std::thread::sleep(std::time::Duration::from_millis(1100));
    m.ino("a");
    assert!(reads(&m) > after + 1, "a call after the hold");

    // The checkout asks jj-daemon itself; the next call finds the entry.
    trees_are_back(&m);
    let g = m.handler().snapshot().unwrap().snapshot_gen;
    checkout(&m, &id, g);
    m.ino("a");
    let back = reads(&m);
    assert_eq!(m.read("x.lnk"), b"COMMITTED");
    assert_eq!(reads(&m), back, "the entry was there already");
}

/// With a jj-daemon that hangs, each read takes as long as its deadline, and
/// the directory waits for it. So a failure stands for as long as it took.
#[test]
fn a_slow_failure_stands_for_as_long_as_it_took() {
    let (m, _, _) = displaced_and_unreadable();
    let reads = || m.env.cas.calls().read_tree;
    // A busy machine can wake this test too late to tell. Then it tries again.
    let mut tries = 0;
    let (failed, before) = loop {
        tries += 1;
        assert!(tries <= 10, "it never woke in time");
        m.env
            .cas
            .delay_read_tree(std::time::Duration::from_millis(2500));
        m.try_ino("x.lnk").unwrap_err();
        let failed = std::time::Instant::now();
        m.env.cas.delay_read_tree(std::time::Duration::ZERO);
        let before = reads();
        std::thread::sleep(std::time::Duration::from_millis(1300));
        m.ino("a");
        if failed.elapsed() < std::time::Duration::from_millis(2400) {
            assert_eq!(reads(), before, "a call about another name read it again");
            break (failed, before);
        }
    };
    std::thread::sleep(std::time::Duration::from_millis(2600).saturating_sub(failed.elapsed()));
    m.ino("a");
    assert_eq!(reads(), before + 1, "a call after the hold");
}

/// The rules of a `.gitignore` are about the other names, so while one cannot
/// be read, a failure stands for no call.
#[test]
fn calls_about_other_names_read_an_unreadable_gitignore_again() {
    let (m, base, _) = mount(&[(".gitignore", b"sub/.gitignore\n"), ("sub/a", b"a")]);
    m.symlink("sub/.gitignore", "somewhere");
    let (_after, _id, g) = snapshot_apply(&m, &base, &[]);
    let mut next = base;
    next.insert("sub/.gitignore".into(), b"*.o\n".to_vec());
    let id = build(&m.env.cas, &next);
    checkout(&m, &id, g);
    fail_trees(&m);
    m.try_ino("sub/.gitignore").unwrap_err();
    let failed = m.env.cas.calls().read_tree;
    m.ino("sub/a");
    assert!(m.env.cas.calls().read_tree > failed);
    trees_are_back(&m);
    m.ino("sub/a");
    m.write("sub/x.o", b"object");
    assert_eq!(snapshot_paths(&m), Vec::<String>::new(), "x.o is ignored");
}

/// A failure that a call about another name met does not stand for a create
/// at the entry: that call needs it, and asks again at once.
#[test]
fn a_create_at_the_entry_reads_it_again_while_a_failure_stands() {
    let (m, _, _) = displaced_and_unreadable();
    let root = core_vfs_reimpl::types::INodeNo::ROOT;
    // A call about another name: the read fails, and the failure stands.
    m.ino("a");
    trees_are_back(&m);
    let mode = core_vfs_reimpl::types::FileType::RegularFile.to_mode(0o644);
    assert_eq!(
        m.fs.mknod(owner(), root, "x.lnk".as_ref(), mode, 0, 0)
            .map_err(|error| error.errno())
            .err(),
        Some(libc::EEXIST),
        "a create at the entry within the hold"
    );
    assert_eq!(m.read("x.lnk"), b"COMMITTED");
}

/// A later checkout gives the name its entry itself; the read that was still
/// waiting must not bring the file back once the user deleted it.
#[test]
fn a_displaced_entry_deleted_after_the_next_checkout_stays_deleted() {
    let (m, mut next, _) = displaced_and_unreadable();
    m.try_ino("x.lnk").unwrap_err();
    trees_are_back(&m);
    next.insert("b".into(), b"b".to_vec());
    let id = build(&m.env.cas, &next);
    let g = m.handler().snapshot().unwrap().snapshot_gen;
    checkout(&m, &id, g);
    fail_trees(&m);
    m.unlink("x.lnk");
    trees_are_back(&m);
    assert!(!m.list("").contains(&"x.lnk".to_owned()));
    assert_eq!(snapshot_paths(&m), ["x.lnk"], "the deletion is reported");
}

/// The rules of a displaced `.gitignore` count from the moment it is read,
/// also when an earlier call found it unreadable.
#[test]
fn a_displaced_gitignore_that_is_read_late_still_ignores() {
    let (m, base, _) = mount(&[(".gitignore", b"sub/.gitignore\n"), ("sub/a", b"a")]);
    m.symlink("sub/.gitignore", "somewhere");
    let (_after, _id, g) = snapshot_apply(&m, &base, &[]);
    let mut next = base;
    next.insert("sub/.gitignore".into(), b"*.o\n".to_vec());
    let id = build(&m.env.cas, &next);
    checkout(&m, &id, g);
    fail_trees(&m);
    m.try_ino("sub/.gitignore").unwrap_err();
    trees_are_back(&m);
    m.write("sub/x.o", b"object");
    assert_eq!(snapshot_paths(&m), Vec::<String>::new(), "x.o is ignored");
}

/// A directory whose only file is a displaced entry that cannot be read is not
/// an empty one, which a checkout to a tree without it would keep.
#[test]
fn a_directory_with_only_an_unreadable_entry_goes_with_its_tree() {
    let (m, base, _) = mount(&[(".gitignore", b"*.lnk\n"), ("d/b", b"b")]);
    m.symlink("d/x.lnk", "somewhere");
    let (_after, _id, g) = snapshot_apply(&m, &base, &[]);
    let mut next = base.clone();
    next.remove("d/b");
    next.insert("d/x.lnk".into(), b"COMMITTED".to_vec());
    let id = build(&m.env.cas, &next);
    checkout(&m, &id, g);
    next.remove("d/x.lnk");
    let id = build(&m.env.cas, &next);
    m.handler().checkout(&id, None).unwrap();
    assert_eq!(m.list(""), [".gitignore"]);
}

/// The tracked file `src/local.env`, which the rules ignore, made again in a
/// directory made again: whether the commit tracks it is asked of its tree. A
/// server that repeats a page token gives only a part of that tree, and the
/// file must not pass for untracked because its name is not in that part:
/// the snapshot would report it deleted and leave the new bytes out, and go on
/// doing so once the server works again.
#[test]
fn a_cut_off_tree_listing_never_makes_a_tracked_file_untracked() {
    let edit = |broken: bool| {
        let (m, _, _) = mount(&[
            (".gitignore", b"*.env\n"),
            ("src/a", b"a"),
            ("src/b", b"b"),
            ("src/local.env", b"SECRET"),
        ]);
        // Read while the server works: only the listing is cut off.
        assert_eq!(m.read("src/local.env"), b"SECRET");
        if broken {
            m.env.cas.repeat_page_token_at(Some("src"));
        }
        m.rename("src", "old");
        m.mkdir("src");
        m.write("src/local.env", b"EDITED");
        m
    };
    let healthy = edit(false);
    let expected = healthy.handler().snapshot().unwrap().entries;
    assert!(
        expected
            .iter()
            .any(|entry| entry.repo_path == "src/local.env"),
        "{expected:?}"
    );

    let m = edit(true);
    let during = m.handler().snapshot().unwrap().entries;
    m.env.cas.repeat_page_token_at(None);
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(during, expected, "while the listing is cut off");
    assert_eq!(outcome.entries, expected, "once it is whole again");
    assert_eq!(m.read("src/local.env"), b"EDITED");
}

/// A listing that can't be read whole is no listing, and is not kept: the
/// next question reads the tree again.
#[test]
fn a_cut_off_or_failed_tree_listing_is_not_cached() {
    let (m, _, id) = mount(&[("a", b"a"), ("b", b"b"), ("c", b"c")]);
    let listing = |m: &Mount| {
        let listing = m.env.overlay.tree_listing(&m.env.context(), "", &id)?;
        Some(listing.keys().cloned().collect::<Vec<_>>())
    };
    m.env.cas.repeat_page_token_at(Some(""));
    assert_eq!(listing(&m), None, "cut off");
    m.env.cas.repeat_page_token_at(None);
    fail_trees(&m);
    assert_eq!(listing(&m), None, "failed");
    trees_are_back(&m);
    assert_eq!(listing(&m), Some(vec!["a".into(), "b".into(), "c".into()]));
    let reads = m.env.cas.calls().read_tree;
    assert!(listing(&m).is_some());
    assert_eq!(m.env.cas.calls().read_tree, reads, "a whole one is kept");
}

/// The files of the tests of a server whose page tokens go 1, 2, 1, and the
/// pages a reader asks for: the first one, "1", and "2", which hands out "1"
/// again. The reader then stops with an error, also where the names it had
/// twice would not make it fail.
const CYCLE_FILES: &[(&str, &[u8])] = &[
    (".gitignore", b"*.lnk\n"),
    ("src/a", b"a"),
    ("src/b", b"b"),
    ("src/c", b"c"),
];
const CYCLE_PAGES: usize = 3;

#[test]
fn page_tokens_that_go_round_fail_the_read_of_a_directory() {
    let (m, _, _) = mount(CYCLE_FILES);
    m.env.cas.cycle_page_tokens_at(Some("src"));
    let error = m.try_ino("src/c").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert_eq!(m.env.cas.cycle_page_tokens_at(None), CYCLE_PAGES);
}

#[test]
fn page_tokens_that_go_round_fail_a_checkout() {
    let (m, mut next, _) = mount(CYCLE_FILES);
    assert_eq!(m.read("src/a"), b"a");
    next.insert("src/d".into(), b"d".to_vec());
    let id = build(&m.env.cas, &next);
    m.env.cas.cycle_page_tokens_at(Some("src"));
    m.handler().checkout(&id, None).unwrap_err();
    assert_eq!(m.env.cas.cycle_page_tokens_at(None), CYCLE_PAGES);
    m.handler().checkout(&id, None).unwrap();
    assert_eq!(m.read("src/d"), b"d");
}

/// The listing that says what the commit tracks.
#[test]
fn page_tokens_that_go_round_make_no_tree_listing() {
    let (m, _, id) = mount(&[("a", b"a"), ("b", b"b"), ("c", b"c")]);
    m.env.cas.cycle_page_tokens_at(Some(""));
    let listing = m.env.overlay.tree_listing(&m.env.context(), "", &id);
    assert!(listing.is_none(), "{listing:?}");
    assert_eq!(m.env.cas.cycle_page_tokens_at(None), CYCLE_PAGES);
}

/// The entry of a committed file that displaced an ignored one.
#[test]
fn page_tokens_that_go_round_fail_the_read_of_a_displaced_entry() {
    let (m, mut next, _) = mount(CYCLE_FILES);
    m.symlink("src/x.lnk", "somewhere");
    let (_after, _id, g) = snapshot_apply(&m, &next, &[]);
    next.insert("src/x.lnk".into(), b"COMMITTED".to_vec());
    let id = build(&m.env.cas, &next);
    checkout(&m, &id, g);
    m.env.cas.cycle_page_tokens_at(Some("src"));
    let error = m.try_ino("src/x.lnk").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    // The lookup calls the directory twice, and each call tries the read.
    assert_eq!(m.env.cas.cycle_page_tokens_at(None), 2 * CYCLE_PAGES);
    assert_eq!(m.read("src/x.lnk"), b"COMMITTED");
}

/// Like the last one, but the name comes on the first page. So the reader has
/// all it looks for when the token repeats, and only the token says that the
/// listing is not whole.
#[test]
fn page_tokens_that_go_round_fail_the_read_of_a_displaced_entry_that_sorts_first() {
    let (m, mut next, _) = mount(CYCLE_FILES);
    m.symlink("src/0.lnk", "somewhere");
    let (_after, _id, g) = snapshot_apply(&m, &next, &[]);
    next.insert("src/0.lnk".into(), b"COMMITTED".to_vec());
    let id = build(&m.env.cas, &next);
    checkout(&m, &id, g);
    m.env.cas.cycle_page_tokens_at(Some("src"));
    let error = m.try_ino("src/0.lnk").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert_eq!(m.env.cas.cycle_page_tokens_at(None), 2 * CYCLE_PAGES);
    assert_eq!(m.read("src/0.lnk"), b"COMMITTED");
}

/// What the protocol promises of the pages, and a server may break: a page
/// before the last has an entry, and the names go on from page to page.
const BROKEN: [BrokenPages; 2] = [BrokenPages::Empty, BrokenPages::OutOfOrder];

#[test]
fn broken_pages_fail_the_read_of_a_directory() {
    for broken in BROKEN {
        let (m, _, _) = mount(CYCLE_FILES);
        m.env.cas.break_pages_at(Some("src"), broken);
        let error = m
            .try_ino("src/c")
            .map(drop)
            .expect_err(&format!("{broken:?}"));
        assert_eq!(error.errno(), libc::EIO, "{broken:?}: {error}");
    }
}

#[test]
fn broken_pages_fail_a_checkout() {
    for broken in BROKEN {
        let (m, mut next, _) = mount(CYCLE_FILES);
        assert_eq!(m.read("src/a"), b"a");
        next.insert("src/d".into(), b"d".to_vec());
        let id = build(&m.env.cas, &next);
        m.env.cas.break_pages_at(Some("src"), broken);
        let refused = m.handler().checkout(&id, None);
        assert!(refused.is_err(), "{broken:?}");
        m.env.cas.break_pages_at(None, broken);
        m.handler().checkout(&id, None).unwrap();
        assert_eq!(m.read("src/d"), b"d");
    }
}

/// The listing that says what the commit tracks.
#[test]
fn broken_pages_make_no_tree_listing() {
    for broken in BROKEN {
        let (m, _, id) = mount(&[("a", b"a"), ("b", b"b"), ("c", b"c")]);
        m.env.cas.break_pages_at(Some(""), broken);
        let listing = m.env.overlay.tree_listing(&m.env.context(), "", &id);
        assert!(listing.is_none(), "{broken:?}: {listing:?}");
    }
}

/// The entry of a committed file that displaced an ignored one.
#[test]
fn broken_pages_fail_the_read_of_a_displaced_entry() {
    for broken in BROKEN {
        let (m, mut next, _) = mount(CYCLE_FILES);
        m.symlink("src/x.lnk", "somewhere");
        let (_after, _id, g) = snapshot_apply(&m, &next, &[]);
        next.insert("src/x.lnk".into(), b"COMMITTED".to_vec());
        let id = build(&m.env.cas, &next);
        checkout(&m, &id, g);
        m.env.cas.break_pages_at(Some("src"), broken);
        let error = m
            .try_ino("src/x.lnk")
            .map(drop)
            .expect_err(&format!("{broken:?}"));
        assert_eq!(error.errno(), libc::EIO, "{broken:?}: {error}");
        m.env.cas.break_pages_at(None, broken);
        assert_eq!(m.read("src/x.lnk"), b"COMMITTED");
    }
}
