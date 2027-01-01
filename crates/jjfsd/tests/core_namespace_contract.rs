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

//! Can jjfsd give rename, create, link and unlink an all-or-nothing result
//! over the unchanged public API of `core_vfs`?
//!
//! * **`core_limit_*`** tests pin what the dispatcher does with backends that
//!   fail at a bad moment. They pass while the limitation exists: one that
//!   fails means that the core changed and the consumer rules can be reviewed.
//! * **The other tests** run the consumer transaction of
//!   `core_namespace_support` with a failure at every point. A failed operation
//!   must leave every name, inode, parent link, attribute, alias and byte as it
//!   was, and a restart must read either the whole old or the whole new state.
//! * **Restarts** read the persisted state twice: through the prototype, and
//!   through the production start of the overlay (`Overlay::new`).
//! * **Process death** is a real `SIGKILL` of a child process at each point
//!   between the calls. A death inside the write of a line is a cut index file.
//! * **Not shown here:** a kernel mount (dentry cache, `forget`, interrupts),
//!   power loss (index lines are not synced), hydration of cold directories,
//!   and moves between tracked and ignored names.

mod core_namespace_support;
mod write_support;
mod write_support_dirs;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::os::unix::process::ExitStatusExt as _;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::TryLockError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use core_namespace_support::CommitPoint;
use core_namespace_support::Entries;
use core_namespace_support::Seam;
use core_namespace_support::Seen;
use core_namespace_support::Workspace;
use core_namespace_support::core_limit;
use core_namespace_support::data_dir;
use core_namespace_support::errno;
use core_namespace_support::index_path;
use core_namespace_support::join;
use core_namespace_support::naive::Naive;
use core_namespace_support::split;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_observer::FsEvent;
use core_vfs::core_vfs::fs_observer::FsEventKind;
use core_vfs::core_vfs::fs_observer::FsObserver;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::vfs_core::LookupResult;
use jjfsd::control::DirtySignal;
use jjfsd::overlay::Overlay;
use jjfsd::overlay_index;
use jjfsd::overlay_index::Change;
use jjfsd::overlay_index::Journal;
use jjfsd::overlay_index::Persist;
use jjfsd::overlay_index::PersistKind;
use write_support_dirs::Mount;

const EMPTY: RenameFlags = RenameFlags::EMPTY;
const NOREPLACE: RenameFlags = RenameFlags::NOREPLACE;
const EXCHANGE: RenameFlags = RenameFlags::EXCHANGE;
/// Bounds every wait for another thread or process.
const DEADLINE: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// What the dispatcher does when a backend fails after the first edit
// ---------------------------------------------------------------------------

/// Expected: a failed overwrite leaves `a/src` and `b/dst` in place. Actual:
/// both names are gone, the parent links still claim them, and the undo runs
/// into the error that caused it.
#[test]
fn core_limit_a_failed_overwrite_loses_both_names_and_cannot_be_undone() {
    core_limit(|| {
        let naive = Naive::new(Vec::new());
        let src = naive.file(Naive::A, "src");
        let dst = naive.file(Naive::B, "dst");
        *naive.faults.adds_left.lock().unwrap() = Some(0);

        let error = naive
            .core
            .rename(
                &naive.op(),
                Naive::A,
                "src".as_ref(),
                Naive::B,
                "dst".as_ref(),
                EMPTY,
            )
            .unwrap_err();

        assert_eq!(error.errno(), libc::EIO);
        assert_eq!(naive.find(Naive::A, "src"), None);
        assert_eq!(naive.find(Naive::B, "dst"), None);
        assert_eq!(naive.parents(src), [Naive::A]);
        assert_eq!(naive.parents(dst), [Naive::B]);
        // The disk is still broken, so neither way to put a name back works.
        let kind = FileType::RegularFile;
        assert!(naive.add_name(Naive::A, "src", src, kind).is_err());
        assert!(naive.add_name(Naive::B, "dst", dst, kind).is_err());
        let link = naive
            .core
            .link(&naive.op(), src, Naive::A, "src".as_ref())
            .unwrap_err();
        assert_eq!(link.errno(), libc::EIO);
        assert_eq!(naive.faults.failed_adds.load(Ordering::SeqCst), 4);
    });
}

/// Every other rename that adds a name after it removed one has the same gap.
#[test]
fn core_limit_each_rename_topology_stops_half_way() {
    core_limit(|| {
        // From, to, flags, adds that succeed, and what is left of the two
        // names.
        let cases = [
            ("same parent", Naive::A, "new", EMPTY, 0, [None, None]),
            ("same, occupied", Naive::A, "old", EMPTY, 0, [None, None]),
            ("two parents", Naive::B, "new", EMPTY, 0, [None, None]),
            ("exchange", Naive::B, "old", EXCHANGE, 0, [None, None]),
            (
                "late exchange",
                Naive::B,
                "old",
                EXCHANGE,
                1,
                [None, Some(())],
            ),
            ("late, same", Naive::A, "old", EXCHANGE, 1, [None, Some(())]),
        ];
        for (case, to, name, flags, adds, left) in cases {
            let naive = Naive::new(Vec::new());
            let src = naive.file(Naive::A, "src");
            naive.file(Naive::A, "old");
            naive.file(Naive::B, "old");
            *naive.faults.adds_left.lock().unwrap() = Some(adds);
            let error = naive
                .core
                .rename(
                    &naive.op(),
                    Naive::A,
                    "src".as_ref(),
                    to,
                    name.as_ref(),
                    flags,
                )
                .unwrap_err();
            assert_eq!(error.errno(), libc::EIO, "{case}");
            let [from, target] = left.map(|there| there.map(|()| src));
            assert_eq!(naive.find(Naive::A, "src"), from, "{case}");
            assert_eq!(naive.find(to, name), target, "{case}");
        }
    });
}

/// The parent's timestamps come after the last name edit. When they fail the
/// caller gets an error for an operation that took place.
#[test]
fn core_limit_a_failed_timestamp_reports_an_applied_operation_as_failed() {
    core_limit(|| {
        let naive = Naive::new(Vec::new());
        let op = naive.op();
        let src = naive.file(Naive::A, "src");
        naive.file(Naive::A, "gone");
        naive.faults.setattr.store(true, Ordering::SeqCst);

        let rename = naive.core.rename(
            &op,
            Naive::A,
            "src".as_ref(),
            Naive::B,
            "dst".as_ref(),
            EMPTY,
        );
        assert_eq!(rename.unwrap_err().errno(), libc::EIO);
        assert_eq!(naive.find(Naive::A, "src"), None);
        assert_eq!(naive.find(Naive::B, "dst"), Some(src));

        let link = naive.core.link(&op, src, Naive::A, "more".as_ref());
        assert_eq!(link.unwrap_err().errno(), libc::EIO);
        assert_eq!(naive.find(Naive::A, "more"), Some(src));

        let unlink = naive.core.unlink(&op, Naive::A, "gone".as_ref());
        assert_eq!(unlink.unwrap_err().errno(), libc::EIO);
        assert_eq!(naive.find(Naive::A, "gone"), None);

        let mode = FileType::RegularFile.to_mode(0o644);
        let create = naive.core.mknod(&op, Naive::A, "made".as_ref(), mode);
        assert_eq!(create.unwrap_err().errno(), libc::EIO);
        assert!(naive.find(Naive::A, "made").is_some());
    });
}

/// An observer runs after the edits and its error is dropped, so a journal
/// kept by an observer cannot refuse the operation it fails to record.
#[test]
fn core_limit_an_observer_cannot_refuse_an_operation() {
    core_limit(|| {
        struct FullDisk;
        impl FsObserver for FullDisk {
            fn on_event(&self, _: &mut FsEvent<'_>) -> VfsResult<()> {
                Err(errno(libc::ENOSPC))
            }
        }
        let naive = Naive::new(vec![Arc::new(FullDisk)]);
        let src = naive.file(Naive::A, "src");
        naive
            .core
            .rename(
                &naive.op(),
                Naive::A,
                "src".as_ref(),
                Naive::B,
                "dst".as_ref(),
                EMPTY,
            )
            .unwrap();
        assert_eq!(naive.find(Naive::B, "dst"), Some(src));
    });
}

/// The core refuses a rename over a name it cannot replace, but leaves the
/// check for a directory that moves below itself to its caller, as its
/// documentation says.
#[test]
fn core_limit_a_directory_can_move_below_itself() {
    core_limit(|| {
        let naive = Naive::new(Vec::new());
        let op = naive.op();
        let file = naive.file(Naive::A, "file");
        let rename = |from, name: &str, to, new_name: &str, flags| {
            naive
                .core
                .rename(&op, from, name.as_ref(), to, new_name.as_ref(), flags)
        };
        let refused = |from, name: &str, to, new_name: &str, flags| {
            rename(from, name, to, new_name, flags).unwrap_err().errno()
        };
        // Two names of one inode: the target exists.
        naive
            .core
            .link(&op, file, Naive::B, "alias".as_ref())
            .unwrap();
        assert_eq!(
            refused(Naive::A, "file", Naive::B, "alias", NOREPLACE),
            libc::EEXIST
        );
        // A file cannot replace a directory, nor a directory a file, nor a
        // directory one that is not empty.
        let root = InodeId::ROOT;
        assert_eq!(refused(Naive::A, "file", root, "b", EMPTY), libc::EISDIR);
        assert_eq!(refused(root, "c", Naive::A, "file", EMPTY), libc::ENOTDIR);
        assert_eq!(refused(root, "c", root, "b", EMPTY), libc::ENOTEMPTY);
        assert_eq!(naive.find(root, "b"), Some(Naive::B));
        assert_eq!(naive.find(Naive::B, "alias"), Some(file));
        // A directory moves below itself and leaves the tree.
        let (sub, deep) = (InodeId::new(400), InodeId::new(500));
        naive.dir(sub, Some((Naive::C, "sub")));
        naive.dir(deep, Some((sub, "deep")));
        rename(InodeId::ROOT, "c", deep, "loop", EMPTY).unwrap();
        assert_eq!(naive.find(InodeId::ROOT, "c"), None);
        assert!(naive.core.get_full_paths(&op, sub).is_err());
    });
}

/// A path walk locks one inode at a time. Without the gate a rename between
/// two of its steps makes a file that always had both names look absent.
#[test]
fn core_limit_an_ungated_path_walk_sees_a_torn_rename() {
    core_limit(|| {
        let naive = Arc::new(Naive::new(Vec::new()));
        let op = naive.op();
        let file = naive.file(Naive::A, "one");
        naive
            .core
            .link(&op, file, Naive::B, "two".as_ref())
            .unwrap();
        assert_eq!(naive.core.get_full_paths(&op, file).unwrap().len(), 2);
        let other = naive.clone();
        *naive.faults.after_find.lock().unwrap() = Some(Box::new(move || {
            other
                .core
                .rename(
                    &op,
                    Naive::B,
                    "two".as_ref(),
                    Naive::C,
                    "two".as_ref(),
                    EMPTY,
                )
                .unwrap();
        }));
        let error = naive.core.get_full_paths(&op, file).unwrap_err();
        assert_eq!(error.errno(), libc::ENOENT);
        assert_eq!(naive.core.get_full_paths(&op, file).unwrap().len(), 2);
    });
}

// ---------------------------------------------------------------------------
// The operations and their results
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Op {
    Rename(&'static str, &'static str, RenameFlags),
    Create(&'static str),
    Link(&'static str, &'static str),
    Unlink(&'static str),
}

struct Case {
    op: Op,
    /// Names that are gone afterwards.
    gone: &'static [&'static str],
    /// Names that afterwards hold what another name held before.
    moved: &'static [(&'static str, &'static str)],
}

fn case(
    op: Op,
    gone: &'static [&'static str],
    moved: &'static [(&'static str, &'static str)],
) -> Case {
    Case { op, gone, moved }
}

/// The expected results are written out by hand, not computed by the code
/// under test.
fn cases() -> Vec<Case> {
    use Op::*;
    vec![
        case(
            Rename("a/src", "a/new", EMPTY),
            &["a/src"],
            &[("a/new", "a/src")],
        ),
        case(
            Rename("a/src", "a/keep", EMPTY),
            &["a/src"],
            &[("a/keep", "a/src")],
        ),
        case(
            Rename("a/src", "b/new", NOREPLACE),
            &["a/src"],
            &[("b/new", "a/src")],
        ),
        case(
            Rename("a/src", "b/dst", EMPTY),
            &["a/src"],
            &[("b/dst", "a/src")],
        ),
        case(
            Rename("a/sym", "b/dst", EMPTY),
            &["a/sym"],
            &[("b/dst", "a/sym")],
        ),
        case(
            Rename("a/dir", "b/moved", EMPTY),
            &["a/dir", "a/dir/in", "a/dir/sub"],
            &[
                ("b/moved", "a/dir"),
                ("b/moved/in", "a/dir/in"),
                ("b/moved/sub", "a/dir/sub"),
            ],
        ),
        case(
            Rename("a/dir", "b/empty", EMPTY),
            &["a/dir", "a/dir/in", "a/dir/sub"],
            &[
                ("b/empty", "a/dir"),
                ("b/empty/in", "a/dir/in"),
                ("b/empty/sub", "a/dir/sub"),
            ],
        ),
        case(
            Rename("a/src", "a/keep", EXCHANGE),
            &[],
            &[("a/keep", "a/src"), ("a/src", "a/keep")],
        ),
        case(
            Rename("a/src", "b/dst", EXCHANGE),
            &[],
            &[("b/dst", "a/src"), ("a/src", "b/dst")],
        ),
        case(
            Rename("a/dir", "b/dst", EXCHANGE),
            &["a/dir/in", "a/dir/sub"],
            &[
                ("b/dst", "a/dir"),
                ("b/dst/in", "a/dir/in"),
                ("b/dst/sub", "a/dir/sub"),
                ("a/dir", "b/dst"),
            ],
        ),
        case(Create("b/made"), &[], &[]),
        case(Link("a/src", "b/more"), &[], &[("b/more", "a/src")]),
        case(Link("a/keep", "a/more"), &[], &[("a/more", "a/keep")]),
        case(Unlink("a/src"), &["a/src"], &[]),
        case(Unlink("a/keep"), &["a/keep"], &[]),
        case(Unlink("a/sym"), &["a/sym"], &[]),
    ]
}

fn file(data: &str) -> Persist {
    Persist {
        kind: PersistKind::File { executable: false },
        data: data.to_owned(),
        perm: Some(0o644),
    }
}

/// `a/src` and `b/dst` each have a second name in `a`.
fn fixture() -> tempfile::TempDir {
    let state = tempfile::tempdir().unwrap();
    let dir = Persist {
        kind: PersistKind::Dir,
        data: String::new(),
        perm: None,
    };
    let symlink = Persist {
        kind: PersistKind::Symlink,
        data: "some/target".to_owned(),
        perm: None,
    };
    let entries: Entries = [
        ("a", dir.clone()),
        ("a/src", file("d-src")),
        ("a/src2", file("d-src")),
        ("a/dst2", file("d-dst")),
        ("a/keep", file("d-keep")),
        ("a/sym", symlink),
        ("a/dir", dir.clone()),
        ("a/dir/in", file("d-in")),
        ("a/dir/sub", dir.clone()),
        ("b", dir.clone()),
        ("b/dst", file("d-dst")),
        ("b/empty", dir.clone()),
        ("b/full", dir),
        ("b/full/x", file("d-x")),
    ]
    .into_iter()
    .map(|(path, entry)| (path.to_owned(), entry))
    .collect();
    fs::create_dir_all(data_dir(state.path())).unwrap();
    for data in ["d-src", "d-dst", "d-keep", "d-in", "d-x"] {
        fs::write(
            data_dir(state.path()).join(data),
            format!("bytes of {data}"),
        )
        .unwrap();
    }
    overlay_index::rewrite(&index_path(state.path()), &entries).unwrap();
    state
}

fn run(ws: &Workspace, op: Op) -> VfsResult<()> {
    let at = |path: &'static str| -> VfsResult<(InodeId, &'static str)> {
        let (dir, name) = split(path);
        Ok((ws.ino(dir)?, name))
    };
    match op {
        Op::Rename(from, to, flags) => ws.rename(at(from)?, at(to)?, flags),
        Op::Create(path) => {
            let (dir, name) = at(path)?;
            let (ino, fh) = ws.create(dir, name)?;
            ws.read(|core, op| {
                assert_eq!(core.write(op, ino, fh, 0, b"fresh")?, 5);
                core.release(op, ino, fh)
            })
        }
        Op::Link(from, to) => {
            let (dir, name) = at(to)?;
            ws.link(ws.ino(from)?, dir, name)
        }
        Op::Unlink(path) => {
            let (dir, name) = at(path)?;
            ws.unlink(dir, name)
        }
    }
}

/// Names, kinds, aliases (one bytes file is one inode) and bytes.
type Contents = BTreeMap<String, (Persist, Vec<u8>)>;

fn contents(seen: &BTreeMap<String, Seen>) -> Contents {
    seen.iter()
        .filter(|(path, _)| !path.is_empty())
        .map(|(path, seen)| (path.clone(), (seen.entry.clone(), seen.bytes.clone())))
        .collect()
}

/// `before` with the result of `case`. A created file has `created` in it.
fn expected(case: &Case, before: &Contents, created: &[u8]) -> Contents {
    let mut after = before.clone();
    for path in case.gone {
        assert!(after.remove(*path).is_some(), "{path}");
    }
    for (path, from) in case.moved {
        after.insert((*path).to_owned(), before[*from].clone());
    }
    if let Op::Create(path) = case.op {
        after.insert(path.to_owned(), (file("new-1"), created.to_vec()));
    }
    after
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// What a new process finds under `state`. Both readers work on copies.
fn restarted(state: &Path) -> Contents {
    let copy = tempfile::tempdir().unwrap();
    copy_dir(state, copy.path());
    let ours = contents(&Workspace::open(copy.path(), &[]).dump());

    let copy = tempfile::tempdir().unwrap();
    copy_dir(state, copy.path());
    let root = jjfsd::fake_cas::FakeCas::new().insert_tree(Vec::new());
    let overlay = Overlay::new(copy.path(), root, DirtySignal::new().0).unwrap();
    let mut production = Contents::new();
    for dir in overlay.restored_dirs() {
        for (name, entry) in overlay.take_restored_children(&dir) {
            let bytes = match entry.kind {
                PersistKind::File { .. } => fs::read(overlay.restored_data_path(&entry)).unwrap(),
                PersistKind::Dir | PersistKind::Symlink => Vec::new(),
            };
            production.insert(join(&dir, &name), (entry, bytes));
        }
    }
    assert_eq!(ours, production, "the two readers of the state");
    ours
}

fn data_files(state: &Path) -> Vec<OsString> {
    let mut names: Vec<_> = fs::read_dir(data_dir(state))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    names
}

// ---------------------------------------------------------------------------
// The consumer transaction
// ---------------------------------------------------------------------------

#[test]
fn every_operation_takes_effect_as_a_whole_and_survives_a_restart() {
    for case in cases() {
        let state = fixture();
        let ws = Workspace::open(state.path(), &[]);
        let before = ws.dump();
        run(&ws, case.op).unwrap();
        let after = ws.dump();
        let want = expected(&case, &contents(&before), b"fresh");
        assert_eq!(contents(&after), want, "{:?}", case.op);
        assert_eq!(restarted(state.path()), want, "{:?}", case.op);
        for (path, from) in case.moved {
            assert_eq!(after[*path].ino, before[*from].ino, "{:?}", case.op);
        }
        assert!(!ws.is_stopped());
    }
}

/// Includes what the core would accept, see
/// `core_limit_a_directory_can_move_below_itself`.
#[test]
fn a_refused_operation_changes_nothing() {
    use Op::*;
    let both = RenameFlags::from_bits_retain(NOREPLACE.bits() | EXCHANGE.bits());
    let cases = [
        (Rename("a/none", "b/new", EMPTY), libc::ENOENT),
        (Rename("a/src", "b/none", EXCHANGE), libc::ENOENT),
        (Rename("a/src", "b/dst", NOREPLACE), libc::EEXIST),
        (Rename("a/src", "a/src2", NOREPLACE), libc::EEXIST),
        (Rename("a/src", "b/dst", both), libc::EINVAL),
        (
            Rename("a/src", "b/dst", RenameFlags::WHITEOUT),
            libc::EINVAL,
        ),
        (Rename("a/dir", "b/full", EMPTY), libc::ENOTEMPTY),
        (Rename("a/src", "b/empty", EMPTY), libc::EISDIR),
        (Rename("a/dir", "b/dst", EMPTY), libc::ENOTDIR),
        (Rename("a/dir", "a/dir/self", EMPTY), libc::EINVAL),
        (Rename("a", "a/dir/sub/loop", EMPTY), libc::EINVAL),
        (Rename("a/dir/in", "a", EXCHANGE), libc::EINVAL),
        (Rename("a/dir/in", "a/dir", EMPTY), libc::EISDIR),
        (Create("a/src"), libc::EEXIST),
        (Link("a/src", "b/dst"), libc::EEXIST),
        (Link("a/dir", "b/more"), libc::EPERM),
        (Unlink("a/none"), libc::ENOENT),
        (Unlink("a/dir"), libc::EISDIR),
    ];
    let state = fixture();
    let ws = Workspace::open(state.path(), &[]);
    let before = ws.dump();
    let index = fs::read(index_path(state.path())).unwrap();
    let files = data_files(state.path());
    for (op, code) in cases {
        assert_eq!(run(&ws, op).unwrap_err().errno(), code, "{op:?}");
        assert_eq!(ws.dump(), before, "{op:?}");
    }
    // Two names of one inode: success, and nothing to do.
    run(&ws, Rename("a/src", "a/src2", EMPTY)).unwrap();
    run(&ws, Rename("a/src", "a/src2", EXCHANGE)).unwrap();
    assert_eq!(ws.dump(), before);
    assert_eq!(fs::read(index_path(state.path())).unwrap(), index);
    assert_eq!(data_files(state.path()), files);
}

/// A move over a name of the other class, recorded or tracked, has no line in
/// the index that a restart could read as the whole of it, so it is refused in
/// both directions. `mv` copies then.
#[test]
fn a_rename_that_mixes_recorded_and_tracked_names_is_refused() {
    let state = fixture();
    let ws = Workspace::open(state.path(), &[("a/lib.rs", b"lib"), ("b/a.txt", b"alpha")]);
    let before = ws.dump();
    let index = fs::read(index_path(state.path())).unwrap();
    for (from, to) in [("a/src", "b/a.txt"), ("a/lib.rs", "b/dst")] {
        for flags in [EMPTY, EXCHANGE] {
            let op = Op::Rename(from, to, flags);
            let refused = run(&ws, op).unwrap_err();
            assert_eq!(refused.errno(), libc::EXDEV, "{op:?}");
            assert_eq!(ws.dump(), before, "{op:?}");
        }
    }
    assert_eq!(fs::read(index_path(state.path())).unwrap(), index);
}

/// A directory takes what is below it along, so one that is recorded and
/// holds a tracked file is refused like the file itself: the index would move
/// the records and a restart would miss the directory of the tracked one.
#[test]
fn a_move_of_a_recorded_directory_with_tracked_files_is_refused() {
    let state = fixture();
    let base: [(&str, &[u8]); 2] = [("a/dir/sub/lib.rs", b"lib"), ("b/a.txt", b"alpha")];
    let ws = Workspace::open(state.path(), &base);
    let before = ws.dump();
    let index = fs::read(index_path(state.path())).unwrap();
    for op in [
        Op::Rename("a", "c", EMPTY),
        Op::Rename("a/dir", "b/moved", EMPTY),
        Op::Rename("a/dir", "b/empty", EMPTY),
        Op::Rename("a", "b/empty", EXCHANGE),
        Op::Rename("b/empty", "a", EXCHANGE),
    ] {
        let refused = run(&ws, op).map_err(|error| error.errno());
        assert_eq!(refused, Err(libc::EXDEV), "{op:?}");
        assert_eq!(ws.dump(), before, "{op:?}");
    }
    assert_eq!(fs::read(index_path(state.path())).unwrap(), index);
    assert_eq!(
        contents(&Workspace::open(state.path(), &base).dump()),
        contents(&before)
    );
}

/// A reopened workspace takes a bytes file of its own for a create, not the
/// name an earlier one used.
#[test]
fn a_create_after_a_restart_takes_a_bytes_file_of_its_own() {
    let state = fixture();
    run(&Workspace::open(state.path(), &[]), Op::Create("a/one")).unwrap();
    let ws = Workspace::open(state.path(), &[]);
    run(&ws, Op::Create("a/two")).unwrap();
    let now = contents(&ws.dump());
    assert_eq!(now["a/one"], (file("new-1"), b"fresh".to_vec()));
    assert_eq!(now["a/two"], (file("new-2"), b"fresh".to_vec()));
    assert_eq!(restarted(state.path()), now);
}

/// A backend that cannot say whether a name is there gives an error, never
/// "no such name": the kernel would remember that, and a program would write
/// its file anew.
#[test]
fn a_lookup_that_fails_is_not_an_absent_name() {
    let state = fixture();
    let ws = Workspace::open(state.path(), &[]);
    let a = ws.ino("a").unwrap();
    for (name, is_there) in [("src", true), ("none", false)] {
        let lookup = || ws.read(|core, op| core.lookup(op, a, name.as_ref()));
        ws.fail_lookup(Some(1));
        let Err(failed) = lookup() else {
            panic!("{name}: the backend failed, the lookup did not");
        };
        assert_eq!(failed.errno(), libc::EIO, "{name}");
        let found = matches!(lookup().unwrap(), LookupResult::Found(_));
        assert_eq!(found, is_there, "{name}");
    }
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    /// The n-th name lookup that the core makes fails.
    Lookup(usize),
    /// The index takes no line, or half of one.
    Append,
    ShortAppend,
    /// No room for the second copy of the index.
    Replace,
    /// The bytes file of a create cannot be made.
    BytesFile,
}

/// For every operation, every failure before the decision: the error comes
/// back, nothing changed in memory or on disk, and the same operation works
/// once the cause is gone.
#[test]
fn a_failure_before_the_decision_leaves_everything_as_it_was() {
    let faults = [
        Fault::Lookup(1),
        Fault::Lookup(2),
        Fault::Lookup(3),
        Fault::Lookup(4),
        Fault::Append,
        Fault::ShortAppend,
        Fault::Replace,
        Fault::BytesFile,
    ];
    let mut tried = 0;
    for case in cases() {
        // How many times the core looks a name up before the first edit.
        let lookups = match case.op {
            Op::Rename(..) => 4,
            Op::Unlink(_) => 2,
            Op::Link(..) => 1,
            Op::Create(_) => 0,
        };
        let replaces = matches!(case.op, Op::Rename(_, _, flags) if flags == EXCHANGE);
        for fault in faults {
            let applies = match fault {
                Fault::Lookup(n) => n <= lookups,
                Fault::Append | Fault::ShortAppend => !replaces,
                Fault::Replace => replaces,
                Fault::BytesFile => matches!(case.op, Op::Create(_)),
            };
            if !applies {
                continue;
            }
            tried += 1;
            let state = fixture();
            let ws = Workspace::open(state.path(), &[]);
            let before = ws.dump();
            let old = contents(&before);
            let blocker = data_dir(state.path()).join("new-1");
            match fault {
                Fault::Lookup(n) => ws.fail_lookup(Some(n)),
                Fault::Append => ws.fail_append(false),
                Fault::ShortAppend => ws.fail_append(true),
                Fault::Replace => overlay_index::fill_disk_for_rewrites(true),
                Fault::BytesFile => fs::create_dir(&blocker).unwrap(),
            }
            let files = data_files(state.path());
            let result = run(&ws, case.op);
            overlay_index::fill_disk_for_rewrites(false);
            let context = format!("{:?} with {fault:?}", case.op);
            assert!(result.is_err(), "{context}");
            assert_eq!(ws.dump(), before, "{context}");
            assert_eq!(data_files(state.path()), files, "{context}");
            assert!(!ws.is_stopped(), "{context}");
            if matches!(fault, Fault::BytesFile) {
                fs::remove_dir(&blocker).unwrap();
            }
            assert_eq!(restarted(state.path()), old, "{context}");

            run(&ws, case.op).unwrap();
            let mut want = expected(&case, &old, b"fresh");
            if let Op::Create(path) = case.op {
                want.get_mut(path).unwrap().0 = file("new-2");
            }
            assert_eq!(contents(&ws.dump()), want, "{context}, again");
            assert_eq!(restarted(state.path()), want, "{context}, again");
        }
    }
    assert_eq!(tried, 78);
}

/// `Journal::rm` keeps a line it could not write for the next append. After a
/// refused unlink that would remove the name while the caller believes it is
/// there, so the prototype drops the handle.
#[test]
fn a_refused_unlink_does_not_come_true_with_the_next_operation() {
    for short in [false, true] {
        let state = fixture();
        let ws = Workspace::open(state.path(), &[]);
        ws.fail_append(short);
        assert!(run(&ws, Op::Unlink("a/keep")).is_err());
        run(&ws, Op::Rename("a/src", "a/new", EMPTY)).unwrap();
        let now = contents(&ws.dump());
        assert_eq!(now["a/keep"].1, b"bytes of d-keep");
        assert_eq!(restarted(state.path()), now);
    }
}

/// A process that dies inside the write leaves a prefix of the line.
#[test]
fn every_prefix_of_a_decision_reads_as_the_old_or_the_new_state() {
    for case in cases() {
        let state = fixture();
        let ws = Workspace::open(state.path(), &[]);
        let before = ws.dump();
        let index = index_path(state.path());
        let old_bytes = fs::read(&index).unwrap();
        let old = overlay_index::load(&index).unwrap();
        let before_the_op = state.path().join("before");
        fs::hard_link(&index, &before_the_op).unwrap();
        run(&ws, case.op).unwrap();
        let new_bytes = fs::read(&index).unwrap();
        let new = overlay_index::load(&index).unwrap();
        assert_ne!(old, new, "{:?}", case.op);
        let cut = state.path().join("cut");
        if matches!(case.op, Op::Rename(_, _, flags) if flags == EXCHANGE) {
            // Not appended. The index is replaced, never written into: what
            // a reader of the old file sees does not change.
            assert_eq!(
                fs::read(&before_the_op).unwrap(),
                old_bytes,
                "{:?}",
                case.op
            );
            // So a process that died left the old index and a prefix of the
            // temporary file, which a restart does not take for the state ...
            let temporary = index.with_extension("tmp");
            for length in 0..=new_bytes.len() {
                fs::write(&index, &old_bytes).unwrap();
                fs::write(&temporary, &new_bytes[..length]).unwrap();
                let got = overlay_index::load(&index).unwrap();
                assert_eq!(got, old, "{:?} cut at {length}", case.op);
            }
            fs::write(&index, &old_bytes).unwrap();
            assert_eq!(restarted(state.path()), contents(&before), "{:?}", case.op);
            // ... and which does not keep a later start and exchange from
            // writing the new index.
            fs::write(&temporary, [&new_bytes[..], &old_bytes[..]].concat()).unwrap();
            run(&Workspace::open(state.path(), &[]), case.op).unwrap();
            assert_eq!(fs::read(&index).unwrap(), new_bytes, "{:?}", case.op);
            continue;
        }
        assert!(new_bytes.starts_with(&old_bytes), "{:?}", case.op);
        for length in old_bytes.len()..=new_bytes.len() {
            fs::write(&cut, &new_bytes[..length]).unwrap();
            let want = if length == new_bytes.len() {
                &new
            } else {
                &old
            };
            let got = overlay_index::load(&cut).unwrap();
            assert_eq!(&got, want, "{:?} cut at {length}", case.op);
        }
    }
}

/// Why an exchange does not append its records together: a write that ends
/// between two of the lines leaves a state that never existed.
#[test]
fn a_group_of_index_lines_can_be_torn_between_its_lines() {
    let state = fixture();
    let index = index_path(state.path());
    let old = overlay_index::load(&index).unwrap();
    let old_bytes = fs::read(&index).unwrap();
    let mut journal = Journal::open(&index, old.clone()).unwrap();
    journal
        .changes_ahead(&[
            Change::Set("a/keep".to_owned(), old["b/full/x"].clone()),
            Change::Set("b/full/x".to_owned(), old["a/keep"].clone()),
        ])
        .unwrap();
    let new_bytes = fs::read(&index).unwrap();
    let new = overlay_index::load(&index).unwrap();
    let mut torn = 0;
    for length in old_bytes.len()..=new_bytes.len() {
        fs::write(&index, &new_bytes[..length]).unwrap();
        let got = overlay_index::load(&index).unwrap();
        if got != old && got != new {
            torn += 1;
            // No record names the bytes of `a/keep` any more.
            assert!(got.values().all(|entry| entry.data != "d-keep"));
        }
    }
    assert!(torn > 0);
}

/// Runs in a child process of the next test, and does nothing otherwise.
#[test]
fn killed_child() {
    let Ok(state) = std::env::var("JJFSD_NAMESPACE_CHILD_STATE") else {
        return;
    };
    let number = |name| std::env::var(name).unwrap().parse::<usize>().unwrap();
    let case = &cases()[number("JJFSD_NAMESPACE_CHILD_CASE")];
    let last = number("JJFSD_NAMESPACE_CHILD_SEAM");
    let ws = Workspace::open(Path::new(&state), &[]);
    let reached = AtomicUsize::new(0);
    ws.set_hook(Some(Arc::new(move |_| {
        if reached.fetch_add(1, Ordering::SeqCst) == last {
            let this = rustix::process::getpid();
            rustix::process::kill_process(this, rustix::process::Signal::KILL).unwrap();
        }
    })));
    let _ = run(&ws, case.op);
    unreachable!("the process dies at a seam of the operation");
}

/// `SIGKILL` at every seam: the old state up to the decision, the new state
/// from then on, however few of the edits in memory were made.
#[test]
fn a_process_killed_at_any_seam_restarts_with_the_old_or_the_new_state() {
    for (number, case) in cases().iter().enumerate() {
        let state = fixture();
        let ws = Workspace::open(state.path(), &[]);
        let old = contents(&ws.dump());
        let seams = Arc::new(Mutex::new(Vec::new()));
        let log = seams.clone();
        ws.set_hook(Some(Arc::new(move |seam| log.lock().unwrap().push(seam))));
        run(&ws, case.op).unwrap();
        let seams = seams.lock().unwrap().clone();
        assert_eq!(seams[..2], [Seam::BeforeCommit, Seam::AfterCommit]);
        for (index, seam) in seams.iter().enumerate() {
            let state = fixture();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "killed_child", "--test-threads=1"])
                .env("JJFSD_NAMESPACE_CHILD_STATE", state.path())
                .env("JJFSD_NAMESPACE_CHILD_CASE", number.to_string())
                .env("JJFSD_NAMESPACE_CHILD_SEAM", index.to_string())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            // Waited for and killed by this thread alone: once it is reaped,
            // its PID can name another process.
            let deadline = Instant::now() + DEADLINE;
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    panic!("{:?} at {seam:?} hangs", case.op);
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(status.signal(), Some(libc::SIGKILL), "{:?}", case.op);
            let want = if *seam == Seam::BeforeCommit {
                old.clone()
            } else {
                expected(case, &old, b"")
            };
            let got = restarted(state.path());
            assert_eq!(got, want, "{:?} killed at {seam:?}", case.op);
        }
    }
}

/// The decision before the dispatch, instead of in the first callback: a
/// refusal by the core then comes too late. The workspace has to stop.
#[test]
fn a_decision_before_the_dispatch_is_too_early() {
    let state = fixture();
    let mut ws = Workspace::open(state.path(), &[]);
    ws.commit_point = CommitPoint::BeforeDispatch;
    let old = contents(&ws.dump());
    let case = &cases()[3];
    ws.fail_lookup(Some(4));
    assert_eq!(run(&ws, case.op).unwrap_err().errno(), libc::EIO);
    assert_eq!(contents(&ws.dump()), old);
    let new = expected(case, &old, b"");
    assert_ne!(old, new);
    assert_eq!(restarted(state.path()), new);
    assert!(ws.is_stopped());
    assert!(ws.read(|_, _| Ok(())).is_err());
}

/// Calls into the core that bypass the gate have no plan, so the first
/// callback refuses them before any edit.
#[test]
fn a_mutation_that_bypasses_the_gate_is_refused_before_its_first_edit() {
    let state = fixture();
    let ws = Workspace::open(state.path(), &[]);
    let before = ws.dump();
    let (a, b) = (ws.ino("a").unwrap(), ws.ino("b").unwrap());
    let src = ws.ino("a/src").unwrap();
    let (core, op) = ws.ungated();
    for flags in [EMPTY, EXCHANGE] {
        assert!(
            core.rename(op, a, "src".as_ref(), b, "dst".as_ref(), flags)
                .is_err()
        );
    }
    assert!(core.unlink(op, a, "src".as_ref()).is_err());
    assert!(core.link(op, src, b, "more".as_ref()).is_err());
    let mode = FileType::RegularFile.to_mode(0o644);
    assert!(core.mknod(op, b, "made".as_ref(), mode).is_err());
    assert_eq!(ws.dump(), before);
    assert_eq!(restarted(state.path()), contents(&before));
}

/// While an operation is armed, only its own edits get in. Another one that
/// bypasses the gate is refused at every point, and does not count as one of
/// the operation's.
#[test]
fn an_edit_outside_the_plan_is_refused_during_an_operation() {
    let points = [
        Seam::BeforeCommit,
        Seam::AfterCommit,
        Seam::AfterEdit(1),
        Seam::AfterEdit(2),
    ];
    for point in points {
        let state = fixture();
        let ws = Arc::new(Workspace::open(state.path(), &[]));
        let old = contents(&ws.dump());
        let (full, x) = (ws.ino("b/full").unwrap(), ws.ino("b/full/x").unwrap());
        let refusals = Arc::new(Mutex::new(Vec::new()));
        let (inner, log) = (ws.clone(), refusals.clone());
        let ran = AtomicBool::new(false);
        ws.set_hook(Some(Arc::new(move |seam| {
            if seam != point || ran.swap(true, Ordering::SeqCst) {
                return;
            }
            // Not on the thread of the rename, which holds its inodes.
            let results = std::thread::scope(|scope| {
                let edits = scope.spawn(|| {
                    let (core, op) = inner.ungated();
                    let unlink = core.unlink(op, full, "x".as_ref());
                    let link = core.link(op, x, full, "more".as_ref());
                    [unlink.err(), link.err()].map(|error| error.map(|error| error.errno()))
                });
                edits.join().unwrap()
            });
            log.lock().unwrap().extend(results);
        })));
        let case = &cases()[0];
        run(&ws, case.op).unwrap();
        ws.set_hook(None);
        assert_eq!(*refusals.lock().unwrap(), [Some(libc::EIO); 2], "{point:?}");
        let new = expected(case, &old, b"");
        assert_eq!(contents(&ws.dump()), new, "{point:?}");
        assert_eq!(restarted(state.path()), new, "{point:?}");
        assert!(!ws.is_stopped(), "{point:?}");
    }
}

/// While names change, all four inodes stay locked. A lookup that bypasses
/// the gate waits for them, and can never read a half-edited directory.
#[test]
fn the_core_holds_every_inode_lock_across_the_edits_of_a_rename() {
    for flags in [EMPTY, EXCHANGE] {
        let state = fixture();
        let ws = Arc::new(Workspace::open(state.path(), &[]));
        let inodes = ["a", "b", "a/src", "b/dst"].map(|path| ws.ino(path).unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (inner, log) = (ws.clone(), seen.clone());
        ws.set_hook(Some(Arc::new(move |seam| {
            // Another thread: the one that renames holds the locks itself.
            let (locked, gated) = std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        let locked = inodes.map(|ino| {
                            let inode = inner.store().get_inode(ino).unwrap();
                            let free = inode.try_lock();
                            matches!(free, Err(TryLockError::WouldBlock))
                        });
                        (locked, !inner.admits_a_reader())
                    })
                    .join()
                    .unwrap()
            });
            log.lock().unwrap().push((seam, locked, gated));
        })));
        run(&ws, Op::Rename("a/src", "b/dst", flags)).unwrap();
        ws.set_hook(None);
        let seen = seen.lock().unwrap();
        let edits = if flags == EXCHANGE { 4 } else { 3 };
        assert_eq!(seen.len(), edits + 3);
        for (seam, locked, gated) in seen.iter() {
            assert_eq!(*locked, [*seam != Seam::AfterDispatch; 4], "{seam:?}");
            assert!(gated, "{seam:?}");
        }
    }
}

/// The core drops the parent's lock between `mknod` and `open`. A lookup that
/// bypasses the gate finds the file there, one that uses it has to wait.
#[test]
fn the_gate_hides_a_created_file_until_it_is_open() {
    let state = fixture();
    let ws = Arc::new(Workspace::open(state.path(), &[]));
    let dir = ws.ino("b").unwrap();
    let seen = Arc::new(Mutex::new(None));
    let (inner, log) = (ws.clone(), seen.clone());
    ws.set_hook(Some(Arc::new(move |seam| {
        if seam == Seam::Open {
            // The child is locked here, so ask its directory alone.
            let found = inner.store().get_inode(dir).unwrap();
            let mut found = found.lock().unwrap();
            let (core, op) = inner.ungated();
            let context = core.create_context(op);
            let found = found
                .try_as_dir_mut()
                .unwrap()
                .lookup(&context, "made".as_ref())
                .unwrap();
            *log.lock().unwrap() = Some((found.is_some(), inner.admits_a_reader()));
        }
    })));
    run(&ws, Op::Create("b/made")).unwrap();
    ws.set_hook(None);
    assert_eq!(*seen.lock().unwrap(), Some((true, false)));
    let found = ws
        .read(|core, op| core.lookup(op, dir, "made".as_ref()))
        .unwrap();
    assert!(matches!(found, LookupResult::Found(_)));
}

/// A cancel that arrives before the decision refuses the rename. A caller
/// that goes away later does not stop it, because the core is synchronous.
#[test]
fn a_cancel_refuses_before_the_decision_and_is_ignored_after_it() {
    let case = &cases()[3];
    for late in [false, true] {
        let state = fixture();
        let ws = Arc::new(Workspace::open(state.path(), &[]));
        let before = ws.dump();
        let (a, b) = (ws.ino("a").unwrap(), ws.ino("b").unwrap());
        let cancel = Arc::new(AtomicBool::new(false));
        let (reached, at_seam) = mpsc::sync_channel(1);
        let (go_on, resume) = mpsc::sync_channel(1);
        let resume = Mutex::new(resume);
        let stop_at = if late {
            Seam::AfterEdit(1)
        } else {
            Seam::BeforeCommit
        };
        ws.set_hook(Some(Arc::new(move |seam| {
            if seam == stop_at {
                reached.send(()).unwrap();
                resume.lock().unwrap().recv_timeout(DEADLINE).unwrap();
            }
        })));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (inner, flag) = (ws.clone(), cancel.clone());
        let (done, result) = mpsc::sync_channel(1);
        let task = runtime.spawn_blocking(move || {
            let result = inner.rename_unless((a, "src"), (b, "dst"), EMPTY, &flag);
            done.send(result.map_err(|error| error.errno())).unwrap();
        });
        at_seam.recv_timeout(DEADLINE).unwrap();
        cancel.store(true, Ordering::SeqCst);
        task.abort();
        drop(task);
        go_on.send(()).unwrap();
        let result = result.recv_timeout(DEADLINE).unwrap();
        let old = contents(&before);
        if late {
            assert_eq!(result, Ok(()));
            let new = expected(case, &old, b"");
            assert_eq!(contents(&ws.dump()), new);
            assert_eq!(restarted(state.path()), new);
        } else {
            assert_eq!(result, Err(libc::EINTR));
            assert_eq!(ws.dump(), before);
            assert_eq!(restarted(state.path()), old);
        }
    }
}

struct PanickingObserver;

impl FsObserver for PanickingObserver {
    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        assert!(!matches!(event.kind, FsEventKind::Renamed { .. }));
        Ok(())
    }
}

/// Keeps a panic of the observer behind it away from the core's locks.
struct Shielded(PanickingObserver);

impl FsObserver for Shielded {
    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        catch_unwind(AssertUnwindSafe(|| self.0.on_event(event)))
            .unwrap_or_else(|_| Err(errno(libc::EIO)))
    }
}

/// A panic half way through the edits does leave them half made in memory.
/// Nobody may look: the workspace stops, and a restart has the whole result.
#[test]
fn a_panic_after_the_decision_stops_the_workspace_and_a_restart_completes_it() {
    for (observed, seam) in [
        (false, Seam::BeforeCommit),
        (false, Seam::AfterCommit),
        (false, Seam::AfterEdit(1)),
        (false, Seam::AfterEdit(2)),
        (false, Seam::AfterEdit(3)),
        (true, Seam::AfterDispatch),
    ] {
        let state = fixture();
        let observers: Vec<Arc<dyn FsObserver>> = if observed {
            vec![Arc::new(PanickingObserver)]
        } else {
            Vec::new()
        };
        let ws = Workspace::open_observed(state.path(), &[], observers);
        let old = contents(&ws.dump());
        let case = &cases()[3];
        ws.set_hook(Some(Arc::new(move |at| {
            assert!(observed || at != seam, "injected");
        })));
        assert!(catch_unwind(AssertUnwindSafe(|| run(&ws, case.op))).is_err());
        assert!(ws.is_stopped());
        assert!(ws.read(|_, _| Ok(())).is_err());
        let want = if seam == Seam::BeforeCommit {
            old
        } else {
            expected(case, &old, b"")
        };
        assert_eq!(restarted(state.path()), want, "{seam:?}");
    }
}

#[test]
fn a_shielded_observer_cannot_stop_the_workspace() {
    let state = fixture();
    let observers: Vec<Arc<dyn FsObserver>> = vec![Arc::new(Shielded(PanickingObserver))];
    let ws = Workspace::open_observed(state.path(), &[], observers);
    let old = contents(&ws.dump());
    let case = &cases()[3];
    run(&ws, case.op).unwrap();
    assert!(!ws.is_stopped());
    assert_eq!(contents(&ws.dump()), expected(case, &old, b""));
}

/// A request that panicked under the shared gate leaves a poisoned inode, on
/// which the core panics. The preparation finds it before the decision.
#[test]
fn an_inode_poisoned_by_an_earlier_request_refuses_the_operation() {
    for poisoned in ["a", "b", "a/src", "b/dst", ""] {
        let state = fixture();
        let ws = Workspace::open(state.path(), &[]);
        let old = contents(&ws.dump());
        let inode = ws.store().get_inode(ws.ino(poisoned).unwrap()).unwrap();
        let (a, b) = (ws.ino("a").unwrap(), ws.ino("b").unwrap());
        let thread = std::thread::spawn(move || {
            let _guard = inode.lock().unwrap();
            panic!("injected");
        });
        assert!(thread.join().is_err());
        let error = ws.rename((a, "src"), (b, "dst"), EMPTY).unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "{poisoned:?}");
        assert_eq!(restarted(state.path()), old, "{poisoned:?}");
    }
}

fn random(seed: &mut u64) -> u64 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    *seed
}

/// Movers never replace a target, so each of the four files has exactly one
/// name whenever a reader looks, whatever fails in between.
#[test]
fn concurrent_readers_see_whole_operations_only() {
    let state = tempfile::tempdir().unwrap();
    fs::create_dir_all(data_dir(state.path())).unwrap();
    let dir = Persist {
        kind: PersistKind::Dir,
        data: String::new(),
        perm: None,
    };
    let mut entries: Entries = ["a", "b"].map(|name| (name.to_owned(), dir.clone())).into();
    for number in 0..4 {
        let data = format!("t{number}");
        fs::write(data_dir(state.path()).join(&data), &data).unwrap();
        entries.insert(format!("a/{number}"), file(&data));
    }
    overlay_index::rewrite(&index_path(state.path()), &entries).unwrap();
    let ws = Workspace::open(state.path(), &[]);
    let dirs = [ws.ino("a").unwrap(), ws.ino("b").unwrap()];
    let done = AtomicUsize::new(0);
    let failed = AtomicUsize::new(0);
    let succeeded = AtomicUsize::new(0);
    const MOVERS: usize = 4;
    std::thread::scope(|scope| {
        for mover in 0..MOVERS {
            let (ws, done, failed, succeeded) = (&ws, &done, &failed, &succeeded);
            scope.spawn(move || {
                let mut seed = 0x9e37_79b9_7f4a_7c15 ^ (mover as u64 + 1);
                for step in 0..100 {
                    let roll = random(&mut seed);
                    let from = (dirs[(roll & 1) as usize], &*format!("{}", roll >> 8 & 7));
                    let to = (
                        dirs[(roll >> 1 & 1) as usize],
                        &*format!("{}", roll >> 16 & 7),
                    );
                    if roll >> 24 & 7 == 0 {
                        ws.fail_append(roll >> 32 & 1 == 0);
                    }
                    let own = format!("own-{mover}");
                    let result = match step % 5 {
                        0 => ws.create(dirs[0], &own).map(|_| ()),
                        1 => ws
                            .ino(&format!("a/{own}"))
                            .and_then(|ino| ws.link(ino, dirs[1], &own)),
                        2 => ws.rename(from, to, EXCHANGE),
                        3 => {
                            let _ = ws.unlink(dirs[1], &own);
                            ws.unlink(dirs[0], &own)
                        }
                        _ => ws.rename(from, to, NOREPLACE),
                    };
                    let count = if result.is_ok() { succeeded } else { failed };
                    count.fetch_add(1, Ordering::SeqCst);
                }
                done.fetch_add(1, Ordering::SeqCst);
            });
        }
        for _ in 0..2 {
            scope.spawn(|| {
                let mut last = false;
                while !last {
                    last = done.load(Ordering::SeqCst) == MOVERS;
                    let seen = ws.dump_gated().unwrap();
                    for number in 0..4 {
                        let data = format!("t{number}");
                        let names: Vec<_> = seen
                            .values()
                            .filter(|found| found.entry.data == data)
                            .collect();
                        assert_eq!(names.len(), 1, "{data}");
                        assert_eq!(names[0].bytes, data.as_bytes());
                    }
                }
            });
        }
    });
    assert!(!ws.is_stopped());
    assert!(failed.load(Ordering::SeqCst) > 0);
    assert!(succeeded.load(Ordering::SeqCst) > 0);
    assert_eq!(restarted(state.path()), contents(&ws.dump()));
}

/// A tracked move has no record, in legacy and here: a restart shows the
/// tree's own names. This asks for no more than that.
#[test]
fn a_tracked_rename_is_whole_in_memory_and_reverts_at_a_restart_like_legacy() {
    let (cas, root) = write_support_dirs::fixture();
    let legacy = Mount::new(cas, root.clone());
    legacy.rename("src/lib.rs", "a.txt");
    assert_eq!(legacy.read("a.txt"), b"lib");
    assert!(legacy.try_ino("src/lib.rs").is_err());
    let legacy = legacy.crash(root);
    let legacy = ["a.txt", "src/lib.rs"].map(|path| legacy.read(path));
    assert_eq!(legacy, [b"alpha".to_vec(), b"lib".to_vec()]);

    let state = fixture();
    let base: &[(&str, &[u8])] = &[("b/a.txt", b"alpha"), ("a/lib.rs", b"lib")];
    let ws = Workspace::open(state.path(), base);
    let before = ws.dump();
    let index = fs::read(index_path(state.path())).unwrap();
    ws.fail_lookup(Some(4));
    let op = Op::Rename("a/lib.rs", "b/a.txt", EMPTY);
    assert!(run(&ws, op).is_err());
    assert_eq!(ws.dump(), before);
    run(&ws, op).unwrap();
    assert_eq!(ws.dump()["b/a.txt"].bytes, b"lib");
    assert!(!ws.dump().contains_key("a/lib.rs"));
    assert_eq!(fs::read(index_path(state.path())).unwrap(), index);
    drop(ws);
    let ws = Workspace::open(state.path(), base);
    let after = ws.dump();
    let ours = ["b/a.txt", "a/lib.rs"].map(|path| after[path].bytes.clone());
    assert_eq!(ours, legacy);
}
