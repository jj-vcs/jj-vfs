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

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::OpenFlags;

use super::super::control::WorkspaceControl;
use super::super::snapshot::tests::Files;
use super::super::snapshot::tests::file;
use super::super::snapshot::tests::map;
use super::super::test_support::*;
use super::*;
use crate::cas::TreeEntry;
use crate::control::ControlHandler as _;
use crate::fake_cas::FakeCas;
use crate::fake_cas::Rpc;
use crate::overlay::CheckoutPhase;

mod attach;
mod became_file;
mod forgetting;
mod join;
mod limit;
mod links;
mod lost;
mod mapped;
mod merge;
mod moved_times;
mod read_only;
mod reserved;
mod start;
mod symlinks;
mod tracked;
mod walks;

/// The kernel, as far as a checkout sees it.
#[derive(Default)]
struct Kernel {
    told: Mutex<Vec<String>>,
    /// How many more flushes run into their limit.
    late: AtomicUsize,
    /// Refuses this inode in as many flushes.
    refuses: Mutex<Option<(InodeId, usize)>>,
    /// Hears of each flush as it begins.
    flushing: Option<mpsc::Sender<()>>,
}

impl Kernel {
    /// Never done. The other end hears of each flush as it begins.
    fn never_done() -> (Self, mpsc::Receiver<()>) {
        let (flushing, flushes) = mpsc::channel();
        let kernel = Self {
            flushing: Some(flushing),
            ..Self::late(usize::MAX)
        };
        (kernel, flushes)
    }

    fn late(times: usize) -> Self {
        Self {
            late: times.into(),
            ..Self::default()
        }
    }

    /// Refuses `ino` in the next `times` flushes.
    fn refusing(ino: InodeId, times: usize) -> Self {
        Self {
            refuses: Some((ino, times)).into(),
            ..Self::default()
        }
    }

    fn told(&self) -> Vec<String> {
        std::mem::take(&mut *self.told.lock().unwrap())
    }

    fn note(&self, what: String) {
        self.told.lock().unwrap().push(what);
    }
}

impl KernelCaches for Kernel {
    fn entry(&self, parent: InodeId, name: &OsStr) {
        self.note(format!("{parent}/{}", name.display()));
    }

    fn lookups(&self, parent: InodeId) {
        self.note(format!("lookups {parent}"));
    }

    fn attributes(&self, ino: InodeId) {
        self.note(format!("attributes {ino}"));
    }

    fn inode(&self, ino: InodeId) {
        self.note(format!("inode {ino}"));
    }

    fn refused(&self) -> Option<InodeId> {
        self.refuses.lock().unwrap().map(|(ino, _)| ino)
    }

    fn flush(&self, limit: Duration) -> VfsResult<()> {
        self.note("flush".to_owned());
        if let Some((_, times)) = &mut *self.refuses.lock().unwrap()
            && *times > 0
        {
            *times -= 1;
            return Err(VfsError::from_errno(libc::EBUSY));
        }
        if let Some(flushing) = &self.flushing {
            flushing.send(()).ok();
        }
        let less = |left: usize| left.checked_sub(1);
        if self
            .late
            .try_update(Ordering::SeqCst, Ordering::SeqCst, less)
            == Err(0)
        {
            return Ok(());
        }
        std::thread::sleep(limit);
        let error = VfsError::new(VfsErrorKind::DeadlineExceeded, "the kernel is not done");
        Err(error.with_errno(libc::ETIMEDOUT))
    }
}

impl KernelCaches for Arc<Kernel> {
    fn entry(&self, parent: InodeId, name: &OsStr) {
        (**self).entry(parent, name);
    }

    fn lookups(&self, parent: InodeId) {
        (**self).lookups(parent);
    }

    fn attributes(&self, ino: InodeId) {
        (**self).attributes(ino);
    }

    fn inode(&self, ino: InodeId) {
        (**self).inode(ino);
    }

    fn refused(&self) -> Option<InodeId> {
        (**self).refused()
    }

    fn flush(&self, limit: Duration) -> VfsResult<()> {
        (**self).flush(limit)
    }
}

const NO_LIMIT: Waits<'static> = Waits {
    reads_may_take: Duration::from_millis(20),
    is_awaited: &|| true,
};

impl Files {
    fn cas(&self) -> &FakeCas {
        &self.f.daemon.fake
    }

    /// A tree with the file `dir/<name>` for each of `dir`, and `root`.
    fn tree(&self, root: &[(&str, &str)], dir: &[(&str, &str)]) -> TreeId {
        let files = |files: &[(&str, &str)]| -> Vec<_> {
            let files = files.iter();
            files
                .map(|(name, content)| file(self.cas(), name, content.as_bytes()))
                .collect()
        };
        let mut entries = files(root);
        if !dir.is_empty() {
            let tree_id = self.cas().insert_tree(files(dir));
            entries.push(TreeEntry {
                name: "dir".to_owned(),
                kind: TreeEntryKind::Tree { tree_id },
            });
        }
        self.cas().insert_tree(entries)
    }

    fn checkout_with(
        &self,
        root: &TreeId,
        keep_after: Option<u64>,
        keep_paths: &[&str],
        kernel: &Kernel,
    ) -> Result<(), ControlFailure> {
        let keep_paths: Vec<_> = keep_paths.iter().map(|path| (*path).to_owned()).collect();
        let ws = &self.f.workspace;
        ws.checkout(root, keep_after, &keep_paths, kernel, &NO_LIMIT)
    }

    fn checkout(&self, root: &TreeId, keep_after: Option<u64>) -> Result<(), ControlFailure> {
        self.checkout_with(root, keep_after, &[], &Kernel::default())
    }

    fn is_there(&self, dir: InodeId, name: &str) -> bool {
        let ws = &self.f.workspace;
        let found = ws.lookup(&self.f.op, dir, OsStr::new(name)).wait().unwrap();
        matches!(found, LookupResult::Found(_))
    }

    fn open(&self, path: &str) -> (InodeId, FileHandle) {
        let ino = self.find(path);
        let flags = OpenFlags::new(libc::O_RDWR);
        let opened = self.f.workspace.open(&self.f.op, ino, flags);
        (ino, opened.unwrap().fh)
    }

    fn read_open(&self, (ino, fh): (InodeId, FileHandle)) -> VfsResult<String> {
        let read = self.f.workspace.read(&self.f.op, ino, fh, 0, 1000);
        read.wait().map(|bytes| String::from_utf8(bytes).unwrap())
    }

    fn write_open(&self, (ino, fh): (InodeId, FileHandle), data: &str) -> VfsResult<u32> {
        let flags = OpenFlags::new(libc::O_RDWR);
        let ws = &self.f.workspace;
        ws.write(&self.f.op, ino, fh, 0, data.as_bytes(), flags)
            .wait()
    }

    pub(in super::super) fn content(&self, path: &str) -> String {
        let open = self.open(path);
        let content = self.read_open(open).unwrap();
        self.f
            .workspace
            .release(&self.f.op, open.0, open.1)
            .unwrap();
        content
    }
}

#[test]
fn a_checkout_brings_the_new_tree_and_tells_the_kernel() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with(dir.path(), |cas| {
        vec![file(cas, "gone", b"gone"), file(cas, "same", b"same")]
    });
    let (a, same, sub) = (files.find("a"), files.find("same"), files.find("dir"));
    files.find("gone");
    assert_eq!(files.content("a"), "old a");
    let root = files.tree(
        &[("a", "a, longer"), ("same", "same"), ("new", "new")],
        &[("b", "old b"), ("c", "c")],
    );
    let kernel = Kernel::default();
    files.checkout_with(&root, None, &[], &kernel).unwrap();
    assert_eq!(files.content("a"), "a, longer");
    assert_eq!(files.content("new"), "new");
    assert_eq!(files.content("dir/c"), "c");
    assert_eq!(files.content("dir/b"), "old b");
    assert!(!files.is_there(InodeId::ROOT, "gone"));
    // Programs keep what they have open, and what is the same stays cached.
    let now = (files.find("a"), files.find("same"), files.find("dir"));
    assert_eq!(now, (a, same, sub));
    let told = kernel.told();
    let has = |what: &str| told.iter().any(|told| told == what);
    assert!(has(&format!("inode {a}")), "{told:?}");
    assert!(has(&format!("{}/gone", InodeId::ROOT)), "{told:?}");
    assert!(has(&format!("{}/new", InodeId::ROOT)), "{told:?}");
    assert!(!has(&format!("inode {same}")), "{told:?}");
    assert_eq!(told.last().unwrap(), "flush");
    let after = files.snapshot().unwrap();
    assert!(after.entries.is_empty(), "{after:?}");
    assert_eq!(after.base_root_tree_id, root);
}

/// The snapshot's commit has the first write, the checkout goes to it.
#[test]
fn a_checkout_after_a_snapshot_keeps_only_what_was_written_since() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("a", 0, b"one");
    files.write("dir/b", 0, b"NEW");
    files.create("dir", "made", b"made");
    let taken = files.snapshot().unwrap();
    files.write("a", 0, b"TWO");
    let root = files.tree(&[("a", "one a")], &[("b", "NEW b"), ("made", "made")]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    assert_eq!(files.content("a"), "TWO a");
    assert_eq!(files.content("dir/b"), "NEW b");
    assert_eq!(files.content("dir/made"), "made");
    // Only the bytes of what is still a change are left.
    assert_eq!(files.bytes_files(), 1);
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("a", "TWO a")]));
    assert_eq!(after.base_root_tree_id, root);
}

#[test]
fn a_checkout_without_a_snapshot_is_refused_if_there_is_a_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("dir/b", 0, b"NEW");
    drop(files);
    // Also one that an earlier jjfsd left and nobody has looked at.
    let files = Files::start(dir.path());
    let root = files.tree(&[("a", "other")], &[]);
    let refused = files.checkout(&root, None).unwrap_err();
    assert!(matches!(refused, ControlFailure::Dirty(_)), "{refused:?}");
    assert_eq!(files.content("a"), "old a");
    assert_eq!(files.content("dir/b"), "NEW b");
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("dir/b", "NEW b")]));
}

/// The trees are fetched without the guard, so writes go on meanwhile.
#[test]
fn a_write_while_a_checkout_fetches_is_seen() {
    for strict in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let generation = files.snapshot().unwrap().snapshot_gen;
        // A directory that nobody has read needs no fetch.
        files.find("a");
        let (writer, done) = (Arc::downgrade(&files), AtomicBool::new(false));
        files.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point == "checkout:lacks" && !done.swap(true, Ordering::SeqCst) {
                writer.upgrade().unwrap().write("a", 0, b"NEW");
            }
        })));
        let root = files.tree(&[("a", "other")], &[]);
        let result = files.checkout(&root, (!strict).then_some(generation));
        match result {
            Err(ControlFailure::Dirty(_)) if strict => {}
            Ok(()) if !strict => {}
            _ => panic!("strict: {strict}, {result:?}"),
        }
        assert_eq!(files.content("a"), "NEW a");
        let after = files.snapshot().unwrap();
        assert_eq!(files.reported(&after)["a"], "NEW a");
    }
}

#[test]
fn a_checkout_that_cannot_fetch_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let before = files.snapshot().unwrap().base_root_tree_id;
    files.find("dir/b");
    let root = files.tree(&[("a", "other")], &[("b", "other b")]);
    let error = VfsError::unavailable("no jj-daemon");
    files.cas().inject_error_at(Rpc::ReadTree, "dir", error);
    files.checkout(&root, None).unwrap_err();
    assert_eq!(files.content("a"), "old a");
    assert_eq!(files.content("dir/b"), "old b");
    let after = files.snapshot().unwrap();
    assert_eq!(after.base_root_tree_id, before);
    files.cas().clear_error(Rpc::ReadTree);
    files.checkout(&root, None).unwrap();
    assert_eq!(files.content("a"), "other");
    assert_eq!(files.content("dir/b"), "other b");
}

/// `jj file untrack`: the new tree does not have the file, and nobody has read
/// it, so its content has to be fetched first.
#[test]
fn a_kept_path_stays_with_its_content() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let root = files.tree(&[("a", "old a")], &[]);
    let kernel = Kernel::default();
    let keep = ["dir/b", "not/there"];
    files.checkout_with(&root, None, &keep, &kernel).unwrap();
    assert_eq!(files.content("dir/b"), "old b");
    assert!(files.snapshot().unwrap().entries.is_empty());
    drop(files);
    let files = Files::start(dir.path());
    assert_eq!(files.content("dir/b"), "old b");
}

/// Recorded, the write would bring the file back.
#[test]
fn a_file_that_a_checkout_removed_stays_away_when_it_is_written() {
    for path in ["a", "dir/b"] {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::start(dir.path());
        let open = files.open(path);
        let old = files.read_open(open).unwrap();
        let root = files.tree(&[("other", "other")], &[]);
        files.checkout(&root, None).unwrap();
        // As after an unlink: who has it open keeps it.
        assert_eq!(files.read_open(open).unwrap(), old);
        files.write_open(open, "NEW").unwrap();
        assert!(files.read_open(open).unwrap().starts_with("NEW"));
        let name = path.split('/').next().unwrap();
        assert!(!files.is_there(InodeId::ROOT, name));
        assert!(files.snapshot().unwrap().entries.is_empty(), "{path}");
        files
            .f
            .workspace
            .release(&files.f.op, open.0, open.1)
            .unwrap();
        drop(files);
        let files = Files::start(dir.path());
        assert!(files.snapshot().unwrap().entries.is_empty(), "{path}");
        assert_eq!(files.content(path), old);
    }
}

#[test]
fn a_name_that_becomes_another_kind_is_another_inode() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let (a, sub) = (files.find("a"), files.find("dir"));
    let inside = files.tree(&[("x", "x")], &[]);
    let entries = vec![
        TreeEntry {
            name: "a".to_owned(),
            kind: TreeEntryKind::Tree { tree_id: inside },
        },
        file(files.cas(), "dir", b"a file now"),
    ];
    let root = files.cas().insert_tree(entries);
    files.checkout(&root, None).unwrap();
    assert_eq!(files.content("a/x"), "x");
    assert_eq!(files.content("dir"), "a file now");
    assert_ne!(files.find("a"), a);
    assert_ne!(files.find("dir"), sub);
    assert!(files.snapshot().unwrap().entries.is_empty());
}

/// A lookup asks for the size of the file that had the name, and that fails.
#[test]
fn a_name_that_moved_on_does_not_keep_the_error_of_the_old_inode() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start_with(dir.path(), |cas| {
        let mut unsized_file = file(cas, "untold", b"old");
        if let TreeEntryKind::File { size, .. } = &mut unsized_file.kind {
            *size = None;
        }
        vec![unsized_file]
    }));
    let cas = files.cas();
    cas.inject_error(Rpc::StatFile, VfsError::eio("no size"));
    let hold = files.f.daemon.hold(|rpc, _| rpc == Rpc::StatFile);
    let (sender, looked_up) = mpsc::channel();
    let asked = files.clone();
    std::thread::spawn(move || {
        let (ws, op) = (&asked.f.workspace, &asked.f.op);
        let _ = sender.send(ws.lookup(op, InodeId::ROOT, "untold".as_ref()).wait());
    });
    hold.wait_for(1);
    let inside = files.tree(&[("x", "x")], &[]);
    let root = cas.insert_tree(vec![TreeEntry {
        name: "untold".to_owned(),
        kind: TreeEntryKind::Tree { tree_id: inside },
    }]);
    files.checkout(&root, None).unwrap();
    drop(hold);
    // It began before the checkout, so it may still have the old error.
    let _ = looked_up.recv_timeout(SOON).expect("it still waits");
    assert_eq!(files.content("untold/x"), "x");
}

#[test]
fn a_broken_entry_fails_the_checkout_and_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let Some(Node::File(b)) = files.f.states.node(files.find("dir/b")) else {
        panic!("no file");
    };
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _state = b.locked().unwrap();
        panic!("on purpose");
    }));
    assert!(panicked.is_err());
    let root = files.tree(&[("a", "other")], &[("b", "other b")]);
    let failed = files.checkout(&root, None).unwrap_err();
    assert!(format!("{failed:?}").contains("dir/b"), "{failed:?}");
    assert_eq!(files.content("a"), "old a");
}

/// Starts a request for `a` that waits for jj-daemon, and returns where its
/// result comes.
fn waiting<T: Send + 'static>(
    files: &Arc<Files>,
    request: impl FnOnce(&Files) -> T + Send + 'static,
) -> (Hold, mpsc::Receiver<T>) {
    let hold = files
        .f
        .daemon
        .hold(|rpc, path| rpc == Rpc::ReadFile && path == "a");
    let (sender, result) = mpsc::channel();
    let files = files.clone();
    std::thread::spawn(move || sender.send(request(&files)));
    hold.wait_for(1);
    (hold, result)
}

/// The kernel holds the page of that read, so what else it has to forget must
/// not wait behind it.
#[test]
fn a_read_that_waits_gets_the_new_content_and_its_file_comes_last() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let (open, b) = (files.open("a"), files.find("dir/b"));
    let (hold, read) = waiting(&files, move |files| files.read_open(open));
    let root = files.tree(&[("a", "other")], &[("b", "other b")]);
    let kernel = Kernel::default();
    files.checkout_with(&root, None, &[], &kernel).unwrap();
    let told = kernel.told();
    let last = [format!("inode {}", open.0), "flush".to_owned()];
    assert_eq!(told[told.len() - 2..], last, "{told:?}");
    assert!(told.contains(&format!("inode {b}")), "{told:?}");
    drop(hold);
    assert_eq!(read.recv_timeout(SOON).unwrap().unwrap(), "other");
}

#[test]
fn a_request_that_holds_up_a_checkout_ends_and_nothing_of_it_is_there() {
    for write in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let open = files.open("a");
        let (_hold, ended) = waiting(&files, move |files| {
            if write {
                files.write_open(open, "LOST").map(|_| ())
            } else {
                files.read_open(open).map(|_| ())
            }
        });
        let root = files.tree(&[("a", "other")], &[]);
        let kernel = Kernel::late(1);
        files.checkout_with(&root, None, &[], &kernel).unwrap();
        let error = ended.recv_timeout(SOON).unwrap().unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "{error}");
        // Asked again, not answered from what stands for a moment.
        let flushes = kernel.told().iter().filter(|told| *told == "flush").count();
        assert_eq!(flushes, 2);
        assert_eq!(files.read_open(open).unwrap_err().errno(), libc::EIO);
        assert!(files.snapshot().unwrap().entries.is_empty());
        std::thread::sleep(crate::content::FAILURE_HOLD);
        files.f.daemon.nothing_held();
        assert_eq!(files.read_open(open).unwrap(), "other");
        files.write_open(open, "KEPT").unwrap();
        assert_eq!(files.read_open(open).unwrap(), "KEPTr");
        let after = files.snapshot().unwrap();
        assert_eq!(files.reported(&after), map([("a", "KEPTr")]));
    }
}

/// The kernel never gets done. The checkout does not say that it did, and it
/// ends with the stream that asked for it.
#[test]
fn a_checkout_waits_for_the_kernel_until_its_stream_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let root = files.tree(&[("a", "other")], &[]);
    let (workspace, overlay) = (files.f.workspace.clone(), files.overlay.clone());
    let control = WorkspaceControl::new(workspace, overlay, Box::new(Kernel::late(usize::MAX)));
    let control = Arc::new(control.with_reads_that_take(Duration::from_millis(20)));
    control.answers_are_awaited(true);
    let (sender, ended) = mpsc::channel();
    let (asked, to) = (control.clone(), root.clone());
    std::thread::spawn(move || sender.send(asked.checkout(&to, None)));
    let waits = ended.recv_timeout(Duration::from_secs(3));
    assert_eq!(waits.unwrap_err(), mpsc::RecvTimeoutError::Timeout);
    // The mount serves meanwhile, and the tree is the new one.
    assert_eq!(files.content("a"), "other");
    control.answers_are_awaited(false);
    ended.recv_timeout(SOON).unwrap().unwrap();
    assert_eq!(files.snapshot().unwrap().base_root_tree_id, root);
    let next = files.tree(&[("a", "next")], &[]);
    files.checkout(&next, None).unwrap();
    assert_eq!(files.content("a"), "next");
}

/// Also if the new tree has something under that name, and if nothing at all
/// changes.
#[test]
fn the_marker_stays_through_every_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let marker = files.find(".jj");
    assert_eq!(files.f.states.marker(), Some(marker));
    let same = files.snapshot().unwrap().base_root_tree_id;
    files.find("dir/b");
    let with_one = files.tree(&[("a", "other"), (".jj", "a file")], &[]);
    let tree_id = files.tree(&[("repo", "a file")], &[]);
    let with_a_directory = files.cas().insert_tree(vec![TreeEntry {
        name: ".jj".to_owned(),
        kind: TreeEntryKind::Tree { tree_id },
    }]);
    for root in [&same, &with_one, &with_a_directory, &same] {
        files.checkout(root, None).unwrap();
        assert_eq!(files.find(".jj"), marker);
        files.find(".jj/repo");
        assert!(files.snapshot().unwrap().entries.is_empty());
    }
}

/// The kernel may have looked it up before the checkout, and open it after.
#[test]
fn a_file_that_a_checkout_removed_can_still_be_opened() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("a", 0, b"NEW");
    let generation = files.snapshot().unwrap().snapshot_gen;
    let a = files.find("a");
    let root = files.tree(&[("other", "other")], &[]);
    files.checkout(&root, Some(generation)).unwrap();
    assert!(!files.is_there(InodeId::ROOT, "a"));
    let flags = OpenFlags::new(libc::O_RDWR);
    let fh = files.f.workspace.open(&files.f.op, a, flags).unwrap().fh;
    assert_eq!(files.read_open((a, fh)).unwrap(), "NEW a");
}
