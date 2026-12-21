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

//! Namespace edits while a snapshot is being captured: renames between the
//! walk and the acknowledgement. The snapshot holds what the walk saw; the
//! renames are announced again, take a later generation, and survive the
//! acknowledgement of the first snapshot to show in the next one.
//!
//! The renames cover the cases that touch several directories at once: a
//! dirty file renamed in its parent (the file the walk just uploaded under
//! its old name), a file moved between two parents, and new files in two
//! directories.

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use crate::fixture::workspace_tree;
use crate::harness;
use crate::harness::check;
use crate::harness::check_eq;
use crate::observe;
use crate::subject::Change;
use crate::subject::Subject;

const WAIT: Duration = Duration::from_secs(5);

#[test]
fn rename_during_capture() {
    harness::run("rename_during_capture", harness::MOUNT, |implementation| {
        let tree = workspace_tree();
        let mut subject = Subject::start(implementation, &tree);

        fs::write(subject.join("a.txt"), "before").unwrap();
        check!(subject.wait_dirty(WAIT), "the write was not announced");
        subject.take_dirty_notices();

        // The upload is complete and its reply held: the walk has finished.
        let upload = subject.fake().write_reply.arm();
        let pending = subject.begin_snapshot();
        let release = upload
            .recv_timeout(Duration::from_secs(60))
            .expect("the fake received the complete upload");
        fs::rename(subject.join("a.txt"), subject.join("b.txt")).expect("rename of a.txt");
        fs::rename(subject.join("src/lib.rs"), subject.join("src/deep/lib.rs"))
            .expect("move between two parents");
        fs::write(subject.join("c.txt"), "root new").unwrap();
        fs::write(subject.join("src/d.txt"), "src new").unwrap();
        let held = !release.is_closed();
        drop(release);
        check!(
            held,
            "the renames must finish while the upload reply is held"
        );
        let snapshot = subject.finish_snapshot(pending).expect("snapshot");

        check_eq!(
            snapshot.changes,
            BTreeMap::from([("a.txt".to_owned(), Change::file("before"))]),
            "the snapshot holds what the walk saw, none of the renames"
        );
        check!(
            subject.wait_dirty(WAIT),
            "the renames during the capture were not announced again"
        );
        check_eq!(
            observe::listing(&subject.join("src")).unwrap(),
            ["d.txt", "deep", "local.env", "main.rs"],
            "src after the move"
        );
        check_eq!(
            observe::listing(&subject.join("src/deep")).unwrap(),
            ["lib.rs", "x"],
            "src/deep after the move"
        );
        check_eq!(
            fs::read(subject.join("b.txt")).ok(),
            Some(b"before".to_vec()),
            "the renamed file"
        );
        check_eq!(
            observe::errno(fs::symlink_metadata(subject.join("a.txt"))),
            Some(libc::ENOENT),
            "the old name"
        );

        // Acknowledging the snapshot retires what it saw, not the renames.
        let committed = tree.clone().file("a.txt", "before");
        subject.accept(&snapshot, &committed).expect("accept");
        check_eq!(
            observe::listing(subject.path()).unwrap(),
            [".gitignore", ".jj", "b.txt", "c.txt", "link", "src"],
            "the renames survive the acknowledgement"
        );
        let next = subject.snapshot_full().expect("next snapshot");
        check_eq!(
            next.base_root,
            subject.root_id(&committed),
            "the new base root"
        );
        check!(
            next.generation > snapshot.generation,
            "the renames land in a later generation: {} after {}",
            next.generation,
            snapshot.generation
        );
        check_eq!(
            subject.applied(&next),
            committed
                .clone()
                .without("a.txt")
                .file("b.txt", "before")
                .file("c.txt", "root new")
                .file("src/d.txt", "src new")
                .without("src/lib.rs")
                .file("src/deep/lib.rs", "lib"),
            "the tree the next snapshot makes of its base"
        );
        // Recorded from the legacy implementation.
        check_eq!(
            next.changes,
            BTreeMap::from([
                ("a.txt".to_owned(), Change::Deleted),
                ("b.txt".to_owned(), Change::file("before")),
                ("c.txt".to_owned(), Change::file("root new")),
                ("src/d.txt".to_owned(), Change::file("src new")),
                ("src/deep/lib.rs".to_owned(), Change::file("lib")),
                ("src/lib.rs".to_owned(), Change::Deleted),
            ]),
            "the next snapshot carries every rename and write"
        );

        // Acknowledging that one leaves nothing behind.
        let renamed = subject.applied(&next);
        subject.accept(&next, &renamed).expect("accept the next");
        let clean = subject
            .snapshot()
            .expect("snapshot after the second accept");
        check!(clean.is_empty(), "nothing left to snapshot: {clean:?}");
    });
}
