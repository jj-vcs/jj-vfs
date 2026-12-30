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

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::vfs_core::LookupResult;

use super::super::inode_states::Node;
use super::super::restore::tests::with_a_file_left;
use super::super::test_support::*;
use super::*;
use crate::cas::CasClient as _;
use crate::cas::TreeEntry;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::control::ChangedEntryKind;
use crate::control::DirtyReceiver;
use crate::control::DirtySignal;
use crate::fake_cas::FakeCas;
use crate::fake_cas::Rpc;
use crate::marker_tree::MarkerConfig;
use crate::nodes::DirectoryNode;
use crate::nodes::Nodes as _;
use crate::settings::Settings;

mod renamed;
mod tracked;

/// A workspace with the files `a` and `dir/b`, and its state directory.
pub(in super::super) struct Files {
    pub f: Fixture,
    pub overlay: Arc<Overlay>,
    announced: Mutex<DirtyReceiver>,
}

pub(in super::super) fn file(cas: &FakeCas, name: &str, content: &[u8]) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: cas.insert_file(content),
            executable: false,
            size: Some(content.len() as u64),
        },
    }
}

impl Files {
    pub fn start(state_dir: &Path) -> Self {
        Self::start_with(state_dir, |_| Vec::new())
    }

    /// With `more` in the root directory.
    pub fn start_with(state_dir: &Path, more: impl FnOnce(&FakeCas) -> Vec<TreeEntry>) -> Self {
        let (signal, announced) = DirtySignal::new();
        let overlay = Overlay::new(state_dir, TreeId::new(vec![1]), signal).unwrap();
        let overlay = Arc::new(overlay);
        let marker = MarkerConfig {
            daemon_socket: "/run/daemon.sock".into(),
            workspace: WorkspaceRef::new("repo", "ws"),
        };
        let f = changed_fixture_with(&overlay, Some(&marker), |cas| {
            let tree_id = cas.insert_tree(vec![file(cas, "b", b"old b")]);
            let dir = TreeEntry {
                name: "dir".to_owned(),
                kind: TreeEntryKind::Tree { tree_id },
            };
            let mut entries = vec![file(cas, "a", b"old a"), dir];
            entries.extend(more(cas));
            entries
        });
        let Some(Node::Directory(root)) = f.states.node(InodeId::ROOT) else {
            panic!("no root");
        };
        let DirectoryNode::Unread(tree) = root.as_node().unwrap() else {
            panic!("it was read already");
        };
        overlay.set_root_tree_id(tree.tree_id);
        Self {
            f,
            overlay,
            announced: announced.into(),
        }
    }

    /// How often it was announced that something changed, since the last call.
    pub fn announced(&self) -> usize {
        let mut announced = self.announced.lock().unwrap();
        std::iter::from_fn(|| announced.try_recv()).count()
    }

    pub fn find(&self, path: &str) -> InodeId {
        path.split('/').fold(InodeId::ROOT, |parent, name| {
            let looked_up = self
                .f
                .workspace
                .lookup(&self.f.op, parent, OsStr::new(name));
            match looked_up.wait().unwrap() {
                LookupResult::Found(entry) => entry.attr.ino,
                LookupResult::NotFound { .. } => panic!("{path} is not there"),
            }
        })
    }

    pub fn write(&self, path: &str, offset: u64, data: &[u8]) {
        let (ws, op, ino) = (&self.f.workspace, &self.f.op, self.find(path));
        let flags = OpenFlags::new(libc::O_RDWR);
        let fh = ws.open(op, ino, flags).unwrap().fh;
        let written = ws.write(op, ino, fh, offset as _, data, flags);
        assert_eq!(written.wait().unwrap() as usize, data.len());
        ws.release(op, ino, fh).unwrap();
    }

    pub fn create(&self, dir: &str, name: &str, data: &[u8]) {
        let (ws, op) = (&self.f.workspace, &self.f.op);
        let parent = if dir.is_empty() {
            InodeId::ROOT
        } else {
            self.find(dir)
        };
        let flags = OpenFlags::new(libc::O_RDWR);
        let made = ws.create(op, parent, OsStr::new(name), 0o644, flags);
        let (entry, fh) = made.wait().unwrap();
        let written = ws.write(op, entry.attr.ino, fh, 0, data, flags);
        written.wait().unwrap();
        ws.release(op, entry.attr.ino, fh).unwrap();
    }

    pub fn unlink(&self, dir: &str, name: &str) -> VfsResult<()> {
        let parent = if dir.is_empty() {
            InodeId::ROOT
        } else {
            self.find(dir)
        };
        let (ws, op) = (&self.f.workspace, &self.f.op);
        ws.unlink(op, parent, OsStr::new(name)).wait()
    }

    pub fn symlink(&self, name: &str, target: &str) {
        let (ws, op) = (&self.f.workspace, &self.f.op);
        let made = ws.symlink(op, InodeId::ROOT, OsStr::new(name), OsStr::new(target));
        made.wait().unwrap();
    }

    pub fn rename(&self, from: &str, to: &str) {
        assert_eq!(self.rename_with(from, to, RenameFlags::empty()), 0);
    }

    pub fn exchange(&self, one: &str, other: &str) {
        assert_eq!(self.try_exchange(one, other), 0);
    }

    /// Returns the errno, 0 for none.
    pub fn try_exchange(&self, one: &str, other: &str) -> i32 {
        self.rename_with(one, other, RenameFlags::EXCHANGE)
    }

    fn rename_with(&self, from: &str, to: &str, flags: RenameFlags) -> i32 {
        let place = |path: &str| match path.rsplit_once('/') {
            Some((dir, name)) => (self.find(dir), name.to_owned()),
            None => (InodeId::ROOT, path.to_owned()),
        };
        let ((from, name), (to, new_name)) = (place(from), place(to));
        let (ws, op) = (&self.f.workspace, &self.f.op);
        let (name, new_name) = (OsStr::new(&name), OsStr::new(&new_name));
        let renamed = ws.rename(op, from, name, to, new_name, flags);
        renamed.wait().map_or_else(|error| error.errno(), |_| 0)
    }

    pub fn link(&self, from: &str, to: &str) {
        let (dir, name) = to.rsplit_once('/').unwrap_or(("", to));
        let parent = match dir {
            "" => InodeId::ROOT,
            dir => self.find(dir),
        };
        let (ws, op) = (&self.f.workspace, &self.f.op);
        let linked = ws.link(op, self.find(from), parent, OsStr::new(name));
        linked.wait().unwrap();
    }

    /// The kernel forgets the inode `ino`.
    pub fn forget(&self, ino: InodeId) {
        self.f.workspace.forgotten(ino, u64::MAX);
        self.wait_for_the_job();
    }

    /// Until what can leave memory has left it.
    pub fn wait_for_the_job(&self) {
        let start = Instant::now();
        while !self.f.workspace.uses.is_quiet() {
            assert!(start.elapsed() < SOON, "the job goes on");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn bytes_files(&self) -> usize {
        let data = std::fs::read_dir(self.overlay.state_dir().join("overlay/data"));
        data.unwrap().count()
    }

    pub fn snapshot(&self) -> VfsResult<SnapshotOutcome> {
        self.f.workspace.snapshot()
    }

    /// The files that `outcome` reports, with the bytes that jj-daemon has.
    pub fn reported(&self, outcome: &SnapshotOutcome) -> BTreeMap<String, String> {
        let workspace = WorkspaceRef {
            repository_id: "repo".to_owned(),
            workspace_name: "ws".to_owned(),
        };
        let read = |path: &str, kind: &ChangedEntryKind| {
            match kind {
                ChangedEntryKind::Deleted => return "(deleted)".to_owned(),
                ChangedEntryKind::Symlink { target } => return format!("-> {target}"),
                ChangedEntryKind::Tree { .. } => return "(tree)".to_owned(),
                _ => {}
            }
            let ChangedEntryKind::File { file_id, .. } = kind else {
                panic!("{path} is no file: {kind:?}");
            };
            let cas = &self.f.daemon.fake;
            let read = cas.read_file(&workspace, path, file_id, 0, None);
            String::from_utf8(self.f.runtime.block_on(read).unwrap()).unwrap()
        };
        let entries = outcome.entries.iter();
        entries
            .map(|entry| (entry.repo_path.clone(), read(&entry.repo_path, &entry.kind)))
            .collect()
    }

    pub fn pins(&self) -> usize {
        let pin = self.overlay.new_pin_path();
        std::fs::read_dir(pin.parent().unwrap()).unwrap().count()
    }
}

pub(in super::super) fn map<const N: usize>(
    entries: [(&str, &str); N],
) -> BTreeMap<String, String> {
    let owned = |(path, bytes): (&str, &str)| (path.to_owned(), bytes.to_owned());
    entries.into_iter().map(owned).collect()
}

#[test]
fn a_snapshot_reports_each_changed_file_with_its_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    assert!(files.snapshot().unwrap().entries.is_empty());
    assert!(!files.f.workspace.has_changes().unwrap());
    files.write("a", 0, b"new");
    files.write("dir/b", 0, b"NEW");
    assert!(files.f.workspace.has_changes().unwrap());
    let first = files.snapshot().unwrap();
    let expected = map([("a", "new a"), ("dir/b", "NEW b")]);
    assert_eq!(files.reported(&first), expected);
    // Until a checkout, a change is one.
    let second = files.snapshot().unwrap();
    assert_eq!(files.reported(&second), expected);
    assert_eq!(second.snapshot_gen, first.snapshot_gen);
}

/// The write comes when the walk is over and the upload has not begun.
#[test]
fn a_write_during_a_snapshot_is_in_the_next_one() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    files.write("a", 0, b"one");
    let (writer, done) = (Arc::downgrade(&files), AtomicBool::new(false));
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "snapshot:walked" && !done.swap(true, Ordering::SeqCst) {
            writer.upgrade().unwrap().write("a", 0, b"TWO");
        }
    })));
    let first = files.snapshot().unwrap();
    assert_eq!(files.reported(&first), map([("a", "one a")]));
    assert!(files.overlay.current_generation() > first.snapshot_gen);
    let second = files.snapshot().unwrap();
    assert_eq!(files.reported(&second), map([("a", "TWO a")]));
    assert!(second.snapshot_gen > first.snapshot_gen);
}

#[test]
fn a_failed_upload_loses_nothing_and_leaves_no_pin() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("a", 0, b"new");
    let error = VfsError::unavailable("no jj-daemon");
    files.f.daemon.fake.inject_error(Rpc::WriteFile, error);
    let failed = files.snapshot().unwrap_err();
    assert_eq!(failed.kind(), VfsErrorKind::Unavailable);
    assert_eq!(files.pins(), 0);
    assert!(files.f.workspace.has_changes().unwrap());
    files.f.daemon.fake.clear_error(Rpc::WriteFile);
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([("a", "new a")]));
}

/// The change is only in the index then, and nobody has listed `dir`.
#[test]
fn a_change_from_before_a_restart_is_in_the_first_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("dir/b", 0, b"NEW");
    drop(files);
    let files = Files::start(dir.path());
    assert!(files.overlay.has_restored_pending());
    assert!(files.f.workspace.has_changes().unwrap());
    drop(files);
    let files = Files::start(dir.path());
    let error = VfsError::unavailable("no jj-daemon");
    files
        .f
        .daemon
        .fake
        .inject_error_at(Rpc::ReadTree, "dir", error);
    let failed = files.snapshot().unwrap_err();
    assert!(failed.to_string().contains("\"dir\""), "{failed}");
    drop(files);
    let files = Files::start(dir.path());
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([("dir/b", "NEW b")]));
}

/// Left out, the file would be deleted by the commit of the snapshot.
#[test]
fn a_file_that_a_panic_left_broken_fails_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    // The state of the file, and the inode that the core locks.
    for state in [true, false] {
        let files = Files::start(dir.path());
        files.write("a", 0, b"new");
        let ino = files.find("dir/b");
        let Some(Node::File(b)) = files.f.states.node(ino) else {
            panic!("no file");
        };
        let inode = files.f.store.get_inode(ino).unwrap();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _state = state.then(|| b.locked().unwrap());
            let _inode = (!state).then(|| inode.lock().unwrap());
            panic!("on purpose");
        }));
        assert!(panicked.is_err());
        for _ in 0..2 {
            let failed = files.snapshot().unwrap_err();
            assert!(failed.to_string().contains("dir/b"), "{failed}");
            assert!(files.f.workspace.has_changes().is_err());
        }
    }
}

/// The one question is what the walk and the merge decide by.
#[test]
fn whether_a_node_is_dirty_is_what_its_state_says() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with(dir.path(), |cas| {
        let kind = TreeEntryKind::Symlink {
            symlink_id: cas.insert_symlink("a"),
            target: Some("a".to_owned()),
        };
        let name = "link".to_owned();
        vec![TreeEntry { name, kind }, file(cas, "unseen", b"old")]
    });
    files.write("dir/b", 0, b"NEW");
    files.symlink("new_link", "a");
    let Some(Node::Directory(root)) = files.f.states.node(InodeId::ROOT) else {
        panic!("no root");
    };
    let unseen = root.number_of("unseen").unwrap().unwrap();
    let answers = Answers::default();
    let mut nodes = LockedNodes::new(&files.f.states, &files.overlay, &answers);
    let (regular, symlink) = (FileType::RegularFile, FileType::Symlink);
    for (ino, kind, expected) in [
        (files.find("a"), regular, false),
        (files.find("dir/b"), regular, true),
        (files.find("link"), symlink, false),
        (files.find("new_link"), symlink, true),
        (files.find("dir"), FileType::Directory, false),
        // Nobody looked it up, so the store does not have it.
        (unseen, regular, false),
    ] {
        let dirty = nodes.is_dirty(ino.into(), kind).unwrap();
        assert_eq!(dirty, expected, "{ino} {kind:?}");
    }
    assert!(!nodes.is_known(unseen.into()));
}

#[test]
fn a_cancel_ends_the_upload_and_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    files.write("a", 0, b"new");
    let hold = files.f.daemon.hold(|rpc, _| rpc == Rpc::WriteFile);
    let (sender, ended) = std::sync::mpsc::channel();
    let snapshot = files.clone();
    std::thread::spawn(move || sender.send(snapshot.snapshot()));
    hold.wait_for(1);
    assert_eq!(files.pins(), 1);
    // The upload holds no lock.
    files.write("dir/b", 0, b"NEW");
    files.f.workspace.cancel_pending();
    let ended = ended.recv_timeout(SOON).unwrap();
    assert_eq!(ended.unwrap_err().kind(), VfsErrorKind::Cancelled);
    assert_eq!(files.pins(), 0);
    assert!(files.f.workspace.has_changes().unwrap());
}

/// The write has no generation yet, so by those nothing has changed.
#[test]
fn a_change_that_panicked_fails_the_snapshot_of_a_clean_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    assert!(files.snapshot().unwrap().entries.is_empty());
    files.find("dir/b");
    files.overlay.set_test_hook(Some(Arc::new(|point| {
        assert_ne!(point, "change:kept", "on purpose");
    })));
    let write = std::panic::AssertUnwindSafe(|| files.write("dir/b", 0, b"NEW"));
    assert!(std::panic::catch_unwind(write).is_err());
    files.overlay.set_test_hook(None);
    assert!(files.overlay.is_known_clean());
    let failed = files.snapshot().unwrap_err();
    assert!(failed.to_string().contains("dir/b"), "{failed}");
    assert!(files.f.workspace.has_changes().is_err());
}

/// The walk does not see what waits for its directory.
#[test]
fn what_has_not_come_back_is_no_clean_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    all_is_listed(&files.overlay, &LostTrees::default()).unwrap();
    files.write("dir/b", 0, b"NEW");
    drop(files);
    let files = Files::start(dir.path());
    let failed = all_is_listed(&files.overlay, &LostTrees::default()).unwrap_err();
    assert!(failed.to_string().contains("\"dir\""), "{failed}");
}

/// The write gives the pinned file a copy. The fsync before it covers the old
/// bytes only, also if it has not run yet, so the copy needs a flush of its
/// own.
#[test]
fn a_copy_that_a_write_makes_after_an_fsync_is_flushed() {
    for fsync in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        files.write("a", 0, b"one");
        let copies = Arc::new(AtomicUsize::new(0));
        let (writer, flushed) = (Arc::downgrade(&files), copies.clone());
        files.overlay.set_test_hook(Some(Arc::new(move |point| {
            match point {
                "copy:synced" => _ = flushed.fetch_add(1, Ordering::SeqCst),
                "snapshot:walked" => {
                    let files = writer.upgrade().unwrap();
                    let (ws, op) = (&files.f.workspace, &files.f.op);
                    let ino = files.find("a");
                    let fh = ws.open(op, ino, OpenFlags::new(libc::O_RDWR)).unwrap().fh;
                    // Begun, and run after the write.
                    let sync = fsync.then(|| ws.fsync(op, ino, fh, false));
                    files.write("a", 0, b"TWO");
                    if let Some(sync) = sync {
                        sync.wait().unwrap();
                    }
                    ws.release(op, ino, fh).unwrap();
                }
                _ => {}
            }
        })));
        let outcome = files.snapshot().unwrap();
        assert_eq!(files.reported(&outcome), map([("a", "one a")]));
        assert_eq!(copies.load(Ordering::SeqCst), usize::from(fsync));
    }
}

/// jj-daemon does not have the tree of the workspace, so nobody can tell
/// whether the file is tracked. The workspace must not count as clean
/// meanwhile.
#[test]
fn a_file_that_is_not_ignored_any_more_waits_for_a_later_snapshot() {
    let (_dir, overlay) = with_a_file_left();
    let f = changed_fixture(&overlay, |_| Vec::new());
    overlay.apply_settings(&Settings::default());
    for _ in 0..2 {
        assert!(f.workspace.snapshot().unwrap().entries.is_empty());
        assert!(!overlay.is_known_clean());
        let left = f.workspace.lookup(&f.op, InodeId::ROOT, OsStr::new("left"));
        assert!(matches!(left.wait().unwrap(), LookupResult::Found(_)));
    }
}

#[test]
fn files_that_are_made_or_removed_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.create("dir", "new", b"made");
    files.unlink("", "a").unwrap();
    let outcome = files.snapshot().unwrap();
    let expected = map([("a", "(deleted)"), ("dir/new", "made")]);
    assert_eq!(files.reported(&outcome), expected);
    files.unlink("dir", "new").unwrap();
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([("a", "(deleted)")]));
}

/// The kernel may have looked it up before it was removed, and open it after.
#[test]
fn a_removed_file_can_be_opened_after_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.create("", "new", b"made");
    let (ws, op, ino) = (&files.f.workspace, &files.f.op, files.find("new"));
    files.unlink("", "new").unwrap();
    // A snapshot of a clean workspace looks at nothing.
    files.write("a", 0, b"new");
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([("a", "new a")]));
    let flags = OpenFlags::new(libc::O_RDWR);
    let fh = ws.open(op, ino, flags).unwrap().fh;
    let read = ws.read(op, ino, fh, 0, 9).wait().unwrap();
    assert_eq!(read, b"made");
    ws.release(op, ino, fh).unwrap();
}

/// Its bytes stay for as long as somebody has it open.
#[test]
fn the_bytes_of_a_removed_file_go_with_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let (ws, op) = (&files.f.workspace, &files.f.op);
    for name in ["open", "closed"] {
        files.create("", name, b"made");
    }
    let (open, closed) = (files.find("open"), files.find("closed"));
    let flags = OpenFlags::new(libc::O_RDWR);
    let fh = ws.open(op, open, flags).unwrap().fh;
    for (name, ino) in [("open", open), ("closed", closed)] {
        files.forget(ino);
        files.unlink("", name).unwrap();
    }
    assert_eq!(files.bytes_files(), 2);
    // A snapshot of a clean workspace looks at nothing.
    files.write("a", 0, b"new");
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([("a", "new a")]));
    files.wait_for_the_job();
    assert_eq!(files.bytes_files(), 2);
    let read = ws.read(op, open, fh, 0, 9).wait().unwrap();
    assert_eq!(read, b"made");
    ws.release(op, open, fh).unwrap();
    files.wait_for_the_job();
    assert_eq!(files.bytes_files(), 1);
}

/// What is under the new name was never uploaded, so it is a change of its own.
#[test]
fn a_rename_during_a_snapshot_is_in_the_next_one() {
    type Changed = BTreeMap<String, String>;
    let cases: [(&str, &str, Changed, Changed); 3] = [
        (
            "a",
            "dir/moved",
            map([("a", "NEW a"), ("dir/b", "NEW b"), ("made", "made")]),
            map([
                ("a", "(deleted)"),
                ("dir/b", "NEW b"),
                ("dir/moved", "NEW a"),
                ("made", "made"),
            ]),
        ),
        (
            "made",
            "a",
            map([("a", "NEW a"), ("dir/b", "NEW b"), ("made", "made")]),
            map([("a", "made"), ("dir/b", "NEW b")]),
        ),
        (
            "dir",
            "moved",
            map([("a", "NEW a"), ("dir/b", "NEW b"), ("made", "made")]),
            map([
                ("a", "NEW a"),
                ("dir", "(deleted)"),
                ("made", "made"),
                ("moved", "(tree)"),
                ("moved/b", "NEW b"),
            ]),
        ),
    ];
    for (from, to, before, after) in cases {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        files.write("a", 0, b"NEW");
        files.write("dir/b", 0, b"NEW");
        files.create("", "made", b"made");
        let (renamer, done) = (Arc::downgrade(&files), AtomicBool::new(false));
        files.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point == "snapshot:walked" && !done.swap(true, Ordering::SeqCst) {
                renamer.upgrade().unwrap().rename(from, to);
            }
        })));
        let first = files.snapshot().unwrap();
        assert_eq!(files.reported(&first), before, "{from}");
        assert!(files.overlay.current_generation() > first.snapshot_gen);
        assert!(files.f.workspace.has_changes().unwrap());
        let second = files.snapshot().unwrap();
        assert_eq!(files.reported(&second), after, "{from}");
        assert!(second.snapshot_gen > first.snapshot_gen);
        // Also after a kill, but what is as in the tree is at its old name.
        files.overlay.set_test_hook(None);
        drop(files);
        let files = Files::start(dir.path());
        // Until the excludes of the user are here, what no tree has is in
        // doubt.
        files.overlay.apply_settings(&Settings::default());
        let third = files.snapshot().unwrap();
        let third = files.reported(&third);
        for (path, content) in &after {
            if !["(deleted)", "(tree)"].contains(&&**content) {
                assert_eq!(third.get(path), Some(content), "{from}: {third:?}");
            }
        }
    }
}

#[test]
fn a_snapshot_asks_the_rules_again_when_they_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    // Until the excludes of the user are here, all is in doubt.
    files.overlay.apply_settings(&Settings::default());
    files.create("", ".gitignore", b"*.o\n");
    files.create("dir", "x.o", b"built");
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([(".gitignore", "*.o\n")]));
    files.write(".gitignore", 0, b"*.p");
    let outcome = files.snapshot().unwrap();
    let expected = map([(".gitignore", "*.p\n"), ("dir/x.o", "built")]);
    assert_eq!(files.reported(&outcome), expected);
}

/// When the file was made, nobody could tell that it is ignored.
#[test]
fn a_new_file_in_doubt_is_ignored_once_the_rules_are_here() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with(dir.path(), |cas| vec![file(cas, ".gitignore", b"*.o\n")]);
    files.overlay.apply_settings(&Settings::default());
    let cas = &files.f.daemon.fake;
    let away = VfsError::unavailable("no jj-daemon");
    cas.inject_error_at(Rpc::ReadFile, ".gitignore", away);
    files.create("", "x.o", b"built");
    let ino = files.find("x.o").into();
    let classifier = files.overlay.classifier();
    assert!(!classifier.is_ignored_node(ino));
    cas.clear_error(Rpc::ReadFile);
    assert!(files.snapshot().unwrap().entries.is_empty());
    assert!(classifier.is_ignored_node(ino));
    // Its bytes went with it, and later writes are no changes either.
    files.write("x.o", 0, b"B");
    assert!(files.snapshot().unwrap().entries.is_empty());
    let (ws, op, ino) = (&files.f.workspace, &files.f.op, files.find("x.o"));
    let fh = ws.open(op, ino, OpenFlags::new(libc::O_RDONLY)).unwrap().fh;
    assert_eq!(ws.read(op, ino, fh, 0, 9).wait().unwrap(), b"Built");
}

/// A half-made change of a name has no generation, and the directory shows
/// either state of it.
#[test]
fn an_unlink_that_panicked_fails_the_snapshot() {
    for step in ["remove:listed", "remove:recorded"] {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::start(dir.path());
        files.find("dir/b");
        files.overlay.set_test_hook(Some(Arc::new(move |point| {
            assert_ne!(point, step, "on purpose");
        })));
        files.unlink("dir", "b").unwrap_err();
        files.overlay.set_test_hook(None);
        let failed = files.snapshot().unwrap_err();
        assert!(failed.to_string().contains("dir: "), "{step}: {failed}");
        assert!(files.f.workspace.has_changes().is_err());
    }
}

/// Listing its directory makes the file known, but not whether it is ignored.
#[test]
fn what_was_left_counts_until_the_rules_are_here() {
    let dir = tempfile::tempdir().unwrap();
    let rules = |cas: &FakeCas| vec![file(cas, ".gitignore", b"*.log\n")];
    let files = Files::start_with(dir.path(), rules);
    files.create("dir", "new", b"new");
    drop(files);
    let files = Files::start_with(dir.path(), rules);
    files.overlay.apply_settings(&Settings::default());
    files.find("dir/new");
    assert!(!files.overlay.has_restored_pending());
    for _ in 0..2 {
        assert!(files.f.workspace.has_changes().unwrap());
    }
    let outcome = files.snapshot().unwrap();
    assert_eq!(files.reported(&outcome), map([("dir/new", "new")]));
}
