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

//! A strict checkout while a program holds a clean file open for writing.
//!
//! Expected: the checkout is refused with DIRTY, as for an unsnapshotted
//! change, and changes nothing, when a file it would give other content still
//! has a handle open for writing. A write through that handle then lands on
//! the version it was opened on, and the next snapshot carries it on the old
//! base. A handle open on a file the checkout leaves alone does not stop it.
//!
//! Without that rule the checkout replaces the file under the open handle, and
//! the program's later writes land on the new tree's version of the file.

use std::collections::BTreeMap;
use std::fs;
use std::fs::OpenOptions;
use std::os::unix::fs::FileExt as _;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Change;
use crate::subject::DIRTY;
use crate::subject::Subject;

#[test]
fn open_write_handle_checkout() {
    harness::run(
        "open_write_handle_checkout",
        harness::MOUNT,
        |implementation| {
            let tree = workspace_tree();
            let other = tree.clone().file("a.txt", "other alpha");

            // A handle open for writing on a file the checkout changes.
            let mut subject = Subject::start(implementation, &tree);
            let writer = OpenOptions::new()
                .write(true)
                .open(subject.join("a.txt"))
                .expect("open a.txt for writing");
            let result = subject.checkout_strict(&other);
            writer
                .write_all_at(b"EDIT", 0)
                .expect("write through the open handle");
            drop(writer);
            let seen = fs::read(subject.join("a.txt")).ok();
            // Whether the checkout refused or not, the write is unsnapshotted.
            subject.leaves_unretired_changes("the write through the open handle");
            harness::expect_red_for(
                &[Implementation::Legacy],
                "a strict checkout refuses only unsnapshotted changes, not a clean file that is \
                 still open for writing, so it replaces the file under the handle",
                "not refused while a.txt was open for writing",
                || {
                    let refused = match &result {
                        Ok(()) => harness::red(format_args!(
                            "the strict checkout was not refused while a.txt was open for \
                             writing; the write through that handle then shows as {:?}",
                            seen.as_deref().map(String::from_utf8_lossy)
                        )),
                        Err(refused) => refused,
                    };
                    check_eq!(
                        refused.code,
                        DIRTY,
                        "the refusal's code: {}",
                        refused.message
                    );
                    check_eq!(
                        seen,
                        Some(b"EDITa".to_vec()),
                        "the write lands on the version the handle was opened on"
                    );
                    let next = subject.snapshot_full().expect("snapshot");
                    check_eq!(
                        next.base_root,
                        subject.root_id(&tree),
                        "the root did not move"
                    );
                    check_eq!(
                        next.changes,
                        BTreeMap::from([("a.txt".to_owned(), Change::file("EDITa"))]),
                        "the next snapshot carries the write, and nothing else"
                    );
                },
            );
            drop(subject);

            // A handle open for writing on a file the checkout leaves alone.
            let mut subject = Subject::start(implementation, &tree);
            let writer = OpenOptions::new()
                .write(true)
                .open(subject.join("src/lib.rs"))
                .expect("open src/lib.rs for writing");
            let result = subject.checkout_strict(&other);
            drop(writer);
            check!(
                result.is_ok(),
                "a strict checkout with a handle open on a file it does not change: {result:?}"
            );
            check_eq!(
                fs::read(subject.join("a.txt")).ok(),
                Some(b"other alpha".to_vec()),
                "the new tree after the checkout"
            );
        },
    );
}
