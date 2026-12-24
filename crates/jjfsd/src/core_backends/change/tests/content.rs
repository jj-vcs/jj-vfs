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
//! What a first change asks jj-daemon for, and what becomes of the bytes until
//! a checkout. The same cases as for the backends of the default jjfsd.

use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::SystemTime;

use super::super::super::checkout::KernelCaches;
use super::super::super::checkout::Waits;
use super::super::super::snapshot::tests::Files as Tree;
use super::super::super::snapshot::tests::file as entry;
use super::super::super::snapshot::tests::map;
use super::*;
use crate::cas_grpc::status_to_vfs_error;

const CONTENT: &[u8] = b"0123456789";

/// How often a change was announced since the last call.
fn announced(files: &mut Files) -> usize {
    std::iter::from_fn(|| files.announced.try_recv()).count()
}

/// A file of `content` for which the tree says `size`.
fn open_with(files: &Files, content: &[u8], size: Option<u64>) -> Open {
    let tree = TreeFile {
        size,
        ..files.f.tree_file("other", content, true)
    };
    let staged = files.f.states.stage_file(InodeId::ROOT, tree).unwrap();
    files.open_ino(staged.publish(&files.f.op.user))
}

fn read(file: &Open) -> VfsResult<Vec<u8>> {
    let (ws, op) = (&file.f.workspace, &file.f.op);
    ws.read(op, file.ino, file.fh, 0, 4096).wait()
}

fn set_times(file: &Open, time: SystemTime) -> BackendAttr {
    let time = Some(TimeOrNow::SpecificTime(time));
    let changes = AttrChanges {
        atime: time,
        mtime: time,
        ..Default::default()
    };
    file.set(changes).unwrap()
}

type Change = fn(&Open) -> VfsResult<()>;

/// Every change of a file of ten bytes that needs some of them.
const CHANGES: [(&str, Change); 4] = [
    ("write", |file| file.write(0, b"J").map(drop)),
    ("chmod", |file| file.chmod(0o755).map(drop)),
    ("cut", |file| file.truncate(3).map(drop)),
    ("grow", |file| file.truncate(12).map(drop)),
];

/// The size sets the deadline of the whole fetch.
#[test]
fn the_first_write_says_the_size_and_later_ones_fetch_and_announce_nothing() {
    let mut files = Files::new();
    let file = files.open(TOLD);
    file.write(6, b"WORLD").unwrap();
    file.write(0, b"J").unwrap();
    assert_eq!(file.read(), b"J12345WORLD");
    assert_eq!(files.f.daemon.fake.read_sizes(), [Some(10)]);
    assert_eq!(files.f.daemon.fake.calls().read_file, 1);
    assert_eq!(announced(&mut files), 1);
}

#[test]
fn a_first_write_past_the_end_fills_the_gap_with_zeros() {
    for name in [TOLD, UNTOLD] {
        let files = Files::new();
        let file = files.open(name);
        file.write(12, b"cd").unwrap();
        assert_eq!(file.read(), b"0123456789\0\0cd", "{name}");
        assert_eq!(file.attr().size, 14);
    }
}

/// What was cut off does not come back.
#[test]
fn a_file_that_is_cut_and_then_grows_has_zeros() {
    for name in [TOLD, UNTOLD] {
        let files = Files::new();
        let file = files.open(name);
        assert_eq!(file.truncate(2).unwrap().size, 2);
        assert_eq!(file.read(), b"01", "{name}");
        assert_eq!(file.truncate(4).unwrap().size, 4);
        assert_eq!(file.read(), b"01\0\0", "{name}");
    }
}

#[test]
fn a_cut_fetches_only_the_bytes_that_it_keeps() {
    for size in [Some(1 << 20), None] {
        let files = Files::new();
        let content = &large()[..1 << 20];
        let file = open_with(&files, content, size);
        assert_eq!(file.truncate(3).unwrap().size, 3);
        assert_eq!(file.read(), content[..3]);
        let calls = files.f.daemon.fake.calls();
        assert_eq!((calls.read_file, calls.read_file_bytes), (1, 3), "{size:?}");
    }
}

#[test]
fn a_truncate_to_the_size_it_has_fetches_nothing() {
    let mut files = Files::new();
    let file = files.open(TOLD);
    let before = file.attr();
    std::thread::sleep(Duration::from_millis(5));
    let attr = file.truncate(10).unwrap();
    assert_eq!(attr.size, 10);
    assert!(attr.mtime > before.mtime);
    assert!(attr.ctime > before.ctime);
    assert!(!file.is_changed());
    assert_eq!(files.f.daemon.fake.calls().read_file, 0);
    files.assert_untouched();
    assert_eq!(file.read(), CONTENT);
}

/// The kept window is no source for a change, which fetches what it needs.
#[test]
fn a_change_after_a_read_fetches_what_it_keeps() {
    let changes: [(Change, u64, &[u8]); 2] = [
        (|file| file.truncate(2).map(drop), 2, b"01"),
        (|file| file.write(0, b"J").map(drop), 11, b"J123456789"),
    ];
    for (change, asked, expected) in changes {
        let files = Files::new();
        let file = files.open(TOLD);
        assert_eq!(file.read(), CONTENT);
        change(&file).unwrap();
        assert_eq!(file.read(), expected);
        let ranges = files.f.daemon.fake.read_ranges();
        assert_eq!(ranges, [(0, Some(11)), (0, Some(asked))]);
    }
}

/// A checkout moves the file, with the same content, while a write fetches it
/// at the old path, which fails: it asks at the new one.
#[test]
fn a_write_to_a_file_that_moves_during_the_fetch_asks_at_the_new_path() {
    for name in [TOLD, UNTOLD] {
        let files = Files::new();
        let file = files.open(name);
        let error = VfsError::permission_denied("no access to the old path");
        let daemon = &files.f.daemon;
        daemon.fake.inject_error_at(Rpc::ReadFile, name, error);
        let state = files.f.states.file(file.ino).unwrap();
        let tree = files.f.tree_file("new", CONTENT, name == TOLD);
        let moved = AtomicBool::new(false);
        daemon.meanwhile(move || {
            if !moved.swap(true, Ordering::SeqCst) {
                state.retire(tree.clone(), None).unwrap();
            }
        });
        assert_eq!(file.write(0, b"J").unwrap(), 1, "{name}");
        assert_eq!(file.read(), b"J123456789", "{name}");
    }
}

/// Never a file cut short, padded with zeros, or with bytes that are not its.
#[test]
fn a_reply_of_the_wrong_length_changes_nothing() {
    for name in [TOLD, UNTOLD] {
        for longer in [false, true] {
            let mut files = Files::new();
            let file = files.open(name);
            let fake = &files.f.daemon.fake;
            if longer {
                fake.extend_read_file(b"world");
            } else {
                fake.cap_read_file(Some(1));
            }
            for (what, change) in CHANGES {
                let error = change(&file).unwrap_err();
                assert_eq!(error.errno(), libc::EIO, "{name} {longer} {what}: {error}");
            }
            assert_eq!(read(&file).unwrap_err().errno(), libc::EIO);
            assert!(!file.is_changed());
            assert_eq!(file.attr().size, 10);
            files.assert_untouched();
            let fake = &files.f.daemon.fake;
            fake.extend_read_file(b"");
            fake.cap_read_file(None);
            assert_eq!(file.read(), CONTENT);
            file.write(0, b"J").unwrap();
            assert_eq!(file.read(), b"J123456789");
        }
    }
}

/// The one byte more that is asked for shows it.
#[test]
fn a_file_one_byte_longer_than_its_size_is_neither_read_nor_changed() {
    let mut files = Files::new();
    let file = open_with(&files, b"hello!", Some(5));
    assert_eq!(read(&file).unwrap_err().errno(), libc::EIO);
    assert_eq!(file.write(0, b"J").unwrap_err().errno(), libc::EIO);
    assert!(!file.is_changed());
    assert_eq!(file.attr().size, 5);
    files.assert_untouched();
}

/// Never `ENOENT` or `EINVAL` for a name that is there.
#[test]
fn what_the_store_refuses_is_eio_for_a_change_too() {
    for (status, kind) in [
        (tonic::Status::not_found("gone"), VfsErrorKind::DataLoss),
        (
            tonic::Status::invalid_argument("bad id"),
            VfsErrorKind::Internal,
        ),
    ] {
        for (what, change) in CHANGES {
            let mut files = Files::new();
            let file = files.open(TOLD);
            let error = status_to_vfs_error(&status);
            files.f.daemon.fake.inject_error(Rpc::ReadFile, error);
            let error = change(&file).unwrap_err();
            assert_eq!((error.errno(), error.kind()), (libc::EIO, kind), "{what}");
            assert!(!file.is_changed());
            files.assert_untouched();
        }
    }
}

#[test]
fn a_change_whose_bytes_have_no_place_changes_nothing() {
    let mut files = Files::new();
    let file = files.open(TOLD);
    let data = files.state.path().join("overlay/data");
    let moved = files.state.path().join("moved");
    std::fs::rename(&data, &moved).unwrap();
    for (what, change) in CHANGES {
        assert!(change(&file).is_err(), "{what}");
    }
    assert!(file.truncate(0).is_err());
    assert!(!file.is_changed());
    assert_eq!(file.read(), CONTENT);
    std::fs::rename(&moved, &data).unwrap();
    files.assert_untouched();
    file.write(0, b"J").unwrap();
    assert_eq!(file.read(), b"J123456789");
}

/// `> file` for a file that is empty in the tree.
#[test]
fn an_empty_file_is_written_without_jj_daemon() {
    for truncates in [true, false] {
        let mut files = Files::new();
        for rpc in [Rpc::ReadFile, Rpc::StatFile] {
            let down = VfsError::unavailable("down");
            files.f.daemon.fake.inject_error(rpc, down);
        }
        let file = open_with(&files, b"", Some(0));
        if truncates {
            file.truncate(0).unwrap();
        }
        file.write(0, b"new").unwrap();
        assert_eq!(file.read(), b"new");
        assert_eq!(announced(&mut files), 1);
        assert_eq!(files.f.daemon.fake.calls().read_file, 0);
    }
}

#[test]
fn a_chmod_keeps_the_content() {
    for name in [TOLD, UNTOLD] {
        let files = Files::new();
        let file = files.open(name);
        assert_eq!(file.chmod(0o755).unwrap().perm, 0o755);
        assert!(file.is_changed());
        assert_eq!(file.read(), CONTENT, "{name}");
        file.chmod(0o644).unwrap();
        assert_eq!(file.attr().perm, 0o644);
        assert_eq!(file.read(), CONTENT, "{name}");
    }
}

#[test]
fn a_changed_file_shows_the_times_that_were_set() {
    let files = Files::new();
    let file = files.open(TOLD);
    file.write(0, b"y").unwrap();
    let time = UNIX_EPOCH + Duration::from_secs(1_000_000);
    let attr = set_times(&file, time);
    assert_eq!((attr.atime, attr.mtime), (time, time));
    assert_eq!(file.attr().mtime, time);
}

/// Some of it may be in the file, so a snapshot has to look. The offset is the
/// largest that is none for an append.
#[test]
fn a_first_write_that_fails_on_the_disk_is_a_change() {
    let mut files = Files::new();
    let file = files.open(TOLD);
    file.write(i64::MAX as u64 - 1, b"xy").unwrap_err();
    assert!(file.is_changed());
    assert!(files.overlay.current_generation() > 0);
    assert_eq!(announced(&mut files), 1);
    assert_eq!(file.attr().size, 10);
    assert_eq!(file.read(), CONTENT);
}

/// The only bytes file of the state directory.
fn only_bytes_file(tree: &Tree) -> PathBuf {
    let data = tree.overlay.state_dir().join("overlay/data");
    let mut found = std::fs::read_dir(data).unwrap();
    let path = found.next().unwrap().unwrap().path();
    assert!(found.next().is_none());
    path
}

fn open_in(tree: &Tree, path: &str) -> (InodeId, FileHandle) {
    let ino = tree.find(path);
    let flags = OpenFlags::new(libc::O_RDWR);
    let opened = tree.f.workspace.open(&tree.f.op, ino, flags);
    (ino, opened.unwrap().fh)
}

fn read_in(tree: &Tree, (ino, fh): (InodeId, FileHandle)) -> VfsResult<Vec<u8>> {
    tree.f.workspace.read(&tree.f.op, ino, fh, 0, 100).wait()
}

fn write_in(tree: &Tree, (ino, fh): (InodeId, FileHandle), data: &[u8]) -> VfsResult<u32> {
    let flags = OpenFlags::new(libc::O_RDWR);
    let ws = &tree.f.workspace;
    ws.write(&tree.f.op, ino, fh, 0, data, flags).wait()
}

fn truncate_in(tree: &Tree, (ino, fh): (InodeId, FileHandle), size: u64) -> VfsResult<()> {
    let changes = AttrChanges {
        size: Some(size),
        ..Default::default()
    };
    let set = tree.f.workspace.setattr(&tree.f.op, ino, Some(fh), changes);
    set.wait().map(drop)
}

/// Calls `call` in the next snapshot, between the walk and the upload.
fn before_the_upload(tree: &Arc<Tree>, call: impl Fn(&Tree) + Send + Sync + 'static) {
    let (weak, once): (Weak<Tree>, _) = (Arc::downgrade(tree), AtomicBool::new(true));
    tree.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "snapshot:walked" && once.swap(false, Ordering::SeqCst) {
            call(&weak.upgrade().unwrap());
        }
    })));
}

#[test]
fn a_truncate_during_a_snapshot_does_not_reach_the_upload() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Arc::new(Tree::start(dir.path()));
    tree.write("a", 0, b"six");
    let open = open_in(&tree, "a");
    before_the_upload(&tree, move |tree| truncate_in(tree, open, 0).unwrap());
    let outcome = tree.snapshot().unwrap();
    assert_eq!(tree.reported(&outcome), map([("a", "six a")]));
    assert_eq!(read_in(&tree, open).unwrap(), b"");
    let outcome = tree.snapshot().unwrap();
    assert_eq!(tree.reported(&outcome), map([("a", "")]));
}

/// Only a write during the upload needs a copy.
#[test]
fn a_write_after_the_upload_goes_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Arc::new(Tree::start(dir.path()));
    tree.write("a", 0, b"one");
    let number = |tree: &Tree| std::fs::metadata(only_bytes_file(tree)).unwrap().ino();
    let before = number(&tree);
    before_the_upload(&tree, |tree| tree.write("a", 0, b"two"));
    tree.snapshot().unwrap();
    let copy = number(&tree);
    assert_ne!(copy, before);
    tree.snapshot().unwrap();
    tree.write("a", 0, b"ten");
    assert_eq!(number(&tree), copy);
    assert_eq!(read_in(&tree, open_in(&tree, "a")).unwrap(), b"ten a");
}

/// Somebody deleted the bytes. They are lost, and nothing may hide that: no
/// empty file in their place, and no snapshot without the file.
#[test]
fn a_changed_file_whose_bytes_are_gone_is_eio() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Tree::start(dir.path());
    tree.write("a", 0, b"two");
    let open = open_in(&tree, "a");
    let bytes = only_bytes_file(&tree);
    let sync = |datasync| {
        let (ino, fh) = open;
        tree.f.workspace.fsync(&tree.f.op, ino, fh, datasync).wait()
    };
    for datasync in [false, true] {
        sync(datasync).unwrap();
    }
    assert_eq!(std::fs::read(&bytes).unwrap(), b"two a");
    std::fs::remove_file(&bytes).unwrap();
    for (what, result) in [
        ("read", read_in(&tree, open).map(drop)),
        ("write", write_in(&tree, open, b"x").map(drop)),
        ("truncate", truncate_in(&tree, open, 1)),
        ("fsync", sync(false)),
        ("fdatasync", sync(true)),
        ("snapshot", tree.snapshot().map(drop)),
    ] {
        let error = result.expect_err(what);
        assert_eq!(error.errno(), libc::EIO, "{what}: {error}");
    }
    assert_eq!(tree.bytes_files(), 0);
    assert_eq!(tree.pins(), 0);
}

#[test]
fn a_file_whose_bytes_go_during_a_snapshot_is_eio() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Arc::new(Tree::start(dir.path()));
    tree.write("a", 0, b"two");
    let open = open_in(&tree, "a");
    let seen = Arc::new(Mutex::new(None));
    let written = seen.clone();
    before_the_upload(&tree, move |tree| {
        std::fs::remove_file(only_bytes_file(tree)).unwrap();
        let pins = tree.overlay.new_pin_path();
        for pin in std::fs::read_dir(pins.parent().unwrap()).unwrap() {
            std::fs::remove_file(pin.unwrap().path()).unwrap();
        }
        *written.lock().unwrap() = Some(write_in(tree, open, b"x"));
    });
    assert!(tree.snapshot().is_err());
    let written = seen.lock().unwrap().take().unwrap();
    assert_eq!(written.unwrap_err().errno(), libc::EIO);
    assert_eq!(tree.bytes_files(), 0);
}

#[test]
fn a_new_file_without_a_byte_is_uploaded_as_empty() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Tree::start(dir.path());
    tree.create("", "new", b"");
    let open = open_in(&tree, "new");
    let (ws, op, (ino, fh)) = (&tree.f.workspace, &tree.f.op, open);
    assert_eq!(ws.getattr(op, ino).wait().unwrap().attr.size, 0);
    assert_eq!(read_in(&tree, open).unwrap(), b"");
    ws.fsync(op, ino, fh, true).wait().unwrap();
    let outcome = tree.snapshot().unwrap();
    assert_eq!(tree.reported(&outcome), map([("new", "")]));
    write_in(&tree, open, b"x").unwrap();
    assert_eq!(std::fs::read(only_bytes_file(&tree)).unwrap(), b"x");
    let outcome = tree.snapshot().unwrap();
    assert_eq!(tree.reported(&outcome), map([("new", "x")]));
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

/// A checkout of a tree whose only file is `a`. What was changed up to the
/// generation `committed` counts as committed.
fn checkout(tree: &Tree, content: &[u8], committed: Option<u64>) {
    let cas = &tree.f.daemon.fake;
    let root = cas.insert_tree(vec![entry(cas, "a", content)]);
    let waits = Waits {
        reads_may_take: Duration::from_millis(20),
        is_awaited: &|| true,
    };
    let ws = &tree.f.workspace;
    let done = ws.checkout(&root, committed, &[], &NoCaches, &waits);
    assert!(done.is_ok(), "{done:?}");
}

fn mtime(tree: &Tree, ino: InodeId) -> SystemTime {
    let attr = tree.f.workspace.getattr(&tree.f.op, ino).wait();
    attr.unwrap().attr.mtime
}

#[test]
fn an_open_file_reads_the_content_that_a_checkout_brought() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Tree::start(dir.path());
    let open = open_in(&tree, "a");
    assert_eq!(read_in(&tree, open).unwrap(), b"old a");
    checkout(&tree, b"new a", None);
    assert_eq!(read_in(&tree, open).unwrap(), b"new a");
}

/// `make` compares times.
#[test]
fn a_file_of_the_tree_is_newer_once_it_has_other_content() {
    let dir = tempfile::tempdir().unwrap();
    let tree = Tree::start(dir.path());
    let a = tree.find("a");
    let before = mtime(&tree, a);
    std::thread::sleep(Duration::from_millis(5));
    checkout(&tree, b"old a", None);
    assert_eq!(mtime(&tree, a), before);
    checkout(&tree, b"new a", None);
    assert!(mtime(&tree, a) > before);
}

/// The time that was set stays with the content that it was set for.
#[test]
fn a_changed_file_keeps_its_time_only_if_it_is_committed_as_it_is() {
    let old = UNIX_EPOCH + Duration::from_secs(1_234_567);
    for (uploaded, content, kept) in [
        (true, &b"new a"[..], true),
        (true, b"another commit", false),
        // Nobody knows then that it is the same.
        (false, b"new a", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let tree = Tree::start(dir.path());
        tree.write("a", 0, b"new");
        let a = tree.find("a");
        let time = Some(TimeOrNow::SpecificTime(old));
        let changes = AttrChanges {
            mtime: time,
            ..Default::default()
        };
        let set = tree.f.workspace.setattr(&tree.f.op, a, None, changes);
        set.wait().unwrap();
        if uploaded {
            tree.snapshot().unwrap();
        }
        let generation = tree.overlay.current_generation();
        checkout(&tree, content, Some(generation));
        assert!(tree.snapshot().unwrap().entries.is_empty());
        let now = mtime(&tree, a);
        assert_eq!(now == old, kept, "{uploaded} {content:?}");
        assert!(now >= old);
    }
}

/// The checkout that takes a change over gives the same times after a restart
/// as without one.
#[test]
fn a_change_from_before_a_restart_keeps_its_time_only_if_it_is_committed_as_it_is() {
    for is_restarted in [false, true] {
        for (content, kept) in [(&b"new a"[..], true), (b"another commit", false)] {
            let dir = tempfile::tempdir().unwrap();
            let mut tree = Tree::start(dir.path());
            tree.write("a", 0, b"new");
            let changed = mtime(&tree, tree.find("a"));
            std::thread::sleep(Duration::from_millis(100));
            if is_restarted {
                drop(tree);
                tree = Tree::start(dir.path());
            }
            tree.snapshot().unwrap();
            let a = tree.find("a");
            let before = mtime(&tree, a);
            let generation = tree.overlay.current_generation();
            checkout(&tree, content, Some(generation));
            assert!(tree.snapshot().unwrap().entries.is_empty());
            let now = mtime(&tree, a);
            let what = format!("{is_restarted} {content:?}");
            assert_eq!(now == before, kept, "{what}");
            assert_eq!(before, changed, "{what}");
            assert!(now >= changed, "{what}");
        }
    }
}
