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
use std::time::Duration;
use std::time::UNIX_EPOCH;

use crate::core_vfs::tests::support::test_vfs::TestVfs;
use crate::core_vfs::types::FileType;
use crate::core_vfs::types::InodeId;
use crate::core_vfs::types::TimeOrNow;

#[test]
fn mknod_sets_new_file_times_to_now_and_owner_to_caller() {
    let vfs = TestVfs::new();
    let now = vfs.advance_clock(10);

    let file = vfs.mknod(InodeId::ROOT, "f");
    let attr = vfs.getattr(file);

    assert_eq!(attr.atime, now);
    assert_eq!(attr.mtime, now);
    assert_eq!(attr.ctime, now);
    assert_eq!(attr.uid, vfs.op().user.uid);
    assert_eq!(attr.gid, vfs.op().user.gid);
}

#[test]
fn mknod_with_mode_sets_permission_bits() {
    let vfs = TestVfs::new();

    let attr = vfs
        .core()
        .mknod(vfs.op(), InodeId::ROOT, OsStr::new("read_only"), 0o400)
        .unwrap()
        .attr;

    assert_eq!(attr.kind, FileType::RegularFile);
    assert_eq!(attr.perm, 0o400);
}

#[test]
fn mknod_updates_parent_mtime_and_ctime() {
    let vfs = TestVfs::new();
    let parent = vfs.mkdir(InodeId::ROOT, "p");
    let now = vfs.advance_clock(10);

    vfs.mknod(parent, "f");
    let parent_attr = vfs.getattr(parent);

    assert_eq!(parent_attr.mtime, now);
    assert_eq!(parent_attr.ctime, now);
}

#[test]
fn mkdir_updates_parent_mtime_and_ctime() {
    let vfs = TestVfs::new();
    let parent = vfs.mkdir(InodeId::ROOT, "p");
    let now = vfs.advance_clock(10);

    vfs.mkdir(parent, "child");
    let parent_attr = vfs.getattr(parent);

    assert_eq!(parent_attr.mtime, now);
    assert_eq!(parent_attr.ctime, now);
}

#[test]
fn symlink_updates_parent_mtime_and_ctime() {
    let vfs = TestVfs::new();
    let parent = vfs.mkdir(InodeId::ROOT, "p");
    let now = vfs.advance_clock(10);

    vfs.symlink(parent, "link", "target");
    let parent_attr = vfs.getattr(parent);

    assert_eq!(parent_attr.mtime, now);
    assert_eq!(parent_attr.ctime, now);
}

#[test]
fn link_updates_new_parent_mtime_and_ctime() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    let parent = vfs.mkdir(InodeId::ROOT, "p");
    let now = vfs.advance_clock(10);

    vfs.link(file, parent, "hardlink");
    let parent_attr = vfs.getattr(parent);

    assert_eq!(parent_attr.mtime, now);
    assert_eq!(parent_attr.ctime, now);
}

#[test]
fn unlink_updates_parent_mtime_and_ctime() {
    let vfs = TestVfs::new();
    vfs.paths().write_file("/p/f", "data");
    let parent = vfs.paths().ino("/p");
    let now = vfs.advance_clock(10);

    vfs.unlink(parent, "f");
    let parent_attr = vfs.getattr(parent);

    assert_eq!(parent_attr.mtime, now);
    assert_eq!(parent_attr.ctime, now);
}

#[test]
fn rmdir_updates_parent_mtime_and_ctime() {
    let vfs = TestVfs::new();
    let parent = vfs.mkdir(InodeId::ROOT, "p");
    vfs.mkdir(parent, "child");
    let now = vfs.advance_clock(10);

    vfs.rmdir(parent, "child");
    let parent_attr = vfs.getattr(parent);

    assert_eq!(parent_attr.mtime, now);
    assert_eq!(parent_attr.ctime, now);
}

#[test]
fn rename_across_directories_updates_both_parents_mtime_and_ctime() {
    let vfs = TestVfs::new();
    vfs.paths().write_file("/src/f", "data");
    let src = vfs.paths().ino("/src");
    let dst = vfs.mkdir(InodeId::ROOT, "dst");
    let now = vfs.advance_clock(10);

    vfs.rename(src, "f", dst, "f");
    let src_attr = vfs.getattr(src);
    let dst_attr = vfs.getattr(dst);

    assert_eq!(src_attr.mtime, now);
    assert_eq!(src_attr.ctime, now);
    assert_eq!(dst_attr.mtime, now);
    assert_eq!(dst_attr.ctime, now);
}

#[test]
fn rename_leaves_moved_file_mtime_unchanged() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/old", "data");
    let created_mtime = vfs.getattr(file).mtime;
    vfs.advance_clock(10);

    vfs.rename(InodeId::ROOT, "old", InodeId::ROOT, "new");
    let attr = vfs.getattr(file);

    assert_eq!(attr.mtime, created_mtime);
}

#[test]
fn rename_noop_leaves_parent_times_unchanged() {
    let vfs = TestVfs::new();
    vfs.paths().write_file("/p/f", "data");
    let parent = vfs.paths().ino("/p");
    let before = vfs.getattr(parent);
    vfs.advance_clock(10);

    vfs.rename(parent, "f", parent, "f");
    let after = vfs.getattr(parent);

    assert_eq!(after.mtime, before.mtime);
    assert_eq!(after.ctime, before.ctime);
}

#[test]
fn mkdir_existing_name_leaves_parent_times_unchanged() {
    let vfs = TestVfs::new();
    let parent = vfs.mkdir(InodeId::ROOT, "p");
    vfs.mkdir(parent, "child");
    let before = vfs.getattr(parent);
    vfs.advance_clock(10);

    let result = vfs
        .core()
        .mkdir(vfs.op(), parent, OsStr::new("child"), 0o755);
    let after = vfs.getattr(parent);

    assert_eq!(result.unwrap_err().errno(), libc::EEXIST);
    assert_eq!(after.mtime, before.mtime);
    assert_eq!(after.ctime, before.ctime);
}

#[test]
fn write_updates_file_mtime_and_ctime() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "old");
    let fh = vfs.open_rw(file);
    let now = vfs.advance_clock(10);

    vfs.write(file, fh, 0, "new");
    let attr = vfs.getattr(file);
    vfs.release(file, fh);

    assert_eq!(attr.mtime, now);
    assert_eq!(attr.ctime, now);
}

#[test]
fn open_and_release_without_write_leave_mtime_unchanged() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    let before = vfs.getattr(file);
    vfs.advance_clock(10);

    let fh = vfs.open_rw(file);
    vfs.release(file, fh);
    let after = vfs.getattr(file);

    assert_eq!(after.mtime, before.mtime);
    assert_eq!(after.ctime, before.ctime);
}

#[test]
fn setattr_mode_changes_permissions_and_ctime_but_not_mtime() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    let created_mtime = vfs.getattr(file).mtime;
    let now = vfs.advance_clock(10);

    let attr = vfs
        .core()
        .setattr(
            vfs.op(),
            file,
            Some(0o600),
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap()
        .attr;

    assert_eq!(attr.perm, 0o600);
    assert_eq!(attr.ctime, now);
    assert_eq!(attr.mtime, created_mtime);
}

#[test]
fn setattr_uid_and_gid_change_owner() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");

    vfs.core()
        .setattr(
            vfs.op(),
            file,
            None,
            Some(2000),
            Some(3000),
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
    let attr = vfs.getattr(file);

    assert_eq!(attr.uid, 2000);
    assert_eq!(attr.gid, 3000);
}

#[test]
fn setattr_explicit_times_set_exact_atime_and_mtime() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    let atime = UNIX_EPOCH + Duration::from_secs(100);
    let mtime = UNIX_EPOCH + Duration::from_secs(200);

    vfs.core()
        .setattr(
            vfs.op(),
            file,
            None,
            None,
            None,
            None,
            Some(TimeOrNow::SpecificTime(atime)),
            Some(TimeOrNow::SpecificTime(mtime)),
            None,
            None,
        )
        .unwrap();
    let attr = vfs.getattr(file);

    assert_eq!(attr.atime, atime);
    assert_eq!(attr.mtime, mtime);
}

#[test]
fn setattr_mtime_now_sets_mtime_to_current_time() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    let now = vfs.advance_clock(10);

    vfs.core()
        .setattr(
            vfs.op(),
            file,
            None,
            None,
            None,
            None,
            None,
            Some(TimeOrNow::Now),
            None,
            None,
        )
        .unwrap();
    let attr = vfs.getattr(file);

    assert_eq!(attr.mtime, now);
}

#[test]
fn open_with_o_trunc_updates_mtime_even_when_file_is_empty() {
    let vfs = TestVfs::new();
    let file = vfs.mknod(InodeId::ROOT, "lock");
    let now = vfs.advance_clock(10);

    let fh = vfs.open(file, libc::O_WRONLY | libc::O_TRUNC);
    vfs.release(file, fh);
    let attr = vfs.getattr(file);

    assert_eq!(attr.size, 0);
    assert_eq!(attr.mtime, now);
    assert_eq!(attr.ctime, now);
}

#[test]
fn setattr_size_to_same_length_updates_mtime_and_ctime() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    let now = vfs.advance_clock(10);

    let attr = vfs
        .core()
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
        .unwrap()
        .attr;

    assert_eq!(attr.size, 4);
    assert_eq!(attr.mtime, now);
    assert_eq!(attr.ctime, now);
}

#[test]
fn setattr_mtime_on_open_file_persists_after_release() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    let fh = vfs.open_rw(file);
    let mtime = UNIX_EPOCH + Duration::from_secs(200);

    vfs.core()
        .setattr(
            vfs.op(),
            file,
            None,
            None,
            None,
            None,
            None,
            Some(TimeOrNow::SpecificTime(mtime)),
            None,
            Some(fh),
        )
        .unwrap();
    vfs.release(file, fh);
    let attr = vfs.getattr(file);

    assert_eq!(attr.mtime, mtime);
}

#[test]
fn getxattr_missing_attribute_returns_enodata() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");

    let err = vfs
        .core()
        .getxattr(vfs.op(), file, OsStr::new("user.missing"))
        .unwrap_err();

    assert_eq!(err.errno(), libc::ENODATA);
}
