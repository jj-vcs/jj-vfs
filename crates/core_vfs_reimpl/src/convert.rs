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

//! Conversions between this crate's types and `core_vfs`'s, for the types that
//! are not shared because the two differ:
//!
//! * [`INodeNo`] and `InodeId`: the same number under two names, and logs print
//!   the name. `core_vfs` does not interpret the workspace bits.
//! * [`RenameFlags`]: the same Linux bits, but `core_vfs` contains the empty
//!   set in every set and this crate in none.
//! * [`FileAttr`]: `core_vfs`'s also has a creation time and platform flags.

use core_vfs::core_vfs::types as core_types;

use crate::filesystem::FileAttr;
use crate::types::INodeNo;
use crate::types::RenameFlags;

impl From<INodeNo> for core_types::InodeId {
    fn from(ino: INodeNo) -> Self {
        Self::new(ino.as_u64())
    }
}

impl From<core_types::InodeId> for INodeNo {
    fn from(ino: core_types::InodeId) -> Self {
        Self::new(ino.as_u64())
    }
}

impl From<RenameFlags> for core_types::RenameFlags {
    /// Keeps unknown bits, so that the dispatcher that gets them can refuse
    /// them.
    fn from(flags: RenameFlags) -> Self {
        Self::from_bits_retain(flags.bits())
    }
}

impl From<core_types::RenameFlags> for RenameFlags {
    fn from(flags: core_types::RenameFlags) -> Self {
        Self::new(flags.bits())
    }
}

impl From<FileAttr> for core_types::FileAttr {
    /// The creation time and platform flags are what the FUSE adapter reports
    /// to the kernel today: the change time and none.
    fn from(attr: FileAttr) -> Self {
        Self {
            ino: attr.ino.into(),
            size: attr.size,
            blocks: attr.blocks,
            atime: attr.atime,
            mtime: attr.mtime,
            ctime: attr.ctime,
            crtime: attr.ctime,
            kind: attr.kind,
            perm: attr.perm,
            nlink: attr.nlink,
            uid: attr.uid,
            gid: attr.gid,
            rdev: attr.rdev,
            blksize: attr.blksize,
            flags: 0,
        }
    }
}
