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

//! Large files: a file of more than one fake read chunk (1,000 bytes) and one
//! of more than two protocol chunks (`jjfsd_proto::MAX_CHUNK_BYTES`, 1 MiB),
//! both tracked and served from the store, and both written through the
//! mount, read back byte for byte, and reported by a snapshot with the bytes
//! jj-daemon received; the big one is uploaded in several chunks, none over
//! the limit.

use std::fs;

use jjfsd_proto::MAX_CHUNK_BYTES;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Change;
use crate::subject::Subject;

/// 5,000 bytes: several chunks of the fake's 1,000-byte reads.
fn medium() -> Vec<u8> {
    (0..5_000).map(|i| (i % 251) as u8).collect()
}

/// Two protocol chunks and an odd remainder (12,345 bytes): an upload of it
/// needs three chunks at least, the last one partial.
fn big() -> Vec<u8> {
    (0..2 * MAX_CHUNK_BYTES + 12_345)
        .map(|i| ((i * 7 + i / 251) % 256) as u8)
        .collect()
}

#[test]
fn large_file() {
    harness::run_reading("large_file", harness::MOUNT, |implementation| {
        let tree = Tree::new()
            .file("tracked-medium", medium())
            .file("tracked-big", big());
        let mut subject = Subject::start(implementation, &tree);

        // Tracked: read across many chunks.
        check!(
            fs::read(subject.join("tracked-medium")).ok().as_deref() == Some(&medium()[..]),
            "a tracked file of several chunks"
        );
        check!(
            fs::read(subject.join("tracked-big")).ok().as_deref() == Some(&big()[..]),
            "a tracked file of several protocol chunks"
        );
        check_eq!(
            fs::metadata(subject.join("tracked-big"))
                .map(|m| m.len())
                .ok(),
            Some(big().len() as u64),
            "the size of the big tracked file"
        );

        if !harness::takes_changes("files written through the mount, and their snapshot") {
            return;
        }
        // Written through the mount, then read back.
        fs::write(subject.join("new-medium"), medium()).expect("write medium");
        fs::write(subject.join("new-big"), big()).expect("write big");
        check!(
            fs::read(subject.join("new-medium")).ok().as_deref() == Some(&medium()[..]),
            "a written file of several chunks, read back"
        );
        check!(
            fs::read(subject.join("new-big")).ok().as_deref() == Some(&big()[..]),
            "a written file of several protocol chunks, read back"
        );

        // The snapshot carries exactly what was written.
        let snapshot = subject.snapshot_full().expect("snapshot");
        check_eq!(
            snapshot.base_root,
            subject.root_id(&tree),
            "the snapshot's base is the tree the mount serves"
        );
        let changes = snapshot.changes;
        check_eq!(
            changes.keys().cloned().collect::<Vec<_>>(),
            ["new-big", "new-medium"],
            "the changed paths"
        );
        check!(
            changes.get("new-medium") == Some(&Change::file(medium())),
            "the snapshot of the file of several chunks"
        );
        check!(
            changes.get("new-big") == Some(&Change::file(big())),
            "the snapshot of the file of several protocol chunks"
        );
        // The upload of the big file, by the sizes of its data messages.
        let uploads = subject.fake().write_chunks.lock().unwrap().clone();
        let big_upload = uploads
            .iter()
            .find(|sizes| sizes.iter().sum::<usize>() == big().len())
            .unwrap_or_else(|| {
                harness::red(format_args!(
                    "no upload of the big file's size among {uploads:?}"
                ))
            });
        check!(
            big_upload.len() > 1
                && big_upload
                    .iter()
                    .all(|size| (1..=MAX_CHUNK_BYTES).contains(size)),
            "the big file is uploaded in several chunks of at most {MAX_CHUNK_BYTES} bytes: \
             {big_upload:?}"
        );
        subject.leaves_unretired_changes("the large write, which no checkout accepted");
    });
}
