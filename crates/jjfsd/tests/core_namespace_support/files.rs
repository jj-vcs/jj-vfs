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

//! The consumer side of open files over the unchanged core: create with open,
//! append, sync and last close.
//!
//! * **Create:** the bytes file is made and measured before dispatch. The index
//!   record is the decision, in the `mknod` callback. The callbacks after it
//!   (`setattr` of the parent, `getattr` and `open` of the child) cannot fail.
//! * **Handles:** [`Files::lives`] knows which handle belongs to which inode,
//!   because the core looks a handle up by its number alone. Each open also has
//!   a token of its own in the backend, passed as `NativeHandle`.
//! * **Append:** the mode of a write is that of the request, not of the open.
//!   The core has no argument for it, so [`Order`] carries it past the core,
//!   one write of a file at a time. The backend chooses the end of the file
//!   under the inode lock, where a truncation cannot come in between.
//! * **Sync:** what to flush is taken under the inode lock, and flushed with no
//!   lock and no gate held, through [`Files::sync`] alone. Observers hear of it
//!   after the last flush. A failure goes to every handle that was open when it
//!   happened.
//! * **Pins:** a write after a snapshot moves the old bytes to the pin. The
//!   live file never changes its bytes file, so a sync under way stays valid.
//! * **Last close:** an inode and its bytes go when it has no name, no handle,
//!   no kernel lookup and no loan, decided under the exclusive gate.
//! * **Lock order:** gate, [`Order::turn`], inode, then the mutexes here, of
//!   which no two are held together.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fs;
use std::io;
#[cfg(target_os = "linux")]
use std::io::IoSlice;
use std::io::Seek as _;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::RwLockReadGuard;
use std::sync::Weak;

use core_vfs::core_vfs::backends::FileBackend;
use core_vfs::core_vfs::backends::FileDescriptor;
use core_vfs::core_vfs::backends::OpenResult;
use core_vfs::core_vfs::fs_observer::FsEvent;
use core_vfs::core_vfs::fs_observer::FsEventKind;
use core_vfs::core_vfs::fs_observer::RenameDestination;
use core_vfs::core_vfs::types::OpenAccessMode;
use core_vfs::core_vfs::vfs_core::LookupResult;

use super::*;

/// A step that a test can make fail, once per injected error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    MakeBytes,
    /// Reads the attributes of a new bytes file: what `getattr` will answer.
    StatBytes,
    RemoveBytes,
    CopyForPin,
    Truncate,
    Release,
    SyncBytes,
    SyncIndex,
    SyncDataDir,
    SyncOverlayDir,
}

/// What the disk does with the next piece of a write.
#[derive(Clone, Copy, Debug)]
pub enum Disk {
    Takes(usize),
    Fails(i32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Done {
    Opened(u64),
    Released(u64),
    Synced(Synced),
    Evicted(InodeId),
}

/// One flush that the disk took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Synced {
    pub step: Step,
    /// The device and inode number of what was flushed, taken from the open
    /// file and not from what the caller says it is.
    pub file: (u64, u64),
    pub data_only: bool,
}

/// What keeps an inode alive besides its names.
#[derive(Default)]
struct Life {
    /// Entry replies that the kernel has not forgotten.
    lookups: u64,
    /// Open handles, each with the last sync failure it was told of.
    handles: BTreeMap<FileHandle, u64>,
    /// Pins, syncs under way and files lent to the kernel.
    loans: usize,
}

#[derive(Default)]
pub struct Files {
    lives: Mutex<BTreeMap<InodeId, Life>>,
    /// Inodes that lost their last name and are not evicted yet.
    orphans: Mutex<BTreeSet<InodeId>>,
    /// Bytes files that no record names and that could not be removed yet.
    undeleted: Mutex<Vec<PathBuf>>,
    faults: Mutex<Vec<(Step, i32)>>,
    disk: Mutex<VecDeque<Disk>>,
    log: Mutex<Vec<Done>>,
    last_token: AtomicU64,
}

impl Files {
    fn step(&self, step: Step) -> io::Result<()> {
        let mut faults = self.faults.lock().unwrap();
        match faults.iter().position(|(at, _)| *at == step) {
            Some(index) => Err(io::Error::from_raw_os_error(faults.remove(index).1)),
            None => Ok(()),
        }
    }

    /// The only way to flush a file or a directory here. It asks the disk, and
    /// notes only what the disk took.
    pub fn sync(&self, step: Step, file: &fs::File, data_only: bool) -> io::Result<()> {
        self.step(step)?;
        if data_only {
            file.sync_data()?;
        } else {
            file.sync_all()?;
        }
        let metadata = file.metadata()?;
        self.note(Done::Synced(Synced {
            step,
            file: (metadata.dev(), metadata.ino()),
            data_only,
        }));
        Ok(())
    }

    pub fn take_log(&self) -> Vec<Done> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }

    fn note(&self, done: Done) {
        self.log.lock().unwrap().push(done);
    }
}

/// Learns from the core which inodes lost their last name.
pub struct Orphans(pub Arc<Shared>);

impl FsObserver for Orphans {
    fn on_event(&self, event: &mut FsEvent<'_>) -> VfsResult<()> {
        let orphan = match &event.kind {
            FsEventKind::Removed {
                child,
                last_link: true,
                ..
            } => child.ino(),
            FsEventKind::Renamed {
                destination:
                    RenameDestination::Overwritten {
                        ino,
                        was_last_link: true,
                    },
                ..
            } => *ino,
            _ => return Ok(()),
        };
        self.0.files.orphans.lock().unwrap().insert(orphan);
        Ok(())
    }
}

/// Carries the mode of a write to the backend and its place back.
#[derive(Default)]
struct Order {
    /// Held by the consumer across one write, so that modes cannot mix.
    turn: Mutex<()>,
    append: Mutex<Option<bool>>,
    landed: Mutex<Option<u64>>,
}

/// The bytes of one version of a file, for a snapshot.
struct PinnedBytes {
    live: Arc<fs::File>,
    len: u64,
    /// The copy, from the first change of the live file on.
    own: Mutex<Option<fs::File>>,
}

/// A pinned version. Given back by [`Workspace::unpin`].
pub struct Pin {
    ino: InodeId,
    bytes: Arc<PinnedBytes>,
}

impl Pin {
    /// Reads outside every core lock. The lock per chunk is what a writer needs
    /// before it changes the live file.
    pub fn read(&self) -> Vec<u8> {
        let mut bytes = vec![0; self.bytes.len as usize];
        for (number, chunk) in bytes.chunks_mut(4096).enumerate() {
            let own = self.bytes.own.lock().unwrap();
            let file = own.as_ref().unwrap_or(&self.bytes.live);
            file.read_exact_at(chunk, number as u64 * 4096).unwrap();
        }
        bytes
    }
}

/// A bytes file the kernel may use. Given back by [`Workspace::take_back`].
pub struct Lent {
    ino: InodeId,
    pub file: Arc<fs::File>,
}

/// A file over a bytes file that is open from the preparation on, so `getattr`
/// has nothing left that can fail, nor has an `open` without `O_TRUNC`.
pub struct DiskFile {
    pub(super) data: String,
    path: PathBuf,
    /// An unchanged file of the tree: there is nothing local to flush.
    tracked: bool,
    file: Arc<fs::File>,
    attr: BackendAttr,
    /// The token of each open, with its flags.
    handles: BTreeMap<u64, OpenFlags>,
    order: Arc<Order>,
    /// Counts changes. `durable` is the count at the last good sync.
    generation: u64,
    durable: Option<u64>,
    /// The number of the last failed sync and its error.
    failure: (u64, i32),
    pinned: Weak<PinnedBytes>,
    /// The kernel had the bytes file, and may still have it mapped.
    lent: bool,
    shared: Arc<Shared>,
}

impl DiskFile {
    pub fn new(
        data: String,
        data_dir: &Path,
        file: fs::File,
        attr: BackendAttr,
        shared: Arc<Shared>,
    ) -> Self {
        Self {
            path: data_dir.join(&data),
            tracked: data.starts_with("base:"),
            data,
            file: Arc::new(file),
            attr,
            handles: BTreeMap::new(),
            order: Arc::default(),
            generation: 0,
            durable: None,
            failure: (0, 0),
            pinned: Weak::new(),
            lent: false,
            shared,
        }
    }

    fn flags_of(&self, fd: Option<FileDescriptor>) -> VfsResult<OpenFlags> {
        match fd {
            Some(FileDescriptor::NativeHandle(token)) => self.handles.get(&token.as_u64()).copied(),
            _ => None,
        }
        .ok_or_else(|| errno(libc::EBADF))
    }

    /// Before the first change after a pin: the old bytes go to the pin.
    fn detach_pin(&mut self) -> io::Result<()> {
        if let Some(pinned) = self.pinned.upgrade() {
            let mut own = pinned.own.lock().unwrap();
            if own.is_none() {
                self.shared.files.step(Step::CopyForPin)?;
                let mut old = vec![0; pinned.len as usize];
                self.file.read_exact_at(&mut old, 0)?;
                let mut copy = tempfile::tempfile()?;
                copy.write_all(&old)?;
                copy.rewind()?;
                *own = Some(copy);
            }
        }
        self.pinned = Weak::new();
        Ok(())
    }

    fn changed(&mut self) {
        self.generation += 1;
        if let Ok(metadata) = self.file.metadata() {
            self.attr.size = metadata.len();
        }
        let now = SystemTime::now();
        self.attr.mtime = now;
        self.attr.ctime = now;
    }

    fn resize(&mut self, size: u64) -> io::Result<()> {
        self.detach_pin()?;
        self.shared.files.step(Step::Truncate)?;
        self.file.set_len(size)?;
        self.changed();
        Ok(())
    }

    /// Writes as much as the disk takes. An error counts only if nothing was
    /// written: the caller has to hear of every byte that reached the file.
    fn write_from(&self, at: u64, data: &[u8]) -> io::Result<usize> {
        let mut done = 0;
        while done < data.len() {
            let rest = &data[done..];
            let step = self.shared.files.disk.lock().unwrap().pop_front();
            let written = match step {
                Some(Disk::Fails(code)) => Err(io::Error::from_raw_os_error(code)),
                Some(Disk::Takes(n)) => {
                    let n = n.min(rest.len());
                    self.file.write_at(&rest[..n], at + done as u64)
                }
                None => self.file.write_at(rest, at + done as u64),
            };
            match written {
                Ok(0) => return Ok(done),
                Ok(n) => done += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if done == 0 => return Err(error),
                Err(_) => return Ok(done),
            }
        }
        Ok(done)
    }

    /// The kernel appends to a lent file without the inode lock, so only the
    /// file system below can choose the end.
    #[cfg(target_os = "linux")]
    fn append_beside_the_kernel(&self, data: &[u8]) -> io::Result<usize> {
        let flags = rustix::io::ReadWriteFlags::APPEND;
        Ok(rustix::io::pwritev2(
            &*self.file,
            &[IoSlice::new(data)],
            0,
            flags,
        )?)
    }

    /// Only Linux lends files to the kernel and has a call for this.
    #[cfg(not(target_os = "linux"))]
    fn append_beside_the_kernel(&self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl FileBackend for DiskFile {
    fn open(&mut self, _: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpenResult> {
        self.shared.run_hook(Seam::Open);
        if flags.contains(libc::O_TRUNC) && flags.access_mode() != OpenAccessMode::ReadOnly {
            self.resize(0).map_err(io_error)?;
        }
        let files = &self.shared.files;
        let token = files.last_token.fetch_add(1, Ordering::Relaxed) + 1;
        self.handles.insert(token, flags);
        files.note(Done::Opened(token));
        Ok(OpenResult {
            fd: FileDescriptor::NativeHandle(FileHandle::new(token)),
            can_cache: false,
        })
    }

    fn release(&mut self, _: &FsContext<'_>, fd: FileDescriptor) -> VfsResult<()> {
        self.flags_of(Some(fd.clone()))?;
        if let FileDescriptor::NativeHandle(token) = fd {
            // First what cannot fail: the core never calls again.
            self.handles.remove(&token.as_u64());
            self.shared.files.note(Done::Released(token.as_u64()));
        }
        self.shared.files.step(Step::Release).map_err(io_error)
    }

    fn read(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        self.file.read_at(buffer, offset as u64).map_err(io_error)
    }

    fn write(
        &mut self,
        _: &FsContext<'_>,
        fd: Option<FileDescriptor>,
        offset: i64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let flags = self.flags_of(fd)?;
        let asked = self.order.append.lock().unwrap().take();
        // Without the consumer's word, the mode of the open.
        let append = asked.unwrap_or(flags.contains(libc::O_APPEND));
        self.detach_pin().map_err(io_error)?;
        let at = if append {
            self.file.metadata().map_err(io_error)?.len()
        } else {
            offset as u64
        };
        if append {
            self.shared.run_hook(Seam::EndChosen);
        }
        let beside = append && self.lent;
        let written = if beside {
            self.append_beside_the_kernel(data)
        } else {
            self.write_from(at, data)
        };
        let written = written.map_err(io_error)?;
        if written > 0 {
            self.changed();
        }
        *self.order.landed.lock().unwrap() = (!beside).then_some(at);
        Ok(written as u32)
    }

    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        if self.lent
            && let Ok(metadata) = self.file.metadata()
        {
            self.attr.size = metadata.len();
        }
        Ok(self.attr)
    }

    fn setattr(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        size: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        let (Some(size), None) = (size, perm) else {
            return Err(errno(libc::ENOSYS));
        };
        self.resize(size).map_err(io_error)?;
        Ok(self.attr)
    }
}

/// The reply to a create.
#[derive(Clone, Copy, Debug)]
pub struct Opened {
    pub ino: InodeId,
    pub fh: FileHandle,
    /// `false` if the name was there and its file was opened.
    pub created: bool,
}

/// The reply to a write. A place other than the offset asked for, or an
/// unknown one, means that the transport must drop the kernel's pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Written {
    pub count: u32,
    pub at: Option<u64>,
}

/// Everything that a failed or finished operation must not leave behind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Residue {
    pub inodes: usize,
    pub handles: usize,
    pub tokens: usize,
    pub loans: usize,
    pub undeleted: usize,
}

/// What one sync covers, taken under the inode lock.
struct Flush {
    file: Arc<fs::File>,
    generation: u64,
    bytes: bool,
    names: bool,
}

/// Keeps an inode while its lock and the gate are free.
struct Loan<'a>(&'a Workspace, InodeId);

impl Drop for Loan<'_> {
    fn drop(&mut self) {
        self.0.end_loan(self.1);
    }
}

impl Workspace {
    pub(super) fn enter(&self) -> VfsResult<RwLockReadGuard<'_, ()>> {
        let gate = self.gate.read().map_err(|_| errno(libc::EIO))?;
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(errno(libc::EIO));
        }
        Ok(gate)
    }

    fn with_file<T>(&self, ino: InodeId, f: impl FnOnce(&mut DiskFile) -> T) -> VfsResult<T> {
        self.with_inode(ino, |inode| {
            let InodeKind::File { backend, .. } = &mut inode.inode_kind else {
                return Err(errno(libc::EINVAL));
            };
            let backend: &mut dyn Any = backend.as_mut();
            let file = backend
                .downcast_mut::<DiskFile>()
                .ok_or_else(|| errno(libc::EINVAL))?;
            Ok(f(file))
        })?
    }

    fn with_life<T>(&self, ino: InodeId, f: impl FnOnce(&mut Life) -> T) -> T {
        f(self
            .shared
            .files
            .lives
            .lock()
            .unwrap()
            .entry(ino)
            .or_default())
    }

    /// The kernel gets one more entry of `ino`.
    pub(super) fn count_lookup(&self, ino: InodeId) {
        self.with_life(ino, |life| life.lookups += 1);
    }

    /// The check that the core leaves out: `fh` is an open handle of `ino`.
    pub(super) fn check_handle(&self, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        let lives = self.shared.files.lives.lock().unwrap();
        let open = lives
            .get(&ino)
            .is_some_and(|life| life.handles.contains_key(&fh));
        open.then_some(()).ok_or_else(|| errno(libc::EBADF))
    }

    pub fn lookup(&self, parent: InodeId, name: &str) -> VfsResult<Option<FileAttr>> {
        let _gate = self.enter()?;
        match self.core.lookup(&self.op, parent, name.as_ref())? {
            LookupResult::Found(entry) => {
                self.with_life(entry.attr.ino, |life| life.lookups += 1);
                Ok(Some(entry.attr))
            }
            LookupResult::NotFound { .. } => Ok(None),
        }
    }

    /// The kernel dropped `count` of the entry replies it got for `ino`.
    pub fn forget(&self, ino: InodeId, count: u64) -> VfsResult<()> {
        self.with_life(ino, |life| -> VfsResult<()> {
            life.lookups = life
                .lookups
                .checked_sub(count)
                .ok_or_else(|| errno(libc::EINVAL))?;
            Ok(())
        })?;
        self.settle()
    }

    /// Opens under a gate the caller holds.
    fn open_held(&self, ino: InodeId, flags: OpenFlags) -> VfsResult<FileHandle> {
        // The core answers `EISDIR` for a symlink too.
        match self.with_inode(ino, |inode| inode.file_type)? {
            FileType::Directory => return Err(errno(libc::EISDIR)),
            FileType::Symlink => return Err(errno(libc::ELOOP)),
            _ => {}
        }
        // A file of another kind has no syncs that fail.
        let told = self.with_file(ino, |file| file.failure.0).unwrap_or(0);
        let fh = self.core.open(&self.op, ino, flags)?.fh;
        self.with_life(ino, |life| life.handles.insert(fh, told));
        Ok(fh)
    }

    pub fn open_file(&self, ino: InodeId, flags: i32) -> VfsResult<FileHandle> {
        let _gate = self.enter()?;
        self.open_held(ino, OpenFlags::new(flags))
    }

    /// `open` with `O_CREAT`: one operation under the exclusive gate.
    pub fn create_with(&self, parent: InodeId, name: &str, flags: OpenFlags) -> VfsResult<Opened> {
        Self::check_name(name)?;
        let _gate = self.begin()?;
        self.retry_deletes();
        let without = |mask: i32| OpenFlags::new(flags.bits() & !mask);
        // Locks the parent, lets it go, then locks the child, whose number may
        // be the lower one.
        if let Some((ino, _)) = self.peek(parent, name)? {
            if flags.contains(libc::O_EXCL) {
                return Err(errno(libc::EEXIST));
            }
            let fh = self.open_held(ino, without(libc::O_CREAT))?;
            self.with_life(ino, |life| life.lookups += 1);
            return Ok(Opened {
                ino,
                fh,
                created: false,
            });
        }
        let path = join(&self.dir_path(parent)?, name);
        let data = format!("new-{}", self.next_data.fetch_add(1, Ordering::Relaxed));
        let data_path = self.data_dir.join(&data);
        self.shared.files.step(Step::MakeBytes).map_err(io_error)?;
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&data_path)
            .map_err(io_error)?;
        let ino = self.store.next_inode_id(parent);
        let entry = Persist {
            kind: PersistKind::File { executable: false },
            data: data.clone(),
            perm: Some(0o644),
        };
        let kind = self.shared.files.step(Step::StatBytes);
        let kind = kind.and_then(|()| self.file_kind(data, file));
        let result = kind.map_err(io_error).and_then(|kind| {
            let inode = Inode::new(
                &self.op.user,
                ino,
                vec![parent],
                kind,
                FileType::RegularFile,
            );
            let expected = vec![Edit {
                dir: parent,
                name: name.into(),
                child: Some(ino),
            }];
            let record = Record::Set(path, entry);
            self.dispatch(record, expected, Some(inode), &Arc::default(), || {
                let mode = FileType::RegularFile.to_mode(0o644);
                self.core.mknod(&self.op, parent, name.as_ref(), mode)?;
                // New and empty: a truncation could only fail.
                let flags = without(libc::O_CREAT | libc::O_EXCL | libc::O_TRUNC);
                self.open_held(ino, flags)
            })
        });
        match result {
            Ok(fh) => {
                self.with_life(ino, |life| life.lookups += 1);
                Ok(Opened {
                    ino,
                    fh,
                    created: true,
                })
            }
            Err(error) => {
                // Not named by any record, unless the decision was made.
                if !self.is_stopped() {
                    self.delete_bytes(data_path);
                }
                Err(error)
            }
        }
    }

    pub fn read_at(
        &self,
        (ino, fh): (InodeId, FileHandle),
        offset: u64,
        size: u32,
    ) -> VfsResult<Vec<u8>> {
        let _gate = self.enter()?;
        self.check_handle(ino, fh)?;
        self.core.read(&self.op, ino, fh, offset, size)
    }

    /// `flags` are those of the descriptor now, as the kernel sends them with
    /// each write, not those of its open.
    pub fn write_at(
        &self,
        (ino, fh): (InodeId, FileHandle),
        flags: i32,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<Written> {
        let _gate = self.enter()?;
        self.check_handle(ino, fh)?;
        let order = self.with_file(ino, |file| file.order.clone())?;
        let _turn = order.turn.lock().map_err(|_| errno(libc::EIO))?;
        *order.append.lock().unwrap() = Some(flags & libc::O_APPEND != 0);
        *order.landed.lock().unwrap() = None;
        self.shared.run_hook(Seam::Armed);
        let count = self.core.write(&self.op, ino, fh, offset, data);
        // Still there if the core refused before it called the backend.
        order.append.lock().unwrap().take();
        let at = order.landed.lock().unwrap().take();
        Ok(Written { count: count?, at })
    }

    /// Whether another write of `ino` could set its mode now.
    pub fn write_turn_is_free(&self, ino: InodeId) -> bool {
        let inode = self.store.get_inode(ino).unwrap();
        let order = {
            let mut inode = inode.lock().unwrap();
            let InodeKind::File { backend, .. } = &mut inode.inode_kind else {
                panic!("not a file");
            };
            let backend: &dyn Any = backend.as_ref();
            backend.downcast_ref::<DiskFile>().unwrap().order.clone()
        };
        order.turn.try_lock().is_ok()
    }

    pub fn truncate(&self, (ino, fh): (InodeId, FileHandle), size: u64) -> VfsResult<()> {
        let _gate = self.enter()?;
        self.check_handle(ino, fh)?;
        let none = None;
        self.core
            .setattr(
                &self.op,
                ino,
                none,
                none,
                none,
                Some(size),
                None,
                None,
                None,
                Some(fh),
            )
            .map(|_| ())
    }

    /// Bytes, then names, then the observers, then the reply.
    pub fn fsync(&self, (ino, fh): (InodeId, FileHandle), data_only: bool) -> VfsResult<()> {
        let (flush, _loan) = {
            let _gate = self.enter()?;
            self.check_handle(ino, fh)?;
            let flush = self.with_file(ino, |file| Flush {
                file: file.file.clone(),
                generation: file.generation,
                // A lent file changes without a count.
                bytes: !file.tracked && (file.lent || file.durable != Some(file.generation)),
                names: !file.tracked,
            })?;
            self.with_life(ino, |life| life.loans += 1);
            (flush, Loan(self, ino))
        };
        self.shared.run_hook(Seam::Sync);
        let flushed = self.flush(&flush, data_only);

        let _gate = self.enter()?;
        let failure = self.with_file(ino, |file| {
            match &flushed {
                Ok(()) => file.durable = file.durable.max(Some(flush.generation)),
                Err(error) => {
                    let code = error.raw_os_error().unwrap_or(libc::EIO);
                    file.failure = (file.failure.0 + 1, code);
                }
            }
            file.failure
        })?;
        // The disk tells of a failure once. Each handle has to hear of it.
        let news = self.with_life(ino, |life| {
            life.handles
                .get_mut(&fh)
                .is_some_and(|told| std::mem::replace(told, failure.0) < failure.0)
        });
        flushed.map_err(io_error)?;
        if news {
            return Err(errno(failure.1));
        }
        self.core.fsync(&self.op, ino, data_only)
    }

    fn flush(&self, flush: &Flush, data_only: bool) -> io::Result<()> {
        if flush.bytes {
            let files = &self.shared.files;
            files.sync(Step::SyncBytes, &flush.file, data_only)?;
        }
        if flush.names {
            self.sync_names()?;
        }
        Ok(())
    }

    /// The index and the directories of the bytes files. The state lock is held
    /// to find the file, not to flush it: every lookup needs that lock.
    fn sync_names(&self) -> io::Result<()> {
        let path = {
            let mut state = self.shared.state();
            state.index.ready()?;
            state.index.path.clone()
        };
        let files = &self.shared.files;
        // Replaced by an exchange meanwhile, it is a file with the same records
        // and more, which the replacement synced.
        files.sync(Step::SyncIndex, &fs::File::open(&path)?, false)?;
        files.sync(Step::SyncDataDir, &fs::File::open(&self.data_dir)?, false)?;
        if let Some(overlay) = path.parent() {
            files.sync(Step::SyncOverlayDir, &fs::File::open(overlay)?, false)?;
        }
        Ok(())
    }

    pub fn fsync_dir(&self, ino: InodeId, data_only: bool) -> VfsResult<()> {
        {
            let _gate = self.enter()?;
            self.with_dir(ino, |_| ())?;
        }
        self.shared.run_hook(Seam::Sync);
        self.sync_names().map_err(io_error)?;
        let _gate = self.enter()?;
        self.core.fsyncdir(&self.op, ino, data_only)
    }

    /// Whether a good sync covers every change so far.
    pub fn is_durable(&self, ino: InodeId) -> bool {
        self.with_file(ino, |file| file.durable == Some(file.generation))
            .unwrap()
    }

    /// Closes one handle, once: it is out of the table before the core is
    /// asked, whatever the core or the backend then answer.
    pub fn release(&self, (ino, fh): (InodeId, FileHandle)) -> VfsResult<()> {
        let result = {
            let _gate = self.enter()?;
            self.check_handle(ino, fh)?;
            self.with_life(ino, |life| life.handles.remove(&fh))
                .ok_or_else(|| errno(libc::EBADF))?;
            self.core.release(&self.op, ino, fh)
        };
        result.and(self.settle())
    }

    /// Pins the bytes as they are now, for a snapshot.
    pub fn pin(&self, ino: InodeId) -> VfsResult<Pin> {
        let _gate = self.begin()?;
        let bytes = self.with_file(ino, |file| {
            if file.lent {
                // It can change without a write that would copy it first.
                return Err(errno(libc::EBUSY));
            }
            if let Some(pinned) = file.pinned.upgrade() {
                return Ok(pinned);
            }
            let pinned = Arc::new(PinnedBytes {
                live: file.file.clone(),
                len: file.attr.size,
                own: Mutex::new(None),
            });
            file.pinned = Arc::downgrade(&pinned);
            Ok(pinned)
        })??;
        self.with_life(ino, |life| life.loans += 1);
        Ok(Pin { ino, bytes })
    }

    pub fn unpin(&self, pin: Pin) {
        let ino = pin.ino;
        drop(pin);
        self.end_loan(ino);
    }

    /// Lends the bytes file to the kernel for an open handle.
    pub fn lend(&self, (ino, fh): (InodeId, FileHandle)) -> VfsResult<Lent> {
        let _gate = self.enter()?;
        self.check_handle(ino, fh)?;
        let file = self.with_file(ino, |file| {
            file.detach_pin()?;
            file.lent = true;
            Ok(file.file.clone())
        })?;
        let file = file.map_err(io_error)?;
        self.with_life(ino, |life| life.loans += 1);
        Ok(Lent { ino, file })
    }

    pub fn take_back(&self, lent: Lent) {
        self.end_loan(lent.ino);
    }

    fn end_loan(&self, ino: InodeId) {
        self.with_life(ino, |life| life.loans -= 1);
        // A stopped workspace evicts nothing: a restart cleans up.
        let _ = self.settle();
    }

    fn delete_bytes(&self, path: PathBuf) {
        let files = &self.shared.files;
        let removed = files
            .step(Step::RemoveBytes)
            .and_then(|()| fs::remove_file(&path));
        if removed.is_err_and(|error| error.kind() != io::ErrorKind::NotFound) {
            files.undeleted.lock().unwrap().push(path);
        }
    }

    fn retry_deletes(&self) {
        let paths = std::mem::take(&mut *self.shared.files.undeleted.lock().unwrap());
        for path in paths {
            self.delete_bytes(path);
        }
    }

    /// Evicts what nothing refers to any more. Runs after every operation that
    /// can end a reference. The exclusive gate makes the check and the removal
    /// one step: every new reference starts under the shared gate.
    pub fn settle(&self) -> VfsResult<()> {
        let files = &self.shared.files;
        let orphans = files.orphans.lock().unwrap().clone();
        if orphans.is_empty() && files.undeleted.lock().unwrap().is_empty() {
            return Ok(());
        }
        let _gate = self.gate.write().map_err(|_| errno(libc::EIO))?;
        if self.shared.stopped.load(Ordering::SeqCst) {
            return Err(errno(libc::EIO));
        }
        self.retry_deletes();
        for ino in orphans {
            let busy =
                files.lives.lock().unwrap().get(&ino).is_some_and(|life| {
                    life.lookups > 0 || !life.handles.is_empty() || life.loans > 0
                });
            if busy {
                continue;
            }
            // Another thread may have settled it already.
            let Ok(named) = self.with_inode(ino, |inode| !inode.parents.is_empty()) else {
                continue;
            };
            files.orphans.lock().unwrap().remove(&ino);
            if named {
                continue;
            }
            let bytes = self.with_file(ino, |file| (!file.tracked).then(|| file.path.clone()));
            self.store.remove_inode(ino);
            files.lives.lock().unwrap().remove(&ino);
            files.note(Done::Evicted(ino));
            if let Ok(Some(path)) = bytes {
                self.delete_bytes(path);
            }
        }
        Ok(())
    }

    pub fn fail(&self, step: Step, code: i32) {
        self.shared.files.faults.lock().unwrap().push((step, code));
    }

    /// What the disk does with the next pieces of writes.
    pub fn script_disk(&self, steps: impl IntoIterator<Item = Disk>) {
        self.shared.files.disk.lock().unwrap().extend(steps);
    }

    pub fn take_log(&self) -> Vec<Done> {
        self.shared.files.take_log()
    }

    /// Counts by asking for every number given out so far: the store cannot
    /// list its inodes.
    pub fn residue(&self) -> Residue {
        let end = self.store.next_inode_id(InodeId::ROOT).as_u64();
        let all: Vec<InodeId> = (1..end)
            .map(InodeId::new)
            .filter(|ino| self.store.get_inode(*ino).is_some())
            .collect();
        let files = &self.shared.files;
        let tokens = all
            .iter()
            .filter_map(|ino| self.with_file(*ino, |file| file.handles.len()).ok())
            .sum();
        let lives = files.lives.lock().unwrap();
        let undeleted = files.undeleted.lock().unwrap().len();
        Residue {
            inodes: all.len(),
            handles: lives.values().map(|life| life.handles.len()).sum(),
            tokens,
            loans: lives.values().map(|life| life.loans).sum(),
            undeleted,
        }
    }
}
