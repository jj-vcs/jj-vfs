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

use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::extensions::Extensions;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::types::TimeOrNow;
use core_vfs::core_vfs::vfs_core::LookupResult;

use super::super::test_support::*;
use super::super::*;
use super::*;
use crate::cas::TreeEntry;
use crate::cas::TreeEntryKind;
use crate::cas::WorkspaceRef;
use crate::marker_tree::workspace_toml;

const ROOT: InodeId = InodeId::ROOT;

/// A workspace with a marker, whose tree has a `.jj` of its own.
fn marked() -> Fixture {
    let config = MarkerConfig {
        daemon_socket: "/run/jj/daemon.sock".into(),
        workspace: WorkspaceRef::new("repo", "ws"),
    };
    tree_fixture_with(Arc::new(RealClock), None, Some(&config), |fake| {
        let committed = |name: &str| TreeEntry {
            name: name.to_owned(),
            kind: TreeEntryKind::File {
                file_id: fake.insert_file(b"committed"),
                executable: false,
                size: Some(9),
            },
        };
        vec![committed(".jj"), committed("a")]
    })
}

impl Fixture {
    /// The inode at `path` below the root, which jj-daemon has listed.
    fn at(&self, path: &str) -> InodeId {
        path.split('/').fold(ROOT, |parent, name| {
            match ready(self.workspace.lookup(&self.op, parent, name.as_ref())) {
                Ok(LookupResult::Found(entry)) => entry.attr.ino,
                _ => panic!("{path} is not there"),
            }
        })
    }

    fn listed(&self, ino: InodeId) -> Vec<(InodeId, String)> {
        let fh = FileHandle::new(0);
        let entries = ready(self.workspace.readdir(&self.op, ino, fh, 0, 100)).unwrap();
        let entries = entries.into_iter();
        entries
            .map(|e| (e.ino, e.name.into_string().unwrap()))
            .collect()
    }
}

fn load_root(f: &Fixture) {
    let flags = OpenFlags::new(libc::O_RDONLY);
    pending(f.workspace.opendir(&f.op, ROOT, flags))
        .run()
        .unwrap();
}

#[test]
fn the_root_shows_the_marker_instead_of_a_committed_one() {
    let f = marked();
    load_root(&f);
    let marker = f.at(".jj");
    let names: Vec<_> = f.listed(ROOT).into_iter().map(|(_, name)| name).collect();
    assert_eq!(names, [".", "..", ".jj", "a"]);
    assert_eq!(f.listed(ROOT)[2].0, marker);
    let listed = f.listed(marker);
    assert_eq!(listed[..2], [(marker, ".".into()), (ROOT, "..".into())]);
    // The numbers that are listed are the ones a lookup finds.
    for (ino, name) in &listed[2..] {
        assert_eq!(f.at(&format!(".jj/{name}")), *ino);
    }

    let (ws, op) = (&f.workspace, &f.op);
    let target = ready(ws.readlink(op, f.at(".jj/daemon.sock"))).unwrap();
    assert_eq!(target, "/run/jj/daemon.sock");
    let expected = workspace_toml(&WorkspaceRef::new("repo", "ws"));
    for (path, content) in [
        (".jj/working_copy/type", "jj_daemon"),
        (".jj/working_copy/workspace", &expected),
        (".jj/repo/store/type", "jj_daemon"),
    ] {
        let ino = f.at(path);
        let attr = ready(ws.getattr(op, ino)).unwrap().attr;
        assert_eq!((attr.size, attr.perm), (content.len() as u64, 0o444));
        let fh = ws.open(op, ino, OpenFlags::new(libc::O_RDONLY)).unwrap().fh;
        assert_eq!(
            ready(ws.read(op, ino, fh, 0, 4096)).unwrap(),
            content.as_bytes()
        );
        assert_eq!(
            ready(ws.read(op, ino, fh, 3, 2)).unwrap(),
            &content.as_bytes()[3..5]
        );
        assert_eq!(ready(ws.read(op, ino, fh, 4096, 1)).unwrap(), b"");
        ws.release(op, ino, fh).unwrap();
    }
    // jj-daemon was asked for the root and nothing else.
    assert_eq!(f.daemon.fake.call_log().len(), 1);
}

/// `jj` finds the workspace by it, also when jj-daemon does not answer.
#[test]
fn the_marker_is_found_without_the_root_tree() {
    let f = marked();
    let marker = f.at(".jj");
    f.at(".jj/working_copy/type");
    assert_eq!(f.daemon.fake.call_log().len(), 0);
    load_root(&f);
    assert_eq!(f.at(".jj"), marker);
    assert_eq!(f.listed(ROOT)[2].0, marker);
}

/// The name is reserved, as with the legacy backends. A `.jj` below the root is
/// an ordinary name.
#[test]
fn a_committed_marker_is_hidden_without_a_marker_too() {
    let f = tree_fixture(|fake| {
        let committed = |name: &str| TreeEntry {
            name: name.to_owned(),
            kind: TreeEntryKind::File {
                file_id: fake.insert_file(b"committed"),
                executable: false,
                size: Some(9),
            },
        };
        let below = TreeEntry {
            name: "sub".to_owned(),
            kind: TreeEntryKind::Tree {
                tree_id: fake.insert_tree(vec![committed(".jj")]),
            },
        };
        vec![committed(".jj"), committed("a"), below]
    });
    load_root(&f);
    let names: Vec<_> = f.listed(ROOT).into_iter().map(|(_, name)| name).collect();
    assert_eq!(names, [".", "..", "a", "sub"]);
    let found = ready(f.workspace.lookup(&f.op, ROOT, ".jj".as_ref()));
    assert!(matches!(found, Ok(LookupResult::NotFound { .. })));
    let below = pending(f.workspace.lookup(&f.op, f.at("sub"), ".jj".as_ref())).run();
    assert!(matches!(below, Ok(LookupResult::Found(_))));
}

/// No state is found for them, so nothing takes them for files of the tree.
#[test]
fn the_nodes_of_the_marker_are_no_tree_nodes() {
    let f = marked();
    load_root(&f);
    for path in [".jj", ".jj/working_copy/type", ".jj/daemon.sock"] {
        assert!(f.states.node(f.at(path)).is_none(), "{path}");
    }
    assert!(f.states.node(f.at("a")).is_some());
}

#[test]
fn every_change_in_the_marker_is_eperm() {
    let f = marked();
    load_root(&f);
    let eperm = |result: VfsResult<()>| {
        assert_eq!(result.unwrap_err().errno(), libc::EPERM);
    };
    for path in [".jj", ".jj/repo/store"] {
        f.with_directory(f.at(path), |directory, context| {
            let (old, new): (&OsStr, &OsStr) = ("type".as_ref(), "new".as_ref());
            let kind = FileType::RegularFile;
            eperm(directory.add_child(context, new.into(), ROOT, kind));
            eperm(directory.remove_child(context, old).map(drop));
            let mode = FileType::RegularFile.to_mode(0o644);
            eperm(directory.mknod(context, new, mode).map(drop));
            eperm(directory.mkdir(context, new, 0o755).map(drop));
            eperm(directory.symlink(context, new, old).map(drop));
            let set = directory.setattr(context, None, None, None, None, Some(0o777));
            eperm(set.map(drop));
        });
    }
    let file = f.at(".jj/working_copy/type");
    for flags in [libc::O_WRONLY, libc::O_RDWR, libc::O_RDONLY | libc::O_TRUNC] {
        let opened = f.workspace.open(&f.op, file, OpenFlags::new(flags));
        eperm(opened.map(drop));
    }
}

#[test]
fn a_store_that_has_a_root_is_refused() {
    let f = marked();
    let taken = f.states.taken();
    let config = MarkerConfig {
        daemon_socket: "/other".into(),
        workspace: WorkspaceRef::new("repo", "ws"),
    };
    let tree = TreeDirectory {
        tree_id: f.daemon.fake.insert_tree(vec![]),
        origin_path: String::new(),
    };
    let again = f.states.publish_root(tree, Some(&config), &f.op.user);
    assert_eq!(again.unwrap_err().errno(), libc::EIO);
    assert_eq!(f.states.taken(), taken);
}

/// Other programs know these names.
#[test]
fn the_marker_has_these_entries_and_no_others() {
    fn walk(f: &Fixture, path: &str, found: &mut Vec<String>) {
        for (_, name) in f.listed(f.at(path)).into_iter().skip(2) {
            let path = format!("{path}/{name}");
            let attr = ready(f.workspace.getattr(&f.op, f.at(&path)));
            let is_directory = attr.unwrap().attr.kind == FileType::Directory;
            found.push(path.clone());
            if is_directory {
                walk(f, &path, found);
            }
        }
    }
    let f = marked();
    load_root(&f);
    let mut found = Vec::new();
    walk(&f, ".jj", &mut found);
    found.sort();
    let expected = [
        ".jj/daemon.sock",
        ".jj/repo",
        ".jj/repo/store",
        ".jj/repo/store/type",
        ".jj/working_copy",
        ".jj/working_copy/type",
        ".jj/working_copy/workspace",
    ];
    assert_eq!(found, expected);
}

/// `chmod`, `truncate` and `touch` need no handle.
#[test]
fn a_node_of_the_marker_keeps_its_attributes_and_content() {
    let f = marked();
    load_root(&f);
    let (ws, op) = (&f.workspace, &f.op);
    let file = f.at(".jj/working_copy/type");
    let changes = [
        AttrChanges {
            size: Some(0),
            ..Default::default()
        },
        AttrChanges {
            perm: Some(0o777),
            ..Default::default()
        },
        AttrChanges {
            mtime: Some(TimeOrNow::Now),
            ..Default::default()
        },
    ];
    for change in changes {
        let set = ready(ws.setattr(op, file, None, change));
        assert_eq!(set.unwrap_err().errno(), libc::EPERM);
    }
    let made = ready(ws.mkdir(op, f.at(".jj/working_copy"), "x".as_ref(), 0o755));
    assert_eq!(made.unwrap_err().errno(), libc::EPERM);
    let inode = f.store.get_inode(file).unwrap();
    let mut inode = inode.lock().unwrap();
    let InodeKind::File { backend, .. } = &mut inode.inode_kind else {
        panic!("not a file");
    };
    let clock = RealClock;
    let extensions = Extensions::empty();
    let context = FsContext {
        user_context: op.user,
        origin: op.origin,
        inode_store: &f.store,
        clock: &clock,
        extensions: &extensions,
        rt: f.runtime.handle(),
    };
    let written = backend.write(&context, None, 0, b"x");
    assert_eq!(written.unwrap_err().errno(), libc::EPERM);
}
