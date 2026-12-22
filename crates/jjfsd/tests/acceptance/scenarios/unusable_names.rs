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

//! Names that no tree can hold, and names that are too long.
//!
//! From the protocol ("Paths"): "Names that are not UTF-8 are rejected by
//! jjfsd with EINVAL before they reach this protocol". From POSIX: a component
//! longer than `NAME_MAX` (255 bytes) is `ENAMETOOLONG`, one of 255 bytes is
//! not. A lookup of a name that cannot be there may say `ENOENT` instead of
//! `EINVAL`: neither says which.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::symlink;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::errno;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn unusable_names() {
    harness::run("unusable_names", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);
        let root = subject.path().to_owned();
        // Below an ignored directory too: such files are never sent, but the
        // rule names no exception.
        fs::create_dir(root.join("target")).unwrap();
        fs::write(root.join("target/ignored"), "i").unwrap();
        let before = observe::walk(&root).unwrap();

        let long = "n".repeat(256);
        let names = [
            (OsStr::from_bytes(b"bad\xff"), libc::EINVAL),
            (OsStr::new(&long), libc::ENAMETOOLONG),
        ];
        for (name, refusal) in names {
            for dir in ["", "src", "target"] {
                let bad = root.join(dir).join(name);
                let what = format!("errno {refusal} in {dir:?}");
                let calls = [
                    ("create", errno(fs::write(&bad, "x"))),
                    ("mkdir", errno(fs::create_dir(&bad))),
                    ("symlink", errno(symlink("a.txt", &bad))),
                    ("rename", errno(fs::rename(root.join("a.txt"), &bad))),
                    (
                        "link",
                        errno(fs::hard_link(root.join("target/ignored"), &bad)),
                    ),
                ];
                for (call, seen) in calls {
                    check_eq!(seen, Some(refusal), "{call}: {what}");
                }
                let lookup = errno(fs::symlink_metadata(&bad));
                check!(
                    lookup == Some(refusal)
                        || (refusal == libc::EINVAL && lookup == Some(libc::ENOENT)),
                    "stat: {what}: {lookup:?}"
                );
            }
        }
        check_eq!(
            observe::walk(&root).unwrap(),
            before,
            "the mount after the refusals"
        );
        let snapshot = subject.snapshot().expect("a snapshot after the refusals");
        check!(
            snapshot.is_empty(),
            "changes of refused names: {snapshot:?}"
        );

        // The longest name that fits, in characters of more than one byte.
        let fits = format!("{}n", "é".repeat(127));
        assert_eq!(fits.len(), 255);
        fs::write(root.join(&fits), "fits").unwrap();
        check!(
            observe::listing(&root).unwrap().contains(&fits),
            "a name of 255 bytes is not listed"
        );
        check_eq!(
            subject.snapshot().expect("a snapshot").get(&fits),
            Some(&Change::file("fits")),
            "a name of 255 bytes in a snapshot"
        );
        subject.leaves_unretired_changes("the file with the longest name");
    });
}
