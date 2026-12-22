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

//! A checkout is the way out for a symlink whose object the store lost: a
//! program can't replace or remove the name, since its lookup fails with
//! `EIO`, but jj can.
//!
//! Contract, for every implementation: a checkout to a tree with a file,
//! another symlink, a directory or nothing at the name puts that in place,
//! without asking jj-daemon for the lost target. So does the checkout that
//! follows a snapshot (`jj restore`, with an edit elsewhere to keep), whether
//! or not a program ran into the lost symlink before, and after a restart.

use std::fs;

use tonic::Code;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Exit;
use crate::subject::Subject;

/// The names of the lost symlinks: a program looks up the first ones.
const PREFIXES: [&str; 2] = ["seen", "unseen"];

fn before() -> Tree {
    let mut tree = Tree::new().file("a", "a").file("b", "b");
    for prefix in PREFIXES {
        for what in ["file", "link", "dir", "gone"] {
            tree = tree.symlink(&format!("{prefix}-{what}"), "a");
        }
    }
    tree
}

fn after(a: &str) -> Tree {
    let mut tree = Tree::new().file("a", a).file("b", "b");
    for prefix in PREFIXES {
        tree = tree
            .file(&format!("{prefix}-file"), "new")
            .symlink(&format!("{prefix}-link"), "b")
            .file(&format!("{prefix}-dir/x"), "x");
    }
    tree
}

fn symlink_reads(subject: &Subject) -> usize {
    let seen = subject.fake().seen.lock().unwrap();
    seen.iter()
        .filter(|call| call.starts_with("read_symlink "))
        .count()
}

#[test]
fn lost_symlink_checkout() {
    harness::run("lost_symlink_checkout", harness::MOUNT, |implementation| {
        for restart in [false, true] {
            for edit in [false, true] {
                let case = format!("restart {restart}, after a snapshot {edit}");
                let mut subject = Subject::start(implementation, &before());
                *subject.fake().read_symlink_status.lock().unwrap() = Some(Code::NotFound);
                if restart {
                    check_eq!(
                        subject.restart(&before()),
                        Exit::Code(0),
                        "{case}: a stop with nothing to save"
                    );
                }
                for what in ["file", "link", "dir", "gone"] {
                    let path = subject.join(&format!("seen-{what}"));
                    check_eq!(
                        observe::errno(fs::symlink_metadata(path)),
                        Some(libc::EIO),
                        "{case}: the lost symlink {what}"
                    );
                }

                let reads = symlink_reads(&subject);
                if edit {
                    fs::write(subject.join("a"), "edited").unwrap();
                    let snapshot = subject.snapshot_full().expect("snapshot");
                    subject
                        .accept(&snapshot, &after("edited"))
                        .expect("the checkout after a snapshot");
                } else {
                    subject
                        .checkout_strict(&after("a"))
                        .expect("a strict checkout");
                }
                check_eq!(
                    symlink_reads(&subject),
                    reads,
                    "{case}: the checkout asks for no symlink"
                );

                *subject.fake().read_symlink_status.lock().unwrap() = None;
                for prefix in PREFIXES {
                    let at = |what: &str| subject.join(&format!("{prefix}-{what}"));
                    check_eq!(
                        fs::read(at("file")).ok(),
                        Some(b"new".to_vec()),
                        "{case}: {prefix}, replaced by a file"
                    );
                    check_eq!(
                        fs::read_link(at("link")).ok(),
                        Some("b".into()),
                        "{case}: {prefix}, replaced by another symlink"
                    );
                    check_eq!(
                        fs::read(at("dir").join("x")).ok(),
                        Some(b"x".to_vec()),
                        "{case}: {prefix}, replaced by a directory"
                    );
                    check_eq!(
                        observe::errno(fs::symlink_metadata(at("gone"))),
                        Some(libc::ENOENT),
                        "{case}: {prefix}, removed"
                    );
                }
                let a = if edit { "edited" } else { "a" };
                check_eq!(
                    fs::read(subject.join("a")).ok(),
                    Some(a.as_bytes().to_vec()),
                    "{case}: the other file"
                );
                check!(
                    subject.snapshot().expect("snapshot").is_empty(),
                    "{case}: nothing is left to save"
                );
            }
        }
    });
}
