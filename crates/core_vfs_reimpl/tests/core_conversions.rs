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
//! The leaf types this crate shares with `core_vfs`, and the conversions for
//! the ones it does not share.

use std::time::Duration;
use std::time::SystemTime;

use core_vfs::core_vfs as core;
use core_vfs::core_vfs::types as core_types;
use core_vfs_reimpl::filesystem::FileAttr;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::RenameFlags;
use core_vfs_reimpl::types::WorkspaceId;
use core_vfs_reimpl::types::decode_inode;
use core_vfs_reimpl::types::encode_inode;

#[test]
fn shared_types_are_core_vfs_types() {
    // Each line compiles only if both paths name one type.
    let _: Option<core::error::VfsError> = None::<core_vfs_reimpl::error::VfsError>;
    let _: Option<core::error::VfsErrorKind> = None::<core_vfs_reimpl::error::VfsErrorKind>;
    let _: Option<core::extensions::Extensions> = None::<core_vfs_reimpl::extensions::Extensions>;
    let _: Option<core::extensions::ExtensionsBuilder> =
        None::<core_vfs_reimpl::extensions::ExtensionsBuilder>;
    let _: Option<core_types::FileHandle> = None::<core_vfs_reimpl::types::FileHandle>;
    let _: Option<core_types::FileType> = None::<core_vfs_reimpl::types::FileType>;
    let _: Option<core_types::BackendAttr> = None::<core_vfs_reimpl::types::BackendAttr>;
    let _: Option<core_types::OpenFlags> = None::<core_vfs_reimpl::types::OpenFlags>;
    let _: Option<core_types::OpenAccessMode> = None::<core_vfs_reimpl::types::OpenAccessMode>;
    let _: Option<core::backends::FileDescriptor> =
        None::<core_vfs_reimpl::backends::FileDescriptor>;
    let _: Option<core::backends::OpenResult> = None::<core_vfs_reimpl::backends::OpenResult>;
    let _: Option<core::backends::OpendirResult> = None::<core_vfs_reimpl::backends::OpendirResult>;
    let _: Option<core::user_context::UserContext> =
        None::<core_vfs_reimpl::user_context::UserContext>;
    let _: Option<core::clock::RealClock> = None::<core_vfs_reimpl::clock::RealClock>;
    let clock: &dyn core_vfs_reimpl::clock::Clock = &core::clock::RealClock;
    let _: &dyn core::clock::Clock = clock;
}

#[test]
fn packed_workspace_ids_round_trip_through_core_inode_ids() {
    let max_local = core_vfs_reimpl::types::LOCAL_INO_MASK;
    for workspace in [None, WorkspaceId::new(1), Some(WorkspaceId::MAX)] {
        for local in [0, 1, 2, max_local] {
            let ino = encode_inode(workspace, local);
            let id = core_types::InodeId::from(ino);
            assert_eq!(id.as_u64(), ino.as_u64());
            assert_eq!(INodeNo::from(id), ino);
            assert_eq!(decode_inode(INodeNo::from(id)), (workspace, local));
        }
    }
}

#[test]
fn root_and_invalid_inodes_keep_their_identity() {
    assert_eq!(
        core_types::InodeId::from(INodeNo::ROOT),
        core_types::InodeId::ROOT
    );
    assert_eq!(INodeNo::from(core_types::InodeId::ROOT), INodeNo::ROOT);
    assert!(core_types::InodeId::from(INodeNo::new(0)).is_invalid());
}

#[test]
fn rename_flags_convert_bit_for_bit() {
    let cases = [
        (0, core_types::RenameFlags::EMPTY),
        (1, core_types::RenameFlags::NOREPLACE),
        (2, core_types::RenameFlags::EXCHANGE),
        (
            3,
            core_types::RenameFlags::NOREPLACE | core_types::RenameFlags::EXCHANGE,
        ),
        (4, core_types::RenameFlags::WHITEOUT),
        // Unknown bits survive, so that a dispatcher can refuse them.
        (
            0x8000_0001,
            core_types::RenameFlags::from_bits_retain(0x8000_0001),
        ),
    ];
    for (bits, core_flags) in cases {
        let flags = RenameFlags::new(bits);
        assert_eq!(core_types::RenameFlags::from(flags), core_flags);
        assert_eq!(RenameFlags::from(core_flags), flags);
    }
}

#[test]
fn empty_rename_flag_is_where_the_two_types_differ() {
    let empty = RenameFlags::new(0);
    let core_empty = core_types::RenameFlags::from(empty);
    assert!(core_empty.is_empty());
    assert!(core_empty.contains(core_empty));
    assert!(!empty.contains(empty));
}

#[test]
fn file_attr_converts_field_by_field() {
    let at = |secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
    let attr = FileAttr {
        ino: encode_inode(WorkspaceId::new(7), 9),
        size: 1025,
        blocks: 3,
        atime: at(1),
        mtime: at(2),
        ctime: at(3),
        kind: FileType::Symlink,
        perm: 0o4751,
        nlink: 2,
        uid: 1000,
        gid: 1001,
        rdev: 5,
        blksize: 4096,
    };
    assert_eq!(
        core_types::FileAttr::from(attr),
        core_types::FileAttr {
            ino: core_types::InodeId::new((7 << 44) | 9),
            size: 1025,
            blocks: 3,
            atime: at(1),
            mtime: at(2),
            ctime: at(3),
            crtime: at(3),
            kind: core_types::FileType::Symlink,
            perm: 0o4751,
            nlink: 2,
            uid: 1000,
            gid: 1001,
            rdev: 5,
            blksize: 4096,
            flags: 0,
        }
    );
}
