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

//! A name of a hard link that has not come back yet after a restart, because
//! its directory could not be read. Its bytes are only in the state directory,
//! and only the index says whose they are.
//!
//! The default dispatcher brings such a name back with the next snapshot,
//! `core_backends` with the first call that can read the directory. So these
//! say what the linked tests in `write_overlay_links` do, but look at no
//! directory before the operation that they are about.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::time::Duration;

use crate::cas::TreeId;
use crate::control::ControlHandler as _;
use crate::error::VfsError;
use crate::fake_cas::Rpc;
use crate::filesystem::Filesystem as _;
use crate::types::INodeNo;
use crate::types::RenameFlags;
use crate::write_support::owner;
use crate::write_support_control::entry;
use crate::write_support_dirs::Mount;
use crate::write_support_dirs::file;
use crate::write_support_dirs::fixture_with_rules;
use crate::write_support_dirs::tree;

const RULES: &str = "*.o\ntarget/\n";

/// `target/a.o` is there, and nothing can read `src`, which has the other name
/// of the file, `src/x.o`.
fn start_while_src_is_unreadable() -> (Mount, TreeId) {
    let (cas, root) = fixture_with_rules(RULES);
    let m = Mount::new(cas.clone(), root.clone());
    m.mkdir("target");
    m.write("target/a.o", b"object");
    m.link("target/a.o", "src/x.o").unwrap();
    cas.inject_error_at(Rpc::ReadTree, "src", VfsError::unavailable("it is down"));
    let m = m.restart(root.clone());
    assert_eq!(m.read("target/a.o"), b"object");
    assert_eq!(m.attr("target/a.o").nlink, 1, "src/x.o is back already");
    (m, root)
}

fn src_is_readable_again(m: &Mount) {
    m.env.cas.clear_error(Rpc::ReadTree);
    // A failed read is retried after a pause.
    std::thread::sleep(Duration::from_millis(1100));
}

/// The same, but nothing has read `src` since it can be read again.
fn restart_with_a_waiting_name() -> (Mount, TreeId) {
    let (m, root) = start_while_src_is_unreadable();
    src_is_readable_again(&m);
    (m, root)
}

/// The tree with `src/x.o`, or without `src`.
fn tree_where_src(m: &Mount, has_the_name: bool) -> TreeId {
    let cas = &m.env.cas;
    let mut entries = vec![
        file(".gitignore", cas.insert_file(RULES.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
    ];
    if has_the_name {
        let src = vec![
            file("lib.rs", cas.insert_file(b"lib")),
            file("x.o", cas.insert_file(b"tracked")),
        ];
        entries.push(tree("src", cas.insert_tree(src)));
    }
    cas.insert_tree(entries)
}

fn reported(m: &Mount) -> Vec<String> {
    let entries = m.handler().snapshot().unwrap().entries;
    entries.into_iter().map(|entry| entry.repo_path).collect()
}

fn data_files(m: &Mount) -> Vec<Vec<u8>> {
    let dir = m.env.state_dir.path().join("overlay/data");
    let files = std::fs::read_dir(dir).unwrap();
    files
        .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
        .collect()
}

/// The bytes of every file in `lost-*`.
fn set_aside(m: &Mount) -> Vec<Vec<u8>> {
    fn walk(dir: &Path, found: &mut Vec<Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, found);
            } else {
                found.push(std::fs::read(&path).unwrap());
            }
        }
    }
    let mut found = Vec::new();
    let state = m.env.state_dir.path();
    for lost in crate::write_support_crash::lost(state) {
        walk(&state.join(lost), &mut found);
    }
    found
}

/// Without a link to it in sight, the live name would take the bytes along to a
/// path that a snapshot uploads.
#[test]
fn a_live_name_is_not_renamed_to_a_visible_path() {
    let (m, root) = restart_with_a_waiting_name();
    let (target, top) = (m.ino("target"), INodeNo::ROOT);
    let (from, to) = ("a.o".as_ref(), "visible.rs".as_ref());
    let moved =
        m.fs.rename(owner(), target, from, top, to, RenameFlags::new(0));
    assert_eq!(moved.unwrap_err().errno(), libc::EXDEV);
    assert_eq!(m.read("target/a.o"), b"object");
    assert!(m.try_ino("visible.rs").is_err());
    assert_eq!(reported(&m), [""; 0]);
    let m = m.crash(root);
    assert_eq!(m.ino("src/x.o"), m.ino("target/a.o"));
}

/// It has the bytes that the commit has, and the other name keeps its own.
#[test]
fn a_checkout_that_tracks_the_name_leaves_the_other_name_alone() {
    let (m, _) = restart_with_a_waiting_name();
    let tree = tree_where_src(&m, true);
    m.handler().checkout(&tree, None).unwrap();
    let as_left = |m: &Mount| {
        assert_eq!(m.read("src/x.o"), b"tracked");
        assert_eq!(m.read("target/a.o"), b"object");
        assert_eq!(m.attr("target/a.o").nlink, 1);
        assert_eq!(reported(m), [""; 0]);
    };
    as_left(&m);
    let m = m.crash(tree);
    as_left(&m);
}

/// The last name of the file. A checkout that follows a snapshot takes its
/// path: the bytes are a change there or in `lost-*`, never gone.
#[test]
fn a_checkout_that_tracks_the_last_name_keeps_the_bytes() {
    let (m, _) = restart_with_a_waiting_name();
    m.unlink("target/a.o");
    let tree = tree_where_src(&m, true);
    let generation = m.env.overlay.current_generation();
    m.handler().checkout(&tree, Some(generation)).unwrap();
    let kept = |m: &Mount| {
        let shown = m.read("src/x.o");
        if shown == b"object" {
            assert_eq!(reported(m), ["src/x.o"]);
        } else {
            assert_eq!(shown, b"tracked");
            assert_eq!(reported(m), [""; 0]);
            assert!(set_aside(m).contains(&b"object".to_vec()));
        }
    };
    kept(&m);
    kept(&m.crash(tree));
}

/// The same with a checkout that nobody took a snapshot for: it is asked to
/// change nothing that a program made, so the bytes show as a change.
#[test]
fn a_strict_checkout_that_tracks_the_last_name_shows_its_bytes_as_a_change() {
    let (m, _) = restart_with_a_waiting_name();
    m.unlink("target/a.o");
    let tree = tree_where_src(&m, true);
    m.handler().checkout(&tree, None).unwrap();
    assert_eq!(m.read("src/x.o"), b"object");
    let entries = m.handler().snapshot().unwrap().entries;
    let object = entry::file("src/x.o", m.env.cas.insert_file(b"object"));
    assert_eq!(entries, [object]);
}

#[test]
fn a_checkout_that_removes_the_directory_of_the_last_name_keeps_the_bytes() {
    let (m, _) = restart_with_a_waiting_name();
    m.unlink("target/a.o");
    let tree = tree_where_src(&m, false);
    let generation = m.env.overlay.current_generation();
    m.handler().checkout(&tree, Some(generation)).unwrap();
    let kept = |m: &Mount| {
        let shown = m.list("").contains(&"src".to_owned()) && m.read("src/x.o") == b"object";
        assert!(shown || set_aside(m).contains(&b"object".to_vec()));
        assert_eq!(reported(m), [""; 0]);
    };
    kept(&m);
    kept(&m.crash(tree));
}

/// What cannot be looked at cannot be moved to `lost-*` either.
#[test]
fn bytes_that_cannot_be_looked_at_during_a_checkout_are_not_lost() {
    // Root reads through the mode.
    if rustix::process::geteuid().is_root() {
        return;
    }
    let (m, _) = restart_with_a_waiting_name();
    m.unlink("target/a.o");
    let tree = tree_where_src(&m, true);
    let generation = m.env.overlay.current_generation();
    let data = m.env.state_dir.path().join("overlay/data");
    let set_mode = |mode| {
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o000);
    let checkout = m.handler().checkout(&tree, Some(generation));
    set_mode(0o700);
    checkout.expect("the checkout goes through");
    assert_eq!(m.handler().current_root(), tree);
    let there = |m: &Mount| data_files(m).into_iter().chain(set_aside(m));
    assert!(there(&m).any(|bytes| bytes == b"object"));
    let m = m.crash(tree);
    let shown = m.read("src/x.o");
    let kept = shown == b"object" || set_aside(&m).contains(&b"object".to_vec());
    assert!(kept, "{shown:?}, {:?}", data_files(&m));
}

#[test]
fn the_last_name_never_takes_the_bytes_from_who_has_the_removed_one_open() {
    let (m, _) = restart_with_a_waiting_name();
    let (ino, fh) = m.open_write("target/a.o");
    m.unlink("target/a.o");
    assert_eq!(reported(&m), [""; 0]);
    assert_eq!(m.read("src/x.o"), b"object");
    m.unlink("src/x.o");
    // Gives up every reference while the file is open, as at the end of a
    // mount: only the open handle keeps the bytes. Then waits for the job.
    m.fs.forget(ino, u64::MAX);
    m.fs.forget_removed(owner(), Vec::new());
    assert_eq!(m.fs.read(owner(), ino, fh, 0, 100).unwrap(), b"object");
    assert_eq!(data_files(&m), [b"object".to_vec()]);
    m.fs.release(owner(), ino, fh).unwrap();
    m.fs.forget_removed(owner(), Vec::new());
    assert_eq!(data_files(&m), [b""; 0]);
}

#[test]
fn the_name_comes_back_where_its_directory_was_renamed_to() {
    let (m, root) = restart_with_a_waiting_name();
    m.rename("src", "src2");
    assert_eq!(m.read("src2/x.o"), b"object");
    assert_eq!(m.ino("src2/x.o"), m.ino("target/a.o"));
    let paths = reported(&m);
    assert!(!paths.iter().any(|path| path.ends_with("x.o")), "{paths:?}");
    // The commit does not have the rename, so its record alone says where.
    let m = m.crash(root);
    assert_eq!(m.read("src2/x.o"), b"object");
    assert_eq!(m.ino("src2/x.o"), m.ino("target/a.o"));
}

/// An operation in the directory while it still cannot be read.
#[test]
fn an_operation_beside_a_name_that_cannot_come_back_changes_nothing() {
    let (m, _) = start_while_src_is_unreadable();
    m.write("b.o", b"other");
    let (top, src) = (INodeNo::ROOT, m.ino("src"));
    let (name, plain) = ("x.o".as_ref(), RenameFlags::new(0));
    let refused = [
        m.fs.unlink(owner(), src, name),
        m.fs.rename(owner(), top, "b.o".as_ref(), src, name, plain),
        m.fs.rename(owner(), src, name, top, "c.o".as_ref(), plain),
        m.fs.link(owner(), m.ino("b.o"), src, name).map(drop),
        m.fs.symlink(owner(), src, name, "a.txt".as_ref()).map(drop),
        m.fs.mkdir(owner(), src, name, 0o755, 0).map(drop),
    ];
    for (at, refused) in refused.into_iter().enumerate() {
        assert_eq!(refused.unwrap_err().errno(), libc::EIO, "{at}");
    }
    assert_eq!(m.read("b.o"), b"other");
    src_is_readable_again(&m);
    assert_eq!(m.read("src/x.o"), b"object");
    assert_eq!(m.ino("src/x.o"), m.ino("target/a.o"));
    assert_eq!(
        m.list(""),
        [".gitignore", "a.txt", "b.o", "link", "src", "target"]
    );
}

/// New rules show the name that is there, while the other one cannot be read.
#[test]
fn a_rule_that_shows_the_other_name_reports_no_ignored_one() {
    let (m, _) = restart_with_a_waiting_name();
    m.write(".gitignore", b"x.o\n");
    let object = m.env.cas.insert_file(b"object");
    let entries = m.handler().snapshot().unwrap().entries;
    assert!(
        entries.contains(&entry::file("target/a.o", object)),
        "{entries:?}"
    );
    assert!(!entries.iter().any(|entry| entry.repo_path == "src/x.o"));
    // Each has a file of its own now, or a write to the ignored one would
    // change the visible one unseen.
    assert_ne!(m.ino("src/x.o"), m.ino("target/a.o"));
    m.write("src/x.o", b"PRIVATE");
    assert_eq!(m.read("target/a.o"), b"object");
    let paths = reported(&m);
    assert!(!paths.contains(&"src/x.o".to_owned()), "{paths:?}");
}
