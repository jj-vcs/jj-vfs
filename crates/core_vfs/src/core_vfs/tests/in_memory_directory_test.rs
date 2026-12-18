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
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::core_vfs::backends::InMemoryDirectory;
use crate::core_vfs::backends::StaticFile;
use crate::core_vfs::error::VfsError;
use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::inode::InodeKind;
use crate::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use crate::core_vfs::test_fs_context::TestFsContext;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::user_context::UserContext;

fn make_test_context() -> TestFsContext {
    TestFsContext::new()
        .with_user(UserContext::new(1000, 2000))
        .with_allocator(SequentialInodeIdAllocator::starting_at(100))
}

fn collect_readdir(
    dir: &InMemoryDirectory,
    parent_ino: InodeId,
    offset: u64,
    limit: Option<usize>,
) -> Vec<(InodeId, u64, FileType, OsString)> {
    let mut out = Vec::new();
    dir.readdir(parent_ino, offset, &mut |ino, next_off, kind, name| {
        if let Some(max) = limit
            && out.len() >= max
        {
            return true;
        }
        out.push((ino, next_off, kind, name.to_os_string()));
        false
    })
    .unwrap();
    out
}

#[test]
fn new_sets_default_directory_attributes() {
    // Arrange
    let ino = InodeId::new(10);
    let now = UNIX_EPOCH + Duration::from_secs(42);
    let mode = 0o040_755;

    // Act
    let dir = InMemoryDirectory::new(ino, mode, now);

    // Assert
    let attr = dir.attributes();
    assert_eq!(dir.inode_id(), ino);
    assert!(dir.is_empty());
    assert_eq!(dir.len(), 0);
    assert_eq!(attr.kind, FileType::Directory);
    assert_eq!(attr.perm, 0o755);
    assert_eq!(attr.size, 0);
    assert_eq!(attr.blksize, 4096);
    assert_eq!(attr.atime, now);
    assert_eq!(attr.mtime, now);
    assert_eq!(attr.ctime, now);
}

#[test]
fn with_metadata_preserves_distinct_timestamps_and_masks_perm() {
    // Arrange
    let ino = InodeId::new(11);
    let atime = UNIX_EPOCH + Duration::from_secs(1);
    let mtime = UNIX_EPOCH + Duration::from_secs(2);
    let ctime = UNIX_EPOCH + Duration::from_secs(3);

    // Act
    let dir = InMemoryDirectory::with_metadata(ino, 0xffff, atime, mtime, ctime);

    // Assert
    let attr = dir.attributes();
    assert_eq!(attr.kind, FileType::Directory);
    assert_eq!(attr.perm, 0o7777);
    assert_eq!(attr.atime, atime);
    assert_eq!(attr.mtime, mtime);
    assert_eq!(attr.ctime, ctime);
}

#[test]
fn add_lookup_and_find_name_by_inode_round_trip() {
    // Arrange
    let mut dir = InMemoryDirectory::new(InodeId::new(10), 0o755, UNIX_EPOCH);
    let child_ino = InodeId::new(20);

    // Act
    dir.add_child(OsString::from("file.txt"), child_ino, FileType::RegularFile)
        .unwrap();

    // Assert
    assert!(!dir.is_empty());
    assert_eq!(dir.len(), 1);
    assert!(dir.contains(OsStr::new("file.txt")));
    assert_eq!(dir.lookup(OsStr::new("file.txt")), Some(child_ino));
    assert_eq!(
        dir.find_name_by_inode(child_ino),
        Some(OsString::from("file.txt"))
    );
    assert_eq!(dir.lookup(OsStr::new("missing")), None);
    assert_eq!(dir.find_name_by_inode(InodeId::new(99)), None);
}

#[test]
fn add_child_rejects_duplicate_name_without_overwriting() {
    // Arrange
    let mut dir = InMemoryDirectory::new(InodeId::new(10), 0o755, UNIX_EPOCH);
    let first_ino = InodeId::new(20);
    let second_ino = InodeId::new(21);
    dir.add_child(OsString::from("dup"), first_ino, FileType::RegularFile)
        .unwrap();

    // Act
    let err = dir
        .add_child(OsString::from("dup"), second_ino, FileType::RegularFile)
        .unwrap_err();

    // Assert
    assert_eq!(err.kind(), VfsErrorKind::AlreadyExists);
    assert_eq!(dir.lookup(OsStr::new("dup")), Some(first_ino));
    assert_eq!(dir.len(), 1);
}

#[test]
fn remove_child_returns_inode_and_clears_entry() {
    // Arrange
    let mut dir = InMemoryDirectory::new(InodeId::new(10), 0o755, UNIX_EPOCH);
    let child_ino = InodeId::new(20);
    dir.add_child(OsString::from("a"), child_ino, FileType::RegularFile)
        .unwrap();

    // Act
    let removed = dir.remove_child(OsStr::new("a"));
    let second_remove = dir.remove_child(OsStr::new("a"));

    // Assert
    assert_eq!(removed, Some(child_ino));
    assert_eq!(second_remove, None);
    assert!(dir.is_empty());
    assert_eq!(dir.lookup(OsStr::new("a")), None);
    assert_eq!(dir.find_name_by_inode(child_ino), None);
}

#[test]
fn entry_names_yields_sorted_active_names() {
    // Arrange
    let mut dir = InMemoryDirectory::new(InodeId::new(10), 0o755, UNIX_EPOCH);
    dir.add_child(OsString::from("c"), InodeId::new(21), FileType::RegularFile)
        .unwrap();
    dir.add_child(OsString::from("a"), InodeId::new(22), FileType::RegularFile)
        .unwrap();
    dir.add_child(OsString::from("b"), InodeId::new(23), FileType::RegularFile)
        .unwrap();
    dir.remove_child(OsStr::new("b"));

    // Act
    let names: Vec<&OsStr> = dir.entry_names().collect();

    // Assert
    assert_eq!(names, vec![OsStr::new("a"), OsStr::new("c")]);
}

#[test]
fn readdir_emits_dot_dotdot_and_children_with_resumable_offsets() {
    // Arrange
    let dir_ino = InodeId::new(10);
    let parent_ino = InodeId::ROOT;
    let mut dir = InMemoryDirectory::new(dir_ino, 0o755, UNIX_EPOCH);
    dir.add_child(OsString::from("a"), InodeId::new(20), FileType::RegularFile)
        .unwrap();
    dir.add_child(OsString::from("b"), InodeId::new(21), FileType::Directory)
        .unwrap();

    // Act
    let full = collect_readdir(&dir, parent_ino, 0, None);
    let mut paged = Vec::new();
    let mut offset = 0;
    loop {
        let page = collect_readdir(&dir, parent_ino, offset, Some(1));
        let Some(entry) = page.into_iter().next() else {
            break;
        };
        offset = entry.1;
        paged.push(entry);
    }

    // Assert
    assert_eq!(full.len(), 4);
    assert_eq!(
        full[0],
        (dir_ino, 1, FileType::Directory, OsString::from("."))
    );
    assert_eq!(
        full[1],
        (parent_ino, 2, FileType::Directory, OsString::from(".."))
    );
    assert_eq!(paged, full);
    assert!(full.windows(2).all(|w| w[0].1 < w[1].1));
}

#[test]
fn readdir_offsets_remain_stable_across_insertions_and_deletions() {
    // Arrange
    let mut dir = InMemoryDirectory::new(InodeId::new(10), 0o755, UNIX_EPOCH);
    dir.add_child(OsString::from("a"), InodeId::new(20), FileType::RegularFile)
        .unwrap();
    dir.add_child(OsString::from("b"), InodeId::new(21), FileType::RegularFile)
        .unwrap();
    dir.add_child(OsString::from("c"), InodeId::new(22), FileType::RegularFile)
        .unwrap();

    // Act: read through the first child, then mutate before resuming.
    let first_batch = collect_readdir(&dir, InodeId::ROOT, 0, Some(3));
    let resume_offset = first_batch.last().unwrap().1;
    dir.remove_child(OsStr::new("a"));
    dir.remove_child(OsStr::new("b"));
    dir.add_child(OsString::from("d"), InodeId::new(23), FileType::RegularFile)
        .unwrap();
    let rest = collect_readdir(&dir, InodeId::ROOT, resume_offset, None);

    // Assert
    let rest_names: Vec<OsString> = rest.into_iter().map(|(_, _, _, name)| name).collect();
    assert_eq!(rest_names, vec![OsString::from("c"), OsString::from("d")]);
}

#[test]
fn setattr_updates_only_specified_fields() {
    // Arrange
    let initial = UNIX_EPOCH + Duration::from_secs(10);
    let new_mtime = UNIX_EPOCH + Duration::from_secs(20);
    let mut dir = InMemoryDirectory::new(InodeId::new(10), 0o755, initial);

    // Act
    let updated = dir.setattr(Some(128), None, Some(new_mtime), None, Some(0o1700));

    // Assert
    assert_eq!(updated, dir.attributes());
    assert_eq!(updated.size, 128);
    assert_eq!(updated.atime, initial);
    assert_eq!(updated.mtime, new_mtime);
    assert_eq!(updated.ctime, initial);
    assert_eq!(updated.perm, 0o1700);
}

#[test]
fn create_child_allocates_stores_and_links_inode() {
    // Arrange
    let env = make_test_context();
    let ctx = env.context();
    let dir_ino = InodeId::new(10);
    let mut dir = InMemoryDirectory::new(dir_ino, 0o755, SystemTime::UNIX_EPOCH);

    // Act
    let child_ino = dir
        .create_child(
            &ctx,
            OsStr::new("hello.txt"),
            FileType::RegularFile,
            |_ino| {
                Ok(InodeKind::File {
                    backend: Box::new(StaticFile::new(b"hi".to_vec())),
                    open_count: 0,
                })
            },
        )
        .unwrap();

    // Assert
    assert_eq!(dir.lookup(OsStr::new("hello.txt")), Some(child_ino));
    let stored_arc = ctx.inode_store.get_inode(child_ino).unwrap();
    let stored = stored_arc.lock().unwrap();
    assert_eq!(stored.id, child_ino);
    assert_eq!(stored.parents, vec![dir_ino]);
    assert_eq!(stored.uid, ctx.user_context.uid);
    assert_eq!(stored.gid, ctx.user_context.gid);
    assert_eq!(stored.file_type, FileType::RegularFile);
}

#[test]
fn create_child_rejects_duplicate_without_invoking_builder() {
    // Arrange
    let env = make_test_context();
    let ctx = env.context();
    let mut dir = InMemoryDirectory::new(InodeId::new(10), 0o755, UNIX_EPOCH);
    let existing_ino = InodeId::new(20);
    dir.add_child(OsString::from("dup"), existing_ino, FileType::RegularFile)
        .unwrap();
    let builder_called = AtomicBool::new(false);

    // Act
    let err = dir
        .create_child(&ctx, OsStr::new("dup"), FileType::RegularFile, |_| {
            builder_called.store(true, Ordering::Relaxed);
            Ok(InodeKind::File {
                backend: Box::new(StaticFile::new(Vec::new())),
                open_count: 0,
            })
        })
        .unwrap_err();

    // Assert
    assert_eq!(err.kind(), VfsErrorKind::AlreadyExists);
    assert!(!builder_called.load(Ordering::Relaxed));
    assert_eq!(dir.lookup(OsStr::new("dup")), Some(existing_ino));
}

#[test]
fn create_child_propagates_builder_error_without_leaving_entry_or_inode() {
    // Arrange
    let env = make_test_context();
    let ctx = env.context();
    let mut dir = InMemoryDirectory::new(InodeId::new(10), 0o755, UNIX_EPOCH);
    let mut attempted_ino = None;

    // Act
    let err = dir
        .create_child(&ctx, OsStr::new("fail.txt"), FileType::RegularFile, |ino| {
            attempted_ino = Some(ino);
            Err(VfsError::permission_denied("simulated backend failure"))
        })
        .unwrap_err();

    // Assert
    assert_eq!(err.kind(), VfsErrorKind::PermissionDenied);
    assert!(dir.is_empty());
    assert_eq!(dir.lookup(OsStr::new("fail.txt")), None);
    assert!(ctx.inode_store.get_inode(attempted_ino.unwrap()).is_none());
}

#[cfg(unix)]
#[test]
fn non_utf8_entry_names_round_trip() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::ffi::OsStringExt;

    // Arrange
    let mut dir = InMemoryDirectory::new(InodeId::new(10), 0o755, UNIX_EPOCH);
    let raw = b"bad\xffname";
    let name = OsString::from_vec(raw.to_vec());
    let child_ino = InodeId::new(20);

    // Act
    dir.add_child(name.clone(), child_ino, FileType::RegularFile)
        .unwrap();
    let looked_up = dir.lookup(&name);
    let reverse = dir.find_name_by_inode(child_ino);
    let entries = collect_readdir(&dir, InodeId::ROOT, 2, None);
    let removed = dir.remove_child(&name);

    // Assert
    assert_eq!(looked_up, Some(child_ino));
    assert_eq!(
        reverse.as_deref().map(OsStr::as_bytes),
        Some(raw.as_slice())
    );
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].3.as_bytes(), raw);
    assert_eq!(removed, Some(child_ino));
}
