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
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::core_vfs::backends::DirectoryBackend;
use crate::core_vfs::backends::InMemoryDirectoryBackend;
use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use crate::core_vfs::test_fs_context::TestFsContext;
use crate::core_vfs::tests::support::vfs_stubs::FixedClock;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;

fn time_at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

fn context_at(secs: u64) -> TestFsContext {
    TestFsContext::new()
        .with_clock(Arc::new(FixedClock(time_at(secs))))
        .with_allocator(SequentialInodeIdAllocator::starting_at(100))
}

#[test]
fn mknod_creates_writable_in_memory_file_for_regular_and_bare_modes() {
    // Arrange
    let env = context_at(200);
    let ctx = env.context();
    let dir_ino = InodeId::new(10);
    let mut dir = InMemoryDirectoryBackend::new(dir_ino, 0o755, time_at(100));

    // Act
    let bare_ino = dir.mknod(&ctx, OsStr::new("bare.txt"), 0o644).unwrap();
    let reg_ino = dir
        .mknod(
            &ctx,
            OsStr::new("reg.txt"),
            FileType::RegularFile.to_mode(0o600),
        )
        .unwrap();

    // Assert
    assert_eq!(dir.get_children_count(&ctx).unwrap(), 2);
    assert_eq!(
        dir.lookup(&ctx, OsStr::new("bare.txt")).unwrap(),
        Some(bare_ino)
    );
    assert_eq!(
        dir.find_name_by_inode(&ctx, reg_ino).unwrap(),
        Some(OsString::from("reg.txt"))
    );

    let inode_arc = env.inode_store().get_inode(bare_ino).unwrap();
    let mut inode = inode_arc.lock().unwrap();
    assert_eq!(inode.parents, vec![dir_ino]);
    assert_eq!(inode.file_type, FileType::RegularFile);
    let InodeKind::File {
        backend,
        open_count,
    } = &mut inode.inode_kind
    else {
        panic!("expected file inode");
    };
    assert_eq!(*open_count, 0);
    let attr = backend.getattr(&ctx).unwrap();
    assert_eq!(attr.perm, 0o644);
    assert_eq!(attr.mtime, time_at(200));

    let written = backend.write(&ctx, None, 0, b"hello").unwrap();
    assert_eq!(written, 5);
    let mut buf = [0u8; 5];
    let read = backend.read(&ctx, None, 0, &mut buf).unwrap();
    assert_eq!(&buf[..read], b"hello");

    let reg_arc = env.inode_store().get_inode(reg_ino).unwrap();
    let mut reg_inode = reg_arc.lock().unwrap();
    assert_eq!(reg_inode.getattr(&ctx).unwrap().perm, 0o600);
}

#[test]
fn mknod_rejects_non_regular_file_modes_without_mutating_state() {
    // Arrange
    let env = context_at(200);
    let ctx = env.context();
    let mut dir = InMemoryDirectoryBackend::new(InodeId::new(10), 0o755, time_at(100));
    let invalid_modes = [
        FileType::NamedPipe.to_mode(0o644),
        FileType::Socket.to_mode(0o644),
        FileType::Directory.to_mode(0o755),
        FileType::Symlink.to_mode(0o777),
        FileType::CharDevice.to_mode(0o600),
        FileType::BlockDevice.to_mode(0o600),
        0o170_644,
    ];

    // Act & Assert
    for mode in invalid_modes {
        let err = dir
            .mknod(&ctx, OsStr::new("bad"), mode)
            .expect_err("non-regular mknod mode must fail");
        assert_eq!(err.kind(), VfsErrorKind::InvalidArgument);
        assert_eq!(err.errno(), libc::EINVAL);
    }
    assert!(dir.is_empty(&ctx).unwrap());
    assert!(env.inode_store().get_inode(InodeId::new(100)).is_none());
}

#[test]
fn mkdir_creates_recursive_in_memory_directory_backend() {
    // Arrange
    let env = context_at(300);
    let ctx = env.context();
    let root_ino = InodeId::new(10);
    let mut root = InMemoryDirectoryBackend::new(root_ino, 0o755, time_at(100));

    // Act
    let sub_ino = root.mkdir(&ctx, OsStr::new("sub"), 0o700).unwrap();
    let nested_file_ino = {
        let sub_arc = env.inode_store().get_inode(sub_ino).unwrap();
        let mut sub_inode = sub_arc.lock().unwrap();
        assert_eq!(sub_inode.parents, vec![root_ino]);
        assert_eq!(sub_inode.file_type, FileType::Directory);
        let sub_dir = sub_inode.try_as_dir_mut().unwrap();
        let attr = sub_dir.getattr(&ctx).unwrap();
        assert_eq!(attr.perm, 0o700);
        assert_eq!(attr.mtime, time_at(300));
        sub_dir.mknod(&ctx, OsStr::new("leaf.txt"), 0o644).unwrap()
    };

    // Assert
    let leaf_arc = env.inode_store().get_inode(nested_file_ino).unwrap();
    let leaf = leaf_arc.lock().unwrap();
    assert_eq!(leaf.parents, vec![sub_ino]);
    assert_eq!(leaf.file_type, FileType::RegularFile);
}

#[test]
fn symlink_creates_in_memory_symlink_child() {
    // Arrange
    let env = context_at(400);
    let ctx = env.context();
    let dir_ino = InodeId::new(10);
    let mut dir = InMemoryDirectoryBackend::new(dir_ino, 0o755, time_at(100));

    // Act
    let link_ino = dir
        .symlink(&ctx, OsStr::new("link"), OsStr::new("../target"))
        .unwrap();

    // Assert
    assert_eq!(
        dir.lookup(&ctx, OsStr::new("link")).unwrap(),
        Some(link_ino)
    );
    let link_arc = env.inode_store().get_inode(link_ino).unwrap();
    let mut link_inode = link_arc.lock().unwrap();
    assert_eq!(link_inode.parents, vec![dir_ino]);
    assert_eq!(link_inode.file_type, FileType::Symlink);
    let InodeKind::Symlink { backend } = &mut link_inode.inode_kind else {
        panic!("expected symlink inode");
    };
    assert_eq!(backend.readlink().unwrap(), OsString::from("../target"));
    let attr = backend.getattr(&ctx).unwrap();
    assert_eq!(attr.size, "../target".len() as u64);
    assert_eq!(attr.mtime, time_at(400));
}
