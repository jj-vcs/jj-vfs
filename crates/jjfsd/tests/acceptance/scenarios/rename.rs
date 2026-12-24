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

//! Rename: a file, a file over an existing one, a directory, a name into
//! another directory, and the refusals (a directory into its own subtree,
//! a directory over a file, a file over a directory, a missing source).

use std::collections::BTreeMap;
use std::fs;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn rename() {
    harness::run("rename", harness::MOUNT, |implementation| {
        let tree = Tree::new()
            .file("a", "A")
            .file("b", "B")
            .file("c", "C")
            .file("tree/one", "1")
            .file("tree/sub/two", "2")
            .file("other/x", "x");
        let mut subject = Subject::start(implementation, &tree);
        let at = |name: &str| subject.join(name);
        // A jj tree cannot hold an empty directory, so the empty one is made
        // here, by this process: its mode is 0777 less this process's umask.
        fs::create_dir(at("hole")).expect("mkdir an empty directory");
        let hole_mode = observe::mode_under_umask(0o777, observe::process_umask());

        fs::rename(at("a"), at("a2")).expect("rename a file");
        check_eq!(
            observe::errno(fs::symlink_metadata(at("a"))),
            Some(libc::ENOENT),
            "the old name is gone"
        );
        check_eq!(
            fs::read(at("a2")).expect("read"),
            b"A",
            "the file under its new name"
        );

        fs::rename(at("b"), at("c")).expect("rename over an existing file");
        check_eq!(
            fs::read(at("c")).expect("read"),
            b"B",
            "the target now has the source"
        );
        check_eq!(
            observe::errno(fs::symlink_metadata(at("b"))),
            Some(libc::ENOENT),
            "the source of a rename over a file is gone"
        );

        fs::rename(at("a2"), at("other/moved")).expect("rename into another directory");
        check_eq!(
            fs::read(at("other/moved")).expect("read"),
            b"A",
            "the file in the other directory"
        );

        fs::rename(at("tree"), at("tree2")).expect("rename a directory");
        check_eq!(
            fs::read(at("tree2/sub/two")).expect("read"),
            b"2",
            "the contents of a renamed directory"
        );
        check_eq!(
            observe::errno(fs::symlink_metadata(at("tree"))),
            Some(libc::ENOENT),
            "the old directory name is gone"
        );
        fs::rename(at("hole"), at("tree2/hole")).expect("rename an empty directory");

        // Refusals. The kernel answers the first four (a directory into itself
        // or below itself, a directory over a file, a file over a directory)
        // before FUSE sees the call, so every implementation passes them.
        check_eq!(
            observe::errno(fs::rename(at("tree2"), at("tree2/sub/inside"))),
            Some(libc::EINVAL),
            "a directory into its own subtree"
        );
        check_eq!(
            observe::errno(fs::rename(at("tree2"), at("tree2/new"))),
            Some(libc::EINVAL),
            "a directory into itself"
        );
        check_eq!(
            observe::errno(fs::rename(at("tree2"), at("c"))),
            Some(libc::ENOTDIR),
            "a directory over a file"
        );
        check_eq!(
            observe::errno(fs::rename(at("c"), at("tree2"))),
            Some(libc::EISDIR),
            "a file over a directory"
        );
        check_eq!(
            observe::errno(fs::rename(at("other"), at("tree2"))),
            Some(libc::ENOTEMPTY),
            "a directory over a non-empty directory"
        );
        check_eq!(
            observe::errno(fs::rename(at("nothing"), at("elsewhere"))),
            Some(libc::ENOENT),
            "a missing source"
        );
        check_eq!(
            observe::errno(fs::rename(at("c"), at("nowhere/c"))),
            Some(libc::ENOENT),
            "a missing target directory"
        );
        check_eq!(
            observe::errno(fs::rename(at("c"), at("c/below"))),
            Some(libc::ENOTDIR),
            "a target below a file"
        );

        // A rename of a directory onto an empty one replaces it.
        fs::create_dir(at("empty-target")).expect("mkdir");
        fs::rename(at("other"), at("empty-target")).expect("directory over an empty directory");
        check_eq!(
            fs::read(at("empty-target/moved")).expect("read"),
            b"A",
            "the directory that replaced an empty one"
        );

        check_eq!(
            observe::walk(subject.path()).expect("walk"),
            BTreeMap::from([
                ("c".to_owned(), Node::file(0o644, "B")),
                ("empty-target".to_owned(), Node::dir(0o755)),
                ("empty-target/moved".to_owned(), Node::file(0o644, "A")),
                ("empty-target/x".to_owned(), Node::file(0o644, "x")),
                ("tree2".to_owned(), Node::dir(0o755)),
                ("tree2/hole".to_owned(), Node::dir(hole_mode)),
                ("tree2/one".to_owned(), Node::file(0o644, "1")),
                ("tree2/sub".to_owned(), Node::dir(0o755)),
                ("tree2/sub/two".to_owned(), Node::file(0o644, "2")),
            ]),
            "the tree after the renames"
        );

        let snapshot = subject.snapshot_full().expect("snapshot");
        check_eq!(
            snapshot.base_root,
            subject.root_id(&tree),
            "the snapshot's base is the tree the mount serves"
        );
        // "No empty directories": the empty directory, made and then moved,
        // is not in the snapshot, at either name or below.
        let empty_named: Vec<&String> = snapshot
            .entries
            .iter()
            .map(|(path, _)| path)
            .filter(|path| {
                ["hole", "tree2/hole"]
                    .iter()
                    .any(|empty| *path == empty || path.starts_with(&format!("{empty}/")))
            })
            .collect();
        check_eq!(
            empty_named,
            Vec::<&String>::new(),
            "entries naming the empty directory"
        );
        let changes = &snapshot.changes;
        check_eq!(
            changes.get("c"),
            Some(&Change::File {
                bytes: b"B".to_vec(),
                executable: false
            }),
            "the snapshot of a rename over a file"
        );
        check_eq!(
            changes.get("b"),
            Some(&Change::Deleted),
            "the renamed source"
        );
        check_eq!(changes.get("a"), Some(&Change::Deleted), "the moved source");
        // Each moved directory is its original subtree by id, with the
        // entries renamed into it on top; no intermediate name (`a2`,
        // `other/moved`) is reported.
        check_eq!(
            *changes,
            BTreeMap::from([
                ("a".to_owned(), Change::Deleted),
                ("b".to_owned(), Change::Deleted),
                ("c".to_owned(), Change::file("B")),
                (
                    "empty-target".to_owned(),
                    Change::tree(subject.root_id(&tree.subtree("other")))
                ),
                ("empty-target/moved".to_owned(), Change::file("A")),
                ("other".to_owned(), Change::Deleted),
                ("tree".to_owned(), Change::Deleted),
                (
                    "tree2".to_owned(),
                    Change::tree(subject.root_id(&tree.subtree("tree")))
                ),
            ]),
            "the snapshot after the renames"
        );
        check_eq!(
            subject.applied(&snapshot),
            Tree::new()
                .file("c", "B")
                .file("empty-target/moved", "A")
                .file("empty-target/x", "x")
                .file("tree2/one", "1")
                .file("tree2/sub/two", "2"),
            "the tree the snapshot makes of its base: every moved subtree complete"
        );
        subject.leaves_unretired_changes("the renames, which no checkout accepted");
    });
}
