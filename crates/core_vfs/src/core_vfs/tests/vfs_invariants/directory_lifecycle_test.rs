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

use crate::core_vfs::tests::support::test_vfs::TestVfs;
use crate::core_vfs::tests::support::vfs_stubs::ObservedEvent;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::OpenFlags;
use crate::core_vfs::vfs_core::LookupResult;

#[test]
fn mkdir_new_directory_is_empty_with_directory_attrs() {
    let vfs = TestVfs::new();

    let dir = vfs.mkdir(InodeId::ROOT, "d1");
    let attr = vfs.getattr(dir);

    assert_eq!(attr.kind, FileType::Directory);
    assert_eq!(attr.perm, 0o755);
    assert!(vfs.readdir_names(dir).is_empty());
}

#[test]
fn mkdir_multiple_directories_are_listed_in_parent() {
    let vfs = TestVfs::new();

    vfs.mkdir(InodeId::ROOT, "d1");
    vfs.mkdir(InodeId::ROOT, "d2");

    assert_eq!(
        vfs.readdir_names(InodeId::ROOT),
        vec![OsString::from("d1"), OsString::from("d2")]
    );
}

#[test]
fn mkdir_inside_subdirectory_is_resolvable_by_nested_path() {
    let vfs = TestVfs::new();
    let d1 = vfs.mkdir(InodeId::ROOT, "d1");

    let sub = vfs.mkdir(d1, "sub");

    assert_eq!(vfs.readdir_names(d1), vec![OsString::from("sub")]);
    assert_eq!(vfs.paths().ino("/d1/sub"), sub);
}

#[test]
fn mkdir_existing_name_returns_eexist_without_notifying() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "d1");
    vfs.clear_events();

    let err = vfs
        .core()
        .mkdir(vfs.op(), InodeId::ROOT, OsStr::new("d1"), 0o755)
        .unwrap_err();

    assert_eq!(err.errno(), libc::EEXIST);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/d1"), dir);
}

#[test]
fn mkdir_under_regular_file_returns_enotdir_without_notifying() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/file", "data");
    vfs.clear_events();

    let err = vfs
        .core()
        .mkdir(vfs.op(), file, OsStr::new("sub"), 0o755)
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().read_file("/file"), b"data");
}

#[test]
fn readdir_lists_dot_dotdot_then_children_in_creation_order() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "dir");
    let file = vfs.paths().write_file("/dir/a", "");
    let sub = vfs.mkdir(dir, "sub");
    let fh = vfs.opendir(dir);

    let entries = vfs.readdir_page(dir, fh, 0, usize::MAX);
    vfs.releasedir(dir, fh);

    assert_eq!(entries.len(), 4);
    assert_eq!(
        entries[0],
        (dir, 1, FileType::Directory, OsString::from("."))
    );
    assert_eq!(
        entries[1],
        (InodeId::ROOT, 2, FileType::Directory, OsString::from(".."))
    );
    assert_eq!(
        (entries[2].0, entries[2].2, &entries[2].3),
        (file, FileType::RegularFile, &OsString::from("a"))
    );
    assert_eq!(
        (entries[3].0, entries[3].2, &entries[3].3),
        (sub, FileType::Directory, &OsString::from("sub"))
    );
}

#[test]
fn readdir_resumed_from_returned_offset_continues_listing() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "dir");
    vfs.paths().write_file("/dir/a", "");
    vfs.paths().write_file("/dir/b", "");
    let fh = vfs.opendir(dir);
    let full = vfs.readdir_page(dir, fh, 0, usize::MAX);
    let first_page = vfs.readdir_page(dir, fh, 0, 2);

    let second_page = vfs.readdir_page(dir, fh, first_page[1].1, usize::MAX);
    vfs.releasedir(dir, fh);

    assert_eq!(first_page, full[..2]);
    assert_eq!(second_page, full[2..]);
}

#[test]
fn readdir_from_offset_zero_after_partial_read_restarts_listing() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "dir");
    vfs.paths().write_file("/dir/a", "");
    vfs.paths().write_file("/dir/b", "");
    let fh = vfs.opendir(dir);
    let first_page = vfs.readdir_page(dir, fh, 0, 3);

    let rewound_page = vfs.readdir_page(dir, fh, 0, 3);
    vfs.releasedir(dir, fh);

    assert_eq!(rewound_page, first_page);
}

#[test]
fn readdir_resumed_after_unlink_skips_removed_entries() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "dir");
    vfs.paths().write_file("/dir/a", "");
    vfs.paths().write_file("/dir/b", "");
    let c = vfs.paths().write_file("/dir/c", "");
    let fh = vfs.opendir(dir);
    let first_page = vfs.readdir_page(dir, fh, 0, 3);
    vfs.unlink(dir, "a");
    vfs.unlink(dir, "b");

    let resumed = vfs.readdir_page(dir, fh, first_page[2].1, usize::MAX);
    vfs.releasedir(dir, fh);

    assert_eq!(first_page[2].3, OsString::from("a"));
    assert_eq!(resumed.len(), 1);
    assert_eq!((resumed[0].0, &resumed[0].3), (c, &OsString::from("c")));
}

#[test]
fn readdir_resumed_after_create_includes_new_entry() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "dir");
    let a = vfs.paths().write_file("/dir/a", "");
    let fh = vfs.opendir(dir);
    let first_page = vfs.readdir_page(dir, fh, 0, 3);
    let b = vfs.paths().write_file("/dir/b", "");

    let resumed = vfs.readdir_page(dir, fh, first_page[2].1, usize::MAX);
    vfs.releasedir(dir, fh);

    assert_eq!(first_page[2].0, a);
    assert_eq!(resumed.len(), 1);
    assert_eq!((resumed[0].0, &resumed[0].3), (b, &OsString::from("b")));
}

#[test]
fn rmdir_after_removing_all_children_removes_directory_tree() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "d");
    let subsub = vfs.mkdir(dir, "subsub");
    let hash = vfs.paths().write_file("/d/.hash", "0123456789abcdef");
    vfs.clear_events();

    vfs.unlink(dir, ".hash");
    vfs.rmdir(dir, "subsub");
    vfs.rmdir(InodeId::ROOT, "d");

    assert_eq!(
        vfs.take_events(),
        vec![
            ObservedEvent::Removed {
                parent_ino: dir,
                parent_path: None,
                name: OsString::from(".hash"),
                child_ino: hash,
                child_kind: FileType::RegularFile,
                last_link: true,
            },
            ObservedEvent::Removed {
                parent_ino: dir,
                parent_path: None,
                name: OsString::from("subsub"),
                child_ino: subsub,
                child_kind: FileType::Directory,
                last_link: true,
            },
            ObservedEvent::Removed {
                parent_ino: InodeId::ROOT,
                parent_path: None,
                name: OsString::from("d"),
                child_ino: dir,
                child_kind: FileType::Directory,
                last_link: true,
            },
        ]
    );
    assert!(vfs.readdir_names(InodeId::ROOT).is_empty());
    assert_eq!(
        vfs.lookup(InodeId::ROOT, "d"),
        LookupResult::NotFound { can_cache: true }
    );
    assert_eq!(vfs.getattr(dir).nlink, 0);
}

#[test]
fn rmdir_nonempty_directory_returns_enotempty_and_keeps_children() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "sub");
    let child = vfs.paths().write_file("/sub/f", "x");
    vfs.clear_events();

    let err = vfs
        .core()
        .rmdir(vfs.op(), InodeId::ROOT, OsStr::new("sub"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTEMPTY);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/sub"), dir);
    assert_eq!(vfs.paths().ino("/sub/f"), child);
}

#[test]
fn rmdir_regular_file_returns_enotdir_and_keeps_file() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/file", "");
    vfs.clear_events();

    let err = vfs
        .core()
        .rmdir(vfs.op(), InodeId::ROOT, OsStr::new("file"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/file"), file);
}

#[test]
fn unlink_directory_returns_eisdir_and_keeps_directory() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "sub");
    vfs.clear_events();

    let err = vfs
        .core()
        .unlink(vfs.op(), InodeId::ROOT, OsStr::new("sub"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::EISDIR);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/sub"), dir);
}

#[test]
fn opendir_regular_file_returns_enotdir() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/file", "data");
    vfs.clear_events();

    let err = vfs
        .core()
        .opendir(vfs.op(), file, OpenFlags::new(libc::O_RDONLY))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
    assert!(vfs.take_events().is_empty());
}

#[test]
fn readdir_regular_file_returns_enotdir() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/file", "data");

    let err = vfs
        .core()
        .readdir(vfs.op(), file, FileHandle::new(0), 0, &mut |_, _, _, _| {
            false
        })
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
}

#[test]
fn releasedir_regular_file_returns_enotdir() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/file", "data");

    let err = vfs
        .core()
        .releasedir(vfs.op(), file, FileHandle::new(0))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
}
