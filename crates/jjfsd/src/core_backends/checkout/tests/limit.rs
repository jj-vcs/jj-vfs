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

//! Requests that wait for content that a checkout replaces: how long they hold
//! it up, what they get, and what jj-daemon hears.

use std::time::Instant;

use super::*;
use crate::overlay::CheckoutPhase;

/// A kernel that is done once the requests in the way have ended.
struct Behind<T> {
    kernel: Kernel,
    /// What happens first in a flush.
    first: Box<dyn Fn() + Send + Sync>,
    request: Mutex<mpsc::Receiver<T>>,
    got: Mutex<Option<T>>,
}

impl<T> Behind<T> {
    fn new(request: mpsc::Receiver<T>, first: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            kernel: Kernel::default(),
            first: Box::new(first),
            request: request.into(),
            got: Mutex::new(None),
        }
    }

    fn got(self) -> (T, usize) {
        let flushes = self.kernel.told();
        let flushes = flushes.iter().filter(|told| *told == "flush").count();
        (self.got.into_inner().unwrap().unwrap(), flushes)
    }
}

impl<T: Send> KernelCaches for Behind<T> {
    fn entry(&self, parent: InodeId, name: &OsStr) {
        self.kernel.entry(parent, name);
    }

    fn lookups(&self, parent: InodeId) {
        self.kernel.lookups(parent);
    }

    fn refused(&self) -> Option<InodeId> {
        self.kernel.refused()
    }

    fn attributes(&self, ino: InodeId) {
        self.kernel.attributes(ino);
    }

    fn inode(&self, ino: InodeId) {
        self.kernel.inode(ino);
    }

    fn flush(&self, limit: Duration) -> VfsResult<()> {
        self.kernel.flush(limit)?;
        (self.first)();
        let mut got = self.got.lock().unwrap();
        if got.is_none() {
            let ended = self.request.lock().unwrap().recv_timeout(limit);
            *got = Some(ended.map_err(|_late| {
                VfsError::new(VfsErrorKind::DeadlineExceeded, "a request is in the way")
            })?);
        }
        Ok(())
    }
}

/// The stream goes after a while, so that a checkout that is stuck fails a test
/// instead of hanging it.
fn stream_goes_late() -> impl Fn() -> bool {
    let start = Instant::now();
    move || start.elapsed() < SOON
}

/// jj-daemon answers in time: a read gets the new content, and a write lands on
/// it and is kept. The checkout does not wait any longer.
#[test]
fn a_request_that_ends_before_the_limit_is_answered() {
    for write in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let files = Arc::new(Files::start(dir.path()));
        let open = files.open("a");
        let (hold, ended) = waiting(&files, move |files| {
            if write {
                files.write_open(open, "KEPT").map(|_| "KEPTr".to_owned())
            } else {
                files.read_open(open)
            }
        });
        let root = files.tree(&[("a", "other")], &[]);
        let hold = Mutex::new(Some(hold));
        let kernel = Behind::new(ended, move || drop(hold.lock().unwrap().take()));
        let asked = Instant::now();
        let ws = &files.f.workspace;
        let waits = Waits {
            reads_may_take: SOON,
            is_awaited: &stream_goes_late(),
        };
        ws.checkout(&root, None, &[], &kernel, &waits).unwrap();
        assert!(asked.elapsed() < SOON / 2);
        let (answer, flushes) = kernel.got();
        let expected = if write { "KEPTr" } else { "other" };
        assert_eq!(answer.unwrap(), expected);
        assert_eq!(flushes, 1);
        // No error stands.
        assert_eq!(files.read_open(open).unwrap(), expected);
        let after = files.reported(&files.snapshot().unwrap());
        let changed = if write {
            map([("a", "KEPTr")])
        } else {
            map([])
        };
        assert_eq!(after, changed);
    }
}

/// Reported as done while the checkout waits, so it is in the next snapshot.
#[test]
fn a_write_to_another_file_while_a_checkout_waits_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    files.content("dir/b");
    let open = files.open("a");
    let (_hold, ended) = waiting(&files, move |files| files.read_open(open));
    let root = files.tree(&[("a", "other")], &[("b", "other b")]);
    let (writer, done) = (Arc::downgrade(&files), AtomicBool::new(false));
    let kernel = Behind::new(ended, move || {
        if !done.swap(true, Ordering::SeqCst) {
            writer.upgrade().unwrap().write("dir/b", 0, b"KEPT!");
        }
    });
    let ws = &files.f.workspace;
    let waits = Waits {
        reads_may_take: Duration::from_millis(200),
        is_awaited: &stream_goes_late(),
    };
    ws.checkout(&root, None, &[], &kernel, &waits).unwrap();
    let (read, flushes) = kernel.got();
    assert_eq!(read.unwrap_err().errno(), libc::EIO);
    assert_eq!(flushes, 2);
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), map([("dir/b", "KEPT! b")]));
}

/// jj-daemon hangs up, or is killed, long before the limit. The new stream has
/// to wait for this checkout, so it must not take that long.
#[test]
fn a_checkout_ends_with_its_stream_also_before_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let open = files.open("a");
    let (_hold, _ended) = waiting(&files, move |files| files.read_open(open));
    let root = files.tree(&[("a", "other")], &[]);
    let (workspace, overlay) = (files.f.workspace.clone(), files.overlay.clone());
    let (kernel, flushes) = Kernel::never_done();
    let control = WorkspaceControl::new(workspace, overlay, Box::new(kernel));
    let control = Arc::new(control.with_reads_that_take(SOON));
    control.answers_are_awaited(true);
    let (sender, ended) = mpsc::channel();
    let (asked, to) = (control.clone(), root.clone());
    std::thread::spawn(move || sender.send(asked.checkout(&to, None)));
    // The second flush: the first, which failed, did not end it.
    for _ in 0..2 {
        flushes.recv_timeout(SOON).unwrap();
    }
    ended.try_recv().unwrap_err();
    control.answers_are_awaited(false);
    ended.recv_timeout(SOON / 4).unwrap().unwrap();
    assert_eq!(files.snapshot().unwrap().base_root_tree_id, root);
}

/// The tree is the new one by then, so a stop has only the answer to wait for.
#[test]
fn a_stop_does_not_wait_for_a_checkout_that_waits_for_the_kernel() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    files.write("dir/b", 0, b"NEW");
    let generation = files.snapshot().unwrap().snapshot_gen;
    files.write("dir/b", 0, b"TWO");
    let root = files.tree(&[("a", "other")], &[("b", "NEW b")]);
    let (workspace, overlay) = (files.f.workspace.clone(), files.overlay.clone());
    let (kernel, flushes) = Kernel::never_done();
    let control = WorkspaceControl::new(workspace, overlay, Box::new(kernel));
    let control = Arc::new(control.with_reads_that_take(Duration::from_millis(20)));
    control.answers_are_awaited(true);
    let (sender, ended) = mpsc::channel();
    let (asked, to) = (control.clone(), root.clone());
    std::thread::spawn(move || sender.send(asked.checkout(&to, Some(generation))));
    // The second flush: the first, which failed, did not end it.
    for _ in 0..2 {
        flushes.recv_timeout(SOON).unwrap();
    }
    ended.try_recv().unwrap_err();
    assert_eq!(files.overlay.close_checkouts(), CheckoutPhase::Retired);
    assert!(control.has_dirty_entries());
    let last = control.snapshot().unwrap();
    assert_eq!(files.reported(&last), map([("dir/b", "TWO b")]));
    assert_eq!(last.base_root_tree_id, root);
    control.answers_are_awaited(false);
    ended.recv_timeout(SOON).unwrap().unwrap();
}

/// It still has the old content then, so the checkout is not done.
#[test]
fn what_the_kernel_refuses_is_told_again_until_it_takes_it() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let (a, b) = (files.find("a"), files.find("dir/b"));
    let root = files.tree(&[("a", "other")], &[("b", "other b")]);
    let kernel = Kernel::refusing(a, 3);
    let ws = &files.f.workspace;
    let waits = Waits {
        reads_may_take: SOON,
        is_awaited: &stream_goes_late(),
    };
    ws.checkout(&root, None, &[], &kernel, &waits).unwrap();
    let told = kernel.told();
    let rounds: Vec<_> = told.split(|told| told == "flush").collect();
    // One after each refusal, and the last flush has nothing after it.
    assert_eq!(rounds.len(), 5, "{told:?}");
    for round in &rounds[..4] {
        for ino in [a, b] {
            assert!(round.contains(&format!("inode {ino}")), "{told:?}");
        }
    }
}

/// The pauses add up to 0.63 s, and the next one alone takes 0.64 s.
#[test]
fn a_pause_after_a_refusal_ends_with_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let kernel = Kernel::refusing(files.find("a"), usize::MAX);
    let start = Instant::now();
    let limit = Duration::from_millis(700);
    let record = || kernel.inode(files.find("a"));
    let late = super::super::holds_up(&kernel, &NO_LIMIT, Some(limit), &record);
    assert!(late.is_some());
    let took = start.elapsed();
    assert!(
        (limit..Duration::from_millis(1250)).contains(&took),
        "{took:?}"
    );
}

/// The log says which file it is.
#[test]
fn a_checkout_is_not_done_while_the_kernel_refuses_and_ends_with_its_stream() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let b = files.find("dir/b");
    let root = files.tree(&[("a", "old a")], &[("b", "other b")]);
    let kernel = Kernel::refusing(b, usize::MAX);
    let ws = &files.f.workspace;
    let log = tempfile::NamedTempFile::new().unwrap();
    let logged = || std::fs::read_to_string(log.path()).unwrap();
    let warned = || logged().contains("the kernel still has old content");
    let late = stream_goes_late();
    let waits = Waits {
        reads_may_take: Duration::from_millis(20),
        is_awaited: &|| late() && !warned(),
    };
    let subscriber = tracing_subscriber::fmt().with_writer(log.reopen().unwrap());
    let start = Instant::now();
    crate::telemetry::with_test_subscriber(subscriber.finish(), || {
        ws.checkout(&root, None, &[], &kernel, &waits).unwrap();
    });
    assert!(start.elapsed() < SOON, "it did not warn");
    assert!(logged().contains("dir/b"), "{}", logged());
}

/// A lookup that runs may bring the old attributes. The kernel has no inode
/// before it ends that it could be told of.
#[test]
fn the_lookups_in_a_directory_end_before_a_change_in_it_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    let (b, sub) = (files.find("dir/b"), files.find("dir"));
    let root = files.tree(&[("a", "old a")], &[("b", "other b")]);
    let kernel = Kernel::default();
    files.checkout_with(&root, None, &[], &kernel).unwrap();
    let told = kernel.told();
    let at = |what: String| told.iter().position(|told| *told == what);
    let (lookups, inode) = (at(format!("lookups {sub}")), at(format!("inode {b}")));
    assert!(lookups.is_some() && lookups < inode, "{told:?}");
}
