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

use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::core_vfs::backends::FileBackend;
use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::backends::InMemoryFile;
use crate::core_vfs::backends::OpenResult;
use crate::core_vfs::clock::Clock;
use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::test_fs_context::TestFsContext;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::OpenFlags;

struct FixedClock(SystemTime);

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

fn time_at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

fn context_at(secs: u64) -> TestFsContext {
    TestFsContext::new().with_clock(Arc::new(FixedClock(time_at(secs))))
}

#[test]
fn new_initializes_empty_file_with_masked_perm_and_timestamps() {
    // Arrange
    let env = context_at(100);
    let ctx = env.context();
    let created = time_at(10);

    // Act
    let mut file = InMemoryFile::new(0o100_640, created);
    let attr = file.getattr(&ctx).expect("getattr must succeed");

    // Assert
    assert!(file.content().is_empty());
    assert_eq!(attr, file.attributes());
    assert_eq!(attr.kind, FileType::RegularFile);
    assert_eq!(attr.perm, 0o640);
    assert_eq!(attr.size, 0);
    assert_eq!(attr.blksize, 4096);
    assert_eq!(attr.atime, created);
    assert_eq!(attr.mtime, created);
    assert_eq!(attr.ctime, created);
    assert!(file.to_persisted_backend().is_none());
    assert!(file.get_persisted_metadata().is_none());
    assert!(!file.is_dirty());
}

#[test]
fn with_content_and_metadata_preserve_bytes_timestamps_and_masked_perm() {
    // Arrange
    let atime = time_at(1);
    let mtime = time_at(2);
    let ctime = time_at(3);

    // Act
    let with_content = InMemoryFile::with_content(b"hello".to_vec(), 0o104_755, time_at(20));
    let with_meta = InMemoryFile::with_metadata(b"ab".to_vec(), 0xffff, atime, mtime, ctime);

    // Assert
    assert_eq!(with_content.content(), b"hello");
    assert_eq!(with_content.attributes().size, 5);
    assert_eq!(with_content.attributes().perm, 0o4755);

    let meta_attr = with_meta.attributes();
    assert_eq!(with_meta.content(), b"ab");
    assert_eq!(meta_attr.size, 2);
    assert_eq!(meta_attr.perm, 0o7777);
    assert_eq!(meta_attr.atime, atime);
    assert_eq!(meta_attr.mtime, mtime);
    assert_eq!(meta_attr.ctime, ctime);
}

#[test]
fn read_returns_requested_slice_and_clamps_at_eof() {
    // Arrange
    let env = context_at(50);
    let ctx = env.context();
    let mut file = InMemoryFile::with_content(b"abcdef".to_vec(), 0o644, time_at(10));
    let mut mid = [0u8; 3];
    let mut tail = [0u8; 10];

    // Act
    let mid_read = file
        .read(&ctx, Some(FileDescriptor::Stateless), 2, &mut mid)
        .unwrap();
    let tail_read = file.read(&ctx, None, 4, &mut tail).unwrap();

    // Assert
    assert_eq!(mid_read, 3);
    assert_eq!(&mid, b"cde");
    assert_eq!(tail_read, 2);
    assert_eq!(&tail[..2], b"ef");
    assert_eq!(file.attributes().atime, time_at(10));
    assert_eq!(file.attributes().mtime, time_at(10));
    assert_eq!(file.attributes().ctime, time_at(10));
}

#[test]
fn read_at_or_past_eof_and_empty_buffer_return_zero() {
    // Arrange
    let env = context_at(50);
    let ctx = env.context();
    let mut file = InMemoryFile::with_content(b"abcdef".to_vec(), 0o644, time_at(10));
    let mut buf = [0u8; 4];

    // Act
    let at_eof = file.read(&ctx, None, 6, &mut buf).unwrap();
    let past_eof = file.read(&ctx, None, 100, &mut buf).unwrap();
    let empty_buf = file.read(&ctx, None, 0, &mut []).unwrap();

    // Assert
    assert_eq!(at_eof, 0);
    assert_eq!(past_eof, 0);
    assert_eq!(empty_buf, 0);
}

#[test]
fn read_rejects_negative_offset() {
    // Arrange
    let env = context_at(50);
    let ctx = env.context();
    let mut file = InMemoryFile::with_content(b"abc".to_vec(), 0o644, time_at(10));
    let mut buf = [0u8; 4];

    // Act
    let err = file.read(&ctx, None, -1, &mut buf).unwrap_err();

    // Assert
    assert_eq!(err.errno(), libc::EINVAL);
}

#[test]
fn write_empty_slice_past_eof_is_noop() {
    // Arrange
    let env = context_at(15);
    let ctx = env.context();
    let mut file = InMemoryFile::new(0o644, time_at(10));

    // Act
    let written = file
        .write(&ctx, Some(FileDescriptor::Stateless), 10, b"")
        .unwrap();

    // Assert
    assert_eq!(written, 0);
    assert!(file.content().is_empty());
    assert_eq!(file.attributes().size, 0);
    assert_eq!(file.attributes().mtime, time_at(10));
    assert_eq!(file.attributes().ctime, time_at(10));
}

#[test]
fn write_past_eof_zero_fills_gap_and_updates_mtime_ctime() {
    // Arrange
    let env = context_at(20);
    let ctx = env.context();
    let mut file = InMemoryFile::new(0o644, time_at(10));

    // Act
    let written = file.write(&ctx, None, 3, b"hi").unwrap();

    // Assert
    assert_eq!(written, 2);
    assert_eq!(file.content(), b"\0\0\0hi");
    assert_eq!(file.attributes().size, 5);
    assert_eq!(file.attributes().atime, time_at(10));
    assert_eq!(file.attributes().mtime, time_at(20));
    assert_eq!(file.attributes().ctime, time_at(20));
}

#[test]
fn write_mid_file_overwrites_without_shrinking_size() {
    // Arrange
    let env = context_at(30);
    let ctx = env.context();
    let mut file = InMemoryFile::with_content(b"\0\0\0hi".to_vec(), 0o644, time_at(10));

    // Act
    let written = file
        .write(&ctx, Some(FileDescriptor::Stateless), 1, b"XY")
        .unwrap();

    // Assert
    assert_eq!(written, 2);
    assert_eq!(file.content(), b"\0XYhi");
    assert_eq!(file.attributes().size, 5);
    assert_eq!(file.attributes().atime, time_at(10));
    assert_eq!(file.attributes().mtime, time_at(30));
    assert_eq!(file.attributes().ctime, time_at(30));
}

#[test]
fn write_rejects_negative_offset_and_overflow_without_mutating_state() {
    // Arrange
    let env = context_at(40);
    let ctx = env.context();
    let mut file = InMemoryFile::with_content(b"keep".to_vec(), 0o644, time_at(10));

    // Act
    let err_neg = file.write(&ctx, None, -1, b"z").unwrap_err();
    let err_overflow = file.write(&ctx, None, i64::MAX, b"z").unwrap_err();

    // Assert
    assert_eq!(err_neg.errno(), libc::EINVAL);
    assert_eq!(err_overflow.errno(), libc::EINVAL);
    assert_eq!(file.content(), b"keep");
    assert_eq!(file.attributes().mtime, time_at(10));
    assert_eq!(file.attributes().ctime, time_at(10));
}

#[test]
fn open_o_trunc_with_rdonly_leaves_content_and_timestamps_intact() {
    // Arrange
    let env = context_at(20);
    let ctx = env.context();
    let mut file = InMemoryFile::with_metadata(
        b"payload".to_vec(),
        0o644,
        time_at(10),
        time_at(11),
        time_at(12),
    );

    // Act
    let res = file
        .open(&ctx, OpenFlags::new(libc::O_RDONLY | libc::O_TRUNC))
        .unwrap();
    let release_res = file.release(&ctx, res.fd.clone());

    // Assert
    assert_eq!(
        res,
        OpenResult {
            fd: FileDescriptor::Stateless,
            can_cache: true,
        }
    );
    assert!(release_res.is_ok());
    assert_eq!(file.content(), b"payload");
    assert_eq!(file.attributes().size, 7);
    assert_eq!(file.attributes().atime, time_at(10));
    assert_eq!(file.attributes().mtime, time_at(11));
    assert_eq!(file.attributes().ctime, time_at(12));
}

#[test]
fn open_o_trunc_when_writable_clears_content_and_preserves_atime() {
    for (idx, flag) in [libc::O_WRONLY, libc::O_RDWR].into_iter().enumerate() {
        // Arrange
        let ts = 30 + idx as u64;
        let env = context_at(ts);
        let ctx = env.context();
        let mut file = InMemoryFile::with_metadata(
            b"payload".to_vec(),
            0o644,
            time_at(10),
            time_at(11),
            time_at(12),
        );

        // Act
        let res = file
            .open(&ctx, OpenFlags::new(flag | libc::O_TRUNC))
            .unwrap();
        let release_res = file.release(&ctx, res.fd.clone());

        // Assert
        assert_eq!(
            res,
            OpenResult {
                fd: FileDescriptor::Stateless,
                can_cache: true,
            }
        );
        assert!(release_res.is_ok());
        assert!(file.content().is_empty());
        assert_eq!(file.attributes().size, 0);
        assert_eq!(file.attributes().atime, time_at(10));
        assert_eq!(file.attributes().mtime, time_at(ts));
        assert_eq!(file.attributes().ctime, time_at(ts));
    }
}

#[test]
fn setattr_noop_preserves_all_timestamps() {
    // Arrange
    let env = context_at(20);
    let ctx = env.context();
    let mut file = InMemoryFile::with_metadata(
        b"hello".to_vec(),
        0o644,
        time_at(10),
        time_at(11),
        time_at(12),
    );

    // Act
    let attr = file
        .setattr(&ctx, None, None, None, None, None, None)
        .unwrap();

    // Assert
    assert_eq!(attr.atime, time_at(10));
    assert_eq!(attr.mtime, time_at(11));
    assert_eq!(attr.ctime, time_at(12));
}

#[test]
fn setattr_shrink_and_same_size_truncate_update_mtime_ctime() {
    // Arrange
    let env_shrink = context_at(30);
    let env_same = context_at(35);
    let mut file = InMemoryFile::with_metadata(
        b"hello world".to_vec(),
        0o644,
        time_at(10),
        time_at(11),
        time_at(12),
    );

    // Act
    let shrunk = file
        .setattr(
            &env_shrink.context(),
            Some(FileDescriptor::Stateless),
            Some(5),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let same = file
        .setattr(&env_same.context(), None, Some(5), None, None, None, None)
        .unwrap();

    // Assert
    assert_eq!(file.content(), b"hello");
    assert_eq!(shrunk.size, 5);
    assert_eq!(shrunk.atime, time_at(10));
    assert_eq!(shrunk.mtime, time_at(30));
    assert_eq!(shrunk.ctime, time_at(30));

    assert_eq!(same.size, 5);
    assert_eq!(same.atime, time_at(10));
    assert_eq!(same.mtime, time_at(35));
    assert_eq!(same.ctime, time_at(35));
}

#[test]
fn setattr_grow_zero_fills_and_respects_explicit_mtime() {
    // Arrange
    let env = context_at(40);
    let ctx = env.context();
    let mut file = InMemoryFile::with_content(b"hello".to_vec(), 0o644, time_at(10));

    // Act
    let grown = file
        .setattr(&ctx, None, Some(8), None, Some(time_at(25)), None, None)
        .unwrap();

    // Assert
    assert_eq!(file.content(), b"hello\0\0\0");
    assert_eq!(grown.size, 8);
    assert_eq!(grown.atime, time_at(10));
    assert_eq!(grown.mtime, time_at(25));
    assert_eq!(grown.ctime, time_at(40));
}

#[test]
fn setattr_perm_and_explicit_timestamps_update_only_specified_fields() {
    // Arrange
    let env_chmod = context_at(50);
    let env_times = context_at(60);
    let mut file = InMemoryFile::with_metadata(
        b"abc".to_vec(),
        0o644,
        time_at(10),
        time_at(25),
        time_at(12),
    );

    // Act
    let chmod = file
        .setattr(
            &env_chmod.context(),
            None,
            None,
            None,
            None,
            None,
            Some(0o17600),
        )
        .unwrap();
    let explicit = file
        .setattr(
            &env_times.context(),
            None,
            None,
            Some(time_at(45)),
            None,
            Some(time_at(55)),
            None,
        )
        .unwrap();

    // Assert
    assert_eq!(chmod.perm, 0o7600);
    assert_eq!(chmod.mtime, time_at(25));
    assert_eq!(chmod.ctime, time_at(50));

    assert_eq!(explicit.perm, 0o7600);
    assert_eq!(explicit.atime, time_at(45));
    assert_eq!(explicit.mtime, time_at(25));
    assert_eq!(explicit.ctime, time_at(55));
}

#[test]
fn setattr_out_of_range_size_fails_atomically() {
    // Arrange
    let env = context_at(99);
    let ctx = env.context();
    let mut file = InMemoryFile::with_metadata(
        b"keep".to_vec(),
        0o644,
        time_at(10),
        time_at(11),
        time_at(12),
    );

    // Act
    let err = file
        .setattr(
            &ctx,
            None,
            Some(u64::MAX),
            Some(time_at(90)),
            Some(time_at(91)),
            Some(time_at(92)),
            Some(0o600),
        )
        .unwrap_err();

    // Assert
    assert_eq!(err.errno(), libc::EINVAL);
    assert_eq!(file.content(), b"keep");
    let attr = file.attributes();
    assert_eq!(attr.size, 4);
    assert_eq!(attr.perm, 0o644);
    assert_eq!(attr.atime, time_at(10));
    assert_eq!(attr.mtime, time_at(11));
    assert_eq!(attr.ctime, time_at(12));
}

#[test]
fn fallocate_within_size_preserves_bytes_and_bumps_ctime_only() {
    // Arrange
    let env = context_at(20);
    let ctx = env.context();
    let mut file = InMemoryFile::with_metadata(
        b"abcd".to_vec(),
        0o644,
        time_at(10),
        time_at(11),
        time_at(12),
    );

    // Act
    file.fallocate(&ctx, FileDescriptor::Stateless, 1, 2, 0)
        .unwrap();

    // Assert
    assert_eq!(file.content(), b"abcd");
    assert_eq!(file.attributes().size, 4);
    assert_eq!(file.attributes().atime, time_at(10));
    assert_eq!(file.attributes().mtime, time_at(11));
    assert_eq!(file.attributes().ctime, time_at(20));
}

#[test]
fn fallocate_past_eof_zero_fills_and_updates_size_mtime_ctime() {
    // Arrange
    let env = context_at(30);
    let ctx = env.context();
    let mut file = InMemoryFile::with_metadata(
        b"abcd".to_vec(),
        0o644,
        time_at(10),
        time_at(11),
        time_at(12),
    );

    // Act
    file.fallocate(&ctx, FileDescriptor::Stateless, 2, 5, 0)
        .unwrap();

    // Assert
    assert_eq!(file.content(), b"abcd\0\0\0");
    assert_eq!(file.attributes().size, 7);
    assert_eq!(file.attributes().atime, time_at(10));
    assert_eq!(file.attributes().mtime, time_at(30));
    assert_eq!(file.attributes().ctime, time_at(30));
}

#[test]
fn fallocate_rejects_zero_length_overflow_and_unsupported_mode() {
    // Arrange
    let env = context_at(40);
    let ctx = env.context();
    let mut file = InMemoryFile::with_content(b"abcd".to_vec(), 0o644, time_at(10));

    // Act
    let err_zero = file
        .fallocate(&ctx, FileDescriptor::Stateless, 0, 0, 0)
        .unwrap_err();
    let err_overflow = file
        .fallocate(&ctx, FileDescriptor::Stateless, u64::MAX, 1, 0)
        .unwrap_err();
    let err_mode = file
        .fallocate(&ctx, FileDescriptor::Stateless, 0, 4, 1)
        .unwrap_err();

    // Assert
    assert_eq!(err_zero.errno(), libc::EINVAL);
    assert_eq!(err_overflow.errno(), libc::EINVAL);
    assert_eq!(err_mode.kind(), VfsErrorKind::Unimplemented);
    assert_eq!(err_mode.errno(), libc::EOPNOTSUPP);
    assert_eq!(file.attributes().size, 4);
    assert_eq!(file.attributes().ctime, time_at(10));
}

#[test]
fn native_handle_is_rejected_across_operations() {
    // Arrange
    let env = context_at(50);
    let ctx = env.context();
    let mut file = InMemoryFile::with_content(b"data".to_vec(), 0o644, time_at(10));
    let native = FileDescriptor::NativeHandle(FileHandle::new(7));
    let mut buf = [0u8; 4];

    // Act
    let read_err = file
        .read(&ctx, Some(native.clone()), 0, &mut buf)
        .unwrap_err();
    let write_err = file.write(&ctx, Some(native.clone()), 0, b"x").unwrap_err();
    let setattr_err = file
        .setattr(
            &ctx,
            Some(native.clone()),
            Some(0),
            None,
            None,
            None,
            Some(0o600),
        )
        .unwrap_err();
    let fallocate_err = file.fallocate(&ctx, native.clone(), 0, 8, 0).unwrap_err();
    let release_err = file.release(&ctx, native).unwrap_err();

    // Assert
    assert_eq!(read_err.errno(), libc::EINVAL);
    assert_eq!(write_err.errno(), libc::EINVAL);
    assert_eq!(setattr_err.errno(), libc::EINVAL);
    assert_eq!(fallocate_err.errno(), libc::EINVAL);
    assert_eq!(release_err.errno(), libc::EINVAL);
    assert_eq!(file.content(), b"data");
    assert_eq!(file.attributes().perm, 0o644);
    assert_eq!(file.attributes().mtime, time_at(10));
}
