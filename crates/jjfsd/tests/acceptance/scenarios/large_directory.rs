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

//! A directory whose listing takes the kernel many requests, each of which
//! goes on at the offset where the last one ended. Every name comes once, also
//! when names that were already seen go away in between.

use std::collections::BTreeSet;
use std::fs;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Subject;

/// Some 180 KiB of entries, far more than the 32 KiB that one `getdents64` of
/// the C library takes.
const NAMES: usize = 3000;

fn name(n: usize) -> String {
    format!("a-name-of-some-length-{n:05}")
}

#[test]
fn large_directory() {
    harness::run_reading("large_directory", harness::MOUNT, |implementation| {
        let tree = (0..NAMES).fold(Tree::new(), |tree, n| {
            tree.file(&format!("big/{}", name(n)), "x")
        });
        let mut subject = Subject::start(implementation, &tree);
        let big = subject.join("big");
        let all: Vec<String> = (0..NAMES).map(name).collect();
        check_eq!(observe::listing(&big).unwrap(), all, "the first listing");
        check_eq!(observe::listing(&big).unwrap(), all, "a second one");

        if !harness::takes_changes("names removed during a listing") {
            return;
        }
        // Remove what was listed, as `rm -r` does, and list on.
        let mut seen = Vec::new();
        for (n, entry) in fs::read_dir(&big).unwrap().enumerate() {
            let entry = entry.unwrap();
            seen.push(entry.file_name().into_string().unwrap());
            if n < 20 {
                fs::remove_file(entry.path()).unwrap();
            }
        }
        let removed: BTreeSet<String> = seen[..20].iter().cloned().collect();
        seen.sort();
        check_eq!(seen, all, "a listing during which 20 seen names went away");
        let left: Vec<String> = (all.into_iter())
            .filter(|name| !removed.contains(name))
            .collect();
        check_eq!(observe::listing(&big).unwrap(), left, "the names left");
        subject.leaves_unretired_changes("the removed names");
    });
}
