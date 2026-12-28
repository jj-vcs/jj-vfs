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

//! jjfsd dying at any moment of a rename over an existing ignored entry, the
//! way a program saves a file (write a temporary file, rename it over): after
//! the next start the name holds the old entry or the new one, with its
//! content or target, mode and hard links. "Any moment" is the index cut at
//! every byte the rename appended, and a `SIGKILL` of a real process between
//! two appends.

mod write_support;
mod write_support_control;
mod write_support_crash;
mod write_support_dirs;

use std::io::BufRead as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::PoisonError;
use std::time::Duration;

use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::RenameFlags;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use write_support::owner;
use write_support_crash::Node;
use write_support_crash::SPAWNING;
use write_support_crash::chmod;
use write_support_crash::copy;
use write_support_crash::lost;
use write_support_crash::no_spawn;
use write_support_crash::node;
use write_support_dirs::Mount;

const RULES: &str = "*.o\nout*/\n";

fn fixture() -> (Arc<FakeCas>, TreeId) {
    write_support_dirs::fixture_with_rules(RULES)
}

/// `from` is renamed over `to`.
struct Case {
    make: fn(&Mount),
    from: &'static str,
    to: &'static str,
    /// The paths whose state must be all old or all new after a restart.
    watched: &'static [&'static str],
}

/// Writes a temporary file as a program that saves one does: written, synced
/// and closed.
fn write_synced(m: &Mount, path: &str, content: &[u8]) {
    m.write(path, content);
    let (ino, fh) = m.open_write(path);
    m.fs.fsync(owner(), ino, fh, false).unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
}

const FILES: Case = Case {
    make: |m| {
        m.write("b.o", b"OLD");
        chmod(m, "b.o", 0o600);
        write_synced(m, "a.o", b"NEW");
        chmod(m, "a.o", 0o755);
    },
    from: "a.o",
    to: "b.o",
    watched: &["a.o", "b.o"],
};

const SYMLINK_OVER_FILE: Case = Case {
    make: |m| {
        m.write("b.o", b"OLD");
        chmod(m, "b.o", 0o600);
        m.symlink("a.o", "new-target");
    },
    from: "a.o",
    to: "b.o",
    watched: &["a.o", "b.o"],
};

const FILE_OVER_SYMLINK: Case = Case {
    make: |m| {
        m.symlink("b.o", "old-target");
        m.write("a.o", b"NEW");
    },
    from: "a.o",
    to: "b.o",
    watched: &["a.o", "b.o"],
};

const HARD_LINKED_TARGET: Case = Case {
    make: |m| {
        m.write("b.o", b"OLD");
        m.link("b.o", "h.o").unwrap();
        m.write("a.o", b"NEW");
    },
    from: "a.o",
    to: "b.o",
    watched: &["a.o", "b.o", "h.o"],
};

const DIRECTORY_OVER_EMPTY_DIRECTORY: Case = Case {
    make: |m| {
        m.mkdir("out1");
        m.write("out1/f.o", b"NEW");
        m.mkdir("out2");
        chmod(m, "out2", 0o700);
    },
    from: "out1",
    to: "out2",
    watched: &["out1", "out2"],
};

/// A tracked directory with an ignored file, over an empty ignored one.
const TRACKED_DIRECTORY_OVER_EMPTY_DIRECTORY: Case = Case {
    make: |m| {
        m.write("src/x.o", b"X");
        m.mkdir("out2");
    },
    from: "src",
    to: "out2",
    // The tree's directory is back at its own name after any start; the
    // ignored file in it is what moves.
    watched: &["src/x.o", "out2/x.o"],
};

fn state(m: &Mount, case: &Case) -> Vec<Node> {
    case.watched.iter().map(|path| node(m, path)).collect()
}

fn index_of(state_dir: &Path) -> PathBuf {
    state_dir.join("overlay/index")
}

/// A start on what a crash leaves: the files of `before` the rename and of
/// `after` it (no file is deleted before the line that drops it is written),
/// and the index `index`.
fn start_on(cas: &Arc<FakeCas>, root: &TreeId, before: &Path, after: &Path, index: &[u8]) -> Mount {
    let dir = tempfile::tempdir().unwrap();
    copy(before, dir.path());
    copy(after, dir.path());
    std::fs::write(index_of(dir.path()), index).unwrap();
    Mount::over(cas.clone(), root.clone(), dir)
}

fn every_cut(case: &Case) {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas.clone(), root.clone());
    (case.make)(&m);
    let old = state(&m, case);
    let before = tempfile::tempdir().unwrap();
    copy(m.env.state_dir.path(), before.path());
    let start = std::fs::read(index_of(before.path())).unwrap().len();
    m.rename(case.from, case.to);
    let new = state(&m, case);
    assert_ne!(old, new);
    let end = std::fs::read(index_of(m.env.state_dir.path())).unwrap();
    for cut in start..=end.len() {
        let at = format!("cut at byte {} of {}", cut - start, end.len() - start);
        let state_dir = m.env.state_dir.path();
        let after = start_on(&cas, &root, before.path(), state_dir, &end[..cut]);
        let first = state(&after, case);
        let shown = String::from_utf8_lossy(&end[start..]);
        assert!(first == old || first == new, "{at} of {shown:?}: {first:?}");
        if cut == start {
            assert_eq!(first, old, "{at}");
            assert!(lost(after.env.state_dir.path()).is_empty(), "{at}");
        }
        if cut == end.len() {
            assert_eq!(first, new, "{at}");
        }
        let after = after.restart(root.clone());
        assert_eq!(state(&after, case), first, "{at}: a second start");
    }
    let m = m.restart(root);
    assert_eq!(state(&m, case), new, "a restart after the rename");
}

#[test]
fn a_cut_rename_of_a_file_over_a_file() {
    every_cut(&FILES);
}

#[test]
fn a_cut_rename_of_a_symlink_over_a_file() {
    every_cut(&SYMLINK_OVER_FILE);
}

#[test]
fn a_cut_rename_of_a_file_over_a_symlink() {
    every_cut(&FILE_OVER_SYMLINK);
}

#[test]
fn a_cut_rename_over_a_hard_linked_file_keeps_its_other_name() {
    every_cut(&HARD_LINKED_TARGET);
}

#[test]
fn a_cut_rename_of_a_directory_over_an_empty_directory() {
    every_cut(&DIRECTORY_OVER_EMPTY_DIRECTORY);
}

#[test]
fn a_cut_rename_of_a_tracked_directory_over_an_empty_directory() {
    every_cut(&TRACKED_DIRECTORY_OVER_EMPTY_DIRECTORY);
}

/// Every bytes file of the overlay, by content.
fn data_files(state_dir: &Path) -> Vec<Vec<u8>> {
    let mut files: Vec<Vec<u8>> = std::fs::read_dir(state_dir.join("overlay/data"))
        .unwrap()
        .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
        .collect();
    files.sort();
    files
}

/// The content of every file below the `lost-*` directories.
fn lost_files(state_dir: &Path) -> Vec<Vec<u8>> {
    let mut dirs: Vec<PathBuf> = lost(state_dir)
        .iter()
        .map(|run| state_dir.join(run))
        .collect();
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                dirs.push(entry.path());
            } else if entry.file_type().unwrap().is_file() {
                files.push(std::fs::read(entry.path()).unwrap());
            }
        }
    }
    files
}

/// The replaced file is open: its handle reads the old bytes on, and they
/// are deleted when it closes, not before the new record is written.
#[test]
fn a_rename_over_an_open_file() {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas, root.clone());
    (FILES.make)(&m);
    let (ino, fh) = m.open_write("b.o");
    m.rename("a.o", "b.o");
    let read = m.fs.read(owner(), ino, fh, 0, 16).unwrap();
    assert_eq!(read, b"OLD");
    assert_eq!(m.read("b.o"), b"NEW");
    m.fs.release(owner(), ino, fh).unwrap();
    assert_eq!(data_files(m.env.state_dir.path()), [b"NEW".to_vec()]);
    let m = m.restart(root);
    assert_eq!(m.read("b.o"), b"NEW");
    assert_eq!(node(&m, "a.o"), Node::Missing);
}

/// The bytes of the replaced file are there whenever the index is appended to
/// up to the line that replaces their record.
#[test]
fn the_replaced_bytes_outlive_the_line_that_replaces_them() {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    for appends in 1..=2 {
        let m = Mount::new(cas.clone(), root.clone());
        (FILES.make)(&m);
        let state_dir = m.env.state_dir.path().to_owned();
        let (sender, receiver) = std::sync::mpsc::channel();
        m.env.overlay.after_index_appends(
            appends,
            Box::new(move || sender.send(data_files(&state_dir)).unwrap()),
        );
        m.rename("a.o", "b.o");
        assert_eq!(
            receiver.try_recv().unwrap(),
            [b"NEW".to_vec(), b"OLD".to_vec()],
            "after append {appends}"
        );
        assert_eq!(data_files(m.env.state_dir.path()), [b"NEW".to_vec()]);
    }
}

/// A full disk refuses the rename, at whichever of its appends it strikes:
/// both names keep what they had, now and after a restart.
#[test]
fn a_refused_append_leaves_both_names() {
    let _locks = no_spawn();
    for case in [
        &FILES,
        &SYMLINK_OVER_FILE,
        &FILE_OVER_SYMLINK,
        &HARD_LINKED_TARGET,
    ] {
        for pass in 0..2 {
            let (cas, root) = fixture();
            let m = Mount::new(cas, root.clone());
            (case.make)(&m);
            let old = state(&m, case);
            m.env.overlay.fail_index_appends_after(pass, 1);
            let refused = m.fs.rename(
                owner(),
                INodeNo::ROOT,
                case.from.as_ref(),
                INodeNo::ROOT,
                case.to.as_ref(),
                RenameFlags::new(0),
            );
            assert!(refused.is_err(), "append {pass}");
            assert_eq!(state(&m, case), old, "append {pass}");
            let m = m.restart(root);
            assert_eq!(state(&m, case), old, "append {pass}: after a restart");
        }
    }
}

/// The backend refusing the new name, after its line was written, rolls both
/// names back.
#[test]
fn a_refused_add_leaves_both_names() {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas, root.clone());
    (FILES.make)(&m);
    let old = state(&m, &FILES);
    jjfsd::backends::jj_directory::fail_nth_add_child(0);
    let top = INodeNo::ROOT;
    let flags = RenameFlags::new(0);
    let refused =
        m.fs.rename(owner(), top, "a.o".as_ref(), top, "b.o".as_ref(), flags);
    jjfsd::backends::jj_directory::fail_nth_add_child(-1);
    assert!(refused.is_err());
    assert_eq!(state(&m, &FILES), old);
    let m = m.restart(root);
    assert_eq!(state(&m, &FILES), old);
}

fn snapshot(m: &Mount) -> Vec<String> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.repo_path)
        .collect()
}

fn content(m: &Mount, path: &str) -> Option<Vec<u8>> {
    m.try_ino(path).ok().map(|_| m.read(path))
}

/// Saving an ignored file through a temporary file with a name that is not
/// ignored: the new bytes are recorded by the next snapshot, as of any
/// visible file.
#[test]
fn a_visible_file_renamed_over_an_ignored_one() {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas, root.clone());
    m.write("a.o", b"OLD");
    write_synced(&m, "a.o.tmp", b"NEW");
    m.rename("a.o.tmp", "a.o");
    assert_eq!(snapshot(&m), Vec::<String>::new());
    assert_eq!(data_files(m.env.state_dir.path()), [b"NEW".to_vec()]);
    let m = m.restart(root);
    assert_eq!(content(&m, "a.o"), Some(b"NEW".to_vec()));
}

/// Once what was renamed over an ignored file is removed, or moves on, the
/// old file is gone for good.
#[test]
fn a_replaced_file_does_not_come_back() {
    let _locks = no_spawn();
    type Then = (&'static str, fn(&Mount), &'static [&'static [u8]]);
    let then: [Then; 2] = [
        ("unlinked", |m| m.unlink("a.o"), &[]),
        ("renamed", |m| m.rename("a.o", "c.o"), &[b"NEW"]),
    ];
    for (name, then, left) in then {
        let (cas, root) = fixture();
        let m = Mount::new(cas, root.clone());
        m.write("a.o", b"OLD");
        m.write("t.o", b"NEW");
        m.rename("t.o", "a.o");
        then(&m);
        assert_eq!(data_files(m.env.state_dir.path()), left, "{name}");
        let m = m.restart(root);
        assert_eq!(content(&m, "a.o"), None, "{name}");
    }
}

/// An ignored file that moves over a visible one replaces nothing ignored:
/// its own record goes, as for any name that is not ignored.
#[test]
fn an_ignored_file_renamed_over_a_visible_one() {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas, root.clone());
    m.write("a.o", b"NEW");
    m.rename("a.o", "a.txt");
    assert_eq!(m.read("a.txt"), b"NEW");
    assert_eq!(snapshot(&m), ["a.txt"]);
}

/// The environment variables that make [`killed_child`] do its work.
const CHILD_DIR: &str = "JJFSD_TEST_REPLACE_CHILD_DIR";
const CHILD_APPENDS: &str = "JJFSD_TEST_REPLACE_CHILD_APPENDS";

/// Not a test of its own: the process that `a_sigkill_between_appends` kills.
/// It saves a file through a temporary one, and stops after some appends.
#[test]
fn killed_child() {
    let (Ok(parent), Ok(appends)) = (std::env::var(CHILD_DIR), std::env::var(CHILD_APPENDS)) else {
        return;
    };
    let (cas, root) = fixture();
    let dir = tempfile::tempdir_in(parent).unwrap();
    let m = Mount::over(cas, root, dir);
    (FILES.make)(&m);
    let state_dir = m.env.state_dir.path().to_owned();
    m.env.overlay.after_index_appends(
        appends.parse().unwrap(),
        Box::new(move || {
            println!("stopped {}", state_dir.display());
            // The parent kills this process here; the bound is for a parent
            // that died first.
            std::thread::sleep(Duration::from_secs(60));
            std::process::exit(3);
        }),
    );
    m.rename(FILES.from, FILES.to);
}

/// A real jjfsd process killed with `SIGKILL` after each append of a rename
/// over an ignored file (the room check, then the move).
#[test]
fn a_sigkill_between_appends() {
    let (cas, root) = fixture();
    let (old, new) = {
        let _locks = no_spawn();
        let m = Mount::new(cas.clone(), root.clone());
        (FILES.make)(&m);
        let old = state(&m, &FILES);
        m.rename(FILES.from, FILES.to);
        (old, state(&m, &FILES))
    };
    for appends in 1..=2 {
        let parent = tempfile::tempdir().unwrap();
        let spawning = SPAWNING.write().unwrap_or_else(PoisonError::into_inner);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "killed_child", "--nocapture"])
            .env(CHILD_DIR, parent.path())
            .env(CHILD_APPENDS, appends.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        drop(spawning);
        let stdout = child.stdout.take().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some((_, path)) = line.split_once("stopped ") {
                    let _ = sender.send(path.to_owned());
                }
            }
        });
        let stopped = receiver.recv_timeout(Duration::from_secs(30));
        child.kill().unwrap();
        let status = child.wait().unwrap();
        reader.join().unwrap();
        let state_dir = PathBuf::from(stopped.expect("the child stopped"));
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGKILL)
        );
        let index = std::fs::read(index_of(&state_dir)).unwrap();
        let _locks = no_spawn();
        let m = start_on(&cas, &root, &state_dir, &state_dir, &index);
        let expected = if appends == 1 { &old } else { &new };
        assert_eq!(
            &state(&m, &FILES),
            expected,
            "killed after append {appends}"
        );
    }
}

/// `d` holds a `.gitignore` of `*`, which ignores itself (as the ones that
/// virtualenv, pytest and mypy write do), recorded as ignored. Moving it away
/// changes the rules in the middle of the rename.
fn self_ignoring() -> (Mount, TreeId) {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.mkdir("d");
    m.write("d/.gitignore", b"*\n#OLD\n");
    snapshot(&m);
    (m, root)
}

#[test]
fn the_record_of_a_replaced_symlink_is_gone() {
    let _locks = no_spawn();
    let (m, root) = self_ignoring();
    m.symlink("d/x", "OLD-TARGET");
    m.rename("d/.gitignore", "d/x");
    let m = m.crash(root);
    let after = node(&m, "d/x");
    assert!(
        !matches!(after, Node::Link(_)),
        "the replaced symlink came back: {after:?}"
    );
}

/// The replaced file is still open somewhere; the user commits the new one,
/// and jjfsd dies.
#[test]
fn a_replaced_open_file_does_not_undo_the_committed_one() {
    let _locks = no_spawn();
    let (m, _root) = self_ignoring();
    m.write("d/x", b"OLD-X");
    let _open = m.open_write("d/x");
    m.rename("d/.gitignore", "d/x");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let cas = m.env.cas.clone();
    let d = cas.insert_tree(vec![write_support_dirs::file(
        "x",
        cas.insert_file(b"*\n#OLD\n"),
    )]);
    let committed = cas.insert_tree(vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("d", d),
    ]);
    m.handler().checkout(&committed, Some(generation)).unwrap();
    let m = m.crash(committed);
    assert_eq!(content(&m, "d/x"), Some(b"*\n#OLD\n".to_vec()));
    assert_eq!(snapshot(&m), Vec::<String>::new());
}

/// The new rule file is ignored only by itself, so while the old one is gone
/// it is a visible file, recorded as ignored again by the next snapshot: a
/// crash before that keeps it in `lost-*`, and never shows the old one.
#[test]
fn a_saved_rule_file_leaves_no_record_of_the_old_one() {
    for (hold_open, snap) in [(false, false), (true, false), (false, true), (true, true)] {
        let at = format!("open {hold_open}, snapshot {snap}");
        let _locks = no_spawn();
        let (m, root) = self_ignoring();
        m.write("d/.gitignore.tmp", b"*\n#NEW\n");
        let _open = hold_open.then(|| m.open_write("d/.gitignore"));
        m.rename("d/.gitignore.tmp", "d/.gitignore");
        if snap {
            snapshot(&m);
        }
        let m = m.crash(root);
        let after = m
            .try_ino("d")
            .ok()
            .and_then(|_| content(&m, "d/.gitignore"));
        if snap {
            assert_eq!(after, Some(b"*\n#NEW\n".to_vec()), "{at}");
        } else if after != Some(b"*\n#NEW\n".to_vec()) {
            assert_eq!(after, None, "{at}");
            let new = b"*\n#NEW\n".to_vec();
            let kept = lost_files(m.env.state_dir.path()).contains(&new);
            assert!(kept, "{at}");
        }
    }
}
