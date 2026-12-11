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

//! Packing of [`INodeNo`]: a 20-bit workspace id above a 44-bit local inode
//! number (README, "Inode" and "InodeStore").
//!
//! jjfsd serves one workspace per mount, so every inode it allocates has no
//! workspace (`None`) and the packing only reserves the bits. The root is
//! local number 1 with no workspace, which is also FUSE's root inode number.

use super::id::INodeNo;

/// Number of low bits holding the local inode number.
pub const LOCAL_INO_BITS: u32 = 44;

/// Mask selecting the local inode number (README: `LOCAL_INO_MASK`).
pub const LOCAL_INO_MASK: u64 = (1 << LOCAL_INO_BITS) - 1;

const WORKSPACE_BITS: u32 = u64::BITS - LOCAL_INO_BITS;

impl INodeNo {
    /// The root directory of the mount: local number 1, no workspace.
    pub const ROOT: INodeNo = INodeNo::new(1);
}

/// A workspace number packed into the upper 20 bits of an [`INodeNo`]. Valid
/// values are `1..=2^20 - 1`; `0` encodes "no workspace".
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct WorkspaceId(u32);

impl WorkspaceId {
    /// The largest workspace id that fits in 20 bits.
    pub const MAX: WorkspaceId = WorkspaceId((1 << WORKSPACE_BITS) - 1);

    /// Returns `None` for `0` and for values that do not fit in 20 bits.
    pub const fn new(value: u32) -> Option<Self> {
        if value == 0 || value > Self::MAX.0 {
            None
        } else {
            Some(Self(value))
        }
    }

    /// Returns the raw value.
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Packs a workspace and a local inode number into an [`INodeNo`].
///
/// # Panics
///
/// If `local` does not fit in 44 bits. The allocator would need 2^44
/// allocations to get there, so this is a programming error.
pub const fn encode_inode(workspace: Option<WorkspaceId>, local: u64) -> INodeNo {
    assert!(
        local <= LOCAL_INO_MASK,
        "local inode number exceeds 44 bits"
    );
    let workspace = match workspace {
        Some(workspace) => workspace.0 as u64,
        None => 0,
    };
    INodeNo::new((workspace << LOCAL_INO_BITS) | local)
}

/// Splits an [`INodeNo`] into its workspace and local inode number. Every
/// `u64` decodes: the upper 20 bits always form a valid workspace or `None`.
pub const fn decode_inode(ino: INodeNo) -> (Option<WorkspaceId>, u64) {
    let raw = ino.as_u64();
    let local = raw & LOCAL_INO_MASK;
    // The shift leaves at most 20 bits, so the cast is lossless.
    let workspace = WorkspaceId::new((raw >> LOCAL_INO_BITS) as u32);
    (workspace, local)
}
