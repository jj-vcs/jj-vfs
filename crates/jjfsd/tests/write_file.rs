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

//! The write side of `JjFile` and `JjSymlink` (package A6a): Clean to Dirty
//! on the first write, truncate or chmod; staging files; generations; the
//! dirty signal; pins for uploads; retiring.

mod write_support;

use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use core_vfs::backends::FileBackend;
use core_vfs::backends::SymlinkBackend;
use core_vfs::error::VfsError;
use core_vfs::error::VfsErrorKind;
use jjfsd::backends::jj_file::JjFile;
use jjfsd::backends::jj_file::JjFileState;
use jjfsd::backends::jj_symlink::JjSymlink;
use jjfsd::cas::TreeId;
use jjfsd::fake_cas::FakeCas;
use jjfsd::fake_cas::Rpc;
use write_support::Env;

fn env() -> Env {
    Env::new(Arc::new(FakeCas::new()), TreeId::new(vec![0]))
}

fn read_all(env: &Env, file: &mut JjFile) -> Vec<u8> {
    let mut buffer = vec![0; 4096];
    let n = file.read(&env.context(), None, 0, &mut buffer).unwrap();
    buffer.truncate(n);
    buffer
}

fn clean_file(env: &Env, content: &[u8]) -> JjFile {
    let id = env.cas.insert_file(content);
    JjFile::clean(
        id,
        "dir/a.txt".to_owned(),
        false,
        Some(content.len() as u64),
    )
}

fn staging(file: &JjFile) -> std::path::PathBuf {
    match file.state() {
        JjFileState::Dirty { staging, .. } => staging.clone(),
        JjFileState::Clean { .. } => panic!("expected a dirty file"),
    }
}

#[test]
fn the_first_write_copies_the_content_once_and_dirties_the_file() {
    let mut env = env();
    let mut file = clean_file(&env, b"hello world");
    let written = file.write(&env.context(), None, 6, b"WORLD").unwrap();
    assert_eq!(written, 5);
    assert!(file.is_dirty());
    assert_eq!(file.generation(), Some(1));
    assert_eq!(read_all(&env, &mut file), b"hello WORLD");
    assert!(staging(&file).starts_with(env.state_dir.path()));

    file.write(&env.context(), None, 0, b"J").unwrap();
    assert_eq!(file.generation(), Some(2));
    assert_eq!(read_all(&env, &mut file), b"Jello WORLD");
    assert_eq!(env.cas.calls().read_file, 1, "content fetched once");
    assert_eq!(env.drain_signals(), 1, "announced once");
}

#[test]
fn writing_past_the_end_fills_the_gap_with_zeros() {
    let env = env();
    let mut file = clean_file(&env, b"ab");
    file.write(&env.context(), None, 4, b"cd").unwrap();
    assert_eq!(read_all(&env, &mut file), b"ab\0\0cd");
    assert_eq!(file.getattr(&env.context()).unwrap().size, 6);
}

#[test]
fn truncate_dirties_and_resizes() {
    let env = env();
    let mut file = clean_file(&env, b"hello");
    let attr = file
        .setattr(&env.context(), None, Some(2), None, None, None, None)
        .unwrap();
    assert_eq!(attr.size, 2);
    assert!(file.is_dirty());
    assert_eq!(read_all(&env, &mut file), b"he");
    file.setattr(&env.context(), None, Some(4), None, None, None, None)
        .unwrap();
    assert_eq!(read_all(&env, &mut file), b"he\0\0");
    assert_eq!(file.generation(), Some(2));
}

#[test]
fn chmod_of_the_executable_bit_dirties_the_file() {
    let env = env();
    let mut file = clean_file(&env, b"#!/bin/sh\n");
    let attr = file
        .setattr(&env.context(), None, None, None, None, None, Some(0o755))
        .unwrap();
    assert!(file.is_dirty());
    assert!(file.executable());
    assert_eq!(attr.perm, 0o755);
    assert_eq!(read_all(&env, &mut file), b"#!/bin/sh\n");

    file.setattr(&env.context(), None, None, None, None, None, Some(0o644))
        .unwrap();
    assert!(!file.executable());
    assert_eq!(file.getattr(&env.context()).unwrap().perm, 0o644);
}

#[test]
fn times_are_recorded_on_a_dirty_file() {
    let env = env();
    let mut file = clean_file(&env, b"x");
    file.write(&env.context(), None, 0, b"y").unwrap();
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let attr = file
        .setattr(
            &env.context(),
            None,
            None,
            Some(mtime),
            Some(mtime),
            None,
            None,
        )
        .unwrap();
    assert_eq!(attr.mtime, mtime);
    assert_eq!(attr.atime, mtime);
    assert_eq!(file.getattr(&env.context()).unwrap().mtime, mtime);
}

#[test]
fn a_failed_fetch_leaves_the_file_clean() {
    let mut env = env();
    let mut file = clean_file(&env, b"hello");
    env.cas
        .inject_error(Rpc::ReadFile, VfsError::unavailable("daemon gone"));
    let error = file.write(&env.context(), None, 0, b"x").unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::Unavailable);
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
}

#[test]
fn a_dirty_file_serves_its_staging_file() {
    let env = env();
    let path = env.overlay.new_staging_path();
    std::fs::write(&path, b"staged").unwrap();
    let mut file = JjFile::dirty(path, 3, true);
    assert_eq!(read_all(&env, &mut file), b"staged");
    let attr = file.getattr(&env.context()).unwrap();
    assert_eq!(attr.size, 6);
    assert_eq!(attr.perm, 0o755);
}

#[test]
fn a_pin_keeps_the_content_of_the_walk() {
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    let pin = file.pin_for_upload(&env.overlay).unwrap().unwrap();
    file.write(&env.context(), None, 0, b"six").unwrap();
    assert_eq!(std::fs::read(&pin).unwrap(), b"two");
    assert_eq!(read_all(&env, &mut file), b"six");

    // Truncation must not reach the pin either.
    let pin = file.pin_for_upload(&env.overlay).unwrap().unwrap();
    file.setattr(&env.context(), None, Some(0), None, None, None, None)
        .unwrap();
    assert_eq!(std::fs::read(&pin).unwrap(), b"six");

    assert!(
        clean_file(&env, b"c")
            .pin_for_upload(&env.overlay)
            .unwrap()
            .is_none(),
        "a clean file has nothing to upload"
    );
}

#[test]
fn retiring_makes_the_file_clean_and_deletes_its_staging_file() {
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    let path = staging(&file);
    let new_id = env.cas.insert_file(b"two");
    file.retire(new_id.clone(), "dir/b.txt".to_owned(), true, Some(3));
    assert!(!file.is_dirty());
    assert!(file.executable());
    assert_eq!(file.origin_path(), Some("dir/b.txt"));
    assert!(!path.exists());
    assert_eq!(
        file.state(),
        &JjFileState::Clean {
            file_id: new_id,
            origin_path: "dir/b.txt".to_owned()
        }
    );
}

#[test]
fn discarding_deletes_the_staging_file() {
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    let path = staging(&file);
    file.discard_staging();
    assert!(!path.exists());
}

#[test]
fn setattr_on_a_symlink_changes_nothing_that_snapshots_see() {
    let env = env();
    let mut link = JjSymlink::local("target".to_owned(), 4);
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(5);
    let attr = link
        .setattr(&env.context(), None, None, Some(mtime), None, None)
        .unwrap();
    assert_eq!(attr.mtime, mtime);
    assert_eq!(link.generation(), Some(4));
    assert_eq!(link.readlink().unwrap(), "target");
}

#[test]
fn the_last_release_drops_the_cached_content_of_a_clean_file() {
    let env = env();
    let mut file = clean_file(&env, b"cached");
    assert_eq!(read_all(&env, &mut file), b"cached");
    assert_eq!(read_all(&env, &mut file), b"cached");
    assert_eq!(env.cas.calls().read_file, 1, "cached while open");
    file.release(
        &env.context(),
        core_vfs::backends::FileDescriptor::Stateless,
    )
    .unwrap();
    assert_eq!(read_all(&env, &mut file), b"cached");
    assert_eq!(env.cas.calls().read_file, 2, "fetched again after release");
}

#[test]
fn release_keeps_a_dirty_file() {
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    file.release(
        &env.context(),
        core_vfs::backends::FileDescriptor::Stateless,
    )
    .unwrap();
    assert!(file.is_dirty());
    assert_eq!(read_all(&env, &mut file), b"two");
}

#[test]
fn a_failed_write_still_records_the_file_as_dirty() {
    let mut env = env();
    let mut file = clean_file(&env, b"hello");
    // pwrite at this offset fails (EFBIG or EINVAL) after the copy.
    let error = file.write(&env.context(), None, i64::MAX, b"xy");
    assert!(error.is_err());
    assert!(file.is_dirty());
    assert!(file.generation().is_some_and(|generation| generation > 0));
    assert_eq!(env.drain_signals(), 1);
}

#[test]
fn a_write_after_the_upload_finished_does_not_copy() {
    use std::os::unix::fs::MetadataExt as _;
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    let inode = |file: &JjFile| std::fs::metadata(staging(file)).unwrap().ino();

    // An upload in flight: the write copies.
    let pin = file.pin_for_upload(&env.overlay).unwrap().unwrap();
    let before = inode(&file);
    file.write(&env.context(), None, 0, b"six").unwrap();
    assert_ne!(inode(&file), before);
    std::fs::remove_file(pin).unwrap();

    // The upload finished and deleted its pin: the write goes in place.
    let pin = file.pin_for_upload(&env.overlay).unwrap().unwrap();
    std::fs::remove_file(pin).unwrap();
    let before = inode(&file);
    file.write(&env.context(), None, 0, b"ten").unwrap();
    assert_eq!(inode(&file), before);
    assert_eq!(read_all(&env, &mut file), b"ten");
}

#[test]
fn retiring_to_new_content_moves_the_mtime_forward() {
    let env = env();
    let mut file = clean_file(&env, b"old");
    let before = file.getattr(&env.context()).unwrap().mtime;
    std::thread::sleep(Duration::from_millis(5));
    let same = env.cas.insert_file(b"old");
    file.retire(same, "dir/a.txt".to_owned(), false, Some(3));
    assert_eq!(
        file.getattr(&env.context()).unwrap().mtime,
        before,
        "same content: same mtime"
    );
    let new_id = env.cas.insert_file(b"new");
    file.retire(new_id, "dir/a.txt".to_owned(), false, Some(3));
    assert!(file.getattr(&env.context()).unwrap().mtime > before);
}

#[test]
fn retiring_a_dirty_file_to_its_uploaded_content_keeps_its_mtime() {
    let env = env();
    let mut file = clean_file(&env, b"old");
    file.write(&env.context(), None, 0, b"new").unwrap();
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234_567);
    file.setattr(&env.context(), None, None, None, Some(mtime), None, None)
        .unwrap();
    let uploaded = env.cas.insert_file(b"new");
    file.note_upload(uploaded.clone());
    file.retire(uploaded, "dir/a.txt".to_owned(), false, Some(3));
    assert_eq!(file.getattr(&env.context()).unwrap().mtime, mtime);
}

#[test]
fn retiring_a_dirty_file_to_other_content_gives_a_new_mtime() {
    let env = env();
    let mut file = clean_file(&env, b"old");
    file.write(&env.context(), None, 0, b"new").unwrap();
    let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_234_567);
    file.setattr(&env.context(), None, None, None, Some(mtime), None, None)
        .unwrap();
    file.note_upload(env.cas.insert_file(b"new"));
    file.retire(
        env.cas.insert_file(b"another commit"),
        "dir/a.txt".to_owned(),
        false,
        Some(14),
    );
    assert!(file.getattr(&env.context()).unwrap().mtime > mtime);

    // Without a known upload, too.
    let mut file = clean_file(&env, b"old");
    file.write(&env.context(), None, 0, b"new").unwrap();
    file.setattr(&env.context(), None, None, None, Some(mtime), None, None)
        .unwrap();
    file.retire(
        env.cas.insert_file(b"new"),
        "dir/a.txt".to_owned(),
        false,
        Some(3),
    );
    assert!(file.getattr(&env.context()).unwrap().mtime > mtime);
}

#[test]
fn dropping_a_dirty_file_keeps_its_staging_file() {
    // A shutdown drops every file; the bytes must outlive it (the next run
    // moves them to lost-<seconds>/).
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    let path = staging(&file);
    drop(file);
    assert_eq!(std::fs::read(path).unwrap(), b"two");
}

#[test]
fn a_new_empty_file_has_no_staging_file_until_written() {
    let env = env();
    let path = env.overlay.new_staging_path();
    let mut file = JjFile::new_empty(path.clone(), 1, false);
    assert_eq!(file.getattr(&env.context()).unwrap().size, 0);
    assert!(read_all(&env, &mut file).is_empty());
    assert!(!path.exists(), "a rolled-back create leaves nothing");
    file.write(&env.context(), None, 0, b"x").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"x");
    // An empty file pins and uploads as empty.
    let mut empty = JjFile::new_empty(env.overlay.new_staging_path(), 2, false);
    let pin = empty.pin_for_upload(&env.overlay).unwrap().unwrap();
    assert_eq!(std::fs::read(pin).unwrap(), b"");
}

#[test]
fn a_written_file_whose_staging_file_vanished_fails_with_eio() {
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    std::fs::remove_file(staging(&file)).unwrap();

    let mut buffer = [0; 16];
    let error = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "read: {error}");
    let error = file.write(&env.context(), None, 0, b"x").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "write: {error}");
    let error = file
        .setattr(&env.context(), None, Some(1), None, None, None, None)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "truncate: {error}");
    let error = file.pin_for_upload(&env.overlay).unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "pin: {error}");
    assert!(!staging(&file).exists(), "never recreated");
    let pins = std::fs::read_dir(env.state_dir.path().join("pins")).unwrap();
    assert_eq!(pins.count(), 0);
}

#[test]
fn a_pinned_file_whose_staging_file_vanished_fails_too() {
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    let pin = file.pin_for_upload(&env.overlay).unwrap().unwrap();
    std::fs::remove_file(pin).unwrap();
    std::fs::remove_file(staging(&file)).unwrap();
    let error = file.write(&env.context(), None, 0, b"x").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert!(!staging(&file).exists());
}
