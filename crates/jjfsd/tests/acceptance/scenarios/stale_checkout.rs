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

//! A checkout that was decided before a write it does not know of.
//!
//! From the protocol (`CheckoutRequest.keep_entries_after_gen`): without a
//! generation jjfsd "answers ControlError(DIRTY) without changing anything if
//! it holds any dirty entry". So a checkout to a tree that was made from a
//! snapshot, when a write came after that snapshot, is refused; the same
//! checkout works once the write is in a snapshot that was accepted. A request
//! names no base tree, so there is nothing else in it to be stale.

use std::fs;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::DIRTY;
use crate::subject::Subject;

#[test]
fn stale_checkout() {
    harness::run("stale_checkout", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        fs::write(subject.join("a.txt"), "first").unwrap();
        let first = subject.snapshot_full().expect("a snapshot");
        let saved = tree.clone().file("a.txt", "first");
        subject.accept(&first, &saved).expect("accept");
        // jj-daemon now moves to a tree made from `saved`; a write is faster.
        let target = saved.clone().file("src/lib.rs", "from the checkout");
        fs::write(subject.join("a.txt"), "second").unwrap();
        fs::create_dir(subject.join("local")).unwrap();
        let before = observe::walk(subject.path()).unwrap();

        let refused = subject
            .checkout_strict(&target)
            .expect_err("a checkout that does not know of a write");
        check_eq!(refused.code, DIRTY, "the code: {}", refused.message);
        check_eq!(
            observe::walk(subject.path()).unwrap(),
            before,
            "the mount after the refusal"
        );
        let second = subject.snapshot_full().expect("a snapshot");
        check_eq!(
            second.base_root,
            subject.root_id(&saved),
            "the root after the refusal"
        );
        check_eq!(
            subject.applied(&second),
            saved.clone().file("a.txt", "second"),
            "the write after the refusal"
        );

        // Decided again, knowing of the write.
        let saved = saved.file("a.txt", "second");
        subject.accept(&second, &saved).expect("accept");
        let target = saved.file("src/lib.rs", "from the checkout");
        subject.checkout_strict(&target).expect("the checkout");
        check_eq!(
            fs::read(subject.join("src/lib.rs")).ok(),
            Some(b"from the checkout".to_vec()),
            "a file of the new tree"
        );
        check_eq!(
            fs::read(subject.join("a.txt")).ok(),
            Some(b"second".to_vec()),
            "the write, now in the tree"
        );
    });
}
