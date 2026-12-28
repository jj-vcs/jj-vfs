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

//! A file whose bytes come from a slow store, over the unchanged core.
//!
//! * **Problem:** the core holds the inode lock across a backend's `read`, so a
//!   backend that fetches there blocks everybody who needs the inode.
//! * **Rule:** the backend never waits. [`Workspace::read_remote`] asks it
//!   which windows are missing, leaves the inode lock and the gate, fetches,
//!   enters again, publishes the windows and only then calls the core's `read`,
//!   which finds them. The windows of a request stay staged until its `read` is
//!   done, so that no other request can evict them in between.
//! * **Identity:** every replacement of the content counts
//!   [`RemoteFile::epoch`] up. Windows of an older epoch are dropped, and so is
//!   an older failure. The request then starts again, a bounded number of
//!   times.
//! * **Cancel:** a replacement cancels the fetches of the old content.
//! * **Workers:** the request leaves its worker thread before it waits, for the
//!   store or for its turn: a task does the rest and sends the reply. The
//!   number of concurrent fetches is bounded by [`RemoteStore`].
//! * **Errors:** a window that cannot be fetched fails the whole request. A
//!   short read would mean the end of the file to the kernel.

use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::Duration;

use core_vfs::core_vfs::backends::FileBackend;
use core_vfs::core_vfs::backends::FileDescriptor;
use core_vfs::core_vfs::error::VfsErrorKind;
use tokio::sync::Semaphore;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::*;

pub const WINDOW: u64 = 16;
/// Windows that a file keeps between requests.
const CACHED: usize = 2;
/// How often a request starts again because the content was replaced.
pub const TRIES: usize = 4;
/// Bounds one fetch.
const FETCH_DEADLINE: Duration = Duration::from_secs(60);

type Windows = BTreeMap<u64, Arc<Vec<u8>>>;
/// An object and the number of a window of it.
type Place = (String, u64);

/// The store: a test holds, fails and counts its fetches.
pub struct RemoteStore {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    failing: Mutex<BTreeMap<Place, i32>>,
    held: watch::Sender<BTreeSet<Place>>,
    arrived: mpsc::Sender<Place>,
    arrivals: Mutex<mpsc::Receiver<Place>>,
    /// Fetches running now, and the most there ever were.
    running: Mutex<(usize, usize)>,
    turns: Semaphore,
    runtime: tokio::runtime::Handle,
}

impl RemoteStore {
    pub fn new(runtime: tokio::runtime::Handle, max_fetches: usize) -> Arc<Self> {
        let (arrived, arrivals) = mpsc::channel();
        Arc::new(Self {
            objects: Mutex::default(),
            failing: Mutex::default(),
            held: watch::Sender::default(),
            arrived,
            arrivals: Mutex::new(arrivals),
            running: Mutex::default(),
            turns: Semaphore::new(max_fetches),
            runtime,
        })
    }

    pub fn put(&self, object: &str, bytes: &[u8]) {
        let mut objects = self.objects.lock().unwrap();
        objects.insert(object.to_owned(), bytes.to_vec());
    }

    pub fn hold(&self, object: &str, window: u64) {
        self.held.send_modify(|held| {
            held.insert((object.to_owned(), window));
        });
    }

    pub fn let_go(&self, object: &str, window: u64) {
        self.held.send_modify(|held| {
            held.remove(&(object.to_owned(), window));
        });
    }

    pub fn fail(&self, object: &str, window: u64, code: Option<i32>) {
        let place = (object.to_owned(), window);
        let mut failing = self.failing.lock().unwrap();
        match code {
            Some(code) => failing.insert(place, code),
            None => failing.remove(&place),
        };
    }

    /// Waits until the store got its next request.
    pub fn next_arrival(&self) -> Place {
        let arrivals = self.arrivals.lock().unwrap();
        arrivals.recv_timeout(FETCH_DEADLINE).unwrap()
    }

    pub fn no_arrival(&self) -> bool {
        self.arrivals.lock().unwrap().try_recv().is_err()
    }

    pub fn running(&self) -> (usize, usize) {
        *self.running.lock().unwrap()
    }

    async fn window(&self, object: &str, window: u64) -> VfsResult<Vec<u8>> {
        /// Counts down however the fetch ends, by a cancel too.
        struct Running<'a>(&'a RemoteStore);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.running.lock().unwrap().0 -= 1;
            }
        }
        {
            let mut running = self.running.lock().unwrap();
            running.0 += 1;
            running.1 = running.1.max(running.0);
        }
        let _running = Running(self);
        let place = (object.to_owned(), window);
        let mut held = self.held.subscribe();
        self.arrived.send(place.clone()).unwrap();
        held.wait_for(|held| !held.contains(&place))
            .await
            .map_err(|_| errno(libc::EIO))?;
        if let Some(code) = self.failing.lock().unwrap().get(&place) {
            return Err(errno(*code));
        }
        let objects = self.objects.lock().unwrap();
        let bytes = objects.get(object).ok_or_else(|| errno(libc::EIO))?;
        let start = (window * WINDOW) as usize;
        let end = bytes.len().min(start + WINDOW as usize);
        Ok(bytes[start..end].to_vec())
    }
}

/// What a request has to fetch before the core can read.
struct Need {
    object: String,
    epoch: u64,
    stop: CancellationToken,
    windows: Vec<u64>,
    /// The other windows, which may be evicted during the fetch.
    here: Windows,
}

pub struct RemoteFile {
    object: String,
    epoch: u64,
    /// Cancelled when the content is replaced.
    stop: CancellationToken,
    attr: BackendAttr,
    cache: VecDeque<(u64, Arc<Vec<u8>>)>,
    /// What each request holds until its `read` is done.
    staged: BTreeMap<u64, Windows>,
}

impl RemoteFile {
    fn windows(&self, offset: u64, len: u64) -> std::ops::Range<u64> {
        let end = offset.saturating_add(len).min(self.attr.size);
        if offset >= end {
            return 0..0;
        }
        offset / WINDOW..end.div_ceil(WINDOW)
    }

    fn local(&self, window: u64) -> Option<Arc<Vec<u8>>> {
        let cached = self.cache.iter().find(|(number, _)| *number == window);
        cached.map(|(_, bytes)| bytes.clone()).or_else(|| {
            self.staged
                .values()
                .find_map(|staged| staged.get(&window).cloned())
        })
    }

    /// Takes fetched windows, unless they are of an older content.
    fn publish(&mut self, request: u64, epoch: u64, windows: &Windows) {
        if epoch != self.epoch {
            return;
        }
        for (number, bytes) in windows {
            self.cache.retain(|(cached, _)| cached != number);
            self.cache.push_back((*number, bytes.clone()));
            if self.cache.len() > CACHED {
                self.cache.pop_front();
            }
        }
        self.staged.insert(request, windows.clone());
    }

    /// Stages for `request` what is here, or says what is not.
    fn stage(&mut self, request: u64, offset: u64, len: u64) -> Option<Need> {
        let mut here = Windows::new();
        let mut windows = Vec::new();
        for window in self.windows(offset, len) {
            match self.local(window) {
                Some(bytes) => drop(here.insert(window, bytes)),
                None => windows.push(window),
            }
        }
        self.staged.insert(request, here.clone());
        (!windows.is_empty()).then(|| Need {
            object: self.object.clone(),
            epoch: self.epoch,
            stop: self.stop.clone(),
            windows,
            here,
        })
    }
}

impl FileBackend for RemoteFile {
    /// Never waits: what is not here is an error of its own kind.
    fn read(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let offset = offset as u64;
        let mut done = 0;
        for window in self.windows(offset, buffer.len() as u64) {
            let bytes = self.local(window).ok_or_else(|| {
                VfsError::without_message(VfsErrorKind::Aborted).with_errno(libc::EIO)
            })?;
            let from = (offset + done as u64 - window * WINDOW) as usize;
            let len = (bytes.len() - from).min(buffer.len() - done);
            buffer[done..done + len].copy_from_slice(&bytes[from..from + len]);
            done += len;
        }
        Ok(done)
    }

    fn write(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: i64,
        _: &[u8],
    ) -> VfsResult<u32> {
        Err(errno(libc::EROFS))
    }

    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(self.attr)
    }

    fn setattr(
        &mut self,
        _: &FsContext<'_>,
        _: Option<FileDescriptor>,
        _: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(errno(libc::EROFS))
    }
}

/// One read of an open file.
#[derive(Clone, Copy)]
struct Request {
    number: u64,
    file: (InodeId, FileHandle),
    offset: u64,
    size: u32,
}

enum Turn {
    Done(Vec<u8>),
    Fetch(Need),
}

impl Workspace {
    pub fn add_remote(&self, parent: InodeId, name: &str, object: &str, size: u64) -> InodeId {
        let now = SystemTime::now();
        let ino = self.store.next_inode_id(parent);
        let file = RemoteFile {
            object: object.to_owned(),
            epoch: 0,
            stop: CancellationToken::new(),
            attr: BackendAttr {
                size,
                blksize: 4096,
                atime: now,
                mtime: now,
                ctime: now,
                perm: 0o644,
                kind: FileType::RegularFile,
            },
            cache: VecDeque::new(),
            staged: BTreeMap::new(),
        };
        let kind = InodeKind::File {
            backend: Box::new(file),
            open_count: 0,
        };
        self.install(parent, name, ino, kind, FileType::RegularFile);
        ino
    }

    fn with_remote<T>(&self, ino: InodeId, f: impl FnOnce(&mut RemoteFile) -> T) -> VfsResult<T> {
        self.with_inode(ino, |inode| {
            let InodeKind::File { backend, .. } = &mut inode.inode_kind else {
                return Err(errno(libc::EINVAL));
            };
            let backend: &mut dyn Any = backend.as_mut();
            let file = backend
                .downcast_mut::<RemoteFile>()
                .ok_or_else(|| errno(libc::EINVAL))?;
            Ok(f(file))
        })?
    }

    /// The part of a checkout that gives a file other content. `cancel` is
    /// `false` in tests of a cancel that comes too late to stop the store.
    pub fn replace_remote(
        &self,
        ino: InodeId,
        object: &str,
        size: u64,
        cancel: bool,
    ) -> VfsResult<()> {
        let _gate = self.begin()?;
        self.with_remote(ino, |file| {
            file.object = object.to_owned();
            file.attr.size = size;
            file.epoch += 1;
            file.cache.clear();
            file.staged.clear();
            let old = std::mem::take(&mut file.stop);
            if cancel {
                old.cancel();
            }
        })
    }

    /// Windows in the cache and requests with staged windows.
    pub fn remote_held(&self, ino: InodeId) -> (usize, usize) {
        self.with_remote(ino, |file| (file.cache.len(), file.staged.len()))
            .unwrap()
    }

    /// One short visit: publishes what was fetched, then reads through the core
    /// or says what is missing. Waits for nothing but locks.
    fn turn(&self, request: Request, fetched: Option<(u64, Windows)>) -> VfsResult<Turn> {
        let (ino, fh) = request.file;
        let _gate = self.enter()?;
        self.check_handle(ino, fh)?;
        let need = self.with_remote(ino, |file| {
            if let Some((epoch, windows)) = &fetched {
                file.publish(request.number, *epoch, windows);
            }
            file.stage(request.number, request.offset, request.size.into())
        })?;
        let result = match need {
            Some(need) => Ok(Turn::Fetch(need)),
            // A replacement needs the exclusive gate, so the windows stay.
            None => self
                .core
                .read(&self.op, ino, fh, request.offset, request.size)
                .map(Turn::Done),
        };
        self.with_remote(ino, |file| file.staged.remove(&request.number))?;
        result
    }

    /// Reads a remote file and calls `reply` once, from this thread if the
    /// bytes are here, else from a task. Never waits for the store itself.
    pub fn read_remote(
        self: &Arc<Self>,
        store: &Arc<RemoteStore>,
        file: (InodeId, FileHandle),
        offset: u64,
        size: u32,
        reply: impl FnOnce(VfsResult<Vec<u8>>) + Send + 'static,
    ) {
        let request = Request {
            number: self.next_data.fetch_add(1, Ordering::Relaxed),
            file,
            offset,
            size,
        };
        match self.turn(request, None) {
            Ok(Turn::Done(bytes)) => reply(Ok(bytes)),
            Err(error) => reply(Err(error)),
            Ok(Turn::Fetch(need)) => {
                let (ws, inner) = (self.clone(), store.clone());
                store.runtime.spawn(async move {
                    reply(ws.fetch_and_read(&inner, request, need).await);
                });
            }
        }
    }

    async fn fetch_and_read(
        self: &Arc<Self>,
        store: &RemoteStore,
        request: Request,
        mut need: Need,
    ) -> VfsResult<Vec<u8>> {
        for _ in 0..TRIES {
            let fetch = async {
                let _turn = store.turns.acquire().await;
                let mut windows = need.here.clone();
                for number in &need.windows {
                    let bytes = store.window(&need.object, *number).await?;
                    windows.insert(*number, Arc::new(bytes));
                }
                Ok(windows)
            };
            let fetched = tokio::select! {
                () = need.stop.cancelled() => Err(errno(libc::ECANCELED)),
                fetched = tokio::time::timeout(FETCH_DEADLINE, fetch) => {
                    fetched.unwrap_or_else(|_| {
                        let late = VfsError::without_message(VfsErrorKind::DeadlineExceeded);
                        Err(late.with_errno(libc::EIO))
                    })
                }
            };
            let ws = self.clone();
            let epoch = need.epoch;
            // It takes locks, if only for a short time.
            let turn = tokio::task::spawn_blocking(move || {
                let fetched = match fetched {
                    Ok(windows) => Some((epoch, windows)),
                    // The failure counts if it is one of this content.
                    Err(error) => {
                        if ws.with_remote(request.file.0, |file| file.epoch)? == epoch {
                            return Err(error);
                        }
                        None
                    }
                };
                ws.turn(request, fetched)
            });
            match turn.await.map_err(|_| errno(libc::EIO))?? {
                Turn::Done(bytes) => return Ok(bytes),
                Turn::Fetch(next) => need = next,
            }
        }
        Err(errno(libc::EIO))
    }
}
