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

//! Open handles: two handles on one file are independent (own offsets),
//! truncate and append on a file that was written, writes past the end, and
//! an unlinked file that stays readable and writable through an open handle.
//! Of two handles on one file, closing either leaves the other reading and
//! writing.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn file_handles() {
    harness::run("file_handles", harness::MOUNT, |implementation| {
        let tree = Tree::new()
            .file("data", "0123456789")
            .file("log", "start\n")
            .file("gone", "still here")
            .file("pair", "abcdef");
        let mut subject = Subject::start(implementation, &tree);

        // Independent handles: each has its own offset.
        let mut first = fs::File::open(subject.join("data")).expect("open");
        let mut second = fs::File::open(subject.join("data")).expect("open");
        let mut buffer = [0u8; 4];
        first.read_exact(&mut buffer).expect("read");
        check_eq!(&buffer, b"0123", "the first handle reads from 0");
        second.seek(SeekFrom::Start(6)).expect("seek");
        second.read_exact(&mut buffer).expect("read");
        check_eq!(&buffer, b"6789", "the second handle reads from 6");
        first.read_exact(&mut buffer).expect("read");
        check_eq!(&buffer, b"4567", "the first handle went on from 4");

        // A write through one handle is read through the other.
        let writer = fs::OpenOptions::new()
            .write(true)
            .open(subject.join("data"))
            .expect("open for write");
        writer.write_at(b"AB", 2).expect("write_at");
        let mut seen = Vec::new();
        fs::File::open(subject.join("data"))
            .expect("open")
            .read_to_end(&mut seen)
            .expect("read");
        check_eq!(seen, b"01AB456789", "a write is read through a new handle");

        // Truncate to less, then to more (zeros), then to nothing.
        writer.set_len(4).expect("truncate to 4");
        check_eq!(
            fs::read(subject.join("data")).expect("read"),
            b"01AB",
            "truncate to less"
        );
        writer.set_len(6).expect("extend to 6");
        check_eq!(
            fs::read(subject.join("data")).expect("read"),
            b"01AB\0\0",
            "truncate to more pads with zeros"
        );
        writer.write_at(b"Z", 9).expect("write past the end");
        check_eq!(
            fs::read(subject.join("data")).expect("read"),
            b"01AB\0\0\0\0\0Z",
            "a write past the end fills the gap with zeros"
        );
        writer.set_len(0).expect("truncate to 0");
        check_eq!(
            fs::metadata(subject.join("data")).expect("stat").len(),
            0,
            "truncate to nothing"
        );
        drop(writer);

        // Append: every write goes to the end, whatever the offset.
        let mut appender = fs::OpenOptions::new()
            .append(true)
            .open(subject.join("log"))
            .expect("open for append");
        appender.write_all(b"one\n").expect("append");
        appender.write_all(b"two\n").expect("append");
        let other = fs::OpenOptions::new()
            .append(true)
            .open(subject.join("log"))
            .expect("open for append");
        other.write_at(b"three\n", 0).expect("append at offset 0");
        appender.write_all(b"four\n").expect("append");
        check_eq!(
            fs::read(subject.join("log")).expect("read"),
            b"start\none\ntwo\nthree\nfour\n",
            "appends from two handles"
        );
        drop((appender, other));

        // Two handles on one file, one of them closed: the other still reads
        // and writes, whichever of the two was closed first.
        let open_rw = || {
            fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(subject.join("pair"))
                .expect("open for read and write")
        };
        let read_through = |handle: &fs::File| {
            let mut bytes = vec![0u8; 6];
            handle.read_exact_at(&mut bytes, 0).expect("read_at");
            bytes
        };
        for (close_first, offset, byte, before, after) in [
            (true, 0, b"X", b"abcdef", b"Xbcdef"),
            (false, 1, b"Y", b"Xbcdef", b"XYcdef"),
        ] {
            let (first, second) = (open_rw(), open_rw());
            let (closed, kept) = if close_first {
                drop(first);
                ("the first", second)
            } else {
                drop(second);
                ("the second", first)
            };
            check_eq!(
                read_through(&kept),
                before,
                "a read through the open handle after {closed} was closed"
            );
            kept.write_at(byte, offset).expect("write_at");
            check_eq!(
                read_through(&kept),
                after,
                "a write through the open handle after {closed} was closed, read back"
            );
            check_eq!(
                fs::read(subject.join("pair")).expect("read"),
                after,
                "that write, read through a new handle"
            );
            drop(kept);
        }

        // An open-unlinked file: the name is gone, the handle still works.
        let mut open = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(subject.join("gone"))
            .expect("open");
        fs::remove_file(subject.join("gone")).expect("unlink");
        check_eq!(
            observe::errno(fs::symlink_metadata(subject.join("gone"))),
            Some(libc::ENOENT),
            "the name is gone after unlink"
        );
        let mut kept = Vec::new();
        open.read_to_end(&mut kept).expect("read after unlink");
        check_eq!(
            kept,
            b"still here",
            "an unlinked file reads through its handle"
        );
        open.write_all(b"!").expect("write after unlink");
        let mut again = Vec::new();
        open.seek(SeekFrom::Start(0)).expect("seek");
        open.read_to_end(&mut again).expect("read");
        check_eq!(
            again,
            b"still here!",
            "an unlinked file writes through its handle"
        );
        check_eq!(
            open.metadata().expect("fstat").len(),
            11,
            "fstat of an unlinked file"
        );
        drop(open);

        let snapshot = subject.snapshot_full().expect("snapshot");
        check_eq!(
            snapshot.base_root,
            subject.root_id(&tree),
            "the snapshot's base is the tree the mount serves"
        );
        let changes = snapshot.changes;
        check_eq!(
            changes,
            BTreeMap::from([
                // Truncated to nothing.
                ("data".to_owned(), Change::file("")),
                // Appended to from two handles.
                (
                    "log".to_owned(),
                    Change::file("start\none\ntwo\nthree\nfour\n")
                ),
                // Unlinked while open.
                ("gone".to_owned(), Change::Deleted),
                // Written through the handle left open.
                ("pair".to_owned(), Change::file("XYcdef")),
            ]),
            "the snapshot"
        );
        subject.leaves_unretired_changes("the changes of the snapshot, which no checkout accepted");
    });
}
