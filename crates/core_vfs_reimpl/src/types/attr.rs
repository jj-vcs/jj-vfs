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

//! Transport-agnostic file type and backend attribute types, shared with
//! `core_vfs`. The stat-level `FileAttr` stays in `crate::filesystem`: it
//! names inodes by `INodeNo`.

pub use core_vfs::core_vfs::types::BackendAttr;
pub use core_vfs::core_vfs::types::FileType;

#[cfg(all(test, unix))]
mod tests {
    use super::FileType;

    #[test]
    #[allow(clippy::useless_conversion)]
    fn posix_mode_constants_match_libc() {
        let cases = [
            (FileType::NamedPipe, libc::S_IFIFO),
            (FileType::CharDevice, libc::S_IFCHR),
            (FileType::Directory, libc::S_IFDIR),
            (FileType::BlockDevice, libc::S_IFBLK),
            (FileType::RegularFile, libc::S_IFREG),
            (FileType::Symlink, libc::S_IFLNK),
            (FileType::Socket, libc::S_IFSOCK),
        ];
        let not_format = !u32::from(libc::S_IFMT);
        for (kind, mode) in cases {
            let mode = u32::from(mode);
            assert_eq!(kind.to_mode_bits(), mode);
            // Every bit outside S_IFMT is ignored when parsing, and every
            // bit inside it is masked out of the permissions.
            assert_eq!(FileType::try_from_mode(mode | not_format), Some(kind));
            assert_eq!(kind.to_mode(u16::MAX), mode | (0xffff & not_format));
        }
    }
}
