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
//!
//! The open flags are `core_vfs`'s. [`RenameFlags`] is this crate's own: in
//! `core_vfs` an empty flag set is contained in every set, here it is in none.

use std::fmt;

pub use core_vfs::core_vfs::types::OpenAccessMode;
pub use core_vfs::core_vfs::types::OpenFlags;

/// Flags of `renameat2(2)` as delivered by FUSE (`u32`). README, "vfs_core":
/// rename supports `RENAME_EXCHANGE` and `RENAME_NOREPLACE`. Values are
/// Linux's; parity with `libc` is asserted in the tests.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct RenameFlags(u32);

impl RenameFlags {
    /// Fail with `EEXIST` instead of replacing an existing target.
    pub const NOREPLACE: RenameFlags = RenameFlags(1);
    /// Atomically exchange source and target; both must exist.
    pub const EXCHANGE: RenameFlags = RenameFlags(2);

    /// Wraps raw flag bits.
    #[inline]
    pub const fn new(bits: u32) -> Self {
        Self(bits)
    }

    /// Returns the raw flag bits.
    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// Returns whether every bit of `flag` is set. An empty `flag` is never
    /// contained, as with [`OpenFlags::contains`].
    #[inline]
    pub const fn contains(self, flag: RenameFlags) -> bool {
        flag.0 != 0 && (self.0 & flag.0) == flag.0
    }
}

impl From<u32> for RenameFlags {
    #[inline]
    fn from(bits: u32) -> Self {
        Self::new(bits)
    }
}

impl From<RenameFlags> for u32 {
    #[inline]
    fn from(flags: RenameFlags) -> Self {
        flags.bits()
    }
}

impl fmt::Debug for RenameFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RenameFlags({:#x})", self.0)
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::OpenAccessMode;
    use super::OpenFlags;

    #[test]
    fn open_access_mode_constants_match_libc() {
        let cases = [
            (libc::O_RDONLY, OpenAccessMode::ReadOnly),
            (libc::O_WRONLY, OpenAccessMode::WriteOnly),
            (libc::O_RDWR, OpenAccessMode::ReadWrite),
        ];
        // Only the access-mode bits count. musl includes O_SEARCH/O_EXEC bits
        // in O_ACCMODE; the low two bits remain the POSIX mask.
        let others = !(libc::O_ACCMODE & 0x3);
        for (flag, mode) in cases {
            assert_eq!(OpenFlags::new(flag).access_mode(), mode);
            assert_eq!(OpenFlags::new(flag | others).access_mode(), mode);
        }
    }
}
