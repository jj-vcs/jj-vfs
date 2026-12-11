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

use std::collections::HashSet;
use std::time::Duration;
use std::time::SystemTime;

use crate::core_vfs::tests::support::debug_fmt::debug_string;
use crate::core_vfs::types::FileAttr;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;

const _: () = {
    let attr = FileAttr::zero();
    assert!(attr.ino.is_invalid());
    assert!(attr.size == 0);
    assert!(attr.blocks == 0);
    assert!(matches!(attr.kind, FileType::RegularFile));
    assert!(attr.perm == 0);
    assert!(attr.nlink == 0);
    assert!(attr.uid == 0);
    assert!(attr.gid == 0);
    assert!(attr.rdev == 0);
    assert!(attr.blksize == 0);
    assert!(attr.flags == 0);
};

#[test]
fn zero_initializes_all_fields() {
    let attr = FileAttr::zero();
    assert_eq!(attr.ino, InodeId::INVALID);
    assert_eq!(attr.size, 0);
    assert_eq!(attr.blocks, 0);
    assert_eq!(attr.atime, SystemTime::UNIX_EPOCH);
    assert_eq!(attr.mtime, SystemTime::UNIX_EPOCH);
    assert_eq!(attr.ctime, SystemTime::UNIX_EPOCH);
    assert_eq!(attr.crtime, SystemTime::UNIX_EPOCH);
    assert_eq!(attr.kind, FileType::RegularFile);
    assert_eq!(attr.perm, 0);
    assert_eq!(attr.nlink, 0);
    assert_eq!(attr.uid, 0);
    assert_eq!(attr.gid, 0);
    assert_eq!(attr.rdev, 0);
    assert_eq!(attr.blksize, 0);
    assert_eq!(attr.flags, 0);
}

#[test]
fn file_attr_supports_all_fields_and_equality() {
    let atime = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(20);
    let ctime = SystemTime::UNIX_EPOCH + Duration::from_secs(30);
    let crtime = SystemTime::UNIX_EPOCH + Duration::from_secs(5);

    let populated = FileAttr {
        ino: InodeId::new(42),
        size: 1024,
        blocks: 2,
        atime,
        mtime,
        ctime,
        crtime,
        kind: FileType::Directory,
        perm: 0o755,
        nlink: 3,
        uid: 1000,
        gid: 1001,
        rdev: 7,
        blksize: 4096,
        flags: 0x10,
    };

    assert_eq!(populated.ino, InodeId::new(42));
    assert_eq!(populated.size, 1024);
    assert_eq!(populated.blocks, 2);
    assert_eq!(populated.atime, atime);
    assert_eq!(populated.mtime, mtime);
    assert_eq!(populated.ctime, ctime);
    assert_eq!(populated.crtime, crtime);
    assert_eq!(populated.kind, FileType::Directory);
    assert_eq!(populated.perm, 0o755);
    assert_eq!(populated.nlink, 3);
    assert_eq!(populated.uid, 1000);
    assert_eq!(populated.gid, 1001);
    assert_eq!(populated.rdev, 7);
    assert_eq!(populated.blksize, 4096);
    assert_eq!(populated.flags, 0x10);

    let base = FileAttr::zero();
    let mutated = [
        FileAttr {
            ino: InodeId::ROOT,
            ..base
        },
        FileAttr { size: 1, ..base },
        FileAttr { blocks: 1, ..base },
        FileAttr { atime, ..base },
        FileAttr { mtime, ..base },
        FileAttr { ctime, ..base },
        FileAttr { crtime, ..base },
        FileAttr {
            kind: FileType::Symlink,
            ..base
        },
        FileAttr {
            perm: 0o644,
            ..base
        },
        FileAttr { nlink: 1, ..base },
        FileAttr { uid: 1, ..base },
        FileAttr { gid: 1, ..base },
        FileAttr { rdev: 1, ..base },
        FileAttr {
            blksize: 4096,
            ..base
        },
        FileAttr { flags: 1, ..base },
    ];
    for variant in mutated {
        assert_ne!(variant, base);
    }
}

#[test]
fn file_attr_supports_copy_hashing_and_debug() {
    let a = FileAttr::zero();
    let a_copy = a;
    let b = FileAttr {
        ino: InodeId::ROOT,
        kind: FileType::Directory,
        perm: 0o755,
        ..a
    };

    assert_eq!(a, a_copy);
    assert_ne!(a, b);

    let mut set = HashSet::new();
    set.insert(a);
    set.insert(a_copy);
    set.insert(b);
    assert_eq!(set.len(), 2);

    let formatted = debug_string(&b);
    assert!(formatted.contains("FileAttr"));
    assert!(formatted.contains("InodeId(1)"));
    assert!(formatted.contains("kind: Directory"));
}
