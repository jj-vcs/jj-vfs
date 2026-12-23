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
//! * **The end of the connection** cancels each answer that the session waits
//!   for (see [`Pending::canceller`]), and nothing else that uses the
//!   workspace. The session drops the file system when it is over, and that
//!   tells the binary.
//!
//! [`Pending::canceller`]: jjfsd::core_backends::Pending::canceller

use std::convert::identity;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;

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
use jjfsd::core_backends::AttrChanges as WorkspaceChanges;
use jjfsd::core_backends::PendingKind;
use jjfsd::core_backends::Reply;
use jjfsd::core_backends::Workspace;
use tokio::sync::oneshot;

/// The most entries a listing answers with at a time. More than fit in the
/// kernel's usual buffer, so none are read for nothing twice.
const LISTED: usize = 256;

/// A workspace behind a FUSE session.
pub struct MountedWorkspace {
    workspace: Arc<Workspace>,
    /// Closed by dropping it.
    _in_use: oneshot::Sender<()>,
}

impl MountedWorkspace {
    /// The receiver ends, with an error, when the session is over.
    pub fn new(workspace: Arc<Workspace>) -> (Self, oneshot::Receiver<()>) {
        let (in_use, over) = oneshot::channel();
        let mounted = Self {
            workspace,
            _in_use: in_use,
        };
        (mounted, over)
    }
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
    match reply {
        Reply::Ready(result) => Answer::Ready(result.map(convert)),
        Reply::Pending(pending) => {
            let (kind, cancel) = (wait_of(pending.kind()), pending.canceller());
            match Answer::pending(kind, move || pending.run().map(convert)) {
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
        self.workspace.release(op, ino, fh)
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
}

/// Files and names can change.
impl WriteOperations for MountedWorkspace {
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
        let created = self.workspace.create(op, parent, name, mode, flags);
        answer(created, |(entry, fh)| Created { entry, fh })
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
        answer(self.workspace.mknod(op, parent, name, mode), identity)
    }

    fn mkdir(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        mode: u32,
        _umask: u32,
    ) -> Answer<EntryResult> {
        answer(self.workspace.mkdir(op, parent, name, mode), identity)
    }

    fn symlink(
        &self,
        op: &OpContext,
        parent: InodeId,
        name: &OsStr,
        target: &OsStr,
    ) -> Answer<EntryResult> {
        answer(self.workspace.symlink(op, parent, name, target), identity)
    }

    fn unlink(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<()> {
        answer(self.workspace.unlink(op, parent, name), identity)
    }

    fn rmdir(&self, op: &OpContext, parent: InodeId, name: &OsStr) -> Answer<()> {
        answer(self.workspace.rmdir(op, parent, name), identity)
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
        let workspace = &self.workspace;
        let renamed = workspace.rename(op, parent, name, new_parent, new_name, flags);
        answer(renamed, identity)
    }

    fn link(
        &self,
        op: &OpContext,
        ino: InodeId,
        new_parent: InodeId,
        new_name: &OsStr,
    ) -> Answer<EntryResult> {
        answer(self.workspace.link(op, ino, new_parent, new_name), identity)
    }

    fn write(
        &self,
        op: &OpContext,
        ino: InodeId,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        flags: OpenFlags,
    ) -> Answer<u32> {
        let written = self.workspace.write(op, ino, fh, offset, data, flags);
        answer(written, identity)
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
        answer(self.workspace.setattr(op, ino, fh, changes), identity)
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
    use std::time::Duration;
    use std::time::Instant;

    use core_vfs::core_vfs::user_context::UserContext;
    use jjfsd::cas::TreeEntry;
    use jjfsd::cas::TreeEntryKind;
    use jjfsd::cas::WorkspaceRef;
    use jjfsd::clean_times::CleanTimes;
    use jjfsd::core_backends::CommittedTree;
    use jjfsd::fake_cas::FakeCas;

    use super::*;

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
        let (mounted, _over) = MountedWorkspace::new(workspace.clone());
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
            let (mounted, _over) = MountedWorkspace::new(tree.open(runtime.handle()).unwrap());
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
        let (mounted, _over) = MountedWorkspace::new(tree.open(runtime.handle()).unwrap());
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
