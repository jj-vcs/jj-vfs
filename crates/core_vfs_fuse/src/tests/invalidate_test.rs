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

//! The invalidation queue, with a target that stands for the kernel.

use std::ffi::OsStr;
use std::io;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::InodeId;

use super::Invalidator;
use super::Serving;
use super::Target;

const PATIENCE: Duration = Duration::from_secs(20);
const SHORT: Duration = Duration::from_millis(100);
const A: InodeId = InodeId::new(10);
const B: InodeId = InodeId::new(11);

/// Announces each delivery, and finishes it with the next result it is sent.
struct Kernel {
    asked: mpsc::Sender<String>,
    results: mpsc::Receiver<VfsResult<()>>,
}

impl Kernel {
    fn deliver(&self, what: String) -> VfsResult<()> {
        let _ = self.asked.send(what);
        // A test that has ended takes everything.
        self.results.recv().unwrap_or(Ok(()))
    }
}

impl Target for Kernel {
    fn entry(&self, parent: InodeId, name: &OsStr) -> VfsResult<()> {
        self.deliver(format!("entry {parent} {}", name.to_string_lossy()))
    }

    fn inode(&self, ino: InodeId, offset: i64, len: i64) -> VfsResult<()> {
        self.deliver(match (offset, len) {
            (..0, _) => format!("attributes {ino}"),
            (0, ..=0) => format!("inode {ino}"),
            _ => format!("data {ino} {offset} {len}"),
        })
    }
}

struct Fixture {
    invalidator: Invalidator,
    asked: mpsc::Receiver<String>,
    results: mpsc::Sender<VfsResult<()>>,
}

impl Fixture {
    fn new() -> Self {
        let (asked_tx, asked) = mpsc::channel();
        let (results, results_rx) = mpsc::channel();
        let invalidator = Invalidator::new();
        invalidator
            .attach(Kernel {
                asked: asked_tx,
                results: results_rx,
            })
            .unwrap();
        Self {
            invalidator,
            asked,
            results,
        }
    }

    fn next(&self) -> String {
        self.asked.recv_timeout(PATIENCE).unwrap()
    }

    fn finish(&self, result: VfsResult<()>) {
        self.results.send(result).unwrap();
    }

    /// Everything recorded so far, in order.
    fn drain(&self) -> Vec<String> {
        let mut all = Vec::new();
        // The end marker is recorded last and so sent last.
        self.invalidator.inode(InodeId::INVALID);
        loop {
            let next = self.next();
            self.finish(Ok(()));
            if next == "inode 0" {
                return all;
            }
            all.push(next);
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.invalidator.detach();
    }
}

/// Whoever records may hold inode locks, so a kernel that takes its time must
/// not hold them up.
#[test]
fn recording_does_not_wait_for_a_delivery_and_a_flush_does() {
    let f = Fixture::new();
    f.invalidator.entry(A, OsStr::new("x"));
    assert_eq!(f.next(), "entry 10 x");
    // The sender is in the kernel now.
    f.invalidator.attributes(B);
    let late = f.invalidator.flush(SHORT).unwrap_err();
    assert_eq!(late.errno(), libc::ETIMEDOUT);
    f.finish(Ok(()));
    f.finish(Ok(()));
    f.invalidator.flush(PATIENCE).unwrap();
    assert_eq!(f.next(), "attributes 11");
}

#[test]
fn a_pending_invalidation_is_sent_once_and_a_later_change_again() {
    let f = Fixture::new();
    f.invalidator.inode(A);
    assert_eq!(f.next(), "inode 10");
    // `A` changed again while the kernel handles the first: not the same one.
    for _ in 0..3 {
        f.invalidator.inode(A);
        f.invalidator.inode(B);
    }
    f.finish(Ok(()));
    assert_eq!(f.drain(), ["inode 10", "inode 11"]);
}

#[test]
fn a_refused_invalidation_fails_the_next_flush_and_only_that() {
    let f = Fixture::new();
    f.invalidator.inode(A);
    f.invalidator.inode(B);
    f.finish(Err(VfsError::from_errno(libc::ENOMEM)));
    f.finish(Ok(()));
    let error = f.invalidator.flush(PATIENCE).unwrap_err();
    assert_eq!(error.errno(), libc::ENOMEM);
    assert_eq!(f.invalidator.refused(), Some(A));
    f.invalidator.flush(PATIENCE).unwrap();
}

/// The kernel says `ENOENT` for what it does not have, such as an inode that
/// was unlinked and closed before the sender came to it. So nothing is stale.
#[test]
fn what_the_kernel_no_longer_has_is_not_refused() {
    let f = Fixture::new();
    f.invalidator.attributes(A);
    f.invalidator.entry(B, OsStr::new("x"));
    f.finish(Err(VfsError::from_errno(libc::ENOENT)));
    f.finish(Err(VfsError::from_errno(libc::ENOENT)));
    f.invalidator.flush(PATIENCE).unwrap();
}

#[test]
fn a_refusal_before_any_flush_fails_the_next_one() {
    let f = Fixture::new();
    f.invalidator.inode(A);
    f.finish(Err(VfsError::from_errno(libc::ENOMEM)));
    f.invalidator.inode(B);
    f.finish(Ok(()));
    assert_eq!([f.next(), f.next()], ["inode 10", "inode 11"]);
    // The kernel is asked about `B` only after `A` was dealt with.
    let error = f.invalidator.flush(PATIENCE).unwrap_err();
    assert_eq!(error.errno(), libc::ENOMEM);
    f.invalidator.flush(PATIENCE).unwrap();
}

/// Two checkouts may flush at the same time. The kernel kept a stale cache for
/// both, so neither may be told that all is well.
#[test]
fn a_refused_invalidation_fails_every_flush_that_waited_for_it() {
    let f = Fixture::new();
    f.invalidator.inode(A);
    f.next();
    let flushes = [(); 2].map(|()| {
        let waiting = f.invalidator.clone();
        std::thread::spawn(move || waiting.flush(PATIENCE).map_err(|e| e.errno()))
    });
    // Both must be waiting before the kernel answers.
    std::thread::sleep(3 * SHORT);
    f.finish(Err(VfsError::from_errno(libc::ENOMEM)));
    let results = flushes.map(|flush| flush.join().unwrap());
    assert_eq!(results, [Err(libc::ENOMEM); 2]);
}

#[test]
fn a_flush_while_serving_a_request_fails_at_once() {
    let f = Fixture::new();
    f.invalidator.inode(A);
    let serving = Serving::start();
    let error = f.invalidator.flush(PATIENCE).unwrap_err();
    assert_eq!(error.errno(), libc::EDEADLK);
    drop(serving);
    f.finish(Ok(()));
    f.invalidator.flush(PATIENCE).unwrap();
}

#[test]
fn without_a_mount_nothing_is_recorded_and_no_flush_waits() {
    let unmounted = Invalidator::new();
    unmounted.inode(A);
    unmounted.flush(Duration::ZERO).unwrap();

    let f = Fixture::new();
    f.invalidator.inode(A);
    f.next();
    let waiting = f.invalidator.clone();
    let start = Instant::now();
    let flush = std::thread::spawn(move || waiting.flush(PATIENCE).map_err(|e| e.errno()));
    std::thread::sleep(SHORT);
    f.invalidator.detach();
    assert_eq!(flush.join().unwrap(), Ok(()));
    assert!(start.elapsed() < PATIENCE, "the flush was not woken");
}

/// The sender of the first mount is still in the kernel when the second mount
/// comes. It must not go on with what is meant for that one.
#[test]
fn an_invalidator_serves_one_mount_at_a_time() {
    let f = Fixture::new();
    let (asked, second) = mpsc::channel();
    let (_, results) = mpsc::channel();
    let kernel = Kernel { asked, results };
    f.invalidator.inode(A);
    f.next();
    let busy = f.invalidator.attach(Kernel {
        asked: kernel.asked.clone(),
        results: mpsc::channel().1,
    });
    assert_eq!(busy.unwrap_err().kind(), io::ErrorKind::ResourceBusy);

    f.invalidator.detach();
    f.invalidator.attach(kernel).unwrap();
    f.finish(Ok(()));
    for ino in 20..40 {
        f.invalidator.inode(InodeId::new(ino));
    }
    f.invalidator.flush(PATIENCE).unwrap();
    assert_eq!(second.try_iter().count(), 20);
    assert!(f.asked.try_recv().is_err());
}

/// The flush of one caller must not take away the failure of another, whose
/// own invalidation it was.
#[test]
fn a_refusal_during_the_flush_of_someone_else_still_fails_mine() {
    let f = Fixture::new();
    // Mine. I flush a little later.
    f.invalidator.inode(A);
    f.next();
    let theirs = {
        let waiting = f.invalidator.clone();
        std::thread::spawn(move || waiting.flush(PATIENCE).map_err(|e| e.errno()))
    };
    std::thread::sleep(3 * SHORT);
    f.finish(Err(VfsError::from_errno(libc::ENOMEM)));
    assert_eq!(theirs.join().unwrap(), Err(libc::ENOMEM));
    let mine = f.invalidator.flush(PATIENCE).map_err(|e| e.errno());
    assert_eq!(
        mine,
        Err(libc::ENOMEM),
        "the kernel still has my stale cache"
    );
}

/// Also if nobody flushed when it was refused, and something else was refused
/// or taken since.
#[test]
fn a_refusal_fails_one_flush_of_every_caller() {
    let f = Fixture::new();
    let callers = [(); 3].map(|()| f.invalidator.clone());
    let results = || {
        let results = callers.iter().map(|caller| caller.flush(PATIENCE));
        results
            .map(|result| result.map_err(|error| error.errno()))
            .collect::<Vec<_>>()
    };
    f.invalidator.inode(A);
    f.finish(Err(VfsError::from_errno(libc::ENOMEM)));
    assert_eq!(
        callers[0].flush(PATIENCE).unwrap_err().errno(),
        libc::ENOMEM
    );
    f.invalidator.inode(B);
    f.finish(Ok(()));
    assert_eq!(results(), [Ok(()), Err(libc::ENOMEM), Err(libc::ENOMEM)]);
    assert_eq!(results(), [Ok(()); 3]);
    f.invalidator.inode(A);
    f.finish(Err(VfsError::from_errno(libc::EIO)));
    assert_eq!(results(), [Err(libc::EIO); 3]);
    assert_eq!(results(), [Ok(()); 3]);
}

/// A flush that gave up has heard only of what was delivered by then.
#[test]
fn a_refusal_after_a_flush_gave_up_fails_the_next_one() {
    let f = Fixture::new();
    f.invalidator.inode(A);
    f.next();
    let late = f.invalidator.flush(SHORT).unwrap_err();
    assert_eq!(late.errno(), libc::ETIMEDOUT);
    f.finish(Err(VfsError::from_errno(libc::ENOMEM)));
    let error = f.invalidator.flush(PATIENCE).unwrap_err();
    assert_eq!(error.errno(), libc::ENOMEM);
    f.invalidator.flush(PATIENCE).unwrap();
}

/// The wait for the lookups comes before the inode, also if the inode was to be
/// told of already: a lookup may bring what is out of date since.
#[test]
fn an_inode_is_told_of_again_after_the_lookups_of_a_later_change() {
    let f = Fixture::new();
    // In the way, so that the rest is pending together.
    f.invalidator.inode(B);
    assert_eq!(f.next(), "inode 11");
    f.invalidator.inode(A);
    for _ in 0..2 {
        f.invalidator.lookups(InodeId::ROOT);
        f.invalidator.inode(A);
    }
    f.finish(Ok(()));
    assert_eq!(f.drain(), ["inode 10", "entry 1 /", "inode 10"]);
}

/// A length of 0 would mean all the rest to the kernel.
#[test]
fn a_part_of_a_file_is_told_as_that() {
    let fixture = Fixture::new();
    fixture.invalidator.data(A, 0, 1);
    fixture.invalidator.data(A, 4096, 10);
    fixture.invalidator.data(A, 4096, 10);
    fixture.invalidator.data(B, 7, 0);
    fixture.invalidator.data(B, u64::MAX, 1);
    fixture.invalidator.data(B, i64::MAX as u64, 1);
    let told = fixture.drain();
    let (whole, parts) = ("inode 11", ["data 10 0 1", "data 10 4096 10"]);
    assert_eq!(told, [parts[0], parts[1], whole]);
}

/// The kernel would wait for the answer with it, for example for the lock of a
/// directory in which a change has failed.
#[test]
fn what_a_request_records_is_sent_once_it_is_answered() {
    let f = Fixture::new();
    let serving = Serving::start();
    f.invalidator.entry(A, OsStr::new("name"));
    assert!(f.asked.recv_timeout(SHORT).is_err());
    let other = f.invalidator.clone();
    std::thread::scope(|scope| {
        let flushed = scope.spawn(|| other.flush(PATIENCE));
        std::thread::sleep(SHORT);
        assert!(!flushed.is_finished(), "it is recorded already");
        serving.answered();
        assert_eq!(f.next(), "entry 10 name");
        f.finish(Ok(()));
        flushed.join().unwrap().unwrap();
    });
    // The same thread serves the next request.
    f.invalidator.attributes(B);
    assert!(f.asked.recv_timeout(SHORT).is_err());
    drop(serving);
    assert_eq!(f.next(), "attributes 11");
    f.finish(Ok(()));
}

/// A request on a thread of its own that has recorded something. Its answer
/// goes out with [`Self::answer`].
struct Request {
    answer: mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl Request {
    fn recording(f: &Fixture, record: impl FnOnce(&Invalidator) + Send + 'static) -> Self {
        let invalidator = f.invalidator.clone();
        let (answer, answered) = mpsc::channel();
        let (recorded_tx, recorded) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let serving = Serving::start();
            record(&invalidator);
            recorded_tx.send(()).unwrap();
            // An error: the test has failed.
            let _ = answered.recv_timeout(PATIENCE);
            serving.answered();
        });
        recorded.recv_timeout(PATIENCE).unwrap();
        Self { answer, thread }
    }

    fn answer(self) {
        self.answer.send(()).unwrap();
        self.thread.join().unwrap();
    }
}

/// The kernel would wait for the second one with it.
#[test]
fn what_two_requests_record_is_sent_once_both_are_answered() {
    let f = Fixture::new();
    // In the way, so that the sender has not come to the rest.
    f.invalidator.inode(B);
    assert_eq!(f.next(), "inode 11");
    let first = Request::recording(&f, |it| it.entry(A, OsStr::new("name")));
    let second = Request::recording(&f, |it| it.entry(A, OsStr::new("name")));
    f.finish(Ok(()));
    first.answer();
    assert!(f.asked.recv_timeout(SHORT).is_err(), "one has no answer");
    second.answer();
    assert_eq!(f.drain(), ["entry 10 name"]);
}

/// Whoever is not a request has recorded it before.
#[test]
fn what_is_pending_waits_for_a_request_that_records_it_too() {
    let f = Fixture::new();
    f.invalidator.inode(B);
    assert_eq!(f.next(), "inode 11");
    f.invalidator.attributes(A);
    let request = Request::recording(&f, |it| {
        it.attributes(A);
        it.attributes(A);
    });
    f.finish(Ok(()));
    assert!(f.asked.recv_timeout(SHORT).is_err(), "it has no answer");
    request.answer();
    assert_eq!(f.drain(), ["attributes 10"]);
}

/// With a program that writes on several threads there may always be a request
/// without an answer. Each records the same, and a checkout waits for the
/// first.
#[test]
fn later_requests_do_not_hold_up_what_the_sender_has_come_to() {
    let f = Fixture::new();
    let mut last = Request::recording(&f, |it| it.attributes(A));
    for _ in 0..3 {
        // The sender waits for the answer to that one.
        let begun = Instant::now();
        while !f.invalidator.queue().known.is_empty() {
            assert!(begun.elapsed() < PATIENCE / 2, "a later request can join");
            std::thread::sleep(Duration::from_millis(1));
        }
        let next = Request::recording(&f, |it| it.attributes(A));
        last.answer();
        assert_eq!(f.next(), "attributes 10");
        f.finish(Ok(()));
        // What the next one has recorded is another one.
        assert!(f.asked.recv_timeout(SHORT).is_err(), "it has no answer");
        last = next;
    }
    last.answer();
    assert_eq!(f.drain(), ["attributes 10"]);
}

#[test]
fn after_the_end_nothing_is_sent_and_the_last_one_is_waited_for() {
    let f = Fixture::new();
    f.invalidator.inode(A);
    f.next();
    f.invalidator.inode(B);
    assert!(!f.invalidator.end(SHORT), "the kernel has not taken it");
    // It never comes, so nobody waits for it.
    let begun = Instant::now();
    let error = f.invalidator.flush(PATIENCE).unwrap_err();
    assert_eq!(error.errno(), libc::ETIMEDOUT);
    assert!(begun.elapsed() < PATIENCE);
    std::thread::scope(|scope| {
        let ended = scope.spawn(|| f.invalidator.end(PATIENCE));
        std::thread::sleep(SHORT);
        assert!(!ended.is_finished());
        f.finish(Ok(()));
        assert!(ended.join().unwrap());
    });
    assert!(f.asked.recv_timeout(SHORT).is_err());
}

#[test]
fn the_end_waits_for_the_last_one_also_when_the_session_is_over() {
    let f = Fixture::new();
    assert!(f.invalidator.end(Duration::ZERO), "there is none");
    let f = Fixture::new();
    f.invalidator.inode(A);
    f.next();
    f.invalidator.detach();
    assert!(!f.invalidator.end(SHORT));
    f.finish(Ok(()));
    assert!(f.invalidator.end(PATIENCE));
}
