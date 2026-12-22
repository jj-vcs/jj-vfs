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

//! A write that lands while a checkout is in flight: the write is never
//! lost. The checkout reads the new tree from the store before it changes
//! anything, so a write can arrive between jjfsd's check that the workspace
//! is clean and its act of replacing the tree. Whatever the checkout then
//! does, the write is served afterwards and the next snapshot carries it,
//! on top of the new tree.
//!
//! The fake holds the tree reply, so the checkout is in flight until the
//! scenario releases it. Both kinds of checkout are tried: a strict one (as
//! `jj new` makes it) and one that acknowledges a snapshot (as jj-daemon
//! does). A jjfsd may also make the write wait for the checkout, as legacy
//! does: it holds the lock of its store while it reads the tree. No write then
//! lands during the checkout, and the scenario checks only the one that waited.

use std::collections::BTreeMap;
use std::fs;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use tokio::sync::oneshot::Sender;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Change;
use crate::subject::DIRTY;
use crate::subject::PendingCheckout;
use crate::subject::Refused;
use crate::subject::Subject;

/// How long a step that ends the wait by succeeding may take: generous, since
/// a loaded machine slows it down, and a failure is reported only after it.
const WITHIN: Duration = Duration::from_secs(60);

/// Writes `bytes` to `a.txt` while the checkout `pending` waits for the tree
/// reply held by `gate`, then lets the checkout finish and returns its answer.
/// The write may complete while the reply is held or wait behind the
/// checkout; both are fine, so it gets a moment and the reply is released.
/// Which of the two happened goes to stderr (`--nocapture`).
fn race(
    subject: &mut Subject,
    pending: PendingCheckout,
    gate: Receiver<Sender<()>>,
    bytes: &'static str,
) -> Result<(), Refused> {
    let release = gate
        .recv_timeout(WITHIN)
        .expect("the fake holds the tree reply");
    let path = subject.join("a.txt");
    let (done, result) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        let _ = done.send(fs::write(path, bytes));
    });
    let early = result.recv_timeout(Duration::from_secs(2));
    drop(release);
    eprintln!(
        "write_during_checkout: {bytes:?} {}",
        if early.is_ok() {
            "landed while the checkout read the tree"
        } else {
            "waited for the checkout"
        }
    );
    let written = match early {
        Ok(written) => written,
        Err(_) => result
            .recv_timeout(WITHIN)
            .expect("the write ended after the checkout was released"),
    };
    written.expect("the write during the checkout");
    writer.join().unwrap();
    subject.finish_checkout(pending)
}

/// Reads what the checkout must then reconcile: the whole tree, and an
/// ignored directory at the root (as `interrupted_operations` does), so the
/// mount is hydrated and the checkout has something to compare.
fn hydrate(subject: &Subject) {
    observe::walk(subject.path()).expect("walk");
    fs::create_dir_all(subject.join("target")).unwrap();
    fs::write(subject.join("target/out.o"), "object").unwrap();
}

#[test]
fn write_during_checkout() {
    harness::run("write_during_checkout", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let other = tree
            .clone()
            .file("a.txt", "other alpha")
            .file("src/main.rs", "other main");

        // A strict checkout of a clean workspace, a write while it reads.
        let mut subject = Subject::start(implementation, &tree);
        hydrate(&subject);
        let gate = subject.fake().tree_reply.arm();
        let pending = subject.begin_checkout(&other);
        let result = race(&mut subject, pending, gate, "racing strict");
        // It switches to the new tree, or is refused because of the write.
        let (base, main) = match &result {
            Ok(()) => (&other, "other main"),
            Err(refused) => {
                check_eq!(
                    refused.code,
                    DIRTY,
                    "why the strict checkout was refused: {}",
                    refused.message
                );
                (&tree, "main")
            }
        };
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"racing strict".to_vec()),
            "the mount serves the write that raced a strict checkout ({result:?})"
        );
        check_eq!(
            fs::read(subject.join("src/main.rs")).ok(),
            Some(main.as_bytes().to_vec()),
            "a file the write did not touch, after a strict checkout ({result:?})"
        );
        let next = subject.snapshot_full().expect("snapshot");
        check_eq!(
            next.base_root,
            subject.root_id(base),
            "the base of the snapshot after a strict checkout ({result:?})"
        );
        check_eq!(
            next.changes,
            BTreeMap::from([("a.txt".to_owned(), Change::file("racing strict"))]),
            "the next snapshot carries the write that raced a strict checkout, and nothing else \
             ({result:?})"
        );
        subject.leaves_unretired_changes("the write that raced the strict checkout");
        drop(subject);

        // A checkout that acknowledges a snapshot, a newer write while it
        // reads.
        let mut subject = Subject::start(implementation, &tree);
        hydrate(&subject);
        fs::write(subject.join("a.txt"), "v1").unwrap();
        let snapshot = subject.snapshot_full().expect("snapshot");
        let committed = other.clone().file("a.txt", "v1");
        let gate = subject.fake().tree_reply.arm();
        let pending = subject.begin_accept(&snapshot, &committed);
        let result = race(&mut subject, pending, gate, "racing accept");
        check!(result.is_ok(), "the acknowledging checkout: {result:?}");
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"racing accept".to_vec()),
            "the mount serves the write that raced an acknowledging checkout"
        );
        check_eq!(
            fs::read(subject.join("src/main.rs")).ok(),
            Some(b"other main".to_vec()),
            "a file the write did not touch, after an acknowledging checkout"
        );
        let next = subject.snapshot_full().expect("snapshot");
        check_eq!(
            next.base_root,
            subject.root_id(&committed),
            "the base of the snapshot after an acknowledging checkout"
        );
        check_eq!(
            next.changes,
            BTreeMap::from([("a.txt".to_owned(), Change::file("racing accept"))]),
            "the next snapshot carries the write that raced an acknowledging checkout, and \
             nothing else"
        );
        subject.leaves_unretired_changes("the write that raced the acknowledging checkout");
    });
}
