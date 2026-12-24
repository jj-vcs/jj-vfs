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

//! What is kept of new directories while others change them.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use core_vfs::core_vfs::types::RenameFlags;

use super::super::super::snapshot::tests::Files;
use super::super::super::workspace::AttrChanges;
use super::*;

fn mkdir(files: &Files, parent: InodeId, name: &str, mode: u32) -> InodeId {
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let made = ws.mkdir(op, parent, name.as_ref(), mode).wait().unwrap();
    made.attr.ino
}

fn chmod(files: &Files, ino: InodeId, mode: u16) {
    let changes = AttrChanges {
        perm: Some(mode),
        ..AttrChanges::default()
    };
    let (ws, op) = (&files.f.workspace, &files.f.op);
    ws.setattr(op, ino, None, changes).wait().unwrap();
}

fn look(files: &Files, ino: InodeId) {
    let (ws, op) = (&files.f.workspace, &files.f.op);
    ws.getattr(op, ino).wait().unwrap();
}

fn kept(files: &Files, path: &str) -> Option<u16> {
    let kept = files.overlay.clean_times().new_directory(path);
    kept.map(|kept| kept.mode)
}

/// While `run` runs, `then` begins at the test point `at`, on another thread.
/// `run` goes on when it is done, or has to wait. Returns after both.
fn at_point(
    files: &Arc<Files>,
    at: &'static str,
    then: impl Fn(&Files) + Send + Sync + 'static,
    run: impl FnOnce(),
) {
    let (weak, then) = (Arc::downgrade(files), Arc::new(then));
    let started = Arc::new(Mutex::new(None));
    let (note, done_once) = (Arc::clone(&started), AtomicBool::new(false));
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point != at || done_once.swap(true, Ordering::SeqCst) {
            return;
        }
        let (files, then) = (weak.upgrade().unwrap(), Arc::clone(&then));
        let (sent, done) = std::sync::mpsc::channel();
        let run = std::thread::spawn(move || {
            then(&files);
            // Nobody waits any more if this one had to.
            let _ = sent.send(());
        });
        *note.lock().unwrap() = Some(run);
        let _ = done.recv_timeout(Duration::from_millis(300));
    })));
    run();
    let started = started.lock().unwrap().take();
    started.expect("the point was not reached").join().unwrap();
    files.overlay.set_test_hook(None);
}

/// A look at the one before is slow, and ends after the `mkdir`.
#[test]
fn a_slow_look_does_not_take_the_mode_of_the_next_directory() {
    for looked in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let ino = mkdir(&files, ROOT, "d", 0o755);
        let then = move |files: &Files| {
            let (ws, op) = (&files.f.workspace, &files.f.op);
            ws.rmdir(op, ROOT, "d".as_ref()).wait().unwrap();
            let new = mkdir(files, ROOT, "d", 0o700);
            if looked {
                look(files, new);
            }
        };
        at_point(&files, "mode:taken", then, || look(&files, ino));
        look(&files, files.find("d"));
        assert_eq!(kept(&files, "d"), Some(0o700), "looked: {looked}");
    }
}

#[test]
fn a_slow_look_does_not_take_the_mode_of_an_exchanged_directory() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let one = mkdir(&files, ROOT, "one", 0o755);
    let other = mkdir(&files, ROOT, "other", 0o700);
    look(&files, other);
    let then = |files: &Files| files.exchange("one", "other");
    at_point(&files, "mode:taken", then, || look(&files, one));
    look(&files, other);
    assert_eq!(kept(&files, "one"), Some(0o700));
}

/// The `chmod` is of a directory below the one that moves, and waits for it.
#[test]
fn a_chmod_during_a_rename_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let top = mkdir(&files, ROOT, "d", 0o711);
    let deep = mkdir(&files, top, "deep", 0o711);
    look(&files, top);
    look(&files, deep);
    let then = move |files: &Files| chmod(files, deep, 0o700);
    at_point(&files, "rename:recorded", then, || files.rename("d", "e"));
    look(&files, deep);
    assert_eq!(kept(&files, "e/deep"), Some(0o700));
}

/// A kill at this point brings them back at the new names.
#[test]
fn no_name_has_what_was_kept_of_another_entry_once_a_rename_is_recorded() {
    let mut wrong = String::new();
    for is_exchange in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        for (name, mode) in [("one", 0o700), ("other", 0o711)] {
            let ino = mkdir(&files, ROOT, name, mode);
            look(&files, ino);
        }
        let seen = Arc::new(Mutex::new(None));
        let note = Arc::clone(&seen);
        let then = move |files: &Files| {
            *note.lock().unwrap() = Some(["one", "other"].map(|name| kept(files, name)));
        };
        at_point(&files, "rename:recorded", then, || {
            if is_exchange {
                files.exchange("one", "other");
            } else {
                files.rename("one", "other");
            }
        });
        let seen = seen.lock().unwrap().unwrap();
        if seen[1] == Some(0o711) || (is_exchange && seen[0] == Some(0o700)) {
            wrong += &format!("exchange: {is_exchange}: {seen:?}\n");
        }
    }
    assert!(wrong.is_empty(), "{wrong}");
}

/// A full disk refuses it, and all is as before.
#[test]
fn a_rename_that_fails_leaves_the_modes() {
    for flags in [RenameFlags::EXCHANGE, RenameFlags::empty()] {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::start(dir.path());
        let one = mkdir(&files, ROOT, "one", 0o700);
        mkdir(&files, one, "deep", 0o701);
        mkdir(&files, ROOT, "other", 0o711);
        files.create("one/deep", "file", b"x");
        files.overlay.short_index_appends(1);
        let (ws, op) = (&files.f.workspace, &files.f.op);
        let (one, other) = ("one".as_ref(), "other".as_ref());
        ws.rename(op, ROOT, one, ROOT, other, flags)
            .wait()
            .unwrap_err();
        let now = ["one", "one/deep", "other"].map(|path| kept(&files, path));
        assert_eq!(now, [Some(0o700), Some(0o701), Some(0o711)], "{flags:?}");
    }
}

/// The `chmod` has changed the mode, and stores it only after the rename.
#[test]
fn a_chmod_that_ends_after_a_rename_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let ino = mkdir(&files, ROOT, "d", 0o711);
    let then = |files: &Files| files.rename("d", "e");
    at_point(&files, "mode:taken", then, || chmod(&files, ino, 0o700));
    // It is answered, and a kill can come.
    assert_eq!(kept(&files, "e"), Some(0o700));
}

fn copy(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let (kind, to) = (entry.file_type().unwrap(), to.join(entry.file_name()));
        if kind.is_dir() {
            copy(&entry.path(), &to);
        } else if kind.is_file() {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// The state directory as a kill at this point leaves it.
#[test]
fn a_kill_in_an_exchange_gives_no_directory_the_mode_or_time_of_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let after = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let mut inos = Vec::new();
    for (name, mode, file) in [("one", 0o700, "in-one"), ("other", 0o755, "in-other")] {
        inos.push(mkdir(&files, ROOT, name, mode));
        files.create(name, file, b"x");
        std::thread::sleep(Duration::from_millis(20));
    }
    let shown = |files: &Files, ino| {
        let (ws, op) = (&files.f.workspace, &files.f.op);
        let attr = ws.getattr(op, ino).wait().unwrap().attr;
        (attr.perm, attr.mtime)
    };
    let [one, other] = [shown(&files, inos[0]), shown(&files, inos[1])];
    let (from, to) = (dir.path().to_owned(), after.path().to_owned());
    let then = move |_: &Files| copy(&from, &to);
    at_point(&files, "rename:recorded", then, || {
        files.exchange("one", "other")
    });

    let files = Files::start(after.path());
    let names = |name| files.f.names(files.find(name));
    assert_eq!(
        (names("one"), names("other")),
        (vec!["in-other".into()], vec!["in-one".into()])
    );
    let now = ["one", "other"].map(|name| shown(&files, files.find(name)));
    assert_ne!(now[0], one, "`one` has the files of `other`");
    assert_ne!(now[1], other, "`other` has the files of `one`");
}
