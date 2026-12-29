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

//! Ownership of a spawned jjfsd: whoever holds the guard owns the process
//! and its mount, from the moment of the spawn.
//!
//! The guard exists so that nothing between the spawn and the end of a
//! scenario can leak a process or a mount, whatever panics: dropping it
//! kills and reaps a child that has not been reaped, and unmounts lazily
//! what is still mounted. That is cleanup for unwinding only. A stop that
//! goes as planned does not rely on it: it waits for the exit within a
//! timeout and checks the status and that the mount is gone, and a failure
//! there fails the scenario.

use std::io;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

use crate::observe::HELPER_LIMIT;
use crate::observe::output_within;
use crate::subject::mounted;
use crate::watch;

/// The spawned jjfsd, shared by its guard and the scenario's watchdog. Both
/// signal it only under the lock and only while it is not reaped.
pub struct Process {
    child: Child,
    /// Set once the child was reaped, so that no later call signals a pid
    /// that may belong to another process by now.
    status: Option<ExitStatus>,
}

impl Process {
    /// Never fails: a panic elsewhere must not keep the cleanup from running.
    pub fn lock(process: &Mutex<Self>) -> MutexGuard<'_, Self> {
        process.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// SIGKILL, unless the child has exited; whether it was sent. For the
    /// watchdog. Waits up to [`KILL_WAIT`] for the child to end, or the
    /// scenario might take it for one that still runs. The guard reaps a child
    /// that takes longer.
    pub fn kill_if_running(&mut self) -> bool {
        if self.status.is_none()
            && let Ok(status) = self.child.try_wait()
        {
            self.status = status;
        }
        if self.status.is_some() || self.child.kill().is_err() {
            return false;
        }
        let deadline = Instant::now() + KILL_WAIT;
        while self.status.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
            self.status = self.child.try_wait().ok().flatten();
        }
        true
    }
}

/// How long the watchdog waits for a jjfsd that it killed.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// How long a killed child may take to end before the guard leaves it.
const REAP_LIMIT: Duration = Duration::from_secs(30);

/// Ends `process` with `kill`, unless it has ended, and reaps it within
/// `limit`. The lock is free between the polls, so that the watchdog can get
/// it meanwhile. `None` when the child did not end: the kill failed, or it is
/// blocked in a request that is never answered.
fn kill_and_reap(
    process: &Mutex<Process>,
    kill: impl FnOnce(&mut Child) -> io::Result<()>,
    limit: Duration,
) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    let mut kill = Some(kill);
    loop {
        {
            let mut process = Process::lock(process);
            if process.status.is_none() {
                process.status = process.child.try_wait().ok().flatten();
            }
            if process.status.is_some() {
                return process.status;
            }
            if let Some(kill) = kill.take() {
                // A failed kill shows as a child that does not end.
                let _ = kill(&mut process.child);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub struct ChildGuard {
    process: Arc<Mutex<Process>>,
    mount: PathBuf,
}

impl ChildGuard {
    /// Takes ownership of `child`, which serves (or will serve) `mount`, and
    /// puts it under the scenario's watchdog.
    pub fn new(child: Child, mount: &Path) -> Self {
        let process = Arc::new(Mutex::new(Process {
            child,
            status: None,
        }));
        watch::adopt(&process);
        Self {
            process,
            mount: mount.to_owned(),
        }
    }

    /// The exit status if the child has exited (reaping it), else `None`. A
    /// failed poll fails the scenario: for checked uses only, never cleanup.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        let mut process = Process::lock(&self.process);
        if process.status.is_none() {
            process.status = process.child.try_wait().expect("poll jjfsd");
        }
        process.status
    }

    /// Sends SIGTERM. A child that has exited already is a failure of the
    /// scenario, not something to signal.
    pub fn terminate(&mut self) {
        if let Some(status) = self.exited() {
            panic!("jjfsd exited by itself before it was asked to stop: {status}");
        }
        self.signal(rustix::process::Signal::TERM);
    }

    /// Stops the child with SIGSTOP and waits until every thread of it has
    /// stopped. The signal alone is not enough: until a thread runs into it,
    /// it goes on serving requests.
    pub fn freeze(&self) {
        const LIMIT: Duration = Duration::from_secs(60);
        let process = Process::lock(&self.process);
        assert!(process.status.is_none(), "the child has ended");
        let pid = rustix::process::Pid::from_child(&process.child);
        rustix::process::kill_process(pid, rustix::process::Signal::STOP).expect("SIGSTOP");
        let tasks = format!("/proc/{}/task", process.child.id());
        // The state follows the name, which is in parentheses. A thread that
        // has ended serves nothing either.
        let is_stopped = |stat: String| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, state)| state.starts_with(['T', 't', 'Z', 'X']))
        };
        let deadline = Instant::now() + LIMIT;
        loop {
            let running = std::fs::read_dir(&tasks)
                .expect("the child's threads")
                .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("stat")).ok())
                .any(|stat| !is_stopped(stat));
            if !running {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the child did not stop within {LIMIT:?} of SIGSTOP"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Sends `signal` to a child that has not been reaped, so its pid is
    /// still its own. A failed kill is ignored: the scenario then sees that
    /// the signal did nothing.
    pub fn signal(&self, signal: rustix::process::Signal) {
        let process = Process::lock(&self.process);
        if process.status.is_none() {
            let pid = rustix::process::Pid::from_child(&process.child);
            let _ = rustix::process::kill_process(pid, signal);
        }
    }

    /// Sets the soft limit of the child's open files to 0, or back to the hard
    /// one.
    pub fn limit_open_files(&self, limit: bool) {
        use rustix::process::Resource;
        use rustix::process::Rlimit;

        let process = Process::lock(&self.process);
        assert!(process.status.is_none(), "the child has ended");
        let pid = Some(rustix::process::Pid::from_child(&process.child));
        // jjfsd inherited the hard limit of this process and does not change
        // it; it raises the soft one to it at the start.
        let hard = rustix::process::getrlimit(Resource::Nofile).maximum;
        let new = Rlimit {
            current: if limit { Some(0) } else { hard },
            maximum: hard,
        };
        rustix::process::prlimit(pid, Resource::Nofile, new).expect("prlimit of jjfsd");
    }

    /// Waits up to `timeout` for the child to exit; `None` when it did not.
    pub fn wait_within(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.exited() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// SIGKILL and reap, then unmount lazily what is left mounted. Returns the
    /// status the child had (its own, when it had exited already). A failure
    /// to poll or reap fails the scenario; cleanup that must not panic (a
    /// panic is unwinding) is [`ChildGuard::kill_quietly`].
    pub fn kill(&mut self) -> ExitStatus {
        let status = self
            .exited()
            .or_else(|| kill_and_reap(&self.process, Child::kill, REAP_LIMIT));
        self.unmount();
        status.unwrap_or_else(|| {
            crate::harness::red(format_args!(
                "jjfsd did not end within {REAP_LIMIT:?} of SIGKILL"
            ))
        })
    }

    /// [`ChildGuard::kill`] for cleanup: reports nothing and cannot panic, so
    /// that it is safe while a panic unwinds (a second panic there aborts the
    /// whole test binary and leaks every other scenario's jjfsd and mount).
    fn kill_quietly(&mut self) {
        if kill_and_reap(&self.process, Child::kill, REAP_LIMIT).is_none() {
            eprintln!("jjfsd did not end within {REAP_LIMIT:?} of SIGKILL; left behind");
        }
        self.unmount();
    }

    /// Waits up to `timeout` for the mount to be gone: jjfsd unmounts before
    /// it exits, but the kernel's bookkeeping may lag a moment.
    pub fn wait_unmounted(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while mounted(&self.mount).expect("read /proc/self/mountinfo") {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// Lazily unmounts the mount if it is still there. Never panics: a mount
    /// table that cannot be read counts as "mounted", and a missing or failing
    /// `fusermount` is ignored (the mount is then left, which is all that can
    /// be done).
    pub fn unmount(&self) {
        if mounted(&self.mount).unwrap_or(true)
            && let Some(fusermount) = crate::harness::fusermount()
        {
            let mut command = Command::new(fusermount);
            command.arg("-uz").arg(&self.mount);
            match output_within(&mut command, HELPER_LIMIT) {
                Ok((status, _)) if status.success() => {}
                Ok((_, said)) => eprintln!("{fusermount} -uz: {said}"),
                Err(error) => eprintln!("{fusermount} -uz: {error}"),
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // Reached after a normal stop with nothing left to do; otherwise a
        // panic is unwinding, or a scenario ended without stopping jjfsd, and
        // neither may leave a process or a mount behind. It must not panic
        // itself: that would abort the test binary during an unwind.
        self.kill_quietly();
    }
}

/// A description of an exit status for failure messages.
pub fn describe(status: ExitStatus) -> String {
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit status {code}"),
        (None, Some(signal)) => format!("killed by signal {signal}"),
        (None, None) => status.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::process::Stdio;

    use super::*;

    fn sleeper() -> Child {
        Command::new("sleep")
            .arg("1000")
            .stdin(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn alive(pid: u32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    /// Dropping the guard, as a panic between the spawn and the end of the
    /// start does, kills and reaps the child.
    #[test]
    fn drop_kills_and_reaps() {
        let child = sleeper();
        let pid = child.id();
        let guard = ChildGuard::new(child, Path::new("/nonexistent/mount"));
        assert!(alive(pid));
        drop(guard);
        assert!(!alive(pid), "the child was left behind (or not reaped)");
    }

    /// What the watchdog killed counts as ended at once: whoever cleans up
    /// would ask it to stop otherwise, and wait for it to unmount.
    #[test]
    fn a_child_that_the_watchdog_killed_has_ended() {
        for _ in 0..20 {
            let mut guard = ChildGuard::new(sleeper(), Path::new("/nonexistent/mount"));
            assert!(Process::lock(&guard.process).kill_if_running());
            let status = guard.exited().expect("the child still counts as running");
            assert_eq!(status.signal(), Some(libc::SIGKILL));
        }
    }

    /// A child that does not exit is reported as such within the timeout,
    /// and `kill` still ends it.
    #[test]
    fn a_child_that_does_not_exit_times_out() {
        let child = sleeper();
        let pid = child.id();
        let mut guard = ChildGuard::new(child, Path::new("/nonexistent/mount"));
        let started = Instant::now();
        assert!(guard.wait_within(Duration::from_millis(300)).is_none());
        assert!(started.elapsed() >= Duration::from_millis(300));
        let status = guard.kill();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(!alive(pid));
    }

    /// A kill that has no effect ends at its limit, and meanwhile the
    /// watchdog can still kill the process.
    #[test]
    fn a_kill_without_effect_gives_up_and_frees_the_lock() {
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let guard = ChildGuard::new(child, Path::new("/nonexistent/mount"));
        let none = |_: &mut Child| Ok(());
        let status = kill_and_reap(&guard.process, none, Duration::from_millis(300));
        assert_eq!(status, None, "waited past its limit");

        let (begun, has_begun) = std::sync::mpsc::channel();
        let process = guard.process.clone();
        let reaper = std::thread::spawn(move || {
            let none = move |_: &mut Child| {
                begun.send(()).unwrap();
                Ok(())
            };
            kill_and_reap(&process, none, Duration::from_secs(20))
        });
        has_begun.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(
            Process::lock(&guard.process).kill_if_running(),
            "the process was not free to kill"
        );
        let status = reaper.join().unwrap().expect("reaped after the kill");
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }

    /// SIGTERM that ends the child is seen as its exit, with the signal.
    #[test]
    fn terminate_is_observed_as_an_exit() {
        let mut guard = ChildGuard::new(sleeper(), Path::new("/nonexistent/mount"));
        guard.terminate();
        let status = guard
            .wait_within(Duration::from_secs(10))
            .expect("sleep ends on SIGTERM");
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }

    /// An unexpected exit is a failure when the scenario then signals the
    /// child, instead of a signal to a reaped pid.
    #[test]
    #[should_panic(expected = "exited by itself")]
    fn signalling_an_exited_child_fails() {
        let child = Command::new("true").spawn().unwrap();
        let mut guard = ChildGuard::new(child, Path::new("/nonexistent/mount"));
        assert!(guard.wait_within(Duration::from_secs(10)).is_some());
        guard.terminate();
    }
}
