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

//! What a checkout does with each entry, decided over nodes that no dispatcher
//! serves, with trees that may not be here.

mod memory_nodes;

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;

use core_vfs::core_vfs::error::VfsResult;
use core_vfs_reimpl::types::INodeNo;
use jjfsd::backends::jj_directory::JjNotHydrated;
use jjfsd::cas::FileId;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::checkout::Merge;
use jjfsd::checkout::TreeEntries;
use jjfsd::checkout::TreeSource;
use jjfsd::local_file::JjFileState;
use jjfsd::nodes::Nodes as _;
use memory_nodes::Directory;
use memory_nodes::Memory;
use memory_nodes::Node;
use memory_nodes::at;
use memory_nodes::id;
use memory_nodes::tree;

const ROOT: INodeNo = INodeNo::ROOT;

/// The trees that are here. Keeps the paths it was asked for in vain.
#[derive(Default)]
struct Trees {
    here: BTreeMap<TreeId, TreeEntries>,
    missed: Vec<String>,
}

impl TreeSource for Trees {
    fn entries(&mut self, path: &str, tree_id: &TreeId) -> VfsResult<Option<TreeEntries>> {
        let entries = self.here.get(tree_id).cloned();
        if entries.is_none() {
            self.missed.push(path.to_owned());
        }
        Ok(entries)
    }
}

impl Trees {
    fn add(&mut self, name: &str, entries: &[(&str, TreeEntryKind)]) {
        let entries = entries.iter().cloned();
        let entries = entries.map(|(name, kind)| (name.to_owned(), kind));
        self.here.insert(tree(name), entries.collect());
    }
}

fn file(name: &str) -> TreeEntryKind {
    TreeEntryKind::File {
        file_id: FileId::new(id(name)),
        executable: false,
        size: None,
    }
}

fn directory(name: &str) -> TreeEntryKind {
    let tree_id = tree(name);
    TreeEntryKind::Tree { tree_id }
}

/// Everything in the directory `ino`: a clean file as its id, a changed one as
/// its bytes.
fn shown(memory: &mut Memory, ino: INodeNo, path: &str) -> Vec<String> {
    let mut all = Vec::new();
    for (name, child, _) in memory.children(ino).unwrap() {
        let path = format!("{path}{}", name.display());
        let what = match &memory.nodes[&child] {
            Node::File(file) => match file.state() {
                JjFileState::Clean { file_id, .. } => {
                    String::from_utf8_lossy(file_id.as_bytes()).into_owned()
                }
                JjFileState::Dirty { staging, .. } => {
                    format!("changed: {}", std::fs::read_to_string(staging).unwrap())
                }
            },
            Node::Unread(tree) => {
                format!(
                    "unread {}",
                    String::from_utf8_lossy(tree.tree_id.as_bytes())
                )
            }
            Node::Directory(_) => {
                all.push(format!("{path}/"));
                all.extend(shown(memory, child, &format!("{path}/")));
                continue;
            }
            Node::Failed(_) | Node::Symlink(_) => "?".to_owned(),
        };
        all.push(format!("{path} {what}"));
    }
    all
}

/// One of everything, and the generation of the snapshot before the last
/// change (to `later`).
fn workspace() -> (Memory, u64) {
    let mut memory = Memory::new("");
    memory.put(ROOT, "same", Memory::clean_file("same"));
    memory.put(ROOT, "other", Memory::clean_file("other"));
    memory.put(ROOT, "gone", Memory::clean_file("gone"));
    memory.put(ROOT, "unread", Node::Unread(at("unread")));
    memory.put(ROOT, "failed", Node::Failed(at("failed")));
    let ignored = memory.dirty_file("ignored");
    let ignored = memory.put(ROOT, "ignored", ignored);
    memory.ignore(ROOT, "ignored", ignored);
    let read = Directory {
        base: Some(at("read")),
        ..Directory::default()
    };
    let read = memory.put(ROOT, "read", Node::Directory(read));
    memory.put(read, "inner", Memory::clean_file("inner"));
    memory.put(ROOT, "empty", Node::Directory(Directory::default()));
    memory.changed(ROOT, "empty", None);
    let committed = memory.dirty_file("committed");
    memory.put(ROOT, "committed", committed);
    let keep = memory.overlay.current_generation();
    let later = memory.dirty_file("later");
    memory.put(ROOT, "later", later);
    (memory, keep)
}

fn target() -> Trees {
    let mut trees = Trees::default();
    trees.add(
        "target",
        &[
            ("same", file("same")),
            ("other", file("other 2")),
            ("new", file("new")),
            ("unread", directory("unread 2")),
            ("failed", directory("failed")),
            ("read", directory("read 2")),
            ("committed", file("committed 2")),
            ("later", file("later 2")),
        ],
    );
    trees.add("read 2", &[("inner", file("inner 2"))]);
    trees
}

const MERGED: [&str; 11] = [
    "committed committed 2",
    "empty/",
    "failed unread failed",
    "ignored changed: ignored",
    "later changed: later",
    "new new",
    "other other 2",
    "read/",
    "read/inner inner 2",
    "same same",
    "unread unread unread 2",
];

#[test]
fn a_checkout_takes_the_new_tree_and_keeps_what_changed_since_the_snapshot() {
    let (mut memory, keep) = workspace();
    let numbers = ["same", "other", "read", "committed"];
    let before = numbers.map(|name| memory.child(ROOT, name));
    let (overlay, mut trees, paths) = (memory.overlay.clone(), target(), HashSet::new());

    let mut merge = Merge::new(&mut memory, &mut trees, &overlay, keep, &paths);
    assert!(merge.prepare(&tree("target")).unwrap());
    merge.publish(&tree("target"), HashMap::new()).unwrap();
    drop(merge);

    assert_eq!(shown(&mut memory, ROOT, ""), MERGED);
    // A name goes on naming the node that the kernel knows.
    assert_eq!(numbers.map(|name| memory.child(ROOT, name)), before);
    // What was never read needs no tree.
    assert_eq!(trees.missed, [""; 0]);
}

/// Both directories have the tree that they have in the new root, and only one
/// is as in it.
#[test]
fn a_directory_without_changes_is_looked_through_once() {
    let mut memory = Memory::new("");
    let mut read = |parent, path: &str| {
        let (_, name) = path.rsplit_once('/').unwrap_or(("", path));
        let base = JjNotHydrated {
            origin_path: path.to_owned(),
            tree_id: tree(name),
        };
        let directory = Directory {
            base: Some(base),
            ..Directory::default()
        };
        let ino = memory.put(parent, name, Node::Directory(directory));
        memory.put(ino, "file", Memory::clean_file("file"));
        ino
    };
    let still = read(ROOT, "still");
    let below = read(still, "still/below");
    let touched = read(ROOT, "touched");
    let deep = read(touched, "touched/deep");
    let committed = memory.dirty_file("committed");
    memory.put(deep, "committed", committed);
    let keep = memory.overlay.current_generation();
    let later = memory.dirty_file("later");
    memory.put(deep, "later", later);

    let mut trees = Trees::default();
    trees.add(
        "target",
        &[
            ("still", directory("still")),
            ("touched", directory("touched")),
        ],
    );
    let deep_tree = ("deep", directory("deep"));
    trees.add("touched", &[("file", file("file")), deep_tree]);
    let names = ["committed", "file", "later"];
    trees.add("deep", &names.map(|name| (name, file(name))));
    let (overlay, paths) = (memory.overlay.clone(), HashSet::new());
    let mut merge = Merge::new(&mut memory, &mut trees, &overlay, keep, &paths);
    assert!(merge.prepare(&tree("target")).unwrap());
    merge.publish(&tree("target"), HashMap::new()).unwrap();
    drop(merge);
    // Once for changes, and once for what could not be read.
    for dir in [still, below] {
        let listed = memory.listed.iter().filter(|listed| **listed == dir);
        assert_eq!(listed.count(), 2);
    }
    assert_eq!(
        shown(&mut memory, touched, ""),
        [
            "deep/",
            "deep/committed committed",
            "deep/file file",
            "deep/later changed: later",
            "file file",
        ]
    );
}

#[test]
fn a_checkout_whose_trees_are_not_here_changes_nothing() {
    let (mut memory, keep) = workspace();
    let more = Directory {
        base: Some(at("more")),
        ..Directory::default()
    };
    memory.put(ROOT, "more", Node::Directory(more));
    let before = shown(&mut memory, ROOT, "");
    let (overlay, paths) = (memory.overlay.clone(), HashSet::new());
    let mut trees = Trees::default();
    let prepare = |memory: &mut Memory, trees: &mut Trees| {
        let mut merge = Merge::new(memory, trees, &overlay, keep, &paths);
        let ready = merge.prepare(&tree("target")).unwrap();
        if !ready {
            let refused = merge.publish(&tree("target"), HashMap::new());
            assert!(refused.is_err());
        }
        ready
    };

    assert!(!prepare(&mut memory, &mut trees));
    assert_eq!(std::mem::take(&mut trees.missed), [""]);

    // All that this level needs is asked for at once.
    trees = target();
    let read = trees.here.remove(&tree("read 2")).unwrap();
    let root = trees.here.get_mut(&tree("target")).unwrap();
    root.insert("more".to_owned(), directory("more 2"));
    assert!(!prepare(&mut memory, &mut trees));
    assert_eq!(std::mem::take(&mut trees.missed), ["more", "read"]);
    assert_eq!(shown(&mut memory, ROOT, ""), before);

    trees.here.insert(tree("read 2"), read);
    trees.add("more 2", &[]);
    assert!(prepare(&mut memory, &mut trees));
    assert_eq!(shown(&mut memory, ROOT, ""), before);
}

#[test]
fn a_path_to_keep_becomes_an_ignored_file_or_leaves_nothing_behind() {
    let (mut memory, _) = workspace();
    memory
        .contents
        .insert(FileId::new(id("gone")), b"its bytes".to_vec());
    let (overlay, mut trees) = (memory.overlay.clone(), target());
    let keep = overlay.current_generation();
    let paths = HashSet::from(["gone".to_owned()]);
    let copies = overlay.new_ignored_path();
    let copies = || {
        let listed = std::fs::read_dir(copies.parent().unwrap()).unwrap();
        listed.count()
    };
    let before = copies();

    let mut merge = Merge::new(&mut memory, &mut trees, &overlay, keep, &paths);
    assert!(merge.prepare(&tree("target")).unwrap());
    assert_eq!(copies(), before + 1);
    drop(merge);
    assert_eq!(copies(), before);

    let mut merge = Merge::new(&mut memory, &mut trees, &overlay, keep, &paths);
    assert!(merge.prepare(&tree("target")).unwrap());
    merge.publish(&tree("target"), HashMap::new()).unwrap();
    drop(merge);
    let shown = shown(&mut memory, ROOT, "");
    assert!(
        shown.contains(&"gone changed: its bytes".to_owned()),
        "{shown:?}"
    );
    let gone = memory.child(ROOT, "gone");
    assert!(overlay.classifier().is_ignored_node(gone));
    assert_eq!(copies(), before + 1);
}
