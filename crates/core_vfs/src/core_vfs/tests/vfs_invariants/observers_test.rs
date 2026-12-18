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

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use crate::core_vfs::tests::support::test_vfs::TestVfs;
use crate::core_vfs::tests::support::vfs_stubs::FailingObserver;
use crate::core_vfs::tests::support::vfs_stubs::ObservedEvent;
use crate::core_vfs::types::InodeId;

#[test]
fn fsync_notifies_observers_with_datasync_flag() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/f", "data");
    vfs.clear_events();

    vfs.core().fsync(vfs.op(), file, true).unwrap();

    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Fsync {
            inode: file,
            datasync: true,
        }]
    );
}

#[test]
fn fsyncdir_notifies_observers_like_fsync() {
    let vfs = TestVfs::new();
    let dir = vfs.mkdir(InodeId::ROOT, "d");
    vfs.clear_events();

    vfs.core().fsyncdir(vfs.op(), dir, false).unwrap();

    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Fsync {
            inode: dir,
            datasync: false,
        }]
    );
}

#[test]
fn fsync_returns_observer_error_after_notifying_all_observers() {
    let vfs = TestVfs::with_observers(
        false,
        vec![Arc::new(FailingObserver::with_errno(libc::EIO))],
    );
    let file = vfs.paths().write_file("/f", "data");
    vfs.clear_events();

    let err = vfs.core().fsync(vfs.op(), file, false).unwrap_err();

    assert_eq!(err.errno(), libc::EIO);
    assert_eq!(
        vfs.take_events(),
        vec![ObservedEvent::Fsync {
            inode: file,
            datasync: false,
        }]
    );
}

#[test]
fn fsyncdir_returns_observer_error_to_caller() {
    let vfs = TestVfs::with_observers(
        false,
        vec![Arc::new(FailingObserver::with_errno(libc::ENOSPC))],
    );
    let dir = vfs.mkdir(InodeId::ROOT, "d");

    let err = vfs.core().fsyncdir(vfs.op(), dir, true).unwrap_err();

    assert_eq!(err.errno(), libc::ENOSPC);
}

#[test]
fn mknod_with_failing_observer_succeeds_and_notifies_other_observers() {
    let vfs = TestVfs::with_observers(
        false,
        vec![Arc::new(FailingObserver::with_errno(libc::EIO))],
    );

    let file = vfs.mknod(InodeId::ROOT, "f");

    assert!(matches!(
        vfs.take_events().as_slice(),
        [ObservedEvent::Created { child_ino, .. }] if *child_ino == file
    ));
    assert_eq!(vfs.paths().ino("/f"), file);
}

#[test]
fn observer_paths_follow_renamed_parent_directory() {
    let vfs = TestVfs::with_paths();
    let a = vfs.mkdir(InodeId::ROOT, "a");
    let sub = vfs.mkdir(a, "sub");
    let b = vfs.mkdir(InodeId::ROOT, "b");
    vfs.rename(a, "sub", b, "moved");
    vfs.clear_events();

    vfs.mknod(sub, "f");

    assert!(matches!(
        vfs.take_events().as_slice(),
        [ObservedEvent::Created { parent_path: Some(path), .. }]
            if path == Path::new("/b/moved")
    ));
}

#[test]
fn get_full_paths_root_returns_slash() {
    let vfs = TestVfs::new();

    let paths = vfs.core().get_full_paths(vfs.op(), InodeId::ROOT).unwrap();

    assert_eq!(paths, vec![PathBuf::from("/")]);
}

#[test]
fn get_full_paths_nested_file_returns_absolute_path() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a/b", "data");

    let paths = vfs.core().get_full_paths(vfs.op(), file).unwrap();

    assert_eq!(paths, vec![PathBuf::from("/a/b")]);
}

#[test]
fn get_full_paths_hardlinked_file_returns_every_path() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a/file", "data");
    let b = vfs.mkdir(InodeId::ROOT, "b");
    vfs.link(file, b, "link");

    let paths: BTreeSet<PathBuf> = vfs
        .core()
        .get_full_paths(vfs.op(), file)
        .unwrap()
        .into_iter()
        .collect();

    assert_eq!(
        paths,
        BTreeSet::from([PathBuf::from("/a/file"), PathBuf::from("/b/link")])
    );
}

#[test]
fn get_full_paths_unlinked_file_returns_no_paths() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a/file", "data");
    vfs.unlink(vfs.paths().ino("/a"), "file");

    let paths = vfs.core().get_full_paths(vfs.op(), file).unwrap();

    assert!(paths.is_empty());
}

#[test]
fn get_full_paths_after_parent_rename_returns_new_path() {
    let vfs = TestVfs::new();
    let file = vfs.paths().write_file("/a/b/file", "data");
    let a = vfs.paths().ino("/a");
    vfs.rename(a, "b", a, "x");

    let paths = vfs.core().get_full_paths(vfs.op(), file).unwrap();

    assert_eq!(paths, vec![PathBuf::from("/a/x/file")]);
}
