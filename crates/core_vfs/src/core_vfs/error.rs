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

//! Transport-agnostic VFS error type preserving POSIX `errno` fidelity, caller
//! locations, and type-erased error cause chains.

use std::borrow::Cow;
use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::panic::Location;
use std::sync::Arc;

/// Convenience alias for `Result<T, VfsError>`.
pub type VfsResult<T> = Result<T, VfsError>;

/// Canonical transport-agnostic VFS error categories with deterministic POSIX
/// `errno` defaults.
///
/// Contains no `Ok` variant so an `Err(VfsError)` can never represent success.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VfsErrorKind {
    Cancelled,
    Unknown,
    InvalidArgument,
    DeadlineExceeded,
    NotFound,
    AlreadyExists,
    PermissionDenied,
    ResourceExhausted,
    FailedPrecondition,
    Aborted,
    OutOfRange,
    Unimplemented,
    Internal,
    Unavailable,
    DataLoss,
    Unauthenticated,
}

impl VfsErrorKind {
    /// Returns the default POSIX `errno` corresponding to this error category.
    #[inline]
    pub const fn default_errno(self) -> i32 {
        match self {
            Self::NotFound => libc::ENOENT,
            Self::PermissionDenied | Self::Unauthenticated => libc::EACCES,
            Self::AlreadyExists => libc::EEXIST,
            Self::InvalidArgument | Self::FailedPrecondition => libc::EINVAL,
            Self::Unimplemented => libc::EOPNOTSUPP,
            Self::ResourceExhausted => libc::ENOSPC,
            Self::DeadlineExceeded => libc::ETIMEDOUT,
            Self::OutOfRange => libc::ERANGE,
            Self::Cancelled => libc::ECANCELED,
            Self::Unavailable | Self::Internal | Self::Unknown | Self::Aborted | Self::DataLoss => {
                libc::EIO
            }
        }
    }

    /// Maps a positive POSIX `errno` to its canonical `VfsErrorKind`.
    #[inline]
    pub const fn from_errno(errno: i32) -> Self {
        match errno {
            libc::ENOENT => Self::NotFound,
            libc::EACCES | libc::EPERM => Self::PermissionDenied,
            libc::EEXIST => Self::AlreadyExists,
            libc::EINVAL | libc::EISDIR | libc::ENOTDIR | libc::ENOTEMPTY => Self::InvalidArgument,
            libc::ENOSYS | libc::EOPNOTSUPP => Self::Unimplemented,
            libc::ETIMEDOUT => Self::DeadlineExceeded,
            libc::ENOSPC | libc::EMLINK | libc::EMFILE => Self::ResourceExhausted,
            libc::ERANGE => Self::OutOfRange,
            libc::ECANCELED => Self::Cancelled,
            _ => Self::Internal,
        }
    }

    /// Maps `std::io::ErrorKind` to its canonical `VfsErrorKind`.
    #[inline]
    pub const fn from_io_error_kind(kind: io::ErrorKind) -> Self {
        match kind {
            io::ErrorKind::NotFound => Self::NotFound,
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            io::ErrorKind::AlreadyExists => Self::AlreadyExists,
            io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData => Self::InvalidArgument,
            io::ErrorKind::TimedOut => Self::DeadlineExceeded,
            io::ErrorKind::Unsupported => Self::Unimplemented,
            _ => Self::Internal,
        }
    }

    /// Maps this `VfsErrorKind` to its corresponding `std::io::ErrorKind`.
    #[inline]
    pub const fn io_error_kind(self) -> io::ErrorKind {
        match self {
            Self::NotFound => io::ErrorKind::NotFound,
            Self::PermissionDenied | Self::Unauthenticated => io::ErrorKind::PermissionDenied,
            Self::AlreadyExists => io::ErrorKind::AlreadyExists,
            Self::InvalidArgument | Self::FailedPrecondition => io::ErrorKind::InvalidInput,
            Self::Unimplemented => io::ErrorKind::Unsupported,
            Self::DeadlineExceeded => io::ErrorKind::TimedOut,
            Self::Cancelled
            | Self::Unknown
            | Self::ResourceExhausted
            | Self::Aborted
            | Self::OutOfRange
            | Self::Internal
            | Self::Unavailable
            | Self::DataLoss => io::ErrorKind::Other,
        }
    }

    /// Returns the canonical human-readable category name.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "Cancelled",
            Self::Unknown => "Unknown",
            Self::InvalidArgument => "InvalidArgument",
            Self::DeadlineExceeded => "DeadlineExceeded",
            Self::NotFound => "NotFound",
            Self::AlreadyExists => "AlreadyExists",
            Self::PermissionDenied => "PermissionDenied",
            Self::ResourceExhausted => "ResourceExhausted",
            Self::FailedPrecondition => "FailedPrecondition",
            Self::Aborted => "Aborted",
            Self::OutOfRange => "OutOfRange",
            Self::Unimplemented => "Unimplemented",
            Self::Internal => "Internal",
            Self::Unavailable => "Unavailable",
            Self::DataLoss => "DataLoss",
            Self::Unauthenticated => "Unauthenticated",
        }
    }
}

impl fmt::Display for VfsErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured VFS error carrying a canonical [`VfsErrorKind`], optional POSIX
/// `errno` override, optional context message, caller [`Location`], and an
/// `Arc`-backed error cause chain.
#[derive(Clone, Debug)]
pub struct VfsError {
    kind: VfsErrorKind,
    errno: Option<i32>,
    message: Option<Cow<'static, str>>,
    location: Option<&'static Location<'static>>,
    source: Option<Arc<dyn StdError + Send + Sync + 'static>>,
}

#[inline]
const fn normalize_errno(errno: i32) -> i32 {
    if errno <= 0 { libc::EIO } else { errno }
}

impl VfsError {
    /// Creates a new [`VfsError`] with the given category and message,
    /// capturing the caller location.
    #[track_caller]
    pub fn new(kind: VfsErrorKind, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            kind,
            errno: None,
            message: Some(message.into()),
            location: Some(Location::caller()),
            source: None,
        }
    }

    /// Creates a [`VfsError`] with the given category and no outer message,
    /// capturing the caller location. Useful when attaching a self-describing
    /// `source` via [`Self::with_source`].
    #[track_caller]
    pub fn without_message(kind: VfsErrorKind) -> Self {
        Self {
            kind,
            errno: None,
            message: None,
            location: Some(Location::caller()),
            source: None,
        }
    }

    /// Fast zero-allocation constructor for `NotFound` / `ENOENT`.
    ///
    /// Negative file lookups are common control flow in FUSE filesystems, so
    /// message allocation and `Location::caller()` tracking are omitted.
    #[inline]
    pub const fn not_found() -> Self {
        Self {
            kind: VfsErrorKind::NotFound,
            errno: Some(libc::ENOENT),
            message: None,
            location: None,
            source: None,
        }
    }

    #[inline]
    #[track_caller]
    pub fn not_found_with_message(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::NotFound, message)
    }

    #[inline]
    #[track_caller]
    pub fn cancelled(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::Cancelled, message)
    }

    #[inline]
    #[track_caller]
    pub fn unknown(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::Unknown, message)
    }

    #[inline]
    #[track_caller]
    pub fn invalid_argument(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::InvalidArgument, message)
    }

    #[inline]
    #[track_caller]
    pub fn deadline_exceeded(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::DeadlineExceeded, message)
    }

    #[inline]
    #[track_caller]
    pub fn already_exists(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::AlreadyExists, message)
    }

    #[inline]
    #[track_caller]
    pub fn permission_denied(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::PermissionDenied, message)
    }

    #[inline]
    #[track_caller]
    pub fn resource_exhausted(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::ResourceExhausted, message)
    }

    #[inline]
    #[track_caller]
    pub fn failed_precondition(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::FailedPrecondition, message)
    }

    #[inline]
    #[track_caller]
    pub fn aborted(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::Aborted, message)
    }

    #[inline]
    #[track_caller]
    pub fn out_of_range(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::OutOfRange, message)
    }

    #[inline]
    #[track_caller]
    pub fn unimplemented(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::Unimplemented, message)
    }

    #[inline]
    #[track_caller]
    pub fn internal(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::Internal, message)
    }

    #[inline]
    #[track_caller]
    pub fn unavailable(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::Unavailable, message)
    }

    #[inline]
    #[track_caller]
    pub fn data_loss(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::DataLoss, message)
    }

    #[inline]
    #[track_caller]
    pub fn unauthenticated(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::Unauthenticated, message)
    }

    #[inline]
    #[track_caller]
    pub fn eio(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(VfsErrorKind::Unavailable, message).with_errno(libc::EIO)
    }

    /// Constructs a [`VfsError`] from a raw POSIX `errno`. Non-positive values
    /// (`<= 0`) are normalized to `libc::EIO` so an error value never carries
    /// `0`.
    #[inline]
    #[track_caller]
    pub fn from_errno(errno: i32) -> Self {
        let normalized = normalize_errno(errno);
        Self {
            kind: VfsErrorKind::from_errno(normalized),
            errno: Some(normalized),
            message: None,
            location: Some(Location::caller()),
            source: None,
        }
    }

    /// Captures the current thread's `errno` via
    /// `std::io::Error::last_os_error()`.
    #[inline]
    #[track_caller]
    pub fn last_os_error() -> Self {
        let errno = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        Self::from_errno(errno)
    }

    /// Overrides the POSIX `errno` returned by [`Self::errno`]. Non-positive
    /// values (`<= 0`) are normalized to `libc::EIO`.
    #[inline]
    pub fn with_errno(mut self, errno: i32) -> Self {
        self.errno = Some(normalize_errno(errno));
        self
    }

    /// Sets or clears an explicit POSIX `errno` override.
    #[inline]
    pub fn with_optional_errno(mut self, errno: Option<i32>) -> Self {
        self.errno = errno.map(normalize_errno);
        self
    }

    /// Overrides the recorded caller [`Location`].
    #[inline]
    pub fn with_location(mut self, location: Option<&'static Location<'static>>) -> Self {
        self.location = location;
        self
    }

    /// Attaches an underlying cause error wrapped in an [`Arc`].
    #[inline]
    pub fn with_source<E>(mut self, source: E) -> Self
    where
        E: StdError + Send + Sync + 'static,
    {
        self.source = Some(Arc::new(source));
        self
    }

    /// Attaches a pre-boxed [`Arc`] error cause.
    #[inline]
    pub fn with_source_arc(mut self, source: Arc<dyn StdError + Send + Sync + 'static>) -> Self {
        self.source = Some(source);
        self
    }

    /// Returns the canonical [`VfsErrorKind`].
    #[inline]
    pub const fn kind(&self) -> VfsErrorKind {
        self.kind
    }

    /// Returns the POSIX `errno` for this error (explicit override if set, or
    /// [`VfsErrorKind::default_errno`]).
    #[inline]
    pub const fn errno(&self) -> i32 {
        match self.errno {
            Some(errno) => errno,
            None => self.kind.default_errno(),
        }
    }

    /// Returns the explicit `errno` override if one was set.
    #[inline]
    pub const fn errno_override(&self) -> Option<i32> {
        self.errno
    }

    /// Returns the outer context message if present.
    #[inline]
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    /// Returns the caller location if recorded.
    #[inline]
    pub const fn location(&self) -> Option<&'static Location<'static>> {
        self.location
    }

    /// Returns a reference to the underlying [`Arc`] cause if present.
    #[inline]
    pub fn source_arc(&self) -> Option<&Arc<dyn StdError + Send + Sync + 'static>> {
        self.source.as_ref()
    }

    /// Formats only this [`VfsError`] frame (`[<ERRNO> (<num>)] <msg> (at
    /// <loc>)`) without traversing [`StdError::source`].
    pub fn fmt_frame(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let errno = self.errno();
        if let Some(name) = errno_name(errno) {
            write!(f, "[{name} ({errno})]")?;
        } else {
            write!(f, "[{} ({errno})]", self.kind.as_str())?;
        }

        if let Some(msg) = self.message() {
            write!(f, " {msg}")?;
        }

        if let Some(loc) = self.location {
            write!(f, " (at {loc})")?;
        }

        Ok(())
    }
}

fn errno_name(errno: i32) -> Option<&'static str> {
    match errno {
        libc::EPERM => Some("EPERM"),
        libc::ENOENT => Some("ENOENT"),
        libc::ESRCH => Some("ESRCH"),
        libc::EINTR => Some("EINTR"),
        libc::EIO => Some("EIO"),
        libc::ENXIO => Some("ENXIO"),
        libc::E2BIG => Some("E2BIG"),
        libc::ENOEXEC => Some("ENOEXEC"),
        libc::EBADF => Some("EBADF"),
        libc::ECHILD => Some("ECHILD"),
        libc::EAGAIN => Some("EAGAIN"),
        libc::ENOMEM => Some("ENOMEM"),
        libc::EACCES => Some("EACCES"),
        libc::EFAULT => Some("EFAULT"),
        libc::EBUSY => Some("EBUSY"),
        libc::EEXIST => Some("EEXIST"),
        libc::EXDEV => Some("EXDEV"),
        libc::ENODEV => Some("ENODEV"),
        libc::ENOTDIR => Some("ENOTDIR"),
        libc::EISDIR => Some("EISDIR"),
        libc::EINVAL => Some("EINVAL"),
        libc::ENFILE => Some("ENFILE"),
        libc::EMFILE => Some("EMFILE"),
        libc::ENOTTY => Some("ENOTTY"),
        libc::ETXTBSY => Some("ETXTBSY"),
        libc::EFBIG => Some("EFBIG"),
        libc::ENOSPC => Some("ENOSPC"),
        libc::ESPIPE => Some("ESPIPE"),
        libc::EROFS => Some("EROFS"),
        libc::EMLINK => Some("EMLINK"),
        libc::EPIPE => Some("EPIPE"),
        libc::EDOM => Some("EDOM"),
        libc::ERANGE => Some("ERANGE"),
        libc::ENOSYS => Some("ENOSYS"),
        libc::ENOTEMPTY => Some("ENOTEMPTY"),
        libc::ELOOP => Some("ELOOP"),
        libc::ENAMETOOLONG => Some("ENAMETOOLONG"),
        libc::ENODATA => Some("ENODATA"),
        libc::EOVERFLOW => Some("EOVERFLOW"),
        libc::EOPNOTSUPP => Some("EOPNOTSUPP"),
        libc::ETIMEDOUT => Some("ETIMEDOUT"),
        libc::ESTALE => Some("ESTALE"),
        libc::ECANCELED => Some("ECANCELED"),
        _ => None,
    }
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.fmt_frame(f)?;
        let mut current = StdError::source(self);
        while let Some(cause) = current {
            if let Some(vfs_cause) = cause.downcast_ref::<VfsError>() {
                f.write_str("\n  caused by: ")?;
                vfs_cause.fmt_frame(f)?;
            } else {
                write!(f, "\n  caused by: {cause}")?;
            }
            current = cause.source();
        }
        Ok(())
    }
}

impl StdError for VfsError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.source
            .as_deref()
            .map(|err| err as &(dyn StdError + 'static))
    }
}

impl From<io::Error> for VfsError {
    #[track_caller]
    fn from(err: io::Error) -> Self {
        if let Some(inner) = err.get_ref().and_then(|e| e.downcast_ref::<VfsError>()) {
            return inner.clone();
        }
        let caller = Location::caller();
        let (kind, errno) = if let Some(raw_errno) = err.raw_os_error() {
            let normalized = normalize_errno(raw_errno);
            (VfsErrorKind::from_errno(normalized), Some(normalized))
        } else {
            (VfsErrorKind::from_io_error_kind(err.kind()), None)
        };
        Self {
            kind,
            errno,
            message: None,
            location: Some(caller),
            source: Some(Arc::new(err)),
        }
    }
}

impl From<VfsError> for io::Error {
    fn from(err: VfsError) -> Self {
        io::Error::new(err.kind.io_error_kind(), err)
    }
}

/// Extension trait adding zero-overhead static and lazy context chaining to
/// `Result<T, E>` where `E: Into<VfsError>`.
pub trait VfsResultExt<T> {
    /// Attaches a static context message without heap allocation on either the
    /// happy or error path.
    fn context(self, message: &'static str) -> VfsResult<T>;

    /// Attaches a dynamically formatted context message evaluated only on
    /// `Err`.
    fn with_context<F, M>(self, f: F) -> VfsResult<T>
    where
        F: FnOnce() -> M,
        M: Into<Cow<'static, str>>;
}

impl<T, E: Into<VfsError>> VfsResultExt<T> for Result<T, E> {
    #[track_caller]
    fn context(self, message: &'static str) -> VfsResult<T> {
        let caller = Location::caller();
        self.map_err(|err| {
            let cause: VfsError = err.into();
            VfsError {
                kind: cause.kind,
                errno: cause.errno,
                message: Some(Cow::Borrowed(message)),
                location: Some(caller),
                source: Some(Arc::new(cause)),
            }
        })
    }

    #[track_caller]
    fn with_context<F, M>(self, f: F) -> VfsResult<T>
    where
        F: FnOnce() -> M,
        M: Into<Cow<'static, str>>,
    {
        let caller = Location::caller();
        self.map_err(|err| {
            let cause: VfsError = err.into();
            VfsError {
                kind: cause.kind,
                errno: cause.errno,
                message: Some(f().into()),
                location: Some(caller),
                source: Some(Arc::new(cause)),
            }
        })
    }
}
