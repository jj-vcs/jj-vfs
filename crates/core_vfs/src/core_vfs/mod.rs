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

//! Transport-agnostic core VFS: node backend traits and the types they share.
//!
//! See `README.md` in this directory for the target layering.
//!
//! * **Transport boundary:** nothing here depends on `fuser`. Inode numbers,
//!   file handles, flags, and attributes are pure-Rust types in [`types`] so
//!   backends can be unit tested without a kernel mount.
//! * **Ownership split:** backends own bytes and backend attributes
//!   ([`types::BackendAttr`]); `uid`, `gid`, and `nlink` belong to the inode
//!   layer that wraps a backend, not to the backend itself.
//! * **Errors:** backends return [`error::VfsResult`]. Each
//!   [`error::VfsErrorKind`] maps to one errno (`ENOENT`, `EACCES`, `EIO`, ...)
//!   at the transport boundary, so pick the kind by the errno the kernel should
//!   see.
//! * **Blocking:** backend methods are synchronous. Async work goes through
//!   [`fs_context::FsContext::block_on`], which must never be called from async
//!   code.
//! * **Release:** FUSE delivers `release` asynchronously, so errors returned
//!   from [`backends::FileBackend::release`] are never observed by the caller.

#![deny(unsafe_code)]
#![deny(
    clippy::use_debug,
    clippy::result_unit_err,
    clippy::map_err_ignore,
    clippy::undocumented_unsafe_blocks
)]

pub mod atomic_file_writer;
pub mod backends;
pub mod cas;
pub mod clock;
pub mod error;
pub mod extensions;
pub mod fs_context;
pub mod fs_observer;
pub mod inode;
pub mod inode_id_allocator;
pub mod inode_store;
pub mod locking;
pub mod logical_file_handles;
pub mod op_context;
pub mod path_utils;
pub mod test_fs_context;
#[cfg(test)]
mod tests;
pub mod types;
pub mod user_context;
pub mod vfs_core;
