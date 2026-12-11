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

//! Opaque content-addressed object identifiers.
//!
//! VFS callers treat [`BlobId`], [`TreeId`], and [`SymlinkId`] as opaque byte
//! tokens without assuming any particular hash algorithm or encoding:
//!
//! * **Lossless byte round-trip:** [`as_bytes`](BlobId::as_bytes) and
//!   [`from_bytes`](BlobId::from_bytes) preserve the exact byte payload so
//!   journals, snapshots, and metadata stores can persist IDs without coupling
//!   to backend formats.
//! * **One-way equality soundness:** Equal IDs always identify identical
//!   content (`id_a == id_b => content(id_a) == content(id_b)`). The converse
//!   is intentionally not guaranteed, allowing backends to avoid eager hash
//!   cross-translation.

use std::borrow::Borrow;
use std::fmt;
use std::sync::Arc;

fn write_hex(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut pair = [0u8; 2];
    for &byte in bytes {
        pair[0] = HEX_DIGITS[(byte >> 4) as usize];
        pair[1] = HEX_DIGITS[(byte & 0x0f) as usize];
        let s = std::str::from_utf8(&pair).unwrap_or("");
        f.write_str(s)?;
    }
    Ok(())
}

macro_rules! define_opaque_byte_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Arc<[u8]>);

        impl $name {
            /// Wraps opaque backend-defined bytes as a typed identifier.
            #[inline]
            pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Self {
                Self(bytes.into())
            }

            /// Returns the raw opaque byte representation for serialization or
            /// backend decoding.
            #[inline]
            pub fn as_bytes(&self) -> &[u8] {
                &self.0
            }

            /// Returns the byte length of the identifier payload.
            #[inline]
            pub fn len(&self) -> usize {
                self.0.len()
            }

            /// Returns `true` if the identifier payload is empty.
            #[inline]
            pub fn is_empty(&self) -> bool {
                self.0.is_empty()
            }
        }

        impl AsRef<[u8]> for $name {
            #[inline]
            fn as_ref(&self) -> &[u8] {
                self.as_bytes()
            }
        }

        impl Borrow<[u8]> for $name {
            #[inline]
            fn borrow(&self) -> &[u8] {
                self.as_bytes()
            }
        }

        impl From<&[u8]> for $name {
            #[inline]
            fn from(bytes: &[u8]) -> Self {
                Self::from_bytes(bytes)
            }
        }

        impl From<Vec<u8>> for $name {
            #[inline]
            fn from(bytes: Vec<u8>) -> Self {
                Self::from_bytes(bytes)
            }
        }

        impl From<Box<[u8]>> for $name {
            #[inline]
            fn from(bytes: Box<[u8]>) -> Self {
                Self::from_bytes(bytes)
            }
        }

        impl From<Arc<[u8]>> for $name {
            #[inline]
            fn from(bytes: Arc<[u8]>) -> Self {
                Self(bytes)
            }
        }

        impl<const N: usize> From<[u8; N]> for $name {
            #[inline]
            fn from(bytes: [u8; N]) -> Self {
                Self::from_bytes(bytes)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write_hex(&self.0, f)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({self})", stringify!($name))
            }
        }
    };
}

define_opaque_byte_id!(
    /// Opaque content-addressed identifier for a regular file blob.
    BlobId
);

define_opaque_byte_id!(
    /// Opaque content-addressed identifier for a directory tree.
    TreeId
);

define_opaque_byte_id!(
    /// Opaque content-addressed identifier for a symbolic link target.
    SymlinkId
);
