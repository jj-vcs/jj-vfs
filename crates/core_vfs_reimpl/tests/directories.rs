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

//! Tests of `VirtualDirectory`, `HydratingDirectoryBackend` and the
//! in-memory nodes. Owner: package A2.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsErrorKind;
use core_vfs_reimpl::extensions::Extensions;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::hydrating_directory_backend::HydrateFuture;
use core_vfs_reimpl::hydrating_directory_backend::HydratingDirectoryBackend;
use core_vfs_reimpl::memory_nodes::MemoryChildFactory;
use core_vfs_reimpl::memory_nodes::MemoryFile;
use core_vfs_reimpl::memory_nodes::MemorySymlink;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

/// Owns a multi-thread runtime (never `#[tokio::test]`: `block_on` panics
/// there) and builds contexts over it.
struct Harness {
    runtime: tokio::runtime::Runtime,
    extensions: Extensions,
}

impl Harness {
    fn new() -> Self {
        Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
            extensions: Extensions::empty(),
        }
    }

    fn ctx(&self) -> FsContext<'_> {
        FsContext {
            user_context: UserContext::new(1000, 1000),
            clock: &RealClock,
            extensions: &self.extensions,
            rt: self.runtime.handle(),
        }
    }
}

fn dir_attr() -> BackendAttr {
    BackendAttr {
        kind: FileType::Directory,
        perm: 0o755,
        ..BackendAttr::default_for_file()
    }
}

fn new_dir() -> VirtualDirectory {
    VirtualDirectory::new(dir_attr(), Arc::new(MemoryChildFactory::new()))
}

fn file_child() -> NewChild {
    NewChild::File(Box::new(MemoryFile::new(
        BackendAttr::default_for_file(),
        Vec::new(),
    )))
}

fn ino(n: u64) -> INodeNo {
    INodeNo::new(n)
}

fn os(s: &str) -> OsString {
    OsString::from(s)
}

/// Runs `readdir` from `offset`; stops after `limit` accepted entries (the
/// callback then answers "full" for the next one, which is not counted).
fn list(
    dir: &mut dyn DirectoryBackend,
    ctx: &FsContext<'_>,
    offset: u64,
    limit: usize,
) -> Vec<(OsString, u64)> {
    let mut out = Vec::new();
    dir.readdir(ctx, FileHandle::new(0), offset, &mut |_, off, _, name| {
        if out.len() >= limit {
            return true;
        }
        out.push((name.to_owned(), off));
        false
    })
    .unwrap();
    out
}

// ---- VirtualDirectory ----

#[test]
fn lookup_add_remove_and_counts() {
    let h = Harness::new();
    let ctx = h.ctx();
    let mut dir = new_dir();
    assert!(dir.is_empty(&ctx).unwrap());
    dir.add_child(&ctx, OsStr::new("a"), ino(10), FileType::RegularFile)
        .unwrap();
    dir.add_child(&ctx, OsStr::new("b"), ino(11), FileType::Directory)
        .unwrap();
    assert!(!dir.is_empty(&ctx).unwrap());
    assert_eq!(dir.get_children_count(&ctx).unwrap(), 2);
    let found = dir.lookup(&ctx, OsStr::new("a")).unwrap();
    assert_eq!(found.ino, ino(10));
    assert!(found.new_child.is_none());
    assert_eq!(dir.find_name_by_inode(&ctx, ino(11)).unwrap(), os("b"));
    assert_eq!(
        dir.find_name_by_inode(&ctx, ino(99)).unwrap_err().kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        dir.add_child(&ctx, OsStr::new("a"), ino(12), FileType::RegularFile)
            .unwrap_err()
            .kind(),
        VfsErrorKind::AlreadyExists
    );
    assert_eq!(dir.remove_child(&ctx, OsStr::new("a")).unwrap(), ino(10));
    assert_eq!(
        dir.remove_child(&ctx, OsStr::new("a")).unwrap_err().kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(
        dir.lookup(&ctx, OsStr::new("a")).err().unwrap().kind(),
        VfsErrorKind::NotFound
    );
    assert_eq!(dir.get_children_count(&ctx).unwrap(), 1);
}

#[test]
fn readdir_offsets_stay_stable_across_inserts_and_removals() {
    let h = Harness::new();
    let ctx = h.ctx();
    let mut dir = new_dir();
    for (i, name) in ["a", "b", "c", "d"].iter().enumerate() {
        dir.add_child(
            &ctx,
            OsStr::new(name),
            ino(10 + i as u64),
            FileType::RegularFile,
        )
        .unwrap();
    }
    let before = list(&mut dir, &ctx, 0, usize::MAX);
    assert_eq!(before.len(), 4);
    assert!(
        before
            .iter()
            .all(|(n, off)| *off >= 3 && n != "." && n != "..")
    );
    let offsets: Vec<u64> = before.iter().map(|(_, o)| *o).collect();
    assert!(offsets.windows(2).all(|w| w[0] < w[1]), "{offsets:?}");

    dir.remove_child(&ctx, OsStr::new("b")).unwrap();
    dir.add_child(&ctx, OsStr::new("e"), ino(20), FileType::RegularFile)
        .unwrap();
    let after = list(&mut dir, &ctx, 0, usize::MAX);
    for (name, off) in &before {
        if name != "b" {
            assert!(after.contains(&(name.clone(), *off)), "{name:?} moved");
        }
    }
    assert!(after.iter().all(|(n, _)| n != "b"));
    let e = after.iter().find(|(n, _)| n == "e").unwrap().1;
    assert!(offsets.iter().all(|o| *o < e), "new entries list last");
}

#[test]
fn readdir_paging_resumes_correctly() {
    let h = Harness::new();
    let ctx = h.ctx();
    let mut dir = new_dir();
    for i in 0..5u64 {
        dir.add_child(
            &ctx,
            OsStr::new(&format!("f{i}")),
            ino(10 + i),
            FileType::RegularFile,
        )
        .unwrap();
    }
    let mut seen = Vec::new();
    let mut offset = 2;
    loop {
        let page = list(&mut dir, &ctx, offset, 2);
        if page.is_empty() {
            break;
        }
        assert!(page.len() <= 2);
        offset = page.last().unwrap().1;
        seen.extend(page.into_iter().map(|(n, _)| n));
    }
    assert_eq!(seen, ["f0", "f1", "f2", "f3", "f4"].map(os));

    // Removing the entry the listing stopped at neither repeats nor skips.
    let first = list(&mut dir, &ctx, 2, 2);
    dir.remove_child(&ctx, OsStr::new("f1")).unwrap();
    let rest = list(&mut dir, &ctx, first.last().unwrap().1, usize::MAX);
    let names: Vec<_> = rest.into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["f2", "f3", "f4"].map(os));
}

#[test]
fn entries_is_sorted_and_includes_children_not_handed_over() {
    let h = Harness::new();
    let ctx = h.ctx();
    let mut dir = new_dir();
    dir.add_child(&ctx, OsStr::new("zeta"), ino(10), FileType::RegularFile)
        .unwrap();
    dir.insert_new_child(os("alpha"), ino(11), FileType::RegularFile, file_child())
        .unwrap();
    dir.insert_new_child(
        os("mid"),
        ino(12),
        FileType::Directory,
        NewChild::Directory(Box::new(new_dir())),
    )
    .unwrap();
    assert_eq!(
        dir.insert_new_child(os("mid"), ino(13), FileType::RegularFile, file_child())
            .unwrap_err()
            .kind(),
        VfsErrorKind::AlreadyExists
    );
    assert_eq!(
        dir.entries(),
        vec![
            (os("alpha"), ino(11), FileType::RegularFile),
            (os("mid"), ino(12), FileType::Directory),
            (os("zeta"), ino(10), FileType::RegularFile),
        ]
    );
    // The child is handed over exactly once, on lookup.
    let first = dir.lookup(&ctx, OsStr::new("alpha")).unwrap();
    assert!(matches!(first.new_child, Some(NewChild::File(_))));
    assert!(
        dir.lookup(&ctx, OsStr::new("alpha"))
            .unwrap()
            .new_child
            .is_none()
    );
    assert_eq!(dir.entries().len(), 3);
    // Listing shows un-handed-over children too.
    assert_eq!(list(&mut dir, &ctx, 0, usize::MAX).len(), 3);
}

#[test]
fn creation_goes_through_the_factory() {
    let h = Harness::new();
    let ctx = h.ctx();
    let mut dir = new_dir();
    let mut file = dir
        .mknod(
            &ctx,
            OsStr::new("f"),
            ino(10),
            FileType::RegularFile,
            0o600,
            0,
        )
        .unwrap();
    assert_eq!(file.getattr(&ctx).unwrap().perm, 0o600);
    let mut sub = dir.mkdir(&ctx, OsStr::new("d"), ino(11), 0o750).unwrap();
    assert_eq!(sub.getattr(&ctx).unwrap().kind, FileType::Directory);
    assert!(sub.is_empty(&ctx).unwrap());
    let link = dir
        .symlink(&ctx, OsStr::new("l"), ino(12), OsStr::new("target"))
        .unwrap();
    assert_eq!(link.readlink().unwrap(), os("target"));
    assert_eq!(
        dir.entries(),
        vec![
            (os("d"), ino(11), FileType::Directory),
            (os("f"), ino(10), FileType::RegularFile),
            (os("l"), ino(12), FileType::Symlink),
        ]
    );
    assert_eq!(
        dir.mkdir(&ctx, OsStr::new("d"), ino(13), 0o755)
            .err()
            .unwrap()
            .kind(),
        VfsErrorKind::AlreadyExists
    );
    assert_eq!(dir.get_children_count(&ctx).unwrap(), 3);
}

#[test]
fn attributes_and_digest() {
    let h = Harness::new();
    let ctx = h.ctx();
    let mut dir = new_dir();
    let empty = dir.get_digest(&ctx).unwrap();
    assert_eq!(empty.len(), 64);
    // SHA-256 of the empty input.
    assert_eq!(
        empty,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    dir.add_child(&ctx, OsStr::new("a"), ino(10), FileType::RegularFile)
        .unwrap();
    let one = dir.get_digest(&ctx).unwrap();
    assert_ne!(one, empty);
    // Pinned: sha256("a\0" + mode(0o100000) LE u32 + ino(10) LE u64).
    assert_eq!(
        one,
        "781385ef3763562c4ef5db1b7e84176dddb94f35a9254752623723baca461bcf"
    );
    assert_eq!(dir.get_digest(&ctx).unwrap(), one);

    let t = std::time::UNIX_EPOCH + Duration::from_secs(1234);
    let attr = dir
        .setattr(&ctx, None, Some(t), Some(t), Some(t), Some(0o700))
        .unwrap();
    assert_eq!((attr.perm, attr.mtime, attr.atime), (0o700, t, t));
    assert_eq!(dir.getattr(&ctx).unwrap(), attr);
    let opened = dir.opendir(&ctx, OpenFlags::new(0)).unwrap();
    dir.releasedir(&ctx, opened.directory_handle).unwrap();
}

// ---- Memory nodes ----

#[test]
fn memory_file_read_write_truncate() {
    let h = Harness::new();
    let ctx = h.ctx();
    let mut f = MemoryFile::new(BackendAttr::default_for_file(), b"hello".to_vec());
    assert_eq!(f.getattr(&ctx).unwrap().size, 5);

    let mut buf = [0u8; 3];
    assert_eq!(f.read(&ctx, None, 1, &mut buf).unwrap(), 3);
    assert_eq!(&buf, b"ell");
    // Short read at the end; read past the end is empty.
    let mut buf = [0u8; 10];
    assert_eq!(f.read(&ctx, None, 3, &mut buf).unwrap(), 2);
    assert_eq!(&buf[..2], b"lo");
    assert_eq!(f.read(&ctx, None, 50, &mut buf).unwrap(), 0);

    // Overwrite, extend, and write past the end (zero filled hole).
    assert_eq!(f.write(&ctx, None, 3, b"p!!").unwrap(), 3);
    assert_eq!(f.getattr(&ctx).unwrap().size, 6);
    assert_eq!(f.write(&ctx, None, 8, b"x").unwrap(), 1);
    let mut all = [0u8; 16];
    let n = f.read(&ctx, None, 0, &mut all).unwrap();
    assert_eq!(&all[..n], b"help!!\0\0x");

    // Truncate down and extend.
    let attr = f
        .setattr(&ctx, None, Some(2), None, None, None, None)
        .unwrap();
    assert_eq!(attr.size, 2);
    let n = f.read(&ctx, None, 0, &mut all).unwrap();
    assert_eq!(&all[..n], b"he");
    let attr = f
        .setattr(&ctx, None, Some(4), None, None, None, Some(0o600))
        .unwrap();
    assert_eq!((attr.size, attr.perm), (4, 0o600));
    let n = f.read(&ctx, None, 0, &mut all).unwrap();
    assert_eq!(&all[..n], b"he\0\0");
}

#[test]
fn memory_file_edge_cases() {
    let h = Harness::new();
    let ctx = h.ctx();
    let mut f = MemoryFile::new(BackendAttr::default_for_file(), b"ab".to_vec());
    // A zero-length write past the end does not extend the file.
    assert_eq!(f.write(&ctx, None, 100, b"").unwrap(), 0);
    assert_eq!(f.getattr(&ctx).unwrap().size, 2);
    // The 1 GiB cap fails with EFBIG, for write and for truncate.
    let cap = 1i64 << 30;
    assert_eq!(
        f.write(&ctx, None, cap, b"x").unwrap_err().errno(),
        libc::EFBIG
    );
    let e = f
        .setattr(&ctx, None, Some(cap as u64 + 1), None, None, None, None)
        .unwrap_err();
    assert_eq!(e.errno(), libc::EFBIG);
    assert_eq!(f.getattr(&ctx).unwrap().size, 2);
    // The factory only makes regular files.
    use core_vfs_reimpl::virtual_dir::ChildFactory;
    let factory = MemoryChildFactory::new();
    let e = factory
        .new_file(&ctx, ino(5), OsStr::new("p"), FileType::NamedPipe, 0o644, 0)
        .err()
        .unwrap();
    assert_eq!(e.errno(), libc::ENOTSUP);
    assert!(
        factory
            .new_file(
                &ctx,
                ino(6),
                OsStr::new("f"),
                FileType::RegularFile,
                0o644,
                0
            )
            .is_ok()
    );
}

#[test]
fn memory_symlink_reads_back_target() {
    let h = Harness::new();
    let ctx = h.ctx();
    let mut l = MemorySymlink::new(os("../x"));
    assert_eq!(l.readlink().unwrap(), os("../x"));
    let attr = l.getattr(&ctx).unwrap();
    assert_eq!(attr.kind, FileType::Symlink);
    assert_eq!(attr.size, 4);
}

// ---- HydratingDirectoryBackend ----

struct State {
    calls: Arc<AtomicUsize>,
    fail: bool,
}

type HydrateFn = for<'a> fn(&'a FsContext<'a>, State) -> HydrateFuture<'a, VirtualDirectory>;
type Hydrating = HydratingDirectoryBackend<State, VirtualDirectory, HydrateFn>;

fn hydrate<'a>(_ctx: &'a FsContext<'a>, state: State) -> HydrateFuture<'a, VirtualDirectory> {
    Box::pin(async move {
        state.calls.fetch_add(1, Ordering::SeqCst);
        // A real await point, so the hydrator is not trivially ready.
        tokio::time::sleep(Duration::from_millis(50)).await;
        if state.fail {
            return Err(VfsError::unavailable("server is down"));
        }
        let mut dir = new_dir();
        dir.insert_new_child(os("a"), ino(10), FileType::RegularFile, file_child())?;
        Ok(dir)
    })
}

fn hydrating(calls: &Arc<AtomicUsize>, fail: bool) -> Hydrating {
    HydratingDirectoryBackend::new(
        State {
            calls: calls.clone(),
            fail,
        },
        BackendAttr {
            perm: 0o500,
            ..dir_attr()
        },
        hydrate as HydrateFn,
    )
}

#[test]
fn hydration_happens_once_under_concurrent_lookups() {
    let h = Harness::new();
    let calls = Arc::new(AtomicUsize::new(0));
    // The inode mutex of vfs_core serialises the backend's callers.
    let dir = Mutex::new(hydrating(&calls, false));
    let handed_over = AtomicUsize::new(0);
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let ctx = h.ctx();
                barrier.wait();
                let result = dir.lock().unwrap().lookup(&ctx, OsStr::new("a")).unwrap();
                assert_eq!(result.ino, ino(10));
                if result.new_child.is_some() {
                    handed_over.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1, "hydrator ran exactly once");
    assert_eq!(handed_over.load(Ordering::SeqCst), 1);
    assert!(dir.lock().unwrap().is_hydrated());
}

#[test]
fn getattr_on_unhydrated_directory_makes_no_hydrator_call() {
    let h = Harness::new();
    let ctx = h.ctx();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut dir = hydrating(&calls, false);
    for _ in 0..3 {
        assert_eq!(dir.getattr(&ctx).unwrap().perm, 0o500);
    }
    let opened_none = dir.releasedir(&ctx, FileHandle::new(0));
    assert!(opened_none.is_ok());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(!dir.is_hydrated());
    assert!(dir.not_hydrated().is_some());
    assert!(dir.hydrated().is_none());
    assert!(dir.hydrated_mut().is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // The first call that needs entries hydrates, exactly once.
    assert!(!dir.is_empty(&ctx).unwrap());
    assert!(dir.opendir(&ctx, OpenFlags::new(0)).is_ok());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(dir.is_hydrated());
    assert!(dir.not_hydrated().is_none());
    assert!(dir.hydrated_mut().is_some());
    // Hydrated getattr forwards to the hydrated directory.
    assert_eq!(dir.getattr(&ctx).unwrap().perm, 0o755);
}

#[test]
fn failing_hydrator_returns_the_same_error_every_time() {
    let h = Harness::new();
    let ctx = h.ctx();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut dir = hydrating(&calls, true);
    let first = dir.lookup(&ctx, OsStr::new("a")).err().unwrap();
    assert_eq!(first.kind(), VfsErrorKind::Unavailable);
    assert!(first.message().unwrap().contains("server is down"));
    let second = dir.is_empty(&ctx).unwrap_err();
    let third = dir.opendir(&ctx, OpenFlags::new(0)).unwrap_err();
    let fourth = dir
        .mknod(
            &ctx,
            OsStr::new("x"),
            ino(5),
            FileType::RegularFile,
            0o644,
            0,
        )
        .err()
        .unwrap();
    for e in [&second, &third, &fourth] {
        assert_eq!(e.kind(), first.kind());
        assert_eq!(e.message(), first.message());
        assert_eq!(e.errno(), first.errno());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry");
    assert!(!dir.is_hydrated());
    assert!(dir.hydrated().is_none());
}

#[test]
fn hydrating_directory_forwards_mutations_and_exposes_itself() {
    let h = Harness::new();
    let ctx = h.ctx();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut dir = hydrating(&calls, false);
    dir.mkdir(&ctx, OsStr::new("sub"), ino(20), 0o755).unwrap();
    assert_eq!(dir.get_children_count(&ctx).unwrap(), 2);
    assert_eq!(dir.find_name_by_inode(&ctx, ino(20)).unwrap(), os("sub"));
    assert_eq!(dir.remove_child(&ctx, OsStr::new("sub")).unwrap(), ino(20));
    assert_eq!(list(&mut dir, &ctx, 0, usize::MAX).len(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let any = dir.as_any().unwrap();
    assert!(any.downcast_ref::<Hydrating>().is_some());
}

#[test]
fn a_panicking_hydrator_leaves_a_cached_interrupted_error() {
    fn panicking<'a>(_: &'a FsContext<'a>, state: State) -> HydrateFuture<'a, VirtualDirectory> {
        Box::pin(async move {
            state.calls.fetch_add(1, Ordering::SeqCst);
            panic!("hydrator bug");
        })
    }
    let h = Harness::new();
    let ctx = h.ctx();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut dir: Hydrating = HydratingDirectoryBackend::new(
        State {
            calls: calls.clone(),
            fail: false,
        },
        dir_attr(),
        panicking as HydrateFn,
    );
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = dir.is_empty(&ctx);
    }));
    assert!(result.is_err());
    for _ in 0..2 {
        let e = dir.is_empty(&ctx).unwrap_err();
        assert_eq!(e.kind(), VfsErrorKind::Internal);
        assert!(e.message().unwrap().contains("Hydration interrupted"));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "not re-run");
}

/// A context over `rt`, for code that runs inside a runtime.
fn ctx_over<'a>(rt: &'a tokio::runtime::Handle, extensions: &'a Extensions) -> FsContext<'a> {
    FsContext {
        user_context: UserContext::new(1000, 1000),
        clock: &RealClock,
        extensions,
        rt,
    }
}

#[test]
fn hydration_works_inside_spawn_blocking() {
    // The jjfsd Control stream moves to spawn_blocking before it calls in.
    let h = Harness::new();
    let handle = h.runtime.handle().clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut dir = hydrating(&calls, false);
    let (hydrated, dir) = h.runtime.block_on(async move {
        tokio::task::spawn_blocking(move || {
            let extensions = Extensions::empty();
            let ctx = ctx_over(&handle, &extensions);
            let empty = dir.is_empty(&ctx).unwrap();
            (!empty, dir)
        })
        .await
        .unwrap()
    });
    assert!(hydrated);
    assert!(dir.is_hydrated());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn hydration_works_on_a_multi_thread_worker() {
    let h = Harness::new();
    let handle = h.runtime.handle().clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut dir = hydrating(&calls, false);
    let dir = h.runtime.block_on(async move {
        tokio::spawn(async move {
            let extensions = Extensions::empty();
            let ctx = ctx_over(&handle, &extensions);
            assert!(!dir.is_empty(&ctx).unwrap());
            dir
        })
        .await
        .unwrap()
    });
    assert!(dir.is_hydrated());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn hydration_works_directly_inside_block_on() {
    let h = Harness::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut dir = hydrating(&calls, false);
    h.runtime.block_on(async {
        let ctx = h.ctx();
        assert!(!dir.is_empty(&ctx).unwrap());
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_current_thread_runtime_is_refused_and_leaves_the_directory_intact() {
    let h = Harness::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut dir = hydrating(&calls, false);
    let current_thread = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let error = current_thread.block_on(async {
        let ctx = h.ctx();
        dir.is_empty(&ctx).unwrap_err()
    });
    assert_eq!(error.kind(), VfsErrorKind::Internal);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(dir.not_hydrated().is_some());
    // From a plain thread it still works, exactly once.
    let ctx = h.ctx();
    assert!(!dir.is_empty(&ctx).unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn register_file_and_get_digest_forward_to_the_hydrated_directory() {
    let h = Harness::new();
    let ctx = h.ctx();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut dir = hydrating(&calls, false);
    // VirtualDirectory does not support register_file: the wrapper
    // hydrates, then forwards, so the answer is the inner "unimplemented".
    let registered = dir.register_file(
        &ctx,
        OsStr::new("r"),
        ino(30),
        core_vfs_reimpl::backends::RegisteredFile {
            digest: "d".to_owned(),
            size: 1,
            pull_urgency: core_vfs_reimpl::backends::PullUrgency::Lazy,
        },
    );
    assert_eq!(
        registered.err().unwrap().kind(),
        VfsErrorKind::Unimplemented
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let digest = dir.get_digest(&ctx).unwrap();
    assert_eq!(
        digest,
        dir.hydrated_mut().unwrap().get_digest(&ctx).unwrap()
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
