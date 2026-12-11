// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Mount tests of `FuserAdapter` over an in-memory tree (needs `/dev/fuse`,
//! which GitHub-hosted runners provide). Owner: package A3.
//!
//! The test mounts `VfsCore` over a `VirtualDirectory` with in-memory
//! children in a temporary directory and drives it with plain `std::fs`
//! calls, the equivalents of `ls`, `stat`, `cat`, `mkdir`, `mv`, `rm` and
//! `ln -s`. It skips with a message when `/dev/fuse` or `fusermount3` is
//! missing, unless `JJ_VFS_REQUIRE_E2E=1`.

use std::fs;
use std::io::ErrorKind;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::extensions::ExtensionsBuilder;
use core_vfs_reimpl::fuser_adapter::AdapterConfig;
use core_vfs_reimpl::fuser_adapter::FuserAdapter;
use core_vfs_reimpl::memory_nodes::MemoryChildFactory;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::vfs_core::VfsCore;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

/// Why the mount test cannot run here, if it cannot.
fn missing_prerequisite() -> Option<String> {
    if !Path::new("/dev/fuse").exists() {
        return Some("/dev/fuse does not exist".to_owned());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let has_fusermount3 = std::env::split_paths(&path).any(|dir| dir.join("fusermount3").exists());
    if !has_fusermount3 {
        return Some("fusermount3 is not on PATH".to_owned());
    }
    None
}

fn e2e_required() -> bool {
    std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() == Ok("1")
}

/// Fails when `JJ_VFS_REQUIRE_E2E=1`; otherwise prints why the test skips.
fn skip(reason: &str) {
    if e2e_required() {
        panic!("JJ_VFS_REQUIRE_E2E=1 but the FUSE mount test cannot run: {reason}");
    }
    eprintln!("skipping the FUSE mount test: {reason} (set JJ_VFS_REQUIRE_E2E=1 to fail instead)");
}

/// Returns false (after printing why) when the test must be skipped.
fn can_mount() -> bool {
    match missing_prerequisite() {
        None => true,
        Some(reason) => {
            skip(&reason);
            false
        }
    }
}

/// Whether `path` is a mount point, according to `/proc/self/mountinfo`.
fn is_mounted(path: &Path) -> bool {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let path = path.to_str().unwrap();
    mountinfo
        .lines()
        .any(|line| line.split(' ').nth(4) == Some(path))
}

fn raw_errno(error: std::io::Error) -> i32 {
    error.raw_os_error().expect("an OS error")
}

#[test]
fn mount_serves_the_in_memory_tree() {
    if !can_mount() {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let owner = UserContext::new(unsafe { libc::geteuid() }, unsafe { libc::getegid() });
    let root_attr = BackendAttr {
        kind: FileType::Directory,
        perm: 0o755,
        ..BackendAttr::default_for_file()
    };
    let root = VirtualDirectory::new(root_attr, Arc::new(MemoryChildFactory::new()));
    let fs_core = Arc::new(VfsCore::new(
        Box::new(root),
        owner,
        ExtensionsBuilder::new(),
        Arc::new(RealClock),
        rt.handle().clone(),
    ));

    let tempdir = tempfile::tempdir().unwrap();
    let mnt = tempdir.path().join("mnt");
    fs::create_dir(&mnt).unwrap();
    let mnt = mnt.canonicalize().unwrap();
    // A container may have /dev/fuse and fusermount3 and still deny the
    // mount itself.
    let session = match FuserAdapter::new(fs_core.clone(), AdapterConfig::default()).mount(&mnt) {
        Ok(session) => session,
        Err(error) => {
            skip(&format!("mounting failed: {error}"));
            return;
        }
    };
    assert!(is_mounted(&mnt), "the mount is not in /proc/self/mountinfo");

    // ls of the empty root.
    assert_eq!(fs::read_dir(&mnt).unwrap().count(), 0);
    let root_meta = fs::metadata(&mnt).unwrap();
    assert!(root_meta.is_dir());
    assert_eq!(root_meta.uid(), owner.uid);

    // Write, stat and cat a file.
    let file = mnt.join("hello.txt");
    fs::write(&file, b"hello, world\n").unwrap();
    let meta = fs::metadata(&file).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.len(), 13);
    assert_eq!(meta.uid(), owner.uid);
    assert_eq!(meta.nlink(), 1);
    assert_eq!(fs::read_to_string(&file).unwrap(), "hello, world\n");

    // Overwrite in place, append, truncate.
    {
        let mut handle = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&file)
            .unwrap();
        handle.seek(SeekFrom::Start(7)).unwrap();
        handle.write_all(b"jj").unwrap();
        handle.seek(SeekFrom::Start(0)).unwrap();
        let mut content = String::new();
        handle.read_to_string(&mut content).unwrap();
        assert_eq!(content, "hello, jjrld\n");
    }
    fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(b"more\n")
        .unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "hello, jjrld\nmore\n");
    fs::write(&file, b"short").unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "short");

    // chmod.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);

    // mkdir and a nested file.
    let dir = mnt.join("dir");
    fs::create_dir(&dir).unwrap();
    assert!(fs::metadata(&dir).unwrap().is_dir());
    fs::write(dir.join("inner"), b"inner").unwrap();

    // ls lists names.
    let mut names: Vec<String> = fs::read_dir(&mnt)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, vec!["dir", "hello.txt"]);

    // ln -s and readlink; following the link reads the target.
    let link = mnt.join("link");
    std::os::unix::fs::symlink("dir/inner", &link).unwrap();
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("dir/inner"));
    assert_eq!(fs::read_to_string(&link).unwrap(), "inner");

    // mv: within a directory, across directories, over an existing file.
    fs::rename(&file, mnt.join("renamed.txt")).unwrap();
    assert_eq!(fs::metadata(&file).unwrap_err().kind(), ErrorKind::NotFound);
    fs::rename(mnt.join("renamed.txt"), dir.join("moved.txt")).unwrap();
    assert_eq!(fs::read_to_string(dir.join("moved.txt")).unwrap(), "short");
    fs::rename(dir.join("moved.txt"), dir.join("inner")).unwrap();
    assert_eq!(fs::read_to_string(dir.join("inner")).unwrap(), "short");

    // Unlink of an open file: still readable through the open handle.
    let doomed = mnt.join("doomed");
    fs::write(&doomed, b"still here").unwrap();
    let mut open = fs::File::open(&doomed).unwrap();
    fs::remove_file(&doomed).unwrap();
    let mut content = String::new();
    open.read_to_string(&mut content).unwrap();
    assert_eq!(content, "still here");
    drop(open);

    // The errno cases.
    assert_eq!(
        raw_errno(fs::metadata(mnt.join("missing")).unwrap_err()),
        libc::ENOENT
    );
    assert_eq!(
        raw_errno(fs::create_dir(dir.join("inner").join("sub")).unwrap_err()),
        libc::ENOTDIR
    );
    assert_eq!(raw_errno(fs::create_dir(&dir).unwrap_err()), libc::EEXIST);
    assert_eq!(
        raw_errno(fs::remove_dir(&dir).unwrap_err()),
        libc::ENOTEMPTY
    );
    assert_eq!(
        raw_errno(fs::hard_link(dir.join("inner"), mnt.join("hard")).unwrap_err()),
        libc::EPERM
    );
    assert_eq!(
        raw_errno(fs::remove_file(mnt.join("missing")).unwrap_err()),
        libc::ENOENT
    );

    // rm -r.
    fs::remove_file(&link).unwrap();
    fs::remove_file(dir.join("inner")).unwrap();
    fs::remove_dir(&dir).unwrap();
    assert_eq!(fs::read_dir(&mnt).unwrap().count(), 0);

    // A clean unmount.
    session.unmount().unwrap();
    assert!(
        !is_mounted(&mnt),
        "the mount is still in /proc/self/mountinfo"
    );
    drop(fs_core);
}
