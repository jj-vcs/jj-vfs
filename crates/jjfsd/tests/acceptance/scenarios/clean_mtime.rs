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

//! The mtime of a tracked file that nobody changed is the same after jjfsd
//! restarts, and a file whose content changed never gets an older one: build
//! tools compare them.
//!
//! The tree holds no times, and neither the protocol nor POSIX says what a
//! mount shows. That a clean file keeps its time across a restart, and that a
//! changed one moves forward, is from jjfsd's README (`clean-times`).

use std::fs;
use std::time::Duration;
use std::time::SystemTime;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::kernel;
use crate::subject::Exit;
use crate::subject::Subject;

fn mtime(subject: &Subject, path: &str) -> SystemTime {
    fs::symlink_metadata(subject.join(path))
        .unwrap()
        .modified()
        .unwrap()
}

#[test]
fn clean_mtime() {
    harness::run("clean_mtime", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);
        let paths = ["a.txt", "src/deep/x", "link"];
        let shown = paths.map(|path| mtime(&subject, path));

        // Long enough that a time taken anew would differ.
        std::thread::sleep(Duration::from_millis(50));
        check_eq!(subject.restart(&tree), Exit::Code(0), "a clean stop");
        let after = paths.map(|path| mtime(&subject, path));
        check_eq!(after, shown, "the mtimes of {paths:?} after a restart");

        // Changed while jjfsd was down.
        std::thread::sleep(Duration::from_millis(50));
        let changed = tree.clone().file("a.txt", "changed");
        check_eq!(subject.restart(&changed), Exit::Code(0), "a clean stop");
        check!(
            mtime(&subject, "a.txt") > shown[0],
            "a file with other bytes than before the restart has no later mtime"
        );
        check_eq!(
            mtime(&subject, "src/deep/x"),
            shown[1],
            "a file next to the changed one"
        );
    });
}

/// A checkout removed the file while a program held it open, and a later one
/// put it back. The end of the old file must not take the time of the new one
/// along: a build would run again after a restart.
#[test]
fn clean_mtime_old_handle() {
    harness::run("clean_mtime_old_handle", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let without = tree.clone().without("a.txt");
        let mut subject = Subject::start(implementation, &tree);
        let old = fs::File::open(subject.join("a.txt")).unwrap();
        subject.checkout_strict(&without).unwrap();
        subject.checkout_strict(&tree).unwrap();
        let shown = mtime(&subject, "a.txt");
        drop(old);
        // For jjfsd to take the close, which nothing announces, and for a
        // time taken anew to differ. The kernel knows when it has taken it,
        // where it shows that.
        kernel::all_answered(subject.path(), Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(500));
        check_eq!(
            mtime(&subject, "a.txt"),
            shown,
            "the mtime before a restart"
        );
        check_eq!(subject.restart(&tree), Exit::Code(0), "a clean stop");
        check_eq!(mtime(&subject, "a.txt"), shown, "the mtime after a restart");
    });
}
