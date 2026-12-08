// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::error::Error as StdError;
use std::fmt;
use std::io;

use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::error::VfsResult;
use crate::core_vfs::error::VfsResultExt;

#[derive(Debug)]
struct LeafTestError(&'static str);

impl fmt::Display for LeafTestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl StdError for LeafTestError {}

#[test]
fn not_found_fast_path_has_no_message_or_location() {
    const CONST_NOT_FOUND: VfsError = VfsError::not_found();
    assert_eq!(CONST_NOT_FOUND.kind(), VfsErrorKind::NotFound);
    assert_eq!(CONST_NOT_FOUND.errno(), libc::ENOENT);
    assert_eq!(CONST_NOT_FOUND.errno_override(), Some(libc::ENOENT));
    assert!(CONST_NOT_FOUND.message().is_none());
    assert!(CONST_NOT_FOUND.location().is_none());
    assert!(CONST_NOT_FOUND.source().is_none());
    assert_eq!(
        CONST_NOT_FOUND.to_string(),
        format!("[ENOENT ({})]", libc::ENOENT)
    );
}

#[test]
fn constructors_preserve_kind_default_errno_and_caller_location() {
    let cases = [
        (
            VfsError::cancelled("c"),
            VfsErrorKind::Cancelled,
            libc::ECANCELED,
        ),
        (VfsError::unknown("u"), VfsErrorKind::Unknown, libc::EIO),
        (
            VfsError::invalid_argument("ia"),
            VfsErrorKind::InvalidArgument,
            libc::EINVAL,
        ),
        (
            VfsError::deadline_exceeded("de"),
            VfsErrorKind::DeadlineExceeded,
            libc::ETIMEDOUT,
        ),
        (
            VfsError::not_found_with_message("nf"),
            VfsErrorKind::NotFound,
            libc::ENOENT,
        ),
        (
            VfsError::already_exists("ae"),
            VfsErrorKind::AlreadyExists,
            libc::EEXIST,
        ),
        (
            VfsError::permission_denied("pd"),
            VfsErrorKind::PermissionDenied,
            libc::EACCES,
        ),
        (
            VfsError::resource_exhausted("re"),
            VfsErrorKind::ResourceExhausted,
            libc::ENOSPC,
        ),
        (
            VfsError::failed_precondition("fp"),
            VfsErrorKind::FailedPrecondition,
            libc::EINVAL,
        ),
        (VfsError::aborted("ab"), VfsErrorKind::Aborted, libc::EIO),
        (
            VfsError::out_of_range("oor"),
            VfsErrorKind::OutOfRange,
            libc::ERANGE,
        ),
        (
            VfsError::unimplemented("unimp"),
            VfsErrorKind::Unimplemented,
            libc::EOPNOTSUPP,
        ),
        (VfsError::internal("int"), VfsErrorKind::Internal, libc::EIO),
        (
            VfsError::unavailable("unavail"),
            VfsErrorKind::Unavailable,
            libc::EIO,
        ),
        (VfsError::data_loss("dl"), VfsErrorKind::DataLoss, libc::EIO),
        (
            VfsError::unauthenticated("unauth"),
            VfsErrorKind::Unauthenticated,
            libc::EACCES,
        ),
        (VfsError::eio("io"), VfsErrorKind::Unavailable, libc::EIO),
    ];

    for (err, expected_kind, expected_errno) in cases {
        assert_eq!(err.kind(), expected_kind);
        assert_eq!(err.errno(), expected_errno);
        assert!(err.location().is_some());
    }
}

#[test]
fn from_errno_and_with_errno_preserve_exact_posix_codes_and_guard_zero() {
    let isdir = VfsError::from_errno(libc::EISDIR);
    assert_eq!(isdir.kind(), VfsErrorKind::InvalidArgument);
    assert_eq!(isdir.errno(), libc::EISDIR);

    let notempty = VfsError::invalid_argument("dir not empty").with_errno(libc::ENOTEMPTY);
    assert_eq!(notempty.kind(), VfsErrorKind::InvalidArgument);
    assert_eq!(notempty.errno(), libc::ENOTEMPTY);

    let zero_guarded = VfsError::from_errno(0);
    assert_eq!(zero_guarded.errno(), libc::EIO);
    assert_eq!(zero_guarded.kind(), VfsErrorKind::Internal);

    let negative_guarded = VfsError::internal("bad code").with_errno(-libc::ENOENT);
    assert_eq!(negative_guarded.errno(), libc::EIO);
}

#[test]
fn io_error_round_trip_preserves_wrapped_vfs_error_losslessly() {
    let original = VfsError::invalid_argument("cannot unlink directory")
        .with_errno(libc::EISDIR)
        .with_source(LeafTestError("underlying cause"));

    let as_io: io::Error = original.clone().into();
    assert_eq!(as_io.kind(), io::ErrorKind::InvalidInput);

    let recovered = VfsError::from(as_io);
    assert_eq!(recovered.kind(), VfsErrorKind::InvalidArgument);
    assert_eq!(recovered.errno(), libc::EISDIR);
    assert_eq!(recovered.message(), Some("cannot unlink directory"));
    assert_eq!(recovered.location(), original.location());
    assert_eq!(
        recovered.source().map(ToString::to_string).as_deref(),
        Some("underlying cause")
    );
}

#[test]
fn plain_io_error_maps_os_errno_and_error_kind() {
    let os_err = VfsError::from(io::Error::from_raw_os_error(libc::EPERM));
    assert_eq!(os_err.kind(), VfsErrorKind::PermissionDenied);
    assert_eq!(os_err.errno(), libc::EPERM);

    let kind_err = VfsError::from(io::Error::new(io::ErrorKind::TimedOut, "socket timed out"));
    assert_eq!(kind_err.kind(), VfsErrorKind::DeadlineExceeded);
    assert_eq!(kind_err.errno(), libc::ETIMEDOUT);
    assert!(kind_err.to_string().contains("socket timed out"));
}

#[test]
fn context_chaining_propagates_kind_and_errno_without_duplicate_causes() {
    fn read_entry() -> VfsResult<()> {
        Err(VfsError::permission_denied("read blocked")
            .with_errno(libc::EPERM)
            .with_source(LeafTestError("filesystem acl denied")))
    }

    let chained = read_entry()
        .context("failed to open parent directory")
        .with_context(|| format!("lookup failed for inode {}", 42))
        .expect_err("expected error");

    assert_eq!(chained.kind(), VfsErrorKind::PermissionDenied);
    assert_eq!(chained.errno(), libc::EPERM);

    let rendered = chained.to_string();
    assert!(
        rendered.contains("lookup failed for inode 42"),
        "{rendered}"
    );
    assert!(
        rendered.contains("caused by: [EPERM (1)] failed to open parent directory"),
        "{rendered}"
    );
    assert!(
        rendered.contains("caused by: [EPERM (1)] read blocked"),
        "{rendered}"
    );
    assert_eq!(
        rendered.matches("filesystem acl denied").count(),
        1,
        "leaf cause must appear exactly once:\n{rendered}"
    );
}
