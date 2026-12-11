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

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::core_vfs::atomic_file_writer::AtomicFileWriter;
use crate::core_vfs::atomic_file_writer::group_fsync;
use crate::core_vfs::atomic_file_writer::write_atomic;
use crate::core_vfs::atomic_file_writer::write_atomic_synced;

/// Distinguishes the directories of concurrent tests in one process.
static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);

/// A new empty directory under the system temporary directory, recursively
/// deleted on drop. Used instead of the `tempfile` crate, whose Cargo.lock
/// entries pull in Windows-only crates that are not vendored.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("test.{}.{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Names of the entries of `dir`, sorted.
fn dir_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// A reader whose every read fails.
struct FailingReader;

impl std::io::Read for FailingReader {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("read failed"))
    }
}

#[tokio::test]
async fn commit_written_chunks_renames_into_target() {
    let dir = TempDir::new();
    let tmp_dir = dir.path().join("tmp");
    let target = dir.path().join("subdir").join("file");
    let mut writer = AtomicFileWriter::new(&tmp_dir).await.unwrap();
    writer.write_all(b"hello ").await.unwrap();
    writer.write_all(b"world").await.unwrap();

    let bytes_written = writer.bytes_written();
    writer.commit(&target).await.unwrap();

    assert_eq!(bytes_written, 11);
    assert_eq!(fs::read(&target).unwrap(), b"hello world");
    assert!(dir_entries(&tmp_dir).is_empty());
}

#[tokio::test]
async fn atomic_file_writer_dropped_without_commit_deletes_tmp_file() {
    let dir = TempDir::new();
    let tmp_dir = dir.path().join("tmp");
    let mut writer = AtomicFileWriter::new(&tmp_dir).await.unwrap();
    writer.write_all(b"unfinished").await.unwrap();

    drop(writer);

    assert!(dir_entries(&tmp_dir).is_empty());
}

#[test]
fn write_atomic_new_path_creates_file() {
    let dir = TempDir::new();
    let path = dir.path().join("file");

    write_atomic(&path, &b"first"[..]).unwrap();

    assert_eq!(fs::read(&path).unwrap(), b"first");
    assert_eq!(dir_entries(dir.path()), ["file"]);
}

#[test]
fn write_atomic_existing_file_replaces_contents() {
    let dir = TempDir::new();
    let path = dir.path().join("file");
    write_atomic(&path, &b"first"[..]).unwrap();

    write_atomic(&path, &b"second"[..]).unwrap();

    assert_eq!(fs::read(&path).unwrap(), b"second");
}

#[test]
fn write_atomic_failing_reader_leaves_no_tmp_file() {
    let dir = TempDir::new();
    let path = dir.path().join("file");
    let reader = std::io::Read::chain(&b"partial"[..], FailingReader);

    let result = write_atomic(&path, reader);

    assert!(result.is_err());
    assert!(dir_entries(dir.path()).is_empty());
}

#[test]
fn write_atomic_synced_existing_file_replaces_contents() {
    let dir = TempDir::new();
    let path = dir.path().join("file");
    write_atomic_synced(&path, &b"first"[..]).unwrap();

    write_atomic_synced(&path, &b"second"[..]).unwrap();

    assert_eq!(fs::read(&path).unwrap(), b"second");
    assert_eq!(dir_entries(dir.path()), ["file"]);
}

#[test]
fn group_fsync_files_in_several_dirs_succeeds() {
    let dir = TempDir::new();
    fs::create_dir(dir.path().join("a")).unwrap();
    fs::create_dir(dir.path().join("b")).unwrap();
    let files = vec![
        dir.path().join("a/1"),
        dir.path().join("a/2"),
        dir.path().join("b/1"),
    ];
    fs::write(&files[0], b"data").unwrap();
    fs::write(&files[1], b"data").unwrap();
    fs::write(&files[2], b"data").unwrap();

    let result = group_fsync(&files, &[dir.path()]);

    assert!(result.is_ok());
}
