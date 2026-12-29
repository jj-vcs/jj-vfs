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

//! What a program has stored through a mapping of a file, and the kernel has
//! not written back when a checkout replaces or removes the file.

use std::collections::VecDeque;

use super::links::copy_dir;
use super::*;

/// The kernel with a file that is mapped. When it has to forget the file, it
/// first writes back what is stored there.
struct Mapped {
    kernel: Kernel,
    files: Arc<Files>,
    open: (InodeId, FileHandle),
    /// What it finds each time, if anything.
    stores: Mutex<VecDeque<Option<&'static str>>>,
    /// It has to forget the file with the next flush.
    forgets: AtomicBool,
    answers: Mutex<Vec<VfsResult<u32>>>,
}

impl Mapped {
    /// `path` is open and in the page cache.
    fn new(files: &Arc<Files>, path: &str, stores: &[Option<&'static str>]) -> Self {
        let open = files.open(path);
        files.read_open(open).unwrap();
        Self {
            kernel: Kernel::default(),
            files: files.clone(),
            open,
            stores: Mutex::new(stores.iter().copied().collect()),
            forgets: AtomicBool::new(false),
            answers: Mutex::default(),
        }
    }

    fn checkout(&self, root: &TreeId, keep_after: Option<u64>) -> Result<(), ControlFailure> {
        let ws = &self.files.f.workspace;
        ws.checkout(root, keep_after, &[], self, &NO_LIMIT)
    }

    /// The answers to what it wrote back.
    fn answers(&self) -> Vec<VfsResult<u32>> {
        std::mem::take(&mut *self.answers.lock().unwrap())
    }
}

impl KernelCaches for Mapped {
    fn entry(&self, parent: InodeId, name: &OsStr) {
        self.kernel.entry(parent, name);
    }

    fn lookups(&self, parent: InodeId) {
        self.kernel.lookups(parent);
    }

    fn attributes(&self, ino: InodeId) {
        self.kernel.attributes(ino);
    }

    fn inode(&self, ino: InodeId) {
        self.kernel.inode(ino);
        if ino == self.open.0 {
            self.forgets.store(true, Ordering::SeqCst);
        }
    }

    fn refused(&self) -> Option<InodeId> {
        self.kernel.refused()
    }

    fn flush(&self, limit: Duration) -> VfsResult<()> {
        if self.forgets.swap(false, Ordering::SeqCst)
            && let Some(Some(store)) = self.stores.lock().unwrap().pop_front()
        {
            // It says nothing of an error: only the program hears of that.
            let answer = self.files.write_open(self.open, store);
            self.answers.lock().unwrap().push(answer);
        }
        self.kernel.flush(limit)
    }
}

/// At the test point `at`, once.
fn at_point(files: &Files, at: &'static str, then: impl Fn() + Send + Sync + 'static) {
    let done = AtomicBool::new(false);
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == at && !done.swap(true, Ordering::SeqCst) {
            then();
        }
    })));
}

fn no_content(files: &Files, path: &str) {
    let error = VfsError::unavailable("no jj-daemon");
    files.cas().inject_error_at(Rpc::ReadFile, path, error);
}

/// Trees that give `dir/b` other content, and that do not have it.
fn trees(files: &Files) -> [TreeId; 2] {
    let root: &[_] = &[("a", "other a")];
    [&[("b", "other b"), ("c", "c")][..], &[("c", "c")]].map(|dir| files.tree(root, dir))
}

#[test]
fn what_is_stored_before_a_checkout_is_a_change_that_stays() {
    for n in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let generation = files.snapshot().unwrap().snapshot_gen;
        let kernel = Mapped::new(&files, "dir/b", &[Some("NEW b")]);
        kernel
            .checkout(&trees(&files)[n], Some(generation))
            .unwrap();
        assert_eq!(kernel.answers().len(), 1);
        assert_eq!(files.content("dir/b"), "NEW b");
        assert_eq!(files.content("a"), "other a");
        let after = files.snapshot().unwrap();
        assert_eq!(files.reported(&after), map([("dir/b", "NEW b")]));
    }
}

/// Without a snapshot the checkout is refused for any change.
#[test]
fn what_is_stored_refuses_a_checkout_that_wants_no_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let kernel = Mapped::new(&files, "dir/b", &[Some("NEW b")]);
    let refused = kernel.checkout(&trees(&files)[0], None).unwrap_err();
    assert!(matches!(refused, ControlFailure::Dirty(_)), "{refused:?}");
    assert_eq!(files.content("dir/b"), "NEW b");
    assert_eq!(files.content("a"), "old a");
}

/// It counts as made after the checkout. jj-daemon is gone by then, so all that
/// the write needs has to be here.
#[test]
fn a_store_after_the_write_back_is_a_change_of_the_new_file() {
    for (n, at) in [
        (0, "checkout:written-back"),
        (0, "checkout:published"),
        (1, "checkout:published"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let kernel = Mapped::new(&files, "dir/b", &[None, Some("NEW b")]);
        let root = trees(&files)[n].clone();
        if at == "checkout:published" {
            let gone = Arc::downgrade(&files);
            let open = kernel.open;
            at_point(&files, at, move || {
                let files = gone.upgrade().unwrap();
                no_content(&files, "dir/b");
                if n == 1 {
                    // The kernel writes this back at its time.
                    files.write_open(open, "NEW b").unwrap();
                }
            });
        }
        kernel.checkout(&root, None).unwrap();
        let answers = kernel.answers();
        if n == 0 {
            assert!(matches!(answers[..], [Ok(5)]), "{answers:?}");
        }
        files.cas().clear_error(Rpc::ReadFile);
        let after = files.snapshot().unwrap();
        if n == 0 {
            // "other b", with the page of the old file over it.
            assert_eq!(files.content("dir/b"), "NEW b b");
            assert_eq!(files.reported(&after), map([("dir/b", "NEW b b")]));
        } else {
            // As after an `rm`: only who has it open still has it.
            assert_eq!(files.read_open(kernel.open).unwrap(), "NEW b");
            assert!(!files.is_there(files.find("dir"), "b"));
            assert!(after.entries.is_empty(), "{after:?}");
        }
    }
}

/// The kernel throws away what jjfsd does not take, and says so only to the
/// program. The checkout must not go on as if there had been nothing.
#[test]
fn a_checkout_fails_and_names_the_file_if_a_store_is_refused() {
    for root in [0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let root = trees(&files)[root].clone();
        let kernel = Mapped::new(&files, "dir/b", &[Some("NEW b"), None, None]);
        files.overlay.classifier().fail_index_appends(1, false);
        let failed = kernel.checkout(&root, None).unwrap_err();
        assert!(matches!(failed, ControlFailure::Internal(_)), "{failed:?}");
        assert!(format!("{failed:?}").contains("dir/b"), "{failed:?}");
        let answers = kernel.answers();
        assert!(matches!(answers[..], [Err(_)]), "{answers:?}");
        assert_eq!(files.content("a"), "old a");
        assert_eq!(files.content("dir/b"), "old b");
        // The next one finds nothing stored.
        kernel.checkout(&root, None).unwrap();
        assert_eq!(files.content("a"), "other a");
    }
}

#[test]
fn a_checkout_fails_and_names_the_file_if_the_kernel_does_not_write_back() {
    for gone in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let open = files.open("dir/b");
        files.read_open(open).unwrap();
        let here = limit::stream_goes_late();
        let waits = Waits {
            reads_may_take: if gone { SOON * 10 } else { SOON / 100 },
            is_awaited: &|| !gone && here(),
        };
        let kernel = Kernel::late(if gone { 1 } else { usize::MAX });
        let ws = &files.f.workspace;
        let failed = ws.checkout(&trees(&files)[0], None, &[], &kernel, &waits);
        let failed = format!("{:?}", failed.unwrap_err());
        assert!(failed.contains("dir/b"), "{failed}");
        assert_eq!(files.content("a"), "old a");
        assert_eq!(files.content("dir/b"), "old b");
    }
}

/// The kernel is asked to write back only once jjfsd can take it.
#[test]
fn a_checkout_that_cannot_fetch_what_a_store_needs_changes_nothing() {
    for old in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let kernel = Mapped::new(&files, "dir/b", &[None, None]);
        if old {
            no_content(&files, "dir/b");
        } else {
            let gone = Arc::downgrade(&files);
            at_point(&files, "checkout:written-back", move || {
                no_content(&gone.upgrade().unwrap(), "dir/b");
            });
        }
        let root = trees(&files)[0].clone();
        let failed = kernel.checkout(&root, None).unwrap_err();
        assert!(format!("{failed:?}").contains("dir/b"), "{failed:?}");
        let asked = kernel.kernel.told().len();
        assert_eq!(asked > 0, !old);
        files.cas().clear_error(Rpc::ReadFile);
        assert_eq!(files.content("a"), "old a");
        // The failure stands for a second, or until the file is closed.
        let (ino, fh) = kernel.open;
        files.f.workspace.release(&files.f.op, ino, fh).unwrap();
        files.checkout(&root, None).unwrap();
        assert_eq!(files.content("dir/b"), "other b");
    }
}

/// Nothing can be stored in these, so nothing is fetched and nothing asked for
/// before the checkout: the only flush is the one after it.
#[test]
fn a_file_that_no_mapping_can_have_changed_costs_a_checkout_nothing() {
    for case in ["closed", "never read", "only to read", "committed as it is"] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let mut root = trees(&files)[0].clone();
        let mut keep = None;
        match case {
            "closed" => {
                files.content("dir/b");
            }
            "never read" => {
                files.open("dir/b");
            }
            "only to read" => {
                let ino = files.find("dir/b");
                let flags = OpenFlags::new(libc::O_RDONLY);
                let opened = files.f.workspace.open(&files.f.op, ino, flags);
                files.read_open((ino, opened.unwrap().fh)).unwrap();
            }
            _ => {
                files.write_open(files.open("dir/b"), "NEW").unwrap();
                keep = Some(files.snapshot().unwrap().snapshot_gen);
                root = files.tree(&[("a", "other a")], &[("b", "NEW b")]);
            }
        }
        let reads = files.cas().calls().read_file;
        let kernel = Kernel::default();
        files.checkout_with(&root, keep, &[], &kernel).unwrap();
        let told = kernel.told();
        let flushes = told.iter().filter(|told| *told == "flush").count();
        assert_eq!(flushes, 1, "{case}: {told:?}");
        assert_eq!(files.cas().calls().read_file, reads, "{case}");
    }
}

/// jjfsd is killed when the kernel has written back and nothing is published.
#[test]
fn what_was_written_back_is_there_after_a_kill() {
    let (dir, copy) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let files = Arc::new(Files::start(dir.path()));
    let kernel = Mapped::new(&files, "dir/b", &[Some("NEW b")]);
    let (from, to) = (dir.path().to_owned(), copy.path().to_owned());
    at_point(&files, "checkout:written-back", move || {
        copy_dir(&from, &to);
    });
    let root = trees(&files)[0].clone();
    kernel.checkout(&root, None).unwrap_err();
    let killed = Files::start(copy.path());
    assert_eq!(killed.content("dir/b"), "NEW b");
    assert_eq!(killed.content("a"), "old a");
    let after = killed.snapshot().unwrap();
    assert_eq!(killed.reported(&after), map([("dir/b", "NEW b")]));
}

/// The stop has counted what is left by the time nothing may be published.
#[test]
fn a_stop_during_the_write_back_ends_the_checkout_and_keeps_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let generation = files.snapshot().unwrap().snapshot_gen;
    let kernel = Mapped::new(&files, "dir/b", &[Some("NEW b")]);
    let overlay = files.overlay.clone();
    at_point(&files, "checkout:written-back", move || {
        assert_eq!(overlay.close_checkouts(), CheckoutPhase::Reading);
    });
    let root = trees(&files)[0].clone();
    kernel.checkout(&root, Some(generation)).unwrap_err();
    assert_eq!(files.content("a"), "old a");
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("dir/b", "NEW b")]));
}

/// The copy is made for a checkout that then fails, and nothing was written.
#[test]
fn a_copy_for_a_write_back_changes_no_time() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    files.write("dir/b", 0, b"ONE");
    let shown = |files: &Files| {
        let ws = &files.f.workspace;
        let answer = ws.getattr(&files.f.op, files.find("dir/b"));
        answer.wait().unwrap().attr.mtime
    };
    let before = shown(&files);
    let generation = files.snapshot().unwrap().snapshot_gen;
    let kernel = Mapped::new(&files, "dir/b", &[None]);
    let data = dir.path().join("overlay/data");
    let bytes = std::fs::read_dir(data).unwrap().next().unwrap().unwrap();
    let held = dir.path().join("held");
    std::fs::hard_link(bytes.path(), &held).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let (overlay, path) = (files.overlay.clone(), held.clone());
    at_point(&files, "checkout:write-back", move || {
        let held = std::fs::metadata(&path).unwrap();
        assert_eq!(std::os::unix::fs::MetadataExt::nlink(&held), 1);
        overlay.close_checkouts();
    });
    let root = trees(&files)[0].clone();
    kernel.checkout(&root, Some(generation)).unwrap_err();
    assert_eq!(shown(&files), before);
    files.overlay.set_test_hook(None);
    drop((kernel, files));
    assert_eq!(shown(&Files::start(dir.path())), before);
}

/// A write to bytes that a snapshot still holds makes a copy first. There must
/// be room for that before the kernel writes back.
#[test]
fn bytes_that_a_snapshot_holds_are_copied_before_the_write_back() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    files.write("dir/b", 0, b"ONE");
    let generation = files.snapshot().unwrap().snapshot_gen;
    let kernel = Mapped::new(&files, "dir/b", &[None, None]);
    let data = dir.path().join("overlay/data");
    let bytes = std::fs::read_dir(data).unwrap().next().unwrap().unwrap();
    let held = dir.path().join("held");
    std::fs::hard_link(bytes.path(), &held).unwrap();
    let links = Arc::new(AtomicUsize::new(0));
    let (seen, path) = (links.clone(), held.clone());
    at_point(&files, "checkout:write-back", move || {
        let held = std::fs::metadata(&path).unwrap();
        let links = std::os::unix::fs::MetadataExt::nlink(&held);
        seen.store(links as usize, Ordering::SeqCst);
    });
    kernel
        .checkout(&trees(&files)[0], Some(generation))
        .unwrap();
    assert_eq!(links.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(&held).unwrap(), b"ONE b");
}

/// The kernel would throw a store away that finds no room for its record, so it
/// must not write back then. Some file systems set no room aside.
#[test]
fn a_full_disk_without_a_reservation_refuses_before_the_write_back() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let generation = files.snapshot().unwrap().snapshot_gen;
    let kernel = Mapped::new(&files, "dir/b", &[Some("STORE")]);
    let begun = Arc::new(AtomicBool::new(false));
    let seen = begun.clone();
    at_point(&files, "checkout:write-back", move || {
        seen.store(true, Ordering::SeqCst);
    });
    files.overlay.classifier().set_no_index_room_aside();
    files.overlay.fail_index_appends_after(0, usize::MAX);
    let root = trees(&files)[0].clone();
    kernel.checkout(&root, Some(generation)).unwrap_err();
    assert!(!begun.load(Ordering::SeqCst), "the kernel wrote back");
    // It still has the store, and there is room again.
    files.overlay.fail_index_appends_after(0, 0);
    kernel.checkout(&root, Some(generation)).unwrap();
    assert_eq!(files.content("dir/b"), "STORE");
}

/// The copy that the kernel can write to is no change yet. What it writes to a
/// rule file is one, and the rules are asked again.
#[test]
fn a_rule_file_counts_as_changed_only_once_something_is_stored() {
    for store in [None, Some("*.p")] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start_with_rules(dir.path(), "*.o\n"));
        files.create("", "x.o", b"x");
        let generation = files.snapshot().unwrap().snapshot_gen;
        let overlay = files.overlay.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let noted = seen.clone();
        files.overlay.set_test_hook(Some(Arc::new(move |point| {
            if ["checkout:write-back", "checkout:written-back"].contains(&point) {
                let rules = overlay.classifier().reclassify_pending();
                let changed = overlay.current_generation() > generation;
                noted.lock().unwrap().push((rules, changed));
            }
        })));
        let kernel = Mapped::new(&files, ".gitignore", &[store]);
        let root = files.tree(&[(".gitignore", "*.q\n*.o\n"), ("a", "old a")], &[]);
        kernel.checkout(&root, Some(generation)).unwrap();
        files.overlay.set_test_hook(None);
        let stored = store.is_some();
        assert_eq!(*seen.lock().unwrap(), [(false, false), (stored, stored)]);
        let after = files.snapshot().unwrap();
        let expected = match store {
            None => map([]),
            Some(_) => map([(".gitignore", "*.p\n"), ("x.o", "x")]),
        };
        assert_eq!(files.reported(&after), expected, "{store:?}");
    }
}
