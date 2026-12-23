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

use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::FileDescriptor;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsErrorKind;
use jjfsd::backends::jj_file::JjFile;
use jjfsd::backends::jj_file::JjFileState;
use jjfsd::backends::jj_symlink::JjSymlink;
use jjfsd::cas::TreeId;
use jjfsd::cas_grpc::status_to_vfs_error;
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

/// The whole-content fetch of the first write gives `ReadFile` the file's
/// size, which sets the deadline of the whole fetch.
#[test]
fn the_first_write_fetches_with_the_file_size() {
    let env = env();
    let mut file = clean_file(&env, b"hello world");
    file.write(&env.context(), None, 6, b"WORLD").unwrap();
    assert_eq!(env.cas.read_sizes(), [Some(11)]);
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

/// `open(O_TRUNC)` (`> file` in a shell, an editor's in-place save) reaches
/// the backend as a truncate to 0. The old content is about to be thrown
/// away, so it should not be downloaded first.
#[test]
fn truncate_to_zero_does_not_fetch_the_old_content() {
    let env = env();
    let mut file = clean_file(&env, &vec![b'x'; 1 << 20]);
    file.setattr(&env.context(), None, Some(0), None, None, None, None)
        .unwrap();
    assert!(file.is_dirty());
    assert_eq!(file.getattr(&env.context()).unwrap().size, 0);
    assert_eq!(
        env.cas.calls().read_file,
        0,
        "truncating to 0 downloaded the whole old content"
    );
}

/// A truncate keeps only the first `size` bytes, so only those are fetched.
#[test]
fn truncate_to_a_smaller_size_fetches_only_the_bytes_it_keeps() {
    let env = env();
    let content: Vec<u8> = (0..1u32 << 20).map(|i| i as u8).collect();
    let mut file = clean_file(&env, &content);
    let attr = file
        .setattr(&env.context(), None, Some(3), None, None, None, None)
        .unwrap();
    assert!(file.is_dirty());
    assert_eq!(attr.size, 3);
    assert_eq!(read_all(&env, &mut file), [0, 1, 2]);
    assert_eq!(env.cas.calls().read_file, 1);
    assert_eq!(
        env.cas.calls().read_file_bytes,
        3,
        "truncating to 3 bytes downloaded more than it keeps"
    );
}

/// With jj-daemon down, `> file` on a committed file still works: it needs
/// none of the old content.
#[test]
fn truncate_to_zero_works_while_the_cas_is_unavailable() {
    let mut env = env();
    let mut file = clean_file(&env, b"hello");
    for rpc in [Rpc::ReadFile, Rpc::StatFile] {
        env.cas
            .inject_error(rpc, VfsError::unavailable("daemon gone"));
    }
    let attr = file
        .setattr(&env.context(), None, Some(0), None, None, None, None)
        .unwrap();
    assert_eq!(attr.size, 0);
    assert!(file.is_dirty());
    file.write(&env.context(), None, 0, b"new").unwrap();
    assert_eq!(read_all(&env, &mut file), b"new");
    assert_eq!(env.drain_signals(), 1, "the change is announced");
}

/// A reply shorter than the prefix a truncate keeps, from a file known to
/// be longer, is an error, never bytes silently replaced by zeros.
#[test]
fn a_short_reply_to_a_truncate_fails_and_leaves_the_file_clean() {
    let mut env = env();
    let mut file = clean_file(&env, b"hello");
    env.cas.cap_read_file(Some(1));
    let error = file
        .setattr(&env.context(), None, Some(3), None, None, None, None)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
    env.cas.cap_read_file(None);
    assert_eq!(read_all(&env, &mut file), b"hello");
}

/// The whole-content path (a write, a chmod, a truncate past the end) has
/// the same rule: a reply shorter than a known size is an error, never
/// content silently padded with zeros.
#[test]
fn a_short_reply_on_the_whole_content_path_fails_and_leaves_the_file_clean() {
    let mut env = env();
    let mut file = clean_file(&env, b"hello");
    env.cas.cap_read_file(Some(1));
    let error = file
        .setattr(&env.context(), None, Some(8), None, None, None, None)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "truncate: {error}");
    let error = file.write(&env.context(), None, 0, b"J").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "write: {error}");
    let error = file
        .setattr(&env.context(), None, None, None, None, None, Some(0o755))
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "chmod: {error}");
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
    env.cas.cap_read_file(None);
    assert_eq!(read_all(&env, &mut file), b"hello");
}

/// A plain read of a clean file whose reply is shorter than its known size
/// is an error, and nothing is cached.
#[test]
fn a_short_reply_to_a_read_fails() {
    let env = env();
    let mut file = clean_file(&env, b"hello");
    env.cas.cap_read_file(Some(1));
    let mut buffer = [0; 16];
    let error = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    env.cas.cap_read_file(None);
    assert_eq!(read_all(&env, &mut file), b"hello");
}

/// A known-size file truncated past its end, with no earlier read, is
/// fetched whole and padded with zeros.
#[test]
fn truncate_past_the_end_of_a_file_of_known_size_pads_with_zeros() {
    let env = env();
    let mut file = clean_file(&env, b"hello");
    let attr = file
        .setattr(&env.context(), None, Some(8), None, None, None, None)
        .unwrap();
    assert_eq!(attr.size, 8);
    assert_eq!(read_all(&env, &mut file), b"hello\0\0\0");
    assert_eq!(env.cas.calls().read_file, 1);
}

/// A truncate to exactly the known size keeps every byte: no download, and
/// the file stays clean. Like any truncate it sets the mtime and ctime.
#[test]
fn truncate_to_the_known_size_downloads_nothing_and_stays_clean() {
    let mut env = env();
    let mut file = clean_file(&env, b"hello");
    let before = file.getattr(&env.context()).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    let attr = file
        .setattr(&env.context(), None, Some(5), None, None, None, None)
        .unwrap();
    assert_eq!(attr.size, 5);
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
    assert_eq!(env.cas.calls().read_file, 0, "a same-size truncate fetched");
    assert!(attr.mtime > before.mtime);
    assert!(attr.ctime > before.ctime);
    assert_eq!(read_all(&env, &mut file), b"hello");
}

/// When the staging file cannot be created, the file stays clean and its
/// content is still jj-daemon's: the next read asks for it again.
#[test]
fn a_staging_failure_leaves_the_file_clean() {
    let mut env = env();
    let mut file = clean_file(&env, b"hello");
    assert_eq!(read_all(&env, &mut file), b"hello");
    let staging_dir = env.state_dir.path().join("staging");
    let moved = env.state_dir.path().join("staging-moved");
    std::fs::rename(&staging_dir, &moved).unwrap();
    file.setattr(&env.context(), None, Some(2), None, None, None, None)
        .unwrap_err();
    file.write(&env.context(), None, 0, b"J").unwrap_err();
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
    let fetches = env.cas.calls().read_file;
    assert_eq!(read_all(&env, &mut file), b"hello");
    assert_eq!(env.cas.calls().read_file, fetches + 1);
    std::fs::rename(&moved, &staging_dir).unwrap();
    file.write(&env.context(), None, 0, b"J").unwrap();
    assert_eq!(read_all(&env, &mut file), b"Jello");
}

/// A clean file whose tree entry carried no size.
fn clean_file_of_unknown_size(env: &Env, content: &[u8]) -> JjFile {
    JjFile::clean(
        env.cas.insert_file(content),
        "dir/a.txt".to_owned(),
        false,
        None,
    )
}

/// Without a known size, a truncate still asks for only the bytes it keeps
/// (and no `StatFile` first).
#[test]
fn truncate_of_a_file_of_unknown_size_fetches_only_the_bytes_it_keeps() {
    let env = env();
    let content: Vec<u8> = (0..1u32 << 20).map(|i| i as u8).collect();
    let mut file = clean_file_of_unknown_size(&env, &content);
    file.setattr(&env.context(), None, Some(3), None, None, None, None)
        .unwrap();
    assert_eq!(read_all(&env, &mut file), [0, 1, 2]);
    let calls = env.cas.calls();
    assert_eq!((calls.read_file, calls.read_file_bytes), (1, 3));
    assert_eq!(calls.stat_file, 0);
}

/// Without a known size, a shorter reply that `StatFile` confirms is the
/// whole file: a truncate past its end, or a shrink and then a growth,
/// fills with zeros.
#[test]
fn truncate_of_a_file_of_unknown_size_pads_with_zeros() {
    let env = env();
    let mut file = clean_file_of_unknown_size(&env, b"hello");
    file.setattr(&env.context(), None, Some(8), None, None, None, None)
        .unwrap();
    assert_eq!(read_all(&env, &mut file), b"hello\0\0\0");

    let mut file = clean_file_of_unknown_size(&env, b"hello");
    file.setattr(&env.context(), None, Some(2), None, None, None, None)
        .unwrap();
    file.setattr(&env.context(), None, Some(4), None, None, None, None)
        .unwrap();
    assert_eq!(read_all(&env, &mut file), b"he\0\0");
}

/// Without a known size, a reply shorter than the prefix a truncate keeps
/// may be the whole file or a broken reply: `StatFile` tells them apart.
/// A checkout that swaps in a five-byte file without its size, then a
/// truncate to 3 that gets one byte back, is an error, never `h\0\0`.
#[test]
fn a_short_reply_to_a_truncate_of_a_file_of_unknown_size_fails() {
    let mut env = env();
    let mut file = clean_file_of_unknown_size(&env, b"hello");
    env.cas.cap_read_file(Some(1));
    let error = file
        .setattr(&env.context(), None, Some(3), None, None, None, None)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
    assert_eq!(env.cas.calls().stat_file, 1);
    env.cas.cap_read_file(None);
    assert_eq!(read_all(&env, &mut file), b"hello");
}

/// The window is not reused: a truncate after a read fetches only the bytes
/// it keeps.
#[test]
fn truncate_after_a_read_fetches_only_the_bytes_it_keeps() {
    let env = env();
    let mut file = clean_file(&env, b"hello");
    assert_eq!(read_all(&env, &mut file), b"hello");
    file.setattr(&env.context(), None, Some(2), None, None, None, None)
        .unwrap();
    assert_eq!(read_all(&env, &mut file), b"he");
    assert_eq!(env.cas.read_ranges(), [(0, Some(6)), (0, Some(2))]);
}

/// The window is not reused: a write after a read fetches the whole content
/// once more, with the byte that shows a longer file.
#[test]
fn write_after_a_read_fetches_the_whole_content() {
    let env = env();
    let mut file = clean_file(&env, b"hello");
    let mut buffer = [0; 2];
    assert_eq!(file.read(&env.context(), None, 1, &mut buffer).unwrap(), 2);
    assert_eq!(&buffer, b"el");
    file.write(&env.context(), None, 0, b"J").unwrap();
    assert_eq!(read_all(&env, &mut file), b"Jello");
    assert_eq!(env.cas.read_ranges(), [(0, Some(6)), (0, Some(6))]);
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

/// The first write or truncate of a clean file copies its content up from
/// jj-daemon: a store error there is `EIO`, never `ENOENT` or `EINVAL`, for
/// a name that exists, and the cause stays in the kind. The file stays
/// clean.
#[test]
fn a_store_error_on_the_copy_up_is_eio() {
    for (status, kind) in [
        (
            tonic::Status::not_found("no such file"),
            VfsErrorKind::DataLoss,
        ),
        (
            tonic::Status::invalid_argument("bad id"),
            VfsErrorKind::Internal,
        ),
    ] {
        let mut env = env();
        let mut file = clean_file(&env, b"hello");
        env.cas
            .inject_error(Rpc::ReadFile, status_to_vfs_error(&status));
        let error = file.write(&env.context(), None, 0, b"x").unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "write: {error}");
        assert_eq!(error.kind(), kind, "write: {error}");
        let error = file
            .setattr(&env.context(), None, Some(2), None, None, None, None)
            .unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "truncate: {error}");
        assert_eq!(error.kind(), kind, "truncate: {error}");
        assert!(!file.is_dirty());
        assert_eq!(env.drain_signals(), 0);
    }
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

/// A clean file's window serves repeat reads while open and never outlives
/// the last release.
#[test]
fn the_last_release_drops_the_window_of_a_clean_file() {
    let env = env();
    let mut file = clean_file(&env, b"cached");
    assert_eq!(read_all(&env, &mut file), b"cached");
    assert_eq!(read_all(&env, &mut file), b"cached");
    assert_eq!(env.cas.calls().read_file, 1, "the window serves while open");
    file.release(
        &env.context(),
        core_vfs_reimpl::backends::FileDescriptor::Stateless,
    )
    .unwrap();
    assert_eq!(read_all(&env, &mut file), b"cached");
    assert_eq!(env.cas.read_ranges(), [(0, Some(7)), (0, Some(7))]);
}

/// A checkout that gives an open clean file new content drops its window:
/// the next read is the new content, never the old window.
#[test]
fn retire_drops_the_window_of_a_clean_file() {
    let env = env();
    let mut file = clean_file(&env, b"old");
    assert_eq!(read_all(&env, &mut file), b"old");
    let new_id = env.cas.insert_file(b"new");
    file.retire(new_id, "dir/a.txt".to_owned(), false, Some(3));
    assert_eq!(read_all(&env, &mut file), b"new");
}

#[test]
fn release_keeps_a_dirty_file() {
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    file.release(
        &env.context(),
        core_vfs_reimpl::backends::FileDescriptor::Stateless,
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
    let mut file = JjFile::new_empty(path.clone(), 1, 0o644);
    assert_eq!(file.getattr(&env.context()).unwrap().size, 0);
    assert!(read_all(&env, &mut file).is_empty());
    assert!(!path.exists(), "a rolled-back create leaves nothing");
    file.write(&env.context(), None, 0, b"x").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"x");
    // An empty file pins and uploads as empty.
    let mut empty = JjFile::new_empty(env.overlay.new_staging_path(), 2, 0o644);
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

/// `fsync` and `fdatasync` on a dirty file sync its staging file: they
/// succeed while it is there, and fail with `EIO` once it is gone, instead
/// of reporting writes durable that no longer exist anywhere.
#[test]
fn fsync_syncs_the_staging_file() {
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    for datasync in [false, true] {
        file.fsync(&env.context(), FileDescriptor::Stateless, datasync)
            .unwrap();
    }
    assert_eq!(std::fs::read(staging(&file)).unwrap(), b"two");

    std::fs::remove_file(staging(&file)).unwrap();
    for datasync in [false, true] {
        let error = file
            .fsync(&env.context(), FileDescriptor::Stateless, datasync)
            .unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "datasync {datasync}: {error}");
    }
}

/// `fsync` also syncs the staging directory, which holds the staging file's
/// entry, and its failure reaches the application: here the directory can't
/// be opened, as it isn't readable.
#[test]
fn fsync_syncs_the_staging_directory() {
    use std::os::unix::fs::PermissionsExt as _;
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        // Root opens the directory whatever its mode.
        return;
    }
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    let staging_dir = staging(&file).parent().unwrap().to_owned();
    let chmod = |mode| {
        std::fs::set_permissions(&staging_dir, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    chmod(0o300);
    let result = file.fsync(&env.context(), FileDescriptor::Stateless, false);
    chmod(0o700);
    assert_eq!(result.unwrap_err().errno(), libc::EACCES);
    file.fsync(&env.context(), FileDescriptor::Stateless, false)
        .unwrap();
}

/// A write while an upload holds the pin replaces the fsynced staging file
/// with a copy (synced before the rename), which keeps the fsynced bytes
/// and gets the new ones; the pin keeps what the walk saw.
#[test]
fn a_write_after_fsync_and_pin_replaces_the_staging_file_with_a_copy() {
    use std::os::unix::fs::MetadataExt as _;
    let env = env();
    let mut file = clean_file(&env, b"one");
    file.write(&env.context(), None, 0, b"two").unwrap();
    file.fsync(&env.context(), FileDescriptor::Stateless, true)
        .unwrap();
    let inode = |file: &JjFile| std::fs::metadata(staging(file)).unwrap().ino();
    let before = inode(&file);
    let pin = file.pin_for_upload(&env.overlay).unwrap().unwrap();
    file.write(&env.context(), None, 3, b"!").unwrap();
    assert_ne!(inode(&file), before, "the staging file is a new copy");
    assert_eq!(std::fs::read(staging(&file)).unwrap(), b"two!");
    assert_eq!(std::fs::read(&pin).unwrap(), b"two");
    file.fsync(&env.context(), FileDescriptor::Stateless, false)
        .unwrap();
}

/// A clean file has nothing local to sync, and a new file never written
/// has no staging file yet: `fsync` succeeds and fetches nothing.
#[test]
fn fsync_of_a_clean_or_unwritten_file_does_nothing() {
    let env = env();
    let mut file = clean_file(&env, b"one");
    let before = env.cas.calls();
    file.fsync(&env.context(), FileDescriptor::Stateless, false)
        .unwrap();
    assert_eq!(env.cas.calls(), before);
    assert!(!file.is_dirty());

    let path = env.overlay.new_staging_path();
    let mut empty = JjFile::new_empty(path.clone(), 1, 0o644);
    empty
        .fsync(&env.context(), FileDescriptor::Stateless, true)
        .unwrap();
    assert!(!path.exists());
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

/// A file whose size is unknown (a checkout swapped in new content without
/// it) and that is written before the next `getattr`: the whole-content
/// download must still be checked against the size, from `StatFile`, so a
/// short reply is `EIO`, never a one-byte file that loses the suffix the
/// write did not touch.
#[test]
fn a_short_whole_content_reply_for_a_file_of_unknown_size_fails() {
    let mut env = env();
    let mut file = clean_file_of_unknown_size(&env, b"hello");
    env.cas.cap_read_file(Some(1));
    let error = file.write(&env.context(), None, 0, b"J").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "write: {error}");
    let error = file
        .setattr(&env.context(), None, None, None, None, None, Some(0o755))
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "chmod: {error}");
    let mut buffer = [0; 16];
    let error = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "read: {error}");
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
    env.cas.cap_read_file(None);
    file.write(&env.context(), None, 0, b"J").unwrap();
    assert_eq!(read_all(&env, &mut file), b"Jello");
}

/// `> file` on a committed empty file needs none of the old content either:
/// with jj-daemon down, the truncate to 0 and the write that follows work
/// and make no `ReadFile` call.
#[test]
fn overwriting_an_empty_file_works_while_the_cas_is_unavailable() {
    let mut env = env();
    let mut file = clean_file(&env, b"");
    // jj-daemon is gone: any download would fail.
    for rpc in [Rpc::ReadFile, Rpc::StatFile] {
        env.cas
            .inject_error(rpc, VfsError::unavailable("daemon gone"));
    }
    file.setattr(&env.context(), None, Some(0), None, None, None, None)
        .unwrap();
    file.write(&env.context(), None, 0, b"new").unwrap();
    assert_eq!(read_all(&env, &mut file), b"new");
    assert_eq!(env.drain_signals(), 1, "the change is announced");
}

/// A reply longer than the file's known size is an error on every download
/// path, never extra bytes served, nor a size that changes after the first
/// read; the file stays clean.
#[test]
fn a_reply_longer_than_the_known_size_fails() {
    let mut env = env();
    let mut file = clean_file(&env, b"hello");
    env.cas.extend_read_file(b"world");
    let mut buffer = [0; 16];
    let error = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "read: {error}");
    let error = file.write(&env.context(), None, 0, b"J").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "write: {error}");
    let error = file
        .setattr(&env.context(), None, None, None, None, None, Some(0o755))
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "chmod: {error}");
    let error = file
        .setattr(&env.context(), None, Some(8), None, None, None, None)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "truncate past the end: {error}");
    let error = file
        .setattr(&env.context(), None, Some(3), None, None, None, None)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "truncate to a prefix: {error}");
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
    assert_eq!(file.getattr(&env.context()).unwrap().size, 5);
    env.cas.extend_read_file(b"");
    assert_eq!(read_all(&env, &mut file), b"hello");
}

/// A file just one byte longer than its tree size: the whole content is
/// asked for with one byte to spare, so the extra byte shows and fails the
/// download, never served nor turned into a new size.
#[test]
fn a_file_one_byte_longer_than_its_size_fails() {
    let mut env = env();
    let mut file = JjFile::clean(
        env.cas.insert_file(b"hello!"),
        "dir/a.txt".to_owned(),
        false,
        Some(5),
    );
    let mut buffer = [0; 16];
    let error = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "read: {error}");
    let error = file.write(&env.context(), None, 0, b"J").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "write: {error}");
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
    assert_eq!(file.getattr(&env.context()).unwrap().size, 5);
}

/// Without a known size, the reply to a truncate's prefix download may not
/// be longer than the prefix asked for, and a whole-content download is
/// checked against the size `StatFile` gives.
#[test]
fn a_reply_longer_than_asked_for_fails_for_a_file_of_unknown_size() {
    let mut env = env();
    let mut file = clean_file_of_unknown_size(&env, b"hello");
    env.cas.extend_read_file(b"world");
    let error = file
        .setattr(&env.context(), None, Some(3), None, None, None, None)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "truncate to a prefix: {error}");
    let error = file.write(&env.context(), None, 0, b"J").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "write: {error}");
    let mut buffer = [0; 16];
    let error = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "read: {error}");
    assert!(!file.is_dirty());
    assert_eq!(env.drain_signals(), 0);
    env.cas.extend_read_file(b"");
    assert_eq!(read_all(&env, &mut file), b"hello");
}

/// A chmod of a clean file whose size is not known yet answers with a stat:
/// if that fails, the chmod is refused and neither shows nor stores the mode.
#[test]
fn a_chmod_with_a_failed_stat_keeps_the_old_mode() {
    let env = env();
    let id = env.cas.insert_file(b"secret");
    let mut file = JjFile::clean(id.clone(), "dir/a.txt".to_owned(), false, None);
    env.cas
        .inject_error(Rpc::StatFile, VfsError::eio("stat failed"));
    let error = file
        .setattr(&env.context(), None, None, None, None, None, Some(0o600))
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    env.cas.clear_error(Rpc::StatFile);
    assert_eq!(file.getattr(&env.context()).unwrap().perm, 0o644);
    assert_eq!(env.overlay.modes().get("dir/a.txt", &id, false), None);
}
