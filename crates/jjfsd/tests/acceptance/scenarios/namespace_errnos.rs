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

//! Create, mkdir, unlink and rmdir, and the errno of each refusal: EEXIST,
//! ENOTEMPTY, EISDIR, ENOTDIR, ENOENT. Names made again as another kind (a
//! file that became a directory with a file in it, a directory that became a
//! symlink, a file that became a symlink and a symlink that became a file),
//! and what a snapshot then reports and makes of its base.

use std::fs;
use std::os::unix::fs::symlink;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn namespace_errnos() {
    harness::run("namespace_errnos", harness::MOUNT, |implementation| {
        let tree = Tree::new()
            .file("file", "f")
            .file("full/inner", "i")
            .file("to-link", "l")
            .symlink("was-link", "file");
        let mut subject = Subject::start(implementation, &tree);
        let at = |name: &str| subject.join(name);
        // A jj tree cannot hold an empty directory: the empty one is made
        // here.
        fs::create_dir(at("empty")).expect("mkdir an empty directory");
        // The creating calls below run in this process: expect the modes
        // its umask gives, whatever it is.
        let umask = observe::process_umask();

        // Create.
        fs::write(at("new"), "n").expect("create");
        check_eq!(
            observe::node(&at("new")).expect("new"),
            Node::file(observe::mode_under_umask(0o666, umask), "n"),
            "a created file gets 0666 less the umask"
        );
        check_eq!(
            observe::errno(
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(at("file"))
            ),
            Some(libc::EEXIST),
            "exclusive create of an existing file"
        );
        check_eq!(
            observe::errno(fs::File::create(at("empty"))),
            Some(libc::EISDIR),
            "create (truncate) of a directory"
        );
        check_eq!(
            observe::errno(fs::File::create(at("file/x"))),
            Some(libc::ENOTDIR),
            "create below a file"
        );
        check_eq!(
            observe::errno(fs::File::create(at("nowhere/x"))),
            Some(libc::ENOENT),
            "create in a missing directory"
        );

        // Mkdir.
        fs::create_dir(at("made")).expect("mkdir");
        check_eq!(
            observe::node(&at("made")).expect("made"),
            Node::dir(observe::mode_under_umask(0o777, umask)),
            "a made directory gets 0777 less the umask"
        );
        check_eq!(
            observe::errno(fs::create_dir(at("made"))),
            Some(libc::EEXIST),
            "mkdir of an existing directory"
        );
        check_eq!(
            observe::errno(fs::create_dir(at("file"))),
            Some(libc::EEXIST),
            "mkdir over a file"
        );
        check_eq!(
            observe::errno(fs::create_dir(at("file/x"))),
            Some(libc::ENOTDIR),
            "mkdir below a file"
        );
        check_eq!(
            observe::errno(fs::create_dir(at("nowhere/x"))),
            Some(libc::ENOENT),
            "mkdir in a missing directory"
        );
        fs::create_dir_all(at("a/b/c")).expect("mkdir -p");
        fs::write(at("a/b/c/leaf"), "l").expect("create deep");

        // The mode of a new name is the requested mode less the umask of the
        // creating process: create and make under two umasks, each in a child
        // process of its own.
        for child_umask in [0o022, 0o077] {
            let file = at(&format!("umask-{child_umask:04o}-file"));
            let dir = at(&format!("umask-{child_umask:04o}-dir"));
            observe::make_under_umask(child_umask, observe::Make::File, &file).expect("touch");
            observe::make_under_umask(child_umask, observe::Make::Dir, &dir).expect("mkdir");
            check_eq!(
                observe::node(&file).expect("file"),
                Node::file(observe::mode_under_umask(0o666, child_umask), ""),
                "a file created under umask {child_umask:04o}"
            );
            check_eq!(
                observe::node(&dir).expect("dir"),
                Node::dir(observe::mode_under_umask(0o777, child_umask)),
                "a directory made under umask {child_umask:04o}"
            );
            fs::remove_file(&file).expect("unlink the umask file");
            fs::remove_dir(&dir).expect("rmdir the umask dir");
        }

        // Unlink.
        check_eq!(
            observe::errno(fs::remove_file(at("empty"))),
            Some(libc::EISDIR),
            "unlink of a directory (the kernel refuses it before FUSE sees the call, so every \
             implementation passes)"
        );
        check_eq!(
            observe::errno(fs::remove_file(at("missing"))),
            Some(libc::ENOENT),
            "unlink of a missing name"
        );
        check_eq!(
            observe::errno(fs::remove_file(at("file/x"))),
            Some(libc::ENOTDIR),
            "unlink below a file"
        );
        fs::remove_file(at("file")).expect("unlink");
        check_eq!(
            observe::errno(fs::symlink_metadata(at("file"))),
            Some(libc::ENOENT),
            "an unlinked file"
        );

        // Rmdir.
        check_eq!(
            observe::errno(fs::remove_dir(at("full"))),
            Some(libc::ENOTEMPTY),
            "rmdir of a directory with a tracked entry"
        );
        check_eq!(
            observe::errno(fs::remove_dir(at("a"))),
            Some(libc::ENOTEMPTY),
            "rmdir of a directory with a new entry"
        );
        check_eq!(
            observe::errno(fs::remove_dir(at("new"))),
            Some(libc::ENOTDIR),
            "rmdir of a file"
        );
        check_eq!(
            observe::errno(fs::remove_dir(at("missing"))),
            Some(libc::ENOENT),
            "rmdir of a missing name"
        );
        fs::remove_dir(at("empty")).expect("rmdir of an empty directory");
        fs::remove_dir(at("made")).expect("rmdir of a made directory");
        fs::remove_file(at("full/inner")).expect("unlink the last entry");
        fs::remove_dir(at("full")).expect("rmdir once empty");
        check_eq!(
            observe::listing(subject.path()).expect("root"),
            [".jj", "a", "new", "to-link", "was-link"],
            "the root after the removals"
        );

        // A removed name can be made again, as another kind.
        fs::create_dir(at("file")).expect("mkdir over an unlinked file");
        fs::write(at("file/x"), "x").expect("a file in the directory that was a file");
        symlink("target", at("full")).expect("symlink over a removed directory");
        fs::remove_file(at("to-link")).expect("unlink a tracked file");
        symlink("file", at("to-link")).expect("symlink over an unlinked file");
        fs::remove_file(at("was-link")).expect("unlink a tracked symlink");
        fs::write(at("was-link"), "w").expect("a file over an unlinked symlink");

        let snapshot = subject.snapshot_full().expect("snapshot");
        check_eq!(
            snapshot.base_root,
            subject.root_id(&tree),
            "the snapshot's base is the tree the mount serves"
        );
        // The whole tree the snapshot makes of its base: the file that became
        // a directory is deleted before the file in it, and no empty
        // directory is left or named.
        check_eq!(
            subject.applied(&snapshot),
            Tree::new()
                .file("a/b/c/leaf", "l")
                .file("file/x", "x")
                .symlink("full", "target")
                .file("new", "n")
                .symlink("to-link", "file")
                .file("was-link", "w"),
            "the tree the snapshot makes of its base"
        );
        let changes = snapshot.changes;
        check_eq!(
            changes
                .iter()
                .map(|(path, change)| (path.as_str(), change))
                .collect::<Vec<_>>(),
            vec![
                (
                    "a/b/c/leaf",
                    &Change::File {
                        bytes: b"l".to_vec(),
                        executable: false
                    }
                ),
                ("file", &Change::Deleted),
                ("file/x", &Change::file("x")),
                (
                    "full",
                    &Change::Symlink {
                        target: "target".to_owned()
                    }
                ),
                (
                    "new",
                    &Change::File {
                        bytes: b"n".to_vec(),
                        executable: false
                    }
                ),
                ("to-link", &Change::symlink("file")),
                ("was-link", &Change::file("w")),
            ],
            "the snapshot"
        );
        subject.leaves_unretired_changes(
            "the names it made and replaced: a snapshot reported them, no checkout accepted them",
        );
    });
}
