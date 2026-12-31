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

//! Changes at an ignored path that jj tracks all the same, as a snapshot has
//! reported them there. After a restart they are still changes.

use super::super::super::workspace::AttrChanges;
use super::*;
use crate::cas::SymlinkId;

mod backup;
mod replaced;

const RULES: &str = "*.env\nbuild/\n";

/// With `src/lib.rs`, `src/deep/x.rs` and the symlink `src/link` in the tree.
fn with_source(state_dir: &Path) -> Files {
    with_source_at(state_dir, "src")
}

/// The same with `name` for `src`.
fn with_source_at(state_dir: &Path, name: &str) -> Files {
    let files = Files::start_with(state_dir, |cas| {
        let deep = cas.insert_tree(vec![file(cas, "x.rs", b"old x")]);
        let link = TreeEntryKind::Symlink {
            symlink_id: SymlinkId::new(b"link".to_vec()),
            target: Some("lib.rs".to_owned()),
        };
        let entry = |name: &str, kind| TreeEntry {
            name: name.to_owned(),
            kind,
        };
        let src = cas.insert_tree(vec![
            entry("deep", TreeEntryKind::Tree { tree_id: deep }),
            file(cas, "lib.rs", b"old lib"),
            entry("link", link),
        ]);
        let src = entry(name, TreeEntryKind::Tree { tree_id: src });
        vec![file(cas, ".gitignore", RULES.as_bytes()), src]
    });
    files.overlay.apply_settings(&Settings::default());
    files
}

fn restarted(files: Files, state_dir: &Path) -> Files {
    drop(files);
    with_source(state_dir)
}

fn mkdir(files: &Files, name: &str) {
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let made = ws.mkdir(op, InodeId::ROOT, OsStr::new(name), 0o755);
    made.wait().unwrap();
}

fn changes(files: &Files) -> BTreeMap<String, String> {
    files.reported(&files.snapshot().unwrap())
}

fn index(files: &Files) -> String {
    std::fs::read_to_string(files.overlay.state_dir().join("overlay/index")).unwrap()
}

/// Whether the start asks jj-daemon for a snapshot.
fn is_announced(files: &Files) -> bool {
    let limit = Duration::from_secs(20);
    files.f.workspace.announce_what_was_left(limit).is_none()
}

#[test]
fn an_edit_below_a_directory_renamed_to_an_ignored_name() {
    for to in ["g.env", "build/src"] {
        let dir = tempfile::tempdir().unwrap();
        let files = with_source(dir.path());
        mkdir(&files, "build");
        files.rename("src", to);
        files.snapshot().unwrap();
        files.write(&format!("{to}/lib.rs"), 0, b"NEW");
        files.write(&format!("{to}/deep/x.rs"), 0, b"NEW");
        // New there, so jj has never heard of it.
        files.create(to, "made", b"made");
        let (lib, x) = (format!("{to}/lib.rs"), format!("{to}/deep/x.rs"));
        let expected = map([(&lib, "NEW lib"), (&x, "NEW x")]);
        let before = changes(&files);
        for (path, bytes) in &expected {
            assert_eq!(before.get(path), Some(bytes), "{before:?}");
        }
        assert_eq!(before.get(&format!("{to}/made")), None);

        let mut files = restarted(files, dir.path());
        // The second time no snapshot has come in between.
        for _ in 0..2 {
            assert!(is_announced(&files), "{to}");
            assert!(files.f.workspace.has_changes().unwrap(), "{to}");
            files = restarted(files, dir.path());
        }
        for _ in 0..2 {
            assert_eq!(changes(&files), expected);
            assert_eq!(changes(&files), expected);
            files = restarted(files, dir.path());
        }
        let made = files.find(&format!("{to}/made")).into();
        assert!(files.overlay.classifier().is_ignored_node(made));
    }
}

/// The kill comes before any snapshot could take the edit.
#[test]
fn an_edit_that_no_snapshot_has_taken() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_source(dir.path());
    files.rename("src", "g.env");
    files.snapshot().unwrap();
    files.write("g.env/lib.rs", 0, b"NEW");
    let files = restarted(files, dir.path());
    assert!(is_announced(&files));
    assert_eq!(changes(&files), map([("g.env/lib.rs", "NEW lib")]));
}

/// The rule comes after the edit, so the walk that sees it makes the mark. A
/// new file is no such thing: it counts as ignored after a restart.
#[test]
fn an_edit_that_a_later_rule_ignores() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_source(dir.path());
    files.rename("src", "lib");
    files.snapshot().unwrap();
    files.write("lib/lib.rs", 0, b"NEW");
    files.unlink("lib", "link").unwrap();
    files.create("lib", "link", b"file");
    files.create("", "new.txt", b"new");
    files.snapshot().unwrap();
    files.write(".gitignore", 0, b"/lib/\n*.txt\n#");
    let rules = (".gitignore", "/lib/\n*.txt\n#");
    let edits = [rules, ("lib/lib.rs", "NEW lib"), ("lib/link", "file")];
    let before = changes(&files);
    for (path, bytes) in edits {
        assert_eq!(before.get(path).map(String::as_str), Some(bytes), "{path}");
    }
    let mut files = restarted(files, dir.path());
    for _ in 0..2 {
        assert!(is_announced(&files));
        assert_eq!(changes(&files), map(edits));
        files = restarted(files, dir.path());
    }
    let new = files.find("new.txt").into();
    assert!(files.overlay.classifier().is_ignored_node(new));
}

/// An editor writes another file and gives it the name.
#[test]
fn a_file_that_replaces_a_tracked_one_at_an_ignored_name() {
    for exchange in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = with_source(dir.path());
        files.rename("src", "g.env");
        files.snapshot().unwrap();
        files.write("g.env/lib.rs", 0, b"NEW");
        files.snapshot().unwrap();
        files.create("g.env", "tmp", b"saved");
        if exchange {
            files.exchange("g.env/tmp", "g.env/lib.rs");
        } else {
            files.rename("g.env/tmp", "g.env/lib.rs");
        }
        let files = restarted(files, dir.path());
        let expected = map([("g.env/lib.rs", "saved")]);
        assert_eq!(changes(&files), expected, "exchange: {exchange}");
    }
}

/// Until the first snapshot it still counts as ignored, so it can get a link.
#[test]
fn an_edit_that_gets_a_link_after_the_restart() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_source(dir.path());
    files.rename("src", "g.env");
    files.snapshot().unwrap();
    files.write("g.env/lib.rs", 0, b"NEW");
    let files = restarted(files, dir.path());
    files.link("g.env/lib.rs", "g.env/other");
    let files = restarted(files, dir.path());
    files.f.workspace.restore_links();
    let expected = map([("g.env/lib.rs", "NEW lib")]);
    assert_eq!(changes(&files), expected);
    let other = files.find("g.env/other").into();
    assert!(files.overlay.classifier().is_ignored_node(other));
    let files = restarted(files, dir.path());
    assert_eq!(changes(&files), expected);
}

/// What no rule ignores is a change without a mark. So the edits between a
/// snapshot and its checkout rewrite no index, and an older jjfsd can read it.
#[test]
fn an_edit_that_no_rule_ignores_leaves_the_index_alone() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_source(dir.path());
    files.rename("src", "lib");
    files.write("a", 0, b"NEW");
    files.snapshot().unwrap();
    files.write("a", 0, b"TWO");
    files.write("lib/lib.rs", 0, b"NEW");
    files.unlink("lib", "link").unwrap();
    files.create("lib", "link", b"file");
    let text = index(&files);
    assert!(!text.contains("tracked"), "{text:?}");
    let files = restarted(files, dir.path());
    let expected = [
        ("a", "TWO a"),
        ("lib/lib.rs", "NEW lib"),
        ("lib/link", "file"),
    ];
    assert_eq!(changes(&files), map(expected));
}

/// What a rewrite drops, the next walk may bring back. A kill can come first.
#[test]
fn a_rewrite_keeps_the_mark_by_itself() {
    let fill = |files: &Files| {
        files.create("", "t.env", b"t");
        for _ in 0..200 {
            files.rename("t.env", "u.env");
            files.rename("u.env", "t.env");
        }
        files.unlink("", "t.env").unwrap();
    };
    for at_start in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut files = with_source(dir.path());
        files.rename("src", "g.env");
        files.snapshot().unwrap();
        files.write("g.env/lib.rs", 0, b"NEW");
        fill(&files);
        let before = index(&files).lines().count();
        if at_start {
            files = restarted(files, dir.path());
        } else {
            files.overlay.set_compaction_slack(0);
            files.overlay.compact_index();
        }
        let after = index(&files);
        assert!(after.lines().count() < before / 10, "{after}");
        assert!(after.contains("\ntracked\tg.env/lib.rs\t"), "{after}");
        let files = restarted(files, dir.path());
        assert_eq!(changes(&files), map([("g.env/lib.rs", "NEW lib")]));
    }
}

#[test]
fn an_edit_whose_record_a_compaction_rewrites() {
    let dir = tempfile::tempdir().unwrap();
    let mut files = with_source(dir.path());
    files.rename("src", "g.env");
    files.snapshot().unwrap();
    files.write("g.env/lib.rs", 0, b"NEW");
    // First of an edit in this run, then of one that an earlier run left.
    for _ in 0..2 {
        files.create("", "t.env", b"t");
        for _ in 0..200 {
            files.rename("t.env", "u.env");
            files.rename("u.env", "t.env");
        }
        files.unlink("", "t.env").unwrap();
        let before = index(&files).lines().count();
        files.snapshot().unwrap();
        let after = index(&files).lines().count();
        assert!(after < before / 10, "{before} lines, then {after}");
        files = restarted(files, dir.path());
        assert_eq!(changes(&files), map([("g.env/lib.rs", "NEW lib")]));
    }
}

/// jj tracks a path, not a file: what moves on is judged where it is then, as
/// without a restart. What comes to the path is the next edit there, until jj
/// has no such path.
#[test]
fn what_leaves_the_path_is_judged_anew() {
    let start = |dir: &Path| {
        let files = with_source(dir);
        files.rename("src", "g.env");
        files.snapshot().unwrap();
        files.write("g.env/lib.rs", 0, b"NEW");
        files
    };
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    files.rename("g.env", "h.env");
    let files = restarted(files, dir.path());
    assert_eq!(changes(&files), map([]));
    let moved = files.find("h.env/lib.rs").into();
    assert!(files.overlay.classifier().is_ignored_node(moved));

    // A new file at the path, which the last snapshot still has.
    let dir = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    files.unlink("g.env", "lib.rs").unwrap();
    files.create("g.env", "lib.rs", b"secret");
    let made = files.find("g.env/lib.rs").into();
    assert!(!files.overlay.classifier().is_ignored_node(made));
    let files = restarted(files, dir.path());
    assert_eq!(changes(&files), map([("g.env/lib.rs", "secret")]));

    // The start finds a commit without the directory.
    for snapshots in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let files = start(dir.path());
        files.unlink("g.env", "lib.rs").unwrap();
        if snapshots {
            files.snapshot().unwrap();
        }
        let files = restarted(files, dir.path());
        mkdir(&files, "g.env");
        files.create("g.env", "lib.rs", b"secret");
        assert_eq!(changes(&files), map([]), "{snapshots}");
        let files = restarted(files, dir.path());
        assert_eq!(changes(&files), map([]), "{snapshots}");
    }
}

#[test]
fn an_edit_that_cannot_be_marked_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_source(dir.path());
    files.rename("src", "g.env");
    files.snapshot().unwrap();
    let ino = files.find("g.env/lib.rs");
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let flags = OpenFlags::new(libc::O_RDWR);
    let fh = ws.open(op, ino, flags).unwrap().fh;
    files.overlay.fail_index_appends(1);
    let refused = ws.write(op, ino, fh, 0, b"NEW", flags).wait().unwrap_err();
    assert_eq!(refused.errno(), libc::ENOSPC);
    assert_eq!(ws.read(op, ino, fh, 0, 9).wait().unwrap(), b"old lib");
    ws.write(op, ino, fh, 0, b"NEW", flags).wait().unwrap();
    ws.release(op, ino, fh).unwrap();
    let files = restarted(files, dir.path());
    assert_eq!(changes(&files), map([("g.env/lib.rs", "NEW lib")]));
}

/// `src` is `g.env`, as a snapshot has reported, and `g.env/lib.rs` is edited.
fn with_an_edit(state_dir: &Path) -> Files {
    let files = with_source(state_dir);
    files.rename("src", "g.env");
    files.snapshot().unwrap();
    files.write("g.env/lib.rs", 0, b"NEW");
    files
}

fn is_ignored(files: &Files, path: &str) -> bool {
    let ino = files.find(path).into();
    files.overlay.classifier().is_ignored_node(ino)
}

fn symlink_in(files: &Files, dir: &str, name: &str, target: &str) {
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let parent = files.find(dir);
    let made = ws.symlink(op, parent, OsStr::new(name), OsStr::new(target));
    made.wait().unwrap();
}

/// jj tracks the path as long as the last snapshot has it. So another file that
/// takes it is a change, whether it replaces the tracked file or comes after
/// that was deleted: editors save in both ways. A link is refused there, as at
/// any name that is not ignored. After a restart with a commit that does not
/// have the path the file is ignored. It may hold secrets, so no start may take
/// it for the edit.
#[test]
fn what_takes_the_name_of_a_tracked_file_is_a_change() {
    for how in ["create", "rename", "rename over", "link", "exchange"] {
        for (restart_first, snapshot) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let what = format!("{how}, restart: {restart_first}, snapshot: {snapshot}");
            let dir = tempfile::tempdir().unwrap();
            let mut files = with_an_edit(dir.path());
            let is_removed = !["rename over", "exchange"].contains(&how);
            if is_removed {
                files.unlink("g.env", "lib.rs").unwrap();
                if restart_first {
                    // Nothing is left in the directory, so it is gone.
                    files = restarted(files, dir.path());
                    mkdir(&files, "g.env");
                }
            } else if restart_first {
                // The path counts as reported until a snapshot has looked.
                continue;
            }
            files.create("", "s.env", b"secret");
            let is_tracked = !restart_first;
            if how == "link" && is_tracked {
                let (ws, op) = (&files.f.workspace, &files.f.op);
                let (ino, to) = (files.find("s.env"), files.find("g.env"));
                let linked = ws.link(op, ino, to, OsStr::new("lib.rs")).wait();
                assert_eq!(linked.unwrap_err().errno(), libc::EPERM, "{what}");
                for _ in 0..2 {
                    let told = changes(&files);
                    assert!(!told.values().any(|it| it == "secret"), "{what}");
                    assert_eq!(files.content("s.env"), "secret", "{what}");
                    files = restarted(files, dir.path());
                }
                continue;
            }
            match how {
                "create" => files.create("g.env", "lib.rs", b"secret"),
                "link" => files.link("s.env", "g.env/lib.rs"),
                "exchange" => files.exchange("s.env", "g.env/lib.rs"),
                _ => files.rename("s.env", "g.env/lib.rs"),
            }
            if is_tracked {
                assert!(!is_ignored(&files, "g.env/lib.rs"), "{what}");
                if snapshot {
                    assert_eq!(changes(&files)["g.env/lib.rs"], "secret", "{what}");
                }
                for _ in 0..2 {
                    files = restarted(files, dir.path());
                    assert_eq!(changes(&files)["g.env/lib.rs"], "secret", "{what}");
                    assert!(!is_ignored(&files, "g.env/lib.rs"), "{what}");
                }
                continue;
            }
            assert!(is_ignored(&files, "g.env/lib.rs"), "{what}");
            if snapshot {
                let told = changes(&files);
                assert_ne!(told.get("g.env/lib.rs").map(|at| &**at), Some("secret"));
            }
            let mut files = restarted(files, dir.path());
            for _ in 0..2 {
                files.f.workspace.restore_links();
                assert_eq!(changes(&files).get("g.env/lib.rs"), None, "{what}");
                assert!(is_ignored(&files, "g.env/lib.rs"), "{what}");
                files = restarted(files, dir.path());
            }
        }
    }
}

/// The same for a directory with such a file, which takes the place of the
/// directory.
#[test]
fn an_ignored_directory_that_takes_the_place_stays_ignored() {
    for snapshot in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = with_an_edit(dir.path());
        mkdir(&files, "s.env");
        files.create("s.env", "lib.rs", b"secret");
        files.rename("g.env", "old.env");
        files.rename("s.env", "g.env");
        assert!(is_ignored(&files, "g.env/lib.rs"));
        if snapshot {
            files.snapshot().unwrap();
        }
        let files = restarted(files, dir.path());
        assert_eq!(changes(&files).get("g.env/lib.rs"), None, "{snapshot}");
        assert!(is_ignored(&files, "g.env/lib.rs"));
    }
}

/// After a restart the path counts as reported, but only until a snapshot has
/// found nothing there.
#[test]
fn a_path_whose_edit_is_deleted_after_a_restart_is_forgotten() {
    for snapshot_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = with_an_edit(dir.path());
        files.create("g.env", "other", b"stays");
        let files = restarted(files, dir.path());
        if snapshot_first {
            files.snapshot().unwrap();
        }
        files.unlink("g.env", "lib.rs").unwrap();
        assert_eq!(changes(&files), map([]));
        files.create("", "s.env", b"secret");
        files.rename("s.env", "g.env/lib.rs");
        assert!(is_ignored(&files, "g.env/lib.rs"), "{snapshot_first}");
        assert_eq!(changes(&files), map([]));
        let files = restarted(files, dir.path());
        assert_eq!(changes(&files), map([]));
    }
}

/// jj has the path from the last snapshot, so what is made there again is the
/// next edit, whatever the rules say.
#[test]
fn an_edit_made_by_a_delete_and_a_create() {
    for symlink in [false, true] {
        for restart_first in [false, true] {
            let what = format!("symlink: {symlink}, restart: {restart_first}");
            let dir = tempfile::tempdir().unwrap();
            let mut files = with_an_edit(dir.path());
            files.snapshot().unwrap();
            if restart_first {
                // So that the directory is still there.
                files.create("g.env", "other", b"stays");
                files = restarted(files, dir.path());
                files.snapshot().unwrap();
            }
            files.unlink("g.env", "lib.rs").unwrap();
            if symlink {
                symlink_in(&files, "g.env", "lib.rs", "other");
            } else {
                files.create("g.env", "lib.rs", b"again");
            }
            let expected = if symlink { "-> other" } else { "again" };
            let mut files = restarted(files, dir.path());
            for _ in 0..2 {
                assert_eq!(changes(&files), map([("g.env/lib.rs", expected)]), "{what}");
                files = restarted(files, dir.path());
            }
        }
    }
}

/// The edit is a change again as soon as it is back, so also after a kill.
#[test]
fn an_edit_that_is_moved_away_and_back() {
    let to_and_fro = [("g.env/lib.rs", "g.env/x"), ("g.env", "h.env")];
    for (from, to) in to_and_fro {
        for restart_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut files = with_an_edit(dir.path());
            if restart_first {
                files = restarted(files, dir.path());
            }
            files.rename(from, to);
            files.rename(to, from);
            let files = restarted(files, dir.path());
            let expected = map([("g.env/lib.rs", "NEW lib")]);
            assert_eq!(changes(&files), expected, "{from}, {restart_first}");
        }
    }
}

/// Another changed file that takes the path is the next edit there.
#[test]
fn a_changed_file_that_takes_the_path() {
    for exchange in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = with_an_edit(dir.path());
        files.write("a", 0, b"NEW");
        if exchange {
            files.exchange("a", "g.env/lib.rs");
        } else {
            files.rename("a", "g.env/lib.rs");
        }
        assert!(!is_ignored(&files, "g.env/lib.rs"));
        let files = restarted(files, dir.path());
        let found = changes(&files);
        let at_path = found.get("g.env/lib.rs").map(|bytes| &**bytes);
        assert_eq!(at_path, Some("NEW a"), "exchange: {exchange}");
    }
}

/// The mode is written with the record, which says that jj tracks the path.
#[test]
fn an_edit_whose_mode_changes() {
    for restart_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut files = with_an_edit(dir.path());
        if restart_first {
            files = restarted(files, dir.path());
        }
        let ino = files.find("g.env/lib.rs");
        let (ws, op) = (&files.f.workspace, &files.f.op);
        let changed = AttrChanges {
            perm: Some(0o755),
            ..Default::default()
        };
        ws.setattr(op, ino, None, changed).wait().unwrap();
        let files = restarted(files, dir.path());
        assert_eq!(changes(&files), map([("g.env/lib.rs", "NEW lib")]));
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let there = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &there);
        } else {
            std::fs::copy(entry.path(), there).unwrap();
        }
    }
}

/// Makes jjfsd read every listing again that it needs.
fn forget_listings(files: &Files) {
    for n in 0..5000u32 {
        let id = TreeId::new(n.to_be_bytes().to_vec());
        files.overlay.keep_listing(&id, Default::default());
    }
}

/// Without the listing of the tree that was reported, nobody can tell a new
/// file from one that came with the directory. A walk that lacks it fetches it
/// and begins again. A kill in between must not leave the new file marked, as
/// it is ignored.
#[test]
fn a_walk_marks_nothing_in_doubt() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_source(dir.path());
    files.rename("src", "lib");
    files.snapshot().unwrap();
    files.write("lib/lib.rs", 0, b"NEW");
    files.create("lib", "notes.txt", b"secret");
    files.write(".gitignore", 0, b"*.txt\n#");
    // The new file made jjfsd read it. The new directory makes it read that of
    // the root again, so only the one of `lib` is missing.
    forget_listings(&files);
    mkdir(&files, "made");
    files.create("made", "new", b"new");

    // What a kill at each fetch would leave.
    let killed = Arc::new(Mutex::new(Vec::new()));
    let (copies, from) = (Arc::clone(&killed), dir.path().to_owned());
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "snapshot:fetched" {
            let copy = tempfile::tempdir().unwrap();
            copy_dir(&from, copy.path());
            copies.lock().unwrap().push(copy);
        }
    })));
    assert_eq!(changes(&files).get("lib/notes.txt"), None);
    files.overlay.set_test_hook(None);
    let killed = std::mem::take(&mut *killed.lock().unwrap());
    assert!(!killed.is_empty(), "the walk had all it needs");
    for copy in &killed {
        let files = with_source(copy.path());
        let found = changes(&files);
        assert_eq!(found.get("lib/notes.txt"), None, "{found:?}");
        assert!(is_ignored(&files, "lib/notes.txt"));
        assert_eq!(found["lib/lib.rs"], "NEW lib");
    }
}

/// The same for a new file that a snapshot has reported before a rule ignored
/// it, made again: a restart takes it for an ignored one, and the doubt must
/// not change that.
#[test]
fn a_new_entry_is_not_marked_in_doubt() {
    for symlink in [false, true] {
        for forgets in [false, true] {
            let what = format!("symlink: {symlink}, forgets: {forgets}");
            let dir = tempfile::tempdir().unwrap();
            let files = with_source(dir.path());
            files.rename("src", "lib");
            files.create("lib", "notes.txt", b"new");
            files.snapshot().unwrap();
            files.write(".gitignore", 0, b"*.txt\n#");
            files.snapshot().unwrap();
            files.unlink("lib", "notes.txt").unwrap();
            if forgets {
                forget_listings(&files);
            }
            if symlink {
                symlink_in(&files, "lib", "notes.txt", "secret");
            } else {
                files.create("lib", "notes.txt", b"secret");
            }
            let files = restarted(files, dir.path());
            assert_eq!(changes(&files).get("lib/notes.txt"), None, "{what}");
            assert!(is_ignored(&files, "lib/notes.txt"), "{what}");
        }
    }
}

/// What can't be fetched does not stop an edit, which then has no mark. It gets
/// that from the next walk, which knows.
#[test]
fn an_edit_in_doubt_is_marked_by_the_next_walk() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_source(dir.path());
    files.rename("src", "g.env");
    files.snapshot().unwrap();
    files.find("g.env/lib.rs");
    forget_listings(&files);
    let daemon = &files.f.daemon.fake;
    let error = VfsError::unavailable("no jj-daemon");
    daemon.inject_error_at(Rpc::ReadTree, "g.env", error);
    files.write("g.env/lib.rs", 0, b"NEW");
    assert!(!index(&files).contains("tracked"));
    daemon.clear_error(Rpc::ReadTree);
    assert_eq!(changes(&files)["g.env/lib.rs"], "NEW lib");
    let files = restarted(files, dir.path());
    assert_eq!(changes(&files), map([("g.env/lib.rs", "NEW lib")]));
}

/// The bytes of the edit are gone, and an ignored file that a crash left
/// halfway through a rename gets the path instead. It does not get the mark.
#[test]
fn a_start_that_puts_another_file_at_the_path_does_not_mark_it() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_an_edit(dir.path());
    files.create("g.env", "other", b"secret");
    drop(files);
    let path = dir.path().join("overlay/index");
    let text = std::fs::read_to_string(&path).unwrap();
    let aside = crate::overlay_index::aside_path(99, "g.env/lib.rs", None);
    let bytes = |name: &str| {
        let line = text
            .lines()
            .rfind(|line| line.contains(&format!("\t{name}\t")));
        line.unwrap().split('\t').nth(3).unwrap().to_owned()
    };
    let lost = dir.path().join("overlay/data").join(bytes("g.env/lib.rs"));
    std::fs::remove_file(lost).unwrap();
    std::fs::write(&path, format!("{text}mv\tg.env/other\t{aside}\n")).unwrap();
    let files = with_source(dir.path());
    let (ws, op, ino) = (&files.f.workspace, &files.f.op, files.find("g.env/lib.rs"));
    let fh = ws.open(op, ino, OpenFlags::new(libc::O_RDONLY)).unwrap().fh;
    assert_eq!(ws.read(op, ino, fh, 0, 9).wait().unwrap(), b"secret");
    ws.release(op, ino, fh).unwrap();
    assert_eq!(changes(&files), map([]));
    assert!(is_ignored(&files, "g.env/lib.rs"));
    let files = restarted(files, dir.path());
    assert_eq!(changes(&files), map([]));
}

/// The first edit after a new rule replaces the file, and nothing in memory
/// says that the path came with the directory. So that is fetched before the
/// edit is recorded.
#[test]
fn a_file_replaced_right_after_a_new_rule() {
    for how in ["create", "symlink", "rename", "exchange"] {
        let dir = tempfile::tempdir().unwrap();
        let files = with_source(dir.path());
        files.rename("src", "lib");
        files.write("lib/lib.rs", 0, b"NEW");
        files.write("a", 0, b"NEW");
        files.snapshot().unwrap();
        files.write(".gitignore", 0, b"*.rs\n#");
        forget_listings(&files);
        let expected = match how {
            "create" => {
                files.unlink("lib", "lib.rs").unwrap();
                files.create("lib", "lib.rs", b"again");
                "again"
            }
            "symlink" => {
                files.unlink("lib", "lib.rs").unwrap();
                symlink_in(&files, "lib", "lib.rs", "other");
                "-> other"
            }
            "rename" => {
                files.rename("a", "lib/lib.rs");
                "NEW a"
            }
            _ => {
                files.exchange("a", "lib/lib.rs");
                "NEW a"
            }
        };
        let files = restarted(files, dir.path());
        let found = changes(&files);
        let at_path = found.get("lib/lib.rs").map(|bytes| &**bytes);
        assert_eq!(at_path, Some(expected), "{how}");
    }
}

/// While a program writes to the file past jjfsd, a snapshot leaves it out. The
/// path must not be forgotten for that.
#[test]
fn an_edit_that_the_first_snapshot_has_to_leave_out() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_an_edit(dir.path());
    let files = restarted(files, dir.path());
    let ino = files.find("g.env/lib.rs").into();
    let classifier = files.overlay.classifier();
    assert!(classifier.hold(ino));
    assert_eq!(changes(&files), map([]));
    assert!(classifier.release_hold(ino));
    files.write("a", 0, b"NEW");
    let expected = map([("a", "NEW a"), ("g.env/lib.rs", "NEW lib")]);
    assert_eq!(changes(&files), expected);
}
