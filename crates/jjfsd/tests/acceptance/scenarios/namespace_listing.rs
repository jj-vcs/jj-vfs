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

//! Lookup and enumeration: nested names, a directory listed lazily (a
//! listing shows tracked and new names, and removed names disappear), the
//! `.jj` marker as the one synthetic entry (not a user file, not writable),
//! and the link count and kind of directories.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Subject;

/// The marker as jjfsd's README has it.
fn marker(subject: &Subject) -> BTreeMap<String, Node> {
    let socket = subject.socket().to_str().expect("a UTF-8 socket path");
    let workspace = "repository_id = \"repo\"\nworkspace_name = \"ws\"\n";
    BTreeMap::from([
        ("daemon.sock".to_owned(), Node::symlink(socket)),
        ("repo".to_owned(), Node::dir(0o555)),
        ("repo/store".to_owned(), Node::dir(0o555)),
        ("repo/store/type".to_owned(), Node::file(0o444, "jj_daemon")),
        ("working_copy".to_owned(), Node::dir(0o555)),
        (
            "working_copy/type".to_owned(),
            Node::file(0o444, "jj_daemon"),
        ),
        (
            "working_copy/workspace".to_owned(),
            Node::file(0o444, workspace),
        ),
    ])
}

#[test]
fn namespace_listing() {
    harness::run_reading("namespace_listing", harness::MOUNT, |implementation| {
        let mut tree = Tree::new()
            .file("top", "t")
            .file("l1/l2/l3/l4/deep", "d")
            .file("wide/z", "z")
            .symlink("wide/link", "z")
            .empty_dir("wide/dir");
        for index in 0..40 {
            tree = tree.file(&format!("many/f{index:02}"), format!("{index}"));
        }
        let mut subject = Subject::start(implementation, &tree);
        let at = |name: &str| subject.join(name);

        check_eq!(
            fs::read(at("l1/l2/l3/l4/deep")).expect("read"),
            b"d",
            "a nested lookup without listing the parents"
        );
        check_eq!(
            observe::listing(&at("l1/l2")).expect("l1/l2"),
            ["l3"],
            "a middle directory"
        );
        // Lookups before the first listing: the kernel learns a name by
        // lookup, so a directory must list every entry also when one child
        // was looked up first.
        check_eq!(
            observe::node(&at("wide/z")).expect("z"),
            observe::Node::file(0o644, "z"),
            "a lookup in a directory not listed yet"
        );
        check_eq!(
            observe::listing(&at("wide")).expect("wide"),
            ["dir", "link", "z"],
            "a directory of files, a symlink and a directory, after a lookup"
        );
        check_eq!(
            observe::node(&at("many/f17")).expect("f17"),
            observe::Node::file(0o644, "17"),
            "a lookup by name in a directory not listed yet"
        );
        let expected_many: Vec<String> = (0..40).map(|index| format!("f{index:02}")).collect();
        check_eq!(
            observe::listing(&at("many")).expect("many"),
            expected_many,
            "every entry of a larger directory, after a lookup"
        );
        check_eq!(
            observe::listing(&at("wide/dir")).expect("empty dir"),
            Vec::<String>::new(),
            "an empty directory"
        );

        // What the marker holds: jj finds the workspace through it.
        check_eq!(
            observe::walk(&at(".jj")).expect("walk of the marker"),
            marker(&subject),
            "what the marker holds"
        );

        if !harness::takes_changes("new and removed names, and changes of the marker") {
            return;
        }
        // New and removed names show in a listing.
        fs::write(at("wide/new"), "n").expect("create");
        fs::remove_file(at("wide/z")).expect("unlink");
        check_eq!(
            observe::listing(&at("wide")).expect("wide"),
            ["dir", "link", "new"],
            "a listing with a new and a removed name"
        );
        check_eq!(
            observe::listing(subject.path()).expect("root"),
            [".jj", "l1", "many", "top", "wide"],
            "the root lists the marker and the tree"
        );

        // The marker. Every implementation refuses to change it, and a
        // refusal changes nothing; the exact errno of each refusal is legacy
        // characterization.
        let marker = fs::symlink_metadata(at(".jj")).expect("marker");
        check_eq!(marker.is_dir(), true, "the marker is a directory");
        let marker_before = observe::listing(&at(".jj")).expect("the marker's entries");
        let legacy = implementation == Implementation::Legacy;
        let refused = |what: &str, errno: Option<i32>, legacy_errno: i32| {
            check!(errno.is_some(), "{what} is refused");
            check_eq!(
                observe::listing(&at(".jj")).ok(),
                Some(marker_before.clone()),
                "{what} leaves the marker as it was"
            );
            if legacy {
                check_eq!(errno, Some(legacy_errno), "{what} (legacy errno)");
            }
        };
        // Legacy refuses a write below the marker in its permission check,
        // which root bypasses; jjfsd then refuses it with EPERM
        // (crates/jjfsd/README.md: "EACCES or EPERM").
        let write_errno = if rustix::process::geteuid().is_root() {
            libc::EPERM
        } else {
            libc::EACCES
        };
        refused(
            "a file below the marker",
            observe::errno(fs::write(at(".jj/x"), "no")),
            write_errno,
        );
        refused(
            "mkdir of the marker's name",
            observe::errno(fs::create_dir(at(".jj"))),
            libc::EEXIST,
        );
        refused(
            "rmdir of the marker (it holds an entry)",
            observe::errno(fs::remove_dir(at(".jj"))),
            libc::ENOTEMPTY,
        );
        refused(
            "rename of the marker",
            observe::errno(fs::rename(at(".jj"), at("moved"))),
            libc::EPERM,
        );
        check_eq!(
            observe::errno(fs::symlink_metadata(at("moved"))),
            Some(libc::ENOENT),
            "a refused rename of the marker makes no new name"
        );
        refused(
            "rename of a file onto the marker (a directory)",
            observe::errno(fs::rename(at("top"), at(".jj"))),
            libc::EISDIR,
        );
        check_eq!(
            fs::read(at("top")).ok(),
            Some(b"t".to_vec()),
            "a refused rename onto the marker leaves the file"
        );
        check_eq!(
            observe::walk(subject.path())
                .expect("walk")
                .keys()
                .any(|path| path.starts_with(".jj")),
            false,
            "the harness: its walk of user files leaves out the marker"
        );
        // A directory's link count of 1 is legacy characterization.
        if legacy {
            check_eq!(
                fs::metadata(at("l1")).expect("stat").nlink(),
                1,
                "a directory's link count (legacy)"
            );
        }
        subject.leaves_unretired_changes("the names it made: no checkout accepted them");
    });
}
