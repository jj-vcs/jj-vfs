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

//! A clean (tracked, unchanged) file keeps the mode set on it across a
//! restart of jjfsd: jj records only the executable bit, and a key made 600
//! must not come back 644. A chmod that cannot be stored is refused.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::collections::BTreeMap;
use std::sync::Arc;

use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use core_vfs_reimpl::types::OpenFlags;
use jjfsd::cas::FileId;
use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use jjfsd::mode_store::ModeFaults;
use write_support::owner;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::tree;

/// A tree of `files` (paths with `/`, and their bytes).
fn tree_of(cas: &FakeCas, files: &[(&str, &[u8])]) -> TreeId {
    let mut here: Vec<TreeEntry> = Vec::new();
    let mut below: BTreeMap<&str, Vec<(&str, &[u8])>> = BTreeMap::new();
    for (path, bytes) in files {
        match path.split_once('/') {
            Some((dir, rest)) => below.entry(dir).or_default().push((rest, bytes)),
            None => here.push(file(path, cas.insert_file(bytes))),
        }
    }
    for (dir, files) in below {
        here.push(tree(dir, tree_of(cas, &files)));
    }
    here.sort_by(|a, b| a.name.cmp(&b.name));
    cas.insert_tree(here)
}

fn mount(files: &[(&str, &[u8])]) -> (Mount, TreeId) {
    let cas = Arc::new(FakeCas::new());
    let root = tree_of(&cas, files);
    (Mount::new(cas, root.clone()), root)
}

fn perm(m: &Mount, path: &str) -> u16 {
    m.fs.getattr(owner(), m.ino(path), None).unwrap().perm
}

fn try_chmod(m: &Mount, path: &str, mode: u16) -> core_vfs_reimpl::error::VfsResult<()> {
    let set = SetAttrRequest {
        perm: Some(mode),
        ..Default::default()
    };
    m.fs.setattr(owner(), m.ino(path), None, set).map(|_| ())
}

fn chmod(m: &Mount, path: &str, mode: u16) {
    try_chmod(m, path, mode).unwrap();
}

/// Snapshots, then checks out `files` as the snapshot's commit.
fn commit(m: &Mount, files: &[(&str, &[u8])]) -> TreeId {
    commit_after(m, files, || {})
}

/// [`commit`], with `between` run after the snapshot.
fn commit_after(m: &Mount, files: &[(&str, &[u8])], between: impl FnOnce()) -> TreeId {
    let outcome = m.handler().snapshot().unwrap();
    between();
    let root = tree_of(&m.env.cas, files);
    m.handler()
        .checkout(&root, Some(outcome.snapshot_gen))
        .unwrap();
    root
}

#[test]
fn a_chmod_of_a_clean_file_survives_a_restart() {
    let (m, root) = mount(&[("a.txt", b"alpha"), ("src/lib.rs", b"lib")]);
    chmod(&m, "a.txt", 0o600);
    chmod(&m, "src/lib.rs", 0o640);
    let m = m.restart(root);
    assert_eq!(perm(&m, "a.txt"), 0o600);
    assert_eq!(perm(&m, "src/lib.rs"), 0o640);
}

/// A key made 600 (first 640, then 600 after the snapshot) and a file
/// created 640 keep their modes across the snapshot that records them, a
/// checkout that changes neither, and a restart.
#[test]
fn committed_files_keep_their_modes_across_a_restart() {
    let (m, _root) = mount(&[("a.txt", b"alpha")]);
    m.write("id_key", b"key");
    chmod(&m, "id_key", 0o640);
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
    m.fs.write(owner(), attr.ino, opened.fh, 0, b"s").unwrap();
    m.fs.release(owner(), attr.ino, opened.fh).unwrap();
    let files: &[(&str, &[u8])] = &[("a.txt", b"alpha"), ("id_key", b"key"), ("secret", b"s")];
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!((perm(&m, "id_key"), perm(&m, "secret")), (0o640, 0o640));
    chmod(&m, "id_key", 0o600);
    let root = tree_of(&m.env.cas, files);
    m.handler()
        .checkout(&root, Some(outcome.snapshot_gen))
        .unwrap();
    // A checkout that changes neither file.
    let more: &[(&str, &[u8])] = &[
        ("a.txt", b"alpha"),
        ("b.txt", b"beta"),
        ("id_key", b"key"),
        ("secret", b"s"),
    ];
    let more = tree_of(&m.env.cas, more);
    m.handler().checkout(&more, None).unwrap();
    assert_eq!((perm(&m, "id_key"), perm(&m, "secret")), (0o600, 0o640));
    let m = m.restart(more);
    assert_eq!((perm(&m, "id_key"), perm(&m, "secret")), (0o600, 0o640));
}

#[test]
fn an_ignored_file_that_becomes_tracked_keeps_its_mode_across_a_restart() {
    let (m, _root) = mount(&[(".gitignore", b"*.env\n"), ("a.txt", b"alpha")]);
    m.write("local.env", b"SECRET");
    chmod(&m, "local.env", 0o640);
    m.write(".gitignore", b"");
    let files: &[(&str, &[u8])] = &[
        (".gitignore", b""),
        ("a.txt", b"alpha"),
        ("local.env", b"SECRET"),
    ];
    let root = commit_after(&m, files, || chmod(&m, "local.env", 0o600));
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
    let m = m.restart(root);
    assert_eq!(perm(&m, "local.env"), 0o600);
}

#[test]
fn a_chmod_that_cannot_be_stored_is_refused_and_changes_nothing() {
    for faults in [
        ModeFaults {
            writes: 1,
            errno: libc::ENOSPC,
            ..Default::default()
        },
        // A chmod appends to the log; a failed rewrite (rename) is a unit
        // test of `mode_store`.
        ModeFaults {
            syncs: 1,
            errno: libc::EIO,
            ..Default::default()
        },
    ] {
        let (m, root) = mount(&[("a.txt", b"alpha")]);
        chmod(&m, "a.txt", 0o600);
        let modes = m.env.state_dir.path().join(jjfsd::mode_store::FILE_NAME);
        let before = std::fs::read(&modes).unwrap();
        m.env.overlay.modes().inject_faults(faults);
        let error = try_chmod(&m, "a.txt", 0o640).unwrap_err();
        assert_eq!(error.errno(), faults.errno, "{faults:?}");
        assert_eq!(perm(&m, "a.txt"), 0o600, "{faults:?}");
        assert_eq!(std::fs::read(&modes).unwrap(), before, "{faults:?}");
        let m = m.restart(root);
        assert_eq!(perm(&m, "a.txt"), 0o600, "{faults:?} after a restart");
    }
}

/// A chmod through a handle of a file a checkout removed records nothing: a
/// later checkout that brings the same content back shows 644, not the mode
/// set on the removed file.
#[test]
fn a_chmod_of_a_file_a_checkout_removed_records_nothing() {
    let (m, first) = mount(&[("a.txt", b"alpha"), ("b", b"b")]);
    let ino = m.ino("a.txt");
    let flags = core_vfs_reimpl::types::OpenFlags::new(libc::O_RDONLY);
    let opened = m.fs.open(owner(), ino, flags).unwrap();
    let without = tree_of(&m.env.cas, &[("b", b"b")]);
    m.handler().checkout(&without, None).unwrap();
    let set = SetAttrRequest {
        perm: Some(0o666),
        ..Default::default()
    };
    m.fs.setattr(owner(), ino, Some(opened.fh), set).unwrap();
    m.fs.release(owner(), ino, opened.fh).unwrap();
    m.handler().checkout(&first, None).unwrap();
    assert_eq!(perm(&m, "a.txt"), 0o644, "live");
    let m = m.restart(first);
    assert_eq!(perm(&m, "a.txt"), 0o644, "after a restart");
}

/// After a restart, nothing has looked at the file when `jj file untrack`
/// keeps it as an ignored file: its index record still has its mode.
#[test]
fn a_file_kept_by_untrack_before_any_stat_keeps_its_mode() {
    let files: &[(&str, &[u8])] = &[(".gitignore", b"*.env\n"), ("src/local.env", b"SECRET")];
    let (m, root) = mount(files);
    chmod(&m, "src/local.env", 0o600);
    let m = m.restart(root);
    let untracked = tree_of(&m.env.cas, &[(".gitignore", b"*.env\n"), ("src/x", b"x")]);
    m.handler()
        .checkout_keeping(&untracked, Some(0), &["src/local.env".to_owned()])
        .unwrap();
    let index = jjfsd::overlay_index::load(&m.env.state_dir.path().join("overlay/index")).unwrap();
    assert_eq!(index["src/local.env"].perm, Some(0o600));
    assert_eq!(perm(&m, "src/local.env"), 0o600);
    let m = m.restart(untracked);
    assert_eq!(perm(&m, "src/local.env"), 0o600);
}

#[test]
fn a_chmod_back_to_the_default_mode_survives_a_restart() {
    let (m, root) = mount(&[("a.txt", b"alpha")]);
    chmod(&m, "a.txt", 0o600);
    chmod(&m, "a.txt", 0o644);
    let m = m.restart(root.clone());
    assert_eq!(perm(&m, "a.txt"), 0o644);
    assert!(m.env.overlay.modes().is_empty());

    // The same for a dirty file, committed, whose new content had a record.
    chmod(&m, "a.txt", 0o600);
    m.write("a.txt", b"v1");
    let v1 = commit(&m, &[("a.txt", b"v1")]);
    m.handler().checkout(&root, None).unwrap();
    m.write("a.txt", b"v1");
    chmod(&m, "a.txt", 0o644);
    commit(&m, &[("a.txt", b"v1")]);
    assert_eq!(perm(&m, "a.txt"), 0o644);
    let m = m.restart(v1);
    assert_eq!(perm(&m, "a.txt"), 0o644);
}

#[test]
fn a_chmod_with_a_truncate_to_the_same_size_survives_a_restart() {
    let (m, root) = mount(&[("a.txt", b"alpha")]);
    perm(&m, "a.txt");
    let set = SetAttrRequest {
        perm: Some(0o600),
        size: Some(5),
        ..Default::default()
    };
    m.fs.setattr(owner(), m.ino("a.txt"), None, set).unwrap();
    let m = m.restart(root);
    assert_eq!(perm(&m, "a.txt"), 0o600);
}

/// A snapshot writes nothing: not a dry walk, not a failed upload, not one
/// that answers. Its modes reach the disk with its checkout.
#[test]
fn a_snapshot_writes_no_mode() {
    let (m, _root) = mount(&[("a", b"same"), ("b", b"same"), ("d/x", b"x"), ("o", b"o")]);
    chmod(&m, "a", 0o600);
    chmod(&m, "d/x", 0o640);
    let modes = m.env.state_dir.path().join(jjfsd::mode_store::FILE_NAME);
    let before = std::fs::read(&modes).unwrap();
    m.rename("b", "a");
    m.rename("d", "e");
    m.write("key", b"key");
    chmod(&m, "key", 0o600);
    let _ = m.handler().has_dirty_entries();
    assert_eq!(std::fs::read(&modes).unwrap(), before, "dry walk");
    m.write("o", b"edited");
    m.env.cas.inject_error(
        jjfsd::fake_cas::Rpc::WriteFile,
        core_vfs_reimpl::error::VfsError::from(std::io::Error::from_raw_os_error(libc::EIO)),
    );
    m.handler().snapshot().unwrap_err();
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::WriteFile);
    assert_eq!(std::fs::read(&modes).unwrap(), before, "failed upload");
    // A pending write fault: a snapshot that tried to write would use it up.
    m.env.overlay.modes().inject_faults(ModeFaults {
        writes: 1,
        errno: libc::ENOSPC,
        ..Default::default()
    });
    m.handler().snapshot().unwrap();
    assert_eq!(std::fs::read(&modes).unwrap(), before, "snapshot");
    assert_eq!(
        try_chmod(&m, "e/x", 0o600).unwrap_err().errno(),
        libc::ENOSPC,
        "the snapshot attempted no write"
    );
}

/// The modes a snapshot saw reach its tree with its checkout. Before it, a
/// restart on the snapshot's tree shows 644 (limitation: jjfsd is not told
/// whether jj-daemon recorded the snapshot).
#[test]
fn modes_reach_a_snapshots_tree_with_its_checkout() {
    for checked_out in [false, true] {
        let (m, _root) = mount(&[("a.txt", b"alpha"), ("b", b"b")]);
        m.write("id_key", b"key");
        chmod(&m, "id_key", 0o600);
        chmod(&m, "a.txt", 0o640);
        m.write("a.txt", b"edited");
        chmod(&m, "b", 0o600);
        m.rename("b", "c");
        let outcome = m.handler().snapshot().unwrap();
        let recorded = tree_of(
            &m.env.cas,
            &[("a.txt", b"edited"), ("c", b"b"), ("id_key", b"key")],
        );
        let m = if checked_out {
            m.handler()
                .checkout(&recorded, Some(outcome.snapshot_gen))
                .unwrap();
            m.restart(recorded)
        } else {
            m.crash(recorded)
        };
        let expected = if checked_out {
            (0o600, 0o640, 0o600)
        } else {
            (0o644, 0o644, 0o644)
        };
        assert_eq!(
            (perm(&m, "id_key"), perm(&m, "a.txt"), perm(&m, "c")),
            expected,
            "checked out: {checked_out}"
        );
    }
}

/// A file renamed over one with the same content keeps its own (default)
/// mode: the checkout writes the default too. Before the checkout, a restart
/// on the snapshot's tree shows the record on file for that path and
/// content: the replaced file's 666 (limitation L1).
#[test]
fn a_file_renamed_over_one_with_the_same_content_keeps_its_own_mode() {
    for checkout in [true, false] {
        let (m, _root) = mount(&[("a", b"same"), ("b", b"same")]);
        chmod(&m, "a", 0o666);
        m.rename("b", "a");
        let m = if checkout {
            let root = commit(&m, &[("a", b"same")]);
            assert_eq!(perm(&m, "a"), 0o644);
            m.restart(root)
        } else {
            m.handler().snapshot().unwrap();
            let recorded = tree_of(&m.env.cas, &[("a", b"same")]);
            m.crash(recorded)
        };
        let expected = if checkout { 0o644 } else { 0o666 };
        assert_eq!(perm(&m, "a"), expected, "checkout: {checkout}");
    }
}

/// A dirty file committed as uploaded at the default mode, over a path whose
/// record for the same content is 666: it keeps 644, live and after a
/// restart (it takes no record of the file it replaced).
#[test]
fn an_uploaded_file_at_the_default_mode_takes_no_record_of_the_file_it_replaced() {
    let (m, _root) = mount(&[("a", b"same"), ("b", b"other")]);
    chmod(&m, "a", 0o666);
    m.write("b", b"same");
    m.rename("b", "a");
    let root = commit(&m, &[("a", b"same")]);
    assert_eq!(perm(&m, "a"), 0o644, "live");
    let m = m.restart(root);
    assert_eq!(perm(&m, "a"), 0o644);
}

#[cfg(target_os = "linux")]
#[test]
fn files_exchanged_with_rename_exchange_keep_their_modes() {
    let (m, _root) = mount(&[("a", b"same"), ("b", b"same")]);
    chmod(&m, "a", 0o600);
    chmod(&m, "b", 0o640);
    m.fs.rename(
        owner(),
        m.ino(""),
        "a".as_ref(),
        m.ino(""),
        "b".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(libc::RENAME_EXCHANGE),
    )
    .unwrap();
    assert_eq!((perm(&m, "a"), perm(&m, "b")), (0o640, 0o600));
    let root = commit(&m, &[("a", b"same"), ("b", b"same")]);
    let m = m.restart(root);
    assert_eq!((perm(&m, "a"), perm(&m, "b")), (0o640, 0o600));
}

/// A full state disk: snapshots and checkouts still go through, with their
/// modes in memory; a chmod is refused with ENOSPC.
#[test]
fn a_full_disk_still_lets_snapshots_and_checkouts_through() {
    let (m, _root) = mount(&[("a.txt", b"alpha")]);
    m.write("id_key", b"key");
    chmod(&m, "id_key", 0o664);
    m.env.overlay.modes().inject_faults(ModeFaults {
        writes: 1000,
        errno: libc::ENOSPC,
        ..Default::default()
    });
    commit_after(&m, &[("a.txt", b"alpha"), ("id_key", b"key")], || {
        chmod(&m, "id_key", 0o600);
    });
    assert_eq!(perm(&m, "id_key"), 0o600);
    assert_eq!(
        try_chmod(&m, "a.txt", 0o600).unwrap_err().errno(),
        libc::ENOSPC
    );
    assert_eq!(perm(&m, "a.txt"), 0o644);
}

/// A checkout's modes that could not be written reach the disk with the next
/// write that succeeds, even a chmod to the mode on record; until then such
/// a chmod is refused.
#[test]
fn modes_kept_in_memory_reach_the_disk_once_it_has_room() {
    let (m, _root) = mount(&[("a.txt", b"alpha")]);
    m.write("id_key", b"key");
    chmod(&m, "id_key", 0o600);
    m.env.overlay.modes().inject_faults(ModeFaults {
        writes: 2,
        errno: libc::ENOSPC,
        ..Default::default()
    });
    let root = commit(&m, &[("a.txt", b"alpha"), ("id_key", b"key")]);
    assert_eq!(
        try_chmod(&m, "id_key", 0o600).unwrap_err().errno(),
        libc::ENOSPC,
        "a same-mode chmod while the disk is behind"
    );
    chmod(&m, "id_key", 0o600);
    assert_eq!(perm(&m, "id_key"), 0o600, "live");
    let m = m.restart(root);
    assert_eq!(perm(&m, "id_key"), 0o600);
}

/// `k` at 666, replaced by new `k` with the same content at 600 while the
/// disk is full: once it has room, a restart shows 600, never 666.
#[test]
fn a_chmod_600_on_a_healthy_disk_does_not_come_back_666() {
    let (m, _root) = mount(&[("k", b"same"), ("z", b"z")]);
    chmod(&m, "k", 0o666);
    m.unlink("k");
    m.write("k", b"same");
    chmod(&m, "k", 0o600);
    m.env.overlay.modes().inject_faults(ModeFaults {
        writes: 1,
        errno: libc::ENOSPC,
        ..Default::default()
    });
    let root = commit(&m, &[("k", b"same"), ("z", b"z")]);
    chmod(&m, "k", 0o600);
    assert_eq!(perm(&m, "k"), 0o600, "live");
    let m = m.restart(root);
    assert_eq!(perm(&m, "k"), 0o600);
}

#[test]
fn a_renamed_directory_keeps_the_modes_below_it() {
    let files: &[(&str, &[u8])] = &[("a.txt", b"alpha"), ("keys/id", b"key")];
    let (m, root) = mount(files);
    chmod(&m, "keys/id", 0o600);
    chmod(&m, "a.txt", 0o600);
    // Renames that no snapshot saw: a restart shows the committed tree.
    m.rename("keys", "k2");
    m.rename("a.txt", "b.txt");
    assert_eq!(perm(&m, "k2/id"), 0o600);
    let m = m.restart(root.clone());
    assert_eq!(perm(&m, "keys/id"), 0o600);
    assert_eq!(perm(&m, "a.txt"), 0o600);

    // After a restart, `keys` is renamed before anyone listed it, and the
    // rename is committed.
    let m = m.restart(root);
    m.rename("keys", "k2");
    let moved = commit(&m, &[("a.txt", b"alpha"), ("k2/id", b"key")]);
    let m = m.restart(moved);
    assert_eq!(perm(&m, "k2/id"), 0o600);
}

/// Two unread directories, exchanged: each file keeps its mode, after the
/// commit; before it, a crash shows 644 (no record for those paths).
#[test]
fn exchanged_unread_directories_keep_their_own_modes() {
    let files: &[(&str, &[u8])] = &[("d1/x", b"one"), ("d2/x", b"two")];
    let swapped: &[(&str, &[u8])] = &[("d1/x", b"two"), ("d2/x", b"one")];
    for checkout in [false, true] {
        let (m, root) = mount(files);
        chmod(&m, "d1/x", 0o600);
        chmod(&m, "d2/x", 0o640);
        let m = m.restart(root);
        m.rename("d1", "t");
        m.rename("d2", "d1");
        m.rename("t", "d2");
        let outcome = m.handler().snapshot().unwrap();
        let swapped = tree_of(&m.env.cas, swapped);
        let m = if checkout {
            // A second snapshot copies again: nothing may change.
            m.handler().snapshot().unwrap();
            m.handler()
                .checkout(&swapped, Some(outcome.snapshot_gen))
                .unwrap();
            assert_eq!((perm(&m, "d1/x"), perm(&m, "d2/x")), (0o640, 0o600));
            m.restart(swapped)
        } else {
            m.crash(swapped)
        };
        // Before the checkout: no record for these paths and contents.
        let expected = if checkout {
            (0o640, 0o600)
        } else {
            (0o644, 0o644)
        };
        assert_eq!(
            (perm(&m, "d1/x"), perm(&m, "d2/x")),
            expected,
            "checkout: {checkout}"
        );
    }
}

/// The target path already has a record for the moved file's content, with
/// another mode, from its own history. The move replaces it with the
/// source's 600.
#[test]
fn a_moved_directory_keeps_its_mode_over_a_stale_target_record() {
    let (m, _old) = mount(&[("e/f", b"Y"), ("z", b"z")]);
    chmod(&m, "e/f", 0o640);
    let moved = tree_of(&m.env.cas, &[("d/f", b"Y"), ("z", b"z")]);
    m.handler().checkout(&moved, None).unwrap();
    chmod(&m, "d/f", 0o600);
    let m = m.restart(moved);
    m.rename("d", "e");
    let outcome = m.handler().snapshot().unwrap();
    let renamed = tree_of(&m.env.cas, &[("e/f", b"Y"), ("z", b"z")]);
    m.handler()
        .checkout(&renamed, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(perm(&m, "e/f"), 0o600, "live");
    let m = m.restart(renamed);
    assert_eq!(perm(&m, "e/f"), 0o600, "after a restart");
}

/// A record applies only to its content and executable bit: other content at
/// the path, or the same content made executable by a checkout, shows
/// 644/755, and the first version shows its mode again when it comes back.
#[test]
fn a_record_applies_only_to_its_content_and_executable_bit() {
    let (m, first) = mount(&[("a.txt", b"alpha")]);
    chmod(&m, "a.txt", 0o600);
    let other = tree_of(&m.env.cas, &[("a.txt", b"other")]);
    m.handler().checkout(&other, None).unwrap();
    assert_eq!(perm(&m, "a.txt"), 0o644);
    let executable = m.env.cas.insert_tree(vec![TreeEntry {
        name: "a.txt".to_owned(),
        kind: jjfsd::cas::TreeEntryKind::File {
            file_id: m.env.cas.insert_file(b"alpha"),
            executable: true,
            size: None,
        },
    }]);
    m.handler().checkout(&executable, None).unwrap();
    assert_eq!(perm(&m, "a.txt"), 0o755);
    let m = m.restart(executable);
    assert_eq!(perm(&m, "a.txt"), 0o755);
    m.handler().checkout(&first, None).unwrap();
    assert_eq!(perm(&m, "a.txt"), 0o600);
    let m = m.restart(first);
    assert_eq!(perm(&m, "a.txt"), 0o600);
}

/// Limitation: a path remembers the mode of one version. A version whose
/// record was replaced by another version's shows 644 when it comes back
/// (also on the tree from before a checkout killed in its apply pass).
#[test]
fn a_path_remembers_the_mode_of_one_version() {
    let (m, first) = mount(&[("p", b"one")]);
    chmod(&m, "p", 0o600);
    let second = tree_of(&m.env.cas, &[("p", b"two")]);
    m.handler().checkout(&second, None).unwrap();
    chmod(&m, "p", 0o640);
    m.handler().checkout(&first, None).unwrap();
    assert_eq!(perm(&m, "p"), 0o644);
    // A crash in a checkout's apply pass, restarted on the tree from before:
    // the new version's record is on disk.
    chmod(&m, "p", 0o600);
    m.write("p", b"three");
    chmod(&m, "p", 0o640);
    commit(&m, &[("p", b"three")]);
    let m = m.crash(first);
    assert_eq!(perm(&m, "p"), 0o644);
}

/// Two unread directories with the same content at the same relative path,
/// exchanged: each file's record matches the other's content too, so only
/// the mode tells which directory's records arrived.
#[test]
fn exchanged_unread_directories_with_equal_content_keep_their_own_modes() {
    let files: &[(&str, &[u8])] = &[("d1/x", b"same"), ("d2/x", b"same"), ("z", b"z")];
    let (m, root) = mount(files);
    chmod(&m, "d1/x", 0o600);
    chmod(&m, "d2/x", 0o640);
    let m = m.restart(root.clone());
    m.rename("d1", "t");
    m.rename("d2", "d1");
    m.rename("t", "d2");
    assert_eq!((perm(&m, "d1/x"), perm(&m, "d2/x")), (0o640, 0o600));
    let m = m.restart(root.clone());
    m.rename("d1", "t");
    m.rename("d2", "d1");
    m.rename("t", "d2");
    let root = commit(&m, files);
    let m = m.restart(root);
    assert_eq!((perm(&m, "d1/x"), perm(&m, "d2/x")), (0o640, 0o600));
}

/// A `modes` file cut off by a crash, or damaged, does not stop a start: the
/// records before the damage are kept, and a copy of the file stays.
#[test]
fn a_damaged_mode_store_starts_with_the_records_before_the_damage() {
    let state_dir = tempfile::tempdir().unwrap();
    let path = state_dir.path().join(jjfsd::mode_store::FILE_NAME);
    let text = "jjfsd-modes 3\nk\t01\tf\t600\nj\t02\tf\t6";
    std::fs::write(&path, text).unwrap();
    let (signal, _receiver) = jjfsd::control::DirtySignal::new();
    let root = TreeId::new(b"root".to_vec());
    let overlay = jjfsd::overlay::Overlay::new(state_dir.path(), root, signal).unwrap();
    let modes = overlay.modes();
    assert_eq!(modes.get("k", &FileId::new(vec![1]), false), Some(0o600));
    assert_eq!(modes.len(), 1);
    let copies: Vec<Vec<u8>> = std::fs::read_dir(state_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("lost-modes-")
        })
        .map(|entry| std::fs::read(entry.path()).unwrap())
        .collect();
    assert_eq!(copies, vec![text.as_bytes().to_vec()]);
}

/// A file a checkout removes and a later checkout brings back is a new node:
/// it takes its record.
#[test]
fn a_file_removed_and_brought_back_by_checkouts_keeps_its_mode() {
    let (m, first) = mount(&[("a.txt", b"alpha"), ("b", b"b")]);
    chmod(&m, "a.txt", 0o600);
    let without = tree_of(&m.env.cas, &[("b", b"b")]);
    m.handler().checkout(&without, None).unwrap();
    m.handler().checkout(&first, None).unwrap();
    assert_eq!(perm(&m, "a.txt"), 0o600);
}

/// After a restart, a directory that holds an ignored file is restored with
/// that entry, and its tracked files are filled in from the tree: they take
/// their records too.
#[test]
fn a_tracked_file_beside_an_ignored_one_keeps_its_mode_after_a_restart() {
    let files: &[(&str, &[u8])] = &[(".gitignore", b"*.env\n"), ("src/key", b"key")];
    let (m, root) = mount(files);
    m.write("src/local.env", b"SECRET");
    chmod(&m, "src/key", 0o600);
    let m = m.restart(root);
    assert_eq!(perm(&m, "src/key"), 0o600);
}

/// An ignored directory gives way to a tracked file with a record when a
/// checkout brings the file back: the file is filled in from the tree and
/// takes its record.
#[test]
fn a_tracked_file_that_displaces_an_ignored_directory_takes_its_record() {
    let files: &[(&str, &[u8])] = &[(".gitignore", b"*.log\n"), ("k.log", b"key")];
    let (m, first) = mount(files);
    chmod(&m, "k.log", 0o600);
    let without = tree_of(&m.env.cas, &[(".gitignore", b"*.log\n")]);
    m.handler().checkout(&without, None).unwrap();
    m.mkdir("k.log");
    m.write("k.log/inner", b"local");
    let outcome = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(&first, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(perm(&m, "k.log"), 0o600);
}
