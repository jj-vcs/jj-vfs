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

//! A mount without a kernel: a `core_backends::Workspace` behind the
//! `Filesystem` trait of the default dispatcher, which the tests call.
//!
//! It does what `jjfsd` does between the kernel and the workspace,
//! and at its start and its stop. It also does what the kernel does with a file
//! that lost its last name: once nobody has it open, it forgets it. Only then
//! may its bytes go. See [`References`].

use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types as core_types;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::TimeOrNow;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs::core_vfs::vfs_core::LookupResult;
use default_dispatcher::backends::ReaddirCallback;

use crate::backends::jj_directory::JjDirectory;
use crate::cas::CasClient;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::client::Client;
use crate::clock::Clock;
use crate::control::ControlHandler;
use crate::core_backends::AttrChanges;
use crate::core_backends::CommittedTree;
use crate::core_backends::KernelCaches;
use crate::core_backends::Reply;
use crate::core_backends::Workspace;
use crate::core_backends::WorkspaceControl;
use crate::error::VfsError;
use crate::error::VfsResult;
use crate::extensions::Extensions;
use crate::extensions::ExtensionsBuilder;
use crate::filesystem::BackingFile;
use crate::filesystem::BackingScope;
use crate::filesystem::FileAttr;
use crate::filesystem::Filesystem;
use crate::filesystem::InvalidationNotifier;
use crate::filesystem::Opened;
use crate::filesystem::SetAttrRequest;
use crate::filesystem::StatFs;
use crate::fs_context::FsContext;
use crate::locking::Store;
use crate::marker::MarkerConfig;
use crate::overlay::Overlay;
use crate::types::FileHandle;
use crate::types::INodeNo;
use crate::types::OpenFlags;
use crate::types::RenameFlags;
use crate::user_context::UserContext;

/// Entries of a listing that are asked for at a time.
const LISTED: usize = 256;

pub fn only_in_the_default_one(what: &str) -> ! {
    panic!("only the default dispatcher has this: {what}")
}

pub fn wait<T>(reply: Reply<T>) -> VfsResult<T> {
    match reply {
        Reply::Ready(result) => result,
        Reply::Pending(pending) => pending.run(),
    }
}

/// The tree of a root directory with these extensions.
pub fn tree_of(root: TreeId, owner: UserContext, extensions: &Extensions) -> CommittedTree {
    let cas = extensions.get::<Arc<dyn CasClient>>();
    CommittedTree {
        cas: cas.expect("a client").clone(),
        workspace: extensions.get::<WorkspaceRef>().expect("a name").clone(),
        root,
        marker: extensions.get::<MarkerConfig>().cloned(),
        times: None,
        owner,
    }
}

/// What the kernel is told to forget. The program sends it from a thread of its
/// own, and never with a lock of the workspace held.
#[derive(Default)]
struct Kernel {
    told: Mutex<Vec<Told>>,
    /// The last that was refused.
    refused: Mutex<Option<InodeId>>,
    notifier: Mutex<Option<Arc<dyn InvalidationNotifier>>>,
}

enum Told {
    Entry(InodeId, OsString),
    Attributes(InodeId),
    Inode(InodeId),
}

impl Kernel {
    /// Fails if one is refused, after all were sent.
    fn send(&self) -> VfsResult<()> {
        let told = std::mem::take(&mut *self.told.lock().unwrap());
        let notifier = self.notifier.lock().unwrap().clone();
        let Some(notifier) = notifier else {
            return Ok(());
        };
        let mut result = Ok(());
        for told in told {
            let (ino, sent) = match told {
                Told::Entry(ino, name) => (ino, notifier.inval_entry(ino.into(), &name)),
                Told::Attributes(ino) => (ino, notifier.inval_inode(ino.into(), -1, 0)),
                Told::Inode(ino) => (ino, notifier.inval_inode(ino.into(), 0, -1)),
            };
            // The kernel does not have it, which is as good.
            if sent
                .as_ref()
                .is_err_and(|error| error.errno() != libc::ENOENT)
            {
                *self.refused.lock().unwrap() = Some(ino);
                result = sent;
            }
        }
        result
    }
}

struct Caches(Arc<Kernel>);

impl KernelCaches for Caches {
    fn entry(&self, parent: InodeId, name: &OsStr) {
        let told = Told::Entry(parent, name.to_owned());
        self.0.told.lock().unwrap().push(told);
    }

    fn attributes(&self, ino: InodeId) {
        self.0.told.lock().unwrap().push(Told::Attributes(ino));
    }

    fn inode(&self, ino: InodeId) {
        self.0.told.lock().unwrap().push(Told::Inode(ino));
    }

    fn flush(&self, _: Duration) -> VfsResult<()> {
        self.0.send()
    }

    // The stand-in for the kernel looks nothing up on its own.
    fn lookups(&self, _: InodeId) {}

    fn refused(&self) -> Option<InodeId> {
        *self.0.refused.lock().unwrap()
    }
}

/// What the kernel would hold: each answer with an entry gave it a reference.
#[derive(Default)]
struct References {
    given: HashMap<InodeId, u64>,
    /// How often each file or directory is open.
    open: HashMap<InodeId, u32>,
}

pub struct VfsCore {
    workspace: Arc<Workspace>,
    references: Mutex<References>,
    control: WorkspaceControl,
    kernel: Arc<Kernel>,
    pub(crate) client: Arc<Client>,
    runtime: tokio::runtime::Handle,
}

impl VfsCore {
    #[allow(clippy::boxed_local, reason = "the tests give it a box")]
    pub fn new(
        root: Box<JjDirectory>,
        owner: UserContext,
        extensions: ExtensionsBuilder,
        _: Arc<dyn Clock>,
        runtime: tokio::runtime::Handle,
    ) -> Self {
        let extensions = extensions.build();
        let mut tree = tree_of(root.tree_id, owner, &extensions);
        let client = Client::new(tree.cas);
        tree.cas = client.clone();
        let overlay = extensions.get::<Arc<Overlay>>().expect("an overlay");
        let workspace = tree.open_with_changes(overlay.clone(), &runtime).unwrap();
        let kernel = Arc::new(Kernel::default());
        let caches = Box::new(Caches(kernel.clone()));
        Self {
            control: WorkspaceControl::new(workspace.clone(), overlay.clone(), caches),
            workspace,
            references: Mutex::default(),
            kernel,
            client,
            runtime,
        }
    }

    pub fn workspace(&self) -> &Arc<Workspace> {
        &self.workspace
    }

    pub fn control(&self) -> &dyn ControlHandler {
        &self.control
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }

    /// Tells the kernel what a call of the `Control` handler left.
    pub fn send_invalidations(&self) {
        // Nobody waits for it, so a refusal is not an error, as in the program.
        let _ = self.kernel.send();
    }

    /// The entry of an answer, which gives a reference.
    fn entry(&self, reply: Reply<EntryResult>) -> VfsResult<FileAttr> {
        let entry = wait(reply)?;
        self.given(entry.attr.ino);
        Ok(attr_of(entry.attr))
    }

    fn given(&self, ino: InodeId) {
        let mut references = self.references.lock().unwrap();
        *references.given.entry(ino).or_default() += 1;
    }

    fn is_open(&self, ino: InodeId) {
        let mut references = self.references.lock().unwrap();
        *references.open.entry(ino).or_default() += 1;
    }

    /// A program holds `ino` from now on, so the kernel does not forget it.
    pub fn hold(&self, ino: INodeNo) {
        self.is_open(ino.into());
    }

    fn is_closed(&self, user: UserContext, ino: InodeId) {
        let mut references = self.references.lock().unwrap();
        if let Some(open) = references.open.get_mut(&ino) {
            *open -= 1;
            if *open == 0 {
                references.open.remove(&ino);
            }
        }
        drop(references);
        self.forget_if_gone(user, ino);
    }

    /// What `name` is before a call that may take it away. The kernel always
    /// looks it up first.
    fn before(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> Option<InodeId> {
        let found = self.lookup(user, parent, name).ok()?;
        Some(found.ino.into())
    }

    /// Forgets `ino` if it has no name any more and nobody has it open, and
    /// waits until the workspace has let go of it.
    fn forget_if_gone(&self, user: UserContext, ino: InodeId) {
        let found = wait(self.workspace.getattr(&op(user), ino));
        if found.map_or(true, |found| found.attr.nlink > 0) {
            return;
        }
        let mut references = self.references.lock().unwrap();
        if references.open.contains_key(&ino) {
            return;
        }
        let Some(given) = references.given.remove(&ino) else {
            return;
        };
        drop(references);
        self.workspace.forgotten(ino, given);
        let start = Instant::now();
        let is_there = || wait(self.workspace.getattr(&op(user), ino)).is_ok();
        while is_there() || self.has_a_job() {
            if start.elapsed() > Duration::from_secs(1) {
                // Something else holds it, as a test may want.
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// What the kernel does once it was told what a checkout has taken away:
    /// it forgets those `removed` that nobody has open. The workspace has let
    /// go of them then, and of those that nobody had looked up.
    pub fn forget_removed(&self, user: UserContext, removed: Vec<INodeNo>) {
        for ino in removed {
            self.forget_if_gone(user, ino.into());
        }
        let start = Instant::now();
        while self.has_a_job() && start.elapsed() < Duration::from_secs(1) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    pub fn changes_unseen(&self, ino: INodeNo) -> bool {
        self.workspace.changes_unseen(ino.into())
    }

    /// Whether anything else holds the workspace, and so the state directory. A
    /// job lets go of it between its turns, so ask first whether one runs.
    fn has_a_job(&self) -> bool {
        // This one and that of the handler.
        !self.workspace.is_quiet() || Arc::strong_count(&self.workspace) > 2
    }

    pub fn store(&self) -> Store<'_> {
        Store(self)
    }
}

/// The end of the mount. The state directory is free once this has returned and
/// the overlay is dropped, too.
impl Drop for VfsCore {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        self.workspace.mount_gone();
        let start = Instant::now();
        while self.has_a_job() {
            assert!(start.elapsed() < Duration::from_secs(10), "a job goes on");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

fn op(user: UserContext) -> OpContext {
    OpContext::new(user)
}

fn attr_of(attr: core_types::FileAttr) -> FileAttr {
    FileAttr {
        ino: attr.ino.into(),
        size: attr.size,
        blocks: attr.blocks,
        atime: attr.atime,
        mtime: attr.mtime,
        ctime: attr.ctime,
        kind: attr.kind,
        perm: attr.perm,
        nlink: attr.nlink,
        uid: attr.uid,
        gid: attr.gid,
        rdev: attr.rdev,
        blksize: attr.blksize,
    }
}

fn opened(fh: FileHandle) -> Opened {
    Opened {
        fh,
        can_cache: false,
    }
}

impl Filesystem for VfsCore {
    fn init(&self) -> VfsResult<()> {
        Ok(())
    }

    fn lookup(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<FileAttr> {
        match wait(self.workspace.lookup(&op(user), parent.into(), name))? {
            LookupResult::Found(entry) => self.entry(Reply::Ready(Ok(entry))),
            LookupResult::NotFound { .. } => Err(VfsError::not_found()),
        }
    }

    fn forget(&self, ino: INodeNo, references: u64) {
        self.references.lock().unwrap().given.remove(&ino.into());
        self.workspace.forgotten(ino.into(), references);
    }

    fn getattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        _: Option<FileHandle>,
    ) -> VfsResult<FileAttr> {
        let found = wait(self.workspace.getattr(&op(user), ino.into()))?;
        Ok(attr_of(found.attr))
    }

    fn statfs(&self, _: UserContext, _: INodeNo) -> VfsResult<StatFs> {
        only_in_the_default_one("statfs, which the session answers here")
    }

    fn setattr(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: Option<FileHandle>,
        changes: SetAttrRequest,
    ) -> VfsResult<FileAttr> {
        let changes = AttrChanges {
            perm: changes.perm,
            uid: changes.uid,
            gid: changes.gid,
            size: changes.size,
            atime: changes.atime.map(TimeOrNow::SpecificTime),
            mtime: changes.mtime.map(TimeOrNow::SpecificTime),
            ctime: changes.ctime,
        };
        let set = self.workspace.setattr(&op(user), ino.into(), fh, changes);
        Ok(attr_of(wait(set)?.attr))
    }

    fn mknod(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _: u32,
    ) -> VfsResult<FileAttr> {
        // The kernel takes the umask off, as the session does not ask it to
        // leave that to us.
        let mode = mode & !umask;
        self.entry(self.workspace.mknod(&op(user), parent.into(), name, mode))
    }

    fn mkdir(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
    ) -> VfsResult<FileAttr> {
        let mode = mode & !umask;
        self.entry(self.workspace.mkdir(&op(user), parent.into(), name, mode))
    }

    fn symlink(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        target: &OsStr,
    ) -> VfsResult<FileAttr> {
        let workspace = &self.workspace;
        self.entry(workspace.symlink(&op(user), parent.into(), name, target))
    }

    fn unlink(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        let removed = self.before(user, parent, name);
        wait(self.workspace.unlink(&op(user), parent.into(), name))?;
        if let Some(removed) = removed {
            self.forget_if_gone(user, removed);
        }
        Ok(())
    }

    fn rmdir(&self, user: UserContext, parent: INodeNo, name: &OsStr) -> VfsResult<()> {
        let removed = self.before(user, parent, name);
        wait(self.workspace.rmdir(&op(user), parent.into(), name))?;
        if let Some(removed) = removed {
            self.forget_if_gone(user, removed);
        }
        Ok(())
    }

    fn rename(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> VfsResult<()> {
        self.before(user, parent, name);
        let replaced = self.before(user, new_parent, new_name);
        wait(self.workspace.rename(
            &op(user),
            parent.into(),
            name,
            new_parent.into(),
            new_name,
            flags.into(),
        ))?;
        if let Some(replaced) = replaced {
            self.forget_if_gone(user, replaced);
        }
        Ok(())
    }

    fn link(
        &self,
        user: UserContext,
        ino: INodeNo,
        parent: INodeNo,
        name: &OsStr,
    ) -> VfsResult<FileAttr> {
        let workspace = &self.workspace;
        self.entry(workspace.link(&op(user), ino.into(), parent.into(), name))
    }

    fn open(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened> {
        let open = self.workspace.open(&op(user), ino.into(), flags)?;
        self.is_open(ino.into());
        Ok(opened(open.fh))
    }

    fn supports_passthrough(&self) -> bool {
        true
    }

    fn backing_file(&self, _: UserContext, ino: INodeNo, flags: OpenFlags) -> Option<BackingFile> {
        let file = self.workspace.lend(ino.into(), flags)?;
        let scope = BackingScope::Overlay;
        Some(BackingFile { file, scope })
    }

    fn backing_file_unused(&self, _: UserContext, ino: INodeNo) {
        self.workspace.loan_unused(ino.into());
    }

    fn create(
        &self,
        user: UserContext,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: OpenFlags,
    ) -> VfsResult<(FileAttr, Opened)> {
        let (workspace, mode) = (&self.workspace, mode & !umask);
        let created = workspace.create(&op(user), parent.into(), name, mode, flags);
        let (entry, fh) = wait(created)?;
        self.is_open(entry.attr.ino);
        Ok((self.entry(Reply::Ready(Ok(entry)))?, opened(fh)))
    }

    fn read(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
    ) -> VfsResult<Vec<u8>> {
        wait(self.workspace.read(&op(user), ino.into(), fh, offset, size))
    }

    fn write(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let flags = OpenFlags::new(libc::O_RDWR);
        let workspace = &self.workspace;
        wait(workspace.write(&op(user), ino.into(), fh, offset, data, flags))
    }

    fn append(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
    ) -> VfsResult<u32> {
        let flags = OpenFlags::new(libc::O_RDWR | libc::O_APPEND);
        let workspace = &self.workspace;
        wait(workspace.write(&op(user), ino.into(), fh, offset, data, flags))
    }

    fn release(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()> {
        self.workspace.release(&op(user), ino.into(), fh)?;
        self.is_closed(user, ino.into());
        Ok(())
    }

    fn fsync(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
    ) -> VfsResult<()> {
        wait(self.workspace.fsync(&op(user), ino.into(), fh, datasync))
    }

    fn opendir(&self, user: UserContext, ino: INodeNo, flags: OpenFlags) -> VfsResult<Opened> {
        let open = wait(self.workspace.opendir(&op(user), ino.into(), flags))?;
        self.is_open(ino.into());
        Ok(opened(open.directory_handle))
    }

    fn readdir(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        mut offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        let op = op(user);
        loop {
            let listed = self.workspace.readdir(&op, ino.into(), fh, offset, LISTED);
            let entries = wait(listed)?;
            let Some(last) = entries.last() else {
                return Ok(());
            };
            offset = last.offset;
            for entry in entries {
                if callback(entry.ino.into(), entry.offset, entry.kind, &entry.name) {
                    return Ok(());
                }
            }
        }
    }

    fn releasedir(&self, user: UserContext, ino: INodeNo, fh: FileHandle) -> VfsResult<()> {
        self.workspace.releasedir(&op(user), ino.into(), fh)?;
        self.is_closed(user, ino.into());
        Ok(())
    }

    fn readlink(&self, user: UserContext, ino: INodeNo) -> VfsResult<OsString> {
        wait(self.workspace.readlink(&op(user), ino.into()))
    }

    fn fallocate(
        &self,
        user: UserContext,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        length: u64,
        mode: i32,
    ) -> VfsResult<()> {
        self.workspace
            .fallocate(&op(user), ino.into(), fh, offset, length, mode)
    }

    fn fsyncdir(&self, user: UserContext, _: INodeNo, fh: FileHandle, _: bool) -> VfsResult<()> {
        wait(self.workspace.fsyncdir(&op(user), fh))
    }

    fn set_notifier(&self, notifier: Arc<dyn InvalidationNotifier>) {
        *self.kernel.notifier.lock().unwrap() = Some(notifier);
    }

    fn notifier(&self) -> Option<Arc<dyn InvalidationNotifier>> {
        self.kernel.notifier.lock().unwrap().clone()
    }

    fn notify_inval_entry(&self, _: INodeNo, _: &OsStr) -> VfsResult<()> {
        only_in_the_default_one("notify_inval_entry")
    }

    fn notify_inval_inode(&self, _: INodeNo) -> VfsResult<()> {
        only_in_the_default_one("notify_inval_inode")
    }

    fn rt(&self) -> &tokio::runtime::Handle {
        &self.runtime
    }

    fn create_context(&self, _: UserContext) -> FsContext<'_> {
        only_in_the_default_one("the context of its backends")
    }
}
