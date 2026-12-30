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

//! Editors that move the old file to a backup and create a new one, as Vim and
//! Emacs do by default, in a directory that a snapshot has reported at an
//! ignored name. jj tracks the name until a snapshot has reported it as
//! deleted, so the new file is a change. After that report it is free.

use super::*;

const SAVED: &str = "saved it";

#[derive(Clone, Copy, Debug)]
enum Step {
    /// The file gets the name of the backup, over an older one if that is
    /// there.
    Backup,
    /// `open` with `O_CREAT` and `O_TRUNC`, `write` and `close`.
    Write,
    DropBackup,
}

const VIM: &[Step] = &[Step::Backup, Step::Write, Step::DropBackup];
const EMACS: &[Step] = &[Step::Backup, Step::Write];

fn is_there(files: &Files, dir: &str, name: &str) -> bool {
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let found = ws.lookup(op, files.find(dir), OsStr::new(name)).wait();
    matches!(found.unwrap(), LookupResult::Found(_))
}

fn make(files: &Files, step: Step, dir: &str, name: &str) {
    let (path, backup) = (format!("{dir}/{name}"), format!("{name}~"));
    match step {
        Step::Backup => files.rename(&path, &format!("{dir}/{backup}")),
        // A restart may have brought the committed file back. This is longer.
        Step::Write if is_there(files, dir, name) => files.write(&path, 0, SAVED.as_bytes()),
        Step::Write => files.create(dir, name, SAVED.as_bytes()),
        // An unedited file has no record, so a restart brings no backup back.
        Step::DropBackup if !is_there(files, dir, &backup) => {}
        Step::DropBackup => files.unlink(dir, &backup).unwrap(),
    }
}

/// Returns the errno, 0 for none.
fn try_link(files: &Files, from: &str, to: &str) -> i32 {
    let (dir, name) = to.rsplit_once('/').unwrap();
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let linked = ws.link(op, files.find(from), files.find(dir), OsStr::new(name));
    linked.wait().map_or_else(|error| error.errno(), |_| 0)
}

/// `src` is `g.env`, and a snapshot has reported that.
fn moved(state_dir: &Path) -> Files {
    let files = with_source(state_dir);
    files.rename("src", "g.env");
    files.snapshot().unwrap();
    files
}

fn change(files: &Files, path: &str) -> Option<String> {
    changes(files).get(path).cloned()
}

/// No restart, or one after each of the steps. A start finds the commit from
/// before the snapshot, or the one that jj-daemon made of it.
#[test]
fn a_save_that_moves_the_old_file_to_a_backup() {
    let mut wrong = Vec::new();
    for (editor, steps) in [("vim", VIM), ("emacs", EMACS)] {
        for (dir, name) in [("g.env", "lib.rs"), ("g.env/deep", "x.rs")] {
            for older_backup in [false, true] {
                for restart_after in 0..=steps.len() {
                    for tree in ["src", "g.env"] {
                        // jj has no such name in the old commit, see below.
                        if restart_after == 1 && tree == "src" {
                            continue;
                        }
                        let what = format!(
                            "{editor}, {dir}/{name}, older backup: {older_backup}, restart after \
                             {restart_after}, tree with {tree}"
                        );
                        let state = tempfile::tempdir().unwrap();
                        let mut files = moved(state.path());
                        if older_backup {
                            files.create(dir, &format!("{name}~"), b"older");
                        }
                        for (n, step) in steps.iter().enumerate() {
                            make(&files, *step, dir, name);
                            if n + 1 == restart_after {
                                drop(files);
                                files = with_source_at(state.path(), tree);
                            }
                        }
                        let path = format!("{dir}/{name}");
                        assert_eq!(files.content(&path), SAVED, "{what}");
                        let mut is_right = true;
                        for _ in 0..2 {
                            let told = changes(&files);
                            is_right &= told.get(&path).is_some_and(|it| it == SAVED);
                            is_right &= !told.contains_key(&format!("{path}~"));
                        }
                        for _ in 0..2 {
                            drop(files);
                            files = with_source_at(state.path(), tree);
                            is_right &= changes(&files) == map([(&path, SAVED)]);
                        }
                        assert_eq!(files.content(&path), SAVED, "{what}");
                        if !is_right {
                            wrong.push(what);
                        }
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "not a change: {wrong:#?}");
}

/// No snapshot comes between the saves.
#[test]
fn several_saves_with_a_backup() {
    for steps in [VIM, EMACS] {
        let state = tempfile::tempdir().unwrap();
        let files = moved(state.path());
        for _ in 0..3 {
            for step in steps {
                make(&files, *step, "g.env", "lib.rs");
            }
        }
        assert_eq!(change(&files, "g.env/lib.rs").as_deref(), Some(SAVED));
        assert_eq!(change(&files, "g.env/lib.rs~"), None);
        let files = restarted(files, state.path());
        assert_eq!(changes(&files), map([("g.env/lib.rs", SAVED)]));
    }
}

/// The symlink is saved as one.
#[test]
fn a_symlink_that_is_made_again() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    files.rename("g.env/link", "g.env/link~");
    symlink_in(&files, "g.env", "link", "elsewhere");
    let expected = Some("-> elsewhere");
    assert_eq!(change(&files, "g.env/link").as_deref(), expected);
    let files = restarted(files, state.path());
    assert_eq!(change(&files, "g.env/link").as_deref(), expected);
}

/// Only the listing of the reported tree is missing. If it can't be fetched,
/// the save is a change, too. The next snapshot tells a new ignored file apart.
#[test]
fn a_save_with_a_backup_that_needs_a_listing() {
    for is_away in [false, true] {
        let state = tempfile::tempdir().unwrap();
        let files = moved(state.path());
        files.rename("g.env/lib.rs", "g.env/lib.rs~");
        forget_listings(&files);
        // Reads the listing of the root again.
        mkdir(&files, "made");
        files.create("made", "made.env", b"made");
        let daemon = &files.f.daemon.fake;
        if is_away {
            let error = VfsError::unavailable("no jj-daemon");
            daemon.inject_error_at(Rpc::ReadTree, "g.env", error);
        }
        files.create("g.env", "lib.rs", SAVED.as_bytes());
        files.create("g.env", "new", b"secret");
        assert!(!is_ignored(&files, "g.env/lib.rs"), "{is_away}");
        daemon.clear_error(Rpc::ReadTree);
        for _ in 0..2 {
            let told = changes(&files);
            assert_eq!(told["g.env/lib.rs"], SAVED, "{is_away}");
            assert_eq!(told.get("g.env/new"), None, "{is_away}");
        }
        assert!(is_ignored(&files, "g.env/new"), "{is_away}");
        let files = restarted(files, state.path());
        assert_eq!(changes(&files), map([("g.env/lib.rs", SAVED)]));
    }
}

/// jj-daemon still refuses the tree of the moved directory when the snapshot
/// comes, so nothing tells an ignored new file from one that jj tracks. Neither
/// is left out or uploaded: the snapshot fails.
#[test]
fn a_snapshot_while_the_moved_tree_is_still_refused() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    files.rename("g.env/lib.rs", "g.env/lib.rs~");
    forget_listings(&files);
    let daemon = &files.f.daemon.fake;
    let error = VfsError::unavailable("no jj-daemon");
    daemon.inject_error_at(Rpc::ReadTree, "g.env", error);
    files.create("g.env", "lib.rs", SAVED.as_bytes());
    files.create("g.env", "new", b"secret");
    for _ in 0..2 {
        let told = files.snapshot().map(|told| files.reported(&told));
        assert!(told.is_err(), "{told:?}");
    }
    daemon.clear_error(Rpc::ReadTree);
    for _ in 0..2 {
        let told = changes(&files);
        assert_eq!(told["g.env/lib.rs"], SAVED);
        assert_eq!(told.get("g.env/lib.rs~"), None);
        assert_eq!(told.get("g.env/new"), None);
    }
    assert!(is_ignored(&files, "g.env/new"));
}

/// The start finds the commit from before the snapshot, so jj has no such name,
/// and nothing on disk says that a snapshot had it. The bytes stay.
#[test]
fn a_restart_in_a_save_that_finds_the_old_commit() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    // So that the backup, and with it the directory, has a record.
    files.write("g.env/lib.rs", 0, b"NEW");
    make(&files, Step::Backup, "g.env", "lib.rs");
    let files = restarted(files, state.path());
    make(&files, Step::Write, "g.env", "lib.rs");
    assert!(is_ignored(&files, "g.env/lib.rs"));
    assert_eq!(changes(&files), map([]));
    let files = restarted(files, state.path());
    assert_eq!(files.content("g.env/lib.rs"), SAVED);
    assert_eq!(files.content("g.env/lib.rs~"), "NEW lib");
}

/// jj does not track the name any more, whatever has made it free and however
/// the ignored file comes there.
#[test]
fn what_comes_after_the_reported_deletion_stays_ignored() {
    let mut wrong = Vec::new();
    for gone in [
        "deleted",
        "edited and deleted",
        "moved away",
        "saved and deleted",
        "directory moved away",
        "directory deleted",
        "top moved away",
        "top deleted",
        "top replaced",
    ] {
        for how in ["create", "symlink", "rename", "link"] {
            for restart in [false, true] {
                let what = format!("{gone}, {how}, restart: {restart}");
                let state = tempfile::tempdir().unwrap();
                let mut files = moved(state.path());
                files.create("", "s.env", b"secret");
                let (dir, name) = match gone {
                    "directory moved away" | "directory deleted" => ("g.env/deep", "x.rs"),
                    _ => ("g.env", "lib.rs"),
                };
                let path = format!("{dir}/{name}");
                let rmdir = |files: &Files, parent: InodeId, name: &str| {
                    let (ws, op) = (&files.f.workspace, &files.f.op);
                    ws.rmdir(op, parent, OsStr::new(name)).wait().unwrap();
                };
                match gone {
                    "deleted" => files.unlink(dir, name).unwrap(),
                    "edited and deleted" => {
                        files.write(&path, 0, b"NEW");
                        files.snapshot().unwrap();
                        files.unlink(dir, name).unwrap();
                    }
                    "moved away" => files.rename(&path, "g.env/lib.rs~"),
                    "saved and deleted" => {
                        for step in VIM {
                            make(&files, *step, dir, name);
                        }
                        files.unlink(dir, name).unwrap();
                    }
                    "directory moved away" => files.rename("g.env/deep", "g.env/old"),
                    "directory deleted" => {
                        files.unlink(dir, name).unwrap();
                        rmdir(&files, files.find("g.env"), "deep");
                    }
                    "top deleted" => {
                        files.unlink("g.env/deep", "x.rs").unwrap();
                        rmdir(&files, files.find("g.env"), "deep");
                        files.unlink("g.env", "lib.rs").unwrap();
                        files.unlink("g.env", "link").unwrap();
                        rmdir(&files, InodeId::ROOT, "g.env");
                    }
                    _ => files.rename("g.env", "h.env"),
                }
                if gone == "top replaced" {
                    files.rename("dir", "g.env");
                }
                files.snapshot().unwrap();
                if restart {
                    files = restarted(files, state.path());
                }
                // Whatever is missing for the path.
                let mut parent = InodeId::ROOT;
                for part in dir.split('/') {
                    let (ws, op) = (&files.f.workspace, &files.f.op);
                    let found = ws.lookup(op, parent, OsStr::new(part)).wait().unwrap();
                    parent = match found {
                        LookupResult::Found(entry) => entry.attr.ino,
                        LookupResult::NotFound { .. } => {
                            let made = ws.mkdir(op, parent, OsStr::new(part), 0o755);
                            made.wait().unwrap().attr.ino
                        }
                    };
                }
                match how {
                    "create" => files.create(dir, name, b"secret"),
                    "symlink" => symlink_in(&files, dir, name, "secret"),
                    "rename" => files.rename("s.env", &path),
                    _ if try_link(&files, "s.env", &path) != 0 => {
                        wrong.push(what);
                        continue;
                    }
                    _ => {}
                }
                let is_uploaded = |files: &Files| {
                    let told = changes(files);
                    told.values().any(|it| it.contains("secret"))
                };
                let mut is_wrong = !is_ignored(&files, &path) || is_uploaded(&files);
                let files = restarted(files, state.path());
                is_wrong |= is_uploaded(&files);
                if is_wrong {
                    wrong.push(what);
                }
            }
        }
    }
    assert!(wrong.is_empty(), "in the commit: {wrong:#?}");
}

/// The same for a snapshot that comes in the middle of a save.
#[test]
fn a_snapshot_in_the_middle_of_a_save_frees_the_name() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    make(&files, Step::Backup, "g.env", "lib.rs");
    assert_eq!(change(&files, "g.env/lib.rs").as_deref(), Some("(deleted)"));
    make(&files, Step::Write, "g.env", "lib.rs");
    assert!(is_ignored(&files, "g.env/lib.rs"));
    assert_eq!(change(&files, "g.env/lib.rs").as_deref(), Some("(deleted)"));
    let files = restarted(files, state.path());
    assert_eq!(changes(&files), map([]));
    assert_eq!(files.content("g.env/lib.rs"), SAVED);
}

/// Names that the tree of the directory does not have were never tracked.
#[test]
fn a_backup_and_other_new_names_stay_ignored() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    symlink_in(&files, "g.env", ".#lib.rs", "me@host");
    files.create("g.env", ".lib.rs.swp", b"swap");
    files.create("g.env", "4913", b"");
    files.unlink("g.env", "4913").unwrap();
    for step in EMACS {
        make(&files, *step, "g.env", "lib.rs");
    }
    // Which takes the backup, a file as in the tree, into the overlay.
    assert_eq!(change(&files, "g.env/lib.rs~"), None);
    for name in [".#lib.rs", ".lib.rs.swp", "lib.rs~"] {
        assert!(is_ignored(&files, &format!("g.env/{name}")), "{name}");
    }
    let files = restarted(files, state.path());
    assert_eq!(changes(&files), map([("g.env/lib.rs", SAVED)]));
}

/// The whole directory goes and comes back, with a snapshot in between. An edit
/// in it is a change, and so is a save once a snapshot has found it there
/// again.
#[test]
fn a_directory_that_is_moved_away_and_back() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    files.rename("g.env", "h.env");
    files.snapshot().unwrap();
    files.rename("h.env", "g.env");
    files.write("g.env/deep/x.rs", 0, b"NEW");
    assert_eq!(change(&files, "g.env/deep/x.rs").as_deref(), Some("NEW x"));
    for step in VIM {
        make(&files, *step, "g.env", "lib.rs");
    }
    let files = restarted(files, state.path());
    let expected = map([("g.env/lib.rs", SAVED), ("g.env/deep/x.rs", "NEW x")]);
    assert_eq!(changes(&files), expected);
}

/// Replaces `dir/name` as some editor or program does.
fn save(files: &Files, how: &str, dir: &str, name: &str) {
    let path = format!("{dir}/{name}");
    match how {
        "vim" => VIM.iter().for_each(|step| make(files, *step, dir, name)),
        "emacs" => EMACS.iter().for_each(|step| make(files, *step, dir, name)),
        "rename over" => {
            files.create(dir, "tmp", SAVED.as_bytes());
            files.rename(&format!("{dir}/tmp"), &path);
        }
        _ => files.write(&path, 0, SAVED.as_bytes()),
    }
}

/// A directory leaves its name, a snapshot sees that, and it is back. A save in
/// it before the next snapshot is a change, as an edit in place is.
#[test]
fn a_save_right_after_the_directory_is_moved_back() {
    let mut wrong = Vec::new();
    for (moved_dir, away, dir, name) in [
        ("g.env", "h.env", "g.env", "lib.rs"),
        ("g.env", "h.env", "g.env/deep", "x.rs"),
        ("g.env/deep", "g.env/old", "g.env/deep", "x.rs"),
    ] {
        for how in ["vim", "emacs", "rename over", "plain write"] {
            let what = format!("{moved_dir} away, {how} of {dir}/{name}");
            let state = tempfile::tempdir().unwrap();
            let files = moved(state.path());
            files.rename(moved_dir, away);
            files.snapshot().unwrap();
            files.rename(away, moved_dir);
            save(&files, how, dir, name);
            let path = format!("{dir}/{name}");
            let is_right = |files: &Files| {
                let told = change(files, &path);
                told.is_some_and(|it| it.starts_with(SAVED))
            };
            let mut ok = !is_ignored(&files, &path) && is_right(&files);
            ok &= is_right(&restarted(files, state.path()));
            if !ok {
                wrong.push(what);
            }
        }
    }
    assert!(wrong.is_empty(), "not a change: {wrong:#?}");
}

/// What the snapshot of the directory at its other name reported as deleted
/// stays free after it is back.
#[test]
fn a_file_deleted_while_the_directory_was_away_stays_free() {
    for (moved_dir, away, dir, name) in [
        ("g.env", "h.env", "g.env", "lib.rs"),
        ("g.env/deep", "g.env/old", "g.env/deep", "x.rs"),
    ] {
        let state = tempfile::tempdir().unwrap();
        let files = moved(state.path());
        files.rename(moved_dir, away);
        files.unlink(away, name).unwrap();
        files.snapshot().unwrap();
        files.rename(away, moved_dir);
        files.create("", "s.env", b"secret");
        let path = format!("{dir}/{name}");
        files.rename("s.env", &path);
        assert!(is_ignored(&files, &path), "{path}");
        let told = change(&files, &path);
        assert!(!told.is_some_and(|it| it == "secret"), "{path}");
    }
}

/// Another directory that comes to the name is not the one that left it.
#[test]
fn another_directory_at_a_name_that_was_left_brings_no_tracked_names() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    files.rename("g.env/deep", "kept.env");
    files.rename("g.env", "h.env");
    files.snapshot().unwrap();
    // It has `x.rs`, which the directory that was here did not.
    files.rename("kept.env", "g.env");
    files.unlink("g.env", "x.rs").unwrap();
    files.create("g.env", "x.rs", b"secret");
    assert!(is_ignored(&files, "g.env/x.rs"));
}

/// Has the next snapshot fail when it uploads, after its walk.
fn fail_a_snapshot(files: &Files) {
    // So that there is something to upload.
    files.write("a", 0, b"NEW");
    let daemon = &files.f.daemon.fake;
    daemon.inject_error(Rpc::WriteFile, VfsError::unavailable("no jj-daemon"));
    assert!(files.snapshot().is_err(), "the snapshot was to fail");
    daemon.clear_error(Rpc::WriteFile);
}

/// jj never hears of what a failed snapshot saw as deleted or gone, so its last
/// snapshot still has the name.
#[test]
fn a_failed_snapshot_frees_no_name() {
    for away in [false, true] {
        let state = tempfile::tempdir().unwrap();
        let files = moved(state.path());
        if away {
            files.rename("g.env", "h.env");
            fail_a_snapshot(&files);
            files.rename("h.env", "g.env");
            save(&files, "vim", "g.env", "lib.rs");
        } else {
            make(&files, Step::Backup, "g.env", "lib.rs");
            fail_a_snapshot(&files);
            make(&files, Step::Write, "g.env", "lib.rs");
        }
        assert!(!is_ignored(&files, "g.env/lib.rs"), "{away}");
        let told = change(&files, "g.env/lib.rs");
        assert_eq!(told.as_deref(), Some(SAVED), "{away}");
    }
}

/// It does not bring back a name that an earlier one has freed either.
#[test]
fn a_failed_snapshot_keeps_what_was_free() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    files.unlink("g.env", "lib.rs").unwrap();
    files.snapshot().unwrap();
    fail_a_snapshot(&files);
    files.create("g.env", "lib.rs", b"secret");
    assert!(is_ignored(&files, "g.env/lib.rs"));
}

/// A generator removes its output directory, or moves it aside, and writes it
/// again. The file is at a name that the last snapshot has, so it is a change,
/// also after a restart, whichever commit that finds. The new directory stays
/// ignored.
#[test]
fn a_file_in_a_directory_that_is_made_again_stays_a_change() {
    let mut wrong = Vec::new();
    for how in ["rmdir", "moved aside"] {
        for snapshot in [false, true] {
            for tree in ["src", "g.env"] {
                let state = tempfile::tempdir().unwrap();
                let files = moved(state.path());
                let (ws, op) = (&files.f.workspace, &files.f.op);
                let parent = files.find("g.env");
                if how == "rmdir" {
                    files.unlink("g.env/deep", "x.rs").unwrap();
                    ws.rmdir(op, parent, OsStr::new("deep")).wait().unwrap();
                } else {
                    files.rename("g.env/deep", "g.env/deep~");
                }
                let made = ws.mkdir(op, parent, OsStr::new("deep"), 0o755);
                made.wait().unwrap();
                files.create("g.env/deep", "x.rs", b"regen");
                if snapshot {
                    change(&files, "g.env/deep/x.rs");
                }
                let mut files = files;
                let mut ok = true;
                for _ in 0..2 {
                    drop(files);
                    files = with_source_at(state.path(), tree);
                    let told = change(&files, "g.env/deep/x.rs");
                    ok &= told.as_deref() == Some("regen");
                }
                files.create("g.env/deep", "new", b"secret");
                ok &= is_ignored(&files, "g.env/deep/new");
                if !ok {
                    wrong.push(format!("{how}, snapshot: {snapshot}, tree with {tree}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "not a change: {wrong:#?}");
}

/// A new file that no snapshot has taken is no tracked one, wherever it is
/// moved. At a name whose deletion a snapshot has reported it stays out of the
/// commit, as one that was ignored already does.
#[test]
fn a_new_file_moved_to_a_name_that_is_free_stays_ignored() {
    let mut wrong = Vec::new();
    for gone in ["file deleted", "top moved away", "top deleted"] {
        for snapshot in [true, false] {
            let what = format!("{gone}, snapshot before the restart: {snapshot}");
            let state = tempfile::tempdir().unwrap();
            let files = moved(state.path());
            let (ws, op) = (&files.f.workspace, &files.f.op);
            match gone {
                "top moved away" => files.rename("g.env", "h.env"),
                "top deleted" => {
                    files.unlink("g.env/deep", "x.rs").unwrap();
                    let deep = ws.rmdir(op, files.find("g.env"), OsStr::new("deep"));
                    deep.wait().unwrap();
                    files.unlink("g.env", "lib.rs").unwrap();
                    files.unlink("g.env", "link").unwrap();
                    let top = ws.rmdir(op, InodeId::ROOT, OsStr::new("g.env"));
                    top.wait().unwrap();
                }
                _ => files.unlink("g.env", "lib.rs").unwrap(),
            }
            files.snapshot().unwrap();
            if gone != "file deleted" {
                mkdir(&files, "g.env");
            }
            files.create("", "notes.txt", b"secret");
            files.rename("notes.txt", "g.env/lib.rs");
            let is_uploaded = |files: &Files| {
                let told = changes(files);
                told.values().any(|it| it == "secret")
            };
            let mut ok = !snapshot || !is_uploaded(&files);
            let files = restarted(files, state.path());
            ok &= !is_uploaded(&files);
            ok &= files.content("g.env/lib.rs") == "secret";
            if !ok {
                wrong.push(what);
            }
        }
    }
    assert!(wrong.is_empty(), "in the commit: {wrong:#?}");
}

/// The mark of an edit goes back with the directory, although its old name was
/// noted as gone.
#[test]
fn an_edit_made_while_the_directory_was_away_goes_back_with_it() {
    let mut wrong = Vec::new();
    for (moved_dir, away, dir, name) in [
        ("g.env", "h.env", "g.env", "lib.rs"),
        ("g.env", "h.env", "g.env/deep", "x.rs"),
    ] {
        for snapshot in [false, true] {
            let what = format!("{moved_dir} away, {dir}/{name}, snapshot: {snapshot}");
            let state = tempfile::tempdir().unwrap();
            let files = moved(state.path());
            let path = format!("{dir}/{name}");
            files.rename(moved_dir, away);
            files.snapshot().unwrap();
            let there = format!("{away}{}", &path[moved_dir.len()..]);
            files.write(&there, 0, SAVED.as_bytes());
            if snapshot {
                files.snapshot().unwrap();
            }
            files.rename(away, moved_dir);
            let files = restarted(files, state.path());
            if !change(&files, &path).is_some_and(|it| it.starts_with(SAVED)) {
                wrong.push(what);
            }
        }
    }
    assert!(wrong.is_empty(), "not a change: {wrong:#?}");
}

/// Whether the content of an ignored file is uploaded.
fn leaks(files: &Files) -> bool {
    let told = changes(files);
    told.values().any(|it| it.contains("secret"))
}

/// The snapshot that fails sees the file as deleted at a name that jj does not
/// track there: it never had the directory at that name, or it has the
/// directory without the file. So the name is free, as after one that succeeds.
#[test]
fn a_failed_snapshot_makes_no_name_tracked() {
    let mut wrong = Vec::new();
    for was_away in [false, true] {
        for how in ["create", "rename"] {
            let state = tempfile::tempdir().unwrap();
            let files = with_source(state.path());
            files.rename("src", "g.env");
            if was_away {
                files.snapshot().unwrap();
                files.rename("g.env", "h.env");
                files.unlink("h.env", "lib.rs").unwrap();
                files.snapshot().unwrap();
                files.rename("h.env", "g.env");
            } else {
                files.unlink("g.env", "lib.rs").unwrap();
            }
            fail_a_snapshot(&files);
            if how == "create" {
                files.create("g.env", "lib.rs", b"secret");
            } else {
                files.create("", "s.env", b"secret");
                files.rename("s.env", "g.env/lib.rs");
            }
            if !is_ignored(&files, "g.env/lib.rs") || leaks(&files) {
                wrong.push(format!("{how}, was away: {was_away}"));
            }
        }
    }
    assert!(wrong.is_empty(), "in the commit: {wrong:#?}");
}

/// Two directories, one in the other, get other names, a snapshot sees that,
/// and both are back, in either order. What is saved or edited in the inner one
/// is a change, also after a restart.
#[test]
fn a_directory_and_one_in_it_that_are_both_moved_back() {
    let mut wrong = Vec::new();
    for how in ["vim", "rename over", "plain write"] {
        for inner_first in [false, true] {
            let state = tempfile::tempdir().unwrap();
            let files = moved(state.path());
            files.rename("g.env", "h.env");
            files.rename("h.env/deep", "h.env/old");
            files.snapshot().unwrap();
            if inner_first {
                files.rename("h.env/old", "h.env/deep");
                files.rename("h.env", "g.env");
            } else {
                files.rename("h.env", "g.env");
                files.rename("g.env/old", "g.env/deep");
            }
            save(&files, how, "g.env/deep", "x.rs");
            let is_right = |files: &Files| {
                let told = change(files, "g.env/deep/x.rs");
                told.is_some_and(|it| it.starts_with(SAVED))
            };
            let mut ok = !is_ignored(&files, "g.env/deep/x.rs") && is_right(&files);
            ok &= is_right(&restarted(files, state.path()));
            if !ok {
                wrong.push(format!("{how}, inner first: {inner_first}"));
            }
        }
    }
    assert!(wrong.is_empty(), "not a change: {wrong:#?}");
}

/// The directory that moves back brings one that a snapshot has reported on its
/// own, with an edit in it.
#[test]
fn an_edit_in_a_reported_directory_goes_back_with_the_one_above() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    files.rename("g.env/deep", "g.env/old");
    files.snapshot().unwrap();
    files.rename("g.env", "h.env");
    files.snapshot().unwrap();
    files.write("h.env/old/x.rs", 0, SAVED.as_bytes());
    files.rename("h.env", "g.env");
    let files = restarted(files, state.path());
    let told = change(&files, "g.env/old/x.rs");
    assert!(told.is_some_and(|it| it.starts_with(SAVED)));
}

/// Another directory that was made at a name on the way brings nothing back.
#[test]
fn a_directory_made_in_the_place_of_one_that_is_back_has_no_tracked_names() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    files.rename("g.env/deep", "g.env/old");
    files.snapshot().unwrap();
    files.rename("g.env/old", "g.env/deep");
    files.unlink("g.env/deep", "x.rs").unwrap();
    let (ws, op, parent) = (&files.f.workspace, &files.f.op, files.find("g.env"));
    ws.rmdir(op, parent, OsStr::new("deep")).wait().unwrap();
    let made = ws.mkdir(op, parent, OsStr::new("deep"), 0o755);
    made.wait().unwrap();
    files.create("g.env/deep", "x.rs", b"secret");
    assert!(is_ignored(&files, "g.env/deep/x.rs"));
    assert!(!leaks(&files));
}

/// The kernel forgets the directory while it is away, and when it is back.
#[test]
fn a_directory_that_is_forgotten_while_it_is_away() {
    let mut wrong = Vec::new();
    for (moved_dir, away, name) in [
        ("g.env", "h.env", "lib.rs"),
        ("g.env/deep", "g.env/old", "x.rs"),
    ] {
        let state = tempfile::tempdir().unwrap();
        let files = moved(state.path());
        let forget = |dir: &str| {
            for path in [format!("{dir}/{name}"), dir.to_owned(), "g.env".to_owned()] {
                if path != "g.env" || moved_dir != "g.env" {
                    files.forget(files.find(&path));
                }
            }
        };
        files.rename(moved_dir, away);
        files.snapshot().unwrap();
        forget(away);
        files.rename(away, moved_dir);
        forget(moved_dir);
        save(&files, "vim", moved_dir, name);
        if change(&files, &format!("{moved_dir}/{name}")).as_deref() != Some(SAVED) {
            wrong.push(moved_dir);
        }
    }
    assert!(wrong.is_empty(), "not a change: {wrong:#?}");
}

/// The edit is made at the other name of the directory. The listing that says
/// that the directory is back is not here when it moves.
#[test]
fn an_edit_that_moves_back_with_its_directory_before_a_restart() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    files.rename("g.env/deep", "g.env/old");
    files.snapshot().unwrap();
    files.write("g.env/old/x.rs", 0, SAVED.as_bytes());
    files.rename("g.env/old", "g.env/deep");
    let files = restarted(files, state.path());
    let told = change(&files, "g.env/deep/x.rs");
    assert!(told.is_some_and(|it| it.starts_with(SAVED)));
}

/// jj-daemon has lost the tree for good. What the error says to do lets the
/// next snapshot through, and so does removing the file.
#[test]
fn the_way_out_when_the_moved_tree_is_lost() {
    for removed in [false, true] {
        let state = tempfile::tempdir().unwrap();
        let files = moved(state.path());
        forget_listings(&files);
        let daemon = &files.f.daemon.fake;
        let lost = VfsError::new(VfsErrorKind::DataLoss, "gone");
        daemon.inject_error_at(Rpc::ReadTree, "g.env", lost);
        files.create("g.env", "new", b"mine");
        files.write("a", 0, b"NEW");
        for _ in 0..2 {
            let error = files.snapshot().unwrap_err().to_string();
            assert!(error.contains("g.env/new"), "{error}");
            assert_eq!(files.pins(), 0);
            assert!(files.f.workspace.has_changes().unwrap());
        }
        if removed {
            files.unlink("g.env", "new").unwrap();
        } else {
            files.rename("g.env/new", "new");
        }
        let told = changes(&files);
        assert_eq!(told["a"], "NEW a");
        assert_eq!(told.contains_key("new"), !removed);
        assert_eq!(told.get("g.env/new"), None);
    }
}

/// A snapshot that fails as it is in doubt has uploaded nothing, keeps no pin,
/// writes no index line, and what it saw does not count as reported.
#[test]
fn a_snapshot_in_doubt_leaves_nothing_behind() {
    let state = tempfile::tempdir().unwrap();
    let files = moved(state.path());
    forget_listings(&files);
    let daemon = &files.f.daemon.fake;
    let error = VfsError::unavailable("no jj-daemon");
    daemon.inject_error_at(Rpc::ReadTree, "g.env", error);
    files.create("g.env", "new", b"secret");
    files.write("a", 0, b"NEW");
    files.rename("dir", "h.env");
    let before = index(&files);
    files.announced();
    for _ in 0..2 {
        assert!(files.snapshot().is_err());
        assert_eq!(files.pins(), 0);
        assert_eq!(index(&files), before);
        assert!(files.f.workspace.has_changes().unwrap());
        assert!(files.announced() > 0);
    }
    files.unlink("h.env", "b").unwrap();
    files.create("h.env", "b", b"secret");
    assert!(is_ignored(&files, "h.env/b"));
    daemon.clear_error(Rpc::ReadTree);
    assert!(!leaks(&files));
}
