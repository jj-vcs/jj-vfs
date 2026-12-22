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

pub use core_vfs::core_vfs::types::FileHandle;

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
    /// Inode number as seen by the kernel: a 20-bit [`WorkspaceId`] in the
    /// upper bits (`0` means no workspace) and a 44-bit local number in the
    /// lower bits. Built and taken apart with [`encode_inode`] and
    /// [`decode_inode`]. README, "Inode": "`id: INodeNo` packs a 20-bit
    /// `WorkspaceId` ... and a 44-bit local inode number".
    ///
    /// Contract note: the README reads the raw value as `INodeNo::ROOT.0`;
    /// here it is [`INodeNo::as_u64`], like [`FileHandle`].
    /// `crate::convert` converts to and from `core_vfs`'s `InodeId`.
    ///
    /// [`WorkspaceId`]: super::WorkspaceId
    /// [`encode_inode`]: super::encode_inode
    /// [`decode_inode`]: super::decode_inode
    INodeNo
);
