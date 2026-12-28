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

//! The read path of the jjfsd backends against a `FakeCas`, without a mount.

mod read_support;

use std::collections::BTreeMap;
use std::sync::Arc;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend as _;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsErrorKind;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::OpenFlags;
use jjfsd::backends::jj_file::JjFile;
use jjfsd::cas::FileId;
use jjfsd::cas::SymlinkId;
use jjfsd::cas::TreeId;
use jjfsd::cas_grpc::status_to_vfs_error;
use jjfsd::fake_cas::CallRecord;
use jjfsd::fake_cas::FakeCas;
use jjfsd::fake_cas::Rpc;
use read_support::Env;
use read_support::fixture;
use read_support::pattern;
use read_support::read_all;
use read_support::walk;

fn calls(env: &Env, rpc: Rpc) -> Vec<CallRecord> {
    env.cas
        .call_log()
        .into_iter()
        .filter(|record| record.rpc == rpc)
        .collect()
}

fn paths(env: &Env, rpc: Rpc) -> Vec<String> {
    let mut paths: Vec<_> = calls(env, rpc)
        .into_iter()
        .map(|record| {
            assert_eq!(record.workspace.as_ref(), Some(&env.workspace));
            record.repo_path.unwrap()
        })
        .collect();
    paths.sort();
    paths
}

#[test]
fn a_hydrated_fixture_tree_matches_every_path_byte_mode_and_target() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root_id, expected) = fixture(&env.cas);
    let mut root = env.root(root_id);
    let mut found = BTreeMap::new();
    walk(&mut root, &env.context(), "", &mut found);
    assert_eq!(found, expected);

    // Every call names the ORIGIN path of what it reads.
    assert_eq!(paths(&env, Rpc::ReadTree), ["", "sub", "sub/deep"]);
    assert_eq!(
        paths(&env, Rpc::ReadFile),
        ["a.txt", "run.sh", "sub/b.bin", "sub/deep/c.txt",]
    );
    // Only the symlink whose target the tree did not inline is read.
    assert_eq!(paths(&env, Rpc::ReadSymlink), ["sub/deep/lnk"]);
    // Sizes the tree entry lacked came from stat_file.
    assert_eq!(paths(&env, Rpc::StatFile), ["run.sh", "sub/deep/c.txt"]);
}

#[test]
fn getattr_on_an_unhydrated_directory_makes_no_read_tree_call() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root_id, _) = fixture(&env.cas);
    let mut root = env.root(root_id);
    let attr = root.getattr(&env.context()).unwrap();
    assert_eq!(attr.kind, core_vfs_reimpl::types::FileType::Directory);
    assert_eq!(env.cas.calls().read_tree, 0);

    // A subdirectory is not hydrated until it is entered, either.
    root.lookup(&env.context(), "sub".as_ref()).unwrap();
    assert_eq!(env.cas.calls().read_tree, 1);
}

#[test]
fn stat_of_a_file_makes_no_read_file_call() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root_id, _) = fixture(&env.cas);
    let mut root = env.root(root_id);
    let ctx = env.context();
    for name in ["a.txt", "run.sh"] {
        let Some(NewChild::File(mut file)) = root.lookup(&ctx, name.as_ref()).unwrap().new_child
        else {
            panic!("{name} is a file");
        };
        file.getattr(&ctx).unwrap();
        file.getattr(&ctx).unwrap();
    }
    assert_eq!(env.cas.calls().read_file, 0);
    // run.sh's entry had no size: one stat_file, not one per getattr.
    assert_eq!(paths(&env, Rpc::StatFile), ["run.sh"]);
}

/// Window size of a clean file.
const WINDOW: u64 = 4 << 20;

/// A clean file fetches one aligned 4 MiB window per `ReadFile`; the window
/// that reaches the end asks for one byte more.
#[test]
fn a_ten_mib_file_read_in_128_kib_pieces_fetches_each_window_once() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let content = pattern(10 * 1024 * 1024);
    let root_id = env.cas.insert_tree(vec![jjfsd::cas::TreeEntry {
        name: "big".to_owned(),
        kind: jjfsd::cas::TreeEntryKind::File {
            file_id: env.cas.insert_file(&content),
            executable: false,
            size: Some(content.len() as u64),
        },
    }]);
    let mut root = env.root(root_id);
    let ctx = env.context();
    let Some(NewChild::File(mut file)) = root.lookup(&ctx, "big".as_ref()).unwrap().new_child
    else {
        panic!("big is a file");
    };
    assert_eq!(read_all(&mut *file, &ctx, 128 * 1024), content);
    assert_eq!(
        env.cas.read_ranges(),
        [
            (0, Some(WINDOW)),
            (WINDOW, Some(WINDOW)),
            (2 * WINDOW, Some(WINDOW / 2 + 1)),
        ]
    );
    assert_eq!(paths(&env, Rpc::ReadFile), vec!["big"; 3]);
    assert_eq!(env.cas.calls().stat_file, 0);
}

/// A clean file of 2.5 windows. Returns the file and its content.
fn two_and_a_half_windows(env: &Env) -> (JjFile, Vec<u8>) {
    let content = pattern((2 * WINDOW + WINDOW / 2) as usize);
    let file = JjFile::clean(
        env.cas.insert_file(&content),
        "f".to_owned(),
        false,
        Some(content.len() as u64),
    );
    (file, content)
}

/// Sequential reads go through aligned windows: a read inside the window is
/// served from it, a read that spans two windows returns the rest of the
/// first, and the read that continues it fetches the second. A jump fetches
/// exactly its range and keeps the window; the read that continues the jump
/// fetches a window again. A read at or past the end, or into an empty
/// buffer, asks for nothing.
#[test]
fn a_clean_file_reads_through_aligned_windows() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (mut file, content) = two_and_a_half_windows(&env);
    let size = content.len();
    let ctx = env.context();
    let mut read = |offset: usize, len: usize| {
        let mut buffer = vec![0; len];
        let n = file.read(&ctx, None, offset as i64, &mut buffer).unwrap();
        buffer.truncate(n);
        buffer
    };
    let m = WINDOW as usize;
    assert_eq!(read(0, 100), content[..100]);
    assert_eq!(read(500, 100), content[500..600]);
    assert_eq!(
        read(m - 50, 100),
        content[m - 50..m],
        "the rest of window 0"
    );
    assert_eq!(read(m, 50), content[m..m + 50]);
    assert_eq!(read(2 * m - 10, 10), content[2 * m - 10..2 * m]);
    assert_eq!(read(2 * m, 100), content[2 * m..2 * m + 100]);
    assert_eq!(read(size - 10, 100), content[size - 10..]);
    assert_eq!(read(20, 10), content[20..30], "a jump");
    assert_eq!(read(2 * m + 5, 10), content[2 * m + 5..2 * m + 15], "kept");
    assert_eq!(read(20, 10), content[20..30], "a jump again");
    assert_eq!(read(30, 10), content[30..40], "continues the jump");
    assert_eq!(
        env.cas.read_ranges(),
        [
            (0, Some(WINDOW)),
            (WINDOW, Some(WINDOW)),
            (2 * WINDOW, Some(WINDOW / 2 + 1)),
            (20, Some(10)),
            (20, Some(10)),
            (0, Some(WINDOW)),
        ]
    );
    assert_eq!(read(size, 10), b"");
    assert_eq!(read(size + 5000, 10), b"");
    assert_eq!(read(0, 0), b"");
    assert_eq!(
        env.cas.calls().read_file,
        6,
        "a read that needs no byte asked"
    );
}

/// Random reads fetch exactly their ranges, never a window: a window per
/// random 4 KiB read costs far more than the read. A read that continues one
/// of them fetches the window.
#[test]
fn random_reads_fetch_exact_ranges() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let content = pattern(10 << 20);
    let mut file = JjFile::clean(
        env.cas.insert_file(&content),
        "f".to_owned(),
        false,
        Some(content.len() as u64),
    );
    let ctx = env.context();
    let mut buffer = [0; 4096];
    let mib = 1 << 20;
    for offset in [8 * mib, mib, 5 * mib, 5 * mib + 4096, 5 * mib + 8192] {
        assert_eq!(
            file.read(&ctx, None, offset as i64, &mut buffer).unwrap(),
            4096
        );
        assert_eq!(buffer[..], content[offset..offset + 4096], "at {offset}");
    }
    assert_eq!(
        env.cas.read_ranges(),
        [
            (8 << 20, Some(4096)),
            (1 << 20, Some(4096)),
            (5 << 20, Some(4096)),
            (WINDOW, Some(WINDOW)),
        ]
    );
}

/// Any read of a file no larger than a window fetches the whole file once:
/// random reads of a small file are then served from memory.
#[test]
fn random_reads_of_a_small_file_fetch_it_once() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let content = pattern(WINDOW as usize - 100);
    let mut file = JjFile::clean(
        env.cas.insert_file(&content),
        "f".to_owned(),
        false,
        Some(content.len() as u64),
    );
    let ctx = env.context();
    let mut buffer = [0; 4096];
    for offset in [3 << 20, 1 << 20, 2 << 20, 8192] {
        assert_eq!(file.read(&ctx, None, offset, &mut buffer).unwrap(), 4096);
        let offset = offset as usize;
        assert_eq!(buffer[..], content[offset..offset + 4096], "at {offset}");
    }
    assert_eq!(env.cas.read_ranges(), [(0, Some(WINDOW - 100 + 1))]);
}

/// A file whose tree entry carried no size asks `StatFile` once, then reads
/// as any other.
#[test]
fn a_clean_file_of_unknown_size_stats_once_then_reads_ranges() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let content = pattern(300);
    let mut file = JjFile::clean(env.cas.insert_file(&content), "f".to_owned(), false, None);
    let ctx = env.context();
    // An empty buffer needs no byte, and so no size.
    let mut empty = [0; 0];
    assert_eq!(file.read(&ctx, None, 0, &mut empty).unwrap(), 0);
    assert_eq!(env.cas.calls().total(), 0);
    assert_eq!(read_all(&mut file, &ctx, 128), content);
    assert_eq!(env.cas.calls().stat_file, 1);
    assert_eq!(env.cas.read_ranges(), [(0, Some(301))]);
}

/// A reply shorter or longer than asked is `EIO`, for a window and for an
/// exact range that reaches the end: never bytes padded or served past what
/// was asked.
#[test]
fn a_window_reply_of_the_wrong_length_fails() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (mut file, content) = two_and_a_half_windows(&env);
    let ctx = env.context();
    let mut buffer = [0; 100];
    let end = content.len() as i64 - 100;
    for offset in [0, end] {
        env.cas.cap_read_file(Some(50));
        let error = file.read(&ctx, None, offset, &mut buffer).unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "short at {offset}: {error}");
        assert_eq!(error.kind(), VfsErrorKind::DataLoss, "{error}");
        env.cas.cap_read_file(None);
        env.cas.extend_read_file(b"x");
        let error = file.read(&ctx, None, offset, &mut buffer).unwrap_err();
        assert_eq!(error.errno(), libc::EIO, "long at {offset}: {error}");
        assert_eq!(error.kind(), VfsErrorKind::DataLoss, "{error}");
        env.cas.extend_read_file(b"");
    }
    assert_eq!(file.read(&ctx, None, end, &mut buffer).unwrap(), 100);
    assert_eq!(buffer[..], content[end as usize..]);
    assert_eq!(
        env.cas.read_ranges(),
        [
            (0, Some(WINDOW)),
            (0, Some(WINDOW)),
            (end as u64, Some(101)),
            (end as u64, Some(101)),
            (end as u64, Some(101)),
        ]
    );
}

/// The errors the gRPC client gives for the statuses with which jj-daemon
/// fails a fetch of an object behind an existing name, and the kind each
/// keeps: the cause is in the kind and the message, never in the errno.
fn store_errors() -> [(VfsError, VfsErrorKind); 2] {
    [
        (
            status_to_vfs_error(&tonic::Status::not_found("no such object")),
            VfsErrorKind::DataLoss,
        ),
        (
            status_to_vfs_error(&tonic::Status::invalid_argument("bad id")),
            VfsErrorKind::Internal,
        ),
    ]
}

/// A store error on `ReadFile` of a clean file is `EIO` for the reader, for
/// the first read and the ones after it: the name exists, so the read never
/// says `ENOENT` (or `EINVAL`), whatever status jj-daemon failed with.
#[test]
fn a_read_file_error_is_eio_and_keeps_its_cause_in_the_kind() {
    for (error, kind) in store_errors() {
        let env = Env::new(Arc::new(FakeCas::new()));
        let content = pattern(300);
        let mut file = JjFile::clean(
            env.cas.insert_file(&content),
            "f".to_owned(),
            false,
            Some(300),
        );
        let ctx = env.context();
        env.cas.inject_error(Rpc::ReadFile, error.clone());
        let mut buffer = [0; 100];
        for attempt in 0..2 {
            let seen = file.read(&ctx, None, 0, &mut buffer).unwrap_err();
            assert_eq!(seen.errno(), libc::EIO, "attempt {attempt}: {seen}");
            assert_eq!(seen.kind(), kind, "attempt {attempt}: {seen}");
        }
    }
}

/// A file object the store does not have at all (no injected error) is
/// `EIO` with kind `DataLoss`, as from jj-daemon's NOT_FOUND.
#[test]
fn a_file_object_the_store_lacks_is_eio() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let mut file = JjFile::clean(
        FileId::new(b"lost".to_vec()),
        "f".to_owned(),
        false,
        Some(3),
    );
    let mut buffer = [0; 100];
    let seen = file.read(&env.context(), None, 0, &mut buffer).unwrap_err();
    assert_eq!(seen.errno(), libc::EIO, "{seen}");
    assert_eq!(seen.kind(), VfsErrorKind::DataLoss, "{seen}");
}

/// The size of a file whose tree entry has none comes from `StatFile`, at
/// the `getattr` that every lookup makes: a store error there is `EIO`, so
/// the name never looks absent.
#[test]
fn a_stat_file_error_is_eio_for_lookup_and_getattr() {
    for (error, kind) in store_errors() {
        let env = Env::new(Arc::new(FakeCas::new()));
        let (root_id, _) = fixture(&env.cas);
        env.cas.inject_error(Rpc::StatFile, error.clone());
        let mut root = env.root(root_id);
        let ctx = env.context();
        // `run.sh` has no size in its tree entry.
        let found = root.lookup(&ctx, "run.sh".as_ref()).unwrap();
        let Some(NewChild::File(mut child)) = found.new_child else {
            panic!("run.sh is a file");
        };
        let seen = child.getattr(&ctx).unwrap_err();
        assert_eq!(seen.errno(), libc::EIO, "{seen}");
        assert_eq!(seen.kind(), kind, "{seen}");

        let mut file = JjFile::clean(env.cas.insert_file(b"abc"), "g".to_owned(), false, None);
        let seen = file.getattr(&ctx).unwrap_err();
        assert_eq!(seen.errno(), libc::EIO, "{seen}");
        assert_eq!(seen.kind(), kind, "{seen}");
        // The error is not kept.
        env.cas.clear_error(Rpc::StatFile);
        assert_eq!(file.getattr(&ctx).unwrap().size, 3);
    }
}

/// The target of a symlink that the tree did not inline comes from
/// `ReadSymlink`, at the `getattr` that the kernel's lookup and `lstat` make:
/// a store error there is `EIO`.
#[test]
fn a_read_symlink_error_is_eio_for_lookup_and_lstat() {
    use core_vfs_reimpl::backends::SymlinkBackend as _;
    use jjfsd::backends::jj_symlink::JjSymlink;

    for (error, kind) in store_errors() {
        let env = Env::new(Arc::new(FakeCas::new()));
        env.cas.inject_error(Rpc::ReadSymlink, error.clone());
        let ctx = env.context();
        let mut symlink = JjSymlink::clean(env.cas.insert_symlink("a.txt"), "l".to_owned(), None);
        let seen = symlink.getattr(&ctx).unwrap_err();
        assert_eq!(seen.errno(), libc::EIO, "{seen}");
        assert_eq!(seen.kind(), kind, "{seen}");
    }
    // A symlink object the store lacks.
    let env = Env::new(Arc::new(FakeCas::new()));
    let mut symlink = JjSymlink::clean(SymlinkId::new(b"lost".to_vec()), "l".to_owned(), None);
    let seen = symlink.getattr(&env.context()).unwrap_err();
    assert_eq!(seen.errno(), libc::EIO, "{seen}");
    assert_eq!(seen.kind(), VfsErrorKind::DataLoss, "{seen}");
}

/// A directory whose tree jj-daemon fails to send: its listing and the
/// lookup of a child are `EIO`, never `ENOENT`, which the kernel would keep
/// as a negative entry for a name that exists.
#[test]
fn a_read_tree_error_is_eio_for_opendir_readdir_and_lookup() {
    for (error, kind) in store_errors() {
        let env = Env::new(Arc::new(FakeCas::new()));
        let (root_id, _) = fixture(&env.cas);
        env.cas.inject_error(Rpc::ReadTree, error.clone());
        let ctx = env.context();

        let mut root = env.root(root_id.clone());
        let seen = root
            .opendir(&ctx, OpenFlags::new(libc::O_RDONLY))
            .map(|_| ())
            .unwrap_err();
        assert_eq!(seen.errno(), libc::EIO, "opendir: {seen}");
        assert_eq!(seen.kind(), kind, "opendir: {seen}");
        let seen = root
            .readdir(&ctx, FileHandle::new(0), 0, &mut |_, _, _, _| false)
            .unwrap_err();
        assert_eq!(seen.errno(), libc::EIO, "readdir: {seen}");

        let mut root = env.root(root_id);
        let seen = root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
        assert_eq!(seen.errno(), libc::EIO, "lookup: {seen}");
        assert_eq!(seen.kind(), kind, "lookup: {seen}");
    }
    // A tree object the store lacks.
    let env = Env::new(Arc::new(FakeCas::new()));
    let mut root = env.root(TreeId::new(b"lost".to_vec()));
    let seen = root.lookup(&env.context(), "a.txt".as_ref()).err().unwrap();
    assert_eq!(seen.errno(), libc::EIO, "{seen}");
    assert_eq!(seen.kind(), VfsErrorKind::DataLoss, "{seen}");
}

/// jj-daemon down (UNAVAILABLE) or slow (DEADLINE_EXCEEDED) is transient: the
/// directory reads its tree again, at most once a second, instead of failing
/// for ever, so the mount recovers when jj-daemon is back. Within that second
/// the failure is returned without a call, so a slow jj-daemon does not cost
/// a full call deadline on every access.
#[test]
fn a_read_tree_error_from_an_unavailable_daemon_is_retried_after_a_pause() {
    for error in [
        VfsError::unavailable("daemon is down"),
        VfsError::new(VfsErrorKind::DeadlineExceeded, "daemon is slow").with_errno(libc::EIO),
    ] {
        let env = Env::new(Arc::new(FakeCas::new()));
        let (root_id, _) = fixture(&env.cas);
        env.cas.inject_error(Rpc::ReadTree, error.clone());
        let mut root = env.root(root_id);
        let ctx = env.context();
        let first = root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
        assert_eq!(first.errno(), libc::EIO);
        assert_eq!(first.kind(), error.kind());
        // A stat after the failure needs no tree, and makes no call.
        root.getattr(&ctx).unwrap();
        // Right away: the same failure, without a call.
        let second = root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
        assert_eq!(second.errno(), libc::EIO);
        assert_eq!(env.cas.calls().read_tree, 1, "not retried at once");
        // A second later: retried.
        std::thread::sleep(RETRY_PAUSE);
        let third = root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
        assert_eq!(third.errno(), libc::EIO);
        assert_eq!(env.cas.calls().read_tree, 2, "retried");

        env.cas.clear_error(Rpc::ReadTree);
        std::thread::sleep(RETRY_PAUSE);
        root.lookup(&ctx, "a.txt".as_ref()).unwrap();
        assert_eq!(env.cas.calls().read_tree, 3);
        root.lookup(&ctx, "run.sh".as_ref()).unwrap();
        assert_eq!(env.cas.calls().read_tree, 3, "hydrated once it worked");
    }
}

/// A slow jj-daemon: each ReadTree takes longer than the retry pause, then
/// fails with DEADLINE_EXCEEDED. The pause counts from when the failure
/// came back, not from when the call started, so an access right after the
/// failed one gets the cached failure without waiting on jj-daemon again.
#[test]
fn a_slow_failed_read_tree_is_not_retried_right_after_it_failed() {
    let cas = Arc::new(FakeCas::new());
    let env = Env::with_client(
        cas.clone(),
        Arc::new(read_support::PagingCas {
            inner: cas,
            page_size: 0,
            read_tree_delay: RETRY_PAUSE,
        }),
        None,
    );
    let (root_id, _) = fixture(&env.cas);
    env.cas.inject_error(
        Rpc::ReadTree,
        VfsError::new(VfsErrorKind::DeadlineExceeded, "slow").with_errno(libc::EIO),
    );
    let mut root = env.root(root_id);
    let ctx = env.context();
    root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
    assert_eq!(env.cas.calls().read_tree, 1);
    let started = std::time::Instant::now();
    let again = root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
    assert_eq!(again.kind(), VfsErrorKind::DeadlineExceeded);
    assert_eq!(env.cas.calls().read_tree, 1, "not retried right away");
    assert!(started.elapsed() < std::time::Duration::from_millis(500));
}

/// Longer than jjfsd's pause between retries of a failed tree read.
const RETRY_PAUSE: std::time::Duration = std::time::Duration::from_millis(1100);

/// A failure that is not transient, such as a corrupt object reported as
/// INTERNAL, is cached: retrying would fail the same way.
#[test]
fn a_read_tree_internal_error_is_cached() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root_id, _) = fixture(&env.cas);
    env.cas.inject_error(
        Rpc::ReadTree,
        VfsError::internal("corrupt tree").with_errno(libc::EIO),
    );
    let mut root = env.root(root_id);
    let ctx = env.context();
    assert_eq!(
        root.lookup(&ctx, "a.txt".as_ref()).err().unwrap().errno(),
        libc::EIO
    );
    env.cas.clear_error(Rpc::ReadTree);
    std::thread::sleep(RETRY_PAUSE);
    assert_eq!(
        root.lookup(&ctx, "a.txt".as_ref()).err().unwrap().errno(),
        libc::EIO
    );
    assert_eq!(env.cas.calls().read_tree, 1, "the failure is cached");
}

/// Any other failure (here, a tree jj-daemon does not have) is cached: the
/// same call would fail the same way.
#[test]
fn a_read_tree_error_that_is_not_transient_is_cached() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root_id, _) = fixture(&env.cas);
    env.cas.inject_error(
        Rpc::ReadTree,
        status_to_vfs_error(&tonic::Status::not_found("no tree")),
    );
    let mut root = env.root(root_id);
    let ctx = env.context();
    let first = root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
    assert_eq!(first.kind(), VfsErrorKind::DataLoss);

    env.cas.clear_error(Rpc::ReadTree);
    let second = root.lookup(&ctx, "a.txt".as_ref()).err().unwrap();
    assert_eq!(second.kind(), VfsErrorKind::DataLoss);
    assert_eq!(env.cas.calls().read_tree, 1, "the failure is cached");
}

#[test]
fn a_file_and_a_symlink_work_without_a_directory() {
    use core_vfs_reimpl::backends::SymlinkBackend as _;
    use jjfsd::backends::jj_symlink::JjSymlink;

    let env = Env::new(Arc::new(FakeCas::new()));
    let ctx = env.context();
    let content = pattern(300_000);
    let mut file = JjFile::clean(env.cas.insert_file(&content), "x/y".to_owned(), true, None);
    let attr = file.getattr(&ctx).unwrap();
    assert_eq!((attr.size, attr.perm), (300_000, 0o755));
    assert_eq!(env.cas.calls().read_file, 0);
    assert_eq!(read_all(&mut file, &ctx, 4096), content);
    // One window: the file is smaller than 4 MiB.
    assert_eq!(env.cas.calls().read_file, 1);
    // A read past the end is empty, not an error.
    let mut buffer = [0; 8];
    assert_eq!(file.read(&ctx, None, 400_000, &mut buffer).unwrap(), 0);
    assert!(file.read(&ctx, None, -1, &mut buffer).is_err());

    let mut link = JjSymlink::clean(env.cas.insert_symlink("../t"), "l".to_owned(), None);
    let attr = link.getattr(&ctx).unwrap();
    assert_eq!(attr.size, 4);
    assert_eq!(link.readlink().unwrap(), "../t");
    assert_eq!(paths(&env, Rpc::ReadSymlink), ["l"]);
}

#[test]
fn a_tree_larger_than_one_page_hydrates_through_every_page() {
    let cas = Arc::new(FakeCas::new());
    let env = Env::with_client(
        cas.clone(),
        Arc::new(read_support::PagingCas {
            inner: cas,
            page_size: 2,
            read_tree_delay: std::time::Duration::ZERO,
        }),
        None,
    );
    let (root_id, expected) = fixture(&env.cas);
    let mut root = env.root(root_id);
    let mut found = BTreeMap::new();
    walk(&mut root, &env.context(), "", &mut found);
    assert_eq!(found, expected);
    // The root has four entries: two pages of two. "sub" has two, "deep" two.
    let root_pages = calls(&env, Rpc::ReadTree)
        .iter()
        .filter(|record| record.repo_path.as_deref() == Some(""))
        .count();
    assert_eq!(root_pages, 2);
    assert_eq!(env.cas.calls().read_tree, 2 + 1 + 1);
}
