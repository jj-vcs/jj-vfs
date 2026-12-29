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

//! What the walks pass over: nothing that somebody has changed.

use super::*;

/// The merge looks into a directory whose tree stays, but leaves it alone.
#[test]
fn a_change_after_the_snapshot_stays_where_the_tree_does_not_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with(dir.path(), |cas| vec![file(cas, "same", b"old same")]);
    files.write("a", 0, b"new");
    let taken = files.snapshot().unwrap();
    assert_eq!(files.reported(&taken), map([("a", "new a")]));
    files.write("dir/b", 0, b"NEW");
    files.write("same", 0, b"NEW");
    let root = files.tree(&[("a", "new a"), ("same", "old same")], &[("b", "old b")]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    let expected = map([("dir/b", "NEW b"), ("same", "NEW same")]);
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), expected);
    drop(files);
    let files = Files::start_with(dir.path(), |cas| vec![file(cas, "same", b"old same")]);
    files.overlay.set_root_tree_id(root);
    let after = files.snapshot().unwrap();
    assert_eq!(files.reported(&after), expected);
}

/// The snapshot has the change, so the checkout of a commit without it takes it
/// away, although the directory has the same tree in both.
#[test]
fn a_change_goes_with_its_commit_where_the_tree_does_not_change() {
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start(dir.path());
    files.write("dir/b", 0, b"NEW");
    let taken = files.snapshot().unwrap();
    assert_eq!(files.reported(&taken), map([("dir/b", "NEW b")]));
    let root = files.tree(&[("a", "other")], &[("b", "old b")]);
    files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    assert_eq!(files.content("a"), "other");
    assert_eq!(files.content("dir/b"), "old b");
    assert!(files.snapshot().unwrap().entries.is_empty());
}

/// What each commit has is what the snapshots before it have reported. In the
/// end that must be the last write to every file.
#[test]
fn no_write_is_left_out_while_snapshots_and_checkouts_go_on() {
    const WRITERS: usize = 4;
    const FILES: usize = 6;
    const WRITES: usize = 60;
    let name = |n: usize| format!("f{n}");
    let dir = tempfile::tempdir().unwrap();
    let files = Files::start_with(dir.path(), |cas| {
        let tree_id = cas.insert_tree((0..FILES).map(|n| file(cas, &name(n), b"-----")).collect());
        let deep = TreeEntry {
            name: "deep".to_owned(),
            kind: TreeEntryKind::Tree { tree_id },
        };
        let top = (0..FILES).map(|n| file(cas, &name(n), b"-----"));
        top.chain([deep]).collect()
    });
    let paths: Vec<String> = (0..FILES)
        .flat_map(|n| [name(n), format!("deep/{}", name(n))])
        .collect();
    let mut committed: BTreeMap<String, String> = paths
        .iter()
        .map(|path| (path.clone(), "-----".to_owned()))
        .collect();
    let commit = |committed: &mut BTreeMap<String, String>| {
        let taken = files.snapshot().unwrap();
        committed.extend(files.reported(&taken));
        let entries = |below: &str| -> Vec<TreeEntry> {
            let all = committed.iter();
            let here = all.filter_map(|(path, content)| Some((path.strip_prefix(below)?, content)));
            here.filter(|(name, _)| !name.contains('/'))
                .map(|(name, content)| file(files.cas(), name, content.as_bytes()))
                .collect()
        };
        let sub = |name: &str, entries| TreeEntry {
            name: name.to_owned(),
            kind: TreeEntryKind::Tree {
                tree_id: files.cas().insert_tree(entries),
            },
        };
        let mut root = entries("");
        root.push(sub("deep", entries("deep/")));
        root.push(file(files.cas(), "a", b"old a"));
        root.push(sub("dir", vec![file(files.cas(), "b", b"old b")]));
        let root = files.cas().insert_tree(root);
        files.checkout(&root, Some(taken.snapshot_gen)).unwrap();
    };
    std::thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|writer| {
                // Each has files of its own, so it knows what was last.
                let own: Vec<_> = paths.iter().skip(writer).step_by(WRITERS).collect();
                let files = &files;
                scope.spawn(move || {
                    for n in 0..WRITES {
                        let path = own[n % own.len()];
                        files.write(path, 0, format!("{writer} {n:03}").as_bytes());
                    }
                })
            })
            .collect();
        while !writers.iter().all(|writer| writer.is_finished()) {
            commit(&mut committed);
        }
    });
    commit(&mut committed);
    for (index, path) in paths.iter().enumerate() {
        let (writer, own) = (index % WRITERS, paths.len() / WRITERS);
        let last = (0..WRITES).rfind(|n| n % own == index / WRITERS).unwrap();
        let expected = format!("{writer} {last:03}");
        assert_eq!(committed[path], expected, "{path} in the commit");
        assert_eq!(files.content(path), expected, "{path} here");
    }
    assert!(files.snapshot().unwrap().entries.is_empty());
}
