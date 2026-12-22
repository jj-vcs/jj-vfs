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

//! A consumer-side transaction over the unchanged public `VfsCore` API: the
//! prototype that `core_namespace_contract.rs` tries to break. Not production
//! code.
//!
//! * **Decision:** one namespace operation has one decision, the write of its
//!   record to the real overlay index. It is made inside the first mutating
//!   backend callback ([`Shared::admit`]), after the core has locked and
//!   verified every inode and before any name changed. Until then a failure
//!   returns an error and changes nothing. From then on no callback may fail.
//! * **Preparation:** everything that can fail runs before dispatch, under the
//!   exclusive gate: the checks the core leaves out, a usable index handle, the
//!   bytes file and the inode of a create.
//! * **Records:** a move, a create, a link and an unlink are one index line
//!   each. An exchange has no line of its own, so it replaces the whole index
//!   through a temporary file and a rename. The format is unchanged.
//! * **Lock order:** gate, then inodes in ascending order (the core), then
//!   [`Shared::state`]. No hook, core call or inode lock is taken under the
//!   state lock.
//! * **Fail-stop:** a panic under the exclusive gate poisons it. A committed
//!   operation that does not complete sets `stopped`. Both refuse all further
//!   requests, and a reopen recovers the committed state.
//! * **Files:** `files` has what one open file needs (create with open, append,
//!   sync, last close), `remote` a file whose bytes come from a slow store.
//! * **Limits:** entries are UTF-8 names that the index holds, or tracked files
//!   without a record. A move between the two classes is refused here.

#![allow(dead_code)]

pub mod files;
pub mod naive;
pub mod remote;

use std::any::Any;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::RwLock;
use std::sync::RwLockWriteGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::DirectoryBackend;
use core_vfs::core_vfs::backends::InMemoryDirectory;
use core_vfs::core_vfs::backends::InMemorySymlink;
use core_vfs::core_vfs::backends::OpendirResult;
use core_vfs::core_vfs::backends::ReaddirCallback;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::fs_observer::FsObserver;
use core_vfs::core_vfs::fs_observer::FsObservers;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::inode_store::InodeStore;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::test_fs_context::TestFsContext;
use core_vfs::core_vfs::types::BackendAttr;
use core_vfs::core_vfs::types::FileAttr;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::vfs_core::VfsCore;
use jjfsd::overlay_index;
use jjfsd::overlay_index::Journal;
use jjfsd::overlay_index::Persist;
use jjfsd::overlay_index::PersistKind;

use self::files::DiskFile;
use self::files::Files;
use self::files::Orphans;

pub type Entries = BTreeMap<String, Persist>;

pub fn errno(code: i32) -> VfsError {
    VfsError::from_errno(code)
}

fn io_error(error: io::Error) -> VfsError {
    errno(error.raw_os_error().unwrap_or(libc::EIO))
}

/// Runs the body of a `core_limit_*` test: what the dispatcher does without
/// the rules of the consumer. Any failure in it says that the core changed.
pub fn core_limit(body: impl FnOnce()) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(body)) {
        let seen = (payload.downcast_ref::<String>().map(String::as_str))
            .or_else(|| payload.downcast_ref::<&str>().copied())
            .unwrap_or("a panic without a message");
        panic!("this limit is lifted, update the consumer. Seen: {seen}");
    }
}

/// A point of an operation where a test runs something.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seam {
    /// In the first mutating callback, before the decision.
    BeforeCommit,
    /// In the first mutating callback, decided, before the first edit.
    AfterCommit,
    /// After the given number of name edits, in the callback that made it.
    AfterEdit(usize),
    /// In the open of a file, for a create after its `mknod`.
    Open,
    /// The core returned, the exclusive gate is still held.
    AfterDispatch,
    /// The mode of a write is set, the core not called yet.
    Armed,
    /// In a write that appends, after it chose the end of the file.
    EndChosen,
    /// In a sync, before the first flush, with no lock and no gate held.
    Sync,
}

pub type Hook = Arc<dyn Fn(Seam) + Send + Sync>;

/// A name edit the core makes through a backend callback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    dir: InodeId,
    name: OsString,
    /// The inode the name gets, or `None` when it goes away.
    child: Option<InodeId>,
}

/// What the index must hold for an operation to survive a restart.
pub enum Record {
    /// A tracked entry: legacy has no durable record of its move either.
    Untracked,
    Move(String, String),
    Set(String, Persist),
    Remove(String),
    Exchange(String, String),
}

/// When the decision is written.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CommitPoint {
    FirstCallback,
    /// The weaker variant: the core can still refuse after the decision.
    BeforeDispatch,
}

struct Plan {
    record: Record,
    expected: Vec<Edit>,
    /// The inode of a create, complete, not in the store yet.
    staged: Option<Inode>,
    cancel: Arc<AtomicBool>,
    committed: bool,
    applied: usize,
}

/// The real overlay index, its entries, and the handle that appends to it.
struct Index {
    path: PathBuf,
    entries: Entries,
    /// `None` after a failed append (the handle has the refused line queued)
    /// or a replaced file. [`Index::ready`] opens it again.
    journal: Option<Journal>,
}

/// `path`, or a path below it, moved from `old` to `new`.
fn rebased(path: &str, old: &str, new: &str) -> Option<String> {
    let rest = path.strip_prefix(old)?;
    (rest.is_empty() || rest.starts_with('/')).then(|| format!("{new}{rest}"))
}

fn exchanged(entries: &Entries, a: &str, b: &str) -> Entries {
    entries
        .iter()
        .map(|(path, entry)| {
            let path = rebased(path, a, b)
                .or_else(|| rebased(path, b, a))
                .unwrap_or_else(|| path.clone());
            (path, entry.clone())
        })
        .collect()
}

impl Index {
    /// Makes the file hold exactly `entries` and opens it for appending. Runs
    /// in the preparation, so a failure refuses the operation.
    fn ready(&mut self) -> io::Result<()> {
        if self.journal.is_some() {
            return Ok(());
        }
        overlay_index::cut_torn_tail(&self.path)?;
        let loaded = overlay_index::load_checked(&self.path)?;
        if !loaded.intact || loaded.entries != self.entries {
            overlay_index::rewrite(&self.path, &self.entries)?;
        }
        self.journal = Some(Journal::open(&self.path, self.entries.clone())?);
        Ok(())
    }

    /// Writes the decision. On an error a reader of the file finds the old
    /// entries: a refused line has no newline, and a failed replacement left
    /// the file alone.
    fn commit(&mut self, record: &Record) -> io::Result<()> {
        let journal = self
            .journal
            .as_mut()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
        let written = match record {
            Record::Untracked => return Ok(()),
            Record::Move(old, new) => journal.mv_ahead(old, new),
            Record::Set(path, entry) => journal.set_ahead(path, entry),
            Record::Remove(path) => journal.rm(path),
            Record::Exchange(a, b) => {
                let next = exchanged(&self.entries, a, b);
                overlay_index::rewrite(&self.path, &next)?;
                // Opening the new file can fail, which is too late here.
                self.entries = next;
                self.journal = None;
                return Ok(());
            }
        };
        if let Err(error) = written {
            // `rm` stays queued in this handle and would come true with the
            // next line, after the caller was told that the unlink failed.
            self.journal = None;
            return Err(error);
        }
        match record {
            Record::Move(old, new) => {
                self.entries
                    .retain(|path, _| rebased(path, new, "").is_none());
                self.entries = std::mem::take(&mut self.entries)
                    .into_iter()
                    .map(|(path, entry)| (rebased(&path, old, new).unwrap_or(path), entry))
                    .collect();
            }
            Record::Set(path, entry) => {
                self.entries.insert(path.clone(), entry.clone());
            }
            Record::Remove(path) => {
                self.entries.remove(path);
            }
            Record::Untracked | Record::Exchange(..) => {}
        }
        Ok(())
    }
}

struct State {
    index: Index,
    plan: Option<Plan>,
    /// Fail the n-th name lookup from now that the core makes.
    fail_lookup: Option<usize>,
}

/// What every directory of one workspace shares.
pub struct Shared {
    state: Mutex<State>,
    hook: Mutex<Option<Hook>>,
    stopped: AtomicBool,
    files: Files,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn run_hook(&self, seam: Seam) {
        let hook = self.hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(seam);
        }
    }

    fn write_decision(&self) -> VfsResult<()> {
        let mut state = self.state();
        let State { index, plan, .. } = &mut *state;
        let plan = plan.as_mut().ok_or_else(|| errno(libc::EIO))?;
        if plan.cancel.load(Ordering::SeqCst) {
            return Err(errno(libc::EINTR));
        }
        index.commit(&plan.record).map_err(io_error)?;
        plan.committed = true;
        Ok(())
    }

    /// Lets the core make `edit`, which must belong to the armed operation.
    /// The first one writes the decision. Returns the number of the edit.
    fn admit(&self, edit: &Edit) -> VfsResult<usize> {
        let decided = {
            let state = self.state();
            match &state.plan {
                Some(plan) if plan.expected.contains(edit) => plan.committed,
                _ => return Err(errno(libc::EIO)),
            }
        };
        if !decided {
            self.run_hook(Seam::BeforeCommit);
            self.write_decision()?;
            self.run_hook(Seam::AfterCommit);
        }
        let mut state = self.state();
        let plan = state.plan.as_mut().expect("the plan outlives its dispatch");
        plan.expected.retain(|other| other != edit);
        plan.applied += 1;
        Ok(plan.applied)
    }
}

/// A directory whose edits are admitted by [`Shared::admit`].
pub struct StagedDir {
    inner: InMemoryDirectory,
    shared: Arc<Shared>,
}

impl StagedDir {
    fn edit(&self, name: &OsStr, child: Option<InodeId>) -> Edit {
        Edit {
            dir: self.inner.inode_id(),
            name: name.to_owned(),
            child,
        }
    }
}

impl DirectoryBackend for StagedDir {
    fn is_empty(&mut self, _: &FsContext<'_>) -> VfsResult<bool> {
        Ok(self.inner.is_empty())
    }

    fn lookup(&mut self, _: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>> {
        let mut state = self.shared.state();
        if let Some(left) = state.fail_lookup.as_mut() {
            *left -= 1;
            if *left == 0 {
                state.fail_lookup = None;
                return Err(errno(libc::EIO));
            }
        }
        Ok(self.inner.lookup(name))
    }

    fn find_name_by_inode(
        &mut self,
        _: &FsContext<'_>,
        child: InodeId,
    ) -> VfsResult<Option<OsString>> {
        Ok(self.inner.find_name_by_inode(child))
    }

    fn opendir(&mut self, _: &FsContext<'_>, _: OpenFlags) -> VfsResult<OpendirResult> {
        Ok(OpendirResult {
            directory_handle: FileHandle::new(0),
            can_cache: false,
        })
    }

    fn releasedir(&mut self, _: &FsContext<'_>, _: FileHandle) -> VfsResult<()> {
        Ok(())
    }

    fn readdir(
        &mut self,
        _: &FsContext<'_>,
        _: FileHandle,
        parent: InodeId,
        offset: u64,
        reply: ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.inner.readdir(parent, offset, reply)
    }

    fn add_child(
        &mut self,
        _: &FsContext<'_>,
        name: OsString,
        child: InodeId,
        kind: FileType,
    ) -> VfsResult<()> {
        let edit = self.edit(&name, Some(child));
        let number = self.shared.admit(&edit)?;
        self.inner.add_child(name, child, kind)?;
        self.shared.run_hook(Seam::AfterEdit(number));
        Ok(())
    }

    fn remove_child(&mut self, _: &FsContext<'_>, name: &OsStr) -> VfsResult<Option<InodeId>> {
        let number = self.shared.admit(&self.edit(name, None))?;
        let removed = self.inner.remove_child(name);
        self.shared.run_hook(Seam::AfterEdit(number));
        Ok(removed)
    }

    fn mknod(&mut self, context: &FsContext<'_>, name: &OsStr, _: u32) -> VfsResult<InodeId> {
        let staged = {
            let state = self.shared.state();
            state
                .plan
                .as_ref()
                .and_then(|plan| plan.staged.as_ref())
                .map(|inode| (inode.id, inode.file_type))
        };
        let (ino, kind) = staged.ok_or_else(|| errno(libc::EIO))?;
        let number = self.shared.admit(&self.edit(name, Some(ino)))?;
        let inode = self
            .shared
            .state()
            .plan
            .as_mut()
            .and_then(|plan| plan.staged.take())
            .expect("a create stages its inode");
        // Complete in the store before its name can be looked up.
        context.inode_store.store_inode(inode);
        self.inner.add_child(name.to_owned(), ino, kind)?;
        self.shared.run_hook(Seam::AfterEdit(number));
        Ok(ino)
    }

    fn mkdir(&mut self, _: &FsContext<'_>, _: &OsStr, _: u32) -> VfsResult<InodeId> {
        Err(errno(libc::ENOSYS))
    }

    fn symlink(&mut self, _: &FsContext<'_>, _: &OsStr, _: &OsStr) -> VfsResult<InodeId> {
        Err(errno(libc::ENOSYS))
    }

    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.inner.attributes())
    }

    fn setattr(
        &mut self,
        _: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Ok(self.inner.setattr(size, atime, mtime, ctime, perm))
    }
}

/// Everything about one name that an operation may not change by accident.
#[derive(Clone, Debug, PartialEq)]
pub struct Seen {
    pub ino: InodeId,
    pub parents: Vec<InodeId>,
    pub attr: FileAttr,
    pub entry: Persist,
    pub bytes: Vec<u8>,
}

/// One workspace: the gate, the unchanged dispatcher and the backends' state.
pub struct Workspace {
    gate: RwLock<()>,
    core: VfsCore,
    store: Arc<InodeStore>,
    shared: Arc<Shared>,
    data_dir: PathBuf,
    next_data: AtomicU64,
    op: OpContext,
    pub commit_point: CommitPoint,
}

pub fn index_path(state_dir: &Path) -> PathBuf {
    state_dir.join("overlay/index")
}

/// The first number of a `new-<number>` bytes file that nothing in `dir` has
/// yet: a reopened workspace must not take the name of an earlier one.
fn first_unused_data(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 1;
    };
    entries
        .filter_map(|entry| {
            let name = entry.unwrap().file_name();
            name.to_str()?.strip_prefix("new-")?.parse::<u64>().ok()
        })
        .max()
        .map_or(1, |last| last + 1)
}

pub fn data_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("overlay/data")
}

pub fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn dir_kind(ino: InodeId, shared: &Arc<Shared>) -> InodeKind {
    InodeKind::Directory {
        backend: Box::new(StagedDir {
            inner: InMemoryDirectory::new(ino, 0o755, SystemTime::now()),
            shared: shared.clone(),
        }),
    }
}

impl Workspace {
    /// Replays the index under `state_dir` over the tracked files `base`.
    pub fn open(state_dir: &Path, base: &[(&str, &[u8])]) -> Self {
        Self::open_observed(state_dir, base, Vec::new())
    }

    pub fn open_observed(
        state_dir: &Path,
        base: &[(&str, &[u8])],
        observers: Vec<Arc<dyn FsObserver>>,
    ) -> Self {
        let path = index_path(state_dir);
        let entries = overlay_index::load(&path).unwrap();
        // From here on the file is whole and starts with its version.
        overlay_index::rewrite(&path, &entries).unwrap();
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                index: Index {
                    path,
                    entries: entries.clone(),
                    journal: None,
                },
                plan: None,
                fail_lookup: None,
            }),
            hook: Mutex::new(None),
            stopped: AtomicBool::new(false),
            files: Files::default(),
        });
        let orphans: Arc<dyn FsObserver> = Arc::new(Orphans(shared.clone()));
        let observers = std::iter::once(orphans).chain(observers).collect();
        let ctx = TestFsContext::new();
        let store = ctx.inode_store().clone();
        let workspace = Self {
            gate: RwLock::new(()),
            core: VfsCore::new(
                ctx.runtime().clone(),
                ctx.clock().clone(),
                store.clone(),
                ctx.extensions().clone(),
                Arc::new(FsObservers::new(observers)),
            ),
            store,
            shared,
            data_dir: data_dir(state_dir),
            next_data: AtomicU64::new(first_unused_data(&data_dir(state_dir))),
            op: ctx.op_context(),
            commit_point: CommitPoint::FirstCallback,
        };
        workspace.load(&entries, state_dir, base);
        workspace
    }

    fn load(&self, entries: &Entries, state_dir: &Path, base: &[(&str, &[u8])]) {
        let kind = dir_kind(InodeId::ROOT, &self.shared);
        self.store.store_inode(Inode::new(
            &self.op.user,
            InodeId::ROOT,
            Vec::new(),
            kind,
            FileType::Directory,
        ));
        let mut files = BTreeMap::new();
        // Parents sort before what is below them.
        for (path, entry) in entries {
            let (dir, name) = split(path);
            let parent = self.ino(dir).unwrap();
            let linked = match entry.kind {
                PersistKind::File { .. } => files.get(&entry.data).copied(),
                PersistKind::Dir | PersistKind::Symlink => None,
            };
            if let Some(ino) = linked {
                self.with_inode(ino, |inode| inode.parents.push(parent))
                    .unwrap();
                self.attach(parent, name, ino, FileType::RegularFile);
                continue;
            }
            let ino = self.store.next_inode_id(parent);
            let (kind, file_type) = match entry.kind {
                PersistKind::Dir => (dir_kind(ino, &self.shared), FileType::Directory),
                PersistKind::Symlink => (
                    InodeKind::Symlink {
                        backend: Box::new(InMemorySymlink::new(&entry.data, SystemTime::now())),
                    },
                    FileType::Symlink,
                ),
                PersistKind::File { .. } => {
                    files.insert(entry.data.clone(), ino);
                    let file = fs::File::options()
                        .read(true)
                        .write(true)
                        .open(self.data_dir.join(&entry.data))
                        .unwrap();
                    (
                        self.file_kind(entry.data.clone(), file).unwrap(),
                        FileType::RegularFile,
                    )
                }
            };
            self.install(parent, name, ino, kind, file_type);
        }
        for (number, (path, bytes)) in base.iter().enumerate() {
            let (dir, name) = split(path);
            let parent = self.ino(dir).unwrap();
            let file = state_dir.join(format!("base-{number}"));
            fs::write(&file, bytes).unwrap();
            let file = fs::File::open(file).unwrap();
            let kind = self.file_kind(format!("base:{number}"), file).unwrap();
            let ino = self.store.next_inode_id(parent);
            self.install(parent, name, ino, kind, FileType::RegularFile);
        }
    }

    fn install(
        &self,
        parent: InodeId,
        name: &str,
        ino: InodeId,
        kind: InodeKind,
        file_type: FileType,
    ) {
        self.store.store_inode(Inode::new(
            &self.op.user,
            ino,
            vec![parent],
            kind,
            file_type,
        ));
        self.attach(parent, name, ino, file_type);
    }

    fn attach(&self, parent: InodeId, name: &str, ino: InodeId, kind: FileType) {
        self.with_dir(parent, |dir| dir.inner.add_child(name.into(), ino, kind))
            .unwrap()
            .unwrap();
    }

    fn file_kind(&self, data: String, file: fs::File) -> io::Result<InodeKind> {
        let now = SystemTime::now();
        let attr = BackendAttr {
            size: file.metadata()?.len(),
            blksize: 4096,
            atime: now,
            mtime: now,
            ctime: now,
            perm: 0o644,
            kind: FileType::RegularFile,
        };
        Ok(InodeKind::File {
            backend: Box::new(DiskFile::new(
                data,
                &self.data_dir,
                file,
                attr,
                self.shared.clone(),
            )),
            open_count: 0,
        })
    }

    /// Runs `f` on an inode. A poisoned one is an error, where the core would
    /// panic, after the decision even.
    fn with_inode<T>(&self, ino: InodeId, f: impl FnOnce(&mut Inode) -> T) -> VfsResult<T> {
        let inode = self
            .store
            .get_inode(ino)
            .ok_or_else(|| errno(libc::ENOENT))?;
        let mut inode = inode.lock().map_err(|_| errno(libc::EIO))?;
        Ok(f(&mut inode))
    }

    fn with_dir<T>(&self, ino: InodeId, f: impl FnOnce(&mut StagedDir) -> T) -> VfsResult<T> {
        self.with_inode(ino, |inode| {
            let backend = inode.try_as_dir_mut()?;
            let backend: &mut dyn Any = backend;
            let dir = backend
                .downcast_mut::<StagedDir>()
                .expect("every directory here is a StagedDir");
            Ok(f(dir))
        })?
    }

    fn peek(&self, dir: InodeId, name: &str) -> VfsResult<Option<(InodeId, FileType)>> {
        let Some(ino) = self.with_dir(dir, |dir| dir.inner.lookup(name.as_ref()))? else {
            return Ok(None);
        };
        Ok(Some((ino, self.with_inode(ino, |inode| inode.file_type)?)))
    }

    /// The inode at `path`, without the core and without the gate.
    pub fn ino(&self, path: &str) -> VfsResult<InodeId> {
        let mut ino = InodeId::ROOT;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            ino = self.peek(ino, name)?.ok_or_else(|| errno(libc::ENOENT))?.0;
        }
        Ok(ino)
    }

    /// The path of a directory. Locks one inode at a time, all the way up, so
    /// it also finds a poisoned ancestor.
    fn dir_path(&self, dir: InodeId) -> VfsResult<String> {
        let mut names = Vec::new();
        let mut at = dir;
        while at != InodeId::ROOT {
            let parent = self
                .with_inode(at, |inode| inode.parents.first().copied())?
                .ok_or_else(|| errno(libc::ENOENT))?;
            let name = self
                .with_dir(parent, |dir| dir.inner.find_name_by_inode(at))?
                .and_then(|name| name.into_string().ok())
                .ok_or_else(|| errno(libc::EIO))?;
            names.push(name);
            at = parent;
        }
        names.reverse();
        Ok(names.join("/"))
    }

    fn is_at_or_below(&self, dir: InodeId, ancestor: InodeId) -> VfsResult<bool> {
        let mut at = dir;
        while at != ancestor {
            if at == InodeId::ROOT {
                return Ok(false);
            }
            at = self
                .with_inode(at, |inode| inode.parents.first().copied())?
                .ok_or_else(|| errno(libc::ENOENT))?;
        }
        Ok(true)
    }

    /// The exclusive gate, with an index that can take a decision.
    fn begin(&self) -> VfsResult<RwLockWriteGuard<'_, ()>> {
        let gate = self.gate.write().map_err(|_| errno(libc::EIO))?;
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(errno(libc::EIO));
        }
        self.shared.state().index.ready().map_err(io_error)?;
        Ok(gate)
    }

    /// A shared request: any number of core calls that see one namespace.
    pub fn read<T>(&self, f: impl FnOnce(&VfsCore, &OpContext) -> VfsResult<T>) -> VfsResult<T> {
        let _gate = self.gate.read().map_err(|_| errno(libc::EIO))?;
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(errno(libc::EIO));
        }
        f(&self.core, &self.op)
    }

    /// The dispatcher without the gate: what production must never use.
    pub fn ungated(&self) -> (&VfsCore, &OpContext) {
        (&self.core, &self.op)
    }

    pub fn store(&self) -> &InodeStore {
        &self.store
    }

    /// Whether a request could enter now.
    pub fn admits_a_reader(&self) -> bool {
        self.gate.try_read().is_ok()
    }

    pub fn is_stopped(&self) -> bool {
        self.gate.is_poisoned() || self.shared.stopped.load(Ordering::SeqCst)
    }

    pub fn set_hook(&self, hook: Option<Hook>) {
        *self.shared.hook.lock().unwrap() = hook;
    }

    pub fn fail_lookup(&self, nth: Option<usize>) {
        self.shared.state().fail_lookup = nth;
    }

    /// The next append writes nothing, or half its line, and fails.
    pub fn fail_append(&self, short: bool) {
        let mut state = self.shared.state();
        state.index.ready().unwrap();
        state
            .index
            .journal
            .as_mut()
            .expect("ready opened it")
            .fail_appends(1, short);
    }

    fn dispatch<T>(
        &self,
        record: Record,
        expected: Vec<Edit>,
        staged: Option<Inode>,
        cancel: &Arc<AtomicBool>,
        call: impl FnOnce() -> VfsResult<T>,
    ) -> VfsResult<T> {
        /// Takes the plan back however the dispatch ends.
        struct Disarm<'a>(&'a Shared);
        impl Drop for Disarm<'_> {
            fn drop(&mut self) {
                if let Ok(mut state) = self.0.state.lock() {
                    state.plan = None;
                }
            }
        }
        self.shared.state().plan = Some(Plan {
            record,
            expected,
            staged,
            cancel: cancel.clone(),
            committed: false,
            applied: 0,
        });
        let _disarm = Disarm(&self.shared);
        if self.commit_point == CommitPoint::BeforeDispatch {
            self.shared.write_decision()?;
        }
        let result = call();
        let incomplete = {
            let state = self.shared.state();
            let plan = state.plan.as_ref().expect("only Disarm takes it");
            plan.committed && (result.is_err() || !plan.expected.is_empty())
        };
        if incomplete {
            self.shared.stopped.store(true, Ordering::SeqCst);
        }
        self.shared.run_hook(Seam::AfterDispatch);
        result
    }

    fn check_name(name: &str) -> VfsResult<()> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(errno(libc::EINVAL));
        }
        if name.len() > 255 {
            return Err(errno(libc::ENAMETOOLONG));
        }
        Ok(())
    }

    fn is_recorded(&self, path: &str) -> bool {
        self.shared.state().index.entries.contains_key(path)
    }

    /// Whether anything below the directory `dir` at `path` is tracked where
    /// `recorded`, or recorded where not.
    fn holds_other_class(&self, dir: InodeId, path: &str, recorded: bool) -> VfsResult<bool> {
        let below: Vec<(String, InodeId)> = self.with_dir(dir, |dir| {
            dir.inner
                .entry_names()
                .filter_map(|name| {
                    let ino = dir.inner.lookup(name)?;
                    Some((name.to_str()?.to_owned(), ino))
                })
                .collect()
        })?;
        for (name, ino) in below {
            let path = join(path, &name);
            if self.is_recorded(&path) != recorded {
                return Ok(true);
            }
            if self.with_inode(ino, |inode| inode.file_type)? == FileType::Directory
                && self.holds_other_class(ino, &path, recorded)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn rename(
        &self,
        from: (InodeId, &str),
        to: (InodeId, &str),
        flags: RenameFlags,
    ) -> VfsResult<()> {
        self.rename_unless(from, to, flags, &Arc::default())
    }

    /// A rename that a set `cancel` refuses, up to the decision.
    pub fn rename_unless(
        &self,
        from: (InodeId, &str),
        to: (InodeId, &str),
        flags: RenameFlags,
        cancel: &Arc<AtomicBool>,
    ) -> VfsResult<()> {
        // Under a gate of its own, after that of the rename.
        self.rename_gated(from, to, flags, cancel)?;
        self.settle()
    }

    fn rename_gated(
        &self,
        (parent, name): (InodeId, &str),
        (new_parent, new_name): (InodeId, &str),
        flags: RenameFlags,
        cancel: &Arc<AtomicBool>,
    ) -> VfsResult<()> {
        let no_replace = flags.contains(RenameFlags::NOREPLACE);
        let exchange = flags.contains(RenameFlags::EXCHANGE);
        let known = RenameFlags::NOREPLACE.bits() | RenameFlags::EXCHANGE.bits();
        if flags.bits() & !known != 0 || (no_replace && exchange) {
            return Err(errno(libc::EINVAL));
        }
        Self::check_name(name)?;
        Self::check_name(new_name)?;
        let _gate = self.begin()?;
        let (src, src_kind) = self
            .peek(parent, name)?
            .ok_or_else(|| errno(libc::ENOENT))?;
        let target = self.peek(new_parent, new_name)?;
        match target {
            None if exchange => return Err(errno(libc::ENOENT)),
            Some(_) if no_replace => return Err(errno(libc::EEXIST)),
            Some((tgt, _)) if tgt == src => return Ok(()),
            _ => {}
        }
        if src_kind == FileType::Directory && self.is_at_or_below(new_parent, src)? {
            return Err(errno(libc::EINVAL));
        }
        if let Some((tgt, tgt_kind)) = target {
            if exchange {
                if tgt_kind == FileType::Directory && self.is_at_or_below(parent, tgt)? {
                    return Err(errno(libc::EINVAL));
                }
            } else {
                match (
                    src_kind == FileType::Directory,
                    tgt_kind == FileType::Directory,
                ) {
                    (true, false) => return Err(errno(libc::ENOTDIR)),
                    (false, true) => return Err(errno(libc::EISDIR)),
                    (true, true) if !self.with_dir(tgt, |dir| dir.inner.is_empty())? => {
                        return Err(errno(libc::ENOTEMPTY));
                    }
                    _ => {}
                }
            }
        }
        let old = join(&self.dir_path(parent)?, name);
        let new = join(&self.dir_path(new_parent)?, new_name);
        let recorded = self.is_recorded(&old);
        if target.is_some() && self.is_recorded(&new) != recorded {
            return Err(errno(libc::EXDEV));
        }
        // What is below a directory goes with it, under the one record.
        if src_kind == FileType::Directory && self.holds_other_class(src, &old, recorded)? {
            return Err(errno(libc::EXDEV));
        }
        if let Some((tgt, FileType::Directory)) = target
            && exchange
            && self.holds_other_class(tgt, &new, recorded)?
        {
            return Err(errno(libc::EXDEV));
        }
        let record = match (recorded, exchange) {
            (false, _) => Record::Untracked,
            (true, false) => Record::Move(old, new),
            (true, true) => Record::Exchange(old, new),
        };
        let edit = |dir, name: &str, child| Edit {
            dir,
            name: name.into(),
            child,
        };
        let mut expected = vec![
            edit(parent, name, None),
            edit(new_parent, new_name, Some(src)),
        ];
        if let Some((tgt, _)) = target {
            expected.push(edit(new_parent, new_name, None));
            if exchange {
                expected.push(edit(parent, name, Some(tgt)));
            }
        }
        self.dispatch(record, expected, None, cancel, || {
            self.core.rename(
                &self.op,
                parent,
                name.as_ref(),
                new_parent,
                new_name.as_ref(),
                flags,
            )
        })
    }

    /// Creates a file and opens it. Its name shows once both are done.
    pub fn create(&self, parent: InodeId, name: &str) -> VfsResult<(InodeId, FileHandle)> {
        let flags = OpenFlags::new(libc::O_RDWR | libc::O_CREAT | libc::O_EXCL);
        let opened = self.create_with(parent, name, flags)?;
        Ok((opened.ino, opened.fh))
    }

    pub fn link(&self, ino: InodeId, parent: InodeId, name: &str) -> VfsResult<()> {
        Self::check_name(name)?;
        let _gate = self.begin()?;
        let entry = self
            .with_inode(ino, Self::entry_of)?
            .filter(|entry| self.is_linkable(entry))
            .ok_or_else(|| errno(libc::EPERM))?;
        if self.peek(parent, name)?.is_some() {
            return Err(errno(libc::EEXIST));
        }
        let path = join(&self.dir_path(parent)?, name);
        let expected = vec![Edit {
            dir: parent,
            name: name.into(),
            child: Some(ino),
        }];
        self.dispatch(
            Record::Set(path, entry),
            expected,
            None,
            &Arc::default(),
            || {
                self.core.link(&self.op, ino, parent, name.as_ref())?;
                // Its answer is an entry, which the kernel will forget.
                self.count_lookup(ino);
                Ok(())
            },
        )
    }

    /// A further name needs a record of a bytes file.
    fn is_linkable(&self, entry: &Persist) -> bool {
        matches!(entry.kind, PersistKind::File { .. })
            && self
                .shared
                .state()
                .index
                .entries
                .values()
                .any(|other| other.data == entry.data)
    }

    pub fn unlink(&self, parent: InodeId, name: &str) -> VfsResult<()> {
        self.unlink_gated(parent, name)?;
        self.settle()
    }

    fn unlink_gated(&self, parent: InodeId, name: &str) -> VfsResult<()> {
        Self::check_name(name)?;
        let _gate = self.begin()?;
        let (_, kind) = self
            .peek(parent, name)?
            .ok_or_else(|| errno(libc::ENOENT))?;
        if kind == FileType::Directory {
            return Err(errno(libc::EISDIR));
        }
        let path = join(&self.dir_path(parent)?, name);
        let record = if self.is_recorded(&path) {
            Record::Remove(path)
        } else {
            Record::Untracked
        };
        let expected = vec![Edit {
            dir: parent,
            name: name.into(),
            child: None,
        }];
        // The bytes file stays: production deletes it after the decision, at
        // the last close. A start sets an unnamed one aside.
        self.dispatch(record, expected, None, &Arc::default(), || {
            self.core.unlink(&self.op, parent, name.as_ref())
        })
    }

    fn entry_of(inode: &mut Inode) -> Option<Persist> {
        match &mut inode.inode_kind {
            InodeKind::Directory { .. } => Some(Persist {
                kind: PersistKind::Dir,
                data: String::new(),
                perm: None,
            }),
            InodeKind::Symlink { backend } => Some(Persist {
                kind: PersistKind::Symlink,
                data: backend.readlink().ok()?.into_string().ok()?,
                perm: None,
            }),
            InodeKind::File { backend, .. } => {
                let backend: &dyn Any = backend.as_ref();
                let file = backend.downcast_ref::<DiskFile>()?;
                Some(Persist {
                    kind: PersistKind::File { executable: false },
                    data: file.data.clone(),
                    perm: Some(0o644),
                })
            }
        }
    }

    /// Everything below the root, as the inodes hold it. Panics if names and
    /// parent links disagree, or if one bytes file has two inodes. The caller
    /// excludes concurrent changes.
    pub fn dump(&self) -> BTreeMap<String, Seen> {
        let context = self.core.create_context(&self.op);
        let mut seen = BTreeMap::new();
        let root = self
            .with_inode(InodeId::ROOT, |inode| inode.getattr(&context).unwrap())
            .unwrap();
        seen.insert(
            String::new(),
            Seen {
                ino: InodeId::ROOT,
                parents: Vec::new(),
                attr: root,
                entry: Persist {
                    kind: PersistKind::Dir,
                    data: String::new(),
                    perm: None,
                },
                bytes: Vec::new(),
            },
        );
        let mut links: BTreeMap<InodeId, Vec<InodeId>> = BTreeMap::new();
        let mut dirs = vec![(String::new(), InodeId::ROOT)];
        while let Some((dir_path, dir)) = dirs.pop() {
            let names: Vec<(String, InodeId)> = self
                .with_dir(dir, |dir| {
                    dir.inner
                        .entry_names()
                        .map(|name| {
                            let ino = dir.inner.lookup(name).unwrap();
                            (name.to_str().unwrap().to_owned(), ino)
                        })
                        .collect()
                })
                .unwrap();
            for (name, ino) in names {
                let path = join(&dir_path, &name);
                links.entry(ino).or_default().push(dir);
                let found = self
                    .with_inode(ino, |inode| {
                        let attr = inode.getattr(&context).unwrap();
                        let bytes = match &mut inode.inode_kind {
                            InodeKind::File { backend, .. } => {
                                let mut bytes = vec![0; attr.size as usize];
                                let read = backend.read(&context, None, 0, &mut bytes).unwrap();
                                assert_eq!(read, bytes.len(), "{path}");
                                bytes
                            }
                            _ => Vec::new(),
                        };
                        Seen {
                            ino,
                            parents: inode.parents.clone(),
                            attr,
                            entry: Self::entry_of(inode).unwrap(),
                            bytes,
                        }
                    })
                    .unwrap();
                if found.entry.kind == PersistKind::Dir {
                    dirs.push((path.clone(), ino));
                }
                seen.insert(path, found);
            }
        }
        let mut by_data = BTreeMap::new();
        for (path, found) in seen.iter().filter(|(path, _)| !path.is_empty()) {
            let mut parents = found.parents.clone();
            let mut named = links[&found.ino].clone();
            parents.sort();
            named.sort();
            assert_eq!(parents, named, "the parent links of {path}");
            if matches!(found.entry.kind, PersistKind::File { .. }) {
                let first = *by_data.entry(&found.entry.data).or_insert(found.ino);
                assert_eq!(first, found.ino, "the aliases of {path}");
            }
        }
        seen
    }

    /// [`Self::dump`] under the shared gate.
    pub fn dump_gated(&self) -> VfsResult<BTreeMap<String, Seen>> {
        self.read(|_, _| Ok(self.dump()))
    }

    /// The names below the root with what the index would record for them.
    pub fn view(&self) -> Entries {
        view_of(&self.dump())
    }
}

pub fn view_of(seen: &BTreeMap<String, Seen>) -> Entries {
    seen.iter()
        .filter(|(path, _)| !path.is_empty())
        .map(|(path, seen)| (path.clone(), seen.entry.clone()))
        .collect()
}
