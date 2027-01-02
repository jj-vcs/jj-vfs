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

//! A mounted file system and the threads that serve it.

use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::mpsc;
use std::time::Duration;

use fuser::MountOption;
use fuser::SessionACL;

use crate::config::SessionConfig;
use crate::dispatch::Dispatch;
use crate::error::TransportError;
use crate::invalidate::Invalidator;
use crate::invalidate::KernelCache;
use crate::operations::Operations;
use crate::own_mount::Abort;
use crate::own_mount::OwnMount;
use crate::own_mount::Whereabouts;
use crate::passthrough::BackedOpens;
use crate::passthrough::Passthrough;
use crate::reply::Replies;

/// How long dropping a [`Session`] waits for the request threads.
const DROP_WAIT: Duration = Duration::from_secs(5);

/// A running mount. Dropping it unmounts, and waits up to 5 s for processes
/// that still use the mount; [`Session::unmount`] waits for them all. Neither
/// may run on a request thread: it would wait for itself.
///
/// If fusermount is stuck, a drop gives up after about 11 s and leaves the
/// mount. If the unmount succeeds only just in time, the 5 s come on top.
#[derive(Debug)]
pub struct Session {
    kernel_cache: KernelCache,
    /// Weak: the file system ends with the session thread, not with this.
    backed: Option<Weak<BackedOpens>>,
    /// Until it is known to be gone.
    mount: Option<OwnMount>,
    /// Gets the result once every request thread has finished and `destroy`
    /// has run. Disconnected without one if a thread panicked.
    finished: mpsc::Receiver<io::Result<()>>,
    /// The kernel refused the unmount, so the session goes on.
    unmount_refused: bool,
}

/// What [`Session::detach`] knows about the mount. In each case
/// [`Session::join`] comes next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detached {
    /// It has left the tree. What is mounted at the path from then on is
    /// someone else's, and this session never touches it.
    Gone,
    /// The connection is dead, and the mount may still be there. `join` removes
    /// it, so do not end the process before.
    Dead,
    /// The unmount was not refused, but a look at the path failed. Nobody knows
    /// whose mount is there, if there is one. Programs may still use ours.
    Unknown,
}

/// What is left to do for a process that ends while programs still use its
/// mount (see [`Session::leaving`]).
pub struct Leaving {
    invalidator: Invalidator,
    abort: Abort,
}

/// How a mount ended that programs still used.
#[derive(Debug)]
pub enum Left {
    /// The process can end. The kernel fails what programs ask for then.
    Free,
    /// The connection had to be aborted for that, which fails it already.
    Aborted,
    /// The process cannot end, and nor can the programs that wait, until
    /// somebody writes `1` to the file `by_hand`, as the user who mounted.
    Stuck { by_hand: PathBuf, error: io::Error },
}

impl Leaving {
    /// To be called right before the process ends, while the session still
    /// answers, and once nothing that it has answered is left to record.
    ///
    /// The thread that tells the kernel what to forget can wait there for a
    /// request that has no answer. No signal reaches it, so the process would
    /// not end, and with it `/dev/fuse` stays open, so the kernel does not end
    /// the connection either. The kernel would only do that at the end of the
    /// process, so an abort takes nothing from the programs.
    ///
    /// Nothing is invalidated any more. Takes `limit` at most, and as long
    /// again if the connection has to be aborted.
    pub fn end(&self, limit: Duration) -> Left {
        if self.invalidator.end(limit) {
            return Left::Free;
        }
        let stuck = |error| Left::Stuck {
            by_hand: self.abort.path(),
            error,
        };
        match self.abort.abort() {
            Err(error) => stuck(error),
            Ok(()) if self.invalidator.end(limit) => Left::Aborted,
            Ok(()) => stuck(io::Error::other("the abort did not help")),
        }
    }
}

/// Detaches the invalidator when the session thread ends, also by a panic.
/// Otherwise it would refuse every later mount.
struct Attached(Invalidator);

impl Drop for Attached {
    fn drop(&mut self) {
        self.0.detach();
    }
}

impl Session {
    /// Mounts on `mountpoint` and serves `operations` on background threads.
    /// `invalidator` delivers to this mount from now on; it serves one mount.
    ///
    /// The kernel checks permissions (`default_permissions`), and only the user
    /// who mounts may use the mount (no `allow_other`).
    pub fn mount(
        operations: Arc<dyn Operations>,
        mountpoint: &Path,
        config: &SessionConfig,
        invalidator: &Invalidator,
    ) -> Result<Self, TransportError> {
        // Before the claim, which is for one mount.
        if config.kernel.readdirplus && !operations.serves_readdirplus() {
            tracing::error!("the file system serves no readdirplus, which the mount asks for");
            return Err(TransportError::Mount(io::Error::from_raw_os_error(
                libc::EINVAL,
            )));
        }
        operations.claim().map_err(|error| {
            tracing::error!(%error, "the file system refuses the mount");
            TransportError::Mount(io::Error::from_raw_os_error(error.errno()))
        })?;
        let backed = operations.backing_files().is_some().then(|| {
            Arc::new(BackedOpens {
                operations: Arc::clone(&operations),
                passthrough: Passthrough::new(),
            })
        });
        let read_only = operations.read_only();
        let dispatch = Dispatch {
            operations,
            options: config.kernel,
            invalidator: invalidator.clone(),
            backed: backed.clone(),
            replies: Arc::new(Replies {
                ttls: config.cache,
                ..Replies::default()
            }),
        };
        let mut options = fuser::Config::default();
        options.mount_options = vec![
            MountOption::FSName(config.fs_name.clone()),
            MountOption::DefaultPermissions,
        ];
        if read_only {
            options.mount_options.push(MountOption::RO);
        }
        options.acl = SessionACL::Owner;
        options.n_threads = Some(config.workers.get());
        let mountpoint = mountpoint.to_owned();
        // The helper, `FUSE_INIT` and the file system's `init` all run in
        // `fuser::Session::new`, and none of them has a deadline of its own.
        // After a timeout the invalidator is not attached yet, and the caller
        // is expected to end. The worker and the helper may keep running, with
        // the file system. A mount that completes later is left in place, as
        // when a hung process is killed: fuser's unmounter goes by path, and by
        // then the path may hold another mount. A setup that fails later still
        // drops fuser's session inside the worker, as any failed setup does.
        let (session, device, mount) = within(
            config.mount_wait,
            move || {
                let path = mountpoint.canonicalize()?;
                let mut session = fuser::Session::new(dispatch, &path, &options)?;
                let (device, mount) = OwnMount::of(&mut session, path)?;
                Ok((session, device, mount))
            },
            |mounted: io::Result<_>| match mounted {
                Ok(mounted) => {
                    tracing::warn!(
                        "a mount came after its deadline and is left at {0:?}; remove it with: \
                         fusermount3 -uz {0:?}",
                        mounted.2.path().display()
                    );
                    std::mem::forget(mounted);
                }
                Err(error) => tracing::warn!(%error, "a mount that came after its deadline failed"),
            },
        )
        .and_then(|mounted| mounted)
        .map_err(TransportError::Mount)?;
        let kernel_cache = KernelCache::new(session.notifier());
        invalidator
            .attach(kernel_cache.clone())
            .map_err(TransportError::Mount)?;
        // Not `fuser::Session::spawn`: its handle gives up with `EBUSY` on a
        // mount that is in use for 5 s after the unmount. Nor fuser's
        // unmounter: it has no deadline (see `own_mount`). It still runs, when
        // fuser's session is dropped, if this function fails after fuser
        // mounted, or if `run` ends while the connection lives.
        let (done, finished) = mpsc::channel();
        let running = Attached(invalidator.clone());
        std::thread::Builder::new()
            .name("fuse-session".to_owned())
            .spawn(move || {
                // Ends cleanly at an unmount and at an abort of the
                // connection (`ENODEV` or `ECONNABORTED`). If several threads
                // fail, this is the error of the first in fuser's order, unless
                // one of them panicked; it drops the others.
                let result = session.run();
                drop(device);
                drop(running);
                // Nobody listens if the session outlives `DROP_WAIT`.
                let _ = done.send(result);
            })
            .map_err(|error| {
                invalidator.detach();
                TransportError::Mount(error)
            })?;
        Ok(Self {
            kernel_cache,
            backed: backed.as_ref().map(Arc::downgrade),
            mount: Some(mount),
            finished,
            unmount_refused: false,
        })
    }

    /// Invalidates the kernel's caches of this mount on the calling thread.
    pub fn kernel_cache(&self) -> KernelCache {
        self.kernel_cache.clone()
    }

    /// For a process that may end before the session does, as programs still
    /// use the mount. To be asked for before anybody unmounts it.
    pub fn leaving(&self, invalidator: &Invalidator) -> Option<Leaving> {
        let mount = self.mount.as_ref()?;
        Some(Leaving {
            invalidator: invalidator.clone(),
            abort: mount.abort(),
        })
    }

    /// Whether opens may use the [`BackingFiles`] now: the kernel offers
    /// passthrough and has not refused a file for lack of privilege.
    ///
    /// [`BackingFiles`]: crate::BackingFiles
    pub fn passthrough_active(&self) -> bool {
        self.backed
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|backed| backed.passthrough.is_active())
    }

    /// Waits until the file system is unmounted from outside (for example with
    /// `fusermount3 -u`) and the last process has let go of it.
    ///
    /// An abort of the connection ends the session, too. The mount is removed
    /// then; [`TransportError::LeftBehind`] says that it could not be.
    pub fn join(mut self) -> Result<(), TransportError> {
        let ended = self
            .finished
            .recv()
            .unwrap_or_else(|_| Err(io::Error::other("the FUSE session thread panicked")))
            .map_err(TransportError::Session);
        let removed = self.remove_dead_mount();
        if let (Err(_), Err(left)) = (&ended, &removed) {
            tracing::warn!(error = %left, "after a session that failed");
        }
        ended.and(removed)
    }

    /// The first half of [`Session::unmount`]: takes the mount out of the tree,
    /// if nobody else has, and does not wait for programs that still use it.
    /// Follow it with [`Session::join`].
    ///
    /// The kernel and `fusermount3` unmount by path. This looks right before
    /// whether ours is there, but one that someone puts in its place after that
    /// look goes instead.
    ///
    /// After an error the session goes on, and the mount may still be there.
    /// Call this again to try again: dropping the session does not unmount or
    /// clean up then.
    pub fn detach(&mut self) -> Result<Detached, TransportError> {
        let detached = self.take_out();
        self.unmount_refused = detached.is_err();
        detached
    }

    /// See [`Self::detach`].
    fn take_out(&mut self) -> Result<Detached, TransportError> {
        let Some(mount) = &self.mount else {
            return Ok(Detached::Gone);
        };
        let left_behind = |source| TransportError::LeftBehind {
            path: mount.path().to_owned(),
            source,
        };
        let mut taken_out = false;
        let refused = match mount.is_on_top() {
            Ok(true) => {
                let result = mount.take_out();
                taken_out = result.is_ok();
                result.err().map(TransportError::Unmount)
            }
            Ok(false) => None,
            Err(source) => Some(left_behind(source)),
        };
        // Someone else may have been faster, and then a refusal is no error:
        // whoever still uses the mount is waited for all the same. And what
        // comes to this path from now on is not ours, whatever its numbers.
        let now = mount.whereabouts(taken_out);
        if let Ok(Whereabouts::Gone) = now {
            self.mount = None;
            return Ok(Detached::Gone);
        }
        if !mount.connection().is_alive() {
            return Ok(Detached::Dead);
        }
        match (refused, now) {
            // Nobody saw whose mount is at the path, so this is not an error
            // that asks for an unmount there.
            (Some(TransportError::Unmount(source)), Err(_)) => Err(left_behind(source)),
            // Ours moved away, or another one covers it.
            #[cfg(target_os = "linux")]
            (Some(TransportError::Unmount(source)), Ok(Whereabouts::Hidden)) => {
                Err(left_behind(source))
            }
            (Some(refused), _) => Err(refused),
            // A helper can report a success that was none. Waiting for the
            // session would then never end.
            (None, Ok(Whereabouts::OnTop)) => Err(TransportError::Unmount(io::Error::other(
                "the unmount reported success, but the mount is still there",
            ))),
            #[cfg(target_os = "linux")]
            (None, Ok(Whereabouts::Hidden)) => Err(left_behind(crate::own_mount::hidden())),
            (None, Ok(_)) => Ok(Detached::Unknown),
            (None, Err(error)) => {
                tracing::warn!(
                    %error,
                    "a mount may be left at {}; look at it before you remove it",
                    mount.path().display()
                );
                Ok(Detached::Unknown)
            }
        }
    }

    fn remove_dead_mount(&mut self) -> Result<(), TransportError> {
        let Some(mount) = self.mount.take() else {
            return Ok(());
        };
        mount.remove().map_err(|source| TransportError::LeftBehind {
            path: mount.path().to_owned(),
            source,
        })
    }

    /// Unmounts and waits for the request threads to finish.
    ///
    /// The unmount is lazy: the mount leaves the tree at once, but a process
    /// with an open file or its working directory in it is served until it
    /// lets go, and this waits for that, however long it takes: the daemon
    /// must not exit under a process that still writes. It is served in full,
    /// also where an answer has to wait.
    ///
    /// Mounts of others inside this one leave the tree with it.
    pub fn unmount(mut self) -> Result<(), TransportError> {
        self.detach()?;
        self.join()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.unmount_refused {
            return;
        }
        match self.detach() {
            Ok(_) => {
                // Nothing to wait for after `join`, which has looked, too.
                let _ = self.finished.recv_timeout(DROP_WAIT);
                if let Err(error) = self.remove_dead_mount() {
                    tracing::warn!(%error, "cannot clean up");
                }
            }
            Err(error) => tracing::warn!(%error, "cannot unmount"),
        }
    }
}

/// Runs `work` on a thread of its own and returns its value if it comes within
/// `wait`, or else `TimedOut`. A value that comes later goes to `late`, on that
/// thread.
fn within<T: Send + 'static>(
    wait: Duration,
    work: impl FnOnce() -> T + Send + 'static,
    late: impl FnOnce(T) + Send + 'static,
) -> io::Result<T> {
    // No buffer: a `send` succeeds only if the caller takes the value, so
    // either the caller or `late` gets it, never both or neither.
    let (give, take) = mpsc::sync_channel(0);
    std::thread::Builder::new()
        .name("fuse-mount".to_owned())
        .spawn(move || {
            if let Err(mpsc::SendError(value)) = give.send(work()) {
                late(value);
            }
        })?;
    take.recv_timeout(wait).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => io::Error::new(
            io::ErrorKind::TimedOut,
            format!("the mount did not finish within {wait:?}"),
        ),
        mpsc::RecvTimeoutError::Disconnected => io::Error::other("the mount thread panicked"),
    })
}

// It mounts with what the tests of `own_mount` share, which is for Linux.
#[cfg(all(test, target_os = "linux"))]
#[path = "tests/session_test.rs"]
mod session_test;
