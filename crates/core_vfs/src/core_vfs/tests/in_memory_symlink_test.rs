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
use std::time::SystemTime;

use crate::core_vfs::backends::InMemorySymlink;
use crate::core_vfs::backends::SymlinkBackend;
use crate::core_vfs::error::VfsErrorKind;
use crate::core_vfs::test_fs_context::TestFsContext;
use crate::core_vfs::types::FileType;

#[test]
fn new_sets_default_attributes_and_target() {
    let test_ctx = TestFsContext::new();
    let ctx = test_ctx.context();
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(42);
    let mut symlink = InMemorySymlink::new(OsStr::new("target/path"), now);

    assert_eq!(symlink.target(), OsStr::new("target/path"));
    assert_eq!(symlink.readlink().unwrap(), OsStr::new("target/path"));

    let attr = symlink.getattr(&ctx).expect("getattr must succeed");
    assert_eq!(attr, symlink.attributes());
    assert_eq!(attr.kind, FileType::Symlink);
    assert_eq!(attr.perm, 0o777);
    assert_eq!(attr.size, 11);
    assert_eq!(attr.blksize, 0);
    assert_eq!(attr.atime, SystemTime::UNIX_EPOCH);
    assert_eq!(attr.mtime, now);
    assert_eq!(attr.ctime, SystemTime::UNIX_EPOCH);

    assert!(symlink.to_persisted_backend().is_none());
    assert!(symlink.get_persisted_metadata().is_none());
}

#[test]
fn with_metadata_masks_permissions_and_preserves_timestamps() {
    let test_ctx = TestFsContext::new();
    let ctx = test_ctx.context();
    let atime = SystemTime::UNIX_EPOCH + Duration::from_nanos(100);
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_nanos(200);
    let ctime = SystemTime::UNIX_EPOCH + Duration::from_nanos(300);

    let mut symlink =
        InMemorySymlink::with_metadata(OsStr::new("../relative"), 0o17777, atime, mtime, ctime);

    assert_eq!(symlink.target(), OsStr::new("../relative"));
    assert_eq!(symlink.readlink().unwrap(), OsStr::new("../relative"));

    let attr = symlink.getattr(&ctx).expect("getattr must succeed");
    assert_eq!(attr, symlink.attributes());
    assert_eq!(attr.kind, FileType::Symlink);
    assert_eq!(attr.perm, 0o7777);
    assert_eq!(attr.size, 11);
    assert_eq!(attr.atime, atime);
    assert_eq!(attr.mtime, mtime);
    assert_eq!(attr.ctime, ctime);
}

#[test]
fn setattr_updates_timestamps_and_rejects_perm_atomically() {
    let test_ctx = TestFsContext::new();
    let ctx = test_ctx.context();
    let initial_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
    let mut symlink = InMemorySymlink::new(OsStr::new("/dest"), initial_mtime);

    let new_atime = SystemTime::UNIX_EPOCH + Duration::from_secs(20);
    let new_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(30);
    let new_ctime = SystemTime::UNIX_EPOCH + Duration::from_secs(40);

    let updated = symlink
        .setattr(
            &ctx,
            Some(999),
            Some(new_atime),
            Some(new_mtime),
            None,
            None,
        )
        .expect("timestamp update must succeed");
    assert_eq!(updated.size, 5);
    assert_eq!(updated.atime, new_atime);
    assert_eq!(updated.mtime, new_mtime);
    assert_eq!(updated.ctime, SystemTime::UNIX_EPOCH);

    let updated_ctime = symlink
        .setattr(&ctx, None, None, None, Some(new_ctime), None)
        .expect("ctime update must succeed");
    assert_eq!(updated_ctime.atime, new_atime);
    assert_eq!(updated_ctime.mtime, new_mtime);
    assert_eq!(updated_ctime.ctime, new_ctime);

    let noop = symlink
        .setattr(&ctx, None, None, None, None, None)
        .expect("no-op setattr must succeed");
    assert_eq!(noop.atime, new_atime);
    assert_eq!(noop.mtime, new_mtime);
    assert_eq!(noop.ctime, new_ctime);

    // Attempting to change permissions must fail with EPERM and leave
    // timestamps untouched.
    let rejected_time = SystemTime::UNIX_EPOCH + Duration::from_secs(999);
    let err = symlink
        .setattr(
            &ctx,
            None,
            Some(rejected_time),
            Some(rejected_time),
            Some(rejected_time),
            Some(0o644),
        )
        .unwrap_err();
    assert_eq!(err.kind(), VfsErrorKind::PermissionDenied);
    assert_eq!(err.errno(), libc::EPERM);

    let after = symlink.attributes();
    assert_eq!(after.atime, new_atime);
    assert_eq!(after.mtime, new_mtime);
    assert_eq!(after.ctime, new_ctime);
    assert_eq!(after.perm, 0o777);
}

#[cfg(unix)]
#[test]
fn non_utf8_target_bytes_are_preserved() {
    use std::os::unix::ffi::OsStrExt;

    let raw_target = b"dir/caf\xe9/\xfflink";
    let symlink = InMemorySymlink::new(OsStr::from_bytes(raw_target), SystemTime::UNIX_EPOCH);

    assert_eq!(symlink.target().as_bytes(), raw_target);
    assert_eq!(symlink.readlink().unwrap().as_bytes(), raw_target);
    assert_eq!(symlink.attributes().size, raw_target.len() as u64);
}
