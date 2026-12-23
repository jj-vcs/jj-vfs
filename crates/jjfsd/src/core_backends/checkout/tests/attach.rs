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

use super::*;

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
