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
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::vfs_core::LookupResult;

#[test]
fn symlink_creates_link_whose_readlink_returns_target() {
    let vfs = TestVfs::new();

    let link = vfs.symlink(InodeId::ROOT, "link", "../target");
    let attr = vfs.getattr(link);
    let target = vfs.readlink(link);

    assert_eq!(attr.kind, FileType::Symlink);
    assert_eq!(attr.size, "../target".len() as u64);
    assert_eq!(target, OsString::from("../target"));
    assert_eq!(vfs.paths().ino("/link"), link);
}

#[test]
fn symlink_to_missing_target_stores_target_verbatim() {
    let vfs = TestVfs::new();

    let link = vfs.symlink(InodeId::ROOT, "broken", "/does/not/exist");

    assert_eq!(vfs.readlink(link), OsString::from("/does/not/exist"));
}

#[test]
fn symlink_existing_name_returns_eexist_without_notifying() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/link", "data");
    vfs.clear_events();

    let err = vfs
        .core()
        .symlink(
            vfs.op(),
            InodeId::ROOT,
            OsStr::new("link"),
            OsStr::new("target"),
        )
        .unwrap_err();

    assert_eq!(err.errno(), libc::EEXIST);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/link"), file);
}

#[test]
fn unlink_symlink_removes_link_and_keeps_target() {
    let vfs = TestVfs::new();
    vfs.paths().write_file("/target", "data");
    vfs.symlink(InodeId::ROOT, "link", "target");

    vfs.unlink(InodeId::ROOT, "link");

    assert_eq!(
        vfs.lookup(InodeId::ROOT, "link"),
        LookupResult::NotFound { can_cache: true }
    );
    assert_eq!(vfs.paths().read_file("/target"), b"data");
}

#[test]
fn link_symlink_adds_hardlink_to_the_symlink_itself() {
    let vfs = TestVfs::new();
    let link = vfs.symlink(InodeId::ROOT, "link", "target");

    vfs.link(link, InodeId::ROOT, "hardlink");

    assert_eq!(vfs.paths().ino("/hardlink"), link);
    assert_eq!(vfs.getattr(link).nlink, 2);
    assert_eq!(vfs.readlink(link), OsString::from("target"));
}

#[test]
fn rmdir_symlink_to_directory_returns_enotdir_without_following() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "dir");
    let link = vfs.symlink(InodeId::ROOT, "link", "dir");
    vfs.clear_events();

    let err = vfs
        .core()
        .rmdir(vfs.op(), InodeId::ROOT, OsStr::new("link"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENOTDIR);
    assert!(vfs.take_events().is_empty());
    assert_eq!(vfs.paths().ino("/link"), link);
    assert_eq!(vfs.paths().ino("/dir"), dir);
}

#[test]
fn readlink_regular_file_returns_einval() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/file", "data");

    let err = vfs.core().readlink(vfs.op(), file).unwrap_err();

    assert_eq!(err.errno(), libc::EINVAL);
}
