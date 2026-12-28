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

//! A file that `jj file untrack` kept is still there after jjfsd restarts.
//!
//! From the protocol (`CheckoutRequest.keep_paths`): a kept entry "stays
//! visible at the same path, is recorded in the overlay index, survives a
//! restart and is never uploaded".

use std::fs;
use std::os::unix::fs::PermissionsExt as _;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::subject::Exit;
use crate::subject::Subject;

#[test]
fn kept_file_restart() {
    harness::run("kept_file_restart", harness::MOUNT, |implementation| {
        // One kept file was only ever read from the tree, one was edited.
        let kept = ["src/local.env", "src/edited.env"];
        let tree = workspace_tree().executable("src/edited.env", "old");
        let untracked = tree.clone().without(kept[0]).without(kept[1]);

        // Each on a jjfsd of its own: an orderly stop before the crash could
        // have saved what the untrack did not.
        for stop in ["a stop", "a crash"] {
            let mut subject = Subject::start(implementation, &tree);
            fs::write(subject.join(kept[1]), "edited").unwrap();
            let snapshot = subject.snapshot_full().expect("a snapshot");
            subject
                .untrack_keep(snapshot.generation, &untracked, &kept)
                .expect("untrack");
            subject.fake().seen.lock().unwrap().clear();

            if stop == "a crash" {
                subject.crash(&untracked);
            } else {
                // The untrack left ignored files, and no snapshot has looked
                // at them since. The checks below show that nothing is lost.
                check_eq!(
                    subject.restart(&untracked),
                    Exit::Unchecked,
                    "a kept file is no change to leave behind, only one to check"
                );
            }
            for (path, bytes) in [(kept[0], "SECRET"), (kept[1], "edited")] {
                check_eq!(
                    fs::read(subject.join(path)).ok(),
                    Some(bytes.as_bytes().to_vec()),
                    "{path} after {stop}"
                );
            }
            check!(
                fs::metadata(subject.join(kept[1]))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o100
                    != 0,
                "the executable bit of a kept file after {stop}"
            );
            let left = subject.snapshot().expect("a snapshot");
            check!(
                left.is_empty(),
                "a kept file is a change after {stop}: {left:?}"
            );
            let uploads: Vec<String> = (subject.fake().seen().into_iter())
                .filter(|call| call.starts_with("write_file"))
                .collect();
            check!(uploads.is_empty(), "a kept file was uploaded: {uploads:?}");
        }
    });
}
