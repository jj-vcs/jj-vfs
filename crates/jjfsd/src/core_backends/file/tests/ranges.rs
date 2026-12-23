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
//! What reads ask jj-daemon for. The same cases as for the backends of the
//! default jjfsd.

use super::*;
use crate::cas_grpc::status_to_vfs_error;

const W: usize = WINDOW;

/// What jj-daemon says when it cannot get an object, and the kind that is left
/// of it. The errno is always `EIO`.
fn store_errors() -> [(VfsError, VfsErrorKind); 2] {
    let not_found = tonic::Status::not_found("no such object");
    let invalid = tonic::Status::invalid_argument("bad id");
    [
        (status_to_vfs_error(&not_found), VfsErrorKind::DataLoss),
        (status_to_vfs_error(&invalid), VfsErrorKind::Internal),
    ]
}

fn assert_reads(file: &Open, content: &[u8], offset: usize, len: usize) {
    let expected = &content[offset..content.len().min(offset + len)];
    assert!(file.read(offset, len).unwrap() == expected, "at {offset}");
}

/// The window that reaches the end asks for one byte more.
#[test]
fn a_file_read_from_the_start_fetches_each_window_once() {
    let content = pattern(2 * W + W / 2);
    let file = Open::new(&content);
    for offset in (0..content.len()).step_by(128 << 10) {
        assert_reads(&file, &content, offset, 128 << 10);
    }
    let w = W as u64;
    assert_eq!(
        file.f.daemon.fake.read_ranges(),
        [(0, Some(w)), (w, Some(w)), (2 * w, Some(w / 2 + 1))]
    );
    assert_eq!(file.f.daemon.fake.calls().stat_file, 0);
}

/// A jump fetches its own range and keeps the window. The read that goes on
/// from there fetches a window again.
#[test]
fn a_jump_leaves_the_window_and_the_read_after_it_fetches_one() {
    let content = pattern(2 * W + W / 2);
    let file = Open::new(&content);
    let size = content.len();
    for (offset, len) in [
        (0, 100),
        (500, 100),
        (W - 50, 50),
        (W, 50),
        (2 * W - 10, 10),
        (2 * W, 100),
        (size - 10, 100),
        // A jump, back into the window, the jump again, and on from it.
        (20, 10),
        (2 * W + 5, 10),
        (20, 10),
        (30, 10),
    ] {
        assert_reads(&file, &content, offset, len);
    }
    let w = W as u64;
    let expected = [
        (0, Some(w)),
        (w, Some(w)),
        (2 * w, Some(w / 2 + 1)),
        (20, Some(10)),
        (20, Some(10)),
        (0, Some(w)),
    ];
    assert_eq!(file.f.daemon.fake.read_ranges(), expected);
    for (offset, len) in [(size, 10), (size + 5000, 10), (0, 0)] {
        assert_eq!(file.read(offset, len).unwrap(), b"");
    }
    assert_eq!(file.calls().1, 6);
}

/// A window for each would cost far more than the read.
#[test]
fn random_reads_of_a_large_file_fetch_what_they_need() {
    let content = pattern(10 << 20);
    let file = Open::new(&content);
    let mib = 1 << 20;
    for offset in [8 * mib, mib, 5 * mib, 5 * mib + 4096, 5 * mib + 8192] {
        assert_reads(&file, &content, offset, 4096);
    }
    let w = W as u64;
    let expected = [
        (8 << 20, Some(4096)),
        (1 << 20, Some(4096)),
        (5 << 20, Some(4096)),
        (w, Some(w)),
    ];
    assert_eq!(file.f.daemon.fake.read_ranges(), expected);
}

#[test]
fn a_read_of_no_byte_asks_for_nothing() {
    let f = Arc::new(fixture());
    let content = pattern(300);
    let file = Open::again(&f, f.add_file(f.tree_file("f", &content, false)));
    assert_eq!(file.read(0, 0).unwrap(), b"");
    assert_eq!(f.daemon.fake.calls().total(), 0);
    for offset in (0..300).step_by(128) {
        assert_reads(&file, &content, offset, 128);
    }
    assert_eq!(f.daemon.fake.calls().stat_file, 1);
    assert_eq!(f.daemon.fake.read_ranges(), [(0, Some(301))]);
}

/// For a window, and for a range that reaches the end.
#[test]
fn a_range_of_the_wrong_length_is_never_served() {
    let content = pattern(2 * W + W / 2);
    let file = Open::new(&content);
    let fake = &file.f.daemon.fake;
    let end = content.len() - 100;
    for offset in [0, end] {
        for longer in [false, true] {
            if longer {
                fake.extend_read_file(b"x");
            } else {
                fake.cap_read_file(Some(50));
            }
            let error = file.read(offset, 100).unwrap_err();
            let seen = (error.errno(), error.kind());
            assert_eq!(seen, (libc::EIO, VfsErrorKind::DataLoss), "{offset}");
            fake.cap_read_file(None);
            fake.extend_read_file(b"");
        }
    }
    assert_reads(&file, &content, end, 100);
    let (w, end) = (W as u64, end as u64);
    let expected = [
        (0, Some(w)),
        (0, Some(w)),
        (end, Some(101)),
        (end, Some(101)),
        (end, Some(101)),
    ];
    assert_eq!(fake.read_ranges(), expected);
}

#[test]
fn a_read_that_the_store_refuses_is_eio_each_time() {
    for (error, kind) in store_errors() {
        let file = Open::new(&pattern(300));
        file.f.daemon.fake.inject_error(Rpc::ReadFile, error);
        for _ in 0..2 {
            let seen = file.read(0, 100).unwrap_err();
            assert_eq!((seen.errno(), seen.kind()), (libc::EIO, kind));
        }
    }
}

/// The name is there, so a lookup never says `ENOENT`.
#[test]
fn a_size_or_a_target_that_the_store_refuses_is_eio() {
    for (error, kind) in store_errors() {
        let f = Arc::new(fixture());
        let file = f.add_file(f.tree_file("f", b"abc", false));
        let link = f.add_symlink(TreeSymlink {
            symlink_id: f.daemon.fake.insert_symlink("f"),
            origin_path: "l".to_owned(),
            target: None,
        });
        f.daemon.fake.inject_error(Rpc::StatFile, error.clone());
        f.daemon.fake.inject_error(Rpc::ReadSymlink, error);
        let (ws, op) = (&f.workspace, &f.op);
        let look = |name: &str| ws.lookup(op, InodeId::ROOT, name.as_ref());
        for result in [
            look("f").wait().map(drop),
            ws.getattr(op, file).wait().map(drop),
            look("l").wait().map(drop),
            ws.getattr(op, link).wait().map(drop),
        ] {
            let seen = result.unwrap_err();
            assert_eq!((seen.errno(), seen.kind()), (libc::EIO, kind));
        }
    }
}
