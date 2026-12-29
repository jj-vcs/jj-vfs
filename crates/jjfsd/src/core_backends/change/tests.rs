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

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use core_vfs::core_vfs::clock::Clock;
use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::types::TimeOrNow;
use core_vfs_reimpl::types::INodeNo;

use super::super::AttrChanges;
use super::super::Reply;
use super::super::WrittenTo;
use super::super::file::ChangePlan;
use super::super::file::leave_written_to;
use super::super::order::Held as HeldLock;
use super::super::test_support::*;
use super::*;
use crate::cas::TreeId;
use crate::coarse_clock::CoarseClock;
use crate::content::WINDOW_BYTES;
use crate::control::DirtyReceiver;
use crate::control::DirtySignal;
use crate::fake_cas::Rpc;
use crate::local_file::LocalFile;

mod content;

const TOLD: &str = "told";
const UNTOLD: &str = "untold";
const LARGE: &str = "large";
const RUN: &str = "run";

/// Bytes that differ from one window to the next.
fn large() -> Vec<u8> {
    let len = 2 * WINDOW_BYTES as usize + 1000;
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// A descriptor as jj-daemon hands it over.
fn descriptor(content: &[u8]) -> File {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), content).unwrap();
    File::open(file.path()).unwrap()
}

/// A workspace whose files can change.
struct Files {
    f: Arc<Fixture>,
    overlay: Arc<Overlay>,
    announced: DirtyReceiver,
    state: tempfile::TempDir,
}

impl Files {
    /// Files with ten bytes, of which the tree tells the size of one, a large
    /// one and an executable one.
    fn new() -> Self {
        Self::by(Arc::new(RealClock))
    }

    fn by(clock: Arc<dyn Clock>) -> Self {
        let state = tempfile::tempdir().unwrap();
        let (signal, announced) = DirtySignal::new();
        let overlay = Overlay::new(state.path(), TreeId::new(vec![1]), signal).unwrap();
        let overlay = Arc::new(overlay);
        let f = changed_fixture_by(clock, &overlay, None, |_| Vec::new());
        let ten = b"0123456789";
        let files = [
            f.tree_file(TOLD, ten, true),
            f.tree_file(UNTOLD, ten, false),
            f.tree_file(LARGE, &large(), true),
            TreeFile {
                executable: true,
                ..f.tree_file(RUN, ten, true)
            },
        ];
        // The root's listing is the tree's, so these are found by number only.
        for file in files {
            let staged = f.states.stage_file(InodeId::ROOT, file).unwrap();
            staged.publish(&f.op.user);
        }
        Self {
            f: Arc::new(f),
            overlay,
            announced,
            state,
        }
    }

    fn ino(&self, name: &str) -> InodeId {
        let of = |ino: &InodeId| {
            let file = self.f.states.file(*ino)?;
            Some(file.tree_file().ok()?.origin_path == name)
        };
        let mut inodes = (2..20).map(InodeId::new);
        inodes.find(|ino| of(ino) == Some(true)).unwrap()
    }

    fn open(&self, name: &str) -> Open {
        self.open_ino(self.ino(name))
    }

    fn open_ino(&self, ino: InodeId) -> Open {
        let flags = OpenFlags::new(libc::O_RDWR);
        let fh = self.f.workspace.open(&self.f.op, ino, flags).unwrap().fh;
        Open {
            f: self.f.clone(),
            ino,
            fh,
        }
    }

    fn open_truncated(&self, ino: InodeId) -> VfsResult<()> {
        let flags = OpenFlags::new(libc::O_WRONLY | libc::O_TRUNC);
        let opened = self.f.workspace.open(&self.f.op, ino, flags);
        opened.map(drop)
    }

    /// How many bytes files there are.
    fn bytes_files(&self) -> usize {
        let data = std::fs::read_dir(self.state.path().join("overlay/data"));
        data.unwrap().count()
    }

    fn index(&self) -> String {
        std::fs::read_to_string(self.state.path().join("overlay/index")).unwrap()
    }

    /// Nothing says that a file has changed, on the disk or to jj-daemon.
    fn assert_untouched(&mut self) {
        assert_eq!(self.bytes_files(), 0);
        for name in [TOLD, UNTOLD, LARGE, RUN] {
            assert!(!self.index().contains(&format!("\t{name}")), "{name}");
        }
        assert_eq!(self.overlay.current_generation(), 0);
        assert!(self.announced.try_recv().is_none());
    }
}

/// An open file.
#[derive(Clone)]
struct Open {
    f: Arc<Fixture>,
    ino: InodeId,
    fh: FileHandle,
}

impl Open {
    fn start_write(&self, offset: u64, data: &[u8]) -> Reply<u32> {
        let (ws, op) = (&self.f.workspace, &self.f.op);
        let flags = OpenFlags::new(libc::O_RDWR);
        ws.write(op, self.ino, self.fh, offset, data, flags)
    }

    fn write(&self, offset: u64, data: &[u8]) -> VfsResult<u32> {
        self.start_write(offset, data).wait()
    }

    /// With an offset that is no longer the end, if it ever was.
    fn start_append(&self, data: &[u8]) -> Reply<u32> {
        let (ws, op) = (&self.f.workspace, &self.f.op);
        let flags = OpenFlags::new(libc::O_WRONLY | libc::O_APPEND);
        ws.write(op, self.ino, self.fh, 1, data, flags)
    }

    fn append(&self, data: &[u8]) -> VfsResult<u32> {
        self.start_append(data).wait()
    }

    fn start_sync(&self, datasync: bool) -> Reply<()> {
        let (ws, op) = (&self.f.workspace, &self.f.op);
        ws.fsync(op, self.ino, self.fh, datasync)
    }

    fn sync(&self) -> VfsResult<()> {
        self.start_sync(false).wait()
    }

    fn start_set(&self, changes: AttrChanges) -> Reply<BackendAttr> {
        let (ws, op) = (&self.f.workspace, &self.f.op);
        let reply = ws.setattr(op, self.ino, Some(self.fh), changes);
        match reply {
            Reply::Ready(result) => Reply::Ready(result.map(|result| shown(&result.attr))),
            Reply::Pending(pending) => Reply::Ready(pending.run().map(|it| shown(&it.attr))),
        }
    }

    fn set(&self, changes: AttrChanges) -> VfsResult<BackendAttr> {
        self.start_set(changes).wait()
    }

    fn truncate(&self, size: u64) -> VfsResult<BackendAttr> {
        self.set(AttrChanges {
            size: Some(size),
            ..Default::default()
        })
    }

    fn chmod(&self, perm: u16) -> VfsResult<BackendAttr> {
        self.set(AttrChanges {
            perm: Some(perm),
            ..Default::default()
        })
    }

    fn attr(&self) -> BackendAttr {
        let attr = self.f.workspace.getattr(&self.f.op, self.ino).wait();
        shown(&attr.unwrap().attr)
    }

    fn start_read(&self) -> Reply<Vec<u8>> {
        let (ws, op) = (&self.f.workspace, &self.f.op);
        ws.read(op, self.ino, self.fh, 0, 1 << 30)
    }

    fn read(&self) -> Vec<u8> {
        self.start_read().wait().unwrap()
    }

    fn is_changed(&self) -> bool {
        self.f.states.file(self.ino).unwrap().tree_file().is_err()
    }
}

fn shown(attr: &core_vfs::core_vfs::types::FileAttr) -> BackendAttr {
    BackendAttr {
        size: attr.size,
        blksize: attr.blksize,
        atime: attr.atime,
        mtime: attr.mtime,
        ctime: attr.ctime,
        perm: attr.perm,
        kind: attr.kind,
    }
}

#[test]
fn a_write_keeps_the_other_bytes_and_later_ones_need_no_jj_daemon() {
    for name in [TOLD, UNTOLD, RUN] {
        let mut files = Files::new();
        let file = files.open(name);
        let before = file.attr();
        assert_eq!(file.write(3, b"abc").unwrap(), 3);
        assert_eq!(file.read(), b"012abc6789", "{name}");
        assert!(file.attr().mtime > before.mtime);
        assert_eq!(file.attr().perm, before.perm);
        assert!(files.overlay.current_generation() > 0);
        files.announced.try_recv().unwrap();
        assert!(files.index().contains(name), "{}", files.index());

        let calls = files.f.daemon.fake.calls();
        let generation = files.overlay.current_generation();
        assert_eq!(ready(file.start_write(12, b"end")).unwrap(), 3);
        assert_eq!(file.read(), b"012abc6789\0\0end");
        assert_eq!(file.attr().size, 15);
        assert!(files.overlay.current_generation() > generation);
        let after = files.f.daemon.fake.calls();
        assert_eq!(format!("{calls:?}"), format!("{after:?}"));
        assert_eq!(files.bytes_files(), 1);
    }
}

/// From a descriptor, and without one in pieces.
#[test]
fn a_large_file_is_kept_whole() {
    for descriptors in [4, 0] {
        let files = Files::new();
        files.f.slots.set_max(descriptors);
        let fake = &files.f.daemon.fake;
        fake.serve_content(Box::new(|content| Some(descriptor(content))));
        let file = files.open(LARGE);
        let at = WINDOW_BYTES as usize - 1;
        file.write(at as u64, b"XYZ").unwrap();
        let mut expected = large();
        expected[at..at + 3].copy_from_slice(b"XYZ");
        assert!(file.read() == expected, "{descriptors}");
        let reads = files.f.daemon.fake.calls().read_file;
        assert_eq!(reads > 0, descriptors == 0);
    }
}

/// The core looks at the number of a handle alone.
#[test]
fn a_handle_changes_its_own_file_only() {
    let mut files = Files::new();
    let (file, other) = (files.open(TOLD), files.open(RUN));
    let wrong = Open {
        fh: other.fh,
        ..file.clone()
    };
    let closed = files.open(TOLD);
    let release = |open: &Open| files.f.workspace.release(&files.f.op, open.ino, open.fh);
    release(&closed).unwrap();
    for handle in [wrong, closed] {
        let (ws, op) = (&files.f.workspace, &files.f.op);
        let errors = [
            handle.write(0, b"x").unwrap_err(),
            handle.truncate(0).unwrap_err(),
            handle.chmod(0o755).unwrap_err(),
            ws.fallocate(op, handle.ino, handle.fh, 0, 1, 0)
                .unwrap_err(),
        ];
        assert_eq!(errors.map(|error| error.errno()), [libc::EBADF; 4]);
    }
    files.assert_untouched();
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let error = ws.fallocate(op, file.ino, file.fh, 0, 1, 0).unwrap_err();
    assert_eq!(error.errno(), libc::EOPNOTSUPP);
}

#[test]
fn a_truncate_keeps_what_is_before_the_new_end() {
    for name in [TOLD, UNTOLD] {
        for (size, expected) in [
            (0, &b""[..]),
            (4, b"0123"),
            (9, b"012345678"),
            (12, b"0123456789\0\0"),
        ] {
            let mut files = Files::new();
            let file = files.open(name);
            let before = file.attr();
            let attr = file.truncate(size).unwrap();
            assert_eq!(attr.size, size);
            assert!(attr.mtime > before.mtime);
            assert_eq!(file.read(), expected, "{name} {size}");
            assert!(file.is_changed());
            assert!(files.overlay.current_generation() > 0);
            files.announced.try_recv().unwrap();
            // And once more, now that it is changed.
            file.truncate(2).unwrap();
            assert_eq!(file.read().len(), 2);
        }
    }
}

/// jj-daemon is asked for no more than what is kept.
#[test]
fn a_truncate_fetches_no_more_than_it_keeps() {
    let files = Files::new();
    let file = files.open(LARGE);
    file.truncate(5).unwrap();
    assert_eq!(file.read(), &large()[..5]);
    let calls = files.f.daemon.fake.calls();
    assert_eq!((calls.open_content, calls.read_file), (0, 1));
}

/// `> file` works while jj-daemon does not.
#[test]
fn a_file_is_emptied_without_jj_daemon() {
    let files = Files::new();
    let down = || VfsError::unavailable("down");
    files.f.daemon.fake.inject_error(Rpc::StatFile, down());
    files.f.daemon.fake.inject_error(Rpc::ReadFile, down());
    let untold = files.open(UNTOLD);
    ready(untold.start_set(AttrChanges {
        size: Some(0),
        ..Default::default()
    }))
    .unwrap();
    assert_eq!(untold.read(), b"");

    let told = files.ino(TOLD);
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let flags = OpenFlags::new(libc::O_WRONLY | libc::O_TRUNC);
    let fh = ws.open(op, told, flags).unwrap().fh;
    assert_eq!(ready(ws.write(op, told, fh, 0, b"new", flags)).unwrap(), 3);
    assert_eq!(files.open_ino(told).read(), b"new");
}

/// jj records neither times nor these mode bits.
#[test]
fn what_jj_does_not_record_is_no_change() {
    let mut files = Files::new();
    let file = files.open(TOLD);
    let time = UNIX_EPOCH + Duration::from_secs(1_000_000);
    let attr = file
        .set(AttrChanges {
            perm: Some(0o600),
            atime: Some(TimeOrNow::SpecificTime(time)),
            mtime: Some(TimeOrNow::SpecificTime(time)),
            ..Default::default()
        })
        .unwrap();
    assert_eq!((attr.perm, attr.atime, attr.mtime), (0o600, time, time));
    assert!(attr.ctime > time);
    // To the size it has: only the times move.
    let attr = file.truncate(10).unwrap();
    assert!(attr.mtime > time);
    // Stored already, for a restart.
    let tree = files.f.states.file(file.ino).unwrap().tree_file().unwrap();
    let times = files.overlay.clean_times();
    let stored = times.get(&tree.origin_path, &tree.file_id, false);
    assert_eq!(stored, Some(attr.mtime));
    assert_eq!(file.attr(), attr);
    assert!(!file.is_changed());
    files.assert_untouched();
    // They stay when it changes.
    file.write(0, b"x").unwrap();
    assert_eq!((file.attr().perm, file.attr().atime), (0o600, time));
}

/// The core passes only the lower nine bits on.
#[test]
fn a_chmod_keeps_every_bit() {
    let files = Files::new();
    let file = files.open(TOLD);
    for mode in [0o4755, 0o2711, 0o1644, 0o7777, 0o644] {
        assert_eq!(file.chmod(mode).unwrap().perm, mode);
        assert_eq!(file.attr().perm, mode, "{mode:o}");
    }
    let run = files.open(RUN);
    assert_eq!(run.chmod(0o4755).unwrap().perm, 0o4755);
    assert!(!run.is_changed());
    // Nothing of it is left for the next one that has no mode of its own.
    run.write(0, b"x").unwrap();
    let time = Some(TimeOrNow::Now);
    let changes = AttrChanges {
        mtime: time,
        ..Default::default()
    };
    assert_eq!(run.set(changes).unwrap().perm, 0o4755);
    assert_eq!(run.read(), b"x123456789");
}

#[test]
fn chmods_of_one_file_at_the_same_time_do_not_mix() {
    let files = Files::new();
    let file = files.open(TOLD);
    file.write(0, b"x").unwrap();
    std::thread::scope(|scope| {
        for special in [0o1000, 0o2000, 0o4000, 0] {
            let file = &file;
            scope.spawn(move || {
                for low in 0..100 {
                    let mode = special | 0o600 | (low % 8);
                    assert_eq!(file.chmod(mode).unwrap().perm, mode);
                }
            });
        }
    });
}

#[test]
fn a_change_that_cannot_be_recorded_changes_nothing() {
    let changes: [fn(&Open) -> VfsResult<()>; 4] = [
        |file| file.write(0, b"new").map(drop),
        |file| file.truncate(0).map(drop),
        |file| file.truncate(3).map(drop),
        |file| file.chmod(0o755).map(drop),
    ];
    for short in [false, true] {
        for change in changes {
            let mut files = Files::new();
            let file = files.open(TOLD);
            let before = file.attr();
            if short {
                files.overlay.short_index_appends(1);
            } else {
                files.overlay.fail_index_appends(1);
            }
            assert_eq!(change(&file).unwrap_err().errno(), libc::ENOSPC);
            assert_eq!(file.attr(), before);
            assert_eq!(file.read(), b"0123456789");
            assert!(!file.is_changed());
            files.assert_untouched();
            change(&file).unwrap();
            assert!(file.is_changed());
        }
    }
}

#[test]
fn a_chmod_of_a_changed_file_that_cannot_be_recorded_changes_nothing() {
    let files = Files::new();
    let file = files.open(TOLD);
    file.write(0, b"x").unwrap();
    let (before, index) = (file.attr(), files.index());
    files.overlay.fail_index_appends(1);
    assert_eq!(file.chmod(0o4755).unwrap_err().errno(), libc::ENOSPC);
    assert_eq!(file.attr(), before);
    assert_eq!(files.index(), index);

    // The size is too large for any file, and comes after the record.
    let last = |index: String| index.lines().last().unwrap().to_owned();
    let changes = AttrChanges {
        size: Some(u64::MAX),
        perm: Some(0o4755),
        ..Default::default()
    };
    file.set(changes).unwrap_err();
    let after = file.attr();
    assert_eq!((after.size, after.perm), (before.size, before.perm));
    file.chmod(0o644).unwrap();
    let plain = last(files.index());
    file.set(changes).unwrap_err();
    assert_eq!(last(files.index()), plain);
    // Of a file of the tree, too.
    let other = files.open(RUN);
    let before = other.attr();
    let changes = AttrChanges {
        perm: Some(0o644),
        ..changes
    };
    other.set(changes).unwrap_err();
    assert_eq!(other.attr().perm, before.perm);
    assert_eq!(other.read(), b"0123456789");
    assert!(last(files.index()).contains("755"), "{}", files.index());
}

#[test]
fn content_that_does_not_come_changes_nothing() {
    let mut files = Files::new();
    let file = files.open(TOLD);
    let fake = &files.f.daemon.fake;
    fake.inject_error(Rpc::ReadFile, VfsError::unavailable("down"));
    let error = file.write(0, b"new").unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::Unavailable);
    files.assert_untouched();
    files.f.daemon.fake.clear_error(Rpc::ReadFile);
    // It stands for reads only.
    file.write(0, b"new").unwrap();
    assert_eq!(file.read(), b"new3456789");
}

/// Fewer bytes than the tree says would be a file cut short.
#[test]
fn content_of_the_wrong_length_changes_nothing() {
    for size in [9, 11] {
        let mut files = Files::new();
        let f = &files.f;
        let tree = TreeFile {
            size: Some(size),
            ..f.tree_file("wrong", b"0123456789", true)
        };
        let staged = f.states.stage_file(InodeId::ROOT, tree).unwrap();
        let file = files.open_ino(staged.publish(&f.op.user));
        assert_eq!(file.write(0, b"new").unwrap_err().errno(), libc::EIO);
        assert!(!file.is_changed());
        files.assert_untouched();
    }
}

#[test]
fn a_change_that_is_given_up_leaves_nothing() {
    for name in [TOLD, LARGE] {
        let mut files = Files::new();
        let file = files.open(name);
        let hold = files.f.daemon.hold(|_, _| true);
        let write = pending(file.start_write(0, b"new"));
        let cancel = write.canceller();
        let written = start(write);
        hold.wait_for(1);
        // Others are not held up, and see what there is.
        assert_eq!(files.open(RUN).attr().size, 10);
        assert_eq!(soon(&start_attr(&file)).unwrap().perm, 0o644);
        cancel();
        assert_cancelled(soon(&written));
        assert!(!file.is_changed());
        files.assert_untouched();
    }
}

fn start_attr(file: &Open) -> std::sync::mpsc::Receiver<VfsResult<BackendAttr>> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let file = file.clone();
    std::thread::spawn(move || sender.send(Ok(file.attr())));
    receiver
}

/// The handle is closed while the content is on its way.
#[test]
fn a_write_whose_handle_closes_changes_nothing() {
    let mut files = Files::new();
    let file = files.open(TOLD);
    let hold = files.f.daemon.hold(|_, _| true);
    let written = start(pending(file.start_write(0, b"new")));
    hold.wait_for(1);
    let (ws, op) = (&files.f.workspace, &files.f.op);
    ws.release(op, file.ino, file.fh).unwrap();
    drop(hold);
    assert_eq!(soon(&written).unwrap_err().errno(), libc::EBADF);
    files.assert_untouched();
}

#[test]
fn writes_at_the_same_time_fetch_the_content_once_and_all_count() {
    let files = Files::new();
    let file = files.open(TOLD);
    let hold = files.f.daemon.hold(|_, _| true);
    let writes: Vec<_> = (0..10)
        .map(|at| start(pending(file.start_write(at, b"x"))))
        .collect();
    hold.wait_for(1);
    drop(hold);
    for write in &writes {
        assert_eq!(soon(write).unwrap(), 1);
    }
    assert_eq!(file.read(), b"xxxxxxxxxx");
    assert_eq!(files.f.daemon.fake.calls().read_file, 1);
    assert_eq!(files.bytes_files(), 1);
}

/// The kernel hears where each write was, also if another one of the same file
/// ends before anybody has looked.
#[test]
fn each_write_tells_its_own_place() {
    let files = Files::new();
    let file = files.open(TOLD);
    let write = |fh, offset, flags| {
        let place = WrittenTo::default();
        let (ws, op) = (&files.f.workspace, &files.f.op);
        let flags = OpenFlags::new(libc::O_RDWR | flags);
        let reply = ws.write_and_note(op, (file.ino, fh), offset, b"abc", flags, &place);
        (place, reply)
    };
    let hold = files.f.daemon.hold(|_, _| true);
    let (append, first) = write(file.fh, 1, libc::O_APPEND);
    let (plain, second) = write(file.fh, 4, 0);
    let (first, second) = (start(pending(first)), start(pending(second)));
    hold.wait_for(1);
    assert_eq!((append.get(), plain.get()), (None, None));
    drop(hold);
    assert_eq!(soon(&first).unwrap(), 3);
    assert_eq!(soon(&second).unwrap(), 3);
    assert_eq!((append.get(), plain.get()), (Some(13), Some(7)));
    // On the same thread, and this one does not reach the file.
    let (last, reply) = write(file.fh, 0, 0);
    reply.wait().unwrap();
    let (refused, reply) = write(FileHandle::new(12345), 0, 0);
    reply.wait().unwrap_err();
    assert_eq!((last.get(), refused.get()), (Some(3), None));
}

/// Nor that of one which panicked.
#[test]
fn a_refused_write_does_not_tell_the_place_of_an_earlier_one() {
    let files = Files::new();
    let file = files.open(TOLD);
    let (ws, op) = (&files.f.workspace, &files.f.op);
    leave_written_to(7);
    let place = WrittenTo::default();
    let nowhere = (file.ino, FileHandle::new(12345));
    let flags = OpenFlags::new(libc::O_RDWR);
    let reply = ws.write_and_note(op, nowhere, 0, b"abc", flags, &place);
    reply.wait().unwrap_err();
    assert_eq!(place.get(), None);
}

/// The kernel drops a page of a mapping whose write is refused, so an error
/// that jj-daemon would not give any more costs what a program stored.
#[test]
fn a_change_does_not_take_the_failure_of_a_fetch_before_it() {
    type Change = fn(&Open) -> VfsResult<()>;
    let changes: [Change; 2] = [
        |file| file.write(0, b"x").map(drop),
        |file| file.truncate(5).map(drop),
    ];
    for fails_first in changes {
        for change in changes {
            let files = Files::new();
            let file = files.open(TOLD);
            let fake = &files.f.daemon.fake;
            fake.inject_error(Rpc::ReadFile, VfsError::unavailable("away"));
            fails_first(&file).unwrap_err();
            fake.clear_error(Rpc::ReadFile);
            change(&file).unwrap();
            assert_eq!(files.bytes_files(), 1);
        }
    }
}

/// The fetch began before the second change came, so jj-daemon may be back.
#[test]
fn a_change_that_waited_for_a_failed_fetch_asks_once_more() {
    let files = Files::new();
    let file = files.open(TOLD);
    let fake = &files.f.daemon.fake;
    fake.inject_error(Rpc::ReadFile, VfsError::unavailable("away"));
    let hold = files.f.daemon.hold(|_, _| true);
    let first = start(pending(file.start_write(0, b"x")));
    hold.wait_for(1);
    // The answer to the first one is made already.
    fake.clear_error(Rpc::ReadFile);
    let second = start(pending(file.start_write(1, b"y")));
    std::thread::sleep(Duration::from_millis(100));
    drop(hold);
    soon(&first).unwrap_err();
    assert_eq!(soon(&second).unwrap(), 1);
    assert_eq!(file.read(), b"0y23456789");
}

/// Else each one would wait for a deadline of its own, one after the other.
#[test]
fn changes_that_wait_together_share_a_failure() {
    let files = Files::new();
    let file = files.open(TOLD);
    let fake = &files.f.daemon.fake;
    fake.inject_error(Rpc::ReadFile, VfsError::unavailable("away"));
    let hold = files.f.daemon.hold(|_, _| true);
    let writes: Vec<_> = (0..10)
        .map(|at| start(pending(file.start_write(at, b"x"))))
        .collect();
    hold.wait_for(1);
    std::thread::sleep(Duration::from_millis(200));
    drop(hold);
    for write in &writes {
        soon(write).unwrap_err();
    }
    let calls = fake.calls().read_file;
    // The first fetch, and one that began when all of them were there.
    assert!(calls <= 2, "{calls} calls");
    assert_eq!(files.bytes_files(), 0);
}

/// Between the fetch for one change and that change, another one is made.
#[test]
fn what_was_fetched_for_an_older_content_is_not_used() {
    let files = Files::new();
    let file = files.open(TOLD);
    let once = AtomicBool::new(true);
    let other = file.clone();
    files.f.daemon.meanwhile(move || {
        if once.swap(false, Ordering::SeqCst) {
            other.truncate(0).unwrap();
        }
    });
    file.write(2, b"x").unwrap();
    assert_eq!(file.read(), b"\0\0x");
    assert_eq!(files.bytes_files(), 1);
}

/// The bytes fetched for a change of the old content are here when a checkout
/// replaces it.
#[test]
fn bytes_of_replaced_content_never_become_a_change() {
    let files = Files::new();
    let file = files.open(TOLD);
    let state = files.f.states.file(file.ino).unwrap();
    let ChangePlan::Content(plan) = state.plan_change(None, state.now().unwrap()).unwrap() else {
        panic!("the content is here");
    };
    let request = CancellationToken::new();
    let source = files.f.workspace.source.for_request(&request);
    let held = state.fetch_change(plan, &source, &files.overlay, || true);
    assert!(held.as_ref().unwrap().is_some());
    state.replace(files.f.tree_file("new", b"another one", true));
    file.write(0, b"X").unwrap();
    assert_eq!(file.read(), b"Xnother one");
    drop(held);
    assert_eq!(files.bytes_files(), 1);
}

/// The new bytes file has its length before the record. A cut that failed
/// after that would show although it was refused.
#[test]
fn a_cut_cannot_fail_after_its_record() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    for size in [0, 4] {
        let files = Files::new();
        let file = files.open(TOLD);
        let data = files.state.path().join("overlay/data");
        let set_mode = move |mode| {
            for entry in std::fs::read_dir(&data).unwrap() {
                let mode = std::fs::Permissions::from_mode(mode);
                std::fs::set_permissions(entry.unwrap().path(), mode).unwrap();
            }
        };
        let close = set_mode.clone();
        files.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point == "change:recorded" {
                close(0);
            }
        })));
        assert_eq!(file.truncate(size).unwrap().size, size);
        set_mode(0o600);
        assert_eq!(file.read(), &b"0123456789"[..size as usize]);
    }
}

#[test]
fn a_read_does_not_wait_for_bytes_that_are_gone() {
    let files = Files::new();
    let file = files.open(TOLD);
    let hold = files.f.daemon.hold(|_, _| true);
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let read = start(pending(ws.read(op, file.ino, file.fh, 0, 10)));
    hold.wait_for(1);
    file.truncate(0).unwrap();
    assert_eq!(soon(&read).unwrap(), b"");
    drop(hold);
}

/// The one that fetches is given up, and the next in line has nobody any more.
#[test]
fn a_write_that_waited_and_whose_handle_closed_fetches_nothing() {
    let mut files = Files::new();
    let (first, second) = (files.open(TOLD), files.open(TOLD));
    let hold = files.f.daemon.hold(|_, _| true);
    let write = pending(first.start_write(0, b"new"));
    let cancel = write.canceller();
    let write = start(write);
    hold.wait_for(1);
    let waits = start(pending(second.start_write(0, b"new")));
    let (ws, op) = (&files.f.workspace, &files.f.op);
    ws.release(op, second.ino, second.fh).unwrap();
    cancel();
    assert_cancelled(soon(&write));
    assert_eq!(soon(&waits).unwrap_err().errno(), libc::EBADF);
    assert_eq!(files.f.daemon.fake.calls().read_file, 1);
    files.assert_untouched();
}

/// A read that has fetched the old bytes looks again.
#[test]
fn a_read_shows_a_change_that_was_answered_before() {
    let files = Files::new();
    let file = files.open(TOLD);
    let once = AtomicBool::new(true);
    let other = file.clone();
    files.f.daemon.meanwhile(move || {
        if once.swap(false, Ordering::SeqCst) {
            // These need no fetch, which would wait for the one of the read.
            other.truncate(0).unwrap();
            other.write(0, b"new").unwrap();
        }
    });
    assert_eq!(file.read(), b"new");
}

/// If the old content comes back with a checkout, it must look new.
#[test]
fn a_change_leaves_no_time_of_the_old_content() {
    let files = Files::new();
    let file = files.open(TOLD);
    let tree = files.f.states.file(file.ino).unwrap().tree_file().unwrap();
    let stored = || {
        let times = files.overlay.clean_times();
        times.get(&tree.origin_path, &tree.file_id, tree.executable)
    };
    let once = AtomicBool::new(true);
    let other = file.clone();
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "time:shown" && once.swap(false, Ordering::SeqCst) {
            other.truncate(0).unwrap();
        }
    })));
    file.attr();
    assert!(file.is_changed());
    assert_eq!(stored(), None);

    let files = Files::new();
    let file = files.open(TOLD);
    file.attr();
    let times = files.overlay.clean_times();
    assert!(times.get(&tree.origin_path, &tree.file_id, false).is_some());
    file.write(0, b"x").unwrap();
    assert_eq!(times.get(&tree.origin_path, &tree.file_id, false), None);
}

/// A clock that the test sets, ahead of the one of the kernel.
struct Set(Mutex<SystemTime>);

impl Set {
    fn set(&self, now: SystemTime) {
        *self.0.lock().unwrap() = now;
    }
}

impl Clock for Set {
    fn now(&self) -> SystemTime {
        *self.0.lock().unwrap()
    }
}

/// The time that the kernel gives a write is of a coarser clock, so it can be
/// before the one that a look has just shown. A restart shows what the bytes
/// file has.
#[test]
fn the_first_write_to_a_file_of_the_tree_keeps_no_time_before_the_one_seen() {
    let ahead = SystemTime::now() + Duration::from_secs(1000);
    let changed = |is_seen: bool, pause: Duration| {
        let clock = Arc::new(Set(Mutex::new(ahead)));
        let files = Files::by(clock.clone());
        let file = files.open(TOLD);
        if is_seen {
            assert_eq!(file.attr().mtime, ahead);
        }
        clock.set(ahead + pause);
        file.write(0, b"x").unwrap();
        let data = files.state.path().join("overlay/data");
        let mut data = std::fs::read_dir(data).unwrap();
        let bytes = data.next().unwrap().unwrap();
        assert!(data.next().is_none());
        bytes.metadata().unwrap().modified().unwrap()
    };
    let soon = Duration::from_micros(300);
    assert_eq!(changed(true, soon), ahead + soon);
    // The kernel's clock is ahead of the look by then, or nobody looked. So the
    // write costs no further call.
    assert!(changed(true, Duration::from_millis(20)) < ahead);
    assert!(changed(false, soon) < ahead);
}

/// Once the clock of the kernel is past the look, its times will do.
#[test]
fn a_write_costs_no_further_call_once_the_kernel_is_past_the_look() {
    let behind = SystemTime::now() - Duration::from_secs(1000);
    let files = Files::by(Arc::new(Set(Mutex::new(behind))));
    let file = files.open(TOLD);
    assert_eq!(file.attr().mtime, behind);
    let kept = || {
        file.write(0, b"x").unwrap();
        let data = files.state.path().join("overlay/data");
        let bytes = std::fs::read_dir(data).unwrap().next().unwrap().unwrap();
        bytes.metadata().unwrap().modified().unwrap()
    };
    // Nobody knows before the first one.
    assert_eq!(kept(), behind);
    assert!(kept() > behind + Duration::from_secs(500));
}

/// Nobody can set the time of the last change of the status, so it is one of
/// the coarser clock.
#[test]
fn a_restart_shows_no_status_change_from_before_the_look() {
    use std::os::unix::fs::MetadataExt as _;

    // Only counts if the kernel gave the write a time from before the look,
    // which a pause of the test can prevent.
    let tried = || {
        let clock = Arc::new(Set(Mutex::new(UNIX_EPOCH)));
        let files = Files::by(clock.clone());
        let file = files.open(TOLD);
        let ahead = SystemTime::now() + Duration::from_millis(15);
        clock.set(ahead);
        assert_eq!(file.attr().ctime, ahead);
        file.write(0, b"x").unwrap();
        let data = files.state.path().join("overlay/data");
        let bytes = std::fs::read_dir(data).unwrap().next().unwrap().unwrap();
        let mut again = LocalFile::new_empty(bytes.path(), 1, 0o644);
        again.local.unwritten = false;
        again.take_times_of_bytes().unwrap();
        // As a file that the tree does not have, or has elsewhere.
        let (ino, lost) = (INodeNo::from(InodeId::new(99)), files.overlay.lost_dir());
        let mut new = LocalFile::restored_overlay(bytes.path(), false, None, ino, lost, false);
        new.local.unwritten = false;
        let after = [again, new].map(|mut file| file.shown_attr(&RealClock).unwrap().ctime);
        let changed = bytes.metadata().unwrap();
        let changed = Duration::new(changed.ctime() as _, changed.ctime_nsec() as _);
        let changed = SystemTime::UNIX_EPOCH + changed;
        (changed < ahead).then(|| (ahead, file.attr().ctime, after))
    };
    let (seen, now, after) = (0..100).find_map(|_| tried()).unwrap();
    assert!(now >= seen, "{now:?} after {seen:?}");
    assert_eq!(after, [now; 2], "after a restart");
}

/// A program can set an older `mtime` right after a look. The time of the last
/// change of the status goes on from what the look has shown.
#[test]
fn an_older_time_that_a_program_sets_takes_no_status_change_back() {
    let old = UNIX_EPOCH + Duration::from_secs(1000);
    // Only counts if the clock of the kernel was behind the look to the end,
    // which a pause of the test can prevent.
    let tried = || {
        let clock = Arc::new(Set(Mutex::new(UNIX_EPOCH)));
        let files = Files::by(clock.clone());
        let file = files.open(TOLD);
        let ahead = SystemTime::now() + Duration::from_millis(15);
        clock.set(ahead);
        file.write(0, b"x").unwrap();
        let seen = file.attr();
        let changes = AttrChanges {
            mtime: Some(TimeOrNow::SpecificTime(old)),
            ..Default::default()
        };
        let set = file.set(changes).unwrap();
        let now = file.attr();
        assert_eq!((set.mtime, now.mtime), (old, old));
        // What follows is not before that look either, also after a restart.
        file.write(0, b"y").unwrap();
        let data = files.state.path().join("overlay/data");
        let bytes = std::fs::read_dir(data).unwrap().next().unwrap().unwrap();
        let kept = bytes.metadata().unwrap().modified().unwrap();
        let is_behind = SystemTime::now() < ahead;
        is_behind.then_some((seen.ctime, set.ctime, now.ctime, kept))
    };
    let (seen, set, now, kept) = (0..100).find_map(|_| tried()).unwrap();
    assert!(set >= seen && now >= set, "{set:?}, {now:?} after {seen:?}");
    assert!(kept >= now, "{kept:?} kept after {now:?}");
}

/// The kernel can stamp a write a tick later than jjfsd did, and then the file
/// shows that. But never instead of a time that a program has set.
#[test]
fn a_time_that_a_program_sets_is_not_taken_for_one_of_the_kernel() {
    let files = Files::by(Arc::new(CoarseClock));
    let file = files.open(TOLD);
    file.write(0, b"x").unwrap();
    let written = file.attr().mtime;
    let data = files.state.path().join("overlay/data");
    let bytes = std::fs::read_dir(data).unwrap().next().unwrap().unwrap();
    assert_eq!(bytes.metadata().unwrap().modified().unwrap(), written);
    for earlier in [1, 5, 15] {
        let set = written - Duration::from_millis(earlier);
        let changes = AttrChanges {
            mtime: Some(TimeOrNow::SpecificTime(set)),
            ..Default::default()
        };
        assert_eq!(file.set(changes).unwrap().mtime, set);
        assert_eq!(file.attr().mtime, set);
        assert_eq!(bytes.metadata().unwrap().modified().unwrap(), set);
        // As the kernel would have it with a later write, which nobody saw.
        let handle = File::options().write(true).open(bytes.path()).unwrap();
        handle.set_modified(written).unwrap();
        assert_eq!(file.chmod(0o600).unwrap().mtime, set);
        assert_eq!(bytes.metadata().unwrap().modified().unwrap(), set);
    }
}

/// Which side failed decides what the application hears: a full disk is one,
/// and a copy of jj-daemon that is too short is `EIO`.
#[tokio::test]
async fn a_copy_tells_which_side_failed() {
    let (from, to) = (descriptor(b"short"), tempfile::tempfile().unwrap());
    let copied = super::copy(&from, &to, 6).await;
    assert!(matches!(copied, Err(super::CopyFailed::From(_))));
    let copied = super::copy(&from, &descriptor(b""), 5).await;
    assert!(matches!(copied, Err(super::CopyFailed::To(_))));
    assert!(super::copy(&from, &to, 5).await.is_ok());
}

#[test]
fn an_append_goes_to_the_end_of_the_file() {
    for name in [TOLD, UNTOLD] {
        let files = Files::new();
        let file = files.open(name);
        assert_eq!(file.append(b"").unwrap(), 0);
        assert!(!file.is_changed(), "{name}");
        assert_eq!(file.append(b"ab").unwrap(), 2);
        assert_eq!(file.read(), b"0123456789ab", "{name}");
        file.write(14, b"x").unwrap();
        file.append(b"cd").unwrap();
        assert_eq!(file.read(), b"0123456789ab\0\0xcd", "{name}");
        file.truncate(1).unwrap();
        file.append(b"e").unwrap();
        assert_eq!(file.read(), b"0e", "{name}");
        // No offset means that by accident.
        for offset in [i64::MAX as u64, u64::MAX] {
            let error = file.write(offset, b"x").unwrap_err();
            assert_eq!(error.errno(), libc::EFBIG);
        }
        assert_eq!(file.read(), b"0e", "{name}");
    }
}

/// The end is that of the moment it is written, not of the request.
#[test]
fn an_append_that_had_to_wait_finds_the_new_end() {
    let files = Files::new();
    let (file, other) = (files.open(TOLD), files.open(TOLD));
    // It has to wait, and goes on only once the others are done.
    let append = pending(file.start_append(b"|appended"));
    other.truncate(0).unwrap();
    other.write(0, b"other").unwrap();
    assert_eq!(soon(&start(append)).unwrap(), 9);
    assert_eq!(file.read(), b"other|appended");
}

/// Then it no longer needs the old bytes, and starts at 0.
#[test]
fn an_append_waits_no_longer_once_the_file_is_cut() {
    let files = Files::new();
    let (file, other) = (files.open(TOLD), files.open(TOLD));
    let hold = files.f.daemon.hold(|_, _| true);
    let append = start(pending(file.start_append(b"|appended")));
    hold.wait_for(1);
    other.truncate(0).unwrap();
    assert_eq!(soon(&append).unwrap(), 9);
    drop(hold);
    assert_eq!(file.read(), b"|appended");
}

/// Beside writes in place, which must not move the end either.
#[test]
fn appends_at_the_same_time_keep_every_record() {
    const THREADS: usize = 8;
    const RECORDS: usize = 100;
    let files = Files::new();
    let first = files.open(TOLD);
    let begin = std::sync::Barrier::new(THREADS + 1);
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let (begin, file) = (&begin, files.open(TOLD));
            scope.spawn(move || {
                begin.wait();
                for record in 0..RECORDS {
                    let record = format!("{thread}:{record:03}|");
                    assert_eq!(file.append(record.as_bytes()).unwrap(), 6);
                }
            });
        }
        begin.wait();
        for _ in 0..RECORDS {
            first.write(0, b"in place!!").unwrap();
        }
    });
    let read = String::from_utf8(first.read()).unwrap();
    let mut records: Vec<_> = read
        .strip_prefix("in place!!")
        .unwrap()
        .split_terminator('|')
        .collect();
    assert_eq!(records.len(), THREADS * RECORDS);
    // Those of one thread are in order.
    records.sort_by_key(|record| record.split_once(':').unwrap().0);
    let expected = (0..THREADS).flat_map(|t| (0..RECORDS).map(move |r| format!("{t}:{r:03}")));
    assert!(records.into_iter().eq(expected));
}

/// How often the data directory and the index were flushed.
fn flushes(files: &Files) -> (usize, usize) {
    files.overlay.overlay_syncs()
}

#[test]
fn an_fsync_flushes_what_a_changed_file_needs() {
    let files = Files::new();
    let file = files.open(TOLD);
    // Nothing of a file of the tree is here.
    ready(file.start_sync(false)).unwrap();
    assert_eq!(flushes(&files), (0, 0));
    file.write(0, b"X").unwrap();
    for (n, datasync) in [(1, false), (2, true)] {
        file.start_sync(datasync).wait().unwrap();
        assert_eq!(flushes(&files), (n, n));
    }
    // The names of a directory, and of a workspace without a state directory.
    let (ws, op) = (&files.f.workspace, &files.f.op);
    let flags = OpenFlags::new(libc::O_RDONLY);
    let root = ws.opendir(op, InodeId::ROOT, flags).wait().unwrap();
    ws.fsyncdir(op, root.directory_handle).wait().unwrap();
    assert_eq!(flushes(&files), (3, 3));
    let bare = super::super::test_support::fixture();
    let root = bare.workspace.opendir(&bare.op, InodeId::ROOT, flags);
    let root = root.wait().unwrap().directory_handle;
    ready(bare.workspace.fsyncdir(&bare.op, root)).unwrap();
}

#[test]
fn an_fsync_needs_the_handle_of_the_file() {
    let files = Files::new();
    let (file, other) = (files.open(TOLD), files.open(RUN));
    file.write(0, b"X").unwrap();
    let wrong = Open {
        fh: other.fh,
        ..file.clone()
    };
    assert_eq!(wrong.sync().unwrap_err().errno(), libc::EBADF);
    assert_eq!(flushes(&files), (0, 0));
}

/// No lock is held while the disk works: the file, and all others, can be read
/// and changed.
#[test]
fn a_slow_fsync_holds_up_nobody() {
    let files = Files::new();
    let (file, other) = (files.open(TOLD), files.open(RUN));
    file.write(0, b"X").unwrap();
    let during = Arc::new(AtomicBool::new(false));
    let (one, two, done) = (file.clone(), other.clone(), during.clone());
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "sync:taken" {
            // The guard of the workspace, too, which would stop a checkout.
            HeldLock::check_none();
            let (one, two) = (one.clone(), two.clone());
            let (sender, changes) = std::sync::mpsc::channel();
            let change = move || {
                one.write(1, b"Y")?;
                one.chmod(0o755)?;
                two.write(0, b"Z")?;
                Ok(one.read())
            };
            std::thread::spawn(move || sender.send(change()));
            assert_eq!(soon(&changes).unwrap(), b"XY23456789");
            done.store(true, Ordering::SeqCst);
        }
    })));
    let sync = pending(file.start_sync(false));
    soon(&start(sync)).unwrap();
    assert!(during.load(Ordering::SeqCst));
    assert_eq!(flushes(&files), (1, 1));
}

/// A checkout ends the requests that hold it up. One for the size must not ask
/// again, for that would hold it up as long.
#[test]
fn a_getattr_that_a_checkout_ends_does_not_ask_again() {
    let files = Files::new();
    let ino = files.ino(UNTOLD);
    let hold = files.f.daemon.hold(|rpc, _| rpc == Rpc::StatFile);
    let attr = start(pending(files.f.workspace.getattr(&files.f.op, ino)));
    hold.wait_for(1);
    let ended = files.f.states.file(ino).unwrap().end_waits().unwrap();
    assert_eq!(ended.as_deref(), Some(UNTOLD));
    assert_eq!(soon(&attr).unwrap_err().errno(), libc::EIO);
    // Who comes after that asks.
    files.f.daemon.nothing_held();
    let attr = files.f.workspace.getattr(&files.f.op, ino).wait();
    assert_eq!(attr.unwrap().attr.size, 10);
}

/// What cannot be flushed is an error of this fsync. A later one tries again.
#[test]
fn an_fsync_that_fails_says_so() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let files = Files::new();
    let file = files.open(TOLD);
    file.write(0, b"X").unwrap();
    let data = files.state.path().join("overlay/data");
    let set_mode = |mode| {
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // Searchable, so the file opens, but the directory itself does not.
    set_mode(0o300);
    assert_eq!(file.sync().unwrap_err().errno(), libc::EACCES);
    set_mode(0o700);
    assert_eq!(flushes(&files), (0, 0));
    file.sync().unwrap();
    assert_eq!(flushes(&files), (1, 1));
    // One that is given up before it starts flushes nothing.
    let sync = pending(file.start_sync(false));
    let cancel = sync.canceller();
    cancel();
    assert_cancelled(sync.run());
    assert_eq!(flushes(&files), (1, 1));
}

/// Calls `call`, which must panic. The next time the hook runs, it lets go.
fn panics_at<T>(files: &Files, step: &'static str, call: impl FnOnce() -> T) {
    let armed = AtomicBool::new(true);
    files.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == step && armed.swap(false, Ordering::SeqCst) {
            panic!("on purpose, at {step}");
        }
    })));
    let call = std::panic::AssertUnwindSafe(call);
    assert!(std::panic::catch_unwind(call).is_err(), "{step}");
    files.overlay.set_test_hook(None);
}

/// Everything but changes goes on, and what was answered before stays.
#[test]
fn after_a_panic_in_a_change_every_further_one_is_refused() {
    for step in ["change:kept", "change:recorded"] {
        let files = Files::new();
        let (changed, file, broken) = (files.open(RUN), files.open(UNTOLD), files.open(TOLD));
        changed.write(0, b"before").unwrap();
        panics_at(&files, step, || broken.write(0, b"X"));
        for open in [&changed, &file] {
            let errors = [
                open.write(0, b"x").unwrap_err(),
                open.append(b"x").unwrap_err(),
                open.truncate(0).unwrap_err(),
                open.chmod(0o700).unwrap_err(),
                files.open_truncated(open.ino).unwrap_err(),
            ];
            assert_eq!(errors.map(|error| error.errno()), [libc::EROFS; 5]);
        }
        assert_eq!(changed.read(), b"before6789");
        assert_eq!(file.read(), b"0123456789");
        // Another one can still be opened, looked at and flushed.
        assert_eq!(files.open(UNTOLD).attr().size, 10);
        changed.sync().unwrap();
    }
}

/// The panic comes while the core has the inode locked, and then the core
/// panics at each further use of it. The transport catches that, and the
/// program gets `EIO`. Nobody waits for good, and nothing else is held up.
#[test]
fn after_a_panic_no_reader_of_the_broken_file_waits_for_good() {
    let files = Files::new();
    let (broken, other) = (files.open(TOLD), files.open(RUN));
    let as_the_transport = |call: Box<dyn FnOnce() -> VfsResult<()> + Send>| {
        let (sender, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(call));
            sender.send(matches!(result, Ok(Ok(()))))
        });
        result
    };
    let read = |open: &Open| {
        let open = open.clone();
        as_the_transport(Box::new(move || open.start_read().wait().map(drop)))
    };
    let hold = files.f.daemon.hold(|_, path| path == TOLD);
    let waits = read(&broken);
    hold.wait_for(1);
    panics_at(&files, "change:kept", || broken.truncate(0));
    let later = read(&broken);
    let stat = {
        let broken = broken.clone();
        as_the_transport(Box::new(move || {
            let (ws, op) = (&broken.f.workspace, &broken.f.op);
            ws.getattr(op, broken.ino).wait().map(drop)
        }))
    };
    drop(hold);
    for result in [waits, later, stat] {
        let worked = result.recv_timeout(SOON).expect("it still waits");
        assert!(!worked);
    }
    assert_eq!(other.read(), b"0123456789");
    // The kernel lets go of it, and what comes after that is served, too.
    files.f.workspace.forgotten(broken.ino, 1);
    assert_eq!(files.open(UNTOLD).read(), b"0123456789");
    // A rename has to be alone in the core, also to be refused.
    let change = as_the_transport(Box::new(move || {
        let (ws, op) = (&other.f.workspace, &other.f.op);
        let (root, flags) = (InodeId::ROOT, RenameFlags::empty());
        let renamed = ws.rename(op, root, "a".as_ref(), root, "b".as_ref(), flags);
        renamed.wait()
    }));
    assert!(!change.recv_timeout(SOON).expect("it still waits"));
}
