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

//! The mount of a session where the kernel is not Linux, for `own_mount` there.
//!
//! * **fuser unmounts**, as it does for its own background sessions: it leaves
//!   a mount alone whose connection has ended. Nothing here looks at whose
//!   mount is at the path, and the unmount has no deadline.
//! * **Not lazy:** the kernel refuses to unmount what is in use, and fuser asks
//!   once. So the end of a session is not as patient as the crate says.
//! * No test covers this. The tests of this crate mount on Linux.

use std::io;
use std::os::fd::AsFd as _;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// Whether somebody still serves the session.
#[derive(Debug)]
pub(crate) struct Connection(Weak<OwnedFd>);

impl Connection {
    pub(crate) fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

/// There is no way to end a connection here.
#[derive(Debug)]
pub(crate) struct Abort(PathBuf);

impl Abort {
    pub(crate) fn path(&self) -> PathBuf {
        self.0.clone()
    }

    pub(crate) fn abort(&self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// What is known about our mount. See `own_mount` for Linux.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Whereabouts {
    OnTop,
    Gone,
}

/// The mount of a session.
#[derive(Debug)]
pub(crate) struct OwnMount {
    path: PathBuf,
    unmounter: Mutex<fuser::SessionUnmounter>,
    taken_out: AtomicBool,
    connection: Connection,
}

impl OwnMount {
    /// The mount that `session` just made at `path`. Whoever serves the session
    /// keeps the descriptor until it stops.
    pub(crate) fn of<F: fuser::Filesystem>(
        session: &mut fuser::Session<F>,
        path: PathBuf,
    ) -> io::Result<(Arc<OwnedFd>, Self)> {
        let device = Arc::new(session.as_fd().try_clone_to_owned()?);
        let mount = Self {
            path,
            unmounter: Mutex::new(session.unmount_callable()),
            taken_out: AtomicBool::new(false),
            connection: Connection(Arc::downgrade(&device)),
        };
        Ok((device, mount))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn abort(&self) -> Abort {
        Abort(self.path.clone())
    }

    pub(crate) fn remove(&self) -> io::Result<()> {
        if self.is_on_top()? {
            self.take_out()?;
        }
        Ok(())
    }

    pub(crate) fn take_out(&self) -> io::Result<()> {
        // fuser's own state, which no panic leaves half-changed.
        let mut unmounter = self
            .unmounter
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        unmounter.unmount()?;
        self.taken_out.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    pub(crate) fn is_on_top(&self) -> io::Result<bool> {
        Ok(self.whereabouts(false)? == Whereabouts::OnTop)
    }

    /// Goes by what `take_out` said, so `_unmounted` adds nothing.
    pub(crate) fn whereabouts(&self, _unmounted: bool) -> io::Result<Whereabouts> {
        Ok(if self.taken_out.load(Ordering::SeqCst) {
            Whereabouts::Gone
        } else {
            Whereabouts::OnTop
        })
    }
}
