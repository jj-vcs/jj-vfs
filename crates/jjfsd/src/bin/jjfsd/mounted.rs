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

//! What `core_vfs_fuse` asks of a file system, answered by jjfsd's
//! [`Workspace`].
//!
//! * **The only place where the two meet.** jjfsd's library knows no transport,
//!   and the FUSE crate knows no jj-daemon.
//! * **Kinds of waits map one to one** ([`wait_of`]), so a stuck large file
//!   takes no thread from a listing or a small file.
//! * **What the kernel forgets** may leave memory (see
//!   [`Workspace::forgotten`]).
//! * **What the kernel gets wrong** it has to forget. It keeps what it knows
//!   from its own requests, but it does not know where an append ended if the
//!   file had another size, nor that a change was made whose answer is an
//!   error.
//! * **A refused write** can still show its data, from the page in the kernel.
//!   The kernel has to drop that, but not while a program may have stored
//!   something else in it through a mapping: it would write the page back
//!   first, and lose it if that is refused. What it could not write back itself
//!   ([`Writer::Kernel`]) stays, as the program can store it again.
//! * **Ignored files are lent to the kernel** unless the user turned FUSE
//!   passthrough off ([`MountedWorkspace::lending`]). A program that could map
//!   one can change it behind everybody's back, so the kernel forgets what it
//!   knows of its attributes then, and keeps nothing of it from there on. Nor
//!   does it of an ignored or changed file from before a restart, if the state
//!   directory has ever lent one, whether this mount lends or not.
//! * **The end of the connection** cancels each answer that the session waits
//!   for (see [`Pending::canceller`]), and nothing else that uses the
//!   workspace. The session drops the file system when it is over, and that
//!   tells the binary.
//!
//! [`Pending::canceller`]: jjfsd::core_backends::Pending::canceller

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::convert::identity;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::RenameFlags;
use core_vfs::core_vfs::vfs_core::AttrResult;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs_fuse::Answer;
use core_vfs_fuse::AttrChanges;
use core_vfs_fuse::Created;
use core_vfs_fuse::DirectoryEntry;
use core_vfs_fuse::ReadOperations;
use core_vfs_fuse::Wait;
use core_vfs_fuse::WriteOperations;
use core_vfs_fuse::Writer;
use jjfsd::core_backends::AttrChanges as WorkspaceChanges;
use jjfsd::core_backends::PendingKind;
use jjfsd::core_backends::Reply;
use jjfsd::core_backends::Workspace;
use jjfsd::core_backends::WrittenTo;
use tokio::sync::oneshot;

use crate::kernel::KernelPages;

/// The most entries a listing answers with at a time. More than fit in the
/// kernel's usual buffer, so none are read for nothing twice.
const LISTED: usize = 256;

/// A workspace behind a FUSE session.
pub struct MountedWorkspace {
    workspace: Arc<Workspace>,
    kernel: Arc<dyn KernelPages>,
    refused: Arc<RefusedFiles>,
    /// Files whose pages the kernel has to forget when no program can have a
    /// mapping of them any more. Locked before [`Workspace::may_be_mapped`].
    later: Arc<Mutex<HashSet<InodeId>>>,
    /// Whether ignored files are lent to the kernel.
    lends: bool,
    /// Closed by dropping it.
    _in_use: oneshot::Sender<()>,
}

impl MountedWorkspace {
    /// The receiver ends, with an error, when the session is over.
    pub fn new(
        workspace: Arc<Workspace>,
        kernel: Arc<dyn KernelPages>,
    ) -> (Self, oneshot::Receiver<()>) {
        let (in_use, over) = oneshot::channel();
        let mounted = Self {
            workspace,
            kernel,
            refused: Arc::default(),
            later: Arc::default(),
            lends: false,
            _in_use: in_use,
        };
        (mounted, over)
    }

    /// The same, but ignored files are lent to the kernel if `lends`.
    pub fn lending(self, lends: bool) -> Self {
        Self { lends, ..self }
    }

    /// Before a change of the entries `names`: what to do with its result. If
    /// it fails, it may have been made even so, all but the time of the
    /// directory, say. The kernel takes an error for no change, so it must ask
    /// again, for the link count of the inodes, too.
    fn changes<T>(
        &self,
        names: &[(InodeId, &OsStr)],
        ino: Option<InodeId>,
    ) -> impl FnOnce(&VfsResult<T>) + Send + 'static {
        let found = names
            .iter()
            .filter_map(|(parent, name)| self.workspace.inode_of(*parent, name));
        let inodes: BTreeSet<_> = found
            .chain(ino)
            .chain(names.iter().map(|it| it.0))
            .collect();
        let names: Vec<_> = names
            .iter()
            .map(|(parent, name)| (*parent, (*name).to_owned()))
            .collect();
        let kernel = self.kernel.clone();
        move |result| {
            if !result.as_ref().is_err_and(may_be_made) {
                return;
            }
            for (parent, name) in names {
                kernel.entry(parent, &name);
            }
            for ino in inodes {
                kernel.attributes(ino);
            }
        }
    }
}

const REFUSED: &str = "what programs stored in a file through a mapping could not be written: \
                       jjfsd does not have it, and it is lost if the programs do not store it \
                       again";

/// How long the log does not name a file again.
const NAMED_AGAIN: Duration = Duration::from_secs(60);

/// How many files the log names in that time.
const NAMED: usize = 20;

/// The files that the log has named lately: the kernel writes back a page at a
/// time, and on a full disk each is refused.
#[derive(Default)]
struct RefusedFiles(Mutex<HashMap<InodeId, Instant>>);

impl RefusedFiles {
    /// Calls `log` if the file may be named `now`, and says whether it is the
    /// last one for some time.
    fn tell(&self, ino: InodeId, now: Instant, log: impl FnOnce(bool)) {
        let last = {
            let mut named = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            named.retain(|_, at| now.saturating_duration_since(*at) < NAMED_AGAIN);
            if named.len() >= NAMED || named.contains_key(&ino) {
                return;
            }
            named.insert(ino, now);
            named.len() == NAMED
        };
        log(last);
    }
}

/// Where the kernel may show something else than the file has after a write of
/// `len` bytes at `offset` that was refused, or of which only a part was taken:
/// offsets and lengths. `began` is where a refused one began in the file.
///
/// Only that and not the whole file, which other programs may be reading.
fn not_taken(
    written: &VfsResult<u32>,
    offset: u64,
    len: u64,
    began: Option<u64>,
) -> Vec<(u64, u64)> {
    let taken = written.as_ref().map_or(0, |taken| u64::from(*taken));
    let mut parts = vec![(offset.saturating_add(taken), len.saturating_sub(taken))];
    if written.is_err() {
        // On a full disk a part of the data may be there.
        parts.extend(began.filter(|began| *began != offset).map(|at| (at, len)));
    }
    parts.retain(|(_, len)| *len > 0);
    parts
}

/// Whether a change that failed with `error` may have been made. Not with these
/// errors: they are found before anything is changed, and say what is at the
/// name. Programs meet them all the time (`mkdir -p`, `rm -f`, a lock file that
/// is there), and the kernel must not have to ask again each time.
fn may_be_made(error: &VfsError) -> bool {
    !matches!(
        error.errno(),
        libc::ENOENT | libc::EEXIST | libc::ENOTEMPTY | libc::ENOTDIR | libc::EISDIR
    )
}

fn wait_of(kind: PendingKind) -> Wait {
    match kind {
        PendingKind::Short => Wait::Short,
        PendingKind::Listing => Wait::Listing,
        PendingKind::SmallContent => Wait::SmallContent,
        PendingKind::LargeContent => Wait::LargeContent,
    }
}

/// The answer with the result as the session wants it.
fn answer<T: 'static, U: 'static>(reply: Reply<T>, convert: fn(T) -> U) -> Answer<U> {
    answer_and(reply, convert, |_result| {})
}

/// The same, and `first` sees the result before the session does.
fn answer_and<T: 'static, U: 'static>(
    reply: Reply<T>,
    convert: fn(T) -> U,
    first: impl FnOnce(&VfsResult<T>) + Send + 'static,
) -> Answer<U> {
    let finish = move |result: VfsResult<T>| {
        first(&result);
        result.map(convert)
    };
    match reply {
        Reply::Ready(result) => Answer::Ready(finish(result)),
        Reply::Pending(pending) => {
            let (kind, cancel) = (wait_of(pending.kind()), pending.canceller());
            match Answer::pending(kind, move || finish(pending.run())) {
                Answer::Pending(answer) => Answer::Pending(answer.cancelled_by(cancel)),
                ready => ready,
            }
        }
    }
}

impl ReadOperations for MountedWorkspace {
    fn lookup(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<LookupResult> {
        answer(self.workspace.lookup(op, parent, name), identity)
    }

    fn getattr(&self, op: &OpContext, ino: InodeId) -> Answer<AttrResult> {
        answer(self.workspace.getattr(op, ino), identity)
    }

    fn readlink(&self, op: &OpContext, ino: InodeId) -> Answer<OsString> {
        answer(self.workspace.readlink(op, ino), identity)
    }

    fn open(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> VfsResult<FileHandle> {
        self.workspace.open(op, ino, flags).map(|opened| opened.fh)
    }

    fn read(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> Answer<Vec<u8>> {
        answer(self.workspace.read(op, ino, fh, offset, size), identity)
    }

    fn release(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        let released = self.workspace.release(op, ino, fh);
        let mut later = self.later.lock().unwrap_or_else(PoisonError::into_inner);
        if later.contains(&ino) && !self.workspace.may_be_mapped(ino) {
            later.remove(&ino);
            self.kernel.inode(ino);
        }
        released
    }

    fn opendir(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        answer(self.workspace.opendir(op, ino, flags), |opened| {
            opened.directory_handle
        })
    }

    fn readdir(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
    ) -> Answer<Vec<DirectoryEntry>> {
        let listed = self.workspace.readdir(op, ino, fh, offset, LISTED);
        answer(listed, |entries| {
            entries
                .into_iter()
                .map(|entry| DirectoryEntry {
                    ino: entry.ino,
                    next_offset: entry.offset,
                    kind: entry.kind,
                    name: entry.name,
                })
                .collect()
        })
    }

    fn releasedir(&self, op: &OpContext, ino: InodeId, fh: FileHandle) -> VfsResult<()> {
        self.workspace.releasedir(op, ino, fh)
    }

    fn forgotten(&self, ino: InodeId, references: u64) {
        self.workspace.forgotten(ino, references);
    }

    fn changes_unseen(&self, ino: InodeId) -> bool {
        // Also if this mount lends nothing: an earlier one may have.
        self.workspace.changes_unseen(ino)
    }
}

/// Files and names can change.
impl WriteOperations for MountedWorkspace {
    fn lends_files(&self) -> bool {
        self.lends
    }

    fn lend(&self, _: &OpContext, ino: InodeId, flags: OpenFlags) -> Option<File> {
        // Without passthrough no program gets it, so none can map it.
        let flags = match self.lends {
            true => flags,
            false => OpenFlags::new(libc::O_RDONLY),
        };
        let file = self.workspace.lend(ino, flags);
        // Also without a file: the kernel serves this handle all the same if it
        // has one from before.
        if self.changes_unseen(ino) {
            // Those it got before.
            self.kernel.attributes(ino);
        }
        file
    }

    fn loan_unused(&self, _: &OpContext, ino: InodeId) {
        self.workspace.loan_unused(ino);
    }

    fn open_with(&self, op: &OpContext, ino: InodeId, flags: OpenFlags) -> Answer<FileHandle> {
        Answer::Ready(self.open(op, ino, flags))
    }

    fn create(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        flags: OpenFlags,
    ) -> Answer<Created> {
        let changes = self.changes(&[(parent, name)], None);
        let created = self.workspace.create(op, parent, name, mode, flags);
        answer_and(created, |(entry, fh)| Created { entry, fh }, changes)
    }

    fn mknod(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _rdev: u32,
    ) -> Answer<EntryResult> {
        let changes = self.changes(&[(parent, name)], None);
        answer_and(
            self.workspace.mknod(op, parent, name, mode),
            identity,
            changes,
        )
    }

    fn mkdir(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        _umask: u32,
    ) -> Answer<EntryResult> {
        let changes = self.changes(&[(parent, name)], None);
        answer_and(
            self.workspace.mkdir(op, parent, name, mode),
            identity,
            changes,
        )
    }

    fn symlink(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        target: &OsStr,
    ) -> Answer<EntryResult> {
        let changes = self.changes(&[(parent, name)], None);
        answer_and(
            self.workspace.symlink(op, parent, name, target),
            identity,
            changes,
        )
    }

    fn unlink(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<()> {
        let changes = self.changes(&[(parent, name)], None);
        answer_and(self.workspace.unlink(op, parent, name), identity, changes)
    }

    fn rmdir(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<()> {
        let changes = self.changes(&[(parent, name)], None);
        answer_and(self.workspace.rmdir(op, parent, name), identity, changes)
    }

    fn rename(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        new_parent: InodeId,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> Answer<()> {
        let changes = self.changes(&[(parent, name), (new_parent, new_name)], None);
        let workspace = &self.workspace;
        let renamed = workspace.rename(op, parent, name, new_parent, new_name, flags);
        answer_and(renamed, identity, changes)
    }

    fn link(
        &self,
        op: &OpContext,
        ino: InodeId,
        new_parent: InodeId,
        new_name: &OsStr,
    ) -> Answer<EntryResult> {
        let changes = self.changes(&[(new_parent, new_name)], Some(ino));
        let linked = self.workspace.link(op, ino, new_parent, new_name);
        answer_and(linked, identity, changes)
    }

    fn write(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        writer: Writer,
    ) -> Answer<u32> {
        // The kernel knows where its own pages belong.
        let flags = match writer {
            Writer::Program(flags) => flags,
            Writer::Kernel => OpenFlags::new(0),
        };
        let place = WrittenTo::default();
        let written = self
            .workspace
            .write_and_note(op, (ino, fh), offset, data, flags, &place);
        let (workspace, kernel) = (self.workspace.clone(), self.kernel.clone());
        let (refused, later) = (self.refused.clone(), self.later.clone());
        let (append, len) = (writer.appends(), data.len() as u64);
        answer_and(written, identity, move |written| {
            let place = place.get();
            if writer == Writer::Kernel {
                // The page stays: the program still sees what it stored, and
                // all of it comes again once it stores more there.
                if let Err(error) = written {
                    refused.tell(ino, Instant::now(), |last| {
                        let path = workspace.path_of(ino);
                        tracing::error!(path, %error, more_files_not_named = last, "{REFUSED}");
                    });
                }
                return;
            }
            if let Ok(written) = written
                && append
                && place != Some(offset + u64::from(*written))
            {
                // The kernel has the data at the end that it knew. That goes at
                // once, also if a program may have stored something through a
                // mapping: the kernel would write the data back at the wrong
                // place with the page. There was room for the append just now,
                // so there most likely is for what it writes back first.
                return kernel.inode(ino);
            }
            let parts = not_taken(written, offset, len, place);
            if parts.is_empty() {
                return;
            }
            // The kernel writes back a page before it drops it, and there may
            // be no room now for what a program stored in it.
            let mut later = later.lock().unwrap_or_else(PoisonError::into_inner);
            if workspace.may_be_mapped(ino) {
                later.insert(ino);
                return kernel.attributes(ino);
            }
            drop(later);
            // What is recorded here is sent at once, but by another thread. A
            // program that opens the file, maps it and stores something in just
            // this page before that, while there is still no room, loses it,
            // and hears of it from `msync`. To close the gap, opens would have
            // to wait for the kernel.
            for (offset, len) in parts {
                kernel.data(ino, offset, len);
            }
        })
    }

    fn setattr(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: Option<FileHandle>,
        changes: AttrChanges,
    ) -> Answer<AttrResult> {
        let changes = WorkspaceChanges {
            perm: changes.perm,
            uid: changes.uid,
            gid: changes.gid,
            size: changes.size,
            atime: changes.atime,
            mtime: changes.mtime,
            ctime: changes.ctime,
        };
        let failed = self.changes(&[], Some(ino));
        answer_and(
            self.workspace.setattr(op, ino, fh, changes),
            identity,
            failed,
        )
    }

    fn fallocate(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> Answer<()> {
        let allocated = self.workspace.fallocate(op, ino, fh, offset, length, mode);
        Answer::Ready(allocated)
    }

    /// Every write was answered with its own result, so none is left to report.
    fn flush(&self, _op: &OpContext, _ino: InodeId, _fh: FileHandle) -> Answer<()> {
        Answer::Ready(Ok(()))
    }

    fn fsync(&self, op: &OpContext, ino: InodeId, fh: FileHandle, datasync: bool) -> Answer<()> {
        answer(self.workspace.fsync(op, ino, fh, datasync), identity)
    }

    fn fsyncdir(
        &self,
        op: &OpContext,
        _ino: InodeId,
        fh: FileHandle,
        _datasync: bool,
    ) -> Answer<()> {
        answer(self.workspace.fsyncdir(op, fh), identity)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use core_vfs::core_vfs::user_context::UserContext;
    use jjfsd::cas::TreeEntry;
    use jjfsd::cas::TreeEntryKind;
    use jjfsd::cas::TreeId;
    use jjfsd::cas::WorkspaceRef;
    use jjfsd::clean_times::CleanTimes;
    use jjfsd::control::DirtySignal;
    use jjfsd::core_backends::CommittedTree;
    use jjfsd::core_backends::KernelCaches;
    use jjfsd::fake_cas::FakeCas;
    use jjfsd::overlay::Overlay;

    use super::*;

    /// What the kernel has to forget.
    #[derive(Default)]
    struct Told(Mutex<Vec<String>>);

    impl Told {
        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.0.lock().unwrap())
        }

        fn note(&self, what: String) {
            self.0.lock().unwrap().push(what);
        }
    }

    impl KernelPages for Told {
        fn data(&self, ino: InodeId, offset: u64, len: u64) {
            if len > 0 {
                self.note(format!("data {ino} {offset} {len}"));
            }
        }
    }

    impl KernelCaches for Told {
        fn entry(&self, parent: InodeId, name: &OsStr) {
            self.note(format!("{parent}/{}", name.display()));
        }

        fn lookups(&self, parent: InodeId) {
            self.note(format!("lookups {parent}"));
        }

        fn attributes(&self, ino: InodeId) {
            self.note(format!("attributes {ino}"));
        }

        fn inode(&self, ino: InodeId) {
            self.note(format!("inode {ino}"));
        }

        fn flush(&self, _limit: Duration) -> VfsResult<()> {
            Ok(())
        }

        fn refused(&self) -> Option<InodeId> {
            None
        }
    }

    /// A workspace with the files `a` and `b`, which changes unless it is
    /// `read_only`: then every change fails.
    struct Files {
        mounted: MountedWorkspace,
        told: Arc<Told>,
        inodes: [InodeId; 2],
        _over: oneshot::Receiver<()>,
        _runtime: tokio::runtime::Runtime,
        _state_dir: tempfile::TempDir,
    }

    impl Files {
        fn new(read_only: bool) -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let cas = Arc::new(FakeCas::new());
            let files = ["a", "b"].map(|name| TreeEntry {
                name: name.to_owned(),
                kind: TreeEntryKind::File {
                    file_id: cas.insert_file(b"text"),
                    executable: false,
                    size: Some(4),
                },
            });
            let root = cas.insert_tree(files.to_vec());
            let tree = CommittedTree {
                root: root.clone(),
                cas,
                workspace: WorkspaceRef::new("repo", "ws"),
                marker: None,
                times: None,
                owner: op().user,
            };
            let state_dir = tempfile::tempdir().unwrap();
            let workspace = if read_only {
                tree.open(runtime.handle())
            } else {
                let overlay = Overlay::new(state_dir.path(), root, DirtySignal::new().0);
                tree.open_with_changes(Arc::new(overlay.unwrap()), runtime.handle())
            };
            let told = Arc::new(Told::default());
            let (mounted, over) = MountedWorkspace::new(workspace.unwrap(), told.clone());
            let inodes = ["a", "b"].map(|name| {
                let found = mounted.lookup(&op(), InodeId::ROOT, name.as_ref()).wait();
                let LookupResult::Found(found) = found.unwrap() else {
                    panic!("{name} is not there");
                };
                found.attr.ino
            });
            Self {
                mounted,
                told,
                inodes,
                _over: over,
                _runtime: runtime,
                _state_dir: state_dir,
            }
        }
    }

    /// The change may have been made, as far as anybody here knows.
    #[test]
    fn after_a_failed_change_the_kernel_asks_again() {
        let files = Files::new(true);
        let (fs, root, [a, b]) = (&files.mounted, InodeId::ROOT, files.inodes);
        let (op, name) = (&op(), OsStr::new);
        let check = |what: &str, failed: bool, names: &[&str], inodes: &[InodeId]| {
            assert!(failed, "{what}");
            let names = names.iter().map(|name| format!("{root}/{name}"));
            let inodes = inodes.iter().map(|ino| format!("attributes {ino}"));
            let mut expected: Vec<_> = names.chain(inodes).collect();
            let mut told = files.told.take();
            expected.sort();
            told.sort();
            assert_eq!(told, expected, "{what}");
        };
        let flags = OpenFlags::new(libc::O_RDWR | libc::O_CREAT);
        let failed = fs.create(op, root, name("n"), 0o644, 0, flags).wait();
        check("create", failed.is_err(), &["n"], &[root]);
        // `libc::S_IFREG` is no `u32` on macOS.
        const FILE: u32 = 0o100_000;
        let failed = fs.mknod(op, root, name("n"), FILE, 0, 0).wait();
        check("mknod", failed.is_err(), &["n"], &[root]);
        let failed = fs.mkdir(op, root, name("n"), 0o755, 0).wait();
        check("mkdir", failed.is_err(), &["n"], &[root]);
        let failed = fs.symlink(op, root, name("n"), name("to")).wait();
        check("symlink", failed.is_err(), &["n"], &[root]);
        let failed = fs.unlink(op, root, name("a")).wait();
        check("unlink", failed.is_err(), &["a"], &[root, a]);
        let failed = fs.link(op, a, root, name("n")).wait();
        check("link", failed.is_err(), &["n"], &[root, a]);
        let none = RenameFlags::empty();
        let failed = fs.rename(op, root, name("a"), root, name("b"), none).wait();
        check("rename", failed.is_err(), &["a", "b"], &[root, a, b]);
        let changes = AttrChanges {
            perm: Some(0o600),
            ..AttrChanges::default()
        };
        let failed = fs.setattr(op, a, None, changes).wait();
        check("setattr", failed.is_err(), &[], &[a]);
    }

    /// `mkdir -p` and `rm -f` meet these all the time.
    #[test]
    fn a_change_that_is_made_or_not_needed_tells_the_kernel_nothing() {
        let files = Files::new(false);
        let (fs, root) = (&files.mounted, InodeId::ROOT);
        let (op, name) = (&op(), OsStr::new);
        fs.mkdir(op, root, name("d"), 0o755, 0).wait().unwrap();
        let there = fs.mkdir(op, root, name("d"), 0o755, 0).wait();
        assert_eq!(there.unwrap_err().errno(), libc::EEXIST);
        fs.unlink(op, root, name("a")).wait().unwrap();
        let gone = fs.unlink(op, root, name("a")).wait();
        assert_eq!(gone.unwrap_err().errno(), libc::ENOENT);
        assert_eq!(files.told.take(), Vec::<String>::new());
    }

    /// The kernel puts an append at the end that it knows, which an earlier
    /// checkout may have moved.
    #[test]
    fn an_append_that_lands_elsewhere_makes_the_kernel_read_again() {
        let files = Files::new(false);
        let (fs, [a, _]) = (&files.mounted, files.inodes);
        let flags = OpenFlags::new(libc::O_RDWR | libc::O_APPEND);
        let fh = fs.open(&op(), a, flags).unwrap();
        let append = |offset: u64| {
            let written = fs
                .write(&op(), a, fh, offset, b"more", Writer::Program(flags))
                .wait();
            assert_eq!(written.unwrap(), 4);
            files.told.take()
        };
        assert_eq!(append(4), Vec::<String>::new());
        assert_eq!(append(4), [format!("inode {a}")]);
        assert_eq!(append(12), Vec::<String>::new());
        assert_eq!(append(100), [format!("inode {a}")]);
        let plain = OpenFlags::new(libc::O_RDWR);
        let written = fs
            .write(&op(), a, fh, 0, b"T", Writer::Program(plain))
            .wait();
        assert_eq!(written.unwrap(), 1);
        assert_eq!(files.told.take(), Vec::<String>::new());
    }

    /// Linux 7.3 goes on showing what it could not write, older ones drop it.
    /// The other pages stay: a program may have stored something there.
    #[test]
    fn a_refused_write_makes_the_kernel_read_its_pages_again() {
        let files = Files::new(true);
        let (fs, [a, _]) = (&files.mounted, files.inodes);
        let flags = OpenFlags::new(libc::O_RDONLY);
        let fh = fs.open(&op(), a, flags).unwrap();
        let refused = fs
            .write(&op(), a, fh, 5000, b"Text", Writer::Program(flags))
            .wait();
        refused.unwrap_err();
        assert_eq!(files.told.take(), [format!("data {a} 5000 4")]);
    }

    #[test]
    fn a_refused_append_makes_the_kernel_read_both_places_again() {
        let files = Files::new(false);
        let (fs, [a, _]) = (&files.mounted, files.inodes);
        let flags = OpenFlags::new(libc::O_WRONLY | libc::O_APPEND);
        let fh = fs.open(&op(), a, flags).unwrap();
        fs.write(&op(), a, fh, 4, b"more", Writer::Program(flags))
            .wait()
            .unwrap();
        assert_eq!(files.told.take(), Vec::<String>::new());
        // Its end is found, and then it cannot be opened.
        let data = files._state_dir.path().join("overlay/data");
        for bytes in std::fs::read_dir(data).unwrap() {
            let closed = std::fs::Permissions::from_mode(0o400);
            std::fs::set_permissions(bytes.unwrap().path(), closed).unwrap();
        }
        let refused = fs
            .write(&op(), a, fh, 100, b"lost", Writer::Program(flags))
            .wait();
        refused.unwrap_err();
        let both = [100, 8].map(|offset| format!("data {a} {offset} 4"));
        assert_eq!(files.told.take(), both);
        // This one does not reach the file.
        let unknown = FileHandle::new(12345);
        let refused = fs
            .write(&op(), a, unknown, 100, b"lost", Writer::Program(flags))
            .wait();
        refused.unwrap_err();
        assert_eq!(files.told.take(), [format!("data {a} 100 4")]);
    }

    /// A program can have stored something in the page of a refused write.
    #[test]
    fn a_page_that_may_be_mapped_is_read_again_when_no_mapping_is_left() {
        let files = Files::new(false);
        let (fs, [a, b]) = (&files.mounted, files.inodes);
        let [reads, maps] = [libc::O_RDONLY, libc::O_RDWR].map(OpenFlags::new);
        let open = |ino, flags| fs.open(&op(), ino, flags).unwrap();
        let (reader, first, second, other) =
            (open(a, reads), open(a, maps), open(a, maps), open(b, maps));
        let unknown = FileHandle::new(12345);
        let refused = fs.write(&op(), a, unknown, 5000, b"Text", Writer::Program(maps));
        refused.wait().unwrap_err();
        assert_eq!(files.told.take(), [format!("attributes {a}")]);
        for (ino, fh) in [(a, first), (b, other), (a, reader)] {
            fs.release(&op(), ino, fh).unwrap();
        }
        assert_eq!(files.told.take(), Vec::<String>::new());
        fs.release(&op(), a, second).unwrap();
        assert_eq!(files.told.take(), [format!("inode {a}")]);
        // Once is enough.
        let again = open(a, maps);
        fs.release(&op(), a, again).unwrap();
        assert_eq!(files.told.take(), Vec::<String>::new());
    }

    #[test]
    fn the_kernel_keeps_a_page_that_it_could_not_write_back() {
        let files = Files::new(true);
        let (fs, [a, _]) = (&files.mounted, files.inodes);
        let flags = OpenFlags::new(libc::O_RDONLY);
        let fh = fs.open(&op(), a, flags).unwrap();
        let refused = fs.write(&op(), a, fh, 0, b"Text", Writer::Kernel).wait();
        refused.unwrap_err();
        assert_eq!(files.told.take(), Vec::<String>::new());
    }

    #[test]
    fn the_log_names_a_file_once_a_minute_and_few_files() {
        let files = RefusedFiles::default();
        let start = Instant::now();
        let told = |ino: u64, seconds| {
            let mut told = None;
            let now = start + Duration::from_secs(seconds);
            files.tell(InodeId::new(ino), now, |last| told = Some(last));
            told
        };
        assert_eq!(told(1, 0), Some(false));
        assert_eq!(told(1, 59), None);
        assert_eq!(told(1, 60), Some(false));
        for ino in 2..20 {
            assert_eq!(told(ino, 61), Some(false));
        }
        assert_eq!(told(20, 61), Some(true));
        assert_eq!(told(21, 62), None);
        assert_eq!(told(21, 121), Some(false));
    }

    #[test]
    fn what_a_write_did_not_take_is_read_again() {
        let refused = || Err(VfsError::from_errno(libc::ENOSPC));
        for (written, began, expected) in [
            (Ok(10), None, vec![]),
            (Ok(4), Some(104), vec![(104, 6)]),
            (Ok(0), Some(100), vec![(100, 10)]),
            (refused(), Some(100), vec![(100, 10)]),
            (refused(), Some(50), vec![(100, 10), (50, 10)]),
            (refused(), None, vec![(100, 10)]),
        ] {
            assert_eq!(not_taken(&written, 100, 10, began), expected);
        }
    }

    /// Only a program that reads and writes can map the file to store in it.
    /// The mapping stays when its handle goes.
    #[test]
    fn the_kernel_keeps_no_attributes_of_a_lent_file_that_may_be_mapped() {
        for lends in [true, false] {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let cas = Arc::new(FakeCas::new());
            let rules = TreeEntry {
                name: ".gitignore".to_owned(),
                kind: TreeEntryKind::File {
                    file_id: cas.insert_file(b"*.o"),
                    executable: false,
                    size: Some(3),
                },
            };
            let root = cas.insert_tree(vec![rules]);
            let tree = CommittedTree {
                root: root.clone(),
                cas,
                workspace: WorkspaceRef::new("repo", "ws"),
                marker: None,
                times: None,
                owner: op().user,
            };
            let state_dir = tempfile::tempdir().unwrap();
            let overlay = Overlay::new(state_dir.path(), root, DirtySignal::new().0);
            let workspace = tree.open_with_changes(Arc::new(overlay.unwrap()), runtime.handle());
            let told = Arc::new(Told::default());
            let (mounted, _over) = MountedWorkspace::new(workspace.unwrap(), told.clone());
            let (fs, op) = (mounted.lending(lends), &op());
            assert_eq!(fs.lends_files(), lends);

            let [reads, maps] = [libc::O_RDONLY, libc::O_RDWR].map(OpenFlags::new);
            let name = OsStr::new("x.o");
            let created = fs.create(op, InodeId::ROOT, name, 0o644, 0, reads).wait();
            let Created { entry, fh } = created.unwrap();
            let ino = entry.attr.ino;
            told.take();
            assert!(fs.lend(op, ino, reads).is_some());
            assert!(!fs.changes_unseen(ino));
            assert_eq!(told.take(), [""; 0]);
            assert!(fs.lend(op, ino, maps).is_some());
            assert_eq!(fs.changes_unseen(ino), lends);
            fs.release(op, ino, fh).unwrap();
            assert_eq!(fs.changes_unseen(ino), lends);
            let expected = format!("attributes {ino}");
            assert_eq!(told.take(), if lends { vec![expected] } else { vec![] });
        }
    }

    /// Held while a test runs a child process ([`output_of`]), and by
    /// [`Lending::mount`]. A child holds a copy of every descriptor of this
    /// process from its fork to its `exec`, the lock of the state directory
    /// too: a mount after the one before is dropped would then find it taken.
    static CHILDREN: std::sync::RwLock<()> = std::sync::RwLock::new(());

    /// Runs `command` to its end, holding [`CHILDREN`]. Every test that runs a
    /// child does it through this.
    fn output_of(command: &mut std::process::Command) -> std::process::Output {
        let _child = CHILDREN.write().unwrap_or_else(PoisonError::into_inner);
        command.output().unwrap()
    }

    /// What a mount of a workspace with the rules `*.o` needs.
    struct Lending {
        runtime: tokio::runtime::Runtime,
        cas: Arc<FakeCas>,
        root: TreeId,
        state_dir: tempfile::TempDir,
    }

    impl Lending {
        fn new() -> Self {
            let cas = Arc::new(FakeCas::new());
            let rules = TreeEntry {
                name: ".gitignore".to_owned(),
                kind: TreeEntryKind::File {
                    file_id: cas.insert_file(b"*.o"),
                    executable: false,
                    size: Some(3),
                },
            };
            Self {
                runtime: tokio::runtime::Runtime::new().unwrap(),
                root: cas.insert_tree(vec![rules]),
                cas,
                state_dir: tempfile::tempdir().unwrap(),
            }
        }

        /// A mount on what the one before has left.
        fn mount(&self, lends: bool) -> (MountedWorkspace, Arc<Told>) {
            let _no_child = CHILDREN.read().unwrap_or_else(PoisonError::into_inner);
            let tree = CommittedTree {
                root: self.root.clone(),
                cas: self.cas.clone(),
                workspace: WorkspaceRef::new("repo", "ws"),
                marker: None,
                times: None,
                owner: op().user,
            };
            let overlay = Overlay::new(
                self.state_dir.path(),
                self.root.clone(),
                DirtySignal::new().0,
            );
            let overlay = Arc::new(overlay.unwrap());
            let workspace = tree.open_with_changes(overlay, self.runtime.handle());
            let told = Arc::new(Told::default());
            let (mounted, _over) = MountedWorkspace::new(workspace.unwrap(), told.clone());
            (mounted.lending(lends), told)
        }
    }

    fn create(fs: &MountedWorkspace, name: &str, flags: OpenFlags) -> (InodeId, FileHandle) {
        let name = OsStr::new(name);
        let created = fs.create(&op(), InodeId::ROOT, name, 0o644, 0, flags);
        let Created { entry, fh } = created.wait().unwrap();
        (entry.attr.ino, fh)
    }

    const READS: OpenFlags = OpenFlags::new(libc::O_RDONLY);
    const MAPS: OpenFlags = OpenFlags::new(libc::O_RDWR);

    /// The kernel uses the file that it has for every open, whatever
    /// [`WriteOperations::lend`] answers. The mount becomes read-only between
    /// the open and that.
    #[test]
    fn a_handle_that_joins_a_loan_of_a_mount_that_is_read_only_now_can_map_the_file() {
        let place = Lending::new();
        let (fs, told) = place.mount(true);
        let (ino, first) = create(&fs, "x.o", READS);
        assert!(fs.lend(&op(), ino, READS).is_some());
        let second = fs.open(&op(), ino, MAPS).unwrap();
        fs.workspace.set_read_only(true);
        told.take();
        fs.lend(&op(), ino, MAPS);
        assert!(fs.changes_unseen(ino));
        assert_eq!(told.take(), [format!("attributes {ino}")]);
        fs.release(&op(), ino, first).unwrap();
        fs.release(&op(), ino, second).unwrap();
        assert!(fs.changes_unseen(ino), "the mapping stays");
    }

    /// The same with too many open files, for which this needs a process of its
    /// own.
    #[test]
    fn a_handle_that_joins_a_loan_without_a_descriptor_to_spare_can_map_the_file() {
        const CHILD: &str = "JJFSD_TEST_WITHOUT_DESCRIPTORS";
        if std::env::var_os(CHILD).is_none() {
            let name = std::thread::current().name().unwrap().to_owned();
            let output = output_of(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", &name, "--nocapture"])
                    .env(CHILD, "1"),
            );
            let said = String::from_utf8_lossy(&output.stdout).into_owned()
                + &String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{said}");
            assert!(said.contains("1 passed"), "{said}");
            return;
        }
        let place = Lending::new();
        let (fs, told) = place.mount(true);
        let (ino, _) = create(&fs, "x.o", READS);
        assert!(fs.lend(&op(), ino, READS).is_some());
        fs.open(&op(), ino, MAPS).unwrap();
        let few = rustix::process::Rlimit {
            current: Some(128),
            maximum: Some(128),
        };
        rustix::process::setrlimit(rustix::process::Resource::Nofile, few).unwrap();
        let taken: Vec<_> = std::iter::from_fn(|| File::open("/dev/null").ok()).collect();
        told.take();
        assert!(fs.lend(&op(), ino, MAPS).is_none(), "no descriptor is left");
        drop(taken);
        assert!(fs.changes_unseen(ino));
        assert_eq!(told.take(), [format!("attributes {ino}")]);
    }

    /// Every ignored file of a user without the right to use passthrough.
    #[test]
    fn a_file_that_the_kernel_did_not_take_is_not_mapped() {
        let place = Lending::new();
        let (fs, _) = place.mount(true);
        let (ino, fh) = create(&fs, "x.o", MAPS);
        assert!(fs.lend(&op(), ino, MAPS).is_some());
        assert!(fs.changes_unseen(ino));
        fs.loan_unused(&op(), ino);
        assert!(!fs.changes_unseen(ino));
        fs.release(&op(), ino, fh).unwrap();
        // Nor after a restart: it leaves no marker.
        drop(fs);
        let (fs, _) = place.mount(true);
        let ino = ino_of(&fs, "x.o");
        assert!(!fs.changes_unseen(ino));
        // Nor if the kernel did take it before, for a program that only read.
        for (flags, is_taken) in [(READS, true), (MAPS, false)] {
            let fh = fs.open(&op(), ino, flags).unwrap();
            assert!(fs.lend(&op(), ino, flags).is_some());
            if !is_taken {
                fs.loan_unused(&op(), ino);
            }
            fs.release(&op(), ino, fh).unwrap();
            assert!(!fs.changes_unseen(ino), "taken: {is_taken}");
        }
    }

    fn ino_of(fs: &MountedWorkspace, name: &str) -> InodeId {
        let found = fs.lookup(&op(), InodeId::ROOT, OsStr::new(name)).wait();
        let Ok(LookupResult::Found(entry)) = found else {
            panic!("{name} is gone");
        };
        entry.attr.ino
    }

    /// A program that has the file mapped outlives jjfsd, and the next one may
    /// have been told to lend nothing.
    #[test]
    fn a_file_that_an_earlier_mount_lent_may_still_be_mapped() {
        for lends in [true, false] {
            let place = Lending::new();
            let (fs, _) = place.mount(true);
            let (ino, fh) = create(&fs, "x.o", MAPS);
            assert!(fs.lend(&op(), ino, MAPS).is_some());
            fs.release(&op(), ino, fh).unwrap();
            drop(fs);
            let (fs, _) = place.mount(lends);
            assert!(fs.changes_unseen(ino_of(&fs, "x.o")), "lends: {lends}");
            // What is new was never lent.
            let (new, _) = create(&fs, "new.o", READS);
            assert!(!fs.changes_unseen(new), "lends: {lends}");
        }
    }

    /// Another transport, or jjfsd's own work, goes on with the workspace.
    #[test]
    fn the_end_of_the_connection_is_not_the_end_of_the_workspace() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let cas = Arc::new(FakeCas::new());
        let tree = CommittedTree {
            root: cas.insert_tree(Vec::new()),
            cas,
            workspace: WorkspaceRef::new("repo", "ws"),
            marker: None,
            times: None,
            owner: UserContext::new(1, 1),
        };
        let workspace = tree.open(runtime.handle()).unwrap();
        let (mounted, _over) = MountedWorkspace::new(workspace.clone(), Arc::new(Told::default()));
        mounted.connection_ended();
        let op = OpContext::new(UserContext::new(1, 1));
        let Reply::Pending(listing) =
            workspace.opendir(&op, InodeId::ROOT, OpenFlags::new(libc::O_RDONLY))
        else {
            panic!("nothing to fetch");
        };
        listing.run().unwrap();
    }

    /// A file, two directories deep, in a workspace that remembers times.
    struct Deep {
        runtime: tokio::runtime::Runtime,
        cas: Arc<FakeCas>,
        mounted: MountedWorkspace,
        _state_dir: tempfile::TempDir,
    }

    fn op() -> OpContext {
        OpContext::new(UserContext::new(1, 1))
    }

    impl Deep {
        fn new(files: usize) -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let cas = Arc::new(FakeCas::new());
            let file = |n: usize| TreeEntry {
                name: n.to_string(),
                kind: TreeEntryKind::File {
                    file_id: cas.insert_file(b"text"),
                    executable: false,
                    size: Some(4),
                },
            };
            let below = |name: &str, entries| TreeEntry {
                name: name.to_owned(),
                kind: TreeEntryKind::Tree {
                    tree_id: cas.insert_tree(entries),
                },
            };
            let b = below("b", (0..files).map(file).collect());
            let state_dir = tempfile::tempdir().unwrap();
            let tree = CommittedTree {
                root: cas.insert_tree(vec![below("a", vec![b])]),
                cas: cas.clone(),
                workspace: WorkspaceRef::new("repo", "ws"),
                marker: None,
                times: Some(Arc::new(CleanTimes::open(state_dir.path()))),
                owner: op().user,
            };
            let (mounted, _over) = MountedWorkspace::new(
                tree.open(runtime.handle()).unwrap(),
                Arc::new(Told::default()),
            );
            Self {
                runtime,
                cas,
                mounted,
                _state_dir: state_dir,
            }
        }

        /// What the kernel asks to find `a/b/<n>`, with the inodes it gets.
        fn stat(&self, n: usize) -> [InodeId; 3] {
            let mut parent = InodeId::ROOT;
            ["a", "b", &n.to_string()].map(|name| {
                let found = self.mounted.lookup(&op(), parent, name.as_ref()).wait();
                let LookupResult::Found(found) = found.unwrap() else {
                    panic!("{name} is not there");
                };
                parent = found.attr.ino;
                parent
            })
        }

        fn is_there(&self, ino: InodeId) -> bool {
            match self.mounted.getattr(&op(), ino).wait() {
                Ok(_) => true,
                Err(error) => {
                    assert_eq!(error.errno(), libc::ENOENT);
                    false
                }
            }
        }

        fn forget(&self, inodes: [InodeId; 3]) {
            for ino in inodes {
                self.mounted.forgotten(ino, 1);
            }
            let start = Instant::now();
            // The directory above goes last.
            while self.is_there(inodes[0]) {
                assert!(start.elapsed() < Duration::from_secs(20));
                std::thread::yield_now();
            }
        }
    }

    #[test]
    fn what_the_kernel_forgets_is_gone() {
        let deep = Deep::new(1);
        let inodes = deep.stat(0);
        assert_eq!(deep.stat(0), inodes);
        deep.mounted.forgotten(inodes[2], 1);
        assert!(deep.is_there(inodes[2]));
        deep.mounted.forgotten(inodes[2], 1);
        deep.mounted.forgotten(inodes[1], 1);
        deep.mounted.forgotten(inodes[0], 1);
        deep.forget(inodes);
        assert!(!inodes.iter().any(|ino| deep.is_there(*ino)));
        assert_ne!(deep.stat(0)[2], inodes[2]);
        drop(deep.runtime);
    }

    /// What a kernel that forgets a name right after its use would cost.
    #[test]
    fn a_kernel_that_forgets_at_once_reads_listings_again() {
        const FILES: usize = 100;
        let deep = Deep::new(FILES);
        deep.stat(0);
        let read = || deep.cas.calls().read_tree;
        let kept = read();
        for n in 1..FILES {
            deep.stat(n);
        }
        assert_eq!(read(), kept, "nothing was forgotten yet");
        let deep = Deep::new(FILES);
        let read = || deep.cas.calls().read_tree;
        for n in 0..FILES {
            let inodes = deep.stat(n);
            deep.forget(inodes);
        }
        let again = read();
        // The root stays, and the two below it are read each time.
        assert!(again <= 1 + 2 * FILES as u64, "{again}");
        eprintln!(
            "MEASURED {FILES} stats in one directory, two deep: {kept} trees read, and {again} if \
             the kernel forgets after each"
        );
    }

    /// On a mount a handle that stays shows as nothing but memory.
    #[test]
    fn a_released_handle_is_gone() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let cas = Arc::new(FakeCas::new());
        let file = TreeEntry {
            name: "a".to_owned(),
            kind: TreeEntryKind::File {
                file_id: cas.insert_file(b"alpha"),
                executable: false,
                size: Some(5),
            },
        };
        let owner = UserContext::new(1, 1);
        let tree = CommittedTree {
            root: cas.insert_tree(vec![file]),
            cas,
            workspace: WorkspaceRef::new("repo", "ws"),
            marker: None,
            times: None,
            owner,
        };
        let (mounted, _over) = MountedWorkspace::new(
            tree.open(runtime.handle()).unwrap(),
            Arc::new(Told::default()),
        );
        let op = OpContext::new(owner);
        let flags = OpenFlags::new(libc::O_RDONLY);
        let found = mounted.lookup(&op, InodeId::ROOT, "a".as_ref()).wait();
        let LookupResult::Found(found) = found.unwrap() else {
            panic!("not there");
        };
        let ino = found.attr.ino;

        let [first, second] = [(); 2].map(|()| mounted.open(&op, ino, flags).unwrap());
        let read = |fh| mounted.read(&op, ino, fh, 0, 10).wait();
        mounted.release(&op, ino, first).unwrap();
        assert_eq!(read(first).unwrap_err().errno(), libc::EBADF);
        assert_eq!(read(second).unwrap(), b"alpha");
        let again = mounted.release(&op, ino, first).unwrap_err();
        assert_eq!(again.errno(), libc::EBADF);
        mounted.release(&op, ino, second).unwrap();
        assert_eq!(read(second).unwrap_err().errno(), libc::EBADF);
    }
}
