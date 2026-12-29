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

//! Hard links as programs make them.

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use crate::checkouts::lines;
use crate::fixture::workspace_tree;
use crate::subject::Left;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::answers;
use crate::subject::both_as_recorded;
use crate::subject::can_mount;
use crate::subject::contents;
use crate::subject::end_default;
use crate::subject::stop_with;
use crate::writable::command;
use crate::writable::start;

/// What each attempt gave: an errno, or 0.
fn link_all(mount: &Path) -> Vec<(String, i32)> {
    let at = |name: &str| mount.join(name);
    fs::create_dir(at("target/dir")).unwrap();
    fs::write(at("target/dir/o"), "object").unwrap();
    fs::write(at("new.txt"), "new").unwrap();
    std::os::unix::fs::symlink("o", at("target/soft")).unwrap();
    let mut results = Vec::new();
    for (from, to) in [
        ("target/dir/o", "target/again"),
        ("target/again", "target/dir/third"),
        ("target/soft", "target/soft2"),
        ("target/dir/o", "target/again"),
        ("target/dir/o", "visible.txt"),
        ("target/dir/o", "target/.gitignore"),
        ("target/dir/o", "none/o"),
        ("target/dir/o", ".jj/o"),
        ("target/dir", "target/dir2"),
        ("a.txt", "target/a"),
        ("new.txt", "target/new"),
        ("new.txt", "new2.txt"),
        ("none", "target/none"),
    ] {
        let done = fs::hard_link(at(from), at(to));
        let errno = done.map_or_else(|error| error.raw_os_error().unwrap(), |()| 0);
        if errno == 0 {
            let [one, other] = [from, to].map(|name| fs::symlink_metadata(at(name)).unwrap());
            assert_eq!((one.ino(), one.nlink()), (other.ino(), other.nlink()));
        }
        results.push((format!("{from} -> {to}"), errno));
    }
    // Through one name, and seen through another.
    fs::write(at("target/dir/third"), "written").unwrap();
    assert_eq!(fs::read(at("target/again")).unwrap(), b"written");
    fs::remove_file(at("target/dir/o")).unwrap();
    assert_eq!(fs::metadata(at("target/again")).unwrap().nlink(), 2);
    results
}

#[test]
fn files_are_linked_as_with_the_default_jjfsd_and_stay_so_after_a_kill() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let mut seen = Vec::new();
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = crate::writing::with_an_ignored_file();
        let legacy = which == Which::Legacy;
        let begin = || match legacy {
            true => place.start(which, &server),
            false => start(&place, &server),
        };
        let mut jjfsd = begin();
        let results = link_all(&place.mount());
        let now = answers(&results) + &lines(&server, &place);
        jjfsd.kill().unwrap();
        drop(jjfsd);

        let jjfsd = begin();
        let after = contents(&place.mount());
        let names = ["target/again", "target/dir/third"].map(|name| place.mount().join(name));
        for name in &names {
            assert_eq!(after[name].0, b"written", "{which:?} {name:?}");
        }
        let [one, other] = names.map(|name| fs::metadata(name).unwrap());
        assert_eq!((one.ino(), one.nlink()), (other.ino(), 2), "{which:?}");
        if legacy {
            end_default(jjfsd);
        } else {
            stop_with(
                Left::Unchecked,
                &place,
                &mut command(&place, &server),
                jjfsd,
            );
        }
        seen.push(now);
    }
    both_as_recorded("names-that-are-linked", &seen[0], &seen[1]);
}
