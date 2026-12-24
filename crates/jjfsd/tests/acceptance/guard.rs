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

use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::time::Duration;
use std::time::Instant;

use crate::subject::mounted;

pub struct ChildGuard {
    child: Child,
    mount: PathBuf,
    /// Set once the child was reaped, so that no later call signals a pid
    /// that may belong to another process by now.
    status: Option<ExitStatus>,
}

impl ChildGuard {
    /// Takes ownership of `child`, which serves (or will serve) `mount`.
    pub fn new(child: Child, mount: &Path) -> Self {
        Self {
            child,
            mount: mount.to_owned(),
            status: None,
        }
    }

    /// The exit status if the child has exited (reaping it), else `None`. A
    /// failed poll fails the scenario: for checked uses only, never cleanup.
    pub fn exited(&mut self) -> Option<ExitStatus> {
        if self.status.is_none() {
            self.status = self.child.try_wait().expect("poll jjfsd");
        }
        self.status
    }

    /// Sends SIGTERM. A child that has exited already is a failure of the
    /// scenario, not something to signal.
    pub fn terminate(&mut self) {
        if let Some(status) = self.exited() {
            panic!("jjfsd exited by itself before it was asked to stop: {status}");
        }
        // The child was not reaped, so its pid is still its own. A failed
        // kill is ignored, as before: the scenario then sees that jjfsd did
        // not stop.
        let _ = rustix::process::kill_process(
            rustix::process::Pid::from_child(&self.child),
            rustix::process::Signal::TERM,
        );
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
        if self.exited().is_none() {
            let _ = self.child.kill();
            self.status = Some(self.child.wait().expect("reap jjfsd"));
        }
        self.unmount();
        self.status.expect("reaped above")
    }

    /// [`ChildGuard::kill`] for cleanup: reports nothing and cannot panic, so
    /// that it is safe while a panic unwinds (a second panic there aborts the
    /// whole test binary and leaks every other scenario's jjfsd and mount).
    fn kill_quietly(&mut self) {
        if self.status.is_none() {
            match self.child.try_wait() {
                Ok(Some(status)) => self.status = Some(status),
                // Still running, or not pollable: kill it and reap it, as
                // far as that works.
                Ok(None) | Err(_) => {
                    let _ = self.child.kill();
                    self.status = self.child.wait().ok();
                }
            }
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
            let _ = Command::new(fusermount)
                .arg("-uz")
                .arg(&self.mount)
                .status();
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
