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

//! The threads that answers wait on.

use std::io;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use super::Waiters;
use super::start_thread;

const PATIENCE: Duration = Duration::from_secs(20);

impl Waiters {
    fn submit(&self, job: impl FnOnce() + Send + 'static, cancel: Option<super::Cancel>) {
        self.submit_for(None, job, cancel);
    }
}

fn waiters(limit: usize) -> Waiters {
    Waiters::new(NonZeroUsize::new(limit).unwrap())
}

/// Counts when it is dropped, as a reply answers then.
struct Dropped(Arc<AtomicUsize>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn no_more_than_the_limit_run_and_the_rest_follow_in_order() {
    let waiters = waiters(2);
    let (started_tx, started) = mpsc::channel();
    let mut gates = Vec::new();
    for job in 0..5 {
        let (gate, held) = mpsc::channel::<()>();
        gates.push(gate);
        let started = started_tx.clone();
        waiters.submit(
            move || {
                started.send(job).unwrap();
                let _ = held.recv_timeout(PATIENCE);
            },
            None,
        );
    }
    let mut first = [(); 2].map(|()| started.recv_timeout(PATIENCE).unwrap());
    first.sort();
    assert_eq!(first, [0, 1]);
    // Both threads are taken, so nothing else can start.
    assert!(started.recv_timeout(Duration::from_millis(100)).is_err());
    let mut gates = gates.into_iter();
    for next in 2..5 {
        drop(gates.next());
        assert_eq!(started.recv_timeout(PATIENCE), Ok(next));
    }
    assert_eq!(waiters.0.queue().threads, 2);
}

#[test]
fn a_free_thread_is_used_again() {
    let waiters = waiters(8);
    for _ in 0..20 {
        let (done, finished) = mpsc::channel();
        waiters.submit(move || done.send(()).unwrap(), None);
        finished.recv_timeout(PATIENCE).unwrap();
        let deadline = Instant::now() + PATIENCE;
        while waiters.0.queue().idle == 0 {
            assert!(Instant::now() < deadline, "the thread is not free again");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    assert_eq!(waiters.0.queue().threads, 1);
}

#[test]
fn a_job_that_panics_does_not_take_its_thread_with_it() {
    let waiters = waiters(1);
    let dropped = Arc::new(AtomicUsize::new(0));
    let reply = Dropped(dropped.clone());
    waiters.submit(
        move || {
            let _reply = reply;
            panic!("expected by the test");
        },
        None,
    );
    let (done, finished) = mpsc::channel();
    waiters.submit(move || done.send(()).unwrap(), None);
    finished.recv_timeout(PATIENCE).unwrap();
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

#[test]
fn closing_drops_what_has_not_started_and_leaves_the_rest() {
    let waiters = waiters(1);
    let dropped = Arc::new(AtomicUsize::new(0));
    let (started_tx, started) = mpsc::channel();
    let (gate, held) = mpsc::channel::<()>();
    let (done, finished) = mpsc::channel();
    waiters.submit(
        move || {
            started_tx.send(()).unwrap();
            let _ = held.recv_timeout(PATIENCE);
            done.send(()).unwrap();
        },
        None,
    );
    started.recv_timeout(PATIENCE).unwrap();
    for _ in 0..3 {
        let reply = Dropped(dropped.clone());
        waiters.submit(
            move || {
                let _reply = reply;
                panic!("must not run");
            },
            None,
        );
    }
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    waiters.close();
    assert_eq!(dropped.load(Ordering::SeqCst), 3);
    let late = Dropped(dropped.clone());
    waiters.submit(
        move || {
            let _late = late;
            panic!("must not run");
        },
        None,
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 4);
    drop(gate);
    finished.recv_timeout(PATIENCE).unwrap();
}

/// A program waits for the answer, so it must not stay in the queue for good.
#[test]
fn a_job_that_gets_no_thread_is_dropped_and_the_next_one_tries_again() {
    static STARTS: AtomicUsize = AtomicUsize::new(0);
    let waiters = Waiters::with(NonZeroUsize::MIN, |work| {
        if STARTS.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(io::Error::from_raw_os_error(libc::EAGAIN));
        }
        start_thread(work)
    });
    let dropped = Arc::new(AtomicUsize::new(0));
    let reply = Dropped(dropped.clone());
    waiters.submit(
        move || {
            let _reply = reply;
            panic!("must not run");
        },
        None,
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    let (done, finished) = mpsc::channel();
    waiters.submit(move || done.send(()).unwrap(), None);
    finished.recv_timeout(PATIENCE).unwrap();
}

#[test]
fn closing_cancels_what_runs_and_only_that() {
    let waiters = waiters(3);
    let (told_tx, told) = mpsc::channel();
    let tell = |what: &'static str| {
        let told = told_tx.clone();
        move || told.send(what).unwrap()
    };
    let cancel = |what| Some(Box::new(tell(what)) as super::Cancel);

    waiters.submit(tell("done"), cancel("the one that is done"));
    assert_eq!(told.recv_timeout(PATIENCE), Ok("done"));
    // The thread forgets the cancel after the job, and then it is free.
    let deadline = Instant::now() + PATIENCE;
    while waiters.0.queue().idle == 0 {
        assert!(Instant::now() < deadline, "the thread is not free again");
        std::thread::yield_now();
    }

    let mut gates = Vec::new();
    for name in ["first", "panics", "third"] {
        let (gate, held) = mpsc::channel::<()>();
        gates.push(gate);
        let started = tell("started");
        let on_cancel: super::Cancel = match name {
            "panics" => Box::new(|| panic!("expected by the test")),
            _ => Box::new(tell(name)),
        };
        waiters.submit(
            move || {
                started();
                let _ = held.recv_timeout(PATIENCE);
            },
            Some(on_cancel),
        );
        assert_eq!(told.recv_timeout(PATIENCE), Ok("started"));
    }
    waiters.submit(tell("must not run"), cancel("the one that waits"));
    assert!(told.try_recv().is_err());

    waiters.close();
    let mut cancelled: Vec<_> = told.try_iter().collect();
    cancelled.sort_unstable();
    assert_eq!(cancelled, ["first", "third"]);
    waiters.close();
    drop(gates);
    drop(waiters);
    drop(told_tx);
    assert!(told.recv_timeout(PATIENCE).is_err());
}

/// The cancel of one kind can end a job of another, whose next one must not
/// start then.
#[test]
fn closing_all_starts_nothing_of_the_others() {
    let (one, other) = (waiters(1), waiters(1));
    let (started_tx, started) = mpsc::channel();
    let (end_other, other_held) = mpsc::channel::<()>();
    let (next_tx, next) = mpsc::channel();
    let tell = started_tx.clone();
    other.submit(
        move || {
            tell.send(()).unwrap();
            let _ = other_held.recv_timeout(PATIENCE);
        },
        None,
    );
    other.submit(move || next_tx.send(()).unwrap(), None);
    let (end_one, one_held) = mpsc::channel::<()>();
    let (seen_tx, seen) = mpsc::channel();
    one.submit(
        move || {
            started_tx.send(()).unwrap();
            let _ = one_held.recv_timeout(PATIENCE);
        },
        Some(Box::new(move || {
            end_other.send(()).unwrap();
            // Fails at once if the job was dropped.
            seen_tx.send(next.recv_timeout(PATIENCE).is_ok()).unwrap();
        })),
    );
    for _ in 0..2 {
        started.recv_timeout(PATIENCE).unwrap();
    }
    Waiters::close_all([&one, &other]);
    assert!(
        !seen.recv_timeout(PATIENCE).unwrap(),
        "the next one started"
    );
    drop(end_one);
}

#[test]
fn only_the_jobs_of_those_who_are_gone_end() {
    let waiters = waiters(3);
    let dropped = Arc::new(AtomicUsize::new(0));
    let (told_tx, told) = mpsc::channel();
    let mut gates = Vec::new();
    let mut submit = |what: &'static str, asker| {
        let (gate, held) = mpsc::channel::<()>();
        gates.push(gate);
        let (started, cancelled) = (told_tx.clone(), told_tx.clone());
        let reply = Dropped(dropped.clone());
        waiters.submit_for(
            asker,
            move || {
                let _reply = reply;
                started.send("started").unwrap();
                let _ = held.recv_timeout(PATIENCE);
            },
            Some(Box::new(move || cancelled.send(what).unwrap())),
        );
    };
    for (what, asker) in [("gone", Some(1)), ("alive", Some(2)), ("nobody", None)] {
        submit(what, asker);
        assert_eq!(told.recv_timeout(PATIENCE), Ok("started"));
    }
    // These wait for a thread.
    for asker in [Some(1), Some(2), None, Some(1)] {
        submit("must not be cancelled", asker);
    }
    waiters.end_waits(|asker| asker == 1);
    assert_eq!(told.try_iter().collect::<Vec<_>>(), ["gone"]);
    assert_eq!(dropped.load(Ordering::SeqCst), 2);
    // Each is told once.
    waiters.end_waits(|asker| asker == 1);
    assert!(told.try_recv().is_err());
    assert_eq!(waiters.0.queue().waiting.len(), 2);
}
