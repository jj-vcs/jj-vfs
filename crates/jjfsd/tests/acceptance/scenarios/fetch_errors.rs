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

//! A name that exists never fails with `ENOENT`, whatever status jj-daemon
//! fails the fetch of its object with (jjfsd.proto, the error table).
//!
//! Contract, for every implementation: for each of `NOT_FOUND`,
//! `INVALID_ARGUMENT`, `UNAVAILABLE`, `DEADLINE_EXCEEDED` (answered at once,
//! so the call ends well inside its deadline) and `INTERNAL`, a file read
//! (buffered, and with `O_DIRECT`, which bypasses the page cache and so sees
//! the file system's own errno), a directory listing and the lookup of a
//! name below that directory, and the `lstat` of a symlink whose target the
//! tree did not inline, all fail with `EIO`. A name that is really absent
//! still fails with `ENOENT`, even while every fetch fails: jjfsd decides
//! that from the parent's tree alone. Once the fetches work again, what
//! failed shows as it is. Failed reads are no changes.
//!
//! Each status gets its own file, directory and symlink, never read before,
//! so no answer comes from a cache; the root is loaded first by looking up
//! one name, without a listing, so that no symlink target is read early.

use std::fs;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use tonic::Code;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Subject;

/// Far above jjfsd's 10 s call deadline: a call that does not end by then
/// hangs.
const BOUND: Duration = Duration::from_secs(30);

const STATUSES: [Code; 5] = [
    Code::NotFound,
    Code::InvalidArgument,
    Code::Unavailable,
    Code::DeadlineExceeded,
    Code::Internal,
];

fn tree() -> Tree {
    let mut tree = Tree::new().file("anchor", "anchor").file("ok/y", "y");
    for index in 0..STATUSES.len() {
        tree = tree
            .file(&format!("f{index}"), format!("file {index}"))
            .file(&format!("d{index}/x"), format!("below {index}"))
            .symlink(&format!("l{index}"), &format!("f{index}"));
    }
    tree
}

/// Waits until `path` is `expected`: an implementation may hold a failure for a
/// while.
fn comes_back(path: &Path, expected: Node) {
    let deadline = Instant::now() + BOUND;
    loop {
        match observe::node(path) {
            Ok(seen) => {
                check_eq!(seen, expected, "{path:?} after the fault");
                return;
            }
            Err(error) => check!(
                Instant::now() < deadline,
                "{path:?} still fails {BOUND:?} after the fault: {error}"
            ),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn fetch_errors() {
    harness::run_reading("fetch_errors", harness::MOUNT, |implementation| {
        let tree = tree();
        let mut subject = Subject::start(implementation, &tree);
        check_eq!(
            fs::read(subject.join("anchor")).ok(),
            Some(b"anchor".to_vec()),
            "a file read before any failure"
        );

        for (index, code) in STATUSES.into_iter().enumerate() {
            let fake = subject.fake();

            *fake.read_file_status.lock().unwrap() = Some(code);
            let path = subject.join(&format!("f{index}"));
            let read = observe::within(BOUND, "a file read that fails", move || {
                observe::errno(fs::read(&path))
            });
            check_eq!(read, Some(libc::EIO), "reading a file, {code:?}");
            let path = subject.join(&format!("f{index}"));
            let direct = observe::within(BOUND, "a direct file read that fails", move || {
                observe::errno(observe::read_direct(&path))
            });
            check_eq!(
                direct,
                Some(libc::EIO),
                "reading a file with O_DIRECT, {code:?}"
            );
            *fake.read_file_status.lock().unwrap() = None;

            *fake.read_tree_status.lock().unwrap() = Some(code);
            let path = subject.join(&format!("d{index}"));
            let listing = observe::within(BOUND, "a listing that fails", move || {
                observe::errno(observe::listing(&path))
            });
            check_eq!(listing, Some(libc::EIO), "listing a directory, {code:?}");
            let path = subject.join(&format!("d{index}/x"));
            let below = observe::within(BOUND, "a lookup that fails", move || {
                observe::errno(fs::metadata(&path))
            });
            check_eq!(
                below,
                Some(libc::EIO),
                "a name below that directory, {code:?}"
            );
            *fake.read_tree_status.lock().unwrap() = None;

            *fake.read_symlink_status.lock().unwrap() = Some(code);
            let path = subject.join(&format!("l{index}"));
            let lstat = observe::within(BOUND, "an lstat that fails", move || {
                observe::errno(fs::symlink_metadata(&path))
            });
            check_eq!(lstat, Some(libc::EIO), "lstat of a symlink, {code:?}");
            *fake.read_symlink_status.lock().unwrap() = None;
        }

        // Once jj-daemon answers again, so does the mount.
        for (index, code) in STATUSES.into_iter().enumerate() {
            let [file, dir, link] = ["f", "d", "l"].map(|kind| format!("{kind}{index}"));
            comes_back(
                &subject.join(&file),
                Node::file(0o644, format!("file {index}")),
            );
            comes_back(&subject.join(&link), Node::symlink(&file));
            // Legacy characterization: it keeps the failure of a listing that
            // is not transient (docs/vfs-contracts.md).
            if implementation == Implementation::Legacy
                && !matches!(code, Code::Unavailable | Code::DeadlineExceeded)
            {
                check_eq!(
                    observe::errno(observe::listing(&subject.join(&dir))),
                    Some(libc::EIO),
                    "{dir} after the fault (legacy), {code:?}"
                );
                continue;
            }
            let below = Node::file(0o644, format!("below {index}"));
            comes_back(&subject.join(&dir).join("x"), below);
            check_eq!(
                observe::listing(&subject.join(&dir)).ok(),
                Some(vec!["x".to_owned()]),
                "{dir} after the fault"
            );
        }

        // A name that is really absent: ENOENT, even while every fetch
        // fails, and below a directory that lists.
        let fake = subject.fake();
        *fake.read_file_status.lock().unwrap() = Some(Code::NotFound);
        *fake.read_tree_status.lock().unwrap() = Some(Code::NotFound);
        *fake.read_symlink_status.lock().unwrap() = Some(Code::NotFound);
        check_eq!(
            observe::errno(fs::metadata(subject.join("absent"))),
            Some(libc::ENOENT),
            "an absent name while every fetch fails"
        );
        *fake.read_file_status.lock().unwrap() = None;
        *fake.read_tree_status.lock().unwrap() = None;
        *fake.read_symlink_status.lock().unwrap() = None;
        check_eq!(
            observe::listing(&subject.join("ok")).ok(),
            Some(vec!["y".to_owned()]),
            "a directory that lists"
        );
        check_eq!(
            observe::errno(fs::metadata(subject.join("ok/absent"))),
            Some(libc::ENOENT),
            "an absent name below it"
        );

        if !harness::takes_changes("a snapshot") {
            return;
        }
        check!(
            subject.snapshot().expect("snapshot").is_empty(),
            "failed reads are no changes"
        );
    });
}
