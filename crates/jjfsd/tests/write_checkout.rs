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

//! Checkout (package A6c): retiring what a snapshot saw, keeping later
//! changes, `DIRTY` on a strict checkout, empty directories, open files and
//! kernel invalidations.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;

use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::filesystem::InvalidationNotifier;
use core_vfs_reimpl::types::INodeNo;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlFailure;
use jjfsd::control::ControlHandler as _;
use jjfsd::overlay::CheckoutPhase;
use write_support::owner;
use write_support_control::entry;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::symlink;
use write_support_dirs::tree;

/// The fixture's root with `a.txt` and `src/main.rs` replaced.
fn root_with(m: &Mount, a: &[u8], main: &[u8]) -> TreeId {
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(main)),
        tree("deep", deep),
    ]);
    cas.insert_tree(vec![
        file("a.txt", cas.insert_file(a)),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

#[test]
fn checkout_retires_older_entries_and_keeps_newer_ones() {
    let m = Mount::fixture();
    m.write("a.txt", b"v1");
    let outcome = m.handler().snapshot().unwrap();
    m.write("src/new.rs", b"later");

    let new_root = root_with(&m, b"v1", b"main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();

    assert_eq!(m.handler().current_root(), new_root);
    assert_eq!(m.read("a.txt"), b"v1");
    assert_eq!(m.read("src/new.rs"), b"later");
    let next = m.handler().snapshot().unwrap();
    assert_eq!(next.base_root_tree_id, new_root);
    assert_eq!(
        next.entries,
        vec![entry::file("src/new.rs", m.env.cas.insert_file(b"later"))]
    );
    // The retired file is clean again and its staging file is gone.
    assert_eq!(staging_files(&m).len(), 1, "only src/new.rs stays staged");
}

/// Once a shutdown closed checkouts, a checkout retires nothing: the write
/// keeps its staging file and stays dirty, since no answer would reach
/// jj-daemon to publish what the checkout records.
#[test]
fn a_checkout_after_the_shutdown_closed_checkouts_retires_nothing() {
    let m = Mount::fixture();
    let old_root = m.handler().current_root();
    m.write("a.txt", b"v1");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(m.env.overlay.close_checkouts(), CheckoutPhase::Idle);

    let new_root = root_with(&m, b"v1", b"main");
    let failure = m
        .handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap_err();
    assert!(
        matches!(failure, ControlFailure::Internal(_)),
        "{failure:?}"
    );
    assert!(!m.env.overlay.is_checkout_applying());
    assert_eq!(m.handler().current_root(), old_root);
    assert_eq!(m.read("a.txt"), b"v1");
    assert_eq!(staging_files(&m).len(), 1, "a.txt keeps its staging file");
    assert!(m.handler().has_dirty_entries());
}

/// A shutdown tells a checkout that retired its entries, whose answer may
/// still be on its way, from one still reading trees, which retires nothing
/// once checkouts are closed; the next snapshot means that answer has gone.
#[test]
fn the_checkout_phase_tracks_what_a_shutdown_must_wait_for() {
    let m = Mount::fixture();
    assert_eq!(m.env.overlay.checkout_phase(), CheckoutPhase::Idle);
    m.write("a.txt", b"v1");
    let outcome = m.handler().snapshot().unwrap();
    let new_root = root_with(&m, b"v1", b"main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.env.overlay.checkout_phase(), CheckoutPhase::Retired);
    m.handler().snapshot().unwrap();
    assert_eq!(m.env.overlay.checkout_phase(), CheckoutPhase::Idle);

    // A failed checkout ends its phase too.
    let missing = TreeId::new(b"missing".to_vec());
    m.handler().checkout(&missing, None).unwrap_err();
    assert_eq!(m.env.overlay.checkout_phase(), CheckoutPhase::Idle);
}

#[test]
fn a_strict_checkout_of_a_dirty_workspace_fails_and_changes_nothing() {
    let m = Mount::fixture();
    let old_root = m.handler().current_root();
    m.write("a.txt", b"dirty");
    let other = root_with(&m, b"other", b"main");
    let failure = m.handler().checkout(&other, None).unwrap_err();
    assert!(matches!(failure, ControlFailure::Dirty(_)), "{failure:?}");
    assert_eq!(m.handler().current_root(), old_root);
    assert_eq!(m.read("a.txt"), b"dirty");
}

#[test]
fn a_strict_checkout_of_a_clean_workspace_shows_the_new_tree() {
    let m = Mount::fixture();
    // Hydrate and read first, so the old content is cached in the nodes.
    assert_eq!(m.read("a.txt"), b"alpha");
    assert_eq!(m.read("src/main.rs"), b"main");
    let a = m.ino("a.txt");
    let src = m.ino("src");

    let other = root_with(&m, b"other alpha", b"other main");
    m.handler().checkout(&other, None).unwrap();
    assert_eq!(m.read("a.txt"), b"other alpha");
    assert_eq!(m.read("src/main.rs"), b"other main");
    // Live inodes that kept their path keep their number.
    assert_eq!(m.ino("a.txt"), a);
    assert_eq!(m.ino("src"), src);
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
}

#[test]
fn checkout_removes_and_adds_entries() {
    let m = Mount::fixture();
    assert_eq!(m.list(""), ["a.txt", "link", "src"]);
    let cas = &m.env.cas;
    let other = cas.insert_tree(vec![
        file("b.txt", cas.insert_file(b"bee")),
        tree(
            "src",
            cas.insert_tree(vec![file("only.rs", cas.insert_file(b"o"))]),
        ),
    ]);
    m.handler().checkout(&other, None).unwrap();
    assert_eq!(m.list(""), ["b.txt", "src"]);
    assert_eq!(m.list("src"), ["only.rs"]);
    assert_eq!(m.read("b.txt"), b"bee");
    assert!(m.try_ino("a.txt").is_err());
}

#[test]
fn empty_directories_survive_checkouts() {
    let m = Mount::fixture();
    m.mkdir("empty");
    m.mkdir("out");
    m.mkdir("out/obj");
    let outcome = m.handler().snapshot().unwrap();
    assert!(outcome.entries.is_empty());
    let root = m.handler().current_root();
    m.handler()
        .checkout(&root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.list(""), ["a.txt", "empty", "link", "out", "src"]);

    // Not dirty: a strict checkout to another tree goes through and keeps
    // them.
    let other = root_with(&m, b"other", b"main");
    m.handler().checkout(&other, None).unwrap();
    assert_eq!(m.list(""), ["a.txt", "empty", "link", "out", "src"]);
    assert_eq!(m.list("out"), ["obj"]);
    assert_eq!(m.read("a.txt"), b"other");

    // A file put in one later is reported again.
    m.write("empty/f", b"f");
    assert_eq!(
        m.handler().snapshot().unwrap().entries,
        vec![entry::file("empty/f", m.env.cas.insert_file(b"f"))]
    );
}

#[test]
fn an_emptied_directory_survives_its_checkout() {
    let m = Mount::fixture();
    m.unlink("src/deep/x");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(outcome.entries, vec![entry::deleted("src/deep/x")]);
    let cas = &m.env.cas;
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
    ]);
    let new_root = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.list("src"), ["deep", "lib.rs", "main.rs"]);
    assert!(m.list("src/deep").is_empty());
    assert!(!m.handler().has_dirty_entries());
}

#[test]
fn a_directory_rename_is_retired() {
    let m = Mount::fixture();
    m.list("src");
    m.rename("src", "lib");
    let outcome = m.handler().snapshot().unwrap();
    let cas = &m.env.cas;
    let src = match &outcome.entries[0].kind {
        jjfsd::control::ChangedEntryKind::Tree { tree_id } => tree_id.clone(),
        other => panic!("{other:?}"),
    };
    let new_root = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree("lib", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.list(""), ["a.txt", "lib", "link"]);
    assert_eq!(m.read("lib/main.rs"), b"main");
    assert!(m.changes("").is_empty());
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
}

#[test]
fn an_open_file_reads_its_committed_content_after_retiring() {
    let m = Mount::fixture();
    let (ino, fh) = m.open_write("a.txt");
    m.fs.write(owner(), ino, fh, 0, b"ALPHA").unwrap();
    let outcome = m.handler().snapshot().unwrap();
    let new_root = root_with(&m, b"ALPHA", b"main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.fs.read(owner(), ino, fh, 0, 64).unwrap(), b"ALPHA");
    m.fs.write(owner(), ino, fh, 5, b"!").unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
    assert_eq!(m.read("a.txt"), b"ALPHA!");
}

#[derive(Default)]
struct Recorder {
    entries: Mutex<Vec<(INodeNo, OsString)>>,
    inodes: Mutex<Vec<INodeNo>>,
    /// Every `inval_inode` with a non-negative offset: the ones that drop
    /// cached pages, not only attributes.
    pages: Mutex<Vec<INodeNo>>,
}

impl InvalidationNotifier for Recorder {
    fn inval_entry(&self, parent: INodeNo, name: &std::ffi::OsStr) -> VfsResult<()> {
        self.entries.lock().unwrap().push((parent, name.to_owned()));
        Ok(())
    }

    fn inval_inode(&self, ino: INodeNo, offset: i64, _len: i64) -> VfsResult<()> {
        self.inodes.lock().unwrap().push(ino);
        if offset >= 0 {
            self.pages.lock().unwrap().push(ino);
        }
        Ok(())
    }
}

#[test]
fn checkout_invalidates_only_what_changed() {
    let m = Mount::fixture();
    let recorder = Arc::new(Recorder::default());
    m.fs.set_notifier(recorder.clone());
    m.read("a.txt");
    m.read("src/lib.rs");
    m.read("src/main.rs");
    let a = m.ino("a.txt");
    let lib = m.ino("src/lib.rs");
    let main = m.ino("src/main.rs");

    let other = root_with(&m, b"alpha", b"other main");
    m.handler().checkout(&other, None).unwrap();
    let inodes = recorder.inodes.lock().unwrap().clone();
    assert!(inodes.contains(&main), "{inodes:?}");
    assert!(!inodes.contains(&a), "{inodes:?}");
    assert!(!inodes.contains(&lib), "{inodes:?}");
    assert_eq!(m.read("src/main.rs"), b"other main");
}

/// An `O_APPEND` write that the kernel placed before jjfsd's end of file
/// goes to the end, and the kernel's cached pages and size for it are
/// dropped once the write is answered.
#[test]
fn an_append_at_a_stale_offset_is_moved_and_invalidated() {
    let m = Mount::fixture();
    let recorder = Arc::new(Recorder::default());
    m.fs.set_notifier(recorder.clone());
    let (ino, fh) = m.open_write("a.txt");
    // "alpha" is 5 bytes; the kernel thinks it is 2.
    m.fs.append(owner(), ino, fh, 2, b"!").unwrap();
    m.fs.append(owner(), ino, fh, 6, b"?").unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
    assert_eq!(m.read("a.txt"), b"alpha!?");
    // Sent from another thread, after the write's reply.
    for _ in 0..100 {
        if !recorder.inodes.lock().unwrap().is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    let sent = recorder.inodes.lock().unwrap().clone();
    assert_eq!(sent, [ino], "only the moved append");
}

fn staging_files(m: &Mount) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(m.env.state_dir.path().join("staging"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

/// A mount whose root carries A5's `.jj` marker.
fn marker_mount() -> Mount {
    let (cas, root) = write_support_dirs::fixture();
    let marker = jjfsd::marker::MarkerConfig {
        daemon_socket: std::path::PathBuf::from("/run/jj-daemon/daemon.sock"),
        workspace: write_support::workspace(),
    };
    Mount::with_marker(cas, root, marker)
}

#[test]
fn the_marker_is_never_snapshotted_moved_or_lost() {
    let m = marker_mount();
    assert_eq!(m.list(""), [".jj", "a.txt", "link", "src"]);
    let root = INodeNo::ROOT;
    let error = m.fs.unlink(owner(), root, ".jj".as_ref()).unwrap_err();
    assert!(
        matches!(error.errno(), libc::EPERM | libc::EISDIR),
        "{error}"
    );
    let error =
        m.fs.rename(
            owner(),
            root,
            ".jj".as_ref(),
            root,
            "moved".as_ref(),
            core_vfs_reimpl::types::RenameFlags::new(0),
        )
        .unwrap_err();
    assert_eq!(error.errno(), libc::EPERM, "{error}");
    let error =
        m.fs.rename(
            owner(),
            root,
            "a.txt".as_ref(),
            root,
            ".jj".as_ref(),
            core_vfs_reimpl::types::RenameFlags::new(0),
        )
        .unwrap_err();
    assert!(
        matches!(error.errno(), libc::EPERM | libc::EISDIR),
        "{error}"
    );
    assert_eq!(m.list(""), [".jj", "a.txt", "link", "src"]);

    m.write("a.txt", b"v2");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![entry::file("a.txt", m.env.cas.insert_file(b"v2"))]
    );
    let new_root = root_with(&m, b"v2", b"main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.list(""), [".jj", "a.txt", "link", "src"]);
    let other = root_with(&m, b"other", b"main");
    m.handler().checkout(&other, None).unwrap();
    assert_eq!(m.list(""), [".jj", "a.txt", "link", "src"]);
    let marker_file = m.ino(".jj/working_copy/type");
    let _ = marker_file;
    assert_eq!(m.read(".jj/working_copy/type"), b"jj_daemon");
}

#[test]
fn a_change_of_only_the_executable_bit_is_invalidated() {
    let m = Mount::fixture();
    let recorder = Arc::new(Recorder::default());
    m.fs.set_notifier(recorder.clone());
    m.read("a.txt");
    let a = m.ino("a.txt");
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let executable = cas.insert_tree(vec![
        jjfsd::cas::TreeEntry {
            name: "a.txt".to_owned(),
            kind: jjfsd::cas::TreeEntryKind::File {
                file_id: cas.insert_file(b"alpha"),
                executable: true,
                size: None,
            },
        },
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    m.handler().checkout(&executable, None).unwrap();
    assert!(recorder.inodes.lock().unwrap().contains(&a));
    let attr = m.fs.getattr(owner(), a, None).unwrap();
    assert_eq!(attr.perm & 0o111, 0o111);
}

#[test]
fn an_unchanged_hydrated_subtree_is_not_read_again() {
    let m = Mount::fixture();
    // Hydrate everything, as `grep -r` would.
    assert_eq!(m.read("src/deep/x"), b"x");
    m.write("a.txt", b"v2");
    let outcome = m.handler().snapshot().unwrap();
    let before = m.env.cas.calls().read_tree;
    let new_root = root_with(&m, b"v2", b"main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(
        m.env.cas.calls().read_tree - before,
        1,
        "only the root's new tree is read"
    );
    assert_eq!(m.read("src/deep/x"), b"x");
}

#[test]
fn a_content_change_by_checkout_moves_the_mtime_forward() {
    let m = Mount::fixture();
    let a = m.ino("a.txt");
    let before = m.fs.getattr(owner(), a, None).unwrap().mtime;
    std::thread::sleep(std::time::Duration::from_millis(5));
    let other = root_with(&m, b"other", b"main");
    m.handler().checkout(&other, None).unwrap();
    assert!(m.fs.getattr(owner(), a, None).unwrap().mtime > before);
}

#[test]
fn a_rename_after_the_snapshot_survives_the_checkout() {
    let m = Mount::fixture();
    m.write("a.txt", b"v1");
    let outcome = m.handler().snapshot().unwrap();
    m.rename("a.txt", "b.txt");
    let new_root = root_with(&m, b"v1", b"main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.list(""), ["b.txt", "link", "src"]);
    assert_eq!(m.read("b.txt"), b"v1");
    assert_eq!(
        m.handler().snapshot().unwrap().entries,
        vec![
            entry::deleted("a.txt"),
            entry::file("b.txt", m.env.cas.insert_file(b"v1")),
        ]
    );
}

#[test]
fn an_unlink_after_the_snapshot_survives_the_checkout() {
    let m = Mount::fixture();
    m.write("a.txt", b"v1");
    let outcome = m.handler().snapshot().unwrap();
    m.unlink("a.txt");
    let new_root = root_with(&m, b"v1", b"main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.list(""), ["link", "src"]);
    assert_eq!(
        m.handler().snapshot().unwrap().entries,
        vec![entry::deleted("a.txt")]
    );
}

/// The fixture's root with `a.txt` a directory holding `inner`.
fn root_with_a_directory(m: &Mount) -> TreeId {
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    cas.insert_tree(vec![
        tree(
            "a.txt",
            cas.insert_tree(vec![file("inner", cas.insert_file(b"in"))]),
        ),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

#[test]
fn a_type_change_in_the_new_tree() {
    let m = Mount::fixture();
    assert_eq!(m.read("a.txt"), b"alpha");
    let new_root = root_with_a_directory(&m);
    m.handler().checkout(&new_root, None).unwrap();
    assert_eq!(m.list("a.txt"), ["inner"]);
    assert_eq!(m.read("a.txt/inner"), b"in");
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
}

#[test]
fn a_kept_file_wins_over_a_type_change_in_the_new_tree() {
    let m = Mount::fixture();
    let outcome = m.handler().snapshot().unwrap();
    m.write("a.txt", b"kept");
    let new_root = root_with_a_directory(&m);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.txt"), b"kept");
    assert_eq!(
        m.handler().snapshot().unwrap().entries,
        vec![entry::file("a.txt", m.env.cas.insert_file(b"kept"))]
    );
}

#[test]
fn a_dirty_file_checked_out_to_other_content_gets_a_new_mtime() {
    let m = Mount::fixture();
    m.write("a.txt", b"v1");
    let a = m.ino("a.txt");
    let written = m.fs.getattr(owner(), a, None).unwrap().mtime;
    let outcome = m.handler().snapshot().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));

    // The commit the snapshot made: same content, same mtime.
    let committed = root_with(&m, b"v1", b"main");
    m.handler()
        .checkout(&committed, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.fs.getattr(owner(), a, None).unwrap().mtime, written);

    // Then another commit: new content, new mtime.
    let other = root_with(&m, b"v9", b"main");
    m.handler().checkout(&other, None).unwrap();
    assert!(m.fs.getattr(owner(), a, None).unwrap().mtime > written);
}

#[test]
fn a_snapshot_then_a_checkout_of_another_commit_gives_a_new_mtime() {
    let m = Mount::fixture();
    m.write("a.txt", b"v1");
    let a = m.ino("a.txt");
    let written = m.fs.getattr(owner(), a, None).unwrap().mtime;
    let outcome = m.handler().snapshot().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let other = root_with(&m, b"from another commit", b"main");
    m.handler()
        .checkout(&other, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.txt"), b"from another commit");
    assert!(m.fs.getattr(owner(), a, None).unwrap().mtime > written);
}

/// A directory that a checkout brought back (it had been renamed away) and
/// that is first opened while jj-daemon is down fails with EIO, and works
/// again once jj-daemon is back.
#[test]
fn a_directory_brought_back_by_checkout_recovers_after_jj_daemon_was_down() {
    use core_vfs_reimpl::error::VfsError;
    use core_vfs_reimpl::types::OpenFlags;
    use jjfsd::fake_cas::Rpc;

    let m = Mount::fixture();
    let fixture_root = m.handler().current_root();
    assert_eq!(m.list("src/deep"), ["x"]);
    m.rename("src/deep", "src/moved");
    let outcome = m.handler().snapshot().unwrap();
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let moved_root = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree(
            "src",
            cas.insert_tree(vec![
                file("lib.rs", cas.insert_file(b"lib")),
                file("main.rs", cas.insert_file(b"main")),
                tree("moved", deep),
            ]),
        ),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    m.handler()
        .checkout(&moved_root, Some(outcome.snapshot_gen))
        .unwrap();
    // `jj new` on the fixture commit.
    m.handler().checkout(&fixture_root, None).unwrap();

    m.env
        .cas
        .inject_error(Rpc::ReadTree, VfsError::unavailable("jj-daemon is down"));
    let opendir = |m: &Mount| -> VfsResult<Vec<String>> {
        let ino = m.try_ino("src/deep")?;
        let opened = m.fs.opendir(owner(), ino, OpenFlags::new(libc::O_RDONLY))?;
        m.fs.releasedir(owner(), ino, opened.fh)?;
        Ok(m.list("src/deep"))
    };
    let error = opendir(&m).unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error:?}");

    m.env.cas.clear_error(Rpc::ReadTree);
    // jjfsd retries a transiently failed read after a pause.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(opendir(&m).unwrap(), ["x"]);
}

/// A directory whose first read failed (any failure, here a broken server)
/// holds no entries and no changes. A checkout to another tree treats it like
/// an unread directory: it becomes the new tree, and the checkout completes.
#[test]
fn checkout_over_a_directory_whose_read_failed_completes() {
    use core_vfs_reimpl::error::VfsError;
    use core_vfs_reimpl::types::OpenFlags;
    use jjfsd::fake_cas::Rpc;

    for error in [
        VfsError::unavailable("jj-daemon is down"),
        VfsError::internal("corrupt tree").with_errno(libc::EIO),
    ] {
        let m = Mount::fixture();
        let src = m.ino("src");
        m.env.cas.inject_error(Rpc::ReadTree, error);
        let failed = m.fs.opendir(owner(), src, OpenFlags::new(libc::O_RDONLY));
        assert_eq!(failed.err().unwrap().errno(), libc::EIO);
        m.env.cas.clear_error(Rpc::ReadTree);

        let other = root_with(&m, b"other alpha", b"other main");
        m.handler().checkout(&other, None).unwrap();
        assert_eq!(m.handler().current_root(), other);
        assert_eq!(m.read("a.txt"), b"other alpha");
        assert_eq!(m.read("src/main.rs"), b"other main");
        assert!(m.handler().snapshot().unwrap().entries.is_empty());
    }
}

/// The same with the root: its first read failed, then a checkout.
#[test]
fn checkout_over_a_root_whose_read_failed_completes() {
    use core_vfs_reimpl::error::VfsError;
    use core_vfs_reimpl::types::OpenFlags;
    use jjfsd::fake_cas::Rpc;

    let m = Mount::fixture();
    m.env.cas.inject_error(
        Rpc::ReadTree,
        VfsError::internal("corrupt tree").with_errno(libc::EIO),
    );
    let failed =
        m.fs.opendir(owner(), INodeNo::ROOT, OpenFlags::new(libc::O_RDONLY));
    assert_eq!(failed.err().unwrap().errno(), libc::EIO);
    m.env.cas.clear_error(Rpc::ReadTree);

    let other = root_with(&m, b"other alpha", b"other main");
    m.handler().checkout(&other, None).unwrap();
    assert_eq!(m.handler().current_root(), other);
    assert_eq!(m.read("a.txt"), b"other alpha");
}

/// The kernel keeps a directory's attributes for an hour, so hydrating it
/// (its first lookup or listing) must not change the times `stat` already
/// showed.
#[test]
fn hydrating_a_directory_keeps_its_times() {
    let m = Mount::fixture();
    let src = m.ino("src");
    let before = m.fs.getattr(owner(), src, None).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(m.read("src/lib.rs"), b"lib");
    let after = m.fs.getattr(owner(), src, None).unwrap();
    assert_eq!(
        (after.atime, after.mtime, after.ctime),
        (before.atime, before.mtime, before.ctime)
    );
}

/// `touch -d` and `chmod` on a clean file or a symlink answer with what
/// later `stat` calls show too, not with times jjfsd then forgets.
#[test]
fn times_and_modes_set_on_clean_nodes_stay() {
    use core_vfs_reimpl::filesystem::SetAttrRequest;

    let m = Mount::fixture();
    let time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
    for path in ["a.txt", "link"] {
        let ino = m.ino(path);
        let set = SetAttrRequest {
            atime: Some(time),
            mtime: Some(time),
            ..Default::default()
        };
        let answer = m.fs.setattr(owner(), ino, None, set).unwrap();
        let later = m.fs.getattr(owner(), ino, None).unwrap();
        assert_eq!(answer, later, "{path}");
        assert_eq!((later.atime, later.mtime), (time, time), "{path}");
    }
    let a = m.ino("a.txt");
    let set = SetAttrRequest {
        perm: Some(0o600),
        ..Default::default()
    };
    let answer = m.fs.setattr(owner(), a, None, set).unwrap();
    let later = m.fs.getattr(owner(), a, None).unwrap();
    assert_eq!(answer, later);
    assert_eq!(later.perm, 0o600);
    // jj records neither, so the workspace stays clean.
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
}

/// A notifier whose `inval_inode` fails with `EBUSY` a few times first.
struct Busy {
    failures: Mutex<u32>,
    calls: Mutex<u32>,
}

impl InvalidationNotifier for Busy {
    fn inval_entry(&self, _parent: INodeNo, _name: &std::ffi::OsStr) -> VfsResult<()> {
        Ok(())
    }

    fn inval_inode(&self, _ino: INodeNo, _offset: i64, _len: i64) -> VfsResult<()> {
        *self.calls.lock().unwrap() += 1;
        let mut failures = self.failures.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            return Err(core_vfs_reimpl::error::VfsError::eio("busy").with_errno(libc::EBUSY));
        }
        Ok(())
    }
}

#[test]
fn an_invalidation_the_kernel_refuses_as_busy_is_sent_again() {
    let m = Mount::fixture();
    let busy = Arc::new(Busy {
        failures: Mutex::new(2),
        calls: Mutex::new(0),
    });
    m.fs.set_notifier(busy.clone());
    m.read("a.txt");
    let other = root_with(&m, b"other", b"main");
    m.handler().checkout(&other, None).unwrap();
    assert_eq!(*busy.calls.lock().unwrap(), 3, "two refusals, then success");
}

/// The fixture's root with `a.txt` as "alpha", executable or not.
fn root_with_alpha(m: &Mount, executable: bool) -> TreeId {
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    cas.insert_tree(vec![
        jjfsd::cas::TreeEntry {
            name: "a.txt".to_owned(),
            kind: jjfsd::cas::TreeEntryKind::File {
                file_id: cas.insert_file(b"alpha"),
                executable,
                size: None,
            },
        },
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

/// A mode set on a clean file survives a checkout that keeps its content,
/// but never hides the executable bit the new tree gives it.
#[test]
fn a_kept_mode_follows_the_executable_bit_of_a_checkout() {
    use core_vfs_reimpl::filesystem::SetAttrRequest;

    for (from, to) in [(false, true), (true, false)] {
        let m = Mount::fixture();
        let start = root_with_alpha(&m, from);
        m.handler().checkout(&start, None).unwrap();
        let a = m.ino("a.txt");
        // chmod to the mode it already has: the executable bit is unchanged,
        // so the file stays clean and keeps the mode.
        let mode = if from { 0o755 } else { 0o644 };
        let set = SetAttrRequest {
            perm: Some(mode),
            ..Default::default()
        };
        m.fs.setattr(owner(), a, None, set).unwrap();
        assert!(m.handler().snapshot().unwrap().entries.is_empty());

        let flipped = root_with_alpha(&m, to);
        m.handler().checkout(&flipped, None).unwrap();
        let perm = m.fs.getattr(owner(), a, None).unwrap().perm;
        let expected = if to { 0o111 } else { 0 };
        assert_eq!(perm & 0o111, expected, "{from} -> {to}: {perm:o}");
    }
}

/// A file committed exactly as jjfsd uploaded it keeps its pages in the
/// kernel: they already hold the committed content. Its attributes are
/// still refreshed (the permission bits and ctime may change on retiring).
#[test]
fn a_file_committed_as_uploaded_keeps_its_page_cache() {
    let m = Mount::fixture();
    let recorder = Arc::new(Recorder::default());
    m.fs.set_notifier(recorder.clone());
    m.write("a.txt", b"written");
    m.write("src/main.rs", b"local main");
    let a = m.ino("a.txt");
    let main = m.ino("src/main.rs");
    let outcome = m.handler().snapshot().unwrap();

    // a.txt is committed as written; main.rs gets other content.
    let new_root = root_with(&m, b"written", b"the tree's main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();

    let pages = recorder.pages.lock().unwrap().clone();
    assert!(!pages.contains(&a), "{pages:?}");
    assert!(pages.contains(&main), "{pages:?}");
    assert!(recorder.inodes.lock().unwrap().contains(&a));
    assert_eq!(m.read("a.txt"), b"written");
    assert_eq!(m.read("src/main.rs"), b"the tree's main");
    let attr = m.fs.getattr(owner(), a, None).unwrap();
    assert_eq!(attr.size, 7);
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
}

/// Committing a written file as it is never moves its times backwards: the
/// kernel may hold them for an hour, and tools compare them.
#[test]
fn committing_a_file_as_written_keeps_its_times_moving_forward() {
    use core_vfs_reimpl::filesystem::SetAttrRequest;

    let m = Mount::fixture();
    m.write("a.txt", b"written");
    let a = m.ino("a.txt");
    std::thread::sleep(std::time::Duration::from_millis(5));
    // A later chmod moves the ctime past the mtime.
    let set = SetAttrRequest {
        perm: Some(0o600),
        ..Default::default()
    };
    m.fs.setattr(owner(), a, None, set).unwrap();
    let before = m.fs.getattr(owner(), a, None).unwrap();
    assert!(before.ctime > before.mtime);

    let outcome = m.handler().snapshot().unwrap();
    let new_root = root_with(&m, b"written", b"main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    let after = m.fs.getattr(owner(), a, None).unwrap();
    assert_eq!(after.mtime, before.mtime, "the content did not change");
    assert!(after.ctime >= before.ctime, "{before:?} -> {after:?}");
    assert!(after.atime >= before.atime, "{before:?} -> {after:?}");
}

/// A file keeps the mode it was created with or given by `chmod`, as on a disk
/// where jj records only the executable bit: across the snapshot that commits
/// it as written, and across a later checkout that leaves it alone. A key
/// made 600 must stay 600, or ssh refuses it.
#[test]
fn a_snapshot_keeps_a_written_files_mode() {
    use core_vfs_reimpl::filesystem::SetAttrRequest;
    use core_vfs_reimpl::types::OpenFlags;

    let m = Mount::fixture();
    // `id_key` is written and then made 600; `secret` is created 660 under
    // umask 027, so 640.
    m.write("id_key", b"key");
    let key = m.ino("id_key");
    let set = SetAttrRequest {
        perm: Some(0o600),
        ..Default::default()
    };
    m.fs.setattr(owner(), key, None, set).unwrap();
    let flags = OpenFlags::new(libc::O_RDWR);
    let (attr, opened) =
        m.fs.create(
            owner(),
            m.ino(""),
            "secret".as_ref(),
            0o100660,
            0o027,
            flags,
        )
        .unwrap();
    let secret = attr.ino;
    m.fs.write(owner(), secret, opened.fh, 0, b"s").unwrap();
    m.fs.release(owner(), secret, opened.fh).unwrap();
    let perm = |ino| m.fs.getattr(owner(), ino, None).unwrap().perm;
    assert_eq!(
        (perm(key), perm(secret)),
        (0o600, 0o640),
        "before the snapshot"
    );

    // The snapshot commits both as written.
    let outcome = m.handler().snapshot().unwrap();
    let cas = &m.env.cas;
    let with_files = |main: &[u8]| {
        let src = cas.insert_tree(vec![
            file("lib.rs", cas.insert_file(b"lib")),
            file("main.rs", cas.insert_file(main)),
            tree(
                "deep",
                cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]),
            ),
        ]);
        cas.insert_tree(vec![
            file("a.txt", cas.insert_file(b"alpha")),
            file("id_key", cas.insert_file(b"key")),
            file("secret", cas.insert_file(b"s")),
            tree("src", src),
            symlink("link", cas.insert_symlink("a.txt")),
        ])
    };
    m.handler()
        .checkout(&with_files(b"main"), Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(
        (perm(key), perm(secret)),
        (0o600, 0o640),
        "after the snapshot"
    );
    assert!(m.handler().snapshot().unwrap().entries.is_empty());

    // A checkout that changes only another file leaves them alone.
    let outcome = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(&with_files(b"other main"), Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(
        (perm(key), perm(secret)),
        (0o600, 0o640),
        "after a checkout"
    );
}

/// The count at a stop must not ask jj-daemon: here for the target of a
/// renamed symlink that no lookup loaded (the kernel looks up first, so on a
/// mount this needs a rename through a name cached from before a checkout).
#[test]
fn the_count_at_a_stop_reads_no_symlink_target() {
    let m = Mount::fixture();
    m.list("");
    m.rename("link", "moved");
    let before = m.env.cas.calls().read_symlink;
    m.handler().changes_left().unwrap();
    assert_eq!(m.env.cas.calls().read_symlink, before);
}
