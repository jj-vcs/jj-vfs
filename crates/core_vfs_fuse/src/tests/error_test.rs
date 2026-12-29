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

//! What a program gets for an error, and which errors are worth a warning.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;

use super::reply_errno as errno;

/// Counts the lines logged at a level while it is the default subscriber.
struct CountLines(tracing::Level, Arc<AtomicUsize>);

impl tracing::Subscriber for CountLines {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == self.0 {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The warnings `errno` logs for `error`, and the errno it replies with.
fn warnings_for(error: &VfsError) -> (usize, i32) {
    lines_for(tracing::Level::WARN, error)
}

fn lines_for(level: tracing::Level, error: &VfsError) -> (usize, i32) {
    let lines = Arc::new(AtomicUsize::new(0));
    let reply = tracing::subscriber::with_default(CountLines(level, lines.clone()), || {
        errno("lookup", error)
    });
    (lines.load(Ordering::Relaxed), reply.code())
}

/// A store that failed to fetch an existing name's object (a lost object,
/// kind `DataLoss`, or a refused request, kind `Internal`, both `EIO`) is an
/// outage to see in the log at warn; a name that is really absent (`ENOENT`)
/// is an ordinary failed call and stays at debug, so a build's many misses
/// add no noise.
///
/// It runs in a process of its own, where no other test runs: while
/// [`CountLines`] is the only subscriber of the process, `tracing` asks
/// only the thread that reaches a log line first whether anybody wants it, and
/// keeps that answer. A test on another thread, which has no subscriber, says
/// "never", and the line stays off here too.
#[test]
fn a_failed_fetch_is_a_warning_and_an_absent_name_is_not() {
    const ALONE: &str = "CORE_VFS_FUSE_TEST_ALONE";
    if std::env::var_os(ALONE).is_none() {
        let (_crate, module) = module_path!().split_once("::").unwrap();
        let name = format!("{module}::a_failed_fetch_is_a_warning_and_an_absent_name_is_not");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(ALONE, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && said.contains("1 passed; 0 failed"),
            "{said}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    assert_eq!(
        warnings_for(&VfsError::data_loss("jj-daemon: object lost").with_errno(libc::EIO)),
        (1, libc::EIO)
    );
    assert_eq!(
        warnings_for(&VfsError::internal("jj-daemon: bad id").with_errno(libc::EIO)),
        (1, libc::EIO)
    );
    // What a program has to deal with is still there for whoever looks for it.
    for errno in [libc::ENOENT, libc::EXDEV, libc::ENAMETOOLONG, libc::EFBIG] {
        let error = VfsError::from_errno(errno);
        assert_eq!(lines_for(tracing::Level::DEBUG, &error), (1, errno));
    }
    // A full disk, a bug and an outage: no program has caused them.
    for errno in [libc::ENOSPC, libc::EBADF, libc::ETIMEDOUT] {
        assert_eq!(warnings_for(&VfsError::from_errno(errno)), (1, errno));
    }
    assert_eq!(
        warnings_for(&VfsError::not_found_with_message("no such name")),
        (0, libc::ENOENT)
    );
}

/// Ordinary answers of a read-only daemon, and of a file that is in use.
#[test]
fn a_refused_change_is_no_warning() {
    for errno in [libc::EROFS, libc::EBUSY] {
        assert_eq!(warnings_for(&VfsError::from_errno(errno)), (0, errno));
    }
}

/// `mv` copies after an `EXDEV`, and the others say that a name or a file is
/// too long.
#[test]
fn an_answer_that_the_program_has_to_deal_with_is_no_warning() {
    for errno in [libc::EXDEV, libc::ENAMETOOLONG, libc::EFBIG] {
        assert_eq!(warnings_for(&VfsError::from_errno(errno)), (0, errno));
    }
}

#[test]
fn every_error_kind_reaches_the_kernel_with_its_errno() {
    use VfsErrorKind as Kind;

    // Every kind there is now: an errno that changes here changes what programs
    // on the mount see. The enum is non-exhaustive, so a kind that core_vfs
    // adds has to be added here by hand.
    let table = [
        (Kind::Cancelled, libc::ECANCELED),
        (Kind::Unknown, libc::EIO),
        (Kind::InvalidArgument, libc::EINVAL),
        (Kind::DeadlineExceeded, libc::ETIMEDOUT),
        (Kind::NotFound, libc::ENOENT),
        (Kind::AlreadyExists, libc::EEXIST),
        (Kind::PermissionDenied, libc::EACCES),
        (Kind::ResourceExhausted, libc::ENOSPC),
        (Kind::FailedPrecondition, libc::EINVAL),
        (Kind::Aborted, libc::EIO),
        (Kind::OutOfRange, libc::ERANGE),
        (Kind::Unimplemented, libc::EOPNOTSUPP),
        (Kind::Internal, libc::EIO),
        (Kind::Unavailable, libc::EIO),
        (Kind::DataLoss, libc::EIO),
        (Kind::Unauthenticated, libc::EACCES),
    ];
    for (kind, expected) in table {
        let error = VfsError::new(kind, "x");
        assert_eq!(errno("read", &error).code(), expected, "{kind}");
    }
    assert_eq!(errno("lookup", &VfsError::not_found()).code(), libc::ENOENT);

    // An errno from the system reaches the kernel unchanged, whatever kind it
    // maps to.
    let by_errno = [
        (libc::ENOENT, Kind::NotFound),
        (libc::EACCES, Kind::PermissionDenied),
        (libc::EPERM, Kind::PermissionDenied),
        (libc::EEXIST, Kind::AlreadyExists),
        (libc::EINVAL, Kind::InvalidArgument),
        (libc::EISDIR, Kind::InvalidArgument),
        (libc::ENOTDIR, Kind::InvalidArgument),
        (libc::ENOTEMPTY, Kind::InvalidArgument),
        (libc::ENOSYS, Kind::Unimplemented),
        (libc::EOPNOTSUPP, Kind::Unimplemented),
        (libc::ETIMEDOUT, Kind::DeadlineExceeded),
        (libc::ENOSPC, Kind::ResourceExhausted),
        (libc::EMLINK, Kind::ResourceExhausted),
        (libc::EMFILE, Kind::ResourceExhausted),
        (libc::ERANGE, Kind::OutOfRange),
        (libc::ECANCELED, Kind::Cancelled),
        (libc::EXDEV, Kind::Internal),
    ];
    for (raw, kind) in by_errno {
        let error = VfsError::from_errno(raw);
        assert_eq!(error.kind(), kind, "errno {raw}");
        assert_eq!(errno("read", &error).code(), raw);
    }
}

/// The kernel refuses an answer with another number, and the program would wait
/// for one until the mount is gone. A network file system can return such a
/// number to a backend: 524 is `ENOTSUPP`. With 0 the kernel would take a
/// failure for a success.
#[test]
fn an_errno_that_the_kernel_does_not_take_is_eio() {
    let errno_of = |raw| {
        let error = VfsError::internal("test").with_errno(raw);
        errno("test", &error).code()
    };
    for raw in [512, 524, i32::MAX, 0, -1] {
        assert_eq!(errno_of(raw), libc::EIO, "{raw}");
    }
    for raw in [libc::EPERM, libc::ESTALE, 511] {
        assert_eq!(errno_of(raw), raw);
    }
}
