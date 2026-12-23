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

//! The rules about names on their own, without a file system layer.

use std::collections::BTreeMap;
use std::ffi::OsStr;

use core_vfs::core_vfs::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use jjfsd::cas::TreeId;
use jjfsd::classify::OVERLAY_GENERATION;
use jjfsd::control::DirtySignal;
use jjfsd::name_rules::ChangeTable;
use jjfsd::name_rules::EntryChange;
use jjfsd::name_rules::Names;
use jjfsd::name_rules::Restored;
use jjfsd::name_rules::moves_links;
use jjfsd::name_rules::restored;
use jjfsd::overlay::Overlay;
use jjfsd::overlay_index::Persist;
use jjfsd::overlay_index::PersistKind;

const DIRECTORY: Option<FileType> = Some(FileType::Directory);
const FILE: Option<FileType> = Some(FileType::RegularFile);

const D: INodeNo = INodeNo::new(2);
const LINKED: INodeNo = INodeNo::new(3);

fn change(generation: u64, base_kind: Option<FileType>) -> EntryChange {
    EntryChange {
        generation,
        base_kind,
    }
}

fn name(name: &str) -> &OsStr {
    OsStr::new(name)
}

/// `*.o` and `.gitignore` are ignored, and no directory has a `.gitignore`. The
/// root has the directory `d`.
fn overlay(state_dir: &tempfile::TempDir) -> Overlay {
    let (signal, _) = DirtySignal::new();
    let overlay = Overlay::new(state_dir.path(), TreeId::new(vec![0]), signal).unwrap();
    overlay
        .classifier()
        .set_base_rules(b"*.o\n.gitignore\n".to_vec());
    overlay
        .classifier()
        .link_dir(D, INodeNo::ROOT, name("d").to_owned());
    for dir in [INodeNo::ROOT, D] {
        overlay.classifier().set_dir_gitignore(dir, None);
    }
    overlay
}

/// The root, read from the tree at `base_path`, with a tree that tracks
/// `tracked` and whose other paths are unknown if `known` is not set.
fn at_root<T>(
    overlay: &Overlay,
    base_path: Option<&str>,
    tracked: &str,
    known: bool,
    ask: impl FnOnce(&Names<'_>) -> T,
) -> T {
    ask(&Names {
        overlay,
        dir: Some(INodeNo::ROOT),
        base_path,
        tracks: &|path, _| known.then_some(path == tracked),
        reader: &|_, _| None,
    })
}

#[test]
fn a_change_remembers_what_the_base_has() {
    let state_dir = tempfile::tempdir().unwrap();
    let overlay = overlay(&state_dir);
    let mut table = ChangeTable::default();
    let entries = [
        ("a", D, FileType::Directory),
        ("b", LINKED, FileType::RegularFile),
    ];
    let entries = entries.map(|(entry, ino, kind)| (name(entry).to_owned(), ino, kind));
    table.capture_base(entries, overlay.classifier());
    assert_eq!(table.base_kind(name("a")), DIRECTORY);
    assert_eq!(table.base_kind(name("new")), None);

    table.record(name("a").to_owned(), change(1, DIRECTORY));
    table.record(name("new").to_owned(), change(2, None));
    table.restamp(name("a"), || 3);
    table.restamp(name("b"), || panic!("nothing changed there"));
    // What a snapshot hides needs no record, but the base's entry is gone.
    table.entry_demoted(name("new"), None, || panic!("nothing to record"));
    table.entry_demoted(name("b"), FILE, || 4);
    let changes: Vec<_> = table.changes().values().copied().collect();
    assert_eq!(changes, [change(3, DIRECTORY), change(4, FILE)]);

    let base = BTreeMap::from([(name("a").to_owned(), FileType::RegularFile)]);
    let kept = [
        ("a", change(3, FILE)),
        ("x.o", change(OVERLAY_GENERATION, None)),
    ];
    let kept = kept.map(|(entry, change)| (name(entry).to_owned(), change));
    table.rebase(base, BTreeMap::from(kept));
    assert_eq!(table.changes().len(), 1);
    assert_eq!(table.base_kind(name("a")), FILE);
    assert_eq!(table.base_kind(name("b")), None);
}

#[test]
fn a_name_is_ignored_only_if_nothing_tracks_it_for_certain() {
    let state_dir = tempfile::tempdir().unwrap();
    let overlay = overlay(&state_dir);
    let ignored = |base_path, known, entry, is_dir, base_kind| {
        at_root(&overlay, base_path, "tracked.o", known, |names| {
            names.is_ignored(name(entry), is_dir, base_kind)
        })
    };
    // Where the tree was read from, the base entries answer.
    assert!(ignored(Some(""), false, "x.o", false, None));
    assert!(!ignored(Some(""), false, "x.o", false, FILE));
    assert!(ignored(Some(""), false, "x.o", false, DIRECTORY));
    assert!(!ignored(Some(""), false, "x.o", true, DIRECTORY));
    assert!(!ignored(Some(""), false, "x.c", false, None));
    // Elsewhere the commit's tree does.
    for base_path in [None, Some("moved")] {
        assert!(ignored(base_path, true, "x.o", false, FILE));
        assert!(!ignored(base_path, true, "tracked.o", false, None));
        assert!(!ignored(base_path, false, "x.o", false, None));
    }
}

#[test]
fn hard_links_stay_among_the_ignored_names() {
    let state_dir = tempfile::tempdir().unwrap();
    let overlay = overlay(&state_dir);
    let bytes = overlay.new_ignored_path();
    std::fs::write(&bytes, "text").unwrap();
    let record = Persist {
        kind: PersistKind::File { executable: false },
        data: bytes.file_name().unwrap().to_str().unwrap().to_owned(),
        perm: Some(0o644),
    };
    let classifier = overlay.classifier();
    let file = FileType::RegularFile;
    let link = |ino, to| {
        at_root(&overlay, None, "tracked.o", true, |names| {
            names.check_link(name(to), ino, file, None)
        })
        .map_err(|error| error.errno())
    };
    let moves = |ino, kind, known, to| {
        assert!(moves_links(&overlay, ino, kind));
        at_root(&overlay, None, "tracked.o", known, |names| {
            names.check_links_move(name(to), ino, kind, None)
        })
        .map_err(|error| error.errno())
    };

    assert_eq!(link(LINKED, "y.o"), Err(libc::EPERM));
    classifier.mark_ignored(LINKED, D, name("x.o").to_owned(), record);
    assert!(!moves_links(&overlay, LINKED, file));
    assert!(!moves_links(&overlay, D, FileType::Directory));
    assert_eq!(link(LINKED, "y.o"), Ok(INodeNo::ROOT));
    for refused in ["y.c", "tracked.o", ".gitignore"] {
        assert_eq!(link(LINKED, refused), Err(libc::EPERM), "{refused}");
    }

    classifier.add_link(LINKED, INodeNo::ROOT, name("y.o").to_owned());
    assert_eq!(moves(LINKED, file, true, "z.o"), Ok(()));
    for refused in ["z.c", "tracked.o", ".gitignore"] {
        let moved = moves(LINKED, file, true, refused);
        assert_eq!(moved, Err(libc::EXDEV), "{refused}");
    }
    // A directory with one of the names in it: it stays ignored in there, but
    // only if the tree is known not to have it.
    let directory = FileType::Directory;
    assert_eq!(moves(D, directory, true, "e"), Ok(()));
    assert_eq!(moves(D, directory, false, "e"), Err(libc::EXDEV));
}

#[test]
fn a_record_gives_way_to_the_tree_but_its_bytes_do_not_vanish() {
    let file = PersistKind::File { executable: false };
    let (link, dir) = (PersistKind::Symlink, PersistKind::Dir);
    let plain = |kind, in_tree| restored(kind, in_tree, false, false);
    for kind in [&file, &link, &dir] {
        assert_eq!(plain(kind, None), Restored::Entry);
        assert_eq!(restored(kind, None, false, true), Restored::SetAside);
    }
    assert_eq!(plain(&file, Some(false)), Restored::Change);
    assert_eq!(plain(&file, Some(true)), Restored::SetAside);
    assert_eq!(plain(&link, Some(false)), Restored::SetAside);
    assert_eq!(plain(&dir, Some(true)), Restored::TreeDirectory);
    assert_eq!(plain(&dir, Some(false)), Restored::SetAside);
    // Another name has the same bytes.
    for in_tree in [true, false] {
        assert_eq!(
            restored(&file, Some(in_tree), true, false),
            Restored::ForgetRecord
        );
    }
    assert_eq!(restored(&file, None, true, false), Restored::Entry);
}
