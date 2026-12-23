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

//! The pure decisions of the FUSE adapter, testable without a mount.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use core_vfs_fuse::reply_errno as errno;

use crate::error::VfsError;
use crate::error::VfsErrorKind;
use crate::fuser_adapter::AdapterConfig;

fn config(entry: u64, attr: u64) -> AdapterConfig {
    AdapterConfig {
        entry_ttl: Duration::from_secs(entry),
        attr_ttl: Duration::from_secs(attr),
        ..AdapterConfig::default()
    }
}

fn readdirplus_ttl(config: &AdapterConfig) -> Duration {
    config.ttls().listed_entry()
}

#[test]
fn readdirplus_never_keeps_an_entry_longer_than_the_entry_timeout() {
    // `lookup` gives the entry its own timeout; `readdirplus` can give only
    // one for both, so it must not exceed the shorter.
    assert_eq!(readdirplus_ttl(&config(0, 3600)), Duration::ZERO);
    assert_eq!(readdirplus_ttl(&config(10, 20)), Duration::from_secs(10));
}

#[test]
fn readdirplus_never_keeps_attributes_longer_than_the_attribute_timeout() {
    assert_eq!(readdirplus_ttl(&config(3600, 5)), Duration::from_secs(5));
    assert_eq!(readdirplus_ttl(&config(7, 7)), Duration::from_secs(7));
}

/// Counts the warnings logged while it is the default subscriber.
struct CountWarnings(Arc<AtomicUsize>);

impl tracing::Subscriber for CountWarnings {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// The warnings `errno` logs for `error`, and the errno it replies with.
fn warnings_for(error: &VfsError) -> (usize, i32) {
    let warnings = Arc::new(AtomicUsize::new(0));
    let reply = tracing::subscriber::with_default(CountWarnings(warnings.clone()), || {
        errno("lookup", error)
    });
    (warnings.load(Ordering::Relaxed), reply.code())
}

/// A store that failed to fetch an existing name's object (a lost object,
/// kind `DataLoss`, or a refused request, kind `Internal`, both `EIO`) is an
/// outage to see in the log at warn; a name that is really absent (`ENOENT`)
/// is an ordinary failed call and stays at debug, so a build's many misses
/// add no noise.
///
/// It runs in a process of its own, where no other test runs: while
/// [`CountWarnings`] is the only subscriber of the process, `tracing` asks
/// only the thread that reaches a log line first whether anybody wants it, and
/// keeps that answer. A test on another thread, which has no subscriber, says
/// "never", and the line stays off here too.
#[test]
fn a_failed_fetch_is_a_warning_and_an_absent_name_is_not() {
    const ALONE: &str = "CORE_VFS_REIMPL_TEST_ALONE";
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
    assert_eq!(
        warnings_for(&VfsError::not_found_with_message("no such name")),
        (0, libc::ENOENT)
    );
}

/// The rule fuser applies itself since 0.19: `ECONNABORTED` ends a session
/// cleanly. It hides nothing that was reported before: an abort through
/// `/sys/fs/fuse/connections` ends with `ENODEV` unless `FUSE_ABORT_ERROR` is
/// asked for, which this adapter does not, and fuser always took `ENODEV` for a
/// clean end. A copy of the workaround the adapter carried for fuser 0.18; the
/// next two tests check this copy only. The behavior is covered by
/// `a_session_aborted_by_the_kernel_after_a_lazy_unmount_ends_cleanly` in
/// `tests/mount.rs`.
fn session_end(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(error) if error.raw_os_error() == Some(libc::ECONNABORTED) => Ok(()),
        other => other,
    }
}

#[test]
fn a_session_the_kernel_aborted_at_unmount_ends_cleanly() {
    let aborted = std::io::Error::from_raw_os_error(libc::ECONNABORTED);
    assert!(session_end(Err(aborted)).is_ok());
    assert!(session_end(Ok(())).is_ok());
}

#[test]
fn any_other_end_of_session_error_is_kept() {
    for errno in [libc::EIO, libc::EBADF, libc::ENODEV, libc::EPERM] {
        let error = session_end(Err(std::io::Error::from_raw_os_error(errno))).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(errno));
    }
    let no_errno = session_end(Err(std::io::Error::other("no errno"))).unwrap_err();
    assert_eq!(no_errno.raw_os_error(), None);
}

/// Ordinary answers of a read-only daemon, and of a file that is in use.
#[test]
fn a_refused_change_is_no_warning() {
    for errno in [libc::EROFS, libc::EBUSY] {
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
