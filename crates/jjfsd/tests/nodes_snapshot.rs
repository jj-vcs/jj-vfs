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

//! What a snapshot reports, decided over nodes that no dispatcher serves.

mod memory_nodes;

use core_vfs::core_vfs::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use jjfsd::backends::jj_symlink::JjSymlinkState;
use jjfsd::classify::OVERLAY_GENERATION;
use jjfsd::control::ChangedEntryKind;
use jjfsd::nodes::Nodes as _;
use jjfsd::snapshot::Found;
use jjfsd::snapshot::reclassify;
use jjfsd::snapshot::walk;
use memory_nodes::Directory;
use memory_nodes::Memory;
use memory_nodes::Node;
use memory_nodes::at;
use memory_nodes::tree;

const ROOT: INodeNo = INodeNo::ROOT;
const FILE: Option<FileType> = Some(FileType::RegularFile);
const DIRECTORY: Option<FileType> = Some(FileType::Directory);

fn snapshot(memory: &mut Memory) -> Found {
    let overlay = memory.overlay.clone();
    walk(memory, Some(&overlay), true).unwrap()
}

/// `path what`, for each reported entry; a file with the bytes to upload.
fn reported(found: &Found) -> Vec<String> {
    let entries = found.entries.iter().enumerate();
    entries
        .map(|(index, entry)| {
            let what = match &entry.kind {
                ChangedEntryKind::File { .. } => {
                    let upload = found.uploads.iter().find(|upload| upload.index == index);
                    upload.map_or("clean".to_owned(), |upload| {
                        std::fs::read_to_string(&upload.pin).unwrap()
                    })
                }
                ChangedEntryKind::Symlink { target } => format!("-> {target}"),
                ChangedEntryKind::Tree { tree_id } => {
                    format!("tree {}", String::from_utf8_lossy(tree_id.as_bytes()))
                }
                ChangedEntryKind::Deleted => "deleted".to_owned(),
            };
            format!("{} {what}", entry.repo_path)
        })
        .collect()
}

#[test]
fn the_walk_reports_what_changed_and_nothing_else() {
    let mut memory = Memory::new("");
    let local = JjSymlinkState::Local {
        target: "there".to_owned(),
        generation: 1,
    };
    let edited = memory.dirty_file("edited");
    memory.put(ROOT, "edited", edited);
    memory.put(ROOT, "same", Memory::clean_file("same"));
    // Nobody looked it up, so the store does not have it.
    let unseen = memory.put(ROOT, "unseen", Memory::clean_file("unseen"));
    memory.nodes.remove(&unseen);
    memory.changed(ROOT, "gone", FILE);
    memory.changed(ROOT, "came and went", None);
    memory.put(ROOT, "link", Node::Symlink(local));
    memory.changed(ROOT, "link", None);
    // Directories that moved here: one never read, one with a change in it.
    memory.put(ROOT, "moved", Node::Unread(at("moved")));
    memory.changed(ROOT, "moved", None);
    // A read that failed is no reason to lose the directory.
    memory.put(ROOT, "failed", Node::Failed(at("failed")));
    memory.changed(ROOT, "failed", None);
    let read = Directory {
        base: Some(at("read")),
        ..Directory::default()
    };
    let read = memory.put(ROOT, "read", Node::Directory(read));
    memory.changed(ROOT, "read", None);
    memory.changed(read, "x", FILE);
    // A new directory where the tree had something.
    let new = memory.put(ROOT, "new", Node::Directory(Directory::default()));
    memory.changed(ROOT, "new", DIRECTORY);
    let inside = memory.dirty_file("inside");
    memory.put(new, "file", inside);
    memory.put(new, "empty", Node::Directory(Directory::default()));

    let found = snapshot(&mut memory);
    assert_eq!(
        reported(&found),
        [
            "edited edited",
            "failed tree failed",
            "gone deleted",
            "link -> there",
            "moved tree moved",
            "new deleted",
            "new/file inside",
            "read tree read",
            "read/x deleted",
        ]
    );
    assert_eq!(found.staging.len(), 2);

    let overlay = memory.overlay.clone();
    let dry = walk(&mut memory, Some(&overlay), false).unwrap();
    assert_eq!(dry.entries, found.entries);
    assert!(dry.uploads.is_empty());
}

/// Most nodes are as in the base, and the walk passes over them. These differ
/// from those only by what is in them.
#[test]
fn a_change_below_a_name_without_one_is_reported() {
    let mut memory = Memory::new("*.o\n");
    let read = Directory {
        base: Some(at("read")),
        ..Directory::default()
    };
    let read = memory.put(ROOT, "read", Node::Directory(read));
    for dir in [ROOT, read] {
        let local = JjSymlinkState::Local {
            target: "there".to_owned(),
            generation: 1,
        };
        memory.put(dir, "link", Node::Symlink(local));
        let edited = memory.dirty_file("edited");
        memory.put(dir, "file", edited);
        memory.put(dir, "same", Memory::clean_file("same"));
        memory.put(dir, "same.o", Memory::clean_file("same"));
    }
    // The rules ignore it, and no tree has it for certain: it goes, and so
    // does what the base had there.
    let untracked = memory.dirty_file("untracked");
    let untracked = memory.put(read, "untracked.o", untracked);
    let listing = memory.trees.get_mut(&tree("root")).unwrap();
    listing.insert("read".to_owned(), Some(tree("read")));
    memory.trees.insert(tree("read"), Default::default());
    let found = snapshot(&mut memory);
    assert_eq!(
        reported(&found),
        [
            "file edited",
            "link -> there",
            "read/file edited",
            "read/link -> there",
            "read/untracked.o deleted",
        ]
    );
    assert!(memory.overlay.classifier().is_ignored_node(untracked));
}

/// The rules ignore both files, and both came without anybody asking them (a
/// rename, a rule that changed).
#[test]
fn an_ignored_change_leaves_the_snapshot_only_if_nothing_tracks_it_for_certain() {
    let mut memory = Memory::new("*.o\n");
    let new = memory.dirty_file("new");
    let new = memory.put(ROOT, "new.o", new);
    memory.changed(ROOT, "new.o", None);
    let tracked = memory.dirty_file("tracked");
    memory.put(ROOT, "tracked.o", tracked);
    let listing = memory.trees.get_mut(&tree("root")).unwrap();
    listing.insert("tracked.o".to_owned(), None);

    // Without the tree both could be tracked.
    memory.missing.insert(memory_nodes::id("root"));
    let found = snapshot(&mut memory);
    assert_eq!(reported(&found), ["new.o new", "tracked.o tracked"]);
    assert!(!memory.missed.take().is_empty());

    memory.missing.clear();
    let found = snapshot(&mut memory);
    assert_eq!(reported(&found), ["tracked.o tracked"]);
    assert!(memory.overlay.classifier().is_ignored_node(new));
    let new = memory.file(new).unwrap().unwrap();
    assert_eq!(new.generation(), Some(OVERLAY_GENERATION));
    assert!(memory.dir_mut(ROOT).table.changes().is_empty());
}

#[test]
fn a_committed_file_at_an_ignored_name_moves_only_with_its_content() {
    let mut memory = Memory::new("*.o\n");
    let file = memory.put(ROOT, "x.o", Memory::clean_file("old"));
    memory.changed(ROOT, "x.o", None);
    assert_eq!(reported(&snapshot(&mut memory)), ["x.o clean"]);

    let content = b"committed".to_vec();
    memory
        .contents
        .insert(jjfsd::cas::FileId::new(memory_nodes::id("old")), content);
    assert!(snapshot(&mut memory).entries.is_empty());
    let mut bytes = [0; 9];
    let file = memory.file(file).unwrap().unwrap();
    assert_eq!(file.read_dirty(0, &mut bytes).unwrap(), 9);
    assert_eq!(&bytes, b"committed");
}

#[test]
fn entries_that_the_rules_show_now_become_changes() {
    let mut memory = Memory::new("*.o\n*.p\n");
    let shown = memory.dirty_file("shown");
    let shown = memory.put(ROOT, "shown.p", shown);
    memory.ignore(ROOT, "shown.p", shown);
    // One file with two names, of which one stays ignored.
    let linked = memory.dirty_file("linked");
    let linked = memory.put(ROOT, "linked.o", linked);
    memory.ignore(ROOT, "linked.o", linked);
    let overlay = memory.overlay.clone();
    let entry = (linked, FileType::RegularFile);
    memory
        .dir_mut(ROOT)
        .entries
        .insert("linked.p".into(), entry);
    overlay
        .classifier()
        .add_link(linked, ROOT, "linked.p".into());
    assert!(snapshot(&mut memory).entries.is_empty());

    overlay.classifier().set_base_rules(b"*.o\n".to_vec());
    // Without the tree nothing is certain: they stay hidden, and it is asked
    // again.
    memory.missing.insert(memory_nodes::id("root"));
    reclassify(&mut memory, &overlay).unwrap();
    assert!(overlay.classifier().reclassify_pending());
    assert!(overlay.classifier().is_ignored_node(shown));

    memory.missing.clear();
    reclassify(&mut memory, &overlay).unwrap();
    assert!(!overlay.classifier().reclassify_pending());
    // So the checkout after the snapshot retires it.
    let shown = memory.file(shown).unwrap().unwrap();
    assert_ne!(shown.generation(), Some(OVERLAY_GENERATION));
    let found = snapshot(&mut memory);
    assert_eq!(reported(&found), ["linked.p linked", "shown.p shown"]);
    assert_eq!(memory.child(ROOT, "linked.o"), linked);
    assert_ne!(memory.child(ROOT, "linked.p"), linked);
}
