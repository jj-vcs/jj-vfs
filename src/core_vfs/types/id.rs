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

//! Strongly typed numeric VFS identifiers.

use std::fmt;

macro_rules! define_u64_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[repr(transparent)]
        #[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u64);

        impl $name {
            /// Constructs a typed identifier from a raw `u64` value.
            #[inline]
            pub const fn new(value: u64) -> Self {
                Self(value)
            }

            /// Returns the underlying raw `u64` value.
            #[inline]
            pub const fn as_u64(self) -> u64 {
                self.0
            }
        }

        impl From<u64> for $name {
            #[inline]
            fn from(value: u64) -> Self {
                Self::new(value)
            }
        }

        impl From<$name> for u64 {
            #[inline]
            fn from(id: $name) -> Self {
                id.as_u64()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($name), self.0)
            }
        }
    };
}

define_u64_id!(
    /// Unique numeric identifier for a VFS inode.
    InodeId
);

impl InodeId {
    /// Filesystem root inode identifier (`1`).
    pub const ROOT: Self = Self::new(1);

    /// Sentinel invalid inode identifier (`0`), used for negative lookup
    /// results or missing parent fallbacks.
    pub const INVALID: Self = Self::new(0);

    /// Returns `true` if this identifier equals [`InodeId::INVALID`].
    #[inline]
    pub const fn is_invalid(self) -> bool {
        self.0 == Self::INVALID.0
    }
}

define_u64_id!(
    /// Opaque numeric handle identifying an open file or directory stream.
    FileHandle
);

define_u64_id!(
    /// Inode generation number distinguishing reused inode identifiers.
    Generation
);

impl Default for Generation {
    #[inline]
    fn default() -> Self {
        Self::new(0)
    }
}
