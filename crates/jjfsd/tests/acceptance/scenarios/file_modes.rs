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

//! Permission bits: chmod through the mount on a tracked file, a new file's
//! creation mode, the executable bit that a snapshot reports, and the
//! errno of a chmod that cannot work.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::fs::PermissionsExt as _;

use crate::fixture::Tree;
use crate::harness;
use crate::harness::Implementation;
use crate::harness::check_eq;
use crate::observe;
use crate::observe::Node;
use crate::subject::Change;
use crate::subject::Subject;

#[test]
fn file_modes() {
    harness::run("file_modes", harness::MOUNT, |implementation| {
        let tree = Tree::new()
            .file("plain", "p")
            .executable("tool", "t")
            .file("other", "o")
            .file("dir/inner", "i");
        let mut subject = Subject::start(implementation, &tree);

        let set = |name: &str, mode: u32| {
            fs::set_permissions(subject.join(name), fs::Permissions::from_mode(mode))
        };

        set("plain", 0o755).expect("chmod +x");
        check_eq!(
            observe::node(&subject.join("plain")).expect("plain"),
            Node::file(0o755, "p"),
            "chmod to executable shows in the mount"
        );
        set("tool", 0o644).expect("chmod -x");
        check_eq!(
            observe::node(&subject.join("tool")).expect("tool"),
            Node::file(0o644, "t"),
            "chmod to plain shows in the mount"
        );
        set("other", 0o600).expect("chmod 600");
        // Keeping every permission bit as set is legacy characterization:
        // the contract is only the executable bit a snapshot reports.
        if implementation == Implementation::Legacy {
            check_eq!(
                observe::node(&subject.join("other")).expect("other"),
                Node::file(0o600, "o"),
                "a mode without execute bits is kept as set (legacy)"
            );
        }

        // A new file asks for 0777: it gets 0777 less the umask of the
        // creating process, and its executable bit follows from that.
        let fresh_mode = observe::mode_under_umask(0o777, observe::process_umask());
        let new = subject.join("fresh");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o777)
            .open(&new)
            .expect("create");
        check_eq!(
            observe::node(&new).expect("fresh"),
            Node::file(fresh_mode, ""),
            "a new file gets 0777 less the umask"
        );
        // Files made by `touch` (0666) in child processes under two umasks:
        // never executable, whatever the umask.
        let mut touched = BTreeMap::new();
        for child_umask in [0o022, 0o077] {
            let name = format!("touched-{child_umask:04o}");
            observe::make_under_umask(child_umask, observe::Make::File, &subject.join(&name))
                .expect("touch");
            check_eq!(
                observe::node(&subject.join(&name)).expect("touched"),
                Node::file(observe::mode_under_umask(0o666, child_umask), ""),
                "a file touched under umask {child_umask:04o}"
            );
            touched.insert(name, Change::file(""));
        }

        check_eq!(
            observe::errno(set("missing", 0o644)),
            Some(libc::ENOENT),
            "chmod of a missing name"
        );

        // What a snapshot reports: the changed executable bits and the new
        // files; a chmod that keeps the executable bit (`other`) is no change.
        let snapshot = subject.snapshot_full().expect("snapshot");
        check_eq!(
            snapshot.base_root,
            subject.root_id(&tree),
            "the snapshot's base is the tree the mount serves"
        );
        let mut expected = BTreeMap::from([
            (
                "fresh".to_owned(),
                Change::File {
                    bytes: Vec::new(),
                    executable: fresh_mode & 0o111 != 0,
                },
            ),
            ("plain".to_owned(), Change::executable("p")),
            ("tool".to_owned(), Change::file("t")),
        ]);
        expected.extend(touched);
        check_eq!(snapshot.changes, expected, "the snapshot");
        subject.leaves_unretired_changes("the changes of the snapshot, which no checkout accepted");
    });
}
