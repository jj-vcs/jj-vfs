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

//! The stored time of a node that two requests set at the same time.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::UNIX_EPOCH;

use core_vfs::core_vfs::types::TimeOrNow;

use super::super::super::AttrChanges;
use super::super::super::Workspace;
use super::super::super::snapshot::tests::Files;
use super::super::super::test_support::SOON;
use super::*;
use crate::cas::TreeEntry;
use crate::cas::TreeEntryKind;

/// Where a request has read the time of a node and not stored it yet.
const READ: [&str; 5] = [
    "time:shown",
    "time:symlink",
    "time:directory",
    "time:new-symlink",
    "mode:taken",
];
/// What a request needs at most that waits for nobody.
const SHORT: Duration = Duration::from_millis(200);

/// A node of the tree of each kind, and a new one where that is stored too.
const PATHS: [&str; 5] = ["a", "link", "dir", "new-link", "new-dir"];

fn at(seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(seconds)
}

fn start(state_dir: &Path) -> Files {
    let files = Files::start_with(state_dir, |cas| {
        let kind = TreeEntryKind::Symlink {
            symlink_id: cas.insert_symlink("a"),
            target: Some("a".to_owned()),
        };
        let name = "link".to_owned();
        vec![TreeEntry { name, kind }]
    });
    files.symlink("new-link", "a");
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let made = ws.mkdir(op, InodeId::ROOT, "new-dir".as_ref(), 0o755);
    made.wait().unwrap();
    files
}

fn touch(workspace: &Arc<Workspace>, op: &OpContext, ino: InodeId, time: SystemTime) {
    let changes = AttrChanges {
        mtime: Some(TimeOrNow::SpecificTime(time)),
        ..Default::default()
    };
    let shown = workspace.setattr(op, ino, None, changes).wait().unwrap();
    assert_eq!(shown.attr.mtime, time);
}

/// What a jjfsd shows that starts with this state directory; `None` for the
/// clock. `tree` is for a node of the tree.
fn after_a_kill(state_dir: &Path, path: &str, tree: Option<&TreeNode>) -> Option<SystemTime> {
    let times = CleanTimes::open_read_only(state_dir);
    match tree {
        Some(TreeNode::File(file)) => times.get(path, &file.file_id, file.executable),
        Some(TreeNode::Symlink(link)) => times.get_symlink(path, &link.symlink_id),
        Some(TreeNode::Directory(dir)) => times.get_directory(path, &dir.tree_id),
        None if path == "new-link" => times.new_symlink(path, "a"),
        None => Some(times.new_directory(path)?.time?.1),
    }
}

/// A request sets the time of `path` to `slow`. Once it has read that to store
/// it, another one sets `other`. Returns what is stored as soon as that one is
/// answered, and when both are.
fn set_both(path: &str, [before, slow, other]: [SystemTime; 3]) -> [Option<SystemTime>; 2] {
    let dir = tempfile::tempdir().unwrap();
    let killed = tempfile::tempdir().unwrap();
    let files = start(dir.path());
    let ino = files.find(path);
    let (ws, op) = (files.f.workspace.clone(), files.f.op);
    let node = files.f.states.node(ino).unwrap();
    let tree = node.made_again_from(Some(files.overlay.modes())).unwrap();
    assert_eq!(tree.is_none(), path.starts_with("new-"));
    touch(&ws, &op, ino, before);
    assert_eq!(after_a_kill(dir.path(), path, tree.as_ref()), Some(before));

    let times = [&dir, &killed].map(|dir| dir.path().join(crate::clean_times::FILE_NAME));
    let (answered, is_answered) = mpsc::channel();
    let is_answered = Arc::new(Mutex::new(is_answered));
    let (waits, there, once) = (is_answered.clone(), ws.clone(), AtomicBool::new(true));
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if !READ.contains(&point) || !once.swap(false, Ordering::SeqCst) {
            return;
        }
        let (ws, answers, [from, to]) = (there.clone(), answered.clone(), times.clone());
        std::thread::spawn(move || {
            touch(&ws, &op, ino, other);
            std::fs::copy(from, to).unwrap();
            answers.send(()).unwrap();
        });
        // It may wait for the one that is held here.
        if waits.lock().unwrap().recv_timeout(SHORT).is_ok() {
            answered.send(()).unwrap();
        }
    })));
    touch(&ws, &op, ino, slow);
    is_answered.lock().unwrap().recv_timeout(SOON).unwrap();
    files.overlay.set_test_hook(None);

    // Before another look, which may store it again.
    let stored = [&killed, &dir].map(|dir| after_a_kill(dir.path(), path, tree.as_ref()));
    let shown = ws.getattr(&op, ino).wait().unwrap();
    assert_eq!(shown.attr.mtime, other, "{path}");
    stored
}

/// Checks that the time `other` of [`set_both`] is stored, for every kind.
fn check_all(times: [SystemTime; 3]) {
    let stored = PATHS.map(|path| (path, set_both(path, times)));
    assert_eq!(stored, PATHS.map(|path| (path, [Some(times[2]); 2])));
}

/// A build would miss the newer one after a restart.
#[test]
fn a_slow_request_does_not_store_its_time_over_a_newer_one() {
    check_all([at(100), at(200), at(300)]);
}

/// The time that was stored last is that of the other one, so nothing looks new
/// to it.
#[test]
fn a_time_that_is_set_back_while_another_is_stored_is_stored_again() {
    check_all([at(100), at(200), at(100)]);
}
