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

//! A clean file larger than `HANDOFF_MIN_BYTES` reads through jj-daemon's
//! descriptor of its cached content (`CasClient::open_content`), against a
//! `FakeCas`.

mod write_support;

use std::io::Write as _;
use std::sync::Arc;

use core_vfs_reimpl::backends::FileBackend as _;
use core_vfs_reimpl::backends::FileDescriptor;
use jjfsd::backends::jj_file::JjFile;
use jjfsd::cas::FileId;
use jjfsd::cas::TreeId;
use jjfsd::fake_cas::FakeCas;
use jjfsd::fake_cas::Rpc;
use jjfsd::fake_cas::ServeContent;
use write_support::Env;

/// `HANDOFF_MIN_BYTES`: the descriptor serves clean files above it.
const HANDOFF_MIN: usize = 512 << 10;

/// `WINDOW_BYTES`: what one `ReadFile` of a sequential read fetches.
const WINDOW: usize = 4 << 20;

fn env() -> Env {
    Env::new(Arc::new(FakeCas::new()), TreeId::new(vec![0]))
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

/// A temporary file holding `content`, open read-only, as jj-daemon hands
/// over its cached copy.
fn cached(content: &[u8]) -> std::fs::File {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(content).unwrap();
    std::fs::File::open(file.path()).unwrap()
}

/// Makes the fake hand over its content as `cached` does.
fn serve_cached(env: &Env) {
    env.cas
        .serve_content(Box::new(|content| Some(cached(content))));
}

fn clean_file(env: &Env, content: &[u8]) -> JjFile {
    JjFile::clean(
        env.cas.insert_file(content),
        "big".to_owned(),
        false,
        Some(content.len() as u64),
    )
}

fn read(env: &Env, file: &mut JjFile, offset: usize, len: usize) -> Vec<u8> {
    let mut buffer = vec![0; len];
    let n = file
        .read(&env.context(), None, offset as i64, &mut buffer)
        .unwrap();
    buffer.truncate(n);
    buffer
}

fn release(env: &Env, file: &mut JjFile) {
    file.release(&env.context(), FileDescriptor::Stateless)
        .unwrap();
}

/// Whether no slot for open files is taken: with one slot in all, it can
/// be taken.
fn slots_all_free(env: &Env) -> bool {
    env.overlay.set_max_held_files(1);
    let free = env.overlay.take_hold_slot();
    if free {
        env.overlay.give_back_hold_slot();
    }
    env.overlay.set_max_held_files(1 << 20);
    free
}

#[test]
fn a_large_file_read_in_pieces_asks_once_and_never_reads_a_range() {
    let env = env();
    serve_cached(&env);
    let content = pattern(2 * HANDOFF_MIN + 12345);
    let mut file = clean_file(&env, &content);
    let mut all = Vec::new();
    while all.len() < content.len() {
        let piece = read(&env, &mut file, all.len(), 128 << 10);
        assert!(!piece.is_empty());
        all.extend_from_slice(&piece);
    }
    assert_eq!(all, content);
    assert_eq!(read(&env, &mut file, 5, 10), content[5..15], "a jump");
    assert_eq!(read(&env, &mut file, content.len(), 10), b"");
    assert_eq!(env.cas.calls().open_content, 1);
    assert_eq!(env.cas.calls().read_file, 0);
    assert!(!slots_all_free(&env), "the descriptor holds a slot");
    release(&env, &mut file);
    assert!(slots_all_free(&env));
}

#[test]
fn a_file_at_or_under_the_threshold_never_asks() {
    for len in [HANDOFF_MIN - 1, HANDOFF_MIN] {
        let env = env();
        serve_cached(&env);
        let content = pattern(len);
        let mut file = clean_file(&env, &content);
        assert_eq!(read(&env, &mut file, 100, 10), content[100..110], "{len}");
        assert_eq!(env.cas.calls().open_content, 0, "{len}");
        assert_eq!(env.cas.calls().read_file, 1, "{len}");
    }
}

/// A descriptor of another length, a directory, or one open for writing is
/// not used: the file reads through `ReadFile` and the slot goes back. (The
/// directory also has another length: the unit tests of `usable` check the
/// file type alone.)
#[test]
fn an_unusable_descriptor_falls_back_to_read_file() {
    let content = pattern(HANDOFF_MIN + 1);
    let cases: [(&str, ServeContent); 3] = [
        (
            "another length",
            Box::new(|content| Some(cached(&content[1..]))),
        ),
        (
            "a directory",
            Box::new(|_| Some(std::fs::File::open(std::env::temp_dir()).unwrap())),
        ),
        (
            "read-write",
            Box::new(|content| {
                let mut file = tempfile::tempfile().unwrap();
                file.write_all(content).unwrap();
                Some(file)
            }),
        ),
    ];
    for (what, serve) in cases {
        let env = env();
        env.cas.serve_content(serve);
        let mut file = clean_file(&env, &content);
        assert_eq!(read(&env, &mut file, 0, 10), content[..10], "{what}");
        assert_eq!(env.cas.calls().open_content, 1, "{what}");
        assert_eq!(env.cas.calls().read_file, 1, "{what}");
        assert!(slots_all_free(&env), "{what}");
    }
}

/// Content jj-daemon could not fetch fails the read with `EIO`, without a
/// second wait through `ReadFile`, and the slot goes back. Once jj-daemon
/// can fetch it, a read (after `FAILURE_HOLD`) succeeds.
#[test]
fn content_that_could_not_be_fetched_fails_without_read_file() {
    let env = env();
    serve_cached(&env);
    env.cas.inject_error(
        Rpc::OpenContent,
        core_vfs_reimpl::error::VfsError::eio("jj-daemon: Unavailable: jj-server sent nothing"),
    );
    let content = pattern(HANDOFF_MIN + 1);
    let mut file = clean_file(&env, &content);

    let mut buffer = vec![0; 10];
    let error = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();

    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert_eq!(env.cas.calls().open_content, 1);
    assert_eq!(env.cas.calls().read_file, 0);
    assert!(slots_all_free(&env));

    env.cas.clear_error(Rpc::OpenContent);
    std::thread::sleep(PAST_FAILURE_HOLD);
    assert_eq!(read(&env, &mut file, 0, 10), content[..10]);
}

/// A clean file's `ReadFile` gives the file's size, which sets the
/// deadline of the whole fetch.
#[test]
fn a_read_file_is_given_the_file_size() {
    let env = env();
    let content = pattern(1000);
    let mut file = clean_file(&env, &content);
    assert_eq!(read(&env, &mut file, 0, 1000), content);
    assert_eq!(env.cas.read_sizes(), [Some(1000)]);
}

/// `FAILURE_HOLD`: how long a failed fetch fails the reads that would ask
/// again, with a margin.
const PAST_FAILURE_HOLD: std::time::Duration = std::time::Duration::from_millis(1100);

/// A failed `ReadFile` fails the kernel's immediate retry of the read at
/// once, with the same errno and no second call; a read after
/// `FAILURE_HOLD` asks again and gets the content once jj-daemon is back.
#[test]
fn a_failed_read_file_fails_the_retry_at_once_then_asks_again() {
    let env = env();
    let content = pattern(1000);
    let mut file = clean_file(&env, &content);
    env.cas.inject_error(
        Rpc::ReadFile,
        core_vfs_reimpl::error::VfsError::eio("jj-daemon: Unavailable: jj-server sent nothing"),
    );
    let mut buffer = vec![0; 10];
    let error = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    let retry = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    assert_eq!((error.errno(), retry.errno()), (libc::EIO, libc::EIO));
    assert_eq!(env.cas.calls().read_file, 1);

    env.cas.clear_error(Rpc::ReadFile);
    std::thread::sleep(PAST_FAILURE_HOLD);
    assert_eq!(read(&env, &mut file, 0, 1000), content);
    assert_eq!(env.cas.calls().read_file, 2);
}

/// The same for a failed handoff: the retry fails at once without asking
/// again, and after `FAILURE_HOLD` the file asks jj-daemon again.
#[test]
fn a_failed_handoff_fails_the_retry_at_once_then_asks_again() {
    let env = env();
    serve_cached(&env);
    env.cas.inject_error(
        Rpc::OpenContent,
        core_vfs_reimpl::error::VfsError::eio("jj-daemon: Unavailable: jj-server sent nothing"),
    );
    let content = pattern(HANDOFF_MIN + 1);
    let mut file = clean_file(&env, &content);
    let mut buffer = vec![0; 10];
    file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    let retry = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    assert_eq!(retry.errno(), libc::EIO, "{retry}");
    let calls = env.cas.calls();
    assert_eq!((calls.open_content, calls.read_file), (1, 0));

    env.cas.clear_error(Rpc::OpenContent);
    std::thread::sleep(PAST_FAILURE_HOLD);
    assert_eq!(read(&env, &mut file, 0, content.len()), content);
    let calls = env.cas.calls();
    assert_eq!((calls.open_content, calls.read_file), (2, 0));
}

/// jj-daemon away on the first read: no descriptor (the content socket
/// refused) and a failed `ReadFile`. The file is not settled on `ReadFile`:
/// once jj-daemon is back, the next read asks for the descriptor and reads
/// through it.
#[test]
fn a_read_while_jj_daemon_is_away_leaves_the_descriptor_unasked() {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    let env = env();
    let back = Arc::new(AtomicBool::new(false));
    {
        let back = Arc::clone(&back);
        env.cas.serve_content(Box::new(move |content| {
            back.load(Ordering::SeqCst).then(|| cached(content))
        }));
    }
    env.cas.inject_error(
        Rpc::ReadFile,
        core_vfs_reimpl::error::VfsError::eio("jj-daemon: Unavailable: connection refused"),
    );
    let content = pattern(HANDOFF_MIN + 1);
    let mut file = clean_file(&env, &content);
    let mut buffer = vec![0; 10];
    file.read(&env.context(), None, 0, &mut buffer).unwrap_err();

    back.store(true, std::sync::atomic::Ordering::SeqCst);
    env.cas.clear_error(Rpc::ReadFile);
    std::thread::sleep(PAST_FAILURE_HOLD);
    assert_eq!(read(&env, &mut file, 0, content.len()), content);
    let calls = env.cas.calls();
    assert_eq!((calls.open_content, calls.read_file), (2, 1));
}

/// With every slot for open files taken, and jj-daemon away (`ReadFile`
/// fails), the file is not settled on `ReadFile`: once a slot is free and
/// jj-daemon is back, the next read asks for the descriptor and reads
/// through it.
#[test]
fn a_read_without_a_slot_that_fails_leaves_the_descriptor_unasked() {
    let env = env();
    serve_cached(&env);
    env.overlay.set_max_held_files(0);
    env.cas.inject_error(
        Rpc::ReadFile,
        core_vfs_reimpl::error::VfsError::eio("jj-daemon: Unavailable: connection refused"),
    );
    let content = pattern(HANDOFF_MIN + 1);
    let mut file = clean_file(&env, &content);
    let mut buffer = vec![0; 10];
    file.read(&env.context(), None, 0, &mut buffer).unwrap_err();

    env.overlay.set_max_held_files(1 << 20);
    env.cas.clear_error(Rpc::ReadFile);
    std::thread::sleep(PAST_FAILURE_HOLD);
    assert_eq!(read(&env, &mut file, 0, content.len()), content);
    let calls = env.cas.calls();
    assert_eq!((calls.open_content, calls.read_file), (1, 1));
}

/// A cached file cut short behind the descriptor: the read past its new end
/// fails with `EIO` (never padded), and the next one reads with `ReadFile`.
#[test]
fn a_file_shortened_behind_the_descriptor_fails_once_then_reads_ranges() {
    let env = env();
    let content = pattern(HANDOFF_MIN + 4096);
    let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    std::fs::write(&path, &content).unwrap();
    let served = path.to_path_buf();
    env.cas.serve_content(Box::new(move |_| {
        Some(std::fs::File::open(&served).unwrap())
    }));
    let mut file = clean_file(&env, &content);
    assert_eq!(read(&env, &mut file, 0, 10), content[..10]);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(HANDOFF_MIN as u64)
        .unwrap();
    let mut buffer = vec![0; 4096];
    let error = file
        .read(&env.context(), None, HANDOFF_MIN as i64, &mut buffer)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert!(slots_all_free(&env));
    assert_eq!(
        read(&env, &mut file, HANDOFF_MIN, 4096),
        content[HANDOFF_MIN..]
    );
    assert_eq!(env.cas.calls().read_file, 1);
    assert_eq!(env.cas.calls().open_content, 1);
}

/// Reads served by the descriptor still count for read-ahead: after a
/// failed `pread` elsewhere, a read from where they ended is sequential,
/// so its `ReadFile` fetches the whole window rather than the exact range.
#[test]
fn a_read_after_descriptor_reads_falls_back_to_a_window() {
    let env = env();
    let content = pattern(2 * WINDOW);
    let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    std::fs::write(&path, &content).unwrap();
    let served = path.to_path_buf();
    env.cas.serve_content(Box::new(move |_| {
        Some(std::fs::File::open(&served).unwrap())
    }));
    let mut file = clean_file(&env, &content);
    let end = 2 * HANDOFF_MIN;
    let mut offset = 0;
    while offset < end {
        assert_eq!(
            read(&env, &mut file, offset, 128 << 10),
            content[offset..offset + (128 << 10)]
        );
        offset += 128 << 10;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(end as u64)
        .unwrap();
    let mut buffer = vec![0; 4096];
    let error = file
        .read(&env.context(), None, (end + 4096) as i64, &mut buffer)
        .unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert_eq!(read(&env, &mut file, end, 4096), content[end..end + 4096]);
    assert_eq!(env.cas.read_ranges(), [(0, Some(WINDOW as u64))]);
    assert_eq!(env.cas.calls().open_content, 1);
}

/// A refusal is remembered while the file stays open: one ask, not one per
/// read. The second read is past the first window, so it reads with
/// `ReadFile` again rather than from the window. The last release forgets
/// the refusal.
#[test]
fn no_descriptor_is_asked_for_once_per_open() {
    let env = env();
    env.cas.serve_content(Box::new(|_| None));
    let content = pattern(WINDOW + 4096);
    let mut file = clean_file(&env, &content);
    assert_eq!(read(&env, &mut file, 0, 10), content[..10]);
    assert_eq!(
        read(&env, &mut file, WINDOW, 10),
        content[WINDOW..WINDOW + 10]
    );
    assert_eq!(env.cas.calls().read_file, 2);
    assert_eq!(env.cas.calls().open_content, 1);
    assert!(slots_all_free(&env));
    release(&env, &mut file);
    assert_eq!(read(&env, &mut file, 0, 10), content[..10]);
    assert_eq!(env.cas.calls().open_content, 2);
}

#[test]
fn without_a_slot_the_file_reads_ranges() {
    let env = env();
    serve_cached(&env);
    env.overlay.set_max_held_files(0);
    let content = pattern(HANDOFF_MIN + 1);
    let mut file = clean_file(&env, &content);
    assert_eq!(read(&env, &mut file, 0, 10), content[..10]);
    assert_eq!(env.cas.calls().open_content, 0);
    assert_eq!(env.cas.calls().read_file, 1);
}

/// A write makes the file dirty: the descriptor closes, the slot goes back,
/// and reads come from the staging file without asking again.
#[test]
fn a_write_ends_the_descriptor() {
    let env = env();
    serve_cached(&env);
    let content = pattern(HANDOFF_MIN + 1);
    let mut file = clean_file(&env, &content);
    assert_eq!(read(&env, &mut file, 0, 10), content[..10]);
    file.write(&env.context(), None, 0, b"changed").unwrap();
    assert!(slots_all_free(&env));
    assert_eq!(read(&env, &mut file, 0, 10), b"changed\x07\x08\x09");
    assert_eq!(env.cas.calls().open_content, 1);
}

/// The file becomes an overlay file: the descriptor closes, the slot goes
/// back, and reads come from its data file.
#[test]
fn becoming_an_overlay_file_ends_the_descriptor() {
    let env = env();
    serve_cached(&env);
    let content = pattern(HANDOFF_MIN + 1);
    let mut file = clean_file(&env, &content);
    assert_eq!(read(&env, &mut file, 0, 10), content[..10]);
    let data = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    std::fs::write(&data, b"overlay bytes").unwrap();
    file.become_overlay(
        &env.context(),
        &env.overlay,
        data.to_path_buf(),
        core_vfs_reimpl::types::INodeNo::from(7),
    );
    assert!(slots_all_free(&env));
    assert_eq!(read(&env, &mut file, 0, 100), b"overlay bytes");
    assert_eq!(env.cas.calls().open_content, 1);
}

/// A checkout that gives the open file other content closes the old
/// descriptor; the next read asks for one of the new content.
#[test]
fn retire_to_other_content_asks_again() {
    let env = env();
    serve_cached(&env);
    let old = pattern(HANDOFF_MIN + 1);
    let new: Vec<u8> = pattern(HANDOFF_MIN + 2).into_iter().rev().collect();
    let mut file = clean_file(&env, &old);
    assert_eq!(read(&env, &mut file, 0, 10), old[..10]);
    let new_id: FileId = env.cas.insert_file(&new);
    file.retire(new_id, "moved".to_owned(), false, Some(new.len() as u64));
    assert_eq!(read(&env, &mut file, 0, 10), new[..10]);
    let asked: Vec<_> = env
        .cas
        .call_log()
        .into_iter()
        .filter(|record| record.rpc == Rpc::OpenContent)
        .map(|record| record.repo_path.unwrap())
        .collect();
    assert_eq!(asked, ["big", "moved"]);
    assert_eq!(env.cas.calls().read_file, 0);
    release(&env, &mut file);
    assert!(slots_all_free(&env));
}
