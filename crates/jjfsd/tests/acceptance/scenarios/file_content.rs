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

//! File content: an empty file, a regular file and reads of byte ranges
//! (inside the file, across its end, at its end and past it), the permission
//! bits of a plain and an executable file, and the error of reading a
//! directory.

use std::fs;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::os::unix::fs::FileExt as _;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Subject;

/// Long enough that a read at 200,000, done first, is past anything the kernel
/// has read yet, so that it reaches the file system at a non-zero offset.
const LENGTH: usize = 300_000;

fn pattern() -> Vec<u8> {
    (0..LENGTH).map(|i| (i % 251) as u8).collect()
}

fn tree() -> Tree {
    Tree::new()
        .file("empty", "")
        .file("hello.txt", "hello world")
        .file("pattern.bin", pattern())
        .executable("tool.sh", "#!/bin/sh\n")
        .file("dir/inner", "x")
}

#[test]
fn file_content() {
    harness::run_reading("file_content", harness::MOUNT, |implementation| {
        let mut subject = Subject::start(implementation, &tree());

        check_eq!(
            observe::node(&subject.join("empty")).expect("empty"),
            Node::file(0o644, ""),
            "an empty file"
        );
        check_eq!(
            observe::node(&subject.join("hello.txt")).expect("hello"),
            Node::file(0o644, "hello world"),
            "a regular file"
        );
        check_eq!(
            observe::node(&subject.join("tool.sh")).expect("tool"),
            Node::file(0o755, "#!/bin/sh\n"),
            "an executable file"
        );
        check_eq!(
            fs::metadata(subject.join("hello.txt")).expect("stat").len(),
            11,
            "the size of a file"
        );
        check_eq!(
            fs::metadata(subject.join("empty")).expect("stat").len(),
            0,
            "the size of an empty file"
        );

        // Byte ranges by offset (pread). The far one comes first: the kernel
        // has none of it yet, and reads ahead only from where a read begins.
        let file = fs::File::open(subject.join("pattern.bin")).expect("open");
        let expected = pattern();
        for (offset, length) in [
            (200_000usize, 100usize),
            (0, 10),
            (5, 100),
            (250, 3),
            (LENGTH - 10, 10),
            (LENGTH - 1, 1),
        ] {
            let mut buffer = vec![0u8; length];
            let read = file.read_at(&mut buffer, offset as u64).expect("read_at");
            check_eq!(read, length, "bytes read at {offset}");
            check_eq!(
                buffer[..],
                expected[offset..offset + length],
                "range {offset}+{length}"
            );
        }

        // A read across the end is short, at the end is empty, past the end
        // is empty too; none is an error.
        let mut buffer = vec![0u8; 50];
        check_eq!(
            file.read_at(&mut buffer, LENGTH as u64 - 20)
                .expect("across the end"),
            20,
            "a read across the end is short"
        );
        check_eq!(
            buffer[..20],
            expected[LENGTH - 20..],
            "the bytes before the end"
        );
        check_eq!(
            file.read_at(&mut buffer, LENGTH as u64)
                .expect("at the end"),
            0,
            "a read at the end"
        );
        check_eq!(
            file.read_at(&mut buffer, LENGTH as u64 + 4000)
                .expect("past the end"),
            0,
            "a read past the end"
        );
        check_eq!(
            observe::errno(file.read_at(&mut buffer, i64::MAX as u64)),
            Some(libc::EINVAL),
            "a read at an offset that is no valid file offset (the kernel refuses it before FUSE \
             sees the call, so every implementation passes)"
        );
        let empty = fs::File::open(subject.join("empty")).expect("open empty");
        check_eq!(
            empty.read_at(&mut buffer, 0).expect("empty"),
            0,
            "a read of an empty file"
        );

        // Sequential reads and seeks.
        let mut file = fs::File::open(subject.join("hello.txt")).expect("open");
        let mut word = [0u8; 5];
        file.seek(SeekFrom::Start(6)).expect("seek");
        file.read_exact(&mut word).expect("read");
        check_eq!(&word, b"world", "a read after a seek from the start");
        file.seek(SeekFrom::End(-5)).expect("seek end");
        let mut rest = Vec::new();
        file.read_to_end(&mut rest).expect("read rest");
        check_eq!(rest, b"world", "a read after a seek from the end");
        check_eq!(
            file.seek(SeekFrom::Start(100)).expect("seek past the end"),
            100,
            "a seek past the end"
        );
        rest.clear();
        file.read_to_end(&mut rest).expect("read past the end");
        check!(
            rest.is_empty(),
            "a read after a seek past the end: {rest:?}"
        );
        check_eq!(
            observe::errno(file.seek(SeekFrom::Current(-1000))),
            Some(libc::EINVAL),
            "a seek before the start (the kernel's llseek refuses it before FUSE sees the call, \
             so every implementation passes)"
        );

        // A directory is not read as a file.
        check_eq!(
            observe::errno(fs::read(subject.join("dir"))),
            Some(libc::EISDIR),
            "reading a directory"
        );

        if !harness::takes_changes("a snapshot") {
            return;
        }
        let changes = subject.snapshot().expect("snapshot");
        check!(
            changes.is_empty(),
            "reads changed the workspace: {changes:?}"
        );
    });
}
