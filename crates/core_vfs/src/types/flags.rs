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

//! Transport-agnostic file open and rename flag types.

use std::fmt;

// Portable POSIX access-mode mask and values. Defined explicitly as `i32`
// literals because Windows `libc` omits `O_ACCMODE`. Parity with `libc` is
// asserted under `#[cfg(unix)]` tests below.
const O_ACCMODE: i32 = 0x3;
const O_RDONLY: i32 = 0;
const O_WRONLY: i32 = 1;
const O_RDWR: i32 = 2;

/// Access mode extracted from [`OpenFlags`]: read-only, write-only, or
/// read-write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpenAccessMode {
    /// Open for reading only (`O_RDONLY`).
    ReadOnly,
    /// Open for writing only (`O_WRONLY`).
    WriteOnly,
    /// Open for both reading and writing (`O_RDWR`).
    ReadWrite,
}

/// Host-raw file open flags (`i32`).
///
/// This transitional wrapper carries platform-native `O_*` flag bits so
/// backends can forward open flags without depending on a specific transport
/// crate. Only the POSIX access-mode bits (`O_RDONLY`, `O_WRONLY`, `O_RDWR`,
/// masked by `O_ACCMODE = 0x3`) are interpreted portably via
/// [`Self::access_mode`]; other `O_*` bit positions vary across operating
/// systems.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpenFlags(i32);

impl OpenFlags {
    /// Wraps a raw host `O_*` flag bitmask.
    #[inline]
    pub const fn new(bits: i32) -> Self {
        Self(bits)
    }

    /// Returns the raw host `O_*` flag bitmask.
    #[inline]
    pub const fn bits(self) -> i32 {
        self.0
    }

    /// Extracts the POSIX access mode (`ReadOnly`, `WriteOnly`, or
    /// `ReadWrite`) from the low `O_ACCMODE` (`0x3`) bits.
    ///
    /// If the invalid 2-bit combination (`0x3`) is present, falls back to
    /// [`OpenAccessMode::ReadOnly`] without panicking.
    #[inline]
    pub const fn access_mode(self) -> OpenAccessMode {
        match self.0 & O_ACCMODE {
            O_RDONLY => OpenAccessMode::ReadOnly,
            O_WRONLY => OpenAccessMode::WriteOnly,
            O_RDWR => OpenAccessMode::ReadWrite,
            _ => OpenAccessMode::ReadOnly,
        }
    }

    /// Returns `true` if `flag` is non-zero and all of its bits are set in
    /// `self`.
    ///
    /// Passing `0` (such as `O_RDONLY == 0`) always returns `false`; use
    /// [`Self::access_mode`] to test whether a file was opened read-only.
    #[inline]
    pub const fn contains(self, flag: i32) -> bool {
        flag != 0 && (self.0 & flag) == flag
    }
}

impl From<i32> for OpenFlags {
    #[inline]
    fn from(bits: i32) -> Self {
        Self::new(bits)
    }
}

impl From<OpenFlags> for i32 {
    #[inline]
    fn from(flags: OpenFlags) -> Self {
        flags.bits()
    }
}

impl fmt::LowerHex for OpenFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}

impl fmt::UpperHex for OpenFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::UpperHex::fmt(&self.0, f)
    }
}

impl fmt::Debug for OpenFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "OpenFlags({:#x})", self.0)
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::O_ACCMODE;
    use super::O_RDONLY;
    use super::O_RDWR;
    use super::O_WRONLY;

    #[test]
    fn open_access_mode_constants_match_libc() {
        // musl includes O_SEARCH/O_EXEC bits in O_ACCMODE (0o10000003); low
        // two bits remain the POSIX read/write access-mode mask (0x3).
        #[cfg(not(target_env = "musl"))]
        assert_eq!(O_ACCMODE, libc::O_ACCMODE);
        #[cfg(target_env = "musl")]
        assert_eq!(O_ACCMODE, libc::O_ACCMODE & 0x3);
        assert_eq!(O_RDONLY, libc::O_RDONLY);
        assert_eq!(O_WRONLY, libc::O_WRONLY);
        assert_eq!(O_RDWR, libc::O_RDWR);
    }
}
