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

//! jjfsd's node backends for the `core_vfs` dispatcher.
//!
//! * **What `jjfsd` mounts.** The legacy backends in [`crate::backends`] serve
//!   the mounts of `jjfsd-legacy`, which only tests use.
//! * **No transport types.** Nothing here knows `fuser`, the kernel or the
//!   legacy dispatcher, so another transport can serve the same backends.
//! * **Ownership.** `core_vfs`'s inode store owns the inodes and is the only
//!   judge of which exist. A backend owns the state of its node.
//!   [`InodeStates`] finds that state by inode number and owns neither.
//! * **Backends never wait.** The core holds the inode lock across every
//!   backend call. A backend that lacks something of jj-daemon's fails at once
//!   with `Aborted` and says what it lacks (`NotLocal`). [`Workspace`], the way
//!   in for every transport, fetches that with no lock held and calls the core
//!   again.
//! * **Changes made here** are in an [`crate::overlay::Overlay`], in the format
//!   that `jjfsd-legacy` has, so each can go on after the other. [`restore`]
//!   brings back what is there. Files can change (see [`file`]), and entries be
//!   made and removed (see [`names`]) and renamed (see [`rename`]).
//! * **Lock order:** the workspace's guard (see [`guard`]), the turn of one
//!   file, inodes by ascending number, what is kept of new entries, the state
//!   of one node, then the locks of the overlay (see [`order`], which checks
//!   it). The store's shard locks and the lock of [`InodeStates`] are taken for
//!   one map access each: the first may be held when the second is taken, never
//!   the other way round. The table of [`retire`] is like them, and no other
//!   lock is taken under it. Under a node's state lock there is no I/O but on
//!   the node's own file in the state directory, its record in the index, and
//!   closing a file. There is no call to jj-daemon and none into the core.

mod answers;
mod change;
mod checkout;
mod committed_tree;
mod control;
mod directory;
mod file;
mod guard;
mod inode_states;
mod locked;
mod marker;
mod names;
mod order;
mod rename;
mod restore;
mod retire;
mod snapshot;
mod start;
mod symlink;
#[cfg(feature = "test-hooks")]
mod test_access;
#[cfg(test)]
pub(crate) mod test_support;
mod turns;
mod workspace;

use std::ffi::OsString;

pub use checkout::KernelCaches;
pub use checkout::READS_MAY_TAKE;
#[cfg(test)]
pub(crate) use checkout::Waits;
pub use committed_tree::CommittedTree;
pub use control::WorkspaceControl;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_reimpl::types::INodeNo;
pub use directory::DirectoryState;
pub use directory::TreeDirectory;
pub use file::FileState;
pub use file::TreeFile;
pub use inode_states::InodeStates;
pub use inode_states::StagedNode;
pub use symlink::SymlinkState;
pub use symlink::TreeSymlink;
pub use workspace::AttrChanges;
pub use workspace::DirectoryEntry;
pub use workspace::ObjectSource;
pub use workspace::Pending;
pub use workspace::PendingKind;
pub use workspace::Reply;
pub use workspace::Workspace;
pub use workspace::WrittenTo;

/// The format of a regular file in a mode, and the mask of all formats: those
/// of `libc` are `u16` on macOS.
const S_IFREG: u32 = 0o100_000;
const S_IFMT: u32 = 0o170_000;

/// What a backend lacks: the source of the `Aborted` error it fails with.
#[derive(Clone, Debug, PartialEq, Eq)]
struct NotLocal {
    ino: InodeId,
    missing: Missing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Missing {
    /// The size of a file whose tree entry does not say it.
    Size,
    /// The target of a symlink whose tree entry does not say it.
    Target,
    /// The entries of a directory.
    Listing,
    /// Bytes of a file, of a read of `len` bytes.
    Content { offset: u64, len: usize },
    /// What the first change of a file keeps of its content: at most the first
    /// `keep` bytes, all for `None`.
    Kept { keep: Option<u64> },
    /// What tells whether the new entry `name` of a directory is ignored, and
    /// whether `moved` may come there, for which `replaced` gives way.
    Answers {
        name: OsString,
        is_dir: bool,
        moved: Option<INodeNo>,
        replaced: Option<INodeNo>,
    },
}

impl NotLocal {
    /// The error of a backend that was asked for something jjfsd has to fetch
    /// from jj-daemon first: `Aborted`, which no fetch fails with, and errno
    /// `EIO`.
    fn error(ino: InodeId, missing: Missing, origin_path: &str) -> VfsError {
        VfsError::aborted(format!("{missing:?} of {origin_path} is not fetched yet"))
            .with_source(Self { ino, missing })
    }

    /// What the backend that failed with `error` lacks, if that is why.
    fn of(error: &VfsError) -> Option<Self> {
        if error.kind() != VfsErrorKind::Aborted {
            return None;
        }
        error.source_arc()?.downcast_ref().cloned()
    }
}

impl std::fmt::Display for NotLocal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "inode {} lacks {:?}", self.ino, self.missing)
    }
}

impl std::error::Error for NotLocal {}

fn read_only() -> VfsError {
    VfsError::from_errno(libc::EROFS)
}
