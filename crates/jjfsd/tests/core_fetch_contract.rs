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

//! Can jjfsd keep a slow fetch out of the locks of the unchanged `core_vfs`?
//!
//! * **`core_limit_*`** pins what a fetch inside a backend's `read` does.
//! * **The other tests** run `core_namespace_support::remote`: find what is
//!   missing under a short lock, fetch without any, check, publish, read.
//! * **The store** holds a fetch until the test lets it go, so no test depends
//!   on time. A wait that would never end fails at a deadline.
//! * **Workers** are threads that take requests from a queue, as the threads of
//!   a FUSE session do.
//! * **Not shown here:** a kernel mount. The kernel locks the pages of a read
//!   until its reply. Whatever needs one of those pages waits there, whatever
//!   the daemon does: a second read of the page, a write to it, a truncation,
//!   and an invalidation that the daemon sends.
//! * **Not shown here either:** the production `JjFile`, the size of a file
//!   that is not known yet, and the fetch of a directory.

mod core_namespace_support;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::Duration;

use core_namespace_support::Workspace;
use core_namespace_support::core_limit;
use core_namespace_support::naive::Naive;
use core_namespace_support::naive::Probe;
use core_namespace_support::naive::ProbeFile;
use core_namespace_support::remote::RemoteStore;
use core_namespace_support::remote::TRIES;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;

const ROOT: InodeId = InodeId::ROOT;
const DEADLINE: Duration = Duration::from_secs(60);
/// Three windows of 16 bytes, the last one short.
const OLD: &[u8] = b"old-0-----------old-1-----------old-2";
const NEW: &[u8] = b"new-0-----------new-1-----------new-2---";

type Reply = mpsc::Receiver<VfsResult<Vec<u8>>>;

struct Fixture {
    runtime: tokio::runtime::Runtime,
    store: Arc<RemoteStore>,
    ws: Arc<Workspace>,
    file: (InodeId, FileHandle),
    _state: tempfile::TempDir,
}

fn fixture(max_fetches: usize) -> Fixture {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let store = RemoteStore::new(runtime.handle().clone(), max_fetches);
    store.put("old", OLD);
    store.put("new", NEW);
    let state = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(state.path().join("overlay/data")).unwrap();
    let ws = Arc::new(Workspace::open(state.path(), &[]));
    let ino = ws.add_remote(ROOT, "f", "old", OLD.len() as u64);
    let fh = ws.open_file(ino, libc::O_RDONLY).unwrap();
    Fixture {
        runtime,
        store,
        ws,
        file: (ino, fh),
        _state: state,
    }
}

impl Fixture {
    fn start(&self, offset: u64, size: u32) -> Reply {
        let (sender, receiver) = mpsc::channel();
        self.ws
            .read_remote(&self.store, self.file, offset, size, move |result| {
                let _ = sender.send(result);
            });
        receiver
    }

    fn read(&self, offset: u64, size: u32) -> VfsResult<Vec<u8>> {
        wait(&self.start(offset, size))
    }
}

fn wait(reply: &Reply) -> VfsResult<Vec<u8>> {
    reply.recv_timeout(DEADLINE).unwrap()
}

fn place(object: &str, window: u64) -> (String, u64) {
    (object.to_owned(), window)
}

/// Expected: a `getattr` during a fetch is answered. Actual: the core holds the
/// inode lock across the backend's `read`, and every call for the file, a
/// checkout included, starts with that lock.
#[test]
fn core_limit_a_fetch_inside_read_blocks_the_file_for_everyone() {
    core_limit(|| {
        let naive = Naive::new(Vec::new());
        let probe = Arc::new(Probe::default());
        let file = ProbeFile("f", probe.clone());
        *naive.faults.next_file.lock().unwrap() = Some(Box::new(file));
        let ino = naive.file(Naive::A, "f");
        let op = naive.op();
        let fh = naive.core.open(&op, ino, OpenFlags::new(0)).unwrap().fh;
        let inode = naive.store().get_inode(ino).unwrap();
        let free = Arc::new(Mutex::new(None));
        let (log, watched) = (free.clone(), inode.clone());
        *probe.in_read.lock().unwrap() = Some(Box::new(move || {
            let thread = std::thread::spawn(move || watched.try_lock().is_ok());
            *log.lock().unwrap() = Some(thread.join().unwrap());
        }));
        naive.core.read(&op, ino, fh, 0, 10).unwrap();
        assert_eq!(*free.lock().unwrap(), Some(false));
        assert!(inode.try_lock().is_ok());
    });
}

/// One fetch is held. The attributes, a reader of bytes that are here, a reader
/// with a fetch of its own and a checkout of the file all finish. The core is
/// never asked for bytes that are not here.
#[test]
fn everything_else_goes_on_during_a_held_fetch() {
    let f = fixture(2);
    assert_eq!(f.read(0, 5).unwrap(), b"old-0");
    assert_eq!(f.store.next_arrival(), place("old", 0));
    f.store.hold("old", 1);
    let held = f.start(16, 5);
    assert_eq!(f.store.next_arrival(), place("old", 1));

    let (ino, fh) = f.file;
    let attr = f.ws.read(|core, op| core.getattr(op, ino)).unwrap();
    assert_eq!(attr.attr.size, OLD.len() as u64);
    assert_eq!(f.read(4, 8).unwrap(), &OLD[4..12]);
    assert!(f.store.no_arrival());
    assert_eq!(f.read(32, 100).unwrap(), b"old-2");
    assert_eq!(f.store.next_arrival(), place("old", 2));
    // Without the consumer the core gets an error, not a wait or a short read.
    let direct = f.ws.read(|core, op| core.read(op, ino, fh, 16, 5));
    assert_eq!(direct.unwrap_err().kind(), VfsErrorKind::Aborted);
    assert!(held.try_recv().is_err());
    let size = NEW.len() as u64;
    f.ws.replace_remote(ino, "new", size, true).unwrap();
    let attr = f.ws.read(|core, op| core.getattr(op, ino)).unwrap();
    assert_eq!(attr.attr.size, size);
    // The checkout ended the fetch, which nobody let go.
    assert_eq!(wait(&held).unwrap(), b"new-1");
    assert_eq!(f.store.running().0, 0);
}

/// The cancel comes too late and the old answer arrives, good or bad, after the
/// checkout. Neither the waiting reader nor a later one gets anything of it.
#[test]
fn an_answer_for_replaced_content_is_never_published() {
    for failure in [None, Some(libc::EIO)] {
        let f = fixture(2);
        f.store.fail("old", 1, failure);
        f.store.hold("old", 1);
        // Spans two windows: one of them is here when the checkout comes.
        let held = f.start(10, 12);
        assert_eq!(f.store.next_arrival(), place("old", 0));
        assert_eq!(f.store.next_arrival(), place("old", 1));
        let size = NEW.len() as u64;
        f.ws.replace_remote(f.file.0, "new", size, false).unwrap();
        assert!(held.try_recv().is_err());
        f.store.let_go("old", 1);
        assert_eq!(wait(&held).unwrap(), &NEW[10..22], "{failure:?}");
        for (offset, len) in [(0, 40), (16, 16), (39, 9), (40, 9)] {
            let end = NEW.len().min(offset + len);
            let bytes = f.read(offset as u64, len as u32).unwrap();
            assert_eq!(bytes, &NEW[offset..end]);
        }
        let (cached, staged) = f.ws.remote_held(f.file.0);
        assert_eq!((cached, staged), (2, 0));
    }
}

/// Each try finds other content. The request ends with an error, not with old
/// bytes and not never.
#[test]
fn a_file_replaced_during_every_fetch_fails_in_the_end() {
    let f = fixture(1);
    let names = ["old", "new"];
    for name in names {
        f.store.hold(name, 0);
    }
    let held = f.start(0, 5);
    for number in 0..TRIES {
        assert_eq!(f.store.next_arrival(), place(names[number % 2], 0));
        assert!(held.try_recv().is_err());
        let next = names[(number + 1) % 2];
        f.ws.replace_remote(f.file.0, next, 37, true).unwrap();
    }
    assert_eq!(wait(&held).unwrap_err().errno(), libc::EIO);
    assert!(f.store.no_arrival());
    f.store.let_go("old", 0);
    f.store.let_go("new", 0);
    assert_eq!(&f.read(0, 5).unwrap()[3..], b"-0");
}

/// The first window is here and the second one fails: the error, never the
/// bytes of the first. The kernel would take them for the end of the file.
#[test]
fn a_failed_second_window_fails_the_read() {
    let f = fixture(1);
    f.store.fail("old", 1, Some(libc::EIO));
    for warm in [false, true] {
        if warm {
            assert_eq!(f.read(0, 16).unwrap(), &OLD[..16]);
        }
        let error = f.read(8, 16).unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "{warm}");
        assert_eq!(f.ws.remote_held(f.file.0).1, 0);
    }
    f.store.fail("old", 1, None);
    assert_eq!(f.read(8, 16).unwrap(), &OLD[8..24]);
    // Only the end of the file makes a read short.
    assert_eq!(f.read(0, 1000).unwrap(), OLD);
    assert_eq!(f.read(37, 10).unwrap(), b"");
}

/// Two workers get six reads of a store that does not answer. Two fetches run,
/// the others wait for their turn in no thread, and both workers stay free.
#[test]
fn held_fetches_are_bounded_and_leave_the_workers_free() {
    const WORKERS: usize = 2;
    const FETCHES: usize = 2;
    const READS: usize = 6;
    let f = fixture(FETCHES);
    let files: Vec<_> = (0..READS)
        .map(|number| {
            let object = format!("o{number}");
            f.store.put(&object, object.as_bytes());
            f.store.hold(&object, 0);
            let ino = f.ws.add_remote(ROOT, &object, &object, 2);
            (ino, f.ws.open_file(ino, libc::O_RDONLY).unwrap())
        })
        .collect();
    let (queue, requests) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
    let requests = Arc::new(Mutex::new(requests));
    let workers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let requests = requests.clone();
            std::thread::spawn(move || {
                loop {
                    let request = requests.lock().unwrap().recv();
                    let Ok(request) = request else {
                        return;
                    };
                    request();
                }
            })
        })
        .collect();
    let (reply, replies) = mpsc::channel();
    for (number, file) in files.iter().copied().enumerate() {
        let (ws, store, reply) = (f.ws.clone(), f.store.clone(), reply.clone());
        let request = move || {
            ws.read_remote(&store, file, 0, 10, move |result| {
                let _ = reply.send((number, result.map_err(|error| error.errno())));
            });
        };
        queue.send(Box::new(request)).unwrap();
    }
    let mut running = vec![f.store.next_arrival(), f.store.next_arrival()];
    // Behind all six reads in the queue, one for each worker, and a checkout.
    let (done, answers) = mpsc::channel();
    for (ino, _) in &files[..WORKERS] {
        let (ws, done, ino) = (f.ws.clone(), done.clone(), *ino);
        let request = move || {
            let attr = ws.read(|core, op| core.getattr(op, ino));
            done.send(attr.unwrap().attr.size).unwrap();
        };
        queue.send(Box::new(request)).unwrap();
    }
    for _ in 0..WORKERS {
        assert_eq!(answers.recv_timeout(DEADLINE).unwrap(), 2);
    }
    f.ws.replace_remote(f.file.0, "new", 40, true).unwrap();
    assert_eq!(f.store.running(), (FETCHES, FETCHES));
    assert!(f.store.no_arrival());
    assert!(replies.try_recv().is_err());

    // Each fetch that ends lets the next one start.
    let mut seen = Vec::new();
    while let Some((object, _)) = running.pop() {
        f.store.let_go(&object, 0);
        let (number, result) = replies.recv_timeout(DEADLINE).unwrap();
        assert_eq!(result.unwrap(), format!("o{number}").as_bytes());
        seen.push(number);
        if seen.len() + running.len() < READS {
            running.push(f.store.next_arrival());
        }
    }
    seen.sort_unstable();
    assert_eq!(seen, (0..READS).collect::<Vec<_>>());
    assert_eq!(f.store.running(), (0, FETCHES));
    drop(queue);
    for worker in workers {
        worker.join().unwrap();
    }
}

/// A handle that was closed during the fetch gets no bytes, and nothing stays
/// staged for it.
#[test]
fn a_handle_closed_during_its_fetch_reads_nothing() {
    let f = fixture(1);
    let other = f.ws.open_file(f.file.0, libc::O_RDONLY).unwrap();
    f.store.hold("old", 0);
    let held = f.start(0, 5);
    assert_eq!(f.store.next_arrival(), place("old", 0));
    f.ws.release(f.file).unwrap();
    f.store.let_go("old", 0);
    assert_eq!(wait(&held).unwrap_err().errno(), libc::EBADF);
    assert_eq!(f.ws.remote_held(f.file.0).1, 0);
    f.ws.release((f.file.0, other)).unwrap();
    drop(f.runtime);
}
