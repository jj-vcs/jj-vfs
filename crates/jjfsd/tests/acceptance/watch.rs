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

//! The watchdog of a scenario.
//!
//! A jjfsd that stops answering blocks the calls on its mount in the kernel,
//! where no timeout of the scenario reaches them. [`watched`] runs a scenario
//! with a thread that waits for a deadline and then kills the jjfsd processes
//! that this scenario started, and no other: the kernel ends the connection,
//! the blocked calls return `ENOTCONN`, and the scenario unwinds. It fails
//! then, whatever its own checks say.

use std::cell::RefCell;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use crate::guard::Process;

thread_local! {
    /// The watch of the scenario that runs on this thread.
    static CURRENT: RefCell<Option<Arc<Watch>>> = const { RefCell::new(None) };
}

struct Watch {
    limit: Duration,
    state: Mutex<State>,
    /// Told when the scenario has ended.
    changed: Condvar,
}

struct State {
    deadline: Instant,
    children: Vec<Weak<Mutex<Process>>>,
    /// How many jjfsd each expired deadline killed.
    expired: Vec<usize>,
    ended: bool,
}

impl State {
    /// Kills if the deadline has passed, and starts the next one. The scenario
    /// asks too, not only the watchdog: it may end, or go on, before the
    /// watchdog wakes.
    fn expire(&mut self, limit: Duration) {
        if Instant::now() < self.deadline {
            return;
        }
        let killed = (self.children.iter())
            .filter_map(Weak::upgrade)
            .filter(|child| Process::lock(child).kill_if_running())
            .count();
        self.expired.push(killed);
        self.deadline = Instant::now() + limit;
    }
}

impl Watch {
    /// Never fails: the watch works on while a scenario unwinds.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Kills at each deadline, until the scenario has ended. A scenario that
    /// goes on after a kill (it may start jjfsd again) gets another `limit`.
    fn keep(&self) {
        let mut state = self.state();
        while !state.ended {
            state.expire(self.limit);
            let left = state.deadline.saturating_duration_since(Instant::now());
            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

/// The watchdog of what runs on this thread, until it ends or is dropped.
#[must_use]
pub struct Watched {
    watch: Arc<Watch>,
    keeper: Option<JoinHandle<()>>,
    outer: Option<Arc<Watch>>,
}

impl Watched {
    fn start(limit: Duration) -> Self {
        let watch = Arc::new(Watch {
            limit,
            state: Mutex::new(State {
                deadline: Instant::now() + limit,
                children: Vec::new(),
                expired: Vec::new(),
                ended: false,
            }),
            changed: Condvar::new(),
        });
        let keeper = std::thread::spawn({
            let watch = watch.clone();
            move || watch.keep()
        });
        let outer = CURRENT.replace(Some(watch.clone()));
        Self {
            watch,
            keeper: Some(keeper),
            outer,
        }
    }

    /// Ends the watch, once. Returns what the watchdog did if it expired.
    fn end(&mut self) -> Option<String> {
        let keeper = self.keeper.take()?;
        CURRENT.set(self.outer.take());
        {
            let mut state = self.watch.state();
            state.expire(self.watch.limit);
            state.ended = true;
        }
        self.watch.changed.notify_all();
        keeper.join().expect("the watchdog does not panic");
        let expired = self.watch.state().expired.clone();
        let limit = self.watch.limit;
        (!expired.is_empty()).then(|| {
            format!(
                "the watchdog expired after {limit:?} without progress and killed {expired:?} \
                 jjfsd"
            )
        })
    }
}

impl Drop for Watched {
    fn drop(&mut self) {
        let Some(said) = self.end() else {
            return;
        };
        if std::thread::panicking() {
            eprintln!("{said}");
        } else {
            crate::harness::red(said);
        }
    }
}

/// Puts the rest of a test that is not a scenario under a watchdog, which
/// fails it if it expired: keep the value until the test ends.
pub fn for_self_test(limit: Duration) -> Watched {
    Watched::start(limit)
}

/// Runs `body` with a watchdog that expires after `limit`. Returns how `body`
/// ended, and what the watchdog did if it expired: the caller has to fail
/// then, also when `body` returned.
pub fn watched<T>(
    limit: Duration,
    body: impl FnOnce() -> T,
) -> (std::thread::Result<T>, Option<String>) {
    let mut watch = Watched::start(limit);
    let result = std::panic::catch_unwind(AssertUnwindSafe(body));
    (result, watch.end())
}

/// Puts a jjfsd under the watch of the scenario that runs on this thread, if
/// there is one.
pub fn adopt(child: &Arc<Mutex<Process>>) {
    CURRENT.with_borrow(|current| {
        if let Some(watch) = current {
            watch.state().children.push(Arc::downgrade(child));
        }
    });
}

/// Starts the time of the current watch again: for a run of many steps, whose
/// length is not known.
pub fn progress() {
    CURRENT.with_borrow(|current| {
        if let Some(watch) = current {
            let mut state = watch.state();
            state.expire(watch.limit);
            state.deadline = Instant::now() + watch.limit;
        }
    });
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::binary::Binary;
    use crate::fixture::workspace_tree;
    use crate::guard::ChildGuard;
    use crate::harness;
    use crate::observe;
    use crate::subject::StartOptions;
    use crate::subject::Subject;

    /// A call blocked on a frozen jjfsd returns once the watchdog has killed
    /// that jjfsd; a jjfsd that another scenario started serves on.
    #[test]
    fn a_frozen_jjfsd_is_killed_and_no_other() {
        if !harness::prerequisites("watchdog self test", harness::MOUNT) {
            return;
        }
        let start = || {
            let options = StartOptions::default();
            Subject::start_binary(Binary::for_self_tests(), &workspace_tree(), &options)
        };
        let other = start();
        let (result, said) = watched(Duration::from_secs(120), || {
            let mut subject = start();
            subject.freeze();
            // From here on the time is short: the start above may be slow.
            CURRENT.with_borrow(|current| {
                let watch = current.as_ref().expect("a watch");
                watch.state().deadline = Instant::now() + Duration::from_secs(1);
                watch.changed.notify_all();
            });
            let path = subject.join("src/new.txt");
            let blocked = observe::within(
                Duration::from_secs(30),
                "a call on a frozen jjfsd that the watchdog kills",
                move || observe::errno(fs::write(path, "x")),
            );
            assert!(
                matches!(blocked, Some(libc::ENOTCONN | libc::ECONNABORTED)),
                "the blocked call returned {blocked:?}"
            );
            // The scenario unwinds, as one does whose call failed.
            panic!("unwinds");
        });
        let payload = result.expect_err("the body panicked");
        assert_eq!(harness::panic_message(&*payload), "unwinds");
        let said = said.expect("the watchdog says that it expired");
        assert!(said.contains("killed [1] jjfsd"), "{said}");
        assert_eq!(fs::read(other.join("a.txt")).unwrap(), b"alpha");
    }

    #[test]
    fn a_body_that_ends_in_time_is_left_alone() {
        let (result, said) = watched(Duration::from_secs(60), || 7);
        assert_eq!(result.unwrap(), 7);
        assert_eq!(said, None);
    }

    #[test]
    #[should_panic(expected = "RED: the watchdog expired")]
    fn a_self_test_is_watched_until_it_ends() {
        let _watch = for_self_test(Duration::from_millis(200));
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut guard = ChildGuard::new(child, std::path::Path::new("/nonexistent/mount"));
        let status = guard.wait_within(Duration::from_secs(20));
        assert!(status.is_some(), "the watchdog did not kill it");
    }

    #[test]
    fn progress_starts_the_time_again() {
        let (_, said) = watched(Duration::from_secs(5), || {
            for _ in 0..4 {
                std::thread::sleep(Duration::from_millis(1500));
                progress();
            }
        });
        assert_eq!(said, None);
    }

    /// A watch whose time is over, and whose keeper wakes only when the
    /// returned sender says so.
    fn expired() -> (Watched, std::sync::mpsc::Sender<()>) {
        let (release, blocked) = std::sync::mpsc::channel();
        let watch = Arc::new(Watch {
            limit: Duration::from_secs(60),
            state: Mutex::new(State {
                deadline: Instant::now(),
                children: Vec::new(),
                expired: Vec::new(),
                ended: false,
            }),
            changed: Condvar::new(),
        });
        let keeper = std::thread::spawn({
            let watch = watch.clone();
            move || {
                let _ = blocked.recv();
                watch.keep();
            }
        });
        let outer = CURRENT.replace(Some(watch.clone()));
        let watched = Watched {
            watch,
            keeper: Some(keeper),
            outer,
        };
        (watched, release)
    }

    #[test]
    fn an_end_after_the_deadline_is_an_expiry_also_before_the_keeper_wakes() {
        let (mut watched, release) = expired();
        let watch = watched.watch.clone();
        let wakes = std::thread::spawn(move || {
            while !watch.state().ended {
                std::thread::yield_now();
            }
            release.send(()).unwrap();
        });
        let said = watched.end();
        wakes.join().unwrap();
        assert!(said.is_some(), "the end hid that the time was over");
    }

    #[test]
    fn progress_after_the_deadline_is_an_expiry_also_before_the_keeper_wakes() {
        let (mut watched, release) = expired();
        progress();
        release.send(()).unwrap();
        assert!(
            watched.end().is_some(),
            "progress hid that the time was over"
        );
    }
}
