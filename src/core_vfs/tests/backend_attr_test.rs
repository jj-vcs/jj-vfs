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
use crate::core_vfs::types::BackendAttr;
use crate::core_vfs::types::FileType;

const _: () = {
    let attr = BackendAttr::default_for_file();
    assert!(attr.size == 0);
    assert!(attr.blksize == 4096);
    assert!(attr.perm == 0o644);
    assert!(matches!(attr.kind, FileType::RegularFile));
};

#[test]
fn default_for_file_populates_expected_defaults() {
    let attr = BackendAttr::default_for_file();
    assert_eq!(attr.size, 0);
    assert_eq!(attr.blksize, 4096);
    assert_eq!(attr.atime, SystemTime::UNIX_EPOCH);
    assert_eq!(attr.mtime, SystemTime::UNIX_EPOCH);
    assert_eq!(attr.ctime, SystemTime::UNIX_EPOCH);
    assert_eq!(attr.perm, 0o644);
    assert_eq!(attr.kind, FileType::RegularFile);
    assert_eq!(attr.kind.to_mode(attr.perm), 0o100644);
}

#[test]
fn backend_attr_supports_custom_fields_and_equality() {
    let atime = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(20);
    let ctime = SystemTime::UNIX_EPOCH + Duration::from_secs(30);

    let dir_attr = BackendAttr {
        size: 4096,
        blksize: 8192,
        atime,
        mtime,
        ctime,
        perm: 0o755,
        kind: FileType::Directory,
    };

    assert_eq!(dir_attr.size, 4096);
    assert_eq!(dir_attr.blksize, 8192);
    assert_eq!(dir_attr.atime, atime);
    assert_eq!(dir_attr.mtime, mtime);
    assert_eq!(dir_attr.ctime, ctime);
    assert_eq!(dir_attr.perm, 0o755);
    assert_eq!(dir_attr.kind, FileType::Directory);
    assert_eq!(dir_attr.kind.to_mode(dir_attr.perm), 0o040755);

    let base = BackendAttr::default_for_file();
    let mutated_variants = [
        BackendAttr { size: 1, ..base },
        BackendAttr {
            blksize: 8192,
            ..base
        },
        BackendAttr { atime, ..base },
        BackendAttr { mtime, ..base },
        BackendAttr { ctime, ..base },
        BackendAttr {
            perm: 0o755,
            ..base
        },
        BackendAttr {
            kind: FileType::Symlink,
            ..base
        },
    ];
    for variant in mutated_variants {
        assert_ne!(variant, base);
    }
}

#[test]
fn backend_attr_supports_copy_hashing_and_debug() {
    let a = BackendAttr::default_for_file();
    let a_copy = a;
    let b = BackendAttr {
        size: 128,
        perm: 0o755,
        kind: FileType::Symlink,
        ..a
    };

    assert_eq!(a, a_copy);
    assert_ne!(a, b);

    let mut set = HashSet::new();
    set.insert(a);
    set.insert(a_copy);
    set.insert(b);
    assert_eq!(set.len(), 2);
    assert!(set.contains(&a_copy));
    assert!(set.contains(&b));

    let formatted = debug_string(&b);
    assert!(formatted.contains("BackendAttr"));
    assert!(formatted.contains("size: 128"));
    assert!(formatted.contains("kind: Symlink"));
}
