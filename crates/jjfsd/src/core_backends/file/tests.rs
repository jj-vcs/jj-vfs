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

use std::io::Write as _;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;

use super::super::test_support::*;
use super::super::workspace::HUGE_MIN_BYTES;
use super::super::workspace::HUGE_READS;
use super::super::workspace::LARGE_READS;
use super::super::workspace::SMALL_READS;
use super::super::*;
use super::*;
use crate::content::FAILURE_HOLD;
use crate::content::WINDOW_BYTES;
use crate::fake_cas::Rpc;

mod descriptor;
mod ranges;

const WINDOW: usize = WINDOW_BYTES as usize;
const HANDOFF_MIN: usize = HANDOFF_MIN_BYTES as usize;
const PAST_FAILURE_HOLD: Duration = FAILURE_HOLD.saturating_add(Duration::from_millis(100));

/// Bytes that differ from one window to the next.
fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// A descriptor as jj-daemon hands it over.
fn cached(content: &[u8]) -> std::fs::File {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(content).unwrap();
    std::fs::File::open(file.path()).unwrap()
}

/// One open file.
#[derive(Clone)]
struct Open {
    f: Arc<Fixture>,
    ino: InodeId,
    fh: FileHandle,
}

impl Open {
    fn new(content: &[u8]) -> Self {
        let f = Arc::new(fixture());
        let ino = f.add_file(f.tree_file("f", content, true));
        Self::again(&f, ino)
    }

    /// One more handle.
    fn again(f: &Arc<Fixture>, ino: InodeId) -> Self {
        let flags = OpenFlags::new(libc::O_RDONLY);
        let fh = f.workspace.open(&f.op, ino, flags).unwrap().fh;
        Self {
            f: f.clone(),
            ino,
            fh,
        }
    }

    fn start(&self, offset: usize, len: usize) -> Reply<Vec<u8>> {
        let (ws, op) = (&self.f.workspace, &self.f.op);
        ws.read(op, self.ino, self.fh, offset as u64, len as u32)
    }

    fn read(&self, offset: usize, len: usize) -> VfsResult<Vec<u8>> {
        match self.start(offset, len) {
            Reply::Ready(result) => result,
            Reply::Pending(pending) => pending.run(),
        }
    }

    fn release(&self) -> VfsResult<()> {
        self.f.workspace.release(&self.f.op, self.ino, self.fh)
    }

    fn state(&self) -> Arc<FileState> {
        self.f.states.file(self.ino).unwrap()
    }

    /// `(open_content, read_file)` calls so far.
    fn calls(&self) -> (u64, u64) {
        let calls = self.f.daemon.fake.calls();
        (calls.open_content, calls.read_file)
    }

    /// Runs `hook` in the next fetch only, after jj-daemon has its answer.
    fn once_meanwhile(&self, hook: impl Fn() + Send + Sync + 'static) {
        let first = AtomicBool::new(true);
        self.f.daemon.meanwhile(move || {
            if first.swap(false, Ordering::SeqCst) {
                hook();
            }
        });
    }

    /// Whether the file holds neither a window, nor a descriptor, nor pieces.
    fn holds_nothing(&self) -> bool {
        let state = self.state();
        let inner = state.lock().unwrap();
        self.f.slots.set_max(1);
        let free = self.f.slots.take().is_some();
        self.f.slots.set_max(4);
        inner.pieces().next().is_none() && matches!(*inner.content, Content::Unasked) && free
    }
}

#[test]
fn a_read_that_crosses_windows_is_never_short() {
    let content = pattern(2 * WINDOW + 1000);
    let file = Open::new(&content);
    let mut at = WINDOW - 100;
    assert_eq!(file.read(at, 300).unwrap(), content[at..at + 300]);
    // From the start on in odd pieces, to the last byte.
    at = 0;
    let piece = 1_000_003;
    while at < content.len() {
        let read = file.read(at, piece).unwrap();
        assert_eq!(read.len(), piece.min(content.len() - at), "at {at}");
        assert!(read == content[at..at + read.len()], "at {at}");
        at += read.len();
    }
    assert_eq!(file.read(at, 1).unwrap(), b"");
    // An exact range for each of the two jumps, and three windows. The window
    // that a crossing read ends in serves the next one.
    assert_eq!(file.calls(), (0, 5));
    // Every window at once.
    assert!(file.read(0, content.len() + 5).unwrap() == content);
}

/// The bytes of the first window are here, but fewer than were asked for look
/// like the end of the file.
#[test]
fn a_read_whose_second_window_fails_fails_whole_and_keeps_the_first() {
    let content = pattern(2 * WINDOW);
    let file = Open::new(&content);
    assert_eq!(file.read(0, 10).unwrap(), content[..10]);
    let before = file.calls();
    let fake = &file.f.daemon.fake;
    fake.inject_error(Rpc::ReadFile, VfsError::eio("jj-server sent nothing"));
    let across = file.read(WINDOW - 100, 300);
    assert_eq!(across.unwrap_err().errno(), libc::EIO);
    assert_eq!(file.calls(), (before.0, before.1 + 1));
    let first = ready(file.start(WINDOW - 100, 100)).unwrap();
    assert!(first == content[WINDOW - 100..WINDOW]);

    fake.clear_error(Rpc::ReadFile);
    std::thread::sleep(PAST_FAILURE_HOLD);
    let across = file.read(WINDOW - 100, 300).unwrap();
    assert!(across == content[WINDOW - 100..WINDOW + 200]);
}

#[test]
fn a_window_serves_the_next_reads_at_once() {
    let content = pattern(1000);
    let file = Open::new(&content);
    let read = pending(file.start(10, 20));
    assert_eq!(file.calls(), (0, 0));
    assert_eq!(read.run().unwrap(), content[10..30]);
    for (offset, len) in [(30, 100), (0, 1000), (990, 100), (5, 1)] {
        let end = 1000.min(offset + len);
        assert_eq!(
            ready(file.start(offset, len)).unwrap(),
            content[offset..end]
        );
    }
    for offset in [1000, 1001, i64::MAX as usize] {
        assert_eq!(ready(file.start(offset, 10)).unwrap(), b"");
    }
    let past_the_largest = ready(file.start(i64::MAX as usize + 1, 10));
    assert_eq!(past_the_largest.unwrap_err().errno(), libc::EINVAL);
    assert_eq!(file.calls(), (0, 1));
    assert_eq!(file.f.daemon.fake.read_ranges(), [(0, Some(1001))]);
    assert_eq!(file.f.daemon.fake.read_sizes(), [Some(1000)]);
}

#[test]
fn a_read_of_a_file_of_unknown_size_needs_no_getattr() {
    let f = Arc::new(fixture());
    let ino = f.add_file(f.tree_file("f", b"hello", false));
    let file = Open::again(&f, ino);
    assert_eq!(file.read(1, 100).unwrap(), b"ello");
    assert_eq!((f.daemon.fake.calls().stat_file, file.calls()), (1, (0, 1)));
}

#[test]
fn a_read_that_is_given_up_leaves_nothing() {
    let file = Open::new(&pattern(1000));
    drop(pending(file.start(0, 10)));
    assert_eq!(file.calls(), (0, 0));
    assert!(file.holds_nothing());
    assert_eq!(file.read(0, 10).unwrap(), pattern(10));
}

/// The exact range of a jump belongs to its request.
#[test]
fn a_jump_keeps_nothing_after_its_request() {
    let content = pattern(2 * WINDOW);
    let file = Open::new(&content);
    assert_eq!(file.read(5000, 10).unwrap(), content[5000..5010]);
    assert_eq!(file.f.daemon.fake.read_ranges(), [(5000, Some(10))]);
    assert!(file.state().lock().unwrap().pieces().next().is_none());
}

#[test]
fn a_handle_serves_its_own_inode_only() {
    let one = Open::new(b"one");
    let f = &one.f;
    let two = Open::again(f, f.add_file(f.tree_file("two", b"two", true)));
    let mixed = Open {
        fh: two.fh,
        ..one.clone()
    };
    let unknown = Open {
        fh: FileHandle::new(999),
        ..one.clone()
    };
    for wrong in [&mixed, &unknown] {
        assert_eq!(ready(wrong.start(0, 3)).unwrap_err().errno(), libc::EBADF);
        assert_eq!(wrong.release().unwrap_err().errno(), libc::EBADF);
    }
    assert_eq!(two.read(0, 3).unwrap(), b"two");
    two.release().unwrap();
    assert_eq!(ready(two.start(0, 3)).unwrap_err().errno(), libc::EBADF);
    assert_eq!(two.release().unwrap_err().errno(), libc::EBADF);
    assert_eq!(one.read(0, 3).unwrap(), b"one");
}

/// Content is kept until the last of two handles closes, whichever it is.
#[test]
fn closing_one_of_two_handles_keeps_the_content() {
    for len in [1000, HANDOFF_MIN + 1] {
        for first_closed in [0, 1] {
            let content = pattern(len);
            let file = Open::new(&content);
            file.f
                .daemon
                .fake
                .serve_content(Box::new(|c| Some(cached(c))));
            let handles = [file.clone(), Open::again(&file.f, file.ino)];
            assert_eq!(handles[0].read(0, 10).unwrap(), content[..10]);
            handles[first_closed].release().unwrap();
            let left = &handles[1 - first_closed];
            assert_eq!(ready(left.start(20, 10)).unwrap(), content[20..30]);
            assert!(!left.holds_nothing());
            left.release().unwrap();
            assert!(left.holds_nothing());
            // Opened again, it fetches again.
            drop(pending(Open::again(&file.f, file.ino).start(0, 10)));
        }
    }
}

#[test]
fn a_release_during_the_fetch_keeps_nothing() {
    for len in [1000, HANDOFF_MIN + 1] {
        let file = Open::new(&pattern(len));
        file.f
            .daemon
            .fake
            .serve_content(Box::new(|c| Some(cached(c))));
        let closing = file.clone();
        file.once_meanwhile(move || closing.release().unwrap());
        let read = pending(file.start(0, 10));
        assert_eq!(read.run().unwrap_err().errno(), libc::EBADF);
        file.f.daemon.nothing_meanwhile();
        assert!(file.holds_nothing());
    }
}

#[test]
fn a_large_file_reads_from_the_descriptor() {
    let content = pattern(2 * HANDOFF_MIN + 12345);
    let file = Open::new(&content);
    file.f
        .daemon
        .fake
        .serve_content(Box::new(|c| Some(cached(c))));
    assert_eq!(pending(file.start(0, 10)).run().unwrap(), content[..10]);
    assert!(ready(file.start(0, content.len() + 1)).unwrap() == content);
    assert_eq!(
        ready(file.start(700_000, 10)).unwrap(),
        content[700_000..700_010]
    );
    assert_eq!(ready(file.start(content.len(), 10)).unwrap(), b"");
    // Nor does a read that was planned before the descriptor came.
    let plan = file.state().plan_read(0, 10).unwrap();
    assert!(matches!(plan, ReadPlan::Local(_)));
    assert_eq!(file.calls(), (1, 0));
}

#[test]
fn a_file_at_the_threshold_or_without_a_slot_reads_ranges() {
    for (len, slots) in [(HANDOFF_MIN, 4), (HANDOFF_MIN + 1, 0)] {
        let content = pattern(len);
        let file = Open::new(&content);
        file.f
            .daemon
            .fake
            .serve_content(Box::new(|c| Some(cached(c))));
        file.f.slots.set_max(slots);
        assert_eq!(file.read(0, 10).unwrap(), content[..10]);
        assert_eq!(file.calls(), (0, 1));
    }
}

/// Asked once per open, and the slot goes back.
#[test]
fn an_unusable_descriptor_falls_back_to_ranges() {
    let content = pattern(WINDOW + 4096);
    let file = Open::new(&content);
    file.f
        .daemon
        .fake
        .serve_content(Box::new(|c| Some(cached(&c[1..]))));
    assert_eq!(file.read(0, 10).unwrap(), content[..10]);
    let at = WINDOW + 5;
    assert_eq!(file.read(at, 10).unwrap(), content[at..at + 10]);
    assert_eq!(file.calls(), (1, 2));
    file.f.slots.set_max(1);
    assert!(file.f.slots.take().is_some());
    file.release().unwrap();
    Open::again(&file.f, file.ino).read(0, 10).unwrap();
    assert_eq!(file.calls(), (2, 3));
}

#[test]
fn a_file_shortened_behind_the_descriptor_fails_once_then_reads_ranges() {
    let content = pattern(HANDOFF_MIN + 4096);
    let copy = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(copy.path(), &content).unwrap();
    let path = copy.path().to_owned();
    let file = Open::new(&content);
    let serve = move |_: &[u8]| Some(std::fs::File::open(&path).unwrap());
    file.f.daemon.fake.serve_content(Box::new(serve));
    assert_eq!(file.read(0, 10).unwrap(), content[..10]);
    copy.as_file().set_len(HANDOFF_MIN as u64).unwrap();
    let error = ready(file.start(HANDOFF_MIN, 4096)).unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    assert_eq!(
        file.read(HANDOFF_MIN, 4096).unwrap(),
        content[HANDOFF_MIN..]
    );
    assert_eq!(file.calls(), (1, 1));
}

/// The kernel's retry fails at once with the same error. After the hold the
/// file asks again.
#[test]
fn a_failed_fetch_stands_for_a_second() {
    for (len, rpc) in [(1000, Rpc::ReadFile), (HANDOFF_MIN + 1, Rpc::OpenContent)] {
        let content = pattern(len);
        let file = Open::new(&content);
        let fake = &file.f.daemon.fake;
        fake.serve_content(Box::new(|c| Some(cached(c))));
        fake.inject_error(rpc, VfsError::unavailable("away"));
        let failed = pending(file.start(0, 10)).run().unwrap_err();
        let calls = file.calls();
        // One call: a failed handoff is not tried again with `ReadFile`.
        assert_eq!(calls.0 + calls.1, 1);
        let retried = ready(file.start(0, 10)).unwrap_err();
        for error in [failed, retried] {
            assert_eq!(error.kind(), VfsErrorKind::Unavailable);
            assert_eq!(error.errno(), libc::EIO);
        }
        fake.clear_error(rpc);
        std::thread::sleep(PAST_FAILURE_HOLD);
        assert_eq!(pending(file.start(0, 10)).run().unwrap(), content[..10]);
    }
}

/// A read fails only for bytes that are not here. Nobody else can have brought
/// them during its fetch: the others wait for it, or have what they need here
/// and ask for nothing, also after a checkout that keeps the content.
#[test]
fn a_failed_fetch_fails_no_read_whose_bytes_are_here() {
    let content = pattern(5 << 20);
    let far = 4 << 20;
    let file = Open::new(&content);
    assert_eq!(file.read(0, 10).unwrap(), content[..10]);
    let before = file.calls();

    file.f
        .daemon
        .fake
        .inject_error(Rpc::ReadFile, VfsError::eio("jj-server sent nothing"));
    let hold = file.f.daemon.hold(|rpc, _| rpc == Rpc::ReadFile);
    let read = |offset| {
        let file = file.clone();
        std::thread::spawn(move || file.read(offset, 10))
    };
    let first = read(far);
    hold.wait_for(1);
    let tree = file.f.tree_file("f", &content, true);
    let executable = TreeFile {
        executable: true,
        ..tree
    };
    file.state().retire(executable, None).unwrap();
    let here = || ready(file.start(0, 10)).unwrap();
    assert_eq!(here(), content[..10], "during the fetch");
    let second = read(far + 100);
    assert!(hold.none_for(Duration::from_millis(100)), "two at a time");

    drop(hold);
    for reader in [first, second] {
        assert_eq!(reader.join().unwrap().unwrap_err().errno(), libc::EIO);
    }
    assert_eq!(here(), content[..10], "while the failure stands");
    assert_eq!(file.calls(), (before.0, before.1 + 1));
}

/// An object that the store lacks is asked for again too.
#[test]
fn a_missing_object_is_eio_and_can_appear_later() {
    let file = Open::new(b"");
    let gone = TreeFile {
        file_id: FileId::new(b"gone".to_vec()),
        size: Some(5),
        ..file.state().tree_file().unwrap()
    };
    file.state().replace(gone);
    let error = pending(file.start(0, 5)).run().unwrap_err();
    assert_eq!(
        (error.kind(), error.errno()),
        (VfsErrorKind::DataLoss, libc::EIO)
    );
    std::thread::sleep(PAST_FAILURE_HOLD);
    drop(pending(file.start(0, 5)));
}

#[test]
fn a_cancelled_fetch_does_not_stand() {
    let file = Open::new(b"hello");
    let fake = &file.f.daemon.fake;
    fake.inject_error(
        Rpc::ReadFile,
        VfsError::cancelled("stopped").with_errno(libc::EIO),
    );
    let error = pending(file.start(0, 5)).run().unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    fake.clear_error(Rpc::ReadFile);
    assert_eq!(pending(file.start(0, 5)).run().unwrap(), b"hello");
}

/// A reply of the wrong length fails the whole read, and is not kept.
#[test]
fn a_reply_of_the_wrong_length_is_never_served() {
    let content = pattern(1000);
    let file = Open::new(&content);
    let fake = &file.f.daemon.fake;
    fake.cap_read_file(Some(500));
    assert_eq!(file.read(0, 10).unwrap_err().errno(), libc::EIO);
    fake.cap_read_file(None);
    fake.extend_read_file(b"more");
    assert_eq!(file.read(0, 10).unwrap_err().errno(), libc::EIO);
    fake.extend_read_file(b"");
    assert_eq!(file.read(0, 2000).unwrap(), content);
}

/// The content is replaced while it is fetched: the read is wholly of the new
/// one, whether the old fetch worked or not.
#[test]
fn content_replaced_during_the_fetch_is_never_mixed() {
    for (len, rpc) in [(1000, Rpc::ReadFile), (HANDOFF_MIN + 1, Rpc::OpenContent)] {
        for fails in [false, true] {
            let old = pattern(len);
            let new: Vec<u8> = old.iter().rev().copied().collect();
            let file = Open::new(&old);
            let f = file.f.clone();
            f.daemon.fake.serve_content(Box::new(|c| Some(cached(c))));
            if fails {
                f.daemon
                    .fake
                    .inject_error(rpc, VfsError::unavailable("away"));
            }
            let (state, tree) = (file.state(), f.tree_file("new", &new, true));
            let weak = Arc::downgrade(&f);
            file.once_meanwhile(move || {
                weak.upgrade().unwrap().daemon.fake.clear_error(rpc);
                state.replace(tree.clone());
            });
            assert!(pending(file.start(0, len)).run().unwrap() == new);
            assert!(ready(file.start(0, len)).unwrap() == new);
            let asked = f.daemon.fake.call_log();
            let paths: Vec<_> = asked
                .iter()
                .filter_map(|c| c.repo_path.as_deref())
                .collect();
            assert_eq!(paths, ["f", "new"]);
        }
    }
}

/// A checkout moves the file, with the same content, while a read fetches it
/// under the old path. The answer counts for the new one, too. A failure does
/// not: jj-daemon may have looked at the path.
#[test]
fn a_file_that_moves_during_the_fetch_is_read_once_or_asked_for_at_the_new_path() {
    for (len, is_sized, rpc) in [
        (1000, true, Rpc::ReadFile),
        (HANDOFF_MIN + 1, true, Rpc::OpenContent),
        (1000, false, Rpc::StatFile),
    ] {
        for fails in [false, true] {
            let content = pattern(len);
            let f = Arc::new(fixture());
            let ino = f.add_file(f.tree_file("old", &content, is_sized));
            let file = Open::again(&f, ino);
            f.daemon.fake.serve_content(Box::new(|c| Some(cached(c))));
            if fails {
                let error = VfsError::permission_denied("no access to old");
                f.daemon.fake.inject_error_at(rpc, "old", error);
            }
            let (state, tree) = (file.state(), f.tree_file("new", &content, is_sized));
            file.once_meanwhile(move || {
                state.retire(tree.clone(), None).unwrap();
            });
            let read = pending(file.start(0, len)).run();
            assert!(read.unwrap() == content, "{rpc:?}, {fails}");
            let asked = f.daemon.fake.call_log();
            let asked = asked.iter().filter(|call| call.rpc == rpc);
            let paths: Vec<_> = asked.filter_map(|c| c.repo_path.as_deref()).collect();
            let expected = if fails {
                vec!["old", "new"]
            } else {
                vec!["old"]
            };
            assert_eq!(paths, expected, "{rpc:?}");
        }
    }
}

/// If it fails at the new path, too, that is the answer.
#[test]
fn a_file_that_moves_during_the_fetch_and_fails_at_both_paths_fails_once() {
    let file = Open::new(b"alpha");
    let f = file.f.clone();
    f.daemon
        .fake
        .inject_error(Rpc::ReadFile, VfsError::permission_denied("no access"));
    let (state, tree) = (file.state(), f.tree_file("new", b"alpha", true));
    file.once_meanwhile(move || {
        state.retire(tree.clone(), None).unwrap();
    });
    let error = pending(file.start(0, 5)).run().unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::PermissionDenied);
    assert_eq!(file.calls().1, 2);
}

/// Nor does a failure at the old path stand for the reads after the move.
#[test]
fn a_failure_at_the_old_path_does_not_stand_at_the_new_one() {
    let file = Open::new(b"alpha");
    let f = file.f.clone();
    let error = VfsError::permission_denied("no access to f");
    f.daemon.fake.inject_error_at(Rpc::ReadFile, "f", error);
    file.read(0, 5).unwrap_err();
    let tree = f.tree_file("new", b"alpha", true);
    file.state().retire(tree, None).unwrap();
    assert_eq!(file.read(0, 5).unwrap(), b"alpha");
}

/// Another read replaces the window before the core has served this one.
#[test]
fn a_waiting_read_keeps_the_bytes_it_found() {
    let content = pattern(4 * WINDOW);
    let file = Open::new(&content);
    file.read(0, 10).unwrap();
    let (state, at) = (file.state(), WINDOW - 10);
    let ReadPlan::Content(plan) = state.plan_read(at as u64, 20).unwrap() else {
        panic!("the end of the read is not here");
    };
    let request = CancellationToken::new();
    let source = file.f.workspace.source.for_request(&request);
    let held = state.fetch_content(plan, &source, || true).unwrap();
    // One that goes on where the last read ended fetches a whole window.
    state.lock().unwrap().read_end = 3 * WINDOW as u64;
    file.read(3 * WINDOW, 10).unwrap();
    assert_eq!(ready(file.start(at, 20)).unwrap(), content[at..at + 20]);
    // The first window, the rest of this read, the other window.
    assert_eq!(file.calls().1, 3);
    drop(held);
    drop(pending(file.start(at, 20)));
}

/// Starts `count` reads of the same file; one fetches and is held, the others
/// have had the time to come to their wait.
fn reads_behind_a_fetch(file: &Open, rpc: Rpc, count: usize) -> (Hold, Vec<Answer>) {
    let hold = file.f.daemon.hold(move |called, _| called == rpc);
    let reads = (0..count).map(|n| start(pending(file.start(100 * n, 10))));
    let reads = reads.collect();
    hold.wait_for(1);
    std::thread::sleep(Duration::from_millis(100));
    (hold, reads)
}

type Answer = std::sync::mpsc::Receiver<VfsResult<Vec<u8>>>;

const BOTH_WAYS: [(usize, Rpc); 2] = [
    (HANDOFF_MIN, Rpc::ReadFile),
    (HANDOFF_MIN + 1, Rpc::OpenContent),
];

#[test]
fn many_reads_of_a_file_fetch_it_once() {
    for (len, rpc) in BOTH_WAYS {
        let content = pattern(len);
        let file = Open::new(&content);
        let fake = &file.f.daemon.fake;
        fake.serve_content(Box::new(|c| Some(cached(c))));
        let (hold, reads) = reads_behind_a_fetch(&file, rpc, 8);
        drop(hold);
        for (n, read) in reads.iter().enumerate() {
            assert_eq!(soon(read).unwrap(), content[100 * n..100 * n + 10]);
        }
        let calls = file.calls();
        assert_eq!(calls.0 + calls.1, 1);
    }
}

/// Answers that run one after the other, long after they were asked for.
#[test]
fn a_read_that_runs_late_looks_again() {
    for fails in [false, true] {
        let file = Open::new(&pattern(1000));
        let reads: Vec<_> = (0..4).map(|n| pending(file.start(n, 10))).collect();
        if fails {
            let away = VfsError::unavailable("away");
            file.f.daemon.fake.inject_error(Rpc::ReadFile, away);
        }
        for read in reads {
            assert_eq!(read.run().is_err(), fails);
        }
        assert_eq!(file.calls(), (0, 1));
    }
}

/// Who waited for a fetch fails with it, without a wait of its own.
#[test]
fn a_failure_is_shared_by_the_reads_that_waited_for_it() {
    for (len, rpc) in BOTH_WAYS {
        let file = Open::new(&pattern(len));
        let fake = &file.f.daemon.fake;
        fake.serve_content(Box::new(|c| Some(cached(c))));
        fake.inject_error(rpc, VfsError::unavailable("away"));
        let (hold, reads) = reads_behind_a_fetch(&file, rpc, 8);
        drop(hold);
        for read in &reads {
            let error = soon(read).unwrap_err();
            assert_eq!(error.kind(), VfsErrorKind::Unavailable);
        }
        let calls = file.calls();
        assert_eq!(calls.0 + calls.1, 1);
    }
}

/// The one that fetches is cancelled by jj-daemon, or panics. The next read
/// fetches for itself.
#[test]
fn a_fetch_that_ends_without_an_answer_fails_nobody_else() {
    for panics in [false, true] {
        let content = pattern(1000);
        let file = Open::new(&content);
        let stopped = VfsError::cancelled("stopped");
        if !panics {
            file.f.daemon.fake.inject_error(Rpc::ReadFile, stopped);
        }
        let weak = Arc::downgrade(&file.f);
        file.once_meanwhile(move || {
            assert!(!panics, "on purpose");
            let f = weak.upgrade().unwrap();
            f.daemon.fake.clear_error(Rpc::ReadFile);
        });
        let (hold, reads) = reads_behind_a_fetch(&file, Rpc::ReadFile, 4);
        drop(hold);
        // A read that panicked gives no answer at all.
        let ended = reads.iter().map(|read| read.recv_timeout(SOON));
        let served = ended.filter(|end| matches!(end, Ok(Ok(_)))).count();
        assert_eq!(served, 3);
        assert_eq!(file.calls(), (0, 2));
    }
}

/// Reads whose handle is closed meanwhile do not wait one after the other.
#[test]
fn a_read_of_a_closed_handle_fetches_nothing() {
    let file = Open::new(&pattern(1000));
    let (hold, reads) = reads_behind_a_fetch(&file, Rpc::ReadFile, 4);
    file.release().unwrap();
    drop(hold);
    for read in &reads {
        assert_eq!(soon(read).unwrap_err().errno(), libc::EBADF);
    }
    assert_eq!(file.calls(), (0, 1));
    assert!(file.holds_nothing());
}

/// Another open handle is no reason to fetch for one that is closed, and it
/// does not get the failure of such a fetch.
#[test]
fn a_read_of_a_closed_handle_fetches_nothing_for_the_others() {
    let content = pattern(1000);
    let closed = Open::new(&content);
    let left = Open::again(&closed.f, closed.ino);
    let read = pending(closed.start(0, 10));
    closed.release().unwrap();
    let fake = &closed.f.daemon.fake;
    fake.inject_error(Rpc::ReadFile, VfsError::unavailable("away"));
    assert_eq!(read.run().unwrap_err().errno(), libc::EBADF);
    assert_eq!(closed.calls(), (0, 0));
    fake.clear_error(Rpc::ReadFile);
    assert_eq!(left.read(0, 10).unwrap(), content[..10]);
}

/// The same for one that waited for the fetch of another.
#[test]
fn a_read_whose_handle_closes_while_it_waits_fetches_nothing() {
    let content = pattern(3 * WINDOW);
    let left = Open::new(&content);
    let closed = Open::again(&left.f, left.ino);
    let (hold, reads) = reads_behind_a_fetch(&left, Rpc::ReadFile, 1);
    let read = start(pending(closed.start(2 * WINDOW, 10)));
    std::thread::sleep(Duration::from_millis(100));
    closed.release().unwrap();
    drop(hold);
    assert_eq!(soon(&reads[0]).unwrap(), content[..10]);
    assert_eq!(soon(&read).unwrap_err().errno(), libc::EBADF);
    assert_eq!(left.calls(), (0, 1));
}

/// The same for one that waited for the downloads of other files.
#[test]
fn a_read_whose_handle_closes_while_it_waits_for_its_turn_fetches_nothing() {
    let f = Arc::new(fixture());
    let hold = f.daemon.hold(|_, _| true);
    let open = |n: usize| {
        let ino = f.add_file(f.tree_file(&n.to_string(), b"hello", true));
        Open::again(&f, ino)
    };
    let reads: Vec<_> = (0..SMALL_READS)
        .map(|n| start(pending(open(n).start(0, 5))))
        .collect();
    hold.wait_for(SMALL_READS);
    let closed = open(SMALL_READS);
    let read = start(pending(closed.start(0, 5)));
    assert!(hold.none_for(Duration::from_millis(200)));
    closed.release().unwrap();
    drop(hold);
    for read in &reads {
        assert_eq!(soon(read).unwrap(), b"hello");
    }
    assert_eq!(soon(&read).unwrap_err().errno(), libc::EBADF);
    assert_eq!(closed.calls(), (0, SMALL_READS as u64));
}

/// The new content does not wait for the old.
#[test]
fn content_that_was_replaced_holds_up_no_read() {
    let file = Open::new(&pattern(1000));
    let hold = file.f.daemon.hold(|_, path| path == "f");
    let old = start(pending(file.start(0, 10)));
    hold.wait_for(1);
    let new = file.f.tree_file("new", b"other", true);
    file.state().replace(new);
    // The old request may have fetched the new content already.
    assert_eq!(answer_soon(file.start(0, 5)).unwrap(), b"other");
    drop(hold);
    assert_eq!(soon(&old).unwrap(), b"other");
}

/// Reads that waited for the old content do not fetch the new one beside the
/// read that does.
#[test]
fn replaced_content_is_fetched_once_too() {
    let file = Open::new(&pattern(1000));
    let old = file.f.daemon.hold(|_, path| path == "f");
    let mut reads: Vec<_> = (0..3).map(|_| start(pending(file.start(0, 5)))).collect();
    old.wait_for(1);
    std::thread::sleep(Duration::from_millis(100));
    // Before the replacement, which may wake one of them.
    let new = file.f.daemon.hold(|_, path| path == "new");
    file.state()
        .replace(file.f.tree_file("new", b"other", true));
    reads.push(start(pending(file.start(0, 5))));
    new.wait_for(1);
    drop(old);
    assert!(new.none_for(Duration::from_millis(200)));
    drop(new);
    for read in &reads {
        assert_eq!(soon(read).unwrap(), b"other");
    }
    assert_eq!(file.calls(), (0, 2));
}

/// The failure goes with the last handle, as everything does.
#[test]
fn a_file_that_is_opened_again_asks_again() {
    let file = Open::new(b"hello");
    let fake = &file.f.daemon.fake;
    fake.inject_error(Rpc::ReadFile, VfsError::unavailable("away"));
    pending(file.start(0, 5)).run().unwrap_err();
    ready(file.start(0, 5)).unwrap_err();
    fake.clear_error(Rpc::ReadFile);
    file.release().unwrap();
    let again = Open::again(&file.f, file.ino);
    assert_eq!(pending(again.start(0, 5)).run().unwrap(), b"hello");
}

/// A read from the descriptor may wait for a disk. `content` has a second owner
/// for as long as it reads, which shows only to those who get the lock then.
#[test]
fn a_read_from_the_descriptor_holds_no_lock() {
    let len = 8 << 20;
    let file = Open::new(&vec![1; len]);
    let fake = &file.f.daemon.fake;
    fake.serve_content(Box::new(|c| Some(cached(c))));
    file.read(0, 1).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let (reader, end) = (file.clone(), done.clone());
    let reads = std::thread::spawn(move || {
        while !end.load(Ordering::SeqCst) {
            ready(reader.start(0, len)).unwrap();
        }
    });
    let (state, start) = (file.state(), Instant::now());
    let mut seen = false;
    while !seen && start.elapsed() < SOON {
        seen = Arc::strong_count(&state.lock().unwrap().content) > 1;
    }
    done.store(true, Ordering::SeqCst);
    reads.join().unwrap();
    assert!(seen, "nobody else got the lock during a read");
}

/// There can be very many files, and most are only looked at.
#[test]
fn only_a_file_that_is_fetched_has_room_for_that() {
    let file = Open::new(b"hello");
    let has_room = || {
        let state = file.state();
        let inner = state.lock().unwrap();
        let shares_content = Arc::ptr_eq(&inner.content, &Content::unasked());
        inner.replaced.is_some() || inner.fetching.is_some() || !shares_content
    };
    ready(file.f.workspace.getattr(&file.f.op, file.ino)).unwrap();
    assert!(!has_room());
    file.read(0, 5).unwrap();
    assert!(has_room());
    file.state().lock().unwrap().content_replaced();
    assert!(!has_room());

    file.read(0, 5).unwrap();
    file.release().unwrap();
    assert!(!has_room());
}

/// As for `ls -l`, where the tree does not say the size.
#[test]
fn a_file_that_only_told_its_size_has_no_room_for_fetches() {
    for fails in [false, true] {
        let f = fixture();
        let ino = f.add_file(f.tree_file("f", b"hello", false));
        if fails {
            let error = VfsError::unavailable("away");
            f.daemon.fake.inject_error(Rpc::StatFile, error);
        }
        let attr = pending(f.workspace.getattr(&f.op, ino)).run();
        assert_eq!(attr.ok().map(|it| it.attr.size), (!fails).then_some(5));
        let state = f.states.file(ino).unwrap();
        let inner = state.lock().unwrap();
        assert!(inner.replaced.is_none() && inner.fetching.is_none());
    }
}

/// One of two requests for the size ends, and a checkout must still reach the
/// other.
#[test]
fn a_size_that_came_leaves_what_another_request_needs() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"hello", false));
    let state = f.states.file(ino).unwrap();
    // As a request that waits.
    let (waits, replaced) = {
        let mut inner = state.lock().unwrap();
        (inner.fetching(), inner.replaced())
    };
    pending(f.workspace.getattr(&f.op, ino)).run().unwrap();
    assert!(state.lock().unwrap().is_awaited());
    state.lock().unwrap().content_replaced();
    assert!(replaced.is_cancelled());
    drop(waits);
}

/// Another handle's read may wait for the same fetch, and a checkout must reach
/// it.
#[test]
fn what_a_running_fetch_needs_stays_after_the_last_close() {
    let file = Open::new(b"hello");
    let (state, replaced) = (file.state(), Arc::new(AtomicBool::new(false)));
    let (seen, closed) = (replaced.clone(), file.clone());
    file.once_meanwhile(move || {
        closed.release().unwrap();
        let token = state.lock().unwrap().replaced.clone();
        state.lock().unwrap().content_replaced();
        seen.store(token.is_some_and(|it| it.is_cancelled()), Ordering::SeqCst);
    });
    let _ = file.read(0, 5);
    assert!(replaced.load(Ordering::SeqCst));
}

#[test]
fn other_requests_go_on_while_a_read_waits() {
    let file = Open::new(b"hello");
    let f = &file.f;
    let second = Open::again(f, f.add_file(f.tree_file("g", b"other", true)));
    let seen = Arc::new(AtomicU64::new(0));
    let (other, size) = (file.clone(), seen.clone());
    file.once_meanwhile(move || {
        let (ws, op) = (&other.f.workspace, &other.f.op);
        let attr = ready(ws.getattr(op, other.ino)).unwrap().attr;
        // Another file too, whose fetch does not wait for this one.
        assert_eq!(second.read(0, 5).unwrap(), b"other");
        size.store(attr.size, Ordering::SeqCst);
    });
    assert_eq!(file.read(0, 5).unwrap(), b"hello");
    assert_eq!(seen.load(Ordering::SeqCst), 5);
}

/// Whether the large files wait for their descriptors or for ranges.
#[test]
fn a_stuck_large_file_delays_nothing_small() {
    for slots in [1000, 0] {
        let f = Arc::new(fixture());
        f.slots.set_max(slots);
        let content = pattern(HANDOFF_MIN + 1);
        let hold = f.daemon.hold(|_, path| path.starts_with("large"));
        let large: Vec<_> = (0..100)
            .map(|n| {
                let ino = f.add_file(f.tree_file(&format!("large{n}"), &content, true));
                start(pending(Open::again(&f, ino).start(0, 10)))
            })
            .collect();
        hold.wait_for(LARGE_READS);

        // Its size first, then its bytes.
        let small = Open::again(&f, f.add_file(f.tree_file("small", b"hello", false)));
        let read = start(pending(small.start(0, 5)));
        assert_eq!(soon(&read).unwrap(), b"hello");

        drop(hold);
        for read in large {
            assert_eq!(soon(&read).unwrap(), content[..10]);
        }
    }
}

/// A jj-daemon that stands still fails the reads that wait for a turn together
/// with the ones that have one.
#[test]
fn many_reads_of_a_jj_daemon_that_stands_still_end_together() {
    let f = Arc::new(fixture());
    f.daemon.stand_still(Duration::from_millis(500));
    let reads: Vec<_> = (0..200)
        .map(|n| {
            let ino = f.add_file(f.tree_file(&n.to_string(), b"hello", true));
            start(pending(Open::again(&f, ino).start(0, 5)))
        })
        .collect();
    for read in reads {
        let error = soon(&read).unwrap_err();
        assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded);
        assert_eq!(error.errno(), libc::EIO);
    }
    // Two groups at the most, and some that came between.
    let asked = f.daemon.fake.calls().read_file;
    assert!(
        asked < 4 * SMALL_READS as u64,
        "{asked} of 200 asked jj-daemon"
    );
}

/// For a descriptor or for ranges, whatever the size.
#[test]
fn only_a_few_files_are_downloaded_at_a_time() {
    for (len, slots, limit) in [
        (HANDOFF_MIN, 4, SMALL_READS),
        (HANDOFF_MIN + 1, 1000, LARGE_READS),
        (HANDOFF_MIN + 1, 0, LARGE_READS),
    ] {
        let f = Arc::new(fixture());
        f.slots.set_max(slots);
        let hold = f.daemon.hold(|_, _| true);
        let reads: Vec<_> = (0..3 * limit)
            .map(|n| {
                let ino = f.add_file(f.tree_file(&n.to_string(), &vec![1; len], true));
                start(pending(Open::again(&f, ino).start(0, 5)))
            })
            .collect();
        hold.wait_for(limit);
        assert!(hold.none_for(Duration::from_millis(200)));
        drop(hold);
        for read in &reads {
            assert_eq!(soon(read).unwrap(), [1; 5]);
        }
    }
}

/// Known before it runs, and the most that it can become.
#[test]
fn a_pending_answer_says_what_it_may_wait_for() {
    let f = Arc::new(fixture());
    let (small, large) = (pattern(HANDOFF_MIN), pattern(HANDOFF_MIN + 1));
    for (name, content, sized, kind) in [
        ("small", &small, true, PendingKind::SmallContent),
        ("large", &large, true, PendingKind::LargeContent),
        // Its size comes first and may be anything.
        ("unknown", &small, false, PendingKind::LargeContent),
    ] {
        let file = Open::again(&f, f.add_file(f.tree_file(name, content, sized)));
        assert_eq!(pending(file.start(0, 10)).kind(), kind, "{name}");
        if !sized {
            let getattr = pending(f.workspace.getattr(&f.op, file.ino));
            assert_eq!(getattr.kind(), PendingKind::Short);
        }
    }
}

#[test]
fn a_cancel_ends_a_read_and_keeps_nothing() {
    for (len, rpc) in [(1000, Rpc::ReadFile), (HANDOFF_MIN + 1, Rpc::OpenContent)] {
        let file = Open::new(&pattern(len));
        let hold = file.f.daemon.hold(move |called, _| called == rpc);
        let read = start(pending(file.start(0, 10)));
        hold.wait_for(1);
        cancel_ends(&file.f, &read);
        assert!(file.holds_nothing());
        // Nor does a failure stand.
        assert!(file.state().plan_read(0, 10).is_ok());
    }
}

/// More reads than there are turns: most of them only wait for one.
#[test]
fn a_cancel_ends_every_wait_for_a_turn() {
    let f = Arc::new(fixture());
    let hold = f.daemon.hold(|_, _| true);
    let reads: Vec<_> = (0..100)
        .map(|n| {
            let ino = f.add_file(f.tree_file(&n.to_string(), b"hello", true));
            start(pending(Open::again(&f, ino).start(0, 5)))
        })
        .collect();
    hold.wait_for(SMALL_READS);
    for read in &reads {
        cancel_ends(&f, read);
    }
    assert!(f.daemon.fake.calls().read_file < 100);
}

/// Huge files leave turns for other large ones. A cancel ends the wait of a
/// huge one for the others of its kind, and its wait for a turn.
#[test]
fn a_cancel_ends_both_waits_of_a_huge_file() {
    for huge_first in [true, false] {
        let f = Arc::new(fixture());
        let hold = f.daemon.hold(|_, _| true);
        let read = |name: String, size: u64| {
            let mut file = f.tree_file(&name, b"never asked for", false);
            file.size = Some(size);
            start(pending(Open::again(&f, f.add_file(file)).start(0, 5)))
        };
        let huge = || (0..LARGE_READS).map(|n| read(format!("huge{n}"), HUGE_MIN_BYTES + 1));
        let large = || (0..LARGE_READS).map(|n| read(format!("large{n}"), HUGE_MIN_BYTES));
        let mut reads = Vec::new();
        if huge_first {
            reads.extend(huge());
            hold.wait_for(HUGE_READS);
            assert!(hold.none_for(Duration::from_millis(200)));
        }
        reads.extend(large());
        hold.wait_for(LARGE_READS - if huge_first { HUGE_READS } else { 0 });
        if !huge_first {
            reads.extend(huge());
        }
        assert!(hold.none_for(Duration::from_millis(200)));
        f.workspace.cancel_pending();
        for read in &reads {
            assert_eq!(soon(read).unwrap_err().kind(), VfsErrorKind::Cancelled);
        }
    }
}

/// Either the whole answer or `Cancelled`, and what is kept is good.
#[test]
fn a_cancel_that_meets_the_answer_gives_one_of_the_two() {
    let content = pattern(1000);
    for n in 0..60 {
        let file = Open::new(&content);
        let read = start(pending(file.start(0, 10)));
        std::thread::sleep(Duration::from_micros(10 * n));
        file.f.workspace.cancel_pending();
        match soon(&read) {
            Ok(bytes) => {
                assert_eq!(bytes, content[..10]);
                assert_eq!(ready(file.start(0, 1000)).unwrap(), content);
            }
            Err(error) => {
                assert_eq!(error.kind(), VfsErrorKind::Cancelled);
                assert!(file.holds_nothing());
                assert!(file.state().plan_read(0, 10).is_ok());
            }
        }
    }
}

/// The index has to forget it before its bytes go: a record without bytes would
/// say after a crash that something is missing.
#[test]
fn a_changed_file_that_a_checkout_takes_back_leaves_the_index() {
    let state = tempfile::tempdir().unwrap();
    let signal = crate::control::DirtySignal::new().0;
    let overlay = Overlay::new(state.path(), crate::cas::TreeId::new(vec![1]), signal);
    let f = Arc::new(changed_fixture(&Arc::new(overlay.unwrap()), |_| Vec::new()));
    let tree = f.tree_file("f", b"hello", true);
    let staged = f.states.stage_file(InodeId::ROOT, tree.clone()).unwrap();
    let ino = staged.publish(&f.op.user);
    let fh = f.workspace.open(&f.op, ino, OpenFlags::new(libc::O_RDWR));
    let fh = fh.unwrap().fh;
    let flags = OpenFlags::new(libc::O_RDWR);
    let write = f.workspace.write(&f.op, ino, fh, 0, b"J", flags);
    write.wait().unwrap();
    let index = || std::fs::read_to_string(state.path().join("overlay/index")).unwrap();
    let lines = index().lines().count();
    let file = f.states.file(ino).unwrap();
    let mut inner = file.lock().unwrap();
    inner
        .file
        .retire(tree.file_id, tree.origin_path, false, None);
    drop(inner);
    assert!(index().lines().count() > lines, "{}", index());
    let data = std::fs::read_dir(state.path().join("overlay/data"));
    assert_eq!(data.unwrap().count(), 0);
}

/// There is one for each file that a program has ever looked at, and hardly
/// any has had a failed fetch, or bytes that were lent to the kernel. With
/// room for both in each file, this is 640.
#[test]
fn a_file_has_no_room_for_what_hardly_any_has() {
    let size = size_of::<FileState>();
    assert!(size <= 560, "{size} bytes for each file");
}
