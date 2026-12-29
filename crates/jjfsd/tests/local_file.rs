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

//! `LocalFile` on its own, without a file system layer: what its caller brings,
//! and that a change that cannot be stored leaves the old bytes.

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use std::time::SystemTime;

use core_vfs::core_vfs::clock::Clock;
use core_vfs::core_vfs::error::VfsError;
use jjfsd::cas::FileId;
use jjfsd::cas::TreeId;
use jjfsd::control::DirtySignal;
use jjfsd::local_file::LocalChanges;
use jjfsd::local_file::LocalFile;
use jjfsd::overlay::Overlay;

const NOW: SystemTime = SystemTime::UNIX_EPOCH;

struct At(SystemTime);

impl Clock for At {
    fn now(&self) -> SystemTime {
        self.0
    }
}

fn overlay(state_dir: &Path) -> Overlay {
    let (signal, _) = DirtySignal::new();
    Overlay::new(state_dir, TreeId::new(vec![0]), signal).unwrap()
}

fn clean(size: usize) -> LocalFile {
    let size = Some(size as u64);
    LocalFile::clean(FileId::new(vec![1]), "dir/a".to_owned(), false, size)
}

fn read(file: &LocalFile) -> Vec<u8> {
    let mut bytes = vec![0; 1 << 20];
    let read = file.read_dirty(0, &mut bytes).unwrap();
    bytes.truncate(read);
    bytes
}

/// The files in a directory of the overlay.
fn files(state_dir: &Path, name: &str) -> Vec<PathBuf> {
    let listed = fs::read_dir(state_dir.join(name)).unwrap();
    listed.map(|entry| entry.unwrap().path()).collect()
}

fn no_fetch(_: &mut LocalFile, _: Option<u64>) -> Result<Vec<u8>, VfsError> {
    panic!("nothing is needed")
}

#[test]
fn the_caller_is_asked_for_the_bytes_that_are_kept_and_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = overlay(dir.path());
    let clock = At(NOW);
    let mut asked = Vec::new();

    let mut file = clean(6);
    let mut fetch = |_: &mut LocalFile, length| {
        asked.push(length);
        Ok(b"old".to_vec())
    };
    let shorter = LocalChanges {
        size: Some(3),
        ..LocalChanges::default()
    };
    let attr = file.setattr(&clock, Some(&overlay), shorter, &mut fetch);
    assert_eq!(attr.unwrap().map(|attr| attr.size), Some(3));
    file.write(&clock, &overlay, 1, b"new", &mut fetch).unwrap();
    assert_eq!(read(&file), b"onew");
    assert_eq!(file.generation(), Some(2));

    let mut file = clean(6);
    let mut fetch = |_: &mut LocalFile, length| {
        asked.push(length);
        Ok(b"before".to_vec())
    };
    file.write(&clock, &overlay, 6, b"!", &mut fetch).unwrap();
    assert_eq!(read(&file), b"before!");
    assert_eq!(asked, [Some(3), None]);

    let mut file = clean(6);
    let empty = LocalChanges {
        size: Some(0),
        ..LocalChanges::default()
    };
    let attr = file.setattr(&clock, Some(&overlay), empty, &mut no_fetch);
    assert_eq!(attr.unwrap().map(|attr| attr.size), Some(0));
}

#[test]
fn times_alone_need_neither_content_nor_overlay() {
    let mut file = clean(6);
    let later = NOW + Duration::from_secs(5);
    let touched = LocalChanges {
        mtime: Some(later),
        ..LocalChanges::default()
    };
    let changed = file.setattr(&At(later), None, touched, &mut no_fetch);
    assert_eq!(changed.unwrap(), None);
    assert!(!file.is_dirty());
    let attr = file.clean_attr(6, None, &At(NOW)).unwrap();
    assert_eq!((attr.size, attr.mtime, attr.atime), (6, later, NOW));

    let truncated = LocalChanges {
        size: Some(1),
        ..LocalChanges::default()
    };
    file.setattr(&At(later), None, truncated, &mut no_fetch)
        .unwrap_err();
    assert!(!file.is_dirty());
}

#[test]
fn content_that_does_not_come_leaves_the_file_clean() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = overlay(dir.path());
    let mut file = clean(6);
    let mut fails = |_: &mut LocalFile, _| Err(VfsError::from_errno(libc::EHOSTUNREACH));
    let error = file
        .write(&At(NOW), &overlay, 0, b"new", &mut fails)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EHOSTUNREACH);
    assert!(!file.is_dirty());
    assert!(files(dir.path(), "staging").is_empty());
}

#[test]
#[cfg_attr(not(target_os = "linux"), ignore = "only Linux has /dev/full")]
fn a_full_disk_reaches_the_program_and_keeps_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let overlay = overlay(dir.path());
    let mut file = LocalFile::dirty("/dev/full".into(), 1, false);
    let error = file
        .write(&At(NOW), &overlay, 0, b"new", &mut no_fetch)
        .unwrap_err();
    assert_eq!(error.errno(), libc::ENOSPC);
    assert!(file.is_dirty());
}

const LIMITED_IN: &str = "JJFSD_TEST_LIMITED_IN";

/// Runs the test `name` again in a process that cannot write a file past 8
/// blocks: what a write does that ends in the middle.
fn run_limited(name: &str, dir: &Path) {
    let output = Command::new("sh")
        .args([
            "-c",
            r#"trap "" XFSZ; ulimit -f 8; exec "$0" --exact "$1" --nocapture"#,
        ])
        .arg(std::env::current_exe().unwrap())
        .arg(name)
        .env(LIMITED_IN, dir)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// More than the limit, in a file system that writes whole pages.
fn long() -> Vec<u8> {
    (0..64 << 10).map(|at| (at % 251) as u8).collect()
}

#[test]
fn a_copy_that_ends_in_the_middle_leaves_a_clean_file_clean() {
    let Some(dir) = std::env::var_os(LIMITED_IN).map(PathBuf::from) else {
        let dir = tempfile::tempdir().unwrap();
        return run_limited(
            "a_copy_that_ends_in_the_middle_leaves_a_clean_file_clean",
            dir.path(),
        );
    };
    let overlay = overlay(&dir);
    let mut file = clean(long().len());
    let mut fetch = |_: &mut LocalFile, _| Ok(long());
    let error = file
        .write(&At(NOW), &overlay, 0, b"new", &mut fetch)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EFBIG);
    assert!(!file.is_dirty());
    assert_eq!(file.origin_path(), Some("dir/a"));
    assert!(files(&dir, "staging").is_empty());
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the limit of the shell counts other blocks elsewhere"
)]
fn a_copy_that_ends_in_the_middle_leaves_a_pinned_file_and_its_pin() {
    let Some(dir) = std::env::var_os(LIMITED_IN).map(PathBuf::from) else {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("long"), long()).unwrap();
        return run_limited(
            "a_copy_that_ends_in_the_middle_leaves_a_pinned_file_and_its_pin",
            dir.path(),
        );
    };
    let overlay = overlay(&dir);
    let mut file = LocalFile::dirty(dir.join("long"), 1, false);
    let pin = file.pin_for_upload(&overlay).unwrap().unwrap();
    let error = file
        .write(&At(NOW), &overlay, 0, b"new", &mut no_fetch)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EFBIG);
    assert!(read(&file) == long(), "the file changed");
    assert!(fs::read(pin).unwrap() == long(), "the pin changed");
    assert!(files(&dir, "staging").is_empty());
}
