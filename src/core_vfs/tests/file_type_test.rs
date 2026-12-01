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

use std::collections::BTreeSet;
use std::collections::HashMap;

use crate::core_vfs::tests::support::debug_fmt::debug_string;
use crate::core_vfs::types::FileType;

const _: () = {
    assert!(matches!(
        FileType::try_from_mode(0o100644),
        Some(FileType::RegularFile)
    ));
    assert!(matches!(
        FileType::try_from_mode(0),
        Some(FileType::RegularFile)
    ));
    assert!(FileType::try_from_mode(0o160000).is_none());
    assert!(FileType::Directory.to_mode_bits() == 0o040000);
    assert!(FileType::RegularFile.to_mode(0o644) == 0o100644);
};

const ALL_VARIANTS: [(FileType, u32, &str); 7] = [
    (FileType::NamedPipe, 0o010000, "NamedPipe"),
    (FileType::CharDevice, 0o020000, "CharDevice"),
    (FileType::BlockDevice, 0o060000, "BlockDevice"),
    (FileType::Directory, 0o040000, "Directory"),
    (FileType::RegularFile, 0o100000, "RegularFile"),
    (FileType::Symlink, 0o120000, "Symlink"),
    (FileType::Socket, 0o140000, "Socket"),
];

#[test]
fn file_type_round_trips_posix_mode_bits() {
    for (kind, expected_bits, _) in ALL_VARIANTS {
        assert_eq!(kind.to_mode_bits(), expected_bits);
        assert_eq!(FileType::try_from_mode(expected_bits), Some(kind));

        for perm in [0u16, 0o600, 0o644, 0o755, 0o777, 0o4755] {
            let mode = kind.to_mode(perm);
            assert_eq!(mode, expected_bits | u32::from(perm));
            assert_eq!(FileType::try_from_mode(mode), Some(kind));
        }
    }
}

#[test]
fn try_from_mode_treats_missing_type_bits_as_regular_file() {
    for bare_mode in [0u32, 0o600, 0o644, 0o755, 0o4755, 0o7777, 0o200000] {
        assert_eq!(
            FileType::try_from_mode(bare_mode),
            Some(FileType::RegularFile)
        );
    }
    assert_eq!(FileType::try_from_mode(0o240755), Some(FileType::Directory));
}

#[test]
fn try_from_mode_rejects_unknown_type_bits() {
    for unknown in [
        0o030000u32,
        0o050000,
        0o070000,
        0o110000,
        0o130000,
        0o150000,
        0o160000,
        0o160755,
        0o170000,
        0o177777,
        u32::MAX,
    ] {
        assert_eq!(FileType::try_from_mode(unknown), None);
    }
}

#[test]
fn to_mode_masks_file_type_bits_and_preserves_special_permissions() {
    let perm_with_dir_type = 0o040000u16 | 0o640;
    assert_eq!(
        FileType::RegularFile.to_mode(perm_with_dir_type),
        0o100000 | 0o640
    );

    assert_eq!(FileType::RegularFile.to_mode(0o4755), 0o104755);
    assert_eq!(FileType::Directory.to_mode(0o2755), 0o042755);
    assert_eq!(FileType::Directory.to_mode(0o1777), 0o041777);
    assert_eq!(FileType::Symlink.to_mode(u16::MAX), 0o127777);
}

#[cfg(unix)]
#[test]
#[allow(clippy::useless_conversion)]
fn file_type_mode_bits_match_libc() {
    let expected = [
        (FileType::NamedPipe, u32::from(libc::S_IFIFO)),
        (FileType::CharDevice, u32::from(libc::S_IFCHR)),
        (FileType::BlockDevice, u32::from(libc::S_IFBLK)),
        (FileType::Directory, u32::from(libc::S_IFDIR)),
        (FileType::RegularFile, u32::from(libc::S_IFREG)),
        (FileType::Symlink, u32::from(libc::S_IFLNK)),
        (FileType::Socket, u32::from(libc::S_IFSOCK)),
    ];

    for (kind, libc_bits) in expected {
        assert_eq!(kind.to_mode_bits(), libc_bits);
        assert_eq!(FileType::try_from_mode(libc_bits | 0o644), Some(kind));
        assert_eq!(kind.to_mode(0o644), libc_bits | 0o644);
    }
}

#[test]
fn file_type_supports_copy_debug_hashing_and_ordering() {
    let mut map = HashMap::new();
    let mut ordered = BTreeSet::new();

    for (kind, _, expected_debug) in ALL_VARIANTS {
        let copied = kind;
        assert_eq!(kind, copied);
        assert_eq!(debug_string(&kind), expected_debug);
        map.insert(kind, expected_debug);
        ordered.insert(kind);
    }

    assert_eq!(map.len(), ALL_VARIANTS.len());
    assert_eq!(ordered.len(), ALL_VARIANTS.len());
    for (kind, _, expected_debug) in ALL_VARIANTS {
        assert_eq!(map.get(&kind), Some(&expected_debug));
    }
}
