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

//! Errors of the session, and the errno a failed request replies with.

use std::io;
use std::path::PathBuf;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use fuser::Errno;

/// Why a session failed, by phase. Each variant keeps the `io::Error` of the
/// kernel or of fuser, with its errno if there is one.
#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    /// The mount was refused, or its setup failed after fuser mounted, in
    /// which case fuser's unmounter removed the mount or failed to. With
    /// [`io::ErrorKind::TimedOut`] the setup did not finish in time, and the
    /// mount may already be there or still come (see "Failed setup" in the
    /// crate docs).
    #[error("cannot mount: {0}")]
    Mount(#[source] io::Error),
    /// The unmount was refused, so the mount may still be there.
    #[error("cannot unmount: {0}")]
    Unmount(#[source] io::Error),
    /// The mount is still at `path`, or may be. If the session is over, every
    /// access to it fails until someone unmounts it.
    #[error("the mount is left at {}: {source}", path.display())]
    LeftBehind { path: PathBuf, source: io::Error },
    /// The session ended with an error instead of an unmount.
    #[error("the FUSE session failed: {0}")]
    Session(#[source] io::Error),
}

impl TransportError {
    /// The error of the kernel or of fuser, without the phase.
    pub fn into_io(self) -> io::Error {
        match self {
            Self::Mount(error)
            | Self::Unmount(error)
            | Self::LeftBehind { source: error, .. }
            | Self::Session(error) => error,
        }
    }
}

impl From<TransportError> for VfsError {
    /// Keeps the errno, also that of a failed `init`, whose text is only
    /// logged.
    #[track_caller]
    fn from(error: TransportError) -> Self {
        error.into_io().into()
    }
}

/// `result`, but with `errno` in place of an `ENOSYS`. The kernel takes that
/// for "not implemented" and sends the operation never again, for the whole
/// mount. An `open`, a `flush`, an `fsync` and an `fsyncdir` then even succeed.
pub fn without_enosys<T>(result: VfsResult<T>, errno: i32) -> VfsResult<T> {
    result.map_err(|error| match error.errno() {
        libc::ENOSYS => error.with_errno(errno),
        _ => error,
    })
}

/// The errno for `error`, logging the ones that point at a bug or an outage
/// rather than at an ordinary failed call. `EIO` for one that the kernel does
/// not take from a file system: it would refuse the whole answer, and the
/// program would wait for one until the mount is gone.
pub fn reply_errno(op: &str, error: &VfsError) -> Errno {
    let errno = error.errno();
    let expected = matches!(
        errno,
        libc::ENOENT
            | libc::EEXIST
            | libc::ENOTDIR
            | libc::EISDIR
            | libc::ENOTEMPTY
            | libc::EINVAL
            | libc::EPERM
            | libc::EACCES
            // A read-only file system, and a file or directory in use.
            | libc::EROFS
            | libc::EBUSY
            // What a program has to deal with: `mv` copies after an `EXDEV`.
            | libc::EXDEV
            | libc::ENAMETOOLONG
            | libc::EFBIG
            | libc::ELOOP
            | libc::ENOSYS
            | libc::EOPNOTSUPP
    );
    if expected {
        tracing::debug!(op, errno, error = %error, "FUSE request failed");
    } else {
        tracing::warn!(op, errno, error = %error, "FUSE request failed unexpectedly");
    }
    Errno::from_i32(if ERRNOS.contains(&errno) {
        errno
    } else {
        libc::EIO
    })
}

/// The numbers that the kernel takes in an answer.
const ERRNOS: std::ops::RangeInclusive<i32> = 1..=511;

#[cfg(test)]
#[path = "tests/error_test.rs"]
mod error_test;
