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

//! What an attach announces, and whether the mount may end instead.

use super::start::after;
use super::start::excluding;
use super::*;
use crate::settings::Settings;

fn control(files: &Files) -> Arc<WorkspaceControl> {
    Arc::new(WorkspaceControl::new(
        files.f.workspace.clone(),
        files.overlay.clone(),
        Box::new(Kernel::default()),
    ))
}

/// jj-daemon may have gone before it took a snapshot, and there is nothing to
/// announce to the next one.
#[test]
fn a_write_after_an_attach_without_changes_is_announced() {
    let state = tempfile::tempdir().unwrap();
    let files = Files::start(state.path());
    let control = control(&files);
    files.create("", "new", b"new");
    assert_eq!(files.announced(), 1);
    files.unlink("", "new").unwrap();
    assert!(!control.attaches_with_changes());
    files.write("a", 0, b"new");
    assert_eq!(files.announced(), 1);
    // The attach itself tells of this one.
    assert!(control.attaches_with_changes());
    files.write("a", 0, b"NEW");
    assert_eq!(files.announced(), 0);
}

/// Once more than needed costs a snapshot. Not at all would hide the write.
#[test]
fn a_write_while_a_stream_attaches_is_announced() {
    let state = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(state.path()));
    let control = control(&files);
    files.create("", "new", b"new");
    files.unlink("", "new").unwrap();
    assert_eq!(files.announced(), 1);
    let (writer, points) = (files.clone(), Arc::new(AtomicUsize::new(0)));
    let seen = points.clone();
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "attach:forgotten" {
            seen.fetch_add(1, Ordering::SeqCst);
            writer.write("a", 0, b"new");
        }
    })));
    let attaches_with_changes = control.attaches_with_changes();
    files.overlay.set_test_hook(None);
    assert_eq!(points.load(Ordering::SeqCst), 1);
    assert!(attaches_with_changes || files.announced() > 0);
}

/// Looks for what was left, as the first settings of a start have it do.
fn looked(control: &WorkspaceControl) {
    control.apply_settings(&Settings::default()).unwrap();
    let begun = Instant::now();
    while control.looks_at_the_start() {
        assert!(begun.elapsed() < SOON, "it goes on");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Only ignored files are left, and nobody has listed their directory.
fn only_ignored(state: &Path) -> Files {
    after(state, |files| files.create("dir", "x.log", b"x"))
}

/// jj-daemon can take no snapshot any more, so this answer ends the mount.
#[test]
fn a_mount_may_end_if_only_ignored_files_were_left() {
    let state = tempfile::tempdir().unwrap();
    let files = only_ignored(state.path());
    let control = control(&files);
    assert!(control.has_dirty_entries(), "before the look");
    looked(&control);
    assert!(!control.has_dirty_entries());
    // The stop that follows has nothing to tell either.
    assert!(files.overlay.nothing_to_snapshot());
    assert!(files.snapshot().unwrap().entries.is_empty());
}

#[test]
fn a_mount_stays_in_doubt() {
    type Doubt = fn(&Files);
    let cases: [(&str, Doubt); 5] = [
        ("a write", |files| files.write("a", 0, b"new")),
        ("a new file", |files| files.create("", "new", b"")),
        ("a change that was undone", |files| {
            files.create("", "new", b"");
            files.unlink("", "new").unwrap();
        }),
        ("rules that nobody has looked at", |files| {
            files.overlay.apply_settings(&excluding("*.other"));
        }),
        ("a panic in a change", |files| {
            files.overlay.set_test_hook(Some(Arc::new(|point| {
                assert_ne!(point, "remove:begin", "on purpose");
            })));
            files.unlink("dir", "b").unwrap_err();
            files.overlay.set_test_hook(None);
        }),
    ];
    for (what, doubt) in cases {
        let state = tempfile::tempdir().unwrap();
        let files = only_ignored(state.path());
        let control = control(&files);
        looked(&control);
        doubt(&files);
        assert!(control.has_dirty_entries(), "{what}");
        assert!(!files.overlay.nothing_to_snapshot(), "{what}");
    }
    let state = tempfile::tempdir().unwrap();
    let files = after(state.path(), |files| files.create("", "new", b"x"));
    let control = control(&files);
    looked(&control);
    assert!(control.has_dirty_entries(), "a change that was left");
}

/// The answer and a change exclude each other: it waits for one that has begun
/// and sees it.
#[test]
fn a_change_that_has_begun_keeps_the_mount() {
    let state = tempfile::tempdir().unwrap();
    let files = Arc::new(only_ignored(state.path()));
    let control = control(&files);
    looked(&control);
    let (at_it, begun) = mpsc::channel();
    let (go_on, goes_on) = mpsc::channel::<()>();
    let goes_on = Mutex::new(goes_on);
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "symlink:recorded" {
            at_it.send(()).unwrap();
            goes_on.lock().unwrap().recv_timeout(SOON).unwrap();
        }
    })));
    std::thread::scope(|scope| {
        let change = scope.spawn(|| files.symlink("new", "a"));
        begun.recv_timeout(SOON).unwrap();
        let asked = scope.spawn(|| control.has_dirty_entries());
        std::thread::sleep(Duration::from_millis(100));
        let waits = !asked.is_finished();
        go_on.send(()).unwrap();
        assert!(asked.join().unwrap(), "the change is not seen");
        assert!(waits, "it did not wait for the change");
        change.join().unwrap();
    });
    files.overlay.set_test_hook(None);
}

/// Nobody knows then whether files are back, and the user is to be told.
#[test]
fn a_look_without_an_answer_is_repeated_on_the_next_stream() {
    let state = tempfile::tempdir().unwrap();
    let files = after(state.path(), |files| files.create("", "new", b"x"));
    let control = control(&files);
    let looks = Arc::new(AtomicUsize::new(0));
    let counted = looks.clone();
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        counted.fetch_add(usize::from(point == "start:looks"), Ordering::SeqCst);
    })));
    let error = VfsError::unavailable("no jj-daemon");
    let fake = &files.f.daemon.fake;
    fake.inject_error_at(Rpc::ReadTree, "", error);
    for (told, expected) in [(false, 1), (true, 2), (true, 2)] {
        // The settings are the same each time.
        looked(&control);
        assert_eq!(files.overlay.has_told_of_files(), told);
        assert_eq!(looks.load(Ordering::SeqCst), expected);
        fake.clear_error(Rpc::ReadTree);
    }
}
