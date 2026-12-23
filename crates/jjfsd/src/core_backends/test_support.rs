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

//! A workspace over a fake jj-daemon, for the unit tests here.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;
use std::time::SystemTime;

use async_trait::async_trait;
use core_vfs::core_vfs::backends::DirectoryBackend;
use core_vfs::core_vfs::backends::InMemoryDirectoryBackend;
use core_vfs::core_vfs::clock::Clock;
use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::extensions::Extensions;
use core_vfs::core_vfs::fs_context::FsContext;
use core_vfs::core_vfs::fs_observer::FsObservers;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use core_vfs::core_vfs::inode_store::InodeStore;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs::core_vfs::vfs_core::VfsCore;
use tokio::io::AsyncRead;
use tokio::sync::watch;

use super::*;
use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::HelloInfo;
use crate::cas::SymlinkId;
use crate::cas::TreeEntry;
use crate::cas::TreeId;
use crate::cas::TreePage;
use crate::cas::WorkspaceInfo;
use crate::cas::WorkspaceRef;
use crate::cas_grpc::Silent;
use crate::clean_times::CleanTimes;
use crate::content::HoldSlots;
use crate::fake_cas::FakeCas;
use crate::fake_cas::Rpc;
use crate::marker_tree::MarkerConfig;
use crate::overlay::Overlay;

/// Far longer than anything takes that does not wait for a held call.
pub const SOON: Duration = Duration::from_secs(20);

type Hook = Arc<dyn Fn() + Send + Sync>;
type Which = Box<dyn Fn(Rpc, &str) -> bool + Send + Sync>;
type Pages = Box<dyn Fn(&str) -> VfsResult<TreePage> + Send + Sync>;

/// `FakeCas`, with something that happens between the moment jj-daemon has its
/// answer and the moment jjfsd gets it.
pub struct Daemon {
    pub fake: FakeCas,
    meanwhile: Mutex<Option<Hook>>,
    stands_still: Mutex<Option<Duration>>,
    held: Mutex<Option<Held>>,
    pages: Mutex<Option<Pages>>,
}

impl Daemon {
    /// Answers every later `ReadTree` with the page that `pages` has for its
    /// token; `None` ends it.
    pub fn answer_trees(&self, pages: Option<Pages>) {
        *self.pages.lock().unwrap() = pages;
    }

    /// Runs `hook` in every later call that fetches an object, on a thread of
    /// its own, so that it can wait for jj-daemon too.
    pub fn meanwhile(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.meanwhile.lock().unwrap() = Some(Arc::new(hook));
    }

    pub fn nothing_meanwhile(&self) {
        *self.meanwhile.lock().unwrap() = None;
    }

    /// Holds the answer of each later call that `which` picks, until the
    /// [`Hold`] goes. The call counts, also if jjfsd gives it up meanwhile.
    pub fn hold(&self, which: impl Fn(Rpc, &str) -> bool + Send + Sync + 'static) -> Hold {
        let (arrives, arrived) = mpsc::channel();
        let (open, opened) = watch::channel(());
        *self.held.lock().unwrap() = Some(Held {
            which: Box::new(which),
            arrives,
            opened,
        });
        Hold {
            arrived,
            _open: open,
        }
    }

    /// Later calls are not held any more. Those that are stay so.
    pub fn nothing_held(&self) {
        *self.held.lock().unwrap() = None;
    }

    async fn held(&self, rpc: Rpc, path: &str) {
        let mut opened = match &*self.held.lock().unwrap() {
            Some(held) if (held.which)(rpc, path) => {
                let _ = held.arrives.send(());
                held.opened.clone()
            }
            _ => return,
        };
        // An error: the sender is gone.
        let _ = opened.changed().await;
    }

    /// Every later `ReadFile` misses its deadline, after `deadline`.
    pub fn stand_still(&self, deadline: Duration) {
        *self.stands_still.lock().unwrap() = Some(deadline);
    }

    fn after<T>(&self, answer: T) -> T {
        let hook = self.meanwhile.lock().unwrap().clone();
        if let Some(hook) = hook {
            std::thread::scope(|scope| scope.spawn(|| hook()).join().unwrap());
        }
        answer
    }
}

/// A place in the code where a test can step in.
#[derive(Default)]
pub struct Seam(Mutex<Option<AtSeam>>);

type AtSeam = Arc<dyn Fn(InodeId) + Send + Sync>;

impl Seam {
    pub fn set(&self, hook: impl Fn(InodeId) + Send + Sync + 'static) {
        *self.0.lock().unwrap() = Some(Arc::new(hook));
    }

    pub fn pass(&self, ino: InodeId) {
        let hook = self.0.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(ino);
        }
    }
}

/// What a [`Daemon`] knows of a [`Hold`].
struct Held {
    which: Which,
    arrives: mpsc::Sender<()>,
    opened: watch::Receiver<()>,
}

/// Calls that do not come back.
pub struct Hold {
    arrived: mpsc::Receiver<()>,
    _open: watch::Sender<()>,
}

impl Hold {
    /// Waits until `count` more calls are held.
    pub fn wait_for(&self, count: usize) {
        for _ in 0..count {
            self.arrived.recv_timeout(SOON).unwrap();
        }
    }

    /// Whether no more calls are held within `time`.
    pub fn none_for(&self, time: Duration) -> bool {
        self.arrived.recv_timeout(time).is_err()
    }
}

#[async_trait]
impl CasClient for Daemon {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        self.fake.hello().await
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        self.fake.list_workspaces().await
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        id: &TreeId,
        token: &str,
        size: u32,
    ) -> VfsResult<TreePage> {
        let answer = self.fake.read_tree(workspace, path, id, token, size).await;
        self.held(Rpc::ReadTree, path).await;
        let scripted = self.pages.lock().unwrap().as_ref().map(|page| page(token));
        self.after(scripted.unwrap_or(answer))
    }

    async fn stat_file(&self, workspace: &WorkspaceRef, path: &str, id: &FileId) -> VfsResult<u64> {
        let answer = self.fake.stat_file(workspace, path, id).await;
        self.held(Rpc::StatFile, path).await;
        self.after(answer)
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        id: &FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let read = self.fake.read_file(workspace, path, id, offset, length);
        let answer = read.await;
        self.held(Rpc::ReadFile, path).await;
        self.after(answer)
    }

    async fn read_file_sized(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        id: &FileId,
        offset: u64,
        length: Option<u64>,
        size: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let fake = &self.fake;
        let read = fake.read_file_sized(workspace, path, id, offset, length, size);
        let answer = read.await;
        self.held(Rpc::ReadFile, path).await;
        let deadline = *self.stands_still.lock().unwrap();
        if let Some(deadline) = deadline {
            tokio::time::sleep(deadline).await;
            let late = VfsError::new(VfsErrorKind::DeadlineExceeded, "late").with_source(Silent);
            return Err(late.with_errno(libc::EIO));
        }
        self.after(answer)
    }

    async fn write_file(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        length: Option<u64>,
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        let answer = self.fake.write_file(workspace, path, length, content);
        let answer = answer.await;
        self.held(Rpc::WriteFile, path).await;
        answer
    }

    async fn open_content(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        id: &FileId,
        size: u64,
    ) -> VfsResult<Option<std::fs::File>> {
        let answer = self.fake.open_content(workspace, path, id, size).await;
        self.held(Rpc::OpenContent, path).await;
        self.after(answer)
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        id: &SymlinkId,
    ) -> VfsResult<String> {
        let answer = self.fake.read_symlink(workspace, path, id).await;
        self.held(Rpc::ReadSymlink, path).await;
        self.after(answer)
    }

    async fn write_symlink(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        target: &str,
    ) -> VfsResult<SymlinkId> {
        self.fake.write_symlink(workspace, path, target).await
    }
}

pub struct Fixture {
    pub daemon: Arc<Daemon>,
    pub workspace: Arc<Workspace>,
    pub states: Arc<InodeStates>,
    pub store: Arc<InodeStore>,
    pub op: OpContext,
    pub slots: Arc<HoldSlots>,
    pub runtime: tokio::runtime::Runtime,
}

/// A workspace with an empty root directory in memory.
pub fn fixture() -> Fixture {
    fixture_with(Arc::new(RealClock), None)
}

pub fn fixture_with(clock: Arc<dyn Clock>, times: Option<Arc<CleanTimes>>) -> Fixture {
    let f = rootless(clock, times);
    let root = InMemoryDirectoryBackend::new(InodeId::ROOT, 0o755, SystemTime::UNIX_EPOCH);
    f.store.store_inode(Inode::new(
        &f.op.user,
        InodeId::ROOT,
        Vec::new(),
        InodeKind::Directory {
            backend: Box::new(root),
        },
        FileType::Directory,
    ));
    f
}

/// A workspace whose root is the tree that `entries` makes.
pub fn tree_fixture(entries: impl FnOnce(&FakeCas) -> Vec<TreeEntry>) -> Fixture {
    tree_fixture_with(Arc::new(RealClock), None, None, entries)
}

pub fn tree_fixture_with(
    clock: Arc<dyn Clock>,
    times: Option<Arc<CleanTimes>>,
    marker: Option<&MarkerConfig>,
    entries: impl FnOnce(&FakeCas) -> Vec<TreeEntry>,
) -> Fixture {
    let f = rootless(clock, times);
    let fake = &f.daemon.fake;
    let root = TreeDirectory {
        tree_id: fake.insert_tree(entries(fake)),
        origin_path: String::new(),
    };
    f.states.publish_root(root, marker, &f.op.user).unwrap();
    f
}

/// A workspace with the changes in `overlay`, whose root is the tree that
/// `entries` makes.
pub fn changed_fixture(
    overlay: &Arc<Overlay>,
    entries: impl FnOnce(&FakeCas) -> Vec<TreeEntry>,
) -> Fixture {
    changed_fixture_with(overlay, None, entries)
}

pub fn changed_fixture_with(
    overlay: &Arc<Overlay>,
    marker: Option<&MarkerConfig>,
    entries: impl FnOnce(&FakeCas) -> Vec<TreeEntry>,
) -> Fixture {
    changed_fixture_by(Arc::new(RealClock), overlay, marker, entries)
}

pub fn changed_fixture_by(
    clock: Arc<dyn Clock>,
    overlay: &Arc<Overlay>,
    marker: Option<&MarkerConfig>,
    entries: impl FnOnce(&FakeCas) -> Vec<TreeEntry>,
) -> Fixture {
    let store = Arc::new(InodeStore::new(SequentialInodeIdAllocator::new()));
    let owner = UserContext::new(1000, 1000);
    let states = InodeStates::with_changes(store.clone(), overlay.clone(), owner);
    let f = over(clock, store, states);
    let root = TreeDirectory {
        tree_id: f.daemon.fake.insert_tree(entries(&f.daemon.fake)),
        origin_path: String::new(),
    };
    f.states.publish_root(root, marker, &f.op.user).unwrap();
    f
}

fn rootless(clock: Arc<dyn Clock>, times: Option<Arc<CleanTimes>>) -> Fixture {
    let store = Arc::new(InodeStore::new(SequentialInodeIdAllocator::new()));
    let states = InodeStates::new(store.clone(), times);
    over(clock, store, states)
}

fn over(clock: Arc<dyn Clock>, store: Arc<InodeStore>, states: Arc<InodeStates>) -> Fixture {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let op = OpContext::new(UserContext::new(1000, 1000));
    let daemon = Arc::new(Daemon {
        fake: FakeCas::new(),
        meanwhile: Mutex::default(),
        stands_still: Mutex::default(),
        held: Mutex::default(),
        pages: Mutex::default(),
    });
    let core = VfsCore::new(
        runtime.handle().clone(),
        clock,
        store.clone(),
        Arc::new(Extensions::empty()),
        Arc::new(FsObservers::empty()),
    );
    let slots = HoldSlots::new(4);
    let source = ObjectSource::new(
        daemon.clone(),
        WorkspaceRef::new("repo", "ws"),
        slots.clone(),
        runtime.handle().clone(),
    );
    Fixture {
        daemon,
        workspace: Workspace::new(core, states.clone(), source),
        states,
        store,
        op,
        slots,
        runtime,
    }
}

impl Fixture {
    /// Calls the backend of the directory `ino` as the core does.
    pub fn with_directory<T>(
        &self,
        ino: InodeId,
        call: impl FnOnce(&mut dyn DirectoryBackend, &FsContext<'_>) -> T,
    ) -> T {
        self.with_inode(ino, |inode, context| {
            call(inode.try_as_dir_mut().unwrap(), context)
        })
    }

    /// The core's part of a `getattr`, without what the workspace does after.
    pub fn file_getattr(&self, ino: InodeId) {
        self.with_inode(ino, |inode, context| inode.getattr(context).unwrap());
    }

    fn with_inode<T>(&self, ino: InodeId, call: impl FnOnce(&mut Inode, &FsContext<'_>) -> T) -> T {
        let clock = RealClock;
        let extensions = Extensions::empty();
        let context = FsContext {
            user_context: self.op.user,
            origin: self.op.origin,
            inode_store: &self.store,
            clock: &clock,
            extensions: &extensions,
            rt: self.runtime.handle(),
        };
        let inode = self.store.get_inode(ino).unwrap();
        let mut inode = inode.lock().unwrap();
        call(&mut inode, &context)
    }

    /// Names a published node in the root.
    fn name(&self, name: &str, ino: InodeId, kind: FileType) {
        self.with_directory(InodeId::ROOT, |root, context| {
            root.add_child(context, name.into(), ino, kind).unwrap();
        });
    }

    pub fn add_file(&self, file: TreeFile) -> InodeId {
        let name = file.origin_path.clone();
        let staged = self.states.stage_file(InodeId::ROOT, file).unwrap();
        let ino = staged.publish(&self.op.user);
        self.name(&name, ino, FileType::RegularFile);
        ino
    }

    pub fn add_symlink(&self, symlink: TreeSymlink) -> InodeId {
        let name = symlink.origin_path.clone();
        let staged = self.states.stage_symlink(InodeId::ROOT, symlink).unwrap();
        let ino = staged.publish(&self.op.user);
        self.name(&name, ino, FileType::Symlink);
        ino
    }

    /// The tree entry of a file with `content`, whose size it says or not.
    pub fn tree_file(&self, name: &str, content: &[u8], sized: bool) -> TreeFile {
        TreeFile {
            file_id: self.daemon.fake.insert_file(content),
            origin_path: name.to_owned(),
            executable: false,
            size: sized.then_some(content.len() as u64),
        }
    }
}

/// The answer of an operation that must not wait.
pub fn ready<T>(reply: Reply<T>) -> VfsResult<T> {
    match reply {
        Reply::Ready(result) => result,
        Reply::Pending(_) => panic!("the operation wants to wait"),
    }
}

/// Runs an operation on a thread of its own.
pub fn start<T: Send + 'static>(pending: Pending<T>) -> mpsc::Receiver<VfsResult<T>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || sender.send(pending.run()));
    receiver
}

/// The result of an operation that no held call may delay.
pub fn soon<T>(started: &mpsc::Receiver<VfsResult<T>>) -> VfsResult<T> {
    let result = started.recv_timeout(SOON);
    result.expect("the operation waits for something else")
}

/// The result of an operation that no held call may delay. It may have to wait
/// for another one, or not.
pub fn answer_soon<T: Send + 'static>(reply: Reply<T>) -> VfsResult<T> {
    match reply {
        Reply::Ready(result) => result,
        Reply::Pending(pending) => soon(&start(pending)),
    }
}

/// An operation that must have to wait.
pub fn pending<T>(reply: Reply<T>) -> Pending<T> {
    match reply {
        Reply::Ready(_) => panic!("the operation did not have to wait"),
        Reply::Pending(pending) => pending,
    }
}

/// Cancels, and the operation must end at once, whatever is still held.
pub fn cancel_ends<T>(f: &Fixture, started: &mpsc::Receiver<VfsResult<T>>) {
    f.workspace.cancel_pending();
    let ended = started.recv_timeout(Duration::from_secs(5));
    assert_cancelled(ended.expect("the operation still waits"));
}

pub fn assert_cancelled<T>(result: VfsResult<T>) {
    let error = result.err().expect("there is an answer");
    assert_eq!(error.kind(), VfsErrorKind::Cancelled);
}
