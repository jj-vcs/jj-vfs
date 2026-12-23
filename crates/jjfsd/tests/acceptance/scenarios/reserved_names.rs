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

//! Reserved names: files created under a `.git` or `.jj` directory (at the
//! root or below it) are local-only. jj-daemon refuses a whole snapshot that
//! carries a path with such a component (`check_not_reserved`), so every jj
//! command would fail after a `git init` in the mount. A snapshot must never
//! report them, while an ordinary sibling file is reported as usual. The root
//! `.jj` is the read-only marker and is not touched here.
//!
//! KNOWN DEFECT (legacy, `expect_red_for`): the snapshot reports the
//! reserved paths.

use std::fs;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn reserved_names() {
    harness::run("reserved_names", harness::MOUNT, |implementation| {
        let tree = Tree::new().file("a.txt", "a").file("sub/x", "x");
        let mut subject = Subject::start(implementation, &tree);
        fs::create_dir(subject.join(".git")).expect("mkdir .git");
        fs::write(subject.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
        fs::create_dir(subject.join("sub/.git")).expect("mkdir sub/.git");
        fs::write(subject.join("sub/.git/config"), "[core]\n").expect("write config");
        fs::create_dir(subject.join("sub/.jj")).expect("mkdir sub/.jj");
        fs::write(subject.join("sub/.jj/x"), "J").expect("write sub/.jj/x");
        fs::write(subject.join("sub/ok.txt"), "ok").expect("write sibling");

        // All that the snapshot may hold: another wrong entry, or a sibling
        // that is missing, is not the known defect.
        let reported = [
            (".git/HEAD", "ref: refs/heads/main\n"),
            ("sub/.git/config", "[core]\n"),
            ("sub/.jj/x", "J"),
            ("sub/ok.txt", "ok"),
        ]
        .map(|(path, bytes)| (path.to_owned(), Change::file(bytes)));
        let reserved = [".git/HEAD", "sub/.git/config", "sub/.jj/x"];
        harness::expect_red_for(
            &[Implementation::Legacy],
            "legacy reports files under .git and .jj, which jj-daemon refuses",
            &format!(
                "the snapshot reports a reserved name jj-daemon refuses: {reserved:?}\n  entries: \
                 {reported:?}"
            ),
            || {
                let snapshot = subject.snapshot_full().expect("snapshot");
                check!(
                    snapshot.changes.contains_key("sub/ok.txt"),
                    "an ordinary sibling is reported: {:?}",
                    snapshot.changes.keys().collect::<Vec<_>>()
                );
                let reserved: Vec<&String> = snapshot
                    .changes
                    .keys()
                    .filter(|path| path.split('/').any(|name| name == ".git" || name == ".jj"))
                    .collect();
                check!(
                    reserved.is_empty(),
                    "the snapshot reports a reserved name: {reserved:?}"
                );
            },
        );
        subject.leaves_unretired_changes("sub/ok.txt, which no checkout accepted");
    });
}
