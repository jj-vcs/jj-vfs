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

//! What goes on while the kernel forgets what it had: other requests, and the
//! next snapshot and checkout.

use super::links::SPLIT;
use super::links::linked;
use super::*;

/// The kernel, which serves programs while it forgets.
struct Serving {
    kernel: Kernel,
    files: Arc<Files>,
    flushes: AtomicUsize,
}

impl Serving {
    fn new(files: &Arc<Files>) -> Self {
        Self {
            kernel: Kernel::default(),
            files: files.clone(),
            flushes: AtomicUsize::new(0),
        }
    }
}

impl KernelCaches for Serving {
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
    }

    fn refused(&self) -> Option<InodeId> {
        self.kernel.refused()
    }

    fn flush(&self, limit: Duration) -> VfsResult<()> {
        let n = self.flushes.fetch_add(1, Ordering::SeqCst);
        let (sender, served) = mpsc::channel();
        let files = self.files.clone();
        // Not on this thread: one that holds a lock may be let in again.
        std::thread::spawn(move || {
            let name = format!("during-{n}");
            files.create("dir", &name, b"made");
            files.write(&format!("dir/{name}"), 0, b"MADE");
            files.write("dir/b", 0, b"NEW");
            assert_eq!(files.content("dir/b"), "NEW b");
            files.content("a");
            sender.send(()).unwrap();
        });
        // An invalidation waits for the requests in its way, and so for good
        // for one that waits for a lock of this thread.
        served
            .recv_timeout(SOON)
            .expect("no request is served while the kernel forgets");
        self.kernel.flush(limit)
    }
}

/// Both the flush before the new tree is there, for the file that a program may
/// have mapped, and the one after it.
#[test]
fn a_checkout_holds_no_lock_while_the_kernel_forgets() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let generation = files.snapshot().unwrap().snapshot_gen;
    files.read_open(files.open("a")).unwrap();
    let kernel = Serving::new(&files);
    let root = files.tree(&[("a", "other a")], &[("b", "old b"), ("c", "c")]);
    let ws = &files.f.workspace;
    ws.checkout(&root, Some(generation), &[], &kernel, &NO_LIMIT)
        .unwrap();
    assert_eq!(kernel.flushes.load(Ordering::SeqCst), 2);
    assert_eq!(files.content("a"), "other a");
    let after = files.snapshot().unwrap();
    let written = [
        ("dir/b", "NEW b"),
        ("dir/during-0", "MADE"),
        ("dir/during-1", "MADE"),
    ];
    assert_eq!(files.reported(&after), map(written));
}

#[test]
fn a_snapshot_that_splits_a_link_holds_no_lock_while_the_kernel_forgets() {
    let dir = tempfile::tempdir().unwrap();
    let files = linked(dir.path());
    let kernel = Serving::new(&files);
    let (workspace, overlay) = (files.f.workspace.clone(), files.overlay.clone());
    let control = WorkspaceControl::new(workspace, overlay, Box::new(kernel));
    let taken = control.snapshot().unwrap();
    // Without what was written since it was taken.
    assert_eq!(files.reported(&taken), map(SPLIT));
    let after = files.reported(&control.snapshot().unwrap());
    assert_eq!(after["dir/b"], "NEW b");
    assert_eq!(after["dir/during-0"], "MADE");
}

/// jj-daemon gives up a checkout that waits for the kernel, and its next stream
/// asks for more.
#[test]
fn a_snapshot_and_a_checkout_may_follow_one_that_waits_for_the_kernel() {
    let dir = tempfile::tempdir().unwrap();
    let files = Arc::new(Files::start(dir.path()));
    let a = files.find("a");
    let [second, third] = ["second", "third"].map(|a| files.tree(&[("a", a)], &[("b", "old b")]));
    let (kernel, flushes) = Kernel::never_done();
    let kernel = Arc::new(kernel);
    let (workspace, overlay) = (files.f.workspace.clone(), files.overlay.clone());
    let control = WorkspaceControl::new(workspace, overlay, Box::new(kernel.clone()));
    let control = Arc::new(control.with_reads_that_take(Duration::from_millis(20)));
    control.answers_are_awaited(true);
    let ask = |root: &TreeId| {
        let (sender, ended) = mpsc::channel();
        let (control, root) = (control.clone(), root.clone());
        std::thread::spawn(move || sender.send(control.checkout(&root, None)));
        ended
    };
    let first = ask(&second);
    flushes.recv_timeout(SOON).unwrap();
    assert_eq!(control.snapshot().unwrap().base_root_tree_id, second);
    let next = ask(&third);
    first.try_recv().unwrap_err();
    kernel.late.store(0, Ordering::SeqCst);
    first.recv_timeout(SOON).unwrap().unwrap();
    next.recv_timeout(SOON).unwrap().unwrap();
    assert_eq!(files.content("a"), "third");
    assert_eq!(control.snapshot().unwrap().base_root_tree_id, third);
    // Each has told of the file that it changed, and flushed after that.
    let told = kernel.told();
    let last = told.iter().rposition(|told| *told == format!("inode {a}"));
    assert!(
        last < told.iter().rposition(|told| told == "flush"),
        "{told:?}"
    );
}
