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

//! [`ReadOnly::unchanging`] on a mount: the kernel keeps what it got, and only
//! that. An error is not kept.

#![cfg(target_os = "linux")]

mod common;
#[path = "common/tree.rs"]
mod tree;

use std::fs;
use std::fs::File;
use std::io;
use std::num::NonZeroUsize;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::sync::Arc;
use std::thread;

use core_vfs::core_vfs::types::InodeId;
use core_vfs_fuse::Invalidator;
use core_vfs_fuse::ReadOnly;
use core_vfs_fuse::Session;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::WaitLimits;

use crate::common::MountPoint;
use crate::common::can_mount;
use crate::tree::HeldFs;
use crate::tree::State;
use crate::tree::Tree;

const ROOT: InodeId = InodeId::ROOT;

fn mount(at: &MountPoint, fill: impl FnOnce(&Tree)) -> (Session, HeldFs) {
    let tree = Tree::new(at.owner);
    fill(&tree);
    let fs = HeldFs::new(tree);
    let few = NonZeroUsize::new(2).unwrap();
    let limits = WaitLimits {
        short: few,
        listing: few,
        small_content: few,
        large_content: few,
    };
    let operations = Arc::new(ReadOnly::unchanging(fs.clone(), limits));
    let config = SessionConfig::unchanging("unchanging", NonZeroUsize::MIN);
    let session = Session::mount(operations, &at.path, &config, &Invalidator::new()).unwrap();
    (session, fs)
}

fn errno<T: std::fmt::Debug>(result: io::Result<T>) -> i32 {
    result.unwrap_err().raw_os_error().unwrap()
}

#[test]
fn what_was_answered_is_not_asked_for_again() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let content: Vec<u8> = (0..300_000_u32).map(|n| (n % 251) as u8).collect();
    let (session, fs) = mount(&at, |tree| {
        tree.file(ROOT, "f", &content);
        tree.symlink(ROOT, "link", "f");
    });
    let look = || {
        // Closed in between, so the pages have to outlive the handle.
        assert!(fs::read(at.path.join("f")).unwrap() == content);
        assert_eq!(fs::metadata(at.path.join("f")).unwrap().len(), 300_000);
        assert!(fs::metadata(&at.path).unwrap().is_dir());
        assert_eq!(fs::read_link(at.path.join("link")).unwrap(), Path::new("f"));
        assert_eq!(errno(fs::metadata(at.path.join("none"))), libc::ENOENT);
    };
    look();
    let asked = || ["lookup", "getattr", "read", "readlink"].map(|op| fs.calls(op));
    let before = asked();
    assert!(before[0] >= 3 && before[2] > 0 && before[3] == 1);
    look();
    assert_eq!(asked(), before);
    session.unmount().unwrap();
}

/// Holds what `hold` says, and fails it with `EHOSTUNREACH`.
fn failing<T: Send + 'static>(
    fs: &HeldFs,
    hold: impl FnOnce(&mut State),
    ask: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let started = fs.state().started;
    fs.update(|state| {
        state.failure = Some(libc::EHOSTUNREACH);
        hold(state);
    });
    let asking = thread::spawn(ask);
    fs.wait("the answer", |state| state.started > started);
    fs.release_all();
    let result = asking.join().unwrap();
    fs.update(|state| state.failure = None);
    result
}

#[test]
fn an_error_is_not_kept() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let mut ino = InodeId::ROOT;
    let (session, fs) = mount(&at, |tree| ino = tree.file(ROOT, "f", b"text"));
    let path = at.path.join("f");

    for _ in 0..2 {
        let root = at.path.clone();
        let attributes = failing(
            &fs,
            |state| {
                state.held_attributes.insert(ROOT);
            },
            move || fs::metadata(root),
        );
        assert_eq!(errno(attributes), libc::EHOSTUNREACH);
    }
    assert!(fs::metadata(&at.path).unwrap().is_dir());

    // Not as an absent name either.
    for _ in 0..2 {
        let path = path.clone();
        let name = failing(
            &fs,
            |state| {
                state.held_names.insert("f".into());
            },
            move || fs::metadata(path),
        );
        assert_eq!(errno(name), libc::EHOSTUNREACH);
    }
    assert_eq!(fs::metadata(&path).unwrap().len(), 4);

    // Through one handle, so that no open drops a page.
    let file = File::open(&path).unwrap();
    let read = || {
        let mut bytes = [0; 4];
        file.read_exact_at(&mut bytes, 0).map(|()| bytes)
    };
    fs.update(|state| {
        state.broken.insert(ino);
    });
    for _ in 0..2 {
        let asked = fs.calls("read");
        // The page cache knows only EIO on some kernels. Others give the error
        // of the answer, as seen with 6.18.
        let error = errno(read());
        assert!(matches!(error, libc::EIO | libc::EHOSTUNREACH), "{error}");
        assert!(fs.calls("read") > asked);
    }
    fs.update(|state| state.broken.clear());
    assert_eq!(&read().unwrap(), b"text");
    drop(file);
    session.unmount().unwrap();
}
