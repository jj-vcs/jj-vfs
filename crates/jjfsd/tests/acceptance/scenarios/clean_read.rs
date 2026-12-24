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

//! Clean read: a freshly mounted workspace shows exactly its tree (every
//! path's kind, permission bits, bytes and symlink target), a missing name
//! is ENOENT and a name below a file ENOTDIR, and reading everything leaves
//! nothing to snapshot.
//!
//! The same tree and expectations as the backend-level fixture walk in
//! `read_backends.rs`, seen through a mount instead.

use std::collections::BTreeMap;
use std::fs;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Subject;

const SCRIPT: &[u8] = b"#!/bin/sh\necho hi\n";

/// More than the kernel reads at once (up to 1 MiB, 256 pages), so that some of
/// its reads reach the file system at a non-zero offset.
const LENGTH: usize = 1_200_000;

fn pattern() -> Vec<u8> {
    (0..LENGTH).map(|i| (i % 251) as u8).collect()
}

fn tree() -> Tree {
    Tree::new()
        .file("a.txt", "hello")
        .executable("run.sh", SCRIPT)
        .symlink("link", "a.txt")
        .file("sub/b.bin", pattern())
        .file("sub/deep/c.txt", "deep")
        .symlink("sub/deep/lnk", "../a.txt")
}

#[test]
fn clean_read() {
    harness::run_reading("clean_read", harness::MOUNT, |implementation| {
        let mut subject = Subject::start(implementation, &tree());

        // Recorded from the legacy implementation.
        let expected = BTreeMap::from([
            ("a.txt".to_owned(), Node::file(0o644, "hello")),
            ("link".to_owned(), Node::symlink("a.txt")),
            ("run.sh".to_owned(), Node::file(0o755, SCRIPT)),
            ("sub".to_owned(), Node::dir(0o755)),
            ("sub/b.bin".to_owned(), Node::file(0o644, pattern())),
            ("sub/deep".to_owned(), Node::dir(0o755)),
            ("sub/deep/c.txt".to_owned(), Node::file(0o644, "deep")),
            ("sub/deep/lnk".to_owned(), Node::symlink("../a.txt")),
        ]);
        let seen = observe::walk(subject.path()).expect("walk of the mount");
        check_eq!(seen, expected, "the mount shows the tree");

        check_eq!(
            observe::listing(subject.path()).expect("listing of the root"),
            [".jj", "a.txt", "link", "run.sh", "sub"],
            "the root lists the tree and the marker"
        );
        check_eq!(
            observe::errno(fs::symlink_metadata(subject.join("missing"))),
            Some(libc::ENOENT),
            "a missing name"
        );
        check_eq!(
            observe::errno(fs::symlink_metadata(subject.join("a.txt/x"))),
            Some(libc::ENOTDIR),
            "a name below a file"
        );
        // A symlink resolves in the mount: to the target's bytes, or, when
        // nothing is at the target (`sub/a.txt`), to ENOENT.
        check_eq!(
            fs::read(subject.join("link")).ok(),
            Some(b"hello".to_vec()),
            "reading through a symlink"
        );
        check_eq!(
            observe::errno(fs::read(subject.join("sub/deep/lnk"))),
            Some(libc::ENOENT),
            "reading through a dangling symlink"
        );

        if !harness::takes_changes("a snapshot") {
            return;
        }
        let changes = subject.snapshot().expect("snapshot of a clean mount");
        check!(
            changes.is_empty(),
            "reads alone changed the workspace: {changes:?}"
        );
    });
}
