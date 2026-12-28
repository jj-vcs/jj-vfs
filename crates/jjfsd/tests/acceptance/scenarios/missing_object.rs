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
//! A tracked object the store does not have: reading its content, or
//! listing a directory whose tree is missing, fails and is reported, not
//! hidden; everything else still reads. A name that exists never fails with
//! `ENOENT` (jjfsd.proto, the error table): jjfsd decides `ENOENT` only from
//! the parent's tree, and the kernel would keep it as a negative entry, so
//! the name would look absent to programs. Every failure to fetch the
//! object behind it is `EIO`, whatever status jj-daemon gave, so a missing
//! file object and a missing tree object both fail with `EIO`: the file's
//! read, buffered or with `O_DIRECT` (which bypasses the page cache, so it
//! sees jjfsd's own errno), the directory's listing, and the lookup of a
//! name below it. The fake answers `NOT_FOUND` to `ReadFile` for the file
//! (it has no content socket, so `open_content` falls back to `ReadFile`)
//! and to `ReadTree` for the directory.
//!
//! Recorded from legacy: a missing file object fails the read of that file
//! only (its size and mode still show, they come from the tree), and a read
//! after the object is back works. Legacy characterization only: a failed
//! listing is kept, the directory stays failed after the tree is back,
//! because legacy caches a failure that is not transient. A checkout ends that,
//! also one to the tree that is served already.

use std::fs;
use std::time::Duration;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Subject;

/// Longer than the 1 s pause legacy keeps between retries of a failed content
/// or tree read, so that a retry would have happened.
const PAUSE: Duration = Duration::from_millis(1300);
const BOUND: Duration = Duration::from_secs(30);

#[test]
fn missing_object() {
    harness::run_reading("missing_object", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        // A file whose content the store lost.
        let hidden = subject.hide_file(b"lib");
        let path = subject.join("src/lib.rs");
        let read = observe::within(BOUND, "reading a missing object", move || {
            observe::errno(fs::read(&path))
        });
        check_eq!(read, Some(libc::EIO), "missing file object");
        let path = subject.join("src/lib.rs");
        let direct = observe::within(BOUND, "reading a missing object directly", move || {
            observe::errno(observe::read_direct(&path))
        });
        check_eq!(
            direct,
            Some(libc::EIO),
            "missing file object, read with O_DIRECT"
        );
        check_eq!(
            fs::metadata(subject.join("src/lib.rs"))
                .map(|m| m.len())
                .ok(),
            Some(3),
            "the size still shows: it comes from the tree"
        );
        // The failure is local: siblings and other directories read.
        check_eq!(
            fs::read(subject.join("src/main.rs")).ok(),
            Some(b"main".to_vec()),
            "a sibling of the failed file"
        );
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"alpha".to_vec()),
            "another directory"
        );
        check_eq!(
            observe::listing(&subject.join("src")).unwrap(),
            ["deep", "lib.rs", "local.env", "main.rs"],
            "the listing still names the file"
        );
        // Again: the same failure, not a different one.
        let again = observe::errno(fs::read(subject.join("src/lib.rs")));
        check_eq!(
            again,
            read,
            "the second read of the file with no object fails as the first"
        );
        // The object is back: the read works once the pause is over. Before
        // that, an implementation may repeat the failure it remembers.
        subject.reveal(hidden);
        std::thread::sleep(PAUSE);
        check_eq!(
            fs::read(subject.join("src/lib.rs")).ok(),
            Some(b"lib".to_vec()),
            "the read after the object came back"
        );

        // A directory whose tree the store lost.
        let deep = tree.subtree("src/deep");
        let hidden = subject.hide_tree(&deep);
        let path = subject.join("src/deep");
        let listing = observe::within(BOUND, "listing a missing tree", move || {
            observe::errno(observe::listing(&path))
        });
        check_eq!(listing, Some(libc::EIO), "listing a directory with no tree");
        check_eq!(
            observe::errno(fs::read(subject.join("src/deep/x"))),
            Some(libc::EIO),
            "a file below the directory with no tree"
        );
        check_eq!(
            observe::listing(&subject.join("src")).unwrap(),
            ["deep", "lib.rs", "local.env", "main.rs"],
            "the parent still lists the directory"
        );
        check_eq!(
            fs::read(subject.join("src/main.rs")).ok(),
            Some(b"main".to_vec()),
            "a file next to the directory with no tree"
        );

        subject.reveal(hidden);
        // Legacy characterization (its negative cache): a not-found tree is
        // not retried and stays failed after it is back. The protocol does
        // not require this, so another implementation skips the check.
        if implementation == Implementation::Legacy {
            std::thread::sleep(PAUSE);
            check_eq!(
                observe::errno(observe::listing(&subject.join("src/deep"))),
                Some(libc::EIO),
                "a not-found tree stays failed after it is back"
            );
        }
        // `Tree::load` puts every tree back, so the lost one is there again
        // from here on in any case.
        // For a jjfsd that only reads such a checkout changes nothing, so it
        // may repeat the failure for the pause.
        if harness::takes_changes("a checkout, which forgets a failure at once") {
            subject
                .checkout_strict(&tree)
                .expect("a checkout to the same tree");
        } else {
            std::thread::sleep(PAUSE);
        }
        check_eq!(
            observe::listing(&subject.join("src/deep")).ok(),
            Some(vec!["x".to_owned()]),
            "the listing after a checkout to the same tree, or the pause"
        );
        check!(
            fs::read(subject.join("src/deep/x")).is_ok(),
            "a file below it after the checkout"
        );
        check!(
            subject.snapshot().expect("snapshot").is_empty(),
            "failed reads are no changes"
        );
    });
}
