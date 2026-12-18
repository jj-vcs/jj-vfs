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
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::vfs_core::LookupResult;

#[test]
fn link_into_other_directory_adds_name_for_same_inode() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a", "data");
    let dir = vfs.mkdir(InodeId::ROOT, "d");

    vfs.link(file, dir, "b");

    assert_eq!(vfs.paths().ino("/d/b"), file);
    assert_eq!(vfs.getattr(file).nlink, 2);
    assert_eq!(vfs.paths().read_file("/d/b"), b"data");
}

#[test]
fn write_through_one_hardlink_is_visible_through_other() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a", "old");
    vfs.link(file, InodeId::ROOT, "b");

    vfs.paths().write_file("/b", "new");

    assert_eq!(vfs.paths().read_file("/a"), b"new");
}

#[test]
fn unlink_one_hardlink_keeps_inode_reachable_through_other() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a", "data");
    vfs.link(file, InodeId::ROOT, "b");
    vfs.clear_events();

    vfs.unlink(InodeId::ROOT, "a");

    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Removed {
            parent_ino: InodeId::ROOT,
            parent_path: None,
            name: OsString::from("a"),
            child_ino: file,
            child_kind: FileType::RegularFile,
            last_link: false,
        }]
    );
    assert_eq!(vfs.getattr(file).nlink, 1);
    assert_eq!(vfs.paths().read_file("/b"), b"data");
}

#[test]
fn unlink_last_hardlink_reports_last_link_and_zero_nlink() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a", "data");
    vfs.link(file, InodeId::ROOT, "b");
    vfs.unlink(InodeId::ROOT, "a");
    vfs.clear_events();

    vfs.unlink(InodeId::ROOT, "b");

    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Removed {
            parent_ino: InodeId::ROOT,
            parent_path: None,
            name: OsString::from("b"),
            child_ino: file,
            child_kind: FileType::RegularFile,
            last_link: true,
        }]
    );
    assert_eq!(vfs.getattr(file).nlink, 0);
    assert!(vfs.readdir_names(InodeId::ROOT).is_empty());
}

#[test]
fn link_existing_name_returns_eexist_without_notifying() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a", "a");
    let other = vfs.paths().write_file("/b", "b");
    vfs.clear_events();

    let err = vfs
        .core()
        .link(vfs.op(), file, InodeId::ROOT, OsStr::new("b"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::EEXIST);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/b"), other);
    assert_eq!(vfs.getattr(file).nlink, 1);
}

#[test]
fn link_into_regular_file_returns_enotdir_without_notifying() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a", "a");
    let not_dir = vfs.paths().write_file("/b", "b");
    vfs.clear_events();

    let err = vfs
        .core()
        .link(vfs.op(), file, not_dir, OsStr::new("c"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.getattr(file).nlink, 1);
}

#[test]
fn link_directory_returns_eperm_without_notifying() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "d");
    vfs.clear_events();

    let err = vfs
        .core()
        .link(vfs.op(), dir, InodeId::ROOT, OsStr::new("d_link"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::EPERM);
    assert!(vfs.take_events().is_empty());
    assert_eq!(
        vfs.lookup(InodeId::ROOT, "d_link"),
        LookupResult::NotFound { can_cache: true }
    );
}
