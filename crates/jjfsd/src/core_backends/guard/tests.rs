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

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use super::*;

/// Far longer than anything here takes.
const SOON: Duration = Duration::from_secs(20);

/// Waits until so many wait for a shared guard and for the exclusive one.
fn until(guard: &WorkspaceGuard, waiting: (usize, usize)) {
    let start = Instant::now();
    while guard.waiting() != waiting {
        assert!(start.elapsed() < SOON, "{:?} wait", guard.waiting());
        thread::sleep(Duration::from_millis(1));
    }
}

/// Takes a guard on a thread of its own, says so, and holds it until told.
struct Holder {
    has_it: mpsc::Receiver<()>,
    let_go: mpsc::Sender<()>,
    thread: thread::JoinHandle<()>,
}

impl Holder {
    fn start(guard: &Arc<WorkspaceGuard>, exclusive: bool) -> Self {
        let (says, has_it) = mpsc::channel();
        let (let_go, told) = mpsc::channel();
        let guard = Arc::clone(guard);
        let hold = move || {
            says.send(()).unwrap();
            told.recv_timeout(SOON).unwrap();
        };
        let thread = thread::spawn(move || {
            if exclusive {
                let _guard = guard.exclusive();
                hold();
            } else {
                let _guard = guard.shared();
                hold();
            }
        });
        Self {
            has_it,
            let_go,
            thread,
        }
    }

    fn wait_for(&self) {
        self.has_it.recv_timeout(SOON).unwrap();
    }

    fn has_it(&self) -> bool {
        self.has_it.try_recv().is_ok()
    }

    fn end(self) {
        self.let_go.send(()).unwrap();
        self.thread.join().unwrap();
    }
}

#[test]
fn shared_guards_are_shared_and_the_exclusive_one_is_not() {
    let guard = Arc::default();
    let readers = [
        Holder::start(&guard, false),
        Holder::start(&guard, false),
        Holder::start(&guard, false),
    ];
    readers.iter().for_each(Holder::wait_for);
    let writer = Holder::start(&guard, true);
    until(&guard, (0, 1));
    let [one, two, three] = readers;
    one.end();
    two.end();
    assert!(!writer.has_it());
    three.end();
    writer.wait_for();
    let (reader, other) = (Holder::start(&guard, false), Holder::start(&guard, true));
    until(&guard, (1, 1));
    assert!(!reader.has_it() && !other.has_it());
    writer.end();
    reader.wait_for();
    reader.end();
    other.wait_for();
    other.end();
    until(&guard, (0, 0));
}

/// Without this, requests that overlap would keep a checkout waiting forever.
#[test]
fn a_new_reader_queues_behind_a_waiting_writer() {
    let guard = Arc::default();
    let first = Holder::start(&guard, false);
    first.wait_for();
    let writer = Holder::start(&guard, true);
    until(&guard, (0, 1));
    let second = Holder::start(&guard, false);
    until(&guard, (1, 1));
    first.end();
    writer.wait_for();
    assert!(!second.has_it());
    writer.end();
    second.wait_for();
    second.end();
}

/// Without this, a stream of name changes would keep a lookup waiting forever.
#[test]
fn readers_that_were_passed_over_go_before_the_next_writer() {
    let guard = Arc::default();
    let first = Holder::start(&guard, true);
    first.wait_for();
    let second = Holder::start(&guard, true);
    until(&guard, (0, 1));
    let readers = [Holder::start(&guard, false), Holder::start(&guard, false)];
    until(&guard, (2, 1));
    first.end();
    readers.iter().for_each(Holder::wait_for);
    assert!(!second.has_it());
    // Who comes now was not passed over.
    let late = Holder::start(&guard, false);
    until(&guard, (1, 1));
    for reader in readers {
        reader.end();
    }
    second.wait_for();
    assert!(!late.has_it());
    second.end();
    late.wait_for();
    late.end();
}

/// The same if the next writer comes before any of them has woken up.
#[test]
fn a_writer_that_comes_back_at_once_waits_for_the_reader_too() {
    let guard = Arc::<WorkspaceGuard>::default();
    let mut writer = guard.exclusive();
    for _ in 0..50 {
        let had_it = Arc::new(AtomicBool::new(false));
        let reader = {
            let (guard, had_it) = (Arc::clone(&guard), Arc::clone(&had_it));
            thread::spawn(move || {
                let _guard = guard.shared();
                had_it.store(true, Ordering::SeqCst);
            })
        };
        until(&guard, (1, 0));
        drop(writer);
        writer = guard.exclusive();
        assert!(had_it.load(Ordering::SeqCst));
        reader.join().unwrap();
    }
}

#[test]
fn a_panic_lets_the_guard_go() {
    let guard = Arc::<WorkspaceGuard>::default();
    for exclusive in [false, true] {
        let guard = Arc::clone(&guard);
        let panicked = thread::spawn(move || {
            let _guards = if exclusive {
                (None, Some(guard.exclusive()))
            } else {
                (Some(guard.shared()), None)
            };
            panic!("expected by the test");
        });
        panicked.join().unwrap_err();
    }
    drop(guard.exclusive());
    drop(guard.shared());
}

/// Each writer finds a number that no reader and no other writer changes.
#[test]
fn many_threads_never_meet_a_writer() {
    let guard = Arc::<WorkspaceGuard>::default();
    let shared = Arc::new((Mutex::new(0_u32), Mutex::new(0_u32)));
    let threads: Vec<_> = (0..8)
        .map(|thread| {
            let (guard, shared) = (Arc::clone(&guard), Arc::clone(&shared));
            thread::spawn(move || {
                for round in 0..500 {
                    if (thread + round) % 4 == 0 {
                        let _guard = guard.exclusive();
                        *shared.0.lock().unwrap() += 1;
                        thread::yield_now();
                        *shared.1.lock().unwrap() += 1;
                    } else {
                        let _guard = guard.shared();
                        let one = *shared.0.lock().unwrap();
                        thread::yield_now();
                        assert_eq!(one, *shared.1.lock().unwrap());
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(*shared.0.lock().unwrap(), 1000);
    assert_eq!(guard.waiting(), (0, 0));
}
