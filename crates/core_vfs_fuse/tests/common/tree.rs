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

//! A tree in the memory of a `VfsCore`, and a file system around it whose
//! answers a test can hold. Knows nothing of FUSE.

#![allow(dead_code)]

use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::InMemoryDirectoryBackend;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_observer::FsObservers;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::test_fs_context::TestFsContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::VfsCore;
use core_vfs_fuse::Answer;
use core_vfs_fuse::DirectoryEntry;
use core_vfs_fuse::ReadOperations;
use core_vfs_fuse::Wait;

/// Every wait of a test ends after this.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// Makes the files of a tree that belongs to one user.
pub struct Tree {
    pub core: VfsCore,
    pub op: OpContext,
}

impl Tree {
    /// Has an empty root.
    pub fn new((uid, gid): (u32, u32)) -> Self {
        let context = TestFsContext::new();
        let user = UserContext::new(uid, gid);
        let root = InMemoryDirectoryBackend::new(InodeId::ROOT, 0o755, SystemTime::UNIX_EPOCH);
        context.inode_store().store_inode(Inode::new(
            &user,
            InodeId::ROOT,
            vec![InodeId::ROOT],
            InodeKind::Directory {
                backend: Box::new(root),
            },
            FileType::Directory,
        ));
        let core = VfsCore::new(
            context.runtime().clone(),
            context.clock().clone(),
            context.inode_store().clone(),
            context.extensions().clone(),
            Arc::new(FsObservers::new(Vec::new())),
        );
        Self {
            core,
            op: OpContext::new(user),
        }
    }

    pub fn directory(&self, parent: InodeId, name: &str) -> InodeId {
        let made = self.core.mkdir(&self.op, parent, OsStr::new(name), 0o755);
        made.unwrap().attr.ino
    }

    pub fn file(&self, parent: InodeId, name: &str, content: &[u8]) -> InodeId {
        let mode = FileType::RegularFile.to_mode(0o644);
        let made = self.core.mknod(&self.op, parent, OsStr::new(name), mode);
        let ino = made.unwrap().attr.ino;
        self.write(ino, content);
        ino
    }

    pub fn symlink(&self, parent: InodeId, name: &str, target: &str) {
        self.core
            .symlink(&self.op, parent, OsStr::new(name), OsStr::new(target))
            .unwrap();
    }

    pub fn write(&self, ino: InodeId, content: &[u8]) {
        let flags = OpenFlags::new(libc::O_WRONLY);
        let fh = self.core.open(&self.op, ino, flags).unwrap().fh;
        let written = self.core.write(&self.op, ino, fh, 0, content).unwrap();
        assert_eq!(written as usize, content.len());
        self.core.release(&self.op, ino, fh).unwrap();
    }
}

#[derive(Default)]
pub struct State {
    /// Reads of these wait.
    pub held: HashSet<InodeId>,
    /// Reads of these fail at once.
    pub broken: HashSet<InodeId>,
    /// Reads of these count as those of large files.
    pub large: HashSet<InodeId>,
    /// Lookups of these wait.
    pub held_names: HashSet<OsString>,
    /// The attributes of these wait.
    pub held_attributes: HashSet<InodeId>,
    /// Opens of these directories wait.
    pub held_directories: HashSet<InodeId>,
    /// Listings of these directories wait.
    pub held_listings: HashSet<InodeId>,
    /// The targets of all symlinks wait.
    pub holds_targets: bool,
    /// Opens of these files block their caller.
    pub held_opens: HashSet<InodeId>,
    /// What is held is answered before the wait, so it can be out of date, and
    /// waits until this is cleared.
    pub answered_before: bool,
    /// The end of the connection comes too late for what is held: it succeeds.
    pub cancels_nothing: bool,
    /// Every held answer says how to cancel it, and it alone.
    pub cancels_each: bool,
    /// The handles that are open now, `true` for a directory, and how many were
    /// opened in all.
    pub open: Vec<(bool, InodeId, FileHandle)>,
    pub opened: usize,
    /// Releases of a handle that was not open.
    pub wrong_releases: usize,
    /// What held answers end with instead of the result.
    pub failure: Option<i32>,
    /// Answers handed out that wait, that began to, and that were given up.
    pub offered: usize,
    pub started: usize,
    pub given_up: usize,
    /// How often the end of the connection was announced.
    pub ended: usize,
    pub calls: Vec<(&'static str, OpContext)>,
    /// The references that the kernel gave back.
    pub forgotten: HashMap<InodeId, u64>,
}

struct Shared {
    tree: Tree,
    state: Mutex<State>,
    changed: Condvar,
}

/// The tree, with some answers held. Clones are the same file system.
#[derive(Clone)]
pub struct HeldFs(Arc<Shared>);

/// Notes an answer that never ran.
struct Offer {
    fs: HeldFs,
    started: bool,
}

impl Drop for Offer {
    fn drop(&mut self) {
        if !self.started {
            self.fs.update(|state| state.given_up += 1);
        }
    }
}

impl HeldFs {
    pub fn new(tree: Tree) -> Self {
        Self(Arc::new(Shared {
            tree,
            state: Mutex::default(),
            changed: Condvar::new(),
        }))
    }

    pub fn tree(&self) -> &Tree {
        &self.0.tree
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap()
    }

    pub fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state());
        self.0.changed.notify_all();
    }

    /// Lets every held answer go on, and holds no more.
    pub fn release_all(&self) {
        self.update(|state| {
            state.answered_before = false;
            state.held.clear();
            state.held_names.clear();
            state.held_attributes.clear();
            state.held_directories.clear();
            state.held_listings.clear();
            state.holds_targets = false;
            state.held_opens.clear();
        });
    }

    /// Waits until `reached`, and fails the test after [`PATIENCE`]. Lets go of
    /// what is held then: this process serves the mount, so it could not end
    /// while a thread of its own still waits for an answer.
    pub fn wait(&self, what: &str, reached: impl Fn(&State) -> bool) {
        let (state, timeout) = self
            .0
            .changed
            .wait_timeout_while(self.state(), PATIENCE, |state| !reached(state))
            .unwrap();
        drop(state);
        if timeout.timed_out() {
            self.release_all();
            panic!("waited in vain for {what}");
        }
    }

    pub fn calls(&self, op: &str) -> usize {
        let state = self.state();
        state.calls.iter().filter(|(name, _)| *name == op).count()
    }

    fn call(&self, name: &'static str, op: &OpContext) -> &VfsCore {
        self.update(|state| state.calls.push((name, *op)));
        &self.0.tree.core
    }

    fn opened(&self, directory: bool, ino: InodeId, fh: FileHandle) -> FileHandle {
        self.update(|state| {
            state.open.push((directory, ino, fh));
            state.opened += 1;
        });
        fh
    }

    fn released(&self, directory: bool, ino: InodeId, fh: FileHandle) {
        self.update(|state| {
            let handle = (directory, ino, fh);
            match state.open.iter().position(|open| *open == handle) {
                Some(index) => drop(state.open.remove(index)),
                None => state.wrong_releases += 1,
            }
        });
    }

    /// The answer of `run`, once `held` is false.
    fn hold<T: Send + 'static>(
        &self,
        wait: Wait,
        held: impl Fn(&State) -> bool + Send + 'static,
        run: impl FnOnce(&VfsCore) -> VfsResult<T> + Send + 'static,
    ) -> Answer<T> {
        if !held(&self.state()) {
            return Answer::Ready(run(&self.0.tree.core));
        }
        self.update(|state| state.offered += 1);
        let before = self.state().answered_before;
        let (run, answered) = if before {
            (None, Some(run(&self.0.tree.core)))
        } else {
            (Some(run), None)
        };
        let mut offer = Offer {
            fs: self.clone(),
            started: false,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let is_cancelled = cancelled.clone();
        let answer = Answer::pending(wait, move || {
            offer.started = true;
            let shared = offer.fs.0.clone();
            offer.fs.update(|state| state.started += 1);
            let (state, timeout) = shared
                .changed
                .wait_timeout_while(offer.fs.state(), PATIENCE, |state| {
                    let held = match before {
                        true => state.answered_before,
                        false => held(state),
                    };
                    held && !is_cancelled.load(Ordering::SeqCst)
                })
                .unwrap();
            if is_cancelled.load(Ordering::SeqCst) {
                return Err(VfsError::from_errno(libc::ECANCELED));
            }
            if timeout.timed_out() {
                return Err(VfsError::from_errno(libc::ETIMEDOUT));
            }
            if let Some(errno) = state.failure {
                return Err(VfsError::from_errno(errno));
            }
            drop(state);
            match (answered, run) {
                (Some(result), _) => result,
                (None, Some(run)) => run(&shared.tree.core),
                (None, None) => unreachable!(),
            }
        });
        match answer {
            Answer::Pending(pending) if self.state().cancels_each => {
                let fs = self.clone();
                Answer::Pending(pending.cancelled_by(move || {
                    fs.update(|_| cancelled.store(true, Ordering::SeqCst));
                }))
            }
            answer => answer,
        }
    }
}

impl ReadOperations for HeldFs {
    /// Cancels what is held.
    fn connection_ended(&self) {
        self.update(|state| {
            state.ended += 1;
            if !state.cancels_nothing {
                state.failure = Some(libc::ECANCELED);
            }
        });
        self.release_all();
    }

    fn lookup(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<LookupResult> {
        self.call("lookup", op);
        let (op, name) = (*op, name.to_owned());
        let held = name.clone();
        self.hold(
            Wait::Short,
            move |state| state.held_names.contains(&held),
            move |core| core.lookup(&op, parent, &name),
        )
    }

    fn getattr(&self, op: &OpContext, ino: InodeId) -> Answer<AttrResult> {
        self.call("getattr", op);
        let op = *op;
        self.hold(
            Wait::Short,
            move |state| state.held_attributes.contains(&ino),
            move |core| core.getattr(&op, ino),
        )
    }

    fn readlink(&self, op: &OpContext, ino: InodeId) -> Answer<OsString> {
        self.call("readlink", op);
        let op = *op;
        self.hold(
            Wait::Short,
            |state| state.holds_targets,
            move |core| core.readlink(&op, ino),
        )
    }

    fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<FileHandle> {
        self.call("open", op);
        self.wait("the open to go on", |state| {
            !state.held_opens.contains(&ino)
        });
        let fh = ReadOperations::open(&self.0.tree.core, op, ino, flags)?;
        Ok(self.opened(false, ino, fh))
    }

    fn read(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> Answer<Vec<u8>> {
        self.call("read", op);
        if self.state().broken.contains(&ino) {
            return Answer::Ready(Err(VfsError::from_errno(libc::EHOSTUNREACH)));
        }
        let op = *op;
        let wait = if self.state().large.contains(&ino) {
            Wait::LargeContent
        } else {
            Wait::SmallContent
        };
        self.hold(
            wait,
            move |state| state.held.contains(&ino),
            move |core| core.read(&op, ino, fh, offset, size),
        )
    }

    fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.released(false, ino, fh);
        ReadOperations::release(self.call("release", op), op, ino, fh)
    }

    fn opendir(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        self.call("opendir", op);
        let (op, fs) = (*op, self.clone());
        self.hold(
            Wait::Listing,
            move |state| state.held_directories.contains(&ino),
            move |core| {
                let fh = ReadOperations::opendir(core, &op, ino, flags).wait()?;
                Ok(fs.opened(true, ino, fh))
            },
        )
    }

    fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
    ) -> Answer<Vec<DirectoryEntry>> {
        self.call("readdir", op);
        let op = *op;
        self.hold(
            Wait::Listing,
            move |state| state.held_listings.contains(&ino),
            move |core| ReadOperations::readdir(core, &op, ino, fh, offset).wait(),
        )
    }

    fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.released(true, ino, fh);
        ReadOperations::releasedir(self.call("releasedir", op), op, ino, fh)
    }

    fn forgotten(&self, ino: InodeId, references: u64) {
        self.update(|state| *state.forgotten.entry(ino).or_default() += references);
    }
}
