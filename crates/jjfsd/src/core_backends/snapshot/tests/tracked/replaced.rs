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

//! Another file takes the name of a tracked one at an ignored path, as editors
//! save. It is a change of that one, before and after a restart.

use super::*;

/// `src` is at `to`, and a snapshot has reported that. Nothing in it is edited.
fn moved(state_dir: &Path, to: &str) -> Files {
    let files = with_source(state_dir);
    mkdir(&files, "build");
    files.rename("src", to);
    files.snapshot().unwrap();
    files
}

/// What a snapshot says of `path`.
fn change(files: &Files, path: &str) -> Option<String> {
    changes(files).get(path).cloned()
}

/// `path` is a change to `expected` in two snapshots, and after each of two
/// restarts, before any snapshot too. Then nothing else is a change.
fn stays_a_change(mut files: Files, state_dir: &Path, path: &str, expected: &str) {
    for _ in 0..2 {
        assert_eq!(change(&files, path).as_deref(), Some(expected), "{path}");
    }
    for _ in 0..2 {
        files = restarted(files, state_dir);
        assert!(is_announced(&files), "{path}");
        assert_eq!(changes(&files), map([(path, expected)]));
    }
}

#[test]
fn a_file_renamed_over_an_unedited_one() {
    for to in ["g.env", "build/src"] {
        for name in ["lib.rs", "deep/x.rs"] {
            for snapshots in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let mut files = moved(dir.path(), to);
                let path = format!("{to}/{name}");
                files.create(to, "tmp", b"saved");
                assert!(is_ignored(&files, &format!("{to}/tmp")));
                files.rename(&format!("{to}/tmp"), &path);
                if !snapshots {
                    files = restarted(files, dir.path());
                }
                if snapshots {
                    stays_a_change(files, dir.path(), &path, "saved");
                } else {
                    assert_eq!(changes(&files), map([(&path, "saved")]));
                }
            }
        }
    }
}

/// Only the listing of the tree that was reported tells that the file is
/// tracked. It is fetched, also where no rule ignores the name, and if that
/// fails the new file is a change, too.
#[test]
fn a_file_renamed_over_one_that_needs_a_listing() {
    for (to, is_away) in [
        ("g.env", false),
        ("g.env", true),
        ("lib", false),
        ("lib", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let files = moved(dir.path(), to);
        files.create("", "s.env", b"saved");
        assert!(is_ignored(&files, "s.env"));
        let path = format!("{to}/lib.rs");
        files.find(&path);
        forget_listings(&files);
        let daemon = &files.f.daemon.fake;
        if is_away {
            let error = VfsError::unavailable("no jj-daemon");
            daemon.inject_error_at(Rpc::ReadTree, to, error);
        }
        files.rename("s.env", &path);
        assert!(!is_ignored(&files, &path), "{path}, {is_away}");
        daemon.clear_error(Rpc::ReadTree);
        stays_a_change(files, dir.path(), &path, "saved");
    }
}

#[test]
fn each_of_several_saves_is_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "g.env");
    for bytes in ["one", "two", "three"] {
        files.create("g.env", "tmp", bytes.as_bytes());
        files.rename("g.env/tmp", "g.env/lib.rs");
    }
    files.write("g.env/lib.rs", 0, b"TH");
    stays_a_change(files, dir.path(), "g.env/lib.rs", "THree");
}

/// The edit is a change that no snapshot has reported.
#[test]
fn a_file_that_replaces_one_edited_since_the_snapshot() {
    for exchange in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = moved(dir.path(), "g.env");
        files.write("g.env/lib.rs", 0, b"NEW");
        files.create("g.env", "tmp", b"saved");
        if exchange {
            files.exchange("g.env/tmp", "g.env/lib.rs");
        } else {
            files.rename("g.env/tmp", "g.env/lib.rs");
        }
        assert_eq!(change(&files, "g.env/tmp"), None);
        if exchange {
            // jj does not know that name.
            assert!(is_ignored(&files, "g.env/tmp"));
            assert_eq!(files.content("g.env/tmp"), "NEW lib");
        }
        stays_a_change(files, dir.path(), "g.env/lib.rs", "saved");
    }
}

/// Both are tracked, and each is at the path of the other then.
#[test]
fn an_exchange_of_two_edited_files() {
    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "g.env");
    files.write("g.env/lib.rs", 0, b"NEW");
    files.write("g.env/deep/x.rs", 0, b"NEW");
    files.exchange("g.env/lib.rs", "g.env/deep/x.rs");
    let files = restarted(files, dir.path());
    let expected = map([("g.env/lib.rs", "NEW x"), ("g.env/deep/x.rs", "NEW lib")]);
    assert_eq!(changes(&files), expected);
}

/// One of the two has no record (see [`crate::core_backends::rename`]).
#[test]
fn an_exchange_with_an_unedited_file_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "g.env");
    files.create("g.env", "tmp", b"saved");
    let before = changes(&files);
    for (one, other) in [("tmp", "lib.rs"), ("lib.rs", "tmp")] {
        let refused = files.try_exchange(&format!("g.env/{one}"), &format!("g.env/{other}"));
        assert_eq!(refused, libc::EXDEV);
    }
    assert_eq!(files.content("g.env/lib.rs"), "old lib");
    assert_eq!(files.content("g.env/tmp"), "saved");
    assert_eq!(changes(&files), before);
}

#[test]
fn a_symlink_and_a_file_replace_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "g.env");
    files.symlink("tmp.env", "elsewhere");
    files.rename("tmp.env", "g.env/lib.rs");
    stays_a_change(files, dir.path(), "g.env/lib.rs", "-> elsewhere");

    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "g.env");
    files.create("g.env", "tmp", b"saved");
    files.rename("g.env/tmp", "g.env/link");
    stays_a_change(files, dir.path(), "g.env/link", "saved");
}

/// No name of a file with several may become a change. `mv` copies on `EXDEV`.
#[test]
fn a_file_with_two_names_does_not_replace_a_tracked_one() {
    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "g.env");
    files.create("g.env", "tmp", b"saved");
    files.link("g.env/tmp", "g.env/other");
    let before = changes(&files);
    let from = files.find("g.env");
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let (old, new) = (OsStr::new("tmp"), OsStr::new("lib.rs"));
    let renamed = ws.rename(op, from, old, from, new, RenameFlags::empty());
    assert_eq!(renamed.wait().unwrap_err().errno(), libc::EXDEV);
    let linked = ws.link(op, files.find("g.env/tmp"), from, new);
    assert_eq!(linked.wait().unwrap_err().errno(), libc::EEXIST);
    assert_eq!(files.content("g.env/lib.rs"), "old lib");
    assert_eq!(files.find("g.env/tmp"), files.find("g.env/other"));
    assert_eq!(changes(&files), before);
    // With one name left it is as any other.
    files.unlink("g.env", "other").unwrap();
    files.rename("g.env/tmp", "g.env/lib.rs");
    stays_a_change(files, dir.path(), "g.env/lib.rs", "saved");
}

/// The other file is a change itself, so it stays one without a mark, but a
/// restart has to know.
#[test]
fn a_file_that_is_not_ignored_replaces_a_tracked_one() {
    for from in ["a", "new.txt"] {
        let dir = tempfile::tempdir().unwrap();
        let files = moved(dir.path(), "g.env");
        files.create("", "new.txt", b"new.txt");
        files.write("a", 0, b"NEW");
        files.rename(from, "g.env/lib.rs");
        let files = restarted(files, dir.path());
        let expected = if from == "a" { "NEW a" } else { "new.txt" };
        assert_eq!(change(&files, "g.env/lib.rs").as_deref(), Some(expected));
    }
}

/// Neither does jj track the name in the first two of these. In the others the
/// last snapshot still has it, so what comes there is a change.
#[test]
fn what_is_moved_to_a_name_stays_ignored_unless_jj_tracks_it() {
    let stays_ignored = |files: Files, dir: &Path, path: &str| {
        assert!(is_ignored(&files, path), "{path}");
        let is_uploaded = |files: &Files| {
            let change = change(files, path);
            change.is_some_and(|change| change != "(deleted)")
        };
        assert!(!is_uploaded(&files), "{path}");
        let files = restarted(files, dir);
        assert!(!is_uploaded(&files), "{path}, after a restart");
        assert_eq!(files.content(path), "secret");
    };
    // A free name, that of an ignored file, and one that was tracked, whose
    // file is gone since the last snapshot. That one was edited, too, so the
    // index had a mark.
    for case in 0..5 {
        let dir = tempfile::tempdir().unwrap();
        let files = moved(dir.path(), "g.env");
        files.create("g.env", "tmp", b"secret");
        let to = match case {
            0 => "g.env/free",
            1 => {
                files.create("g.env", "made", b"made");
                "g.env/made"
            }
            2 => {
                files.unlink("g.env", "lib.rs").unwrap();
                "g.env/lib.rs"
            }
            3 => {
                files.write("g.env/lib.rs", 0, b"NEW");
                files.unlink("g.env", "lib.rs").unwrap();
                "g.env/lib.rs"
            }
            _ => {
                files.unlink("g.env", "lib.rs").unwrap();
                files.create("g.env", "lib.rs", b"again");
                "g.env/lib.rs"
            }
        };
        files.rename("g.env/tmp", to);
        if case < 2 {
            stays_ignored(files, dir.path(), to);
        } else {
            assert!(!is_ignored(&files, to), "{case}");
            stays_a_change(files, dir.path(), to, "secret");
        }
    }
}

/// The directory was reported before a rule ignored its files, so an edit in it
/// made no mark.
#[test]
fn a_replacement_under_a_later_rule() {
    for exchange in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = with_source(dir.path());
        files.rename("src", "lib");
        files.snapshot().unwrap();
        // In doubt about the rules an edit makes a mark. This reads them.
        files.create("lib", "made", b"made");
        files.write("lib/lib.rs", 0, b"NEW");
        assert!(!index(&files).contains("tracked"));
        files.write(".gitignore", 0, b"/lib/\n#");
        files.create("lib", "tmp", b"saved");
        assert!(is_ignored(&files, "lib/tmp"));
        if exchange {
            files.exchange("lib/tmp", "lib/lib.rs");
        } else {
            files.rename("lib/tmp", "lib/lib.rs");
        }
        let files = restarted(files, dir.path());
        assert_eq!(change(&files, "lib/lib.rs").as_deref(), Some("saved"));
    }
}

/// Then jj does not know the new path, and an edit there is no change either.
#[test]
fn before_a_snapshot_has_reported_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let files = with_source(dir.path());
    files.rename("src", "g.env");
    files.create("g.env", "tmp", b"saved");
    files.rename("g.env/tmp", "g.env/lib.rs");
    files.write("g.env/deep/x.rs", 0, b"NEW");
    let reported = changes(&files);
    for path in ["g.env/lib.rs", "g.env/deep/x.rs"] {
        assert_eq!(reported.get(path).map(String::as_str), Some("(deleted)"));
        assert!(is_ignored(&files, path));
    }
}

/// Whichever of its lines the disk refuses.
#[test]
fn a_rename_that_cannot_be_recorded_changes_nothing() {
    for pass in 0.. {
        let dir = tempfile::tempdir().unwrap();
        let files = moved(dir.path(), "g.env");
        files.write("g.env/deep/x.rs", 0, b"NEW");
        files.create("g.env", "tmp", b"saved");
        let g = files.find("g.env");
        let (ws, op) = (&files.f.workspace, &files.f.op);
        let (old, new) = (OsStr::new("tmp"), OsStr::new("lib.rs"));
        files.overlay.fail_index_appends_after(pass, 1);
        let renamed = ws.rename(op, g, old, g, new, RenameFlags::empty());
        if renamed.wait().map_or_else(|error| error.errno(), |_| 0) != libc::ENOSPC {
            assert!(pass > 0, "nothing was refused");
            assert_eq!(files.content("g.env/lib.rs"), "saved");
            break;
        }
        assert_eq!(files.content("g.env/lib.rs"), "old lib");
        assert_eq!(files.content("g.env/tmp"), "saved");
        assert!(is_ignored(&files, "g.env/tmp"));
        // Nothing says that jj tracks what comes to the name.
        let files = restarted(files, dir.path());
        assert_eq!(files.content("g.env/tmp"), "saved");
        files.create("g.env", "lib.rs", b"secret");
        assert_eq!(changes(&files), map([("g.env/deep/x.rs", "NEW x")]));
    }
}

/// jj has forgotten the name with the snapshot that reported it as deleted. So
/// it is free, also while a file that is not ignored is there.
#[test]
fn a_name_whose_deletion_was_reported_is_free() {
    let mut wrong = Vec::new();
    for case in [
        "moved",
        "moved edit",
        "new",
        "edited before",
        "directory",
        "other directory",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let files = moved(dir.path(), "g.env");
        files.create("", "new.txt", b"new");
        files.create("", "s.env", b"secret");
        let mut path = "g.env/lib.rs";
        let mut from = "new.txt";
        match case {
            "moved" => from = "g.env/deep/x.rs",
            "moved edit" => {
                from = "g.env/deep/x.rs";
                files.write(from, 0, b"NEW");
            }
            "edited before" => {
                files.write(path, 0, b"NEW");
                files.snapshot().unwrap();
            }
            "directory" | "other directory" => {
                path = "g.env/deep/x.rs";
                files.rename("g.env/deep", "g.env/old");
            }
            _ => {}
        }
        match case {
            "directory" => {
                files.snapshot().unwrap();
                let (ws, op) = (&files.f.workspace, &files.f.op);
                let made = ws.mkdir(op, files.find("g.env"), OsStr::new("deep"), 0o755);
                made.wait().unwrap();
            }
            // Its tree has no `x.rs`.
            "other directory" => files.rename("dir", "g.env/deep"),
            _ => files.unlink("g.env", "lib.rs").unwrap(),
        }
        files.snapshot().unwrap();
        files.rename(from, path);
        assert!(!is_ignored(&files, path), "{case}");
        files.rename("s.env", path);
        let is_uploaded = |files: &Files| changes(files).values().any(|it| it == "secret");
        let mut is_wrong = !is_ignored(&files, path) || is_uploaded(&files);
        let files = restarted(files, dir.path());
        is_wrong |= is_uploaded(&files);
        assert_eq!(files.content(path), "secret");
        if is_wrong {
            wrong.push(case);
        }
    }
    assert!(wrong.is_empty(), "in the commit: {wrong:?}");
}

/// The deletion of one name says nothing of the others, nor of the same name
/// once a snapshot has reported a file there again.
#[test]
fn a_reported_deletion_frees_no_other_name() {
    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "g.env");
    files.unlink("g.env", "lib.rs").unwrap();
    files.rename("dir", "g.env/dir");
    files.snapshot().unwrap();
    for (n, path) in ["g.env/deep/x.rs", "g.env/link", "g.env/dir/b"]
        .iter()
        .enumerate()
    {
        files.create("g.env", "tmp", b"saved");
        files.rename("g.env/tmp", path);
        assert!(!is_ignored(&files, path), "{n}: {path}");
    }

    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "lib");
    files.unlink("lib", "lib.rs").unwrap();
    files.snapshot().unwrap();
    files.create("lib", "lib.rs", b"again");
    files.snapshot().unwrap();
    files.write(".gitignore", 0, b"/lib/\n#");
    files.create("lib", "tmp", b"saved");
    assert!(is_ignored(&files, "lib/tmp"));
    files.rename("lib/tmp", "lib/lib.rs");
    assert_eq!(change(&files, "lib/lib.rs").as_deref(), Some("saved"));
}

/// Only the listing of `g.env` is missing, so nothing else puts the name in
/// doubt.
#[test]
fn a_doubt_about_the_reported_tree_alone_hides_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "g.env");
    files.create("", "s.env", b"saved");
    files.find("g.env/lib.rs");
    forget_listings(&files);
    // Reads the listing of the root again.
    files.create("build", "made", b"made");
    let daemon = &files.f.daemon.fake;
    let error = VfsError::unavailable("no jj-daemon");
    daemon.inject_error_at(Rpc::ReadTree, "g.env", error);
    files.rename("s.env", "g.env/lib.rs");
    assert!(!is_ignored(&files, "g.env/lib.rs"));
    daemon.clear_error(Rpc::ReadTree);
    stays_a_change(files, dir.path(), "g.env/lib.rs", "saved");
}

/// What gives way is the empty directory, not a file that was in it. So the
/// names of a file with several may come there: they stay ignored.
#[test]
fn a_directory_with_links_replaces_an_emptied_one() {
    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "lib");
    files.write(".gitignore", 0, b"*.rs\n#");
    mkdir(&files, "s");
    files.create("s", "x.rs", b"secret");
    files.link("s/x.rs", "s/y.rs");
    files.unlink("lib/deep", "x.rs").unwrap();
    files.rename("s", "lib/deep");
    for name in ["lib/deep/x.rs", "lib/deep/y.rs"] {
        assert!(is_ignored(&files, name), "{name}");
        assert_eq!(files.content(name), "secret");
    }
    assert!(!changes(&files).values().any(|it| it == "secret"));
}

/// Not lost for the deletion that a snapshot has reported in between.
#[test]
fn an_edit_in_a_directory_that_is_moved_away_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let files = moved(dir.path(), "g.env");
    files.rename("g.env/deep", "g.env/old");
    files.snapshot().unwrap();
    files.rename("g.env/old", "g.env/deep");
    files.write("g.env/deep/x.rs", 0, b"NEW");
    let files = restarted(files, dir.path());
    let reported = change(&files, "g.env/deep/x.rs");
    assert_eq!(reported.as_deref(), Some("NEW x"));
}
