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
//! Workspace operations interrupted by stopping jjfsd: a snapshot whose
//! upload is still running, and a checkout whose tree read is still
//! running. After the restart the mount serves what jj-daemon says the
//! workspace is at, and a snapshot agrees with what the mount shows.
//!
//! Only these guarantees are recorded (legacy gives no more): jjfsd stops
//! on its own in bounded time with the operation in flight (SIGTERM ends it
//! with status 0, or 3 when it leaves writes behind; it is never killed); it
//! comes back and attaches; the namespace after the restart is exactly the
//! tree jj-daemon names plus the ignored files, never a mix of two trees;
//! and the next snapshot reports exactly the difference between the mount and
//! that tree, so whatever the mount shows is also what a snapshot would
//! commit.
//!
//! The interrupted snapshot’s tracked edit must be replayed.
//!
//! KNOWN DEFECT (legacy, `expect_red_for`): jjfsd exits with status 3,
//! serves the original tree and reports an empty snapshot. The exact edit
//! must still be recoverable from its staging file under `lost-*`.

use std::fs;
use std::time::Duration;

use crate::fixture::IGNORE_RULES;
use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::kernel;
use crate::observe;
use crate::observe::Node;
use crate::subject::Exit;
use crate::subject::Subject;

/// A gate waits only as long as the fake takes to reach it; a loaded host
/// needs far more than the happy path does.
const GATE_WAIT: Duration = Duration::from_secs(60);

/// Waits until jjfsd has answered the ends of the files that were just written,
/// which no call waits for. One that comes while legacy snapshots or checks out
/// waits for the lock of the store, and the unmount waits for that answer. The
/// stop then takes until the call to jj-daemon times out after 10 s, and jjfsd
/// still answers the request, with that error.
fn closes_are_answered(subject: &Subject) {
    kernel::all_answered(subject.path(), GATE_WAIT);
}

#[test]
fn interrupted_operations() {
    harness::run("interrupted_operations", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        // An ignored file: the overlay's guarantee holds across the stop.
        fs::create_dir_all(subject.join("target")).unwrap();
        fs::write(subject.join("target/out.o"), "object").unwrap();

        // A snapshot stops while its upload waits for the store's answer.
        fs::write(subject.join("a.txt"), "edited").unwrap();
        closes_are_answered(&subject);
        let reply = subject.fake().write_reply.arm();
        let _pending = subject.begin_snapshot();
        let release = reply
            .recv_timeout(GATE_WAIT)
            .expect("the fake is holding the write reply");
        assert!(!release.is_closed(), "write RPC ended before interruption");
        let exit = subject.stop();
        drop(release);
        let answers = subject.take_answers();
        subject.start_again(&tree);
        check!(
            matches!(exit, Exit::Code(0 | 3)),
            "jjfsd stops on its own with the snapshot in flight, not killed: {exit:?}"
        );
        check!(
            answers.is_empty(),
            "the interrupted snapshot was answered, with a result or an error: {answers:?}"
        );

        check_eq!(
            fs::read(subject.join("target/out.o")).ok(),
            Some(b"object".to_vec()),
            "an ignored file after the interrupted snapshot"
        );
        let served = subject.check_restarted_edit("a.txt", "alpha", "edited");
        if !served {
            check_eq!(exit, Exit::Code(3), "jjfsd must report changes left behind");
        }
        harness::expect_red_for(
            &[Implementation::Legacy],
            "legacy drops the tracked edit of an interrupted snapshot (visibly, in lost-*)",
            "edit not kept",
            || {
                check!(
                    served,
                    "edit not kept: a.txt was set aside instead of replayed"
                );
            },
        );

        // A checkout stops while jjfsd reads the new tree. A fresh mount
        // starts it, so that what phase one left (a replayed edit, or none)
        // cannot decide whether this checkout is strict-clean.
        if served {
            subject.leaves_unretired_changes("the replayed edit, which no checkout accepted");
        }
        drop(subject);
        let mut subject = Subject::start(implementation, &tree);
        fs::create_dir_all(subject.join("target")).unwrap();
        fs::write(subject.join("target/out.o"), "object").unwrap();
        let other = tree
            .clone()
            .file("a.txt", "other")
            .file("src/new.rs", "new");
        closes_are_answered(&subject);
        let reply = subject.fake().tree_reply.arm();
        let _pending = subject.begin_checkout(&other);
        let release = reply
            .recv_timeout(GATE_WAIT)
            .expect("the fake is holding the tree reply");
        assert!(!release.is_closed(), "tree RPC ended before interruption");
        let exit = subject.stop();
        drop(release);
        let answers = subject.take_answers();
        subject.start_again(&tree);
        check!(
            matches!(exit, Exit::Code(0 | 3)),
            "jjfsd stops on its own with the checkout in flight, not killed: {exit:?}"
        );
        check!(
            answers.is_empty(),
            "the interrupted checkout was answered, as done or with an error: {answers:?}"
        );
        let mut seen = observe::walk(subject.path()).unwrap();
        seen.retain(|path, _| !path.starts_with("target"));
        check_eq!(
            seen,
            std::collections::BTreeMap::from([
                (".gitignore".to_owned(), Node::file(0o644, IGNORE_RULES)),
                ("a.txt".to_owned(), Node::file(0o644, "alpha")),
                ("link".to_owned(), Node::symlink("a.txt")),
                ("src".to_owned(), Node::dir(0o755)),
                ("src/deep".to_owned(), Node::dir(0o755)),
                ("src/deep/x".to_owned(), Node::file(0o644, "x")),
                ("src/lib.rs".to_owned(), Node::file(0o644, "lib")),
                ("src/local.env".to_owned(), Node::file(0o644, "SECRET")),
                ("src/main.rs".to_owned(), Node::file(0o644, "main")),
            ]),
            "the namespace after the interrupted checkout is exactly the old tree"
        );
        check_eq!(
            fs::read(subject.join("target/out.o")).ok(),
            Some(b"object".to_vec()),
            "an ignored file after the interrupted checkout"
        );
        let left = subject.snapshot().expect("snapshot after the restart");
        check!(
            left.is_empty(),
            "the interrupted checkout left changes behind: {left:?}"
        );

        // The same, restarted on the new root: all of it.
        check_eq!(
            subject.restart(&other),
            Exit::Code(0),
            "a stop with nothing to save"
        );
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"other".to_vec()),
            "a.txt"
        );
        check_eq!(
            fs::read(subject.join("src/new.rs")).ok(),
            Some(b"new".to_vec()),
            "new.rs"
        );
        subject.restart_unchecked(&other, "the restart above, with target/out.o ignored");
    });
}
