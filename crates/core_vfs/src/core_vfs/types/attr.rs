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

//! Transport-agnostic file type and attribute types.

use std::time::SystemTime;

use crate::core_vfs::types::InodeId;

// Portable POSIX `st_mode` file-type mask and constants. Defined explicitly as
// `u32` octal literals rather than referencing `libc::S_IF*` directly because
// `libc::S_IF*` is `u16` on macOS and several constants (`S_IFLNK`, `S_IFSOCK`,
// `S_IFIFO`, `S_IFBLK`) are absent from `libc` on Windows. Parity with `libc`
// is asserted under `#[cfg(unix)]` tests below.
const S_IFMT: u32 = 0o170000;
const S_IFIFO: u32 = 0o010000;
const S_IFCHR: u32 = 0o020000;
const S_IFDIR: u32 = 0o040000;
const S_IFBLK: u32 = 0o060000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;
const S_IFSOCK: u32 = 0o140000;

/// Kind of filesystem entry (regular file, directory, symlink, or special).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileType {
    /// Named pipe (`S_IFIFO`).
    NamedPipe,
    /// Character device (`S_IFCHR`).
    CharDevice,
    /// Block device (`S_IFBLK`).
    BlockDevice,
    /// Directory (`S_IFDIR`).
    Directory,
    /// Regular file (`S_IFREG`).
    RegularFile,
    /// Symbolic link (`S_IFLNK`).
    Symlink,
    /// Unix domain socket (`S_IFSOCK`).
    Socket,
}

impl FileType {
    /// Parses the POSIX file-type bits (`mode & S_IFMT`) from a raw `st_mode`
    /// value.
    ///
    /// Modes with no file-type bits set (`(mode & S_IFMT) == 0`, such as bare
    /// permission values like `0o644`) map to [`FileType::RegularFile`].
    /// Unknown non-zero file-type bits return `None`.
    #[inline]
    pub const fn try_from_mode(mode: u32) -> Option<Self> {
        match mode & S_IFMT {
            S_IFDIR => Some(Self::Directory),
            S_IFREG | 0 => Some(Self::RegularFile),
            S_IFLNK => Some(Self::Symlink),
            S_IFSOCK => Some(Self::Socket),
            S_IFIFO => Some(Self::NamedPipe),
            S_IFCHR => Some(Self::CharDevice),
            S_IFBLK => Some(Self::BlockDevice),
            _ => None,
        }
    }

    /// Returns the POSIX `S_IF*` file-type mode bits for this file type.
    #[inline]
    pub const fn to_mode_bits(self) -> u32 {
        match self {
            Self::NamedPipe => S_IFIFO,
            Self::CharDevice => S_IFCHR,
            Self::BlockDevice => S_IFBLK,
            Self::Directory => S_IFDIR,
            Self::RegularFile => S_IFREG,
            Self::Symlink => S_IFLNK,
            Self::Socket => S_IFSOCK,
        }
    }

    /// Combines this file type's POSIX `S_IF*` bits with permission bits into
    /// a full `st_mode` value.
    ///
    /// Any file-type bits set in `perm` (`S_IFMT`) are masked out before
    /// combining, while special permission bits (setuid, setgid, sticky) are
    /// preserved.
    #[inline]
    pub const fn to_mode(self, perm: u16) -> u32 {
        self.to_mode_bits() | ((perm as u32) & !S_IFMT)
    }
}

/// File attributes owned and reported by a VFS backend.
///
/// Higher-level VFS layers manage attributes such as inode numbers (`ino`) and
/// link counts, while backends remain responsible for the subset captured here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BackendAttr {
    /// File size in bytes.
    pub size: u64,
    /// Block size to report from `stat()`. Backends backed by a real filesystem
    /// should prefer the value returned by that filesystem, or `4096` if
    /// unsure.
    pub blksize: u32,
    /// Time of last access.
    pub atime: SystemTime,
    /// Time of last modification.
    pub mtime: SystemTime,
    /// Time of last status change.
    pub ctime: SystemTime,
    /// POSIX permission bits.
    pub perm: u16,
    /// Kind of filesystem entry.
    pub kind: FileType,
}

impl BackendAttr {
    /// Returns default attributes for an empty regular file (`size = 0`,
    /// `blksize = 4096`, `UNIX_EPOCH` timestamps, mode `0o644`).
    #[inline]
    pub const fn default_for_file() -> Self {
        Self {
            size: 0,
            blksize: 4096,
            atime: SystemTime::UNIX_EPOCH,
            mtime: SystemTime::UNIX_EPOCH,
            ctime: SystemTime::UNIX_EPOCH,
            perm: 0o644,
            kind: FileType::RegularFile,
        }
    }
}

/// Complete cross-platform filesystem entry attributes (`stat` metadata).
///
/// Retains creation time (`crtime`), device ID (`rdev`), and platform flags
/// (`flags`) alongside POSIX fields so Unix, macOS, and Windows adapters map
/// cleanly without data loss.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileAttr {
    /// Inode identifier.
    pub ino: InodeId,
    /// Size in bytes.
    pub size: u64,
    /// Allocated size in 512-byte blocks.
    pub blocks: u64,
    /// Time of last access.
    pub atime: SystemTime,
    /// Time of last modification.
    pub mtime: SystemTime,
    /// Time of last metadata status change.
    pub ctime: SystemTime,
    /// Time of creation (used on platforms such as macOS and Windows).
    pub crtime: SystemTime,
    /// Kind of filesystem entry.
    pub kind: FileType,
    /// POSIX permission bits.
    pub perm: u16,
    /// Number of hard links.
    pub nlink: u32,
    /// Owner user ID.
    pub uid: u32,
    /// Owner group ID.
    pub gid: u32,
    /// Device ID for special files.
    pub rdev: u32,
    /// Preferred I/O block size reported by `stat()`.
    pub blksize: u32,
    /// Platform-specific file flags (e.g., BSD/macOS `chflags(2)`).
    pub flags: u32,
}

impl FileAttr {
    /// Returns a zero-initialized [`FileAttr`] (`ino = InodeId::INVALID`,
    /// `UNIX_EPOCH` timestamps, `kind = FileType::RegularFile`, all numeric
    /// fields `0`).
    #[inline]
    pub const fn zero() -> Self {
        Self {
            ino: InodeId::INVALID,
            size: 0,
            blocks: 0,
            atime: SystemTime::UNIX_EPOCH,
            mtime: SystemTime::UNIX_EPOCH,
            ctime: SystemTime::UNIX_EPOCH,
            crtime: SystemTime::UNIX_EPOCH,
            kind: FileType::RegularFile,
            perm: 0,
            nlink: 0,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 0,
            flags: 0,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::S_IFBLK;
    use super::S_IFCHR;
    use super::S_IFDIR;
    use super::S_IFIFO;
    use super::S_IFLNK;
    use super::S_IFMT;
    use super::S_IFREG;
    use super::S_IFSOCK;

    #[test]
    #[allow(clippy::useless_conversion)]
    fn posix_mode_constants_match_libc() {
        assert_eq!(S_IFMT, u32::from(libc::S_IFMT));
        assert_eq!(S_IFIFO, u32::from(libc::S_IFIFO));
        assert_eq!(S_IFCHR, u32::from(libc::S_IFCHR));
        assert_eq!(S_IFDIR, u32::from(libc::S_IFDIR));
        assert_eq!(S_IFBLK, u32::from(libc::S_IFBLK));
        assert_eq!(S_IFREG, u32::from(libc::S_IFREG));
        assert_eq!(S_IFLNK, u32::from(libc::S_IFLNK));
        assert_eq!(S_IFSOCK, u32::from(libc::S_IFSOCK));
    }
}
