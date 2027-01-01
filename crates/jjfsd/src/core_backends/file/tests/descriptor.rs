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
//! When a large file asks for jj-daemon's descriptor, and when it gives it
//! back. The same cases as for the backends of the default jjfsd.

use std::ffi::OsStr;

use super::super::super::checkout::KernelCaches;
use super::super::super::checkout::Waits;
use super::super::super::snapshot::tests::Files as Tree;
use super::super::super::snapshot::tests::file as entry;
use super::*;
use crate::cas::TreeId;
use crate::fake_cas::FakeCas;
use crate::fake_cas::ServeContent;

/// Whether no descriptor is held: with one slot in all, it can be taken.
fn slots_are_free(f: &Fixture) -> bool {
    f.slots.set_max(1);
    let free = f.slots.take().is_some();
    f.slots.set_max(4);
    free
}

fn serve_cached(fake: &FakeCas) {
    fake.serve_content(Box::new(|content| Some(cached(content))));
}

/// The slot goes back before the ranges are read.
#[test]
fn a_descriptor_that_cannot_serve_is_not_used() {
    let content = pattern(HANDOFF_MIN + 1);
    let cases: [(&str, ServeContent); 3] = [
        ("length", Box::new(|content| Some(cached(&content[1..])))),
        (
            "directory",
            Box::new(|_| Some(std::fs::File::open(std::env::temp_dir()).unwrap())),
        ),
        (
            "read-write",
            Box::new(|content| {
                let mut file = tempfile::tempfile().unwrap();
                file.write_all(content).unwrap();
                Some(file)
            }),
        ),
    ];
    for (what, serve) in cases {
        let file = Open::new(&content);
        file.f.daemon.fake.serve_content(serve);
        assert_eq!(file.read(0, 10).unwrap(), content[..10], "{what}");
        assert_eq!(file.calls(), (1, 1), "{what}");
        assert!(slots_are_free(&file.f), "{what}");
    }
}

/// jj-daemon has none. That stands until the file is closed.
#[test]
fn a_descriptor_that_does_not_come_is_asked_for_once_per_open() {
    let content = pattern(WINDOW + 4096);
    let file = Open::new(&content);
    file.f.daemon.fake.serve_content(Box::new(|_| None));
    assert_eq!(file.read(0, 10).unwrap(), content[..10]);
    // After the window, so it needs another range.
    let after = file.read(WINDOW, 10).unwrap();
    assert_eq!(after, content[WINDOW..WINDOW + 10]);
    assert_eq!(file.calls(), (1, 2));
    assert!(slots_are_free(&file.f));
    file.release().unwrap();
    let again = Open::again(&file.f, file.ino);
    assert_eq!(again.read(0, 10).unwrap(), content[..10]);
    assert_eq!(again.calls().0, 2);
}

/// While jj-daemon is away the file does not settle on ranges, whether it got
/// as far as to ask for a descriptor or not.
#[test]
fn a_read_that_fails_leaves_the_descriptor_to_be_asked_for() {
    let content = pattern(HANDOFF_MIN + 1);
    for (slots, calls) in [(4, (2, 1)), (0, (1, 1))] {
        let file = Open::new(&content);
        let fake = &file.f.daemon.fake;
        let back = Arc::new(AtomicBool::new(false));
        let is_back = back.clone();
        fake.serve_content(Box::new(move |content| {
            is_back.load(Ordering::SeqCst).then(|| cached(content))
        }));
        file.f.slots.set_max(slots);
        fake.inject_error(Rpc::ReadFile, VfsError::unavailable("away"));
        assert_eq!(file.read(0, 10).unwrap_err().errno(), libc::EIO);
        back.store(true, Ordering::SeqCst);
        file.f.slots.set_max(4);
        fake.clear_error(Rpc::ReadFile);
        std::thread::sleep(PAST_FAILURE_HOLD);
        assert!(file.read(0, content.len()).unwrap() == content);
        assert_eq!(file.calls(), calls);
    }
}

/// The slot of a handoff that failed goes back at once.
#[test]
fn a_handoff_that_failed_is_asked_for_again() {
    let content = pattern(HANDOFF_MIN + 1);
    let file = Open::new(&content);
    let fake = &file.f.daemon.fake;
    serve_cached(fake);
    fake.inject_error(Rpc::OpenContent, VfsError::unavailable("away"));
    for _ in 0..2 {
        assert_eq!(file.read(0, 10).unwrap_err().errno(), libc::EIO);
    }
    assert_eq!(file.calls(), (1, 0));
    assert!(slots_are_free(&file.f));
    fake.clear_error(Rpc::OpenContent);
    std::thread::sleep(PAST_FAILURE_HOLD);
    assert!(file.read(0, content.len()).unwrap() == content);
    assert_eq!(file.calls(), (2, 0));
}

/// A workspace that can change, with the large file `large`, which is open and
/// has been read from its descriptor.
struct Large {
    tree: Tree,
    content: Vec<u8>,
    file: (InodeId, FileHandle),
    _state: tempfile::TempDir,
}

impl Large {
    /// Opened to read and write.
    fn new() -> Self {
        Self::opened(libc::O_RDWR)
    }

    fn opened(flags: i32) -> Self {
        let state = tempfile::tempdir().unwrap();
        let content = pattern(HANDOFF_MIN + 1);
        let tree = Tree::start_with(state.path(), |cas| {
            serve_cached(cas);
            vec![entry(cas, "large", &content)]
        });
        let ino = tree.find("large");
        let flags = OpenFlags::new(flags);
        let fh = tree.f.workspace.open(&tree.f.op, ino, flags).unwrap().fh;
        let large = Self {
            tree,
            content,
            file: (ino, fh),
            _state: state,
        };
        assert_eq!(large.read(10), large.content[..10]);
        assert_eq!(large.calls(), (1, 0));
        assert!(!slots_are_free(&large.tree.f));
        large
    }

    fn read(&self, len: u32) -> Vec<u8> {
        let (ino, fh) = self.file;
        let ws = &self.tree.f.workspace;
        ws.read(&self.tree.f.op, ino, fh, 0, len).wait().unwrap()
    }

    fn calls(&self) -> (u64, u64) {
        let calls = self.tree.f.daemon.fake.calls();
        (calls.open_content, calls.read_file)
    }

    fn checkout(&self, root: &TreeId, keep: &[&str]) {
        let keep: Vec<_> = keep.iter().map(|path| (*path).to_owned()).collect();
        let waits = Waits {
            reads_may_take: Duration::from_millis(20),
            is_awaited: &|| true,
        };
        let ws = &self.tree.f.workspace;
        let done = ws.checkout(root, None, &keep, &NoCaches, &waits);
        assert!(done.is_ok(), "{done:?}");
    }
}

/// A kernel that has nothing cached.
struct NoCaches;

impl KernelCaches for NoCaches {
    fn entry(&self, _parent: InodeId, _name: &OsStr) {}
    fn lookups(&self, _parent: InodeId) {}
    fn attributes(&self, _ino: InodeId) {}
    fn inode(&self, _ino: InodeId) {}
    fn flush(&self, _limit: Duration) -> VfsResult<()> {
        Ok(())
    }
    fn refused(&self) -> Option<InodeId> {
        None
    }
}

/// The write copies the content from a descriptor of its own. The reads after
/// it are from the changed file and ask for nothing.
#[test]
fn a_write_gives_the_descriptor_back() {
    let large = Large::new();
    large.tree.write("large", 0, b"changed");
    assert!(slots_are_free(&large.tree.f));
    let calls = large.calls();
    assert_eq!(calls.1, 0);
    assert_eq!(large.read(10), b"changed\x07\x08\x09");
    assert_eq!(large.calls(), calls);
}

/// `jj file untrack` of an open file.
#[test]
fn a_file_that_a_checkout_only_keeps_gives_the_descriptor_back() {
    let large = Large::new();
    let cas = &large.tree.f.daemon.fake;
    let root = cas.insert_tree(vec![entry(cas, "a", b"old a")]);
    large.checkout(&root, &["large"]);
    assert!(slots_are_free(&large.tree.f));
    let calls = large.calls();
    assert!(large.read(1 << 20) == large.content);
    assert_eq!(large.calls(), calls);
}

/// The next read asks for the descriptor of the new content.
#[test]
fn a_checkout_with_other_content_gives_the_descriptor_back() {
    let large = Large::opened(libc::O_RDONLY);
    let cas = &large.tree.f.daemon.fake;
    let mut new = pattern(HANDOFF_MIN + 2);
    new.reverse();
    let root = cas.insert_tree(vec![entry(cas, "large", &new)]);
    large.checkout(&root, &[]);
    assert!(slots_are_free(&large.tree.f));
    assert_eq!(large.read(10), new[..10]);
    assert_eq!(large.calls(), (2, 0));
    let (ino, fh) = large.file;
    let ws = &large.tree.f.workspace;
    ws.release(&large.tree.f.op, ino, fh).unwrap();
    assert!(slots_are_free(&large.tree.f));
}

/// The same for a file that is open to write, too.
#[test]
fn a_checkout_with_other_content_gives_the_descriptor_of_a_writer_back() {
    let large = Large::new();
    let cas = &large.tree.f.daemon.fake;
    let mut new = pattern(HANDOFF_MIN + 2);
    new.reverse();
    let root = cas.insert_tree(vec![entry(cas, "large", &new)]);
    large.checkout(&root, &[]);
    assert!(slots_are_free(&large.tree.f));
    assert!(large.read(1 << 20) == new);
    let (ino, fh) = large.file;
    let ws = &large.tree.f.workspace;
    ws.release(&large.tree.f.op, ino, fh).unwrap();
    assert!(slots_are_free(&large.tree.f));
}

/// Reads that arrive at once and out of order, as the kernel's read-ahead
/// sends them, wait for the one that asks for the descriptor: jj-daemon is
/// asked once, and for no range.
#[test]
fn reads_out_of_order_ask_for_the_descriptor_once() {
    let content = pattern(10 << 20);
    let file = Open::new(&content);
    serve_cached(&file.f.daemon.fake);
    let gate = file.f.daemon.fake.hold_open_content("f");
    let piece = 128 << 10;
    let readers: Vec<_> = [piece, 0, 2 * piece]
        .into_iter()
        .map(|offset| {
            let file = file.clone();
            std::thread::spawn(move || (offset, file.read(offset, piece).unwrap()))
        })
        .collect();
    assert!(gate.wait_held(1));
    gate.open();
    for reader in readers {
        let (offset, bytes) = reader.join().unwrap();
        assert!(bytes == content[offset..offset + piece], "at {offset}");
    }
    for offset in (0..content.len()).step_by(piece) {
        assert!(file.read(offset, piece).unwrap() == content[offset..offset + piece]);
    }
    assert_eq!(file.calls(), (1, 0));
}
