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

//! Links: a symlink created and read, a dangling and a relative symlink,
//! the errors of symlink and readlink, and hard links (what legacy does to
//! a tracked file and to a new one; identity is compared within the run).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::symlink;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn links() {
    harness::run("links", harness::MOUNT, |implementation| {
        let tree = Tree::new()
            .file("target", "T")
            .symlink("tracked-link", "target")
            .file("d/inner", "i");
        let mut subject = Subject::start(implementation, &tree);
        let at = |name: &str| subject.join(name);

        symlink("target", at("rel")).expect("symlink");
        symlink("../target", at("d/up")).expect("symlink in a directory");
        // An absolute target inside the fixture's own temporary directory (the
        // mount's parent), where nothing but this scenario creates names, so
        // it is absent on every host.
        let absent = subject
            .path()
            .parent()
            .expect("the mount has a parent")
            .join("absent-target");
        let absent_text = absent.to_str().expect("a utf-8 path").to_owned();
        check_eq!(
            observe::errno(fs::symlink_metadata(&absent)),
            Some(libc::ENOENT),
            "the dangling target is absent before the link is made"
        );
        symlink(&absent, at("abs")).expect("dangling absolute symlink");
        check_eq!(
            observe::node(&at("rel")).expect("rel"),
            Node::symlink("target"),
            "a created symlink"
        );
        check_eq!(
            fs::read(at("rel")).expect("read through"),
            b"T",
            "reading through a created symlink"
        );
        check_eq!(
            fs::read(at("d/up")).expect("read through"),
            b"T",
            "reading through a relative symlink"
        );
        check_eq!(
            observe::node(&at("abs")).expect("abs"),
            Node::symlink(&absent_text),
            "a dangling symlink"
        );
        check_eq!(
            observe::errno(fs::read(at("abs"))),
            Some(libc::ENOENT),
            "reading through a dangling symlink"
        );
        check_eq!(
            observe::errno(symlink("x", at("target"))),
            Some(libc::EEXIST),
            "symlink over an existing name"
        );
        check_eq!(
            observe::errno(symlink("x", at("nowhere/s"))),
            Some(libc::ENOENT),
            "symlink in a missing directory"
        );
        check_eq!(
            observe::errno(fs::read_link(at("target"))),
            Some(libc::EINVAL),
            "readlink of a file"
        );
        check_eq!(
            observe::errno(fs::read_link(at("missing"))),
            Some(libc::ENOENT),
            "readlink of a missing name"
        );
        let link_size = fs::symlink_metadata(at("rel")).expect("lstat").len();
        check_eq!(link_size, 6, "a symlink's size is its target's length");

        // Retarget by replacing.
        fs::remove_file(at("tracked-link")).expect("unlink a tracked symlink");
        symlink("elsewhere", at("tracked-link")).expect("replace it");
        check_eq!(
            observe::node(&at("tracked-link")).expect("replaced"),
            Node::symlink("elsewhere"),
            "a replaced symlink"
        );

        // Hard links to files. Refusing them with EPERM is legacy
        // characterization, not a contract: another implementation may make
        // them. Whatever the answer, a refusal leaves nothing behind, and a
        // link that was made is removed again so the snapshot below is the
        // same either way.
        let link_errno = observe::errno(fs::hard_link(at("target"), at("hard")));
        if implementation == Implementation::Legacy {
            check_eq!(
                link_errno,
                Some(libc::EPERM),
                "a hard link to a tracked file is refused (legacy)"
            );
        }
        if link_errno.is_some() {
            check_eq!(
                observe::errno(fs::symlink_metadata(at("hard"))),
                Some(libc::ENOENT),
                "a refused hard link leaves no name"
            );
            check_eq!(
                fs::symlink_metadata(at("target")).expect("lstat").nlink(),
                1,
                "a refused hard link leaves the link count"
            );
        } else {
            fs::remove_file(at("hard")).expect("unlink the hard link");
        }
        // The kernel refuses a hard link to a directory before any file
        // system sees it: the same for every implementation.
        check_eq!(
            observe::errno(fs::hard_link(at("d"), at("dlink"))),
            Some(libc::EPERM),
            "a hard link to a directory"
        );
        fs::write(at("fresh"), "F").expect("create");
        let fresh_link_errno = observe::errno(fs::hard_link(at("fresh"), at("fresh2")));
        if implementation == Implementation::Legacy {
            check_eq!(
                fresh_link_errno,
                Some(libc::EPERM),
                "a hard link to a new file is refused too (legacy)"
            );
        }
        if fresh_link_errno.is_some() {
            check_eq!(
                observe::errno(fs::symlink_metadata(at("fresh2"))),
                Some(libc::ENOENT),
                "a refused hard link to a new file leaves no name"
            );
        } else {
            fs::remove_file(at("fresh2")).expect("unlink the hard link");
        }
        // Identity within one run: an open handle is the file its path names,
        // and the file keeps its identity across a rename and back.
        let handle = fs::File::open(at("target")).expect("open");
        check_eq!(
            observe::handle_identity(&handle).expect("fstat"),
            observe::identity(&at("target")).expect("lstat"),
            "an open handle is the file its path names"
        );
        let before = observe::identity(&at("fresh")).expect("identity");
        fs::rename(at("fresh"), at("fresh-moved")).expect("rename");
        let moved = observe::identity(&at("fresh-moved")).expect("identity");
        fs::rename(at("fresh-moved"), at("fresh")).expect("rename back");
        check_eq!(moved, before, "a renamed new file keeps its identity");
        check_eq!(
            observe::identity(&at("fresh")).expect("identity"),
            before,
            "a file renamed and back keeps its identity"
        );

        let snapshot = subject.snapshot_full().expect("snapshot");
        check_eq!(
            snapshot.base_root,
            subject.root_id(&tree),
            "the snapshot's base is the tree the mount serves"
        );
        check_eq!(
            snapshot.changes,
            BTreeMap::from([
                ("abs".to_owned(), Change::symlink(&absent_text)),
                ("d/up".to_owned(), Change::symlink("../target")),
                ("fresh".to_owned(), Change::file("F")),
                ("rel".to_owned(), Change::symlink("target")),
                ("tracked-link".to_owned(), Change::symlink("elsewhere")),
            ]),
            "the snapshot: every changed path with its target or bytes"
        );
        subject.leaves_unretired_changes(
            "the links and files of the last snapshot, which no checkout accepted",
        );
    });
}
