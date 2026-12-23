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

//! Every handle that a file system gave out comes back once, however the mount
//! ends and whatever programs do at that moment.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::num::NonZeroUsize;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use common::MountPoint;
use common::PATIENCE;
use common::abort;
use common::can_mount;
use common::fusermount;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs_fuse::Answer;
use core_vfs_fuse::DirectoryEntry;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::ReadOnly;
use core_vfs_fuse::ReadOperations;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::Wait;
use core_vfs_fuse::WaitLimits;

/// Enough to see that a handle is noted only after the reply.
const ROUNDS: u64 = 40;

/// Directories `d0`, `d1`, … have the inodes from 10, files `f0`, … from here.
const FILES: u64 = 1000;

/// The file whose release panics if that is asked for.
const FIRST_FILE: InodeId = InodeId::new(FILES);

#[derive(Debug, Default)]
struct State {
    open: Vec<(InodeId, u64)>,
    opened: usize,
    released: usize,
    /// Releases of what was not open.
    wrong: usize,
    release_panics: bool,
}

/// Counts handles. Their numbers are used again at once, as in a slab.
struct Counting {
    owner: (u32, u32),
    state: Mutex<State>,
    /// How long an open takes.
    delay: Duration,
    /// Whether all directories share one handle.
    same_handle: bool,
}

#[derive(Clone)]
struct Handles(Arc<Counting>);

impl Handles {
    fn new(at: &MountPoint, delay: Duration, same_handle: bool) -> Self {
        Self(Arc::new(Counting {
            owner: at.owner,
            state: Mutex::default(),
            delay,
            same_handle,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap()
    }

    fn attr(&self, ino: InodeId) -> FileAttr {
        FileAttr {
            ino,
            kind: if ino.as_u64() < FILES {
                FileType::Directory
            } else {
                FileType::RegularFile
            },
            perm: 0o755,
            nlink: 1,
            uid: self.0.owner.0,
            gid: self.0.owner.1,
            blksize: 4096,
            ..FileAttr::zero()
        }
    }

    fn give(&self, ino: InodeId) -> FileHandle {
        thread::sleep(self.0.delay);
        let mut state = self.state();
        let shared = self.0.same_handle && ino.as_u64() < FILES;
        let fh = (0..)
            .find(|fh| shared || !state.open.contains(&(ino, *fh)))
            .unwrap();
        state.opened += 1;
        state.open.push((ino, fh));
        FileHandle::new(fh)
    }

    fn take(&self, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        let mut state = self.state();
        state.released += 1;
        let found = state
            .open
            .iter()
            .position(|open| *open == (ino, fh.as_u64()));
        match found {
            Some(at) => drop(state.open.swap_remove(at)),
            None => state.wrong += 1,
        }
        let panics = state.release_panics && ino == FIRST_FILE;
        drop(state);
        assert!(!panics, "expected by the test");
        Ok(())
    }

    fn assert_all_back(&self, what: &str) {
        let state = self.state();
        assert!(
            state.open.is_empty() && state.wrong == 0,
            "{what}: {state:?}"
        );
        assert_eq!(state.opened, state.released, "{what}");
    }

    fn mount(&self, at: &Path, invalidator: &Invalidator) -> Session {
        let threads = |count| NonZeroUsize::new(count).unwrap();
        let limits = WaitLimits {
            short: threads(3),
            listing: threads(3),
            small_content: threads(1),
            large_content: threads(1),
        };
        let fs = Arc::new(ReadOnly::new(self.clone(), limits));
        let config = SessionConfig::with_long_waits("handles", threads(4));
        Session::mount(fs, at, &config, invalidator).unwrap()
    }
}

impl ReadOperations for Handles {
    fn lookup(&self, _op: &OpContext, _parent: InodeId, name: &OsStr) -> Answer<LookupResult> {
        let name = name.to_str().unwrap();
        let Ok(number) = name[1..].parse::<u64>() else {
            return Answer::Ready(Ok(LookupResult::NotFound { can_cache: false }));
        };
        let first = if name.starts_with('d') { 10 } else { FILES };
        Answer::Ready(Ok(LookupResult::Found(EntryResult {
            attr: self.attr(InodeId::new(first + number)),
            can_cache_attr: false,
            can_cache_name: false,
        })))
    }

    fn getattr(&self, _op: &OpContext, ino: InodeId) -> Answer<AttrResult> {
        Answer::Ready(Ok(AttrResult {
            attr: self.attr(ino),
            can_cache: false,
        }))
    }

    fn readlink(&self, _op: &OpContext, _ino: InodeId) -> Answer<OsString> {
        Answer::Ready(Err(VfsError::from_errno(libc::EINVAL)))
    }

    fn open(&self, _op: &OpContext, ino: InodeId, _flags: OpenFlags) -> VfsResult<FileHandle> {
        Ok(self.give(ino))
    }

    fn read(
        &self,
        _op: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _offset: u64,
        _size: u32,
    ) -> Answer<Vec<u8>> {
        Answer::Ready(Ok(Vec::new()))
    }

    fn release(&self, _op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.take(ino, fh)
    }

    /// Every other directory has to wait.
    fn opendir(&self, _op: &OpContext, ino: InodeId, _flags: OpenFlags) -> Answer<FileHandle> {
        let fs = self.clone();
        if ino.as_u64().is_multiple_of(2) {
            Answer::pending(Wait::Listing, move || Ok(fs.give(ino)))
        } else {
            Answer::Ready(Ok(fs.give(ino)))
        }
    }

    fn readdir(
        &self,
        _op: &OpContext,
        _ino: InodeId,
        _fh: FileHandle,
        _offset: u64,
    ) -> Answer<Vec<DirectoryEntry>> {
        Answer::Ready(Ok(Vec::new()))
    }

    fn releasedir(&self, _op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.take(ino, fh)
    }
}

/// Fails the test instead of waiting forever.
fn stop(session: Session) {
    let (done, ended) = mpsc::channel();
    thread::spawn(move || done.send(session.unmount()));
    ended.recv_timeout(PATIENCE).unwrap().unwrap();
}

/// Opens one after the other, and keeps some, until told to stop or refused.
fn open_all_the_time(at: &Path, first: usize, stopped: &AtomicBool) {
    let mut kept = Vec::new();
    for i in 0.. {
        let kind = if first.is_multiple_of(2) { "d" } else { "f" };
        let opened = File::open(at.join(format!("{kind}{}", (first + i) % 5)));
        match opened {
            Ok(file) if i % 7 == 0 && kept.len() < 20 => kept.push(file),
            Ok(_) => {}
            Err(_) => return,
        }
        if stopped.load(Ordering::SeqCst) {
            return;
        }
    }
}

#[test]
fn every_handle_comes_back_if_the_mount_ends_under_load() {
    if !can_mount() {
        return;
    }
    let ends = ["abort", "outside", "unmount"];
    let mut opened = HashMap::new();
    for round in 0..ROUNDS {
        for end in ends {
            for same_handle in [false, true] {
                let what = format!("{end}, round {round}, same_handle {same_handle}");
                let at = MountPoint::new();
                let delay = Duration::from_micros(round % 4 * 100);
                let fs = Handles::new(&at, delay, same_handle);
                let session = fs.mount(&at.path, &Invalidator::new());
                let device = fs::metadata(&at.path).unwrap().dev();
                let stopped = AtomicBool::new(false);
                thread::scope(|scope| {
                    for first in 0..12 {
                        let (path, stopped) = (&at.path, &stopped);
                        scope.spawn(move || open_all_the_time(path, first, stopped));
                    }
                    thread::sleep(Duration::from_micros(3000 + round * 137));
                    match end {
                        "abort" => abort(device),
                        "outside" => fusermount("-uz", &at.path),
                        _ => {}
                    }
                    scope.spawn(|| {
                        // Opens go on while the session ends.
                        thread::sleep(Duration::from_millis(15));
                        stopped.store(true, Ordering::SeqCst);
                    });
                    stop(session);
                });
                fs.assert_all_back(&what);
                *opened.entry(end).or_insert(0) += fs.state().opened;
            }
        }
    }
    println!("opened: {opened:?}");
    assert!(ends.iter().all(|end| opened[end] > 0), "{opened:?}");
}

#[test]
fn a_release_that_panics_at_the_end_does_not_keep_the_others() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Handles::new(&at, Duration::ZERO, false);
    let invalidator = Invalidator::new();
    let session = fs.mount(&at.path, &invalidator);
    let files: Vec<_> = (0..20)
        .map(|i| File::open(at.path.join(format!("f{i}"))).unwrap())
        .collect();
    fs.state().release_panics = true;
    abort(fs::metadata(&at.path).unwrap().dev());
    stop(session);
    drop(files);
    fs.assert_all_back("after a panic");

    stop(fs.mount(&at.path, &invalidator));
    assert_eq!(fs::read_dir(&at.path).unwrap().count(), 0);
}
