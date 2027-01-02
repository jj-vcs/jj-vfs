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

//! Linux FUSE transport for a core VFS: it mounts a file system, runs its
//! session, and turns requests into calls of [`Operations`] and their results
//! into replies.
//!
//! * **Dependencies:** `fuser` and `core_vfs` (its types), never jjfsd, an
//!   object store client or protobuf. The legacy dispatcher (`core_vfs_reimpl`)
//!   depends on this crate, not the other way round.
//! * **No dispatcher here:** what a name or an inode means is up to the
//!   [`Operations`].
//! * **Reading only:** [`ReadOnly`] serves whatever implements
//!   [`ReadOperations`], such as a `VfsCore`. An answer that has to wait takes
//!   no worker.
//! * **Writing, too:** [`ReadWrite`] serves [`WriteOperations`] on top of
//!   these, and refuses each change that is not implemented.
//! * **Replies are owned:** a worker may hand a request on and take the next.
//! * **References:** this crate alone counts what the kernel holds. A failed or
//!   unsent reply, and an entry that did not fit, count nothing.
//! * **Unmounting is lazy and patient:** [`Session::unmount`] takes the mount
//!   out of the tree at once, then serves the processes that still use it until
//!   the last one lets go. Their writes are acknowledged, so a caller must
//!   settle its state after `unmount` returns, not before. Mounts of others
//!   inside ours leave the tree with it.
//! * **End of session:** an unmount, from here or from outside, and an abort of
//!   the connection by the kernel are clean ends. It comes after the last
//!   reply, wherever that is sent from. The mount of an aborted connection is
//!   removed then, but never one that someone else put in its place.
//! * **Failed setup:** [`Session::mount`] drops the file system before it
//!   returns. A mount that fuser made is removed by fuser's unmounter, which
//!   goes by path and may fail, so the mount can stay. Not after a timeout: the
//!   caller is expected to end then, as jjfsd does. The helper and the worker
//!   may keep running, the file system stays claimed and its `Drop` may never
//!   run. A mount that completes later is left in place, unserved, until the
//!   process ends, as when a hung process is killed; one whose setup fails
//!   later is removed by fuser's unmounter, as above.
//! * **Panics** of the file system fail the request and spare the worker.
//! * **Invalidation:** requests only record into the [`Invalidator`]; one that
//!   is sent while serving a request could wait for that request.
//! * **The end of the process** while programs still use the mount: only after
//!   [`Leaving::end`], or it can hang for good.
//! * **Passthrough:** only for the [`BackingFiles`] a file system offers. This
//!   crate registers them, keeps an inode on one path, and falls back.
//! * **Locks:** the passthrough state is locked while an open is registered and
//!   answered, and the reference counts under it. These, the open requests and
//!   the invalidation queue are otherwise never held while taking another lock
//!   or in the kernel.

#![deny(clippy::use_debug, clippy::result_unit_err, clippy::map_err_ignore)]

// For the mount tests that run as unit tests, too.
#[cfg(test)]
extern crate self as core_vfs_fuse;

mod config;
mod convert;
mod dispatch;
mod error;
mod handles;
mod invalidate;
mod killed;
mod lookups;
mod operations;
#[cfg_attr(not(target_os = "linux"), path = "own_mount_off_linux.rs")]
mod own_mount;
mod passthrough;
mod pending;
mod read_only;
mod read_write;
mod reply;
mod session;

pub use config::CacheTtls;
pub use config::KernelOptions;
pub use config::SessionConfig;
pub use error::TransportError;
pub use error::reply_errno;
pub use error::without_enosys;
pub use invalidate::Invalidator;
pub use invalidate::KernelCache;
pub use operations::AttrChanges;
pub use operations::Operations;
pub use operations::Writer;
pub use passthrough::BackingFiles;
pub use pending::Answer;
pub use pending::Pending;
pub use pending::Wait;
pub use pending::WaitLimits;
pub use read_only::DirectoryEntry;
pub use read_only::ReadOnly;
pub use read_only::ReadOperations;
pub use read_write::Created;
pub use read_write::ReadWrite;
pub use read_write::WriteOperations;
pub use reply::AttrReply;
pub use reply::CreateReply;
pub use reply::DataReply;
pub use reply::DirectoryPlusReply;
pub use reply::DirectoryReply;
pub use reply::EmptyReply;
pub use reply::EntryReply;
pub use reply::OpenReply;
pub use reply::Statfs;
pub use reply::StatfsReply;
pub use reply::WriteReply;
pub use session::Detached;
pub use session::Leaving;
pub use session::Left;
pub use session::Session;
