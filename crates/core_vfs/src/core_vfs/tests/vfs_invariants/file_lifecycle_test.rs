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

use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::PathBuf;

use crate::core_vfs::fs_observer::RenameDestination;
use crate::core_vfs::tests::support::test_vfs::TestVfs;
use crate::core_vfs::tests::support::vfs_stubs::ObservedEvent;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::vfs_core::LookupResult;

#[test]
fn open_unlink_recreate_same_path_keeps_inodes_and_handles_independent() {
    // Arrange
    let vfs = TestVfs::new();
    let paths = vfs.paths();
    let ino1 = paths.write_file("/file.txt", "old content");
    let fh1 = vfs.open_rw(ino1);
    vfs.clear_events();

    // Act: unlink while fh1 is still open, then recreate and open the new file
    // concurrently so both inodes have live handles at the same time.
    vfs.unlink(InodeId::ROOT, "file.txt");
    let unlink_events = vfs.take_events();
    let dir_after_unlink = vfs.readdir_names(InodeId::ROOT);
    let lookup_after_unlink = vfs.lookup(InodeId::ROOT, "file.txt");
    let attr_unlinked = vfs.getattr(ino1);

    let ino2 = paths.write_file("/file.txt", "new content");
    let fh2 = vfs.open_rw(ino2);
    let read_old_before = vfs.read_all(ino1, fh1);
    vfs.write(ino1, fh1, 11, "!");
    let read_old_after = vfs.read_all(ino1, fh1);
    let read_new_via_fh2 = vfs.read_all(ino2, fh2);
    let resolved_ino = paths.ino("/file.txt");

    vfs.release(ino1, fh1);
    let open_count_ino2_after_fh1_release = vfs.open_count(ino2);
    vfs.release(ino2, fh2);

    // Assert
    assert_eq!(
        unlink_events,
        vec![ObservedEvent::Removed {
            parent_ino: InodeId::ROOT,
            parent_path: None,
            name: OsString::from("file.txt"),
            child_ino: ino1,
            child_kind: FileType::RegularFile,
            last_link: true,
        }]
    );
    assert!(dir_after_unlink.is_empty());
    assert_eq!(
        lookup_after_unlink,
        LookupResult::NotFound { can_cache: true }
    );
    assert_eq!(attr_unlinked.nlink, 0);
    assert_ne!(ino1, ino2);
    assert_ne!(fh1, fh2);
    assert_eq!(resolved_ino, ino2);
    assert_eq!(read_old_before, b"old content");
    assert_eq!(read_old_after, b"old content!");
    assert_eq!(read_new_via_fh2, b"new content");
    assert_eq!(open_count_ino2_after_fh1_release, 1);
    assert_eq!(vfs.open_count(ino2), 0);
}

#[test]
fn open_then_overwrite_rename_keeps_overwritten_handle_readable() {
    // Arrange
    let vfs = TestVfs::new();
    let paths = vfs.paths();
    let src_ino = paths.write_file("/src", "replacement");
    let dst_ino = paths.write_file("/dst", "original");
    let fh_dst = vfs.open_rw(dst_ino);
    vfs.clear_events();

    // Act
    vfs.rename(InodeId::ROOT, "src", InodeId::ROOT, "dst");
    let rename_events = vfs.take_events();
    let dst_lookup = vfs.lookup(InodeId::ROOT, "dst");
    let overwritten_attr = vfs.getattr(dst_ino);
    let overwritten_before = vfs.read_all(dst_ino, fh_dst);
    vfs.write(dst_ino, fh_dst, 8, "!");
    let overwritten_after = vfs.read_all(dst_ino, fh_dst);
    let surviving_bytes = paths.read_file("/dst");
    vfs.release(dst_ino, fh_dst);

    // Assert
    assert_eq!(
        rename_events,
        vec![ObservedEvent::Renamed {
            from_ino: InodeId::ROOT,
            from_path: None,
            from_name: OsString::from("src"),
            to_ino: InodeId::ROOT,
            to_path: None,
            to_name: OsString::from("dst"),
            moved_ino: src_ino,
            destination: RenameDestination::Overwritten {
                ino: dst_ino,
                was_last_link: true,
            },
        }]
    );
    assert!(matches!(
        dst_lookup,
        LookupResult::Found(entry) if entry.attr.ino == src_ino
    ));
    assert_eq!(overwritten_attr.nlink, 0);
    assert_eq!(overwritten_before, b"original");
    assert_eq!(overwritten_after, b"original!");
    assert_eq!(surviving_bytes, b"replacement");
}

#[test]
fn open_then_cross_dir_rename_preserves_handle_and_resolves_new_path_on_release() {
    // Arrange
    let vfs = TestVfs::with_paths();
    let paths = vfs.paths();
    let file_ino = paths.write_file("/a/old.txt", "payload");
    let dir_a = paths.ino("/a");
    let dir_b = vfs.mkdir(InodeId::ROOT, "b");
    let fh = vfs.open_rw(file_ino);

    // Act
    vfs.rename(dir_a, "old.txt", dir_b, "new.txt");
    vfs.write(file_ino, fh, 7, "!");
    let read_via_fh = vfs.read_all(file_ino, fh);
    vfs.clear_events();
    vfs.release(file_ino, fh);
    let release_events = vfs.take_events();
    let read_via_new_path = paths.read_file("/b/new.txt");

    // Assert
    assert_eq!(read_via_fh, b"payload!");
    assert_eq!(read_via_new_path, b"payload!");
    assert_eq!(
        release_events,
        vec![ObservedEvent::Release {
            ino: file_ino,
            fh,
            path: Some(PathBuf::from("/b/new.txt")),
            open_count: 0,
        }]
    );
    assert!(vfs.readdir_names(dir_a).is_empty());
    assert_eq!(vfs.readdir_names(dir_b), vec![OsString::from("new.txt")]);
}

#[test]
fn concurrent_open_reader_and_writer_share_content_and_track_open_count() {
    // Arrange
    let vfs = TestVfs::new();
    let paths = vfs.paths();
    let file_ino = paths.write_file("/shared.txt", "old");

    // Act
    let fh_rd = vfs.open(file_ino, libc::O_RDONLY);
    let count_after_rd = vfs.open_count(file_ino);
    let fh_rw = vfs.open(file_ino, libc::O_RDWR | libc::O_TRUNC);
    let count_after_rw = vfs.open_count(file_ino);

    vfs.write(file_ino, fh_rw, 0, "new");
    let read_via_rd = vfs.read_all(file_ino, fh_rd);

    vfs.release(file_ino, fh_rw);
    let count_after_release_rw = vfs.open_count(file_ino);
    let read_closed_err = vfs
        .core()
        .read(vfs.op(), file_ino, fh_rw, 0, 16)
        .unwrap_err();
    let read_remaining = vfs.read_all(file_ino, fh_rd);

    vfs.release(file_ino, fh_rd);
    let count_after_release_rd = vfs.open_count(file_ino);

    vfs.clear_events();
    let double_release_err = vfs.core().release(vfs.op(), file_ino, fh_rd).unwrap_err();
    let double_release_events = vfs.take_events();

    // Assert
    assert_ne!(fh_rd, fh_rw);
    assert_eq!(count_after_rd, 1);
    assert_eq!(count_after_rw, 2);
    assert_eq!(read_via_rd, b"new");
    assert_eq!(count_after_release_rw, 1);
    assert_eq!(read_closed_err.errno(), libc::EINVAL);
    assert_eq!(read_remaining, b"new");
    assert_eq!(count_after_release_rd, 0);
    assert_eq!(double_release_err.errno(), libc::EINVAL);
    assert_eq!(vfs.open_count(file_ino), 0);
    assert!(double_release_events.is_empty());
}

#[test]
fn mknod_creates_empty_regular_file_visible_in_parent() {
    let vfs = TestVfs::new();

    let file = vfs.mknod(InodeId::ROOT, "f");
    let attr = vfs.getattr(file);

    assert_eq!(attr.kind, FileType::RegularFile);
    assert_eq!(attr.size, 0);
    assert_eq!(attr.nlink, 1);
    assert_eq!(vfs.readdir_names(InodeId::ROOT), vec![OsString::from("f")]);
    assert_eq!(vfs.paths().ino("/f"), file);
}

#[test]
fn write_then_reopen_read_only_returns_written_bytes() {
    let vfs = TestVfs::new();
    let file = vfs.mknod(InodeId::ROOT, "f");

    let wr_fh = vfs.open(file, libc::O_WRONLY);
    vfs.write(file, wr_fh, 0, "Content!");
    vfs.release(file, wr_fh);
    let rd_fh = vfs.open(file, libc::O_RDONLY);
    let data = vfs.read_all(file, rd_fh);
    vfs.release(file, rd_fh);

    assert_eq!(data, b"Content!");
    assert_eq!(vfs.getattr(file).size, 8);
}

#[test]
fn mknod_existing_name_returns_eexist_without_notifying() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "keep");
    vfs.clear_events();

    let err = vfs
        .core()
        .mknod(vfs.op(), InodeId::ROOT, OsStr::new("f"), 0o644)
        .unwrap_err();

    assert_eq!(err.errno(), libc::EEXIST);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/f"), file);
    assert_eq!(vfs.paths().read_file("/f"), b"keep");
}

#[test]
fn unlink_missing_name_returns_enoent_without_notifying() {
    let vfs = TestVfs::new();
    vfs.clear_events();

    let err = vfs
        .core()
        .unlink(vfs.op(), InodeId::ROOT, OsStr::new("missing"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOENT);
    assert!(vfs.take_events().is_empty());
}

#[test]
fn open_directory_returns_eisdir() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "d");

    let err = vfs
        .core()
        .open(vfs.op(), dir, OpenFlags::new(libc::O_RDONLY))
        .unwrap_err();

    assert_eq!(err.errno(), libc::EISDIR);
}

#[test]
fn read_directory_returns_eisdir() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "d");

    let err = vfs
        .core()
        .read(vfs.op(), dir, FileHandle::new(0), 0, 16)
        .unwrap_err();

    assert_eq!(err.errno(), libc::EISDIR);
}

#[test]
fn write_directory_returns_einval() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "d");

    let err = vfs
        .core()
        .write(vfs.op(), dir, FileHandle::new(0), 0, b"data")
        .unwrap_err();

    assert_eq!(err.errno(), libc::EINVAL);
}

#[test]
fn write_after_release_returns_einval() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    let fh = vfs.open_rw(file);
    vfs.release(file, fh);

    let err = vfs.core().write(vfs.op(), file, fh, 0, b"x").unwrap_err();

    assert_eq!(err.errno(), libc::EINVAL);
    assert_eq!(vfs.paths().read_file("/f"), b"data");
}

#[test]
fn read_at_offset_returns_requested_slice() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "abcdef");
    let fh = vfs.open(file, libc::O_RDONLY);

    let bytes = vfs.core().read(vfs.op(), file, fh, 2, 3).unwrap();
    vfs.release(file, fh);

    assert_eq!(bytes, b"cde");
}

#[test]
fn read_past_end_returns_no_bytes() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "abc");
    let fh = vfs.open(file, libc::O_RDONLY);

    let bytes = vfs.core().read(vfs.op(), file, fh, 10, 4).unwrap();
    vfs.release(file, fh);

    assert!(bytes.is_empty());
}

#[test]
fn write_mid_file_overwrites_bytes_without_changing_size() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "abcdef");
    let fh = vfs.open_rw(file);

    vfs.write(file, fh, 1, "XY");
    vfs.release(file, fh);

    assert_eq!(vfs.paths().read_file("/f"), b"aXYdef");
    assert_eq!(vfs.getattr(file).size, 6);
}

#[test]
fn write_past_end_zero_fills_gap() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "ab");
    let fh = vfs.open_rw(file);

    vfs.write(file, fh, 5, "z");
    vfs.release(file, fh);

    assert_eq!(vfs.paths().read_file("/f"), b"ab\0\0\0z");
    assert_eq!(vfs.getattr(file).size, 6);
}

#[test]
fn read_at_successive_offsets_returns_each_chunk_of_large_file() {
    let vfs = TestVfs::new();
    let content: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
    let file = vfs.paths().write_file("/big", &content);
    let fh = vfs.open(file, libc::O_RDONLY);

    let first = vfs.core().read(vfs.op(), file, fh, 0, 4096).unwrap();
    let second = vfs.core().read(vfs.op(), file, fh, 4096, 4096).unwrap();
    let last = vfs.core().read(vfs.op(), file, fh, 8192, 4096).unwrap();
    let past_eof = vfs.core().read(vfs.op(), file, fh, 10_000, 4096).unwrap();

    assert_eq!(first, content[..4096]);
    assert_eq!(second, content[4096..8192]);
    assert_eq!(last, content[8192..]);
    assert!(past_eof.is_empty());
}

#[test]
fn open_write_only_with_o_trunc_empties_file() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "content");

    let fh = vfs.open(file, libc::O_WRONLY | libc::O_TRUNC);
    vfs.release(file, fh);

    assert_eq!(vfs.getattr(file).size, 0);
    assert!(vfs.paths().read_file("/f").is_empty());
}

#[test]
fn open_read_only_with_o_trunc_keeps_content() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "content");

    let fh = vfs.open(file, libc::O_RDONLY | libc::O_TRUNC);
    vfs.release(file, fh);

    assert_eq!(vfs.paths().read_file("/f"), b"content");
}

#[test]
fn setattr_size_shrinks_file() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "content");

    vfs.core()
        .setattr(
            vfs.op(),
            file,
            None,
            None,
            None,
            Some(4),
            None,
            None,
            None,
            None,
        )
        .unwrap();

    assert_eq!(vfs.paths().read_file("/f"), b"cont");
    assert_eq!(vfs.getattr(file).size, 4);
}

#[test]
fn setattr_size_grows_file_with_zeros() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "ab");

    vfs.core()
        .setattr(
            vfs.op(),
            file,
            None,
            None,
            None,
            Some(4),
            None,
            None,
            None,
            None,
        )
        .unwrap();

    assert_eq!(vfs.paths().read_file("/f"), b"ab\0\0");
}

#[test]
fn setattr_size_through_open_handle_truncates_file() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "content");
    let fh = vfs.open_rw(file);

    vfs.core()
        .setattr(
            vfs.op(),
            file,
            None,
            None,
            None,
            Some(2),
            None,
            None,
            None,
            Some(fh),
        )
        .unwrap();
    let via_handle = vfs.read_all(file, fh);
    vfs.release(file, fh);

    assert_eq!(via_handle, b"co");
    assert_eq!(vfs.getattr(file).size, 2);
}

#[test]
fn setattr_size_grow_through_open_handle_then_write_near_end_reads_back() {
    let vfs = TestVfs::new();
    let file = vfs.mknod(InodeId::ROOT, "f");
    let fh = vfs.open_rw(file);

    vfs.core()
        .setattr(
            vfs.op(),
            file,
            None,
            None,
            None,
            Some(8),
            None,
            None,
            None,
            Some(fh),
        )
        .unwrap();
    vfs.write(file, fh, 6, "hi");
    let via_handle = vfs.read_all(file, fh);
    vfs.release(file, fh);

    assert_eq!(via_handle, b"\0\0\0\0\0\0hi");
    assert_eq!(vfs.getattr(file).size, 8);
}

#[test]
fn fallocate_past_end_grows_file_with_zeros() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "ab");
    let fh = vfs.open_rw(file);

    vfs.core().fallocate(vfs.op(), file, fh, 0, 5, 0).unwrap();
    vfs.release(file, fh);

    assert_eq!(vfs.paths().read_file("/f"), b"ab\0\0\0");
}

#[test]
fn fallocate_within_size_keeps_bytes_and_size() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "abcd");
    let fh = vfs.open_rw(file);

    vfs.core().fallocate(vfs.op(), file, fh, 1, 2, 0).unwrap();
    vfs.release(file, fh);

    assert_eq!(vfs.paths().read_file("/f"), b"abcd");
}

#[test]
fn fallocate_unsupported_mode_returns_eopnotsupp() {
    // Linux's FALLOC_FL_PUNCH_HOLE. The mode is fallocate(2)'s, as FUSE passes
    // it, but libc doesn't expose the flag on macOS.
    const FALLOC_FL_PUNCH_HOLE: i32 = 0x02;
    #[cfg(target_os = "linux")]
    assert_eq!(FALLOC_FL_PUNCH_HOLE, libc::FALLOC_FL_PUNCH_HOLE);
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "abcd");
    let fh = vfs.open_rw(file);

    let err = vfs
        .core()
        .fallocate(vfs.op(), file, fh, 0, 4, FALLOC_FL_PUNCH_HOLE)
        .unwrap_err();
    vfs.release(file, fh);

    assert_eq!(err.errno(), libc::EOPNOTSUPP);
    assert_eq!(vfs.paths().read_file("/f"), b"abcd");
}
