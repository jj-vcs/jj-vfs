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

//! The modes of clean files, which jj does not record, after a restart and a
//! checkout (see `mode_store`).

use super::super::super::workspace::AttrChanges;
use super::*;

fn chmod(files: &Files, path: &str, mode: u16) {
    let changes = AttrChanges {
        perm: Some(mode),
        ..AttrChanges::default()
    };
    let (ws, op) = (&files.f.workspace, &files.f.op);
    ws.setattr(op, files.find(path), None, changes)
        .wait()
        .unwrap();
}

fn mode(files: &Files, path: &str) -> u16 {
    let attr = files.f.workspace.getattr(&files.f.op, files.find(path));
    attr.wait().unwrap().attr.perm & 0o7777
}

/// The node made after the restart takes the mode on record.
#[test]
fn a_chmod_of_a_clean_file_is_shown_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    chmod(&files, "a", 0o600);
    chmod(&files, "dir/b", 0o640);
    drop(files);
    let files = Files::start(dir.path());
    assert_eq!([mode(&files, "a"), mode(&files, "dir/b")], [0o600, 0o640]);
}

#[test]
fn a_chmod_back_to_the_default_is_shown_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let id = files.cas().insert_file(b"old a");
    let on_record = || files.overlay.modes().get("a", &id, false);
    chmod(&files, "a", 0o600);
    assert_eq!(on_record(), Some(0o600));
    chmod(&files, "a", 0o644);
    assert_eq!(on_record(), None);
    drop(files);
    let files = Files::start(dir.path());
    assert_eq!(mode(&files, "a"), 0o644);
}

/// A new file made 600 and an edited one, each committed: the checkout records
/// their modes for their new content, which the nodes after a restart take.
#[test]
fn committed_files_keep_their_modes_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with(dir.path(), |cas| vec![file(cas, "k", b"key")]);
    files.create("", "new", b"new");
    chmod(&files, "new", 0o600);
    chmod(&files, "k", 0o640);
    files.write("k", 0, b"KEY");
    let taken = files.snapshot().unwrap();
    let committed = files.tree(
        &[("a", "old a"), ("k", "KEY"), ("new", "new")],
        &[("b", "old b")],
    );
    files
        .checkout(&committed, Some(taken.snapshot_gen))
        .unwrap();
    assert_eq!([mode(&files, "k"), mode(&files, "new")], [0o640, 0o600]);
    // The fake numbers content in the order it comes: the same ids again.
    let mut uploaded = [&b"KEY"[..], b"new"];
    uploaded.sort_by_key(|content| files.cas().insert_file(content));
    drop(files);
    let files = Files::start_with(dir.path(), |cas| {
        cas.insert_file(b"key");
        for content in uploaded {
            cas.insert_file(content);
        }
        vec![file(cas, "k", b"KEY"), file(cas, "new", b"new")]
    });
    assert_eq!([mode(&files, "k"), mode(&files, "new")], [0o640, 0o600]);
}

/// A record names the content: other content at the path shows 644, and the
/// content it was set on shows it again.
#[test]
fn a_checkout_shows_the_mode_on_record_only_for_its_content() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    chmod(&files, "a", 0o600);
    let ino = files.find("a");
    let other = files.tree(&[("a", "new a")], &[("b", "old b")]);
    files.checkout(&other, None).unwrap();
    assert_eq!(mode(&files, "a"), 0o644);
    let back = files.tree(&[("a", "old a")], &[("b", "old b")]);
    files.checkout(&back, None).unwrap();
    assert_eq!(mode(&files, "a"), 0o600);
    // The checkouts gave the node other content: none was made anew.
    assert_eq!(files.find("a"), ino);
}

/// `a` with `content`, executable or not, and `dir/b`.
fn tree_with(files: &Files, content: &str, executable: bool) -> TreeId {
    let cas = files.cas();
    let dir = cas.insert_tree(vec![file(cas, "b", b"old b")]);
    let a = TreeEntry {
        name: "a".to_owned(),
        kind: TreeEntryKind::File {
            file_id: cas.insert_file(content.as_bytes()),
            executable,
            size: Some(content.len() as u64),
        },
    };
    let dir = TreeEntry {
        name: "dir".to_owned(),
        kind: TreeEntryKind::Tree { tree_id: dir },
    };
    cas.insert_tree(vec![a, dir])
}

/// A record names the executable bit too: the same content made executable
/// shows 755, after a restart as well, and 600 again once it is not.
#[test]
fn a_record_applies_only_with_its_executable_bit() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    chmod(&files, "a", 0o600);
    files
        .checkout(&tree_with(&files, "old a", true), None)
        .unwrap();
    assert_eq!(mode(&files, "a"), 0o755);
    drop(files);
    let files = Files::start(dir.path());
    files
        .checkout(&tree_with(&files, "old a", true), None)
        .unwrap();
    assert_eq!(mode(&files, "a"), 0o755, "after a restart");
    files
        .checkout(&tree_with(&files, "old a", false), None)
        .unwrap();
    assert_eq!(mode(&files, "a"), 0o600);
}

/// A node that took its record after a restart leaves memory when the kernel
/// forgets it, as one at the default mode does, and comes back the same.
#[test]
fn a_node_with_its_record_leaves_memory_when_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    chmod(&files, "a", 0o600);
    drop(files);
    let files = Files::start(dir.path());
    let ino = files.find("a");
    assert_eq!(mode(&files, "a"), 0o600);
    files.forget(ino);
    assert!(files.f.store.get_inode(ino).is_none(), "still in memory");
    assert_eq!(mode(&files, "a"), 0o600, "made again");
}

/// A chmod through a handle of a clean file that the user has since unlinked,
/// or renamed another file over, changes that file only: the record of the
/// file now at its path stays, before and after a restart.
#[test]
fn a_chmod_through_a_handle_of_a_replaced_file_keeps_the_record_of_the_new_one() {
    let shown = |rename_over: bool| {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::start(dir.path());
        let (old, fh) = files.open("a");
        if rename_over {
            files.create("", "n", b"old a");
            chmod(&files, "n", 0o600);
            files.rename("n", "a");
        } else {
            files.unlink("", "a").unwrap();
            files.create("", "a", b"old a");
            chmod(&files, "a", 0o600);
        }
        let taken = files.snapshot().unwrap();
        let same = files.tree(&[("a", "old a")], &[("b", "old b")]);
        files.checkout(&same, Some(taken.snapshot_gen)).unwrap();
        let committed = mode(&files, "a");
        let changes = AttrChanges {
            perm: Some(0o644),
            ..AttrChanges::default()
        };
        let (ws, op) = (&files.f.workspace, &files.f.op);
        ws.setattr(op, old, Some(fh), changes).wait().unwrap();
        let old_mode = ws.getattr(op, old).wait().unwrap().attr.perm & 0o7777;
        ws.release(op, old, fh).unwrap();
        let after = mode(&files, "a");
        drop(files);
        let files = Files::start(dir.path());
        [committed, old_mode, after, mode(&files, "a")]
    };
    // The new file, the old one after its chmod, the new one, after a restart.
    let expected = [0o600, 0o644, 0o600, 0o600];
    assert_eq!([shown(false), shown(true)], [expected, expected]);
}
