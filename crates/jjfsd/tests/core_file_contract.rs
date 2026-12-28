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

//! Can jjfsd give create with open, append, sync and last close their
//! guarantees over the unchanged public API of `core_vfs`?
//!
//! * **`core_limit_*`** tests pin what the dispatcher does without the rules of
//!   the consumer. They pass while the limitation exists.
//! * **The other tests** run the consumer of `core_namespace_support::files`
//!   with real files and the real overlay index.
//! * **Races** are stopped at a [`Seam`], where another thread looks or acts.
//!   Where that thread has to be kept out, the test asks for the lock instead
//!   of waiting for it. The tests with free-running threads are in addition.
//! * **Failures** of the disk are injected before the real call. All flushes go
//!   through `Files::sync`, which notes each file the disk took, by its inode
//!   number: so a flush that is left out, comes in another order or is of
//!   another file shows. That it survives a power loss is not shown.
//! * **Passthrough** is not mounted here. What the kernel does with a lent file
//!   is played by a write of the test to the same file.
//! * **Not shown here:** a kernel mount (page cache, dentry cache, `forget`,
//!   interrupts, mappings that outlive a handle), power loss, a disk that fails
//!   a flush by itself, tracked files with a staging file, directories that are
//!   evicted, and permission changes.

mod core_namespace_support;

use std::collections::BTreeSet;
use std::fs;
#[cfg(target_os = "linux")]
use std::io::IoSlice;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use core_namespace_support::Entries;
use core_namespace_support::Seam;
use core_namespace_support::Workspace;
use core_namespace_support::core_limit;
use core_namespace_support::data_dir;
use core_namespace_support::errno;
use core_namespace_support::files::Disk;
use core_namespace_support::files::Done;
use core_namespace_support::files::Files;
use core_namespace_support::files::Residue;
use core_namespace_support::files::Step;
use core_namespace_support::files::Synced;
use core_namespace_support::files::Written;
use core_namespace_support::index_path;
use core_namespace_support::naive::Naive;
use core_namespace_support::naive::Probe;
use core_namespace_support::naive::ProbeFile;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_observer::FsEvent;
use core_vfs::core_vfs::fs_observer::FsEventKind;
use core_vfs::core_vfs::fs_observer::FsObserver;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::vfs_core::LookupResult;
use jjfsd::control::DirtySignal;
use jjfsd::overlay::Overlay;
use jjfsd::overlay_index;
use jjfsd::overlay_index::Persist;
use jjfsd::overlay_index::PersistKind;

const RDWR: i32 = libc::O_RDWR;
const APPEND: i32 = libc::O_RDWR | libc::O_APPEND;
const CREATE: i32 = libc::O_RDWR | libc::O_CREAT;
const EXCLUSIVE: i32 = CREATE | libc::O_EXCL;
const ROOT: InodeId = InodeId::ROOT;

/// `old` has the bytes `old bytes` and a lower number than the empty directory
/// `z`. `link` points at `old`. `clean` is a file of the tree.
fn fixture() -> (tempfile::TempDir, Arc<Workspace>) {
    fixture_with(Vec::new())
}

fn fixture_with(observers: Vec<Arc<dyn FsObserver>>) -> (tempfile::TempDir, Arc<Workspace>) {
    let state = tempfile::tempdir().unwrap();
    let entry = |kind, data: &str, perm| Persist {
        kind,
        data: data.to_owned(),
        perm,
    };
    let file = PersistKind::File { executable: false };
    let entries: Entries = [
        ("link", entry(PersistKind::Symlink, "old", None)),
        ("old", entry(file, "d-old", Some(0o644))),
        ("z", entry(PersistKind::Dir, "", None)),
    ]
    .map(|(path, entry)| (path.to_owned(), entry))
    .into();
    fs::create_dir_all(data_dir(state.path())).unwrap();
    fs::write(data_dir(state.path()).join("d-old"), "old bytes").unwrap();
    overlay_index::rewrite(&index_path(state.path()), &entries).unwrap();
    let ws = Workspace::open_observed(state.path(), &[("clean", b"clean")], observers);
    (state, Arc::new(ws))
}

fn create(ws: &Workspace, name: &str, flags: i32) -> (InodeId, FileHandle) {
    let opened = ws.create_with(ROOT, name, OpenFlags::new(flags)).unwrap();
    assert!(opened.created);
    (opened.ino, opened.fh)
}

fn code<T: std::fmt::Debug>(result: VfsResult<T>) -> i32 {
    result.unwrap_err().errno()
}

/// Runs `f` once, on another thread, when an operation reaches `seam`.
fn at_seam(ws: &Arc<Workspace>, seam: Seam, f: impl Fn(&Workspace) + Send + Sync + 'static) {
    let inner = Arc::downgrade(ws);
    let once = AtomicBool::new(false);
    ws.set_hook(Some(Arc::new(move |at| {
        if at == seam && !once.swap(true, Ordering::SeqCst) {
            let ws = inner.upgrade().unwrap();
            std::thread::scope(|scope| scope.spawn(|| f(&ws)).join().unwrap());
        }
    })));
}

fn is_free(ws: &Workspace, ino: InodeId) -> bool {
    ws.store().get_inode(ino).unwrap().try_lock().is_ok()
}

fn data_files(state: &Path) -> BTreeSet<String> {
    fs::read_dir(data_dir(state))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn recorded(state: &Path) -> Entries {
    overlay_index::load(&index_path(state)).unwrap()
}

// ---------------------------------------------------------------------------
// The dispatcher without the consumer's rules
// ---------------------------------------------------------------------------

fn probe_file(naive: &Naive, name: &'static str) -> (InodeId, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    let file = ProbeFile(name, probe.clone());
    *naive.faults.next_file.lock().unwrap() = Some(Box::new(file));
    let ino = naive.file(Naive::A, name);
    probe.take();
    (ino, probe)
}

/// Notes the kind of every event that the tests here care about.
#[derive(Default)]
struct Heard {
    events: Mutex<Vec<&'static str>>,
    fail_sync: Mutex<Option<i32>>,
}

impl Heard {
    fn take(&self) -> Vec<&'static str> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
}

impl FsObserver for Heard {
    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        let kind = match event.kind {
            FsEventKind::Created { .. } => "created",
            FsEventKind::Removed { .. } => "removed",
            FsEventKind::Open { .. } => "open",
            FsEventKind::Release { .. } => "release",
            FsEventKind::Fsync { .. } => "fsync",
            _ => return Ok(()),
        };
        self.events.lock().unwrap().push(kind);
        match *self.fail_sync.lock().unwrap() {
            Some(code) if kind == "fsync" => Err(errno(code)),
            _ => Ok(()),
        }
    }
}

/// Expected: a create that fails leaves no name. Actual: the child is there for
/// every reader, observers heard of it, and the undo can fail too.
#[test]
fn core_limit_a_create_that_fails_after_mknod_leaves_its_name() {
    core_limit(|| {
        for step in ["getattr", "open"] {
            let heard = Arc::new(Heard::default());
            let naive = Naive::new(vec![heard.clone()]);
            let probe = Arc::new(Probe::default());
            *probe.fail.lock().unwrap() = Some(step);
            let file = ProbeFile("new", probe.clone());
            *naive.faults.next_file.lock().unwrap() = Some(Box::new(file));
            let op = naive.op();
            let mode = FileType::RegularFile.to_mode(0o644);
            let made = naive.core.mknod(&op, Naive::A, "new".as_ref(), mode);
            let ino = naive.find(Naive::A, "new").unwrap();
            if step == "getattr" {
                assert_eq!(code(made), libc::ENOSPC);
            } else {
                made.unwrap();
                // Between the two calls everybody finds it.
                let found = naive.core.lookup(&op, Naive::A, "new".as_ref()).unwrap();
                assert!(matches!(found, LookupResult::Found(_)));
                let opened = naive.core.open(&op, ino, OpenFlags::new(RDWR));
                assert_eq!(code(opened), libc::ENOSPC);
                assert_eq!(heard.take(), ["created"]);
            }
            // The undo is a removal, which may fail for the same reason.
            naive.faults.setattr.store(true, Ordering::SeqCst);
            let undo = naive.core.unlink(&op, Naive::A, "new".as_ref());
            assert_eq!(code(undo), libc::EIO);
            assert!(naive.store().get_inode(ino).is_some(), "{step}");
        }
    });
}

/// `VfsCore::open` answers `EISDIR` for a symlink. Legacy answers `ELOOP`.
#[test]
fn core_limit_a_symlink_opens_with_the_error_of_a_directory() {
    core_limit(|| {
        let naive = Naive::new(Vec::new());
        let op = naive.op();
        let made = naive
            .core
            .symlink(&op, Naive::A, "s".as_ref(), "t".as_ref())
            .unwrap();
        let opened = naive.core.open(&op, made.attr.ino, OpenFlags::new(RDWR));
        assert_eq!(code(opened), libc::EISDIR);
    });
}

/// Two handles with `O_APPEND` and one stale offset: the second record replaces
/// the first. `write` has no argument that says that the write appends.
#[test]
fn core_limit_a_stale_append_offset_overwrites_a_record() {
    core_limit(|| {
        let naive = Naive::new(Vec::new());
        let op = naive.op();
        let ino = naive.file(Naive::A, "log");
        let open = || {
            let opened = naive.core.open(&op, ino, OpenFlags::new(APPEND));
            opened.unwrap().fh
        };
        let (one, two) = (open(), open());
        assert_eq!(naive.core.write(&op, ino, one, 0, b"first\n").unwrap(), 6);
        assert_eq!(naive.core.write(&op, ino, two, 0, b"second\n").unwrap(), 7);
        let bytes = naive.core.read(&op, ino, one, 0, 100).unwrap();
        assert_eq!(bytes, b"second\n");
    });
}

/// `fsync` reports success for a file whose backend was never asked, for a
/// handle that does not exist (it takes none) and for no file at all.
#[test]
fn core_limit_fsync_succeeds_without_asking_the_backend() {
    core_limit(|| {
        let naive = Naive::new(Vec::new());
        let op = naive.op();
        let (ino, probe) = probe_file(&naive, "f");
        let fh = naive.core.open(&op, ino, OpenFlags::new(RDWR)).unwrap().fh;
        naive.core.write(&op, ino, fh, 0, b"x").unwrap();
        naive.core.fsync(&op, ino, false).unwrap();
        assert_eq!(probe.take(), ["open", "write"]);
        naive.core.fsync(&op, InodeId::new(9999), false).unwrap();
        naive.core.fsyncdir(&op, ino, false).unwrap();
    });
}

/// A flush inside an observer is no way out: an observer after it hears of a
/// sync that failed, and one before it hears of it too early.
#[test]
fn core_limit_observers_hear_of_a_sync_that_an_observer_failed() {
    core_limit(|| {
        let flusher = Arc::new(Heard::default());
        *flusher.fail_sync.lock().unwrap() = Some(libc::EDQUOT);
        let (before, after) = (Arc::new(Heard::default()), Arc::new(Heard::default()));
        let naive = Naive::new(vec![before.clone(), flusher, after.clone()]);
        let result = naive.core.fsync(&naive.op(), Naive::A, false);
        assert_eq!(code(result), libc::EDQUOT);
        assert_eq!(before.take(), ["fsync"]);
        assert_eq!(after.take(), ["fsync"]);
    });
}

/// Handles are looked up by number alone: a handle of `one` reads, writes,
/// truncates and closes `two`.
#[test]
fn core_limit_a_handle_works_with_another_inode() {
    core_limit(|| {
        let naive = Naive::new(Vec::new());
        let op = naive.op();
        let core = &naive.core;
        let ((one, first), (two, second)) = (probe_file(&naive, "one"), probe_file(&naive, "two"));
        let fh = core.open(&op, one, OpenFlags::new(RDWR)).unwrap().fh;
        first.take();
        assert_eq!(core.read(&op, two, fh, 0, 10).unwrap(), b"two");
        assert_eq!(core.write(&op, two, fh, 0, b"x").unwrap(), 1);
        let none = None;
        core.setattr(
            &op,
            two,
            none,
            none,
            none,
            Some(0),
            None,
            None,
            None,
            Some(fh),
        )
        .unwrap();
        core.release(&op, two, fh).unwrap();
        let calls = second.take();
        assert_eq!(calls, ["read", "write", "setattr", "getattr", "release"]);
        // `one` never learns that its only handle is gone, and counts it for
        // good.
        assert_eq!(first.take(), [""; 0]);
        assert_eq!(code(core.release(&op, one, fh)), libc::EINVAL);
        let inode = naive.store().get_inode(one).unwrap();
        let inode = inode.lock().unwrap();
        let core_vfs::core_vfs::inode::InodeKind::File { open_count, .. } = &inode.inode_kind
        else {
            panic!("not a file");
        };
        assert_eq!(*open_count, 1);
    });
}

/// A backend that fails its `release` is not asked again, and no observer hears
/// of the close. Counting closes with an observer would keep the file for good.
#[test]
fn core_limit_a_failed_release_is_final_and_silent() {
    core_limit(|| {
        let heard = Arc::new(Heard::default());
        let naive = Naive::new(vec![heard.clone()]);
        let op = naive.op();
        let (ino, probe) = probe_file(&naive, "f");
        let fh = naive.core.open(&op, ino, OpenFlags::new(RDWR)).unwrap().fh;
        *probe.fail.lock().unwrap() = Some("release");
        heard.take();
        assert_eq!(code(naive.core.release(&op, ino, fh)), libc::ENOSPC);
        assert_eq!(code(naive.core.release(&op, ino, fh)), libc::EINVAL);
        assert_eq!(probe.take(), ["open", "release"]);
        assert_eq!(heard.take(), [""; 0]);
    });
}

/// Nothing evicts an inode, and one that is evicted while it is open can never
/// be closed: its backend is not told.
#[test]
fn core_limit_eviction_is_left_to_the_consumer() {
    core_limit(|| {
        let naive = Naive::new(Vec::new());
        let op = naive.op();
        let (ino, probe) = probe_file(&naive, "f");
        let fh = naive.core.open(&op, ino, OpenFlags::new(RDWR)).unwrap().fh;
        naive.core.unlink(&op, Naive::A, "f".as_ref()).unwrap();
        naive.core.release(&op, ino, fh).unwrap();
        assert!(naive.store().get_inode(ino).is_some());

        let fh = naive.core.open(&op, ino, OpenFlags::new(RDWR)).unwrap().fh;
        probe.take();
        naive.store().remove_inode(ino).unwrap();
        assert_eq!(code(naive.core.release(&op, ino, fh)), libc::ENOENT);
        assert_eq!(probe.take(), [""; 0]);
    });
}

// ---------------------------------------------------------------------------
// Create and open
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Fault {
    Step(Step, i32),
    /// The decision itself: the index takes no line, or half of one.
    Append(bool),
}

/// Whatever fails, and even if the bytes file cannot be removed: no name,
/// inode, handle or token. A bytes file that stays is empty and has no record.
/// It goes with the next create, or a restart sets it aside.
#[test]
fn a_failed_create_leaves_nothing_behind() {
    let faults = [
        Fault::Step(Step::MakeBytes, libc::EMFILE),
        Fault::Step(Step::StatBytes, libc::EIO),
        Fault::Append(false),
        Fault::Append(true),
    ];
    for fault in faults {
        for cleanup_fails in [false, true] {
            let made = !matches!(fault, Fault::Step(Step::MakeBytes, _));
            if cleanup_fails && !made {
                continue;
            }
            let context = format!("{fault:?}, cleanup fails: {cleanup_fails}");
            let (state, ws) = fixture();
            let (before, clean) = (ws.dump(), ws.residue());
            let (files, index) = (data_files(state.path()), recorded(state.path()));
            let want = match fault {
                Fault::Step(step, code) => {
                    ws.fail(step, code);
                    code
                }
                Fault::Append(short) => {
                    ws.fail_append(short);
                    libc::ENOSPC
                }
            };
            if cleanup_fails {
                ws.fail(Step::RemoveBytes, libc::EIO);
            }
            let flags = OpenFlags::new(EXCLUSIVE);
            assert_eq!(code(ws.create_with(ROOT, "new", flags)), want, "{context}");
            assert_eq!(ws.dump(), before, "{context}");
            assert_eq!(ws.lookup(ROOT, "new").unwrap(), None, "{context}");
            assert_eq!(recorded(state.path()), index, "{context}");
            assert!(!ws.is_stopped(), "{context}");
            let left = usize::from(cleanup_fails);
            let residue = Residue {
                undeleted: left,
                ..clean.clone()
            };
            assert_eq!(ws.residue(), residue, "{context}");
            let now = data_files(state.path());
            let stray: Vec<_> = now.difference(&files).collect();
            assert_eq!(stray.len(), left, "{context}");
            for name in stray {
                let bytes = fs::read(data_dir(state.path()).join(name)).unwrap();
                assert_eq!(bytes, b"", "{context}");
            }

            // A restart instead of a retry, on a copy.
            let copy = tempfile::tempdir().unwrap();
            fs::create_dir_all(data_dir(copy.path())).unwrap();
            fs::copy(index_path(state.path()), index_path(copy.path())).unwrap();
            for name in &now {
                let from = data_dir(state.path()).join(name);
                fs::copy(from, data_dir(copy.path()).join(name)).unwrap();
            }
            let root = jjfsd::fake_cas::FakeCas::new().insert_tree(Vec::new());
            let overlay = Overlay::new(copy.path(), root, DirtySignal::new().0).unwrap();
            let names = overlay.take_restored_children("");
            assert!(names.iter().all(|(name, _)| name != "new"), "{context}");
            assert_eq!(names.len(), 3, "{context}");
            assert_eq!(data_files(copy.path()), files, "{context}");

            // The cause is gone: the name is free, and the stray file goes.
            create(&ws, "new", EXCLUSIVE);
            assert_eq!(ws.residue().undeleted, 0, "{context}");
            assert_eq!(data_files(state.path()).len(), files.len() + 1, "{context}");
        }
    }
}

/// The record is written in the `mknod` callback: before it neither the name
/// nor the record is there, after it both survive, and the open adds nothing.
#[test]
fn the_index_record_of_a_create_is_written_before_its_name_shows() {
    let (state, ws) = fixture();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (inner, log) = (Arc::downgrade(&ws), seen.clone());
    let path = state.path().to_owned();
    ws.set_hook(Some(Arc::new(move |seam| {
        let ws = inner.upgrade().unwrap();
        let record = recorded(&path).contains_key("new");
        let root = ws.store().get_inode(ROOT).unwrap();
        // The parent is locked in the callback itself.
        let named = root.try_lock().is_ok_and(|mut root| {
            let (core, op) = ws.ungated();
            let context = core.create_context(op);
            let root = root.try_as_dir_mut().unwrap();
            root.lookup(&context, "new".as_ref()).unwrap().is_some()
        });
        log.lock().unwrap().push((seam, record, named));
    })));
    create(&ws, "new", EXCLUSIVE);
    ws.set_hook(None);
    let want = [
        (Seam::BeforeCommit, false, false),
        (Seam::AfterCommit, true, false),
        (Seam::AfterEdit(1), true, false),
        (Seam::Open, true, true),
        (Seam::AfterDispatch, true, true),
    ];
    assert_eq!(*seen.lock().unwrap(), want);
}

/// A create stopped at each of its seams. A second exclusive create, a lookup,
/// a listing and a snapshot start there and all see the whole child.
#[test]
fn a_race_for_one_name_has_one_winner_and_no_half_made_child() {
    let flags = OpenFlags::new(EXCLUSIVE);
    for seam in [
        Seam::BeforeCommit,
        Seam::AfterCommit,
        Seam::AfterEdit(1),
        Seam::Open,
        Seam::AfterDispatch,
    ] {
        let (state, ws) = fixture();
        let (go, started) = (Arc::new(Barrier::new(5)), Arc::new(AtomicUsize::new(0)));
        let admitted = Arc::new(AtomicBool::new(true));
        std::thread::scope(|scope| {
            let (inner, at) = (go.clone(), started.clone());
            let (gated, log) = (Arc::downgrade(&ws), admitted.clone());
            ws.set_hook(Some(Arc::new(move |now| {
                // Only the first create gets here before the others start.
                if now == seam && at.fetch_add(1, Ordering::SeqCst) == 0 {
                    let open = gated.upgrade().unwrap().admits_a_reader();
                    log.store(open, Ordering::SeqCst);
                    inner.wait();
                }
            })));
            let first = scope.spawn(|| ws.create_with(ROOT, "new", flags));
            let second = scope.spawn(|| {
                go.wait();
                ws.create_with(ROOT, "new", flags)
            });
            let lookup = scope.spawn(|| {
                go.wait();
                let attr = ws.lookup(ROOT, "new").unwrap().unwrap();
                let fh = ws.open_file(attr.ino, RDWR).unwrap();
                assert_eq!(ws.read_at((attr.ino, fh), 0, 10).unwrap(), b"");
                attr
            });
            let listing = scope.spawn(|| {
                go.wait();
                let mut names = Vec::new();
                ws.read(|core, op| {
                    let flags = OpenFlags::new(libc::O_RDONLY);
                    let fh = core.opendir(op, ROOT, flags)?.directory_handle;
                    core.readdir(op, ROOT, fh, 0, &mut |ino, _, _, name| {
                        names.push((name.to_str().unwrap().to_owned(), ino));
                        false
                    })
                })
                .unwrap();
                names
            });
            let snapshot = scope.spawn(|| {
                go.wait();
                ws.dump_gated().unwrap()
            });
            let first = first.join().unwrap().unwrap();
            assert_eq!(code(second.join().unwrap()), libc::EEXIST, "{seam:?}");
            let attr = lookup.join().unwrap();
            assert_eq!((attr.ino, attr.nlink), (first.ino, 1), "{seam:?}");
            let listed = ("new".to_owned(), first.ino);
            assert!(listing.join().unwrap().contains(&listed), "{seam:?}");
            assert_eq!(snapshot.join().unwrap()["new"].ino, first.ino);
        });
        ws.set_hook(None);
        assert!(!admitted.load(Ordering::SeqCst), "{seam:?}");
        assert!(recorded(state.path()).contains_key("new"));
        assert_eq!(data_files(state.path()).len(), 2, "{seam:?}");
    }
}

/// The same without stops, with creates that fail in between.
#[test]
fn creates_of_one_name_never_both_win() {
    let (_state, ws) = fixture();
    let clean = ws.residue();
    for round in 0..60 {
        let name = format!("n{round}");
        let injected = round % 3 == 0;
        if injected {
            ws.fail(Step::StatBytes, libc::EIO);
        }
        let start = Barrier::new(3);
        let codes = std::thread::scope(|scope| {
            let creates = [0, 1].map(|_| {
                scope.spawn(|| {
                    start.wait();
                    let opened = ws.create_with(ROOT, &name, OpenFlags::new(EXCLUSIVE));
                    opened.map_or_else(
                        |error| error.errno(),
                        |opened| {
                            ws.release((opened.ino, opened.fh)).unwrap();
                            0
                        },
                    )
                })
            });
            scope.spawn(|| {
                start.wait();
                if let Some(attr) = ws.lookup(ROOT, &name).unwrap() {
                    let fh = ws.open_file(attr.ino, RDWR).unwrap();
                    ws.release((attr.ino, fh)).unwrap();
                }
            });
            creates.map(|create| create.join().unwrap())
        });
        let lost = if injected { libc::EIO } else { libc::EEXIST };
        assert_eq!(BTreeSet::from(codes), [0, lost].into(), "{round}");
        assert!(ws.lookup(ROOT, &name).unwrap().is_some(), "{round}");
    }
    let inodes = clean.inodes + 60;
    assert_eq!(ws.residue(), Residue { inodes, ..clean });
}

/// `O_CREAT` on a name that is there opens its file. The child has a lower
/// number than its directory, and is locked only after the directory is free:
/// the other order could deadlock with an unlink.
#[test]
fn an_existing_child_is_opened_as_the_flags_say() {
    let (state, ws) = fixture();
    let (old, parent) = (ws.ino("old").unwrap(), ws.ino("z").unwrap());
    assert!(old < parent);
    let name = "low";
    ws.rename((ROOT, "old"), (parent, name), RenameFlags::EMPTY)
        .unwrap();
    let open = |flags| ws.create_with(parent, name, OpenFlags::new(flags));

    assert_eq!(code(open(EXCLUSIVE | libc::O_TRUNC)), libc::EEXIST);
    let files = data_files(state.path());
    let free = Arc::new(Mutex::new(None));
    let log = free.clone();
    at_seam(&ws, Seam::Open, move |ws| {
        *log.lock().unwrap() = Some((is_free(ws, parent), is_free(ws, old)));
    });
    let opened = open(CREATE).unwrap();
    ws.set_hook(None);
    assert_eq!(*free.lock().unwrap(), Some((true, false)));
    assert_eq!((opened.ino, opened.created), (old, false));
    let file = (old, opened.fh);
    assert_eq!(ws.read_at(file, 0, 100).unwrap(), b"old bytes");

    // A truncation that fails gives no handle and keeps the bytes.
    let before = ws.residue();
    ws.fail(Step::Truncate, libc::EDQUOT);
    assert_eq!(code(open(CREATE | libc::O_TRUNC)), libc::EDQUOT);
    assert_eq!(ws.residue(), before);
    assert_eq!(ws.read_at(file, 0, 100).unwrap(), b"old bytes");
    let truncated = open(CREATE | libc::O_TRUNC).unwrap();
    assert_eq!((truncated.ino, truncated.created), (old, false));
    assert_eq!(ws.read_at(file, 0, 100).unwrap(), b"");
    assert_eq!(data_files(state.path()), files);
}

#[test]
fn a_create_on_a_symlink_or_a_directory_opens_nothing() {
    let (_state, ws) = fixture();
    let (before, residue) = (ws.dump(), ws.residue());
    let open = |name: &str, flags| ws.create_with(ROOT, name, OpenFlags::new(flags));
    assert_eq!(code(open("link", EXCLUSIVE)), libc::EEXIST);
    assert_eq!(code(open("link", CREATE | libc::O_TRUNC)), libc::ELOOP);
    assert_eq!(code(open("z", EXCLUSIVE)), libc::EEXIST);
    assert_eq!(code(open("z", CREATE)), libc::EISDIR);
    assert_eq!(ws.dump(), before);
    assert_eq!(ws.residue(), residue);
}

// ---------------------------------------------------------------------------
// Append
// ---------------------------------------------------------------------------

#[test]
fn appends_with_one_stale_offset_keep_every_record() {
    let (state, ws) = fixture();
    let one = create(&ws, "log", EXCLUSIVE | libc::O_APPEND);
    let two = (one.0, ws.open_file(one.0, APPEND).unwrap());
    let put = |file, data: &[u8]| ws.write_at(file, APPEND, 0, data).unwrap();
    let landed = |count, at| Written {
        count,
        at: Some(at),
    };
    assert_eq!(put(one, b"first\n"), landed(6, 0));
    assert_eq!(put(two, b"second\n"), landed(7, 6));
    // The length changes in between, both ways.
    ws.truncate(two, 3).unwrap();
    assert_eq!(put(one, b"third\n"), landed(6, 3));
    ws.truncate(one, 11).unwrap();
    assert_eq!(put(two, b"last\n"), landed(5, 11));
    let want = b"firthird\n\0\0last\n";
    assert_eq!(ws.read_at(one, 0, 100).unwrap(), want);
    assert_eq!(ws.dump()["log"].attr.size, want.len() as u64);
    assert_eq!(Workspace::open(state.path(), &[]).dump()["log"].bytes, want);
}

/// `fcntl` changes the mode of an open handle. Each write request has the
/// flags of that moment.
#[test]
fn the_mode_of_a_write_is_that_of_the_request() {
    let (_state, ws) = fixture();
    let plain = create(&ws, "log", EXCLUSIVE);
    let append = (plain.0, ws.open_file(plain.0, APPEND).unwrap());
    let read = || ws.read_at(plain, 0, 100).unwrap();
    let at = |file, flags, offset, data: &[u8]| {
        ws.write_at(file, flags, offset, data).unwrap().at.unwrap()
    };
    assert_eq!(at(plain, RDWR, 0, b"aaaa"), 0);
    // Set later on a handle opened without it.
    assert_eq!(at(plain, APPEND, 0, b"bb"), 4);
    // Removed from a handle opened with it: a write in place.
    assert_eq!(at(append, RDWR, 1, b"XX"), 1);
    assert_eq!(at(append, APPEND, 1, b"cc"), 6);
    assert_eq!(read(), b"aXXabbcc");
}

/// Between the choice of the end and the write no truncation, no other write
/// and no other mode can come in.
#[test]
fn the_end_of_the_file_is_chosen_under_the_lock_of_the_write() {
    let (_state, ws) = fixture();
    let file = create(&ws, "log", EXCLUSIVE);
    let ino = file.0;
    for (seam, want) in [
        // The mode is set and the inode not locked yet.
        (Seam::Armed, (true, false)),
        (Seam::EndChosen, (false, false)),
    ] {
        let seen = Arc::new(Mutex::new(None));
        let log = seen.clone();
        ws.set_hook(None);
        at_seam(&ws, seam, move |ws| {
            let inode = is_free(ws, ino);
            // Asking for the turn needs the inode.
            let turn = inode && ws.write_turn_is_free(ino);
            *log.lock().unwrap() = Some((inode, turn));
        });
        ws.write_at(file, APPEND, 0, b"x").unwrap();
        assert_eq!(*seen.lock().unwrap(), Some(want), "{seam:?}");
    }
}

/// Appends, truncations and writes in place from many threads. Every record is
/// whole, nothing lies between two of them, and none is lost.
#[test]
fn concurrent_appends_are_contiguous_and_complete() {
    const THREADS: usize = 4;
    const RECORDS: usize = 100;
    for truncating in [false, true] {
        let (_state, ws) = fixture();
        let file = create(&ws, "log", EXCLUSIVE);
        ws.write_at(file, RDWR, 0, b"........").unwrap();
        let start = Barrier::new(THREADS + 1);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (ws, start) = (&ws, &start);
                scope.spawn(move || {
                    let own = (file.0, ws.open_file(file.0, RDWR).unwrap());
                    start.wait();
                    for number in 0..RECORDS {
                        let filler = "x".repeat((thread * 7 + number) % 23);
                        let record = format!("<{thread} {number} {filler}>");
                        let written = ws.write_at(own, APPEND, 8, record.as_bytes());
                        assert_eq!(written.unwrap().count as usize, record.len());
                        // The same handle in place, in the head of the file.
                        let head = [b'0' + thread as u8];
                        ws.write_at(own, RDWR, thread as u64, &head).unwrap();
                    }
                    ws.release(own).unwrap();
                });
            }
            start.wait();
            for _ in 0..20 {
                if truncating {
                    ws.truncate(file, 8).unwrap();
                }
            }
        });
        let bytes = ws.read_at(file, 0, 1 << 20).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let (head, records) = text.split_at(8);
        assert_eq!(head, "0123....");
        let mut next = [None; THREADS];
        let mut found = 0;
        for record in records.split_inclusive('>') {
            let inner = record.strip_prefix('<').and_then(|r| r.strip_suffix('>'));
            let mut fields = inner.unwrap_or_else(|| panic!("{record:?}")).split(' ');
            let mut number = || fields.next().unwrap().parse::<usize>().unwrap();
            let (thread, number) = (number(), number());
            let filler = fields.next().unwrap();
            assert_eq!(filler, "x".repeat((thread * 7 + number) % 23));
            // From the first one after a truncation on, none is missing.
            let last = next[thread].replace(number);
            assert!(last.is_none_or(|last| last + 1 == number), "{record}");
            found += 1;
        }
        if !truncating {
            assert_eq!(found, THREADS * RECORDS);
        }
        for last in next.into_iter().flatten() {
            assert_eq!(last, RECORDS - 1);
        }
    }
}

/// The caller hears of every byte that reached the file, and of an error only
/// if there was none.
#[test]
fn partial_and_failed_appends_report_what_reached_the_file() {
    let (_state, ws) = fixture();
    let one = create(&ws, "log", EXCLUSIVE);
    let two = (one.0, ws.open_file(one.0, APPEND).unwrap());
    let put = |file, data: &[u8]| ws.write_at(file, APPEND, 0, data);
    put(one, b"head ").unwrap();

    ws.script_disk([Disk::Takes(3), Disk::Fails(libc::ENOSPC)]);
    let short = put(one, b"abcdef").unwrap();
    assert_eq!((short.count, short.at), (3, Some(5)));
    ws.script_disk([Disk::Fails(libc::ENOSPC)]);
    let (size, durable) = (ws.dump()["log"].attr, ws.is_durable(one.0));
    assert_eq!(code(put(one, b"def")), libc::ENOSPC);
    assert_eq!(
        (ws.dump()["log"].attr, ws.is_durable(one.0)),
        (size, durable)
    );
    // An interrupted call goes on, and a disk that takes little at a time.
    ws.script_disk([Disk::Takes(1), Disk::Fails(libc::EINTR), Disk::Takes(1)]);
    assert_eq!(put(two, b"|two|").unwrap().count, 5);
    // The rest of the short write, sent again, is where the file ends now.
    assert_eq!(put(one, b"def").unwrap().at, Some(13));
    assert_eq!(ws.read_at(one, 0, 100).unwrap(), b"head abc|two|def");
}

/// The kernel appends to a lent file with no lock of ours, here between our
/// choice of the end and our write. Only an append of the file system below
/// keeps both records. The place is unknown then.
#[cfg(target_os = "linux")]
#[test]
fn an_append_beside_the_kernel_loses_nothing() {
    let (state, ws) = fixture();
    let file = create(&ws, "log", EXCLUSIVE);
    ws.write_at(file, APPEND, 0, b"head|").unwrap();
    let lent = ws.lend(file).unwrap();
    let kernel = lent.file.clone();
    at_seam(&ws, Seam::EndChosen, move |_| {
        // What a passthrough write with `O_APPEND` comes down to.
        let flags = rustix::io::ReadWriteFlags::APPEND;
        let data = [IoSlice::new(b"kernel|")];
        rustix::io::pwritev2(&*kernel, &data, 0, flags).unwrap();
    });
    let written = ws.write_at(file, APPEND, 0, b"daemon|").unwrap();
    assert_eq!(written, Written { count: 7, at: None });
    ws.set_hook(None);
    assert_eq!(ws.read_at(file, 0, 100).unwrap(), b"head|kernel|daemon|");
    // The size is that of the file, not our record of it.
    assert_eq!(ws.dump()["log"].attr.size, 19);
    // It may still be mapped: neither is it pinned, nor is a sync skipped.
    ws.take_back(lent);
    assert_eq!(ws.pin(file.0).err().unwrap().errno(), libc::EBUSY);
    ws.fsync(file, false).unwrap();
    ws.take_log();
    ws.fsync(file, false).unwrap();
    let bytes = data_dir(state.path()).join("new-1");
    assert!((ws.take_log()).contains(&synced(Step::SyncBytes, &bytes, false)));
}

// ---------------------------------------------------------------------------
// Sync
// ---------------------------------------------------------------------------

fn synced(step: Step, path: &Path, data_only: bool) -> Done {
    let metadata = fs::metadata(path).unwrap();
    let file = (metadata.dev(), metadata.ino());
    Done::Synced(Synced {
        step,
        file,
        data_only,
    })
}

/// The flushes that make names durable: the index with the records, the
/// directory of the bytes files, and that of the index.
fn synced_names(state: &Path) -> [Done; 3] {
    let (index, data) = (index_path(state), data_dir(state));
    [
        synced(Step::SyncIndex, &index, false),
        synced(Step::SyncDataDir, &data, false),
        synced(Step::SyncOverlayDir, index.parent().unwrap(), false),
    ]
}

/// What the tests of a sync take from the log of [`Files::sync`] is worth
/// something only if that asks the disk. A pipe cannot be flushed.
#[test]
fn a_flush_that_is_noted_was_asked_of_the_disk() {
    let (reader, _writer) = std::io::pipe().unwrap();
    let pipe = fs::File::from(std::os::fd::OwnedFd::from(reader));
    let files = Files::default();
    for data_only in [false, true] {
        assert!(files.sync(Step::SyncBytes, &pipe, data_only).is_err());
        assert_eq!(files.take_log(), []);
    }
}

/// Bytes, index, the two directories, observers, reply. An error of each comes
/// back as it is, and nothing after it happens.
#[test]
fn a_sync_reports_success_after_everything_is_flushed() {
    let heard = Arc::new(Heard::default());
    let (state, ws) = fixture_with(vec![heard.clone()]);
    let file = create(&ws, "f", EXCLUSIVE);
    ws.write_at(file, RDWR, 0, b"x").unwrap();
    ws.take_log();
    heard.take();
    let names = synced_names(state.path());
    for data_only in [false, true] {
        ws.write_at(file, RDWR, 0, b"y").unwrap();
        let path = data_dir(state.path()).join("new-1");
        let bytes = synced(Step::SyncBytes, &path, data_only);
        let all = [&[bytes][..], &names].concat();
        let steps = [
            Step::SyncBytes,
            Step::SyncIndex,
            Step::SyncDataDir,
            Step::SyncOverlayDir,
        ];
        for (before, step) in steps.into_iter().enumerate() {
            ws.fail(step, libc::EDQUOT);
            assert_eq!(code(ws.fsync(file, data_only)), libc::EDQUOT);
            assert_eq!(ws.take_log(), all[..before], "{step:?}");
            assert_eq!(heard.take(), [""; 0], "{step:?}");
            assert!(!ws.is_durable(file.0), "{step:?}");
        }
        // The observers come last. Theirs is an error of the call too.
        *heard.fail_sync.lock().unwrap() = Some(libc::ENOSPC);
        assert_eq!(code(ws.fsync(file, data_only)), libc::ENOSPC);
        assert_eq!(ws.take_log(), all);
        *heard.fail_sync.lock().unwrap() = None;
        heard.take();
        // The bytes are safe, the names could have changed.
        ws.fsync(file, data_only).unwrap();
        assert_eq!(ws.take_log(), names);
        assert_eq!(heard.take(), ["fsync"]);
    }
}

/// The disk reports a failed flush once. Each handle that was open hears of it
/// once, whichever asked first. One opened later does not.
#[test]
fn a_failed_sync_reaches_every_open_handle() {
    let (_state, ws) = fixture();
    let one = create(&ws, "f", EXCLUSIVE);
    let two = (one.0, ws.open_file(one.0, RDWR).unwrap());
    ws.write_at(two, RDWR, 0, b"x").unwrap();
    ws.fail(Step::SyncBytes, libc::EIO);
    assert_eq!(code(ws.fsync(one, false)), libc::EIO);
    let late = (one.0, ws.open_file(one.0, RDWR).unwrap());
    ws.fsync(late, false).unwrap();
    ws.fsync(one, false).unwrap();
    assert_eq!(code(ws.fsync(two, false)), libc::EIO);
    ws.fsync(two, false).unwrap();
}

#[test]
fn a_sync_of_a_clean_file_a_directory_or_a_wrong_handle() {
    let heard = Arc::new(Heard::default());
    let (state, ws) = fixture_with(vec![heard.clone()]);
    // An unchanged file of the tree has nothing local.
    let clean = ws.ino("clean").unwrap();
    let clean = (clean, ws.open_file(clean, libc::O_RDONLY).unwrap());
    ws.take_log();
    heard.take();
    ws.fail(Step::SyncBytes, libc::EIO);
    ws.fail(Step::SyncIndex, libc::EROFS);
    ws.fsync(clean, false).unwrap();
    assert_eq!((ws.take_log(), heard.take()), (vec![], vec!["fsync"]));
    // A directory has names only.
    let dir = ws.ino("z").unwrap();
    assert_eq!(code(ws.fsync_dir(dir, false)), libc::EROFS);
    assert_eq!((ws.take_log(), heard.take()), (vec![], vec![]));
    ws.fsync_dir(dir, false).unwrap();
    assert_eq!(ws.take_log(), synced_names(state.path()));
    assert_eq!(heard.take(), ["fsync"]);
    // What the core would accept.
    assert_eq!(code(ws.fsync_dir(clean.0, false)), libc::ENOTDIR);
    let gone = InodeId::new(9999);
    assert_eq!(code(ws.fsync_dir(gone, false)), libc::ENOENT);
    assert_eq!(code(ws.fsync((gone, clean.1), false)), libc::EBADF);
    assert_eq!(heard.take(), [""; 0]);
}

/// While a flush runs, no lock and no gate is held: a write, a rename and a
/// snapshot go on. The sync does not count the later write as flushed.
#[test]
fn a_write_during_a_sync_is_not_covered_by_it() {
    let (state, ws) = fixture();
    let file = create(&ws, "f", EXCLUSIVE);
    ws.write_at(file, RDWR, 0, b"early").unwrap();
    let pinned = Arc::new(Mutex::new(None));
    let log = pinned.clone();
    at_seam(&ws, Seam::Sync, move |ws| {
        *log.lock().unwrap() = Some(ws.pin(file.0).unwrap());
        ws.write_at(file, APPEND, 0, b" late").unwrap();
        ws.rename((ROOT, "f"), (ROOT, "g"), RenameFlags::EMPTY)
            .unwrap();
    });
    ws.fsync(file, true).unwrap();
    ws.set_hook(None);
    assert!(!ws.is_durable(file.0));
    ws.take_log();
    ws.fsync(file, true).unwrap();
    assert!(ws.is_durable(file.0));
    let path = data_dir(state.path()).join("new-1");
    let bytes = synced(Step::SyncBytes, &path, true);
    let all = [&[bytes][..], &synced_names(state.path())].concat();
    assert_eq!(ws.take_log(), all);
    let pin = pinned.lock().unwrap().take().unwrap();
    assert_eq!(pin.read(), b"early");
    ws.unpin(pin);
}

/// A pin keeps its bytes. A write after it makes a copy for the pin, so what is
/// synced and named stays one and the same file.
#[test]
fn a_sync_flushes_the_live_file_and_not_the_pinned_version() {
    let (state, ws) = fixture();
    let file = create(&ws, "f", EXCLUSIVE);
    ws.write_at(file, RDWR, 0, b"one").unwrap();
    let on_disk = data_dir(state.path()).join("new-1");
    let (first, again) = (ws.pin(file.0).unwrap(), ws.pin(file.0).unwrap());
    // A copy that cannot be made refuses the write and changes nothing.
    ws.fail(Step::CopyForPin, libc::ENOSPC);
    assert_eq!(code(ws.write_at(file, RDWR, 0, b"two")), libc::ENOSPC);
    assert_eq!(fs::read(&on_disk).unwrap(), b"one");
    ws.write_at(file, RDWR, 0, b"two").unwrap();
    let second = ws.pin(file.0).unwrap();
    ws.truncate(file, 1).unwrap();
    ws.fsync(file, false).unwrap();
    assert!(ws.is_durable(file.0));
    assert_eq!(fs::read(&on_disk).unwrap(), b"t");
    ws.unpin(first);
    assert_eq!(again.read(), b"one");
    assert_eq!(second.read(), b"two");
    ws.unpin(again);
    ws.unpin(second);
    assert_eq!(ws.residue().loans, 0);
    assert_eq!(ws.read_at(file, 0, 9).unwrap(), b"t");
}

// ---------------------------------------------------------------------------
// Handles and last close
// ---------------------------------------------------------------------------

/// The check the core leaves out, see
/// `core_limit_a_handle_works_with_another_inode`.
#[test]
fn a_handle_of_another_file_is_refused_everywhere() {
    let (_state, ws) = fixture();
    let one = create(&ws, "one", EXCLUSIVE);
    let two = create(&ws, "two", EXCLUSIVE);
    for file in [one, two] {
        ws.write_at(file, RDWR, 0, b"bytes").unwrap();
    }
    let (before, residue) = (ws.dump(), ws.residue());
    ws.take_log();
    let old = ws.ino("old").unwrap();
    for crossed in [(two.0, one.1), (one.0, two.1), (old, one.1), (ROOT, one.1)] {
        assert_eq!(code(ws.read_at(crossed, 0, 9)), libc::EBADF);
        assert_eq!(code(ws.write_at(crossed, RDWR, 0, b"x")), libc::EBADF);
        assert_eq!(code(ws.truncate(crossed, 0)), libc::EBADF);
        assert_eq!(code(ws.fsync(crossed, false)), libc::EBADF);
        assert_eq!(ws.lend(crossed).err().unwrap().errno(), libc::EBADF);
        assert_eq!(code(ws.release(crossed)), libc::EBADF);
    }
    assert_eq!(ws.dump(), before);
    assert_eq!(ws.residue(), residue);
    assert_eq!(ws.take_log(), []);
    ws.release(one).unwrap();
    ws.release(two).unwrap();
}

/// Each open is closed once, also when the backend fails, and also when the
/// reply never reached the kernel and the transport closes it.
#[test]
fn every_open_is_released_exactly_once() {
    let (_state, ws) = fixture();
    let clean = ws.residue();
    let old = ws.ino("old").unwrap();
    ws.take_log();
    let handles: Vec<_> = (0..3).map(|_| ws.open_file(old, RDWR).unwrap()).collect();
    let opened = ws.take_log();
    assert_eq!(ws.residue().tokens, 3);
    ws.fail(Step::Release, libc::EIO);
    assert_eq!(code(ws.release((old, handles[1]))), libc::EIO);
    ws.release((old, handles[0])).unwrap();
    for closed in &handles[..2] {
        assert_eq!(code(ws.release((old, *closed))), libc::EBADF);
        assert_eq!(code(ws.read_at((old, *closed), 0, 1)), libc::EBADF);
    }
    assert_eq!(ws.read_at((old, handles[2]), 0, 3).unwrap(), b"old");
    ws.release((old, handles[2])).unwrap();
    let released = ws.take_log();
    for done in opened {
        let Done::Opened(token) = done else {
            panic!("{done:?}");
        };
        let count = released.iter().filter(|r| **r == Done::Released(token));
        assert_eq!(count.count(), 1);
    }
    assert_eq!(ws.residue(), clean);

    // A create whose reply was lost: the file stays, its references go.
    let file = create(&ws, "new", EXCLUSIVE);
    ws.release(file).unwrap();
    ws.forget(file.0, 1).unwrap();
    assert_eq!(code(ws.forget(file.0, 1)), libc::EINVAL);
    let inodes = clean.inodes + 1;
    assert_eq!(ws.residue(), Residue { inodes, ..clean });
    assert!(ws.dump().contains_key("new"));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Name,
    OtherName,
    Handle,
    OtherHandle,
    Lookups,
    Pin,
}

fn orders(rest: &[End]) -> Vec<Vec<End>> {
    if rest.is_empty() {
        return vec![Vec::new()];
    }
    let mut all = Vec::new();
    for (index, first) in rest.iter().enumerate() {
        let mut others = rest.to_vec();
        others.remove(index);
        for mut order in orders(&others) {
            order.insert(0, *first);
            all.push(order);
        }
    }
    all
}

/// Two names, two handles, the kernel's lookups and a pin end in every order.
/// The inode and its bytes stay up to the last one, and go with it.
#[test]
fn a_file_goes_with_its_last_reference_in_every_order() {
    let ends = [
        End::Name,
        End::OtherName,
        End::Handle,
        End::OtherHandle,
        End::Lookups,
        End::Pin,
    ];
    let (state, ws) = fixture();
    let (clean, files) = (ws.residue(), data_files(state.path()));
    let all = orders(&ends);
    assert_eq!(all.len(), 720);
    for order in all {
        let one = create(&ws, "f", EXCLUSIVE);
        let ino = one.0;
        ws.write_at(one, RDWR, 0, b"bytes").unwrap();
        ws.link(ino, ROOT, "g").unwrap();
        assert!(ws.lookup(ROOT, "g").unwrap().is_some());
        let two = (ino, ws.open_file(ino, RDWR).unwrap());
        let mut pin = Some(ws.pin(ino).unwrap());
        let mut open = vec![one, two];
        for (step, end) in order.iter().enumerate() {
            match end {
                End::Name => ws.unlink(ROOT, "f").unwrap(),
                End::OtherName => ws.unlink(ROOT, "g").unwrap(),
                End::Handle | End::OtherHandle => {
                    let file = if *end == End::Handle { one } else { two };
                    open.retain(|other| *other != file);
                    ws.release(file).unwrap();
                }
                // Those of the create, the link and the lookup.
                End::Lookups => ws.forget(ino, 3).unwrap(),
                End::Pin => ws.unpin(pin.take().unwrap()),
            }
            let last = step + 1 == order.len();
            let there = ws.store().get_inode(ino).is_some();
            assert_eq!(there, !last, "{order:?} at {step}");
            assert_eq!(data_files(state.path()) != files, !last, "{order:?}");
            for file in &open {
                assert_eq!(ws.read_at(*file, 0, 9).unwrap(), b"bytes");
            }
            if let Some(pin) = &pin {
                assert_eq!(pin.read(), b"bytes");
            }
        }
        let evicted = ws.take_log();
        let evicted = evicted.iter().filter(|done| **done == Done::Evicted(ino));
        assert_eq!(evicted.count(), 1, "{order:?}");
        assert_eq!(ws.residue(), clean, "{order:?}");
    }
}

/// The file is unlinked, forgotten and closed while a flush of it runs. The
/// flush holds the last loan.
#[test]
fn a_sync_under_way_keeps_a_closed_file() {
    let (state, ws) = fixture();
    let (clean, files) = (ws.residue(), data_files(state.path()));
    let file = create(&ws, "f", EXCLUSIVE);
    ws.write_at(file, RDWR, 0, b"x").unwrap();
    at_seam(&ws, Seam::Sync, move |ws| {
        ws.unlink(ROOT, "f").unwrap();
        ws.forget(file.0, 1).unwrap();
        ws.release(file).unwrap();
        assert!(ws.store().get_inode(file.0).is_some());
    });
    ws.fsync(file, false).unwrap();
    ws.set_hook(None);
    assert_eq!(ws.residue(), clean);
    assert_eq!(data_files(state.path()), files);
}

/// A replaced target is an unlinked file too. A bytes file that cannot be
/// removed is tried again, and a lent one goes when the kernel gave it back.
#[test]
fn a_replaced_file_goes_after_its_loan_and_its_removal_is_tried_again() {
    let (state, ws) = fixture();
    let target = create(&ws, "f", EXCLUSIVE);
    let lent = ws.lend(target).unwrap();
    ws.rename((ROOT, "old"), (ROOT, "f"), RenameFlags::EMPTY)
        .unwrap();
    ws.release(target).unwrap();
    ws.forget(target.0, 1).unwrap();
    assert!(ws.store().get_inode(target.0).is_some());
    lent.file.write_all_at(b"kernel", 0).unwrap();
    ws.fail(Step::RemoveBytes, libc::EIO);
    ws.take_back(lent);
    assert!(ws.store().get_inode(target.0).is_none());
    assert_eq!(ws.residue().undeleted, 1);
    assert_eq!(data_files(state.path()).len(), 2);
    ws.settle().unwrap();
    assert_eq!(ws.residue().undeleted, 0);
    assert_eq!(data_files(state.path()), ["d-old".to_owned()].into());
}

/// Lookups, opens, closes and forgets race with unlinks of the same names.
#[test]
fn concurrent_last_closes_evict_each_file_once() {
    const NAMES: usize = 40;
    let (state, ws) = fixture();
    let (clean, files) = (ws.residue(), data_files(state.path()));
    for number in 0..NAMES {
        let name = format!("n{number}");
        let own = create(&ws, &name, EXCLUSIVE);
        let start = Barrier::new(3);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    start.wait();
                    let Some(attr) = ws.lookup(ROOT, &name).unwrap() else {
                        return;
                    };
                    // Looked up, so it stays, with or without a name.
                    let file = (attr.ino, ws.open_file(attr.ino, RDWR).unwrap());
                    ws.write_at(file, APPEND, 0, b"x").unwrap();
                    ws.fsync(file, true).unwrap();
                    ws.forget(attr.ino, 1).unwrap();
                    assert!(!ws.read_at(file, 0, 9).unwrap().is_empty());
                    ws.release(file).unwrap();
                });
            }
            scope.spawn(|| {
                start.wait();
                ws.release(own).unwrap();
                ws.unlink(ROOT, &name).unwrap();
                ws.forget(own.0, 1).unwrap();
            });
        });
    }
    assert_eq!(ws.residue(), clean);
    assert_eq!(data_files(state.path()), files);
    let evicted = ws.take_log();
    let evicted = evicted
        .iter()
        .filter(|done| matches!(done, Done::Evicted(_)));
    assert_eq!(evicted.count(), NAMES);
}

/// `link` replies with an entry, which the kernel counts like a lookup.
#[test]
fn the_entry_of_a_link_is_counted_and_forgotten() {
    let (state, ws) = fixture();
    let (clean, files) = (ws.residue(), data_files(state.path()));
    let file = create(&ws, "f", EXCLUSIVE);
    ws.link(file.0, ROOT, "g").unwrap();
    ws.release(file).unwrap();
    ws.unlink(ROOT, "f").unwrap();
    ws.unlink(ROOT, "g").unwrap();
    // One entry from the create, one from the link.
    ws.forget(file.0, 2).unwrap();
    assert!(ws.store().get_inode(file.0).is_none());
    assert_eq!(ws.residue(), clean);
    assert_eq!(data_files(state.path()), files);
}

/// The last name ends the last reference, without a call that comes later.
#[test]
fn an_unlink_or_a_rename_that_ends_the_last_reference_retires_the_file() {
    for renamed in [false, true] {
        let (state, ws) = fixture();
        let file = create(&ws, "f", EXCLUSIVE);
        ws.release(file).unwrap();
        ws.forget(file.0, 1).unwrap();
        assert!(ws.store().get_inode(file.0).is_some());
        if renamed {
            ws.rename((ROOT, "old"), (ROOT, "f"), RenameFlags::EMPTY)
                .unwrap();
        } else {
            ws.unlink(ROOT, "f").unwrap();
        }
        assert!(ws.store().get_inode(file.0).is_none(), "{renamed}");
        assert_eq!(data_files(state.path()), ["d-old".to_owned()].into());
    }
}
