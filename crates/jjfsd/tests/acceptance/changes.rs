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

//! The entries of a `SnapshotResult` as jjfsd sent them, checked against the
//! protocol's ordering rules before anything is derived from them.
//!
//! The rules, from `jjfsd.proto` ("Snapshot semantics" and
//! `SnapshotResult.entries`): entries apply in order; an entry for a
//! directory (`Tree`, or `Deleted` there) comes before the entries below it;
//! a `File`, `Symlink` or `Tree` entry replaces whatever is at its path,
//! recursively, so a `File` or `Symlink` may also follow the entries below
//! its path that it replaces (`rm d/x; rmdir d; ln -s t d`); and when a file
//! or symlink became a directory, `Deleted` at that path comes before the
//! entries below it. The protocol says nothing about the order of entries
//! that are not above or below each other, so nothing here depends on it,
//! and it does not forbid two entries at one path (`Deleted`, then a `Tree`
//! that replaces it), which apply in order like any others.
//!
//! The paths follow the protocol's path rules (`jjfsd.proto`, "Paths"):
//! relative, `/`-separated, no leading or trailing `/`, no `.` or `..`
//! component, and `.jj` reserved. jj-daemon refuses a whole snapshot that
//! breaks them, so [`check_paths`] does too. It also refuses an empty
//! component (`a//b`), a NUL and a `.git` component, which jj-daemon refuses
//! as well (stock jj never records `.git` or `.jj` at any depth).
//!
//! [`check_order`] enforces the rules on the entries alone; [`apply`] plays
//! them on a base tree, which also catches entries below a file of the base
//! and a `Tree` entry of an empty tree ("No empty directories: jj trees
//! cannot hold them"; only the fake's store can hold one).
//! Tree ids stay opaque: only the fake jj-daemon's store says what they hold.

use std::collections::BTreeMap;

use crate::fixture::Entry;
use crate::subject::Change;

/// Whether `path` is strictly below `ancestor`.
fn is_below(path: &str, ancestor: &str) -> bool {
    path.len() > ancestor.len()
        && path.starts_with(ancestor)
        && path.as_bytes()[ancestor.len()] == b'/'
}

/// The strict ancestors of `path`, outermost first.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(index, _)| &path[..index])
}

/// What is wrong with `path` as a snapshot entry's path, if anything.
fn path_fault(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        return Some("is empty");
    }
    if path.contains('\0') {
        return Some("holds a NUL");
    }
    if path.starts_with('/') {
        return Some("is absolute");
    }
    if path.ends_with('/') {
        return Some("ends with a slash");
    }
    for component in path.split('/') {
        match component {
            "" => return Some("has an empty component"),
            "." | ".." => return Some("has a `.` or `..` component"),
            _ => {}
        }
    }
    None
}

/// Checks the paths of `entries` against the protocol's path rules. A
/// reserved name (`.jj`, `.git`) is its own error, whose text holds
/// "reports a reserved name", so that a scenario can mark it as a known red.
pub fn check_paths(entries: &[(String, Change)]) -> Result<(), String> {
    let mut reserved = Vec::new();
    for (index, (path, _)) in entries.iter().enumerate() {
        if let Some(fault) = path_fault(path) {
            return Err(format!(
                "the snapshot's entry {index} at {path:?} {fault}; jj-daemon refuses the whole \
                 snapshot for a path that breaks the protocol's path rules"
            ));
        }
        if path.split('/').any(|name| name == ".jj" || name == ".git") {
            reserved.push(path.as_str());
        }
    }
    if reserved.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "the snapshot reports a reserved name jj-daemon refuses: {reserved:?}"
        ))
    }
}

/// Checks `entries`, in the order jjfsd sent them, against the protocol's
/// ordering rules, after [`check_paths`] has accepted their paths. The error
/// names the entries that break one.
pub fn check_order(entries: &[(String, Change)]) -> Result<(), String> {
    check_paths(entries)?;
    for (later_index, (later, later_change)) in entries.iter().enumerate() {
        // A file or symlink replaces whatever is at its path, recursively,
        // so it may come after the entries it replaces; only a `Tree` or
        // `Deleted`, an entry for a directory, must come before them.
        let for_a_directory = matches!(later_change, Change::Tree { .. } | Change::Deleted);
        for (earlier_index, (earlier, _)) in entries[..later_index].iter().enumerate() {
            if for_a_directory && is_below(earlier, later) {
                return Err(format!(
                    "entry {later_index} at {later:?} comes after entry {earlier_index} at \
                     {earlier:?} below it; an entry for a directory comes before the entries \
                     below it"
                ));
            }
        }
        for ancestor in ancestors(later) {
            let last_there = entries[..later_index]
                .iter()
                .enumerate()
                .rev()
                .find(|(_, (path, _))| path == ancestor);
            if let Some((index, (_, Change::File { .. } | Change::Symlink { .. }))) = last_there {
                return Err(format!(
                    "entry {later_index} at {later:?} is below the file or symlink that entry \
                     {index} put at {ancestor:?}; a file or symlink that became a directory needs \
                     Deleted at its path before the entries below it"
                ));
            }
        }
    }
    Ok(())
}

/// The changes by path that `entries` leave, once [`check_order`] has
/// accepted them: as applying them in order does, an entry replaces an
/// earlier one at its path and drops the earlier ones below it.
pub fn by_path(entries: &[(String, Change)]) -> BTreeMap<String, Change> {
    let mut changes = BTreeMap::new();
    for (path, change) in entries {
        changes.retain(|name: &String, _| !is_below(name, path));
        changes.insert(path.clone(), change.clone());
    }
    changes
}

/// Plays `entries` in order on `base` (a tree by path, as
/// [`crate::fixture::Tree`] holds it), reading moved subtrees with
/// `read_tree`, which gives `None` for an id the store does not know.
/// Returns the resulting tree, or why the entries cannot apply: also for a
/// path [`check_paths`] refuses, and for a `Deleted` where nothing is. The
/// entries are changes relative to the base, and a deletion of nothing is no
/// change: it says that jjfsd and jj-daemon do not have the same base.
pub fn apply(
    mut tree: BTreeMap<String, Entry>,
    entries: &[(String, Change)],
    read_tree: impl Fn(&[u8]) -> Option<BTreeMap<String, Entry>>,
) -> Result<BTreeMap<String, Entry>, String> {
    check_paths(entries)?;
    for (index, (path, change)) in entries.iter().enumerate() {
        for ancestor in ancestors(path) {
            match tree.get(ancestor) {
                Some(Entry::File { .. } | Entry::Symlink { .. }) => {
                    return Err(format!(
                        "entry {index} at {path:?} is below a file or symlink at {ancestor:?} \
                         that no earlier entry deleted"
                    ));
                }
                Some(Entry::EmptyDir) if !matches!(change, Change::Deleted) => {
                    tree.remove(ancestor);
                }
                _ => {}
            }
        }
        let before = tree.len();
        tree.retain(|name, _| name != path && !is_below(name, path));
        if matches!(change, Change::Deleted) && tree.len() == before {
            return Err(format!(
                "entry {index} deletes {path:?}, where neither the base nor an earlier entry has \
                 anything"
            ));
        }
        match change {
            Change::File { bytes, executable } => {
                tree.insert(
                    path.clone(),
                    Entry::File {
                        bytes: bytes.clone(),
                        executable: *executable,
                    },
                );
            }
            Change::Symlink { target } => {
                tree.insert(
                    path.clone(),
                    Entry::Symlink {
                        target: target.clone(),
                    },
                );
            }
            Change::Tree { id } => {
                let subtree = read_tree(id).ok_or_else(|| {
                    format!(
                        "entry {index} at {path:?} names tree {:?}, which jj-daemon does not have",
                        id.escape_ascii().to_string()
                    )
                })?;
                if subtree.is_empty() {
                    return Err(format!(
                        "entry {index} at {path:?} names an empty tree; jj trees cannot hold an \
                         empty directory, so a snapshot never carries one"
                    ));
                }
                for (name, entry) in subtree {
                    tree.insert(format!("{path}/{name}"), entry);
                }
            }
            Change::Deleted => {}
        }
    }
    Ok(tree)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deleted(path: &str) -> (String, Change) {
        (path.to_owned(), Change::Deleted)
    }

    fn file(path: &str, bytes: &str) -> (String, Change) {
        (path.to_owned(), Change::file(bytes))
    }

    fn tree(path: &str, id: &str) -> (String, Change) {
        (path.to_owned(), Change::tree(id.as_bytes()))
    }

    fn leaf(bytes: &str) -> Entry {
        Entry::File {
            bytes: bytes.as_bytes().to_vec(),
            executable: false,
        }
    }

    /// The subtrees in the store: `t1`, holding `x`, and `empty`, which
    /// holds nothing (only a fake can store it).
    fn store(id: &[u8]) -> Option<BTreeMap<String, Entry>> {
        match id {
            b"t1" => Some(BTreeMap::from([("x".to_owned(), leaf("x"))])),
            b"empty" => Some(BTreeMap::new()),
            _ => None,
        }
    }

    #[test]
    fn a_file_replaced_by_a_directory_deletes_first() {
        let entries = [deleted("a"), file("a/x", "new")];
        assert_eq!(check_order(&entries), Ok(()));
        let base = BTreeMap::from([("a".to_owned(), leaf("old"))]);
        assert_eq!(
            apply(base, &entries, store),
            Ok(BTreeMap::from([("a/x".to_owned(), leaf("new"))]))
        );
    }

    #[test]
    fn a_path_may_repeat_when_a_tree_replaces_a_deletion() {
        let entries = [deleted("a"), tree("a", "t1"), file("a/y", "y")];
        assert_eq!(check_order(&entries), Ok(()));
        assert_eq!(
            by_path(&entries),
            BTreeMap::from([tree("a", "t1"), file("a/y", "y")])
        );
        let base = BTreeMap::from([("a".to_owned(), leaf("old"))]);
        assert_eq!(
            apply(base, &entries, store),
            Ok(BTreeMap::from([
                ("a/x".to_owned(), leaf("x")),
                ("a/y".to_owned(), leaf("y")),
            ]))
        );
    }

    #[test]
    fn a_directory_entry_after_an_entry_below_it_is_refused() {
        let reversed = [file("a/x", "new"), deleted("a")];
        assert!(
            check_order(&reversed)
                .unwrap_err()
                .contains("comes after entry 0")
        );
        let repeated = [deleted("a"), file("a/x", "new"), deleted("a")];
        assert!(
            check_order(&repeated)
                .unwrap_err()
                .contains("comes after entry 1")
        );
    }

    #[test]
    fn an_entry_below_a_reported_file_is_refused() {
        let entries = [file("a", "file"), file("a/x", "new")];
        assert!(check_order(&entries).unwrap_err().contains("needs Deleted"));
        let deleted_again = [file("a", "file"), deleted("a"), file("a/x", "new")];
        assert_eq!(check_order(&deleted_again), Ok(()));
    }

    fn symlink(path: &str, target: &str) -> (String, Change) {
        (path.to_owned(), Change::symlink(target))
    }

    /// `rm d/x; rmdir d; ln -s t d`: a symlink replaces whatever is at its
    /// path, so it may follow the entries below it that it replaces.
    #[test]
    fn a_symlink_or_file_after_entries_below_it_replaces_them() {
        let entries = [deleted("d/x"), symlink("d", "t")];
        assert_eq!(check_order(&entries), Ok(()));
        assert_eq!(by_path(&entries), BTreeMap::from([symlink("d", "t")]));
        let base = BTreeMap::from([("d/x".to_owned(), leaf("x"))]);
        assert_eq!(
            apply(base, &entries, store),
            Ok(BTreeMap::from([(
                "d".to_owned(),
                Entry::Symlink {
                    target: "t".to_owned()
                }
            )]))
        );
        let file_over = [file("d/y", "y"), file("d", "file")];
        assert_eq!(check_order(&file_over), Ok(()));
        assert_eq!(by_path(&file_over), BTreeMap::from([file("d", "file")]));
    }

    /// What a later file replaces is gone from [`by_path`] too, also when a
    /// deletion before it made room for a directory.
    #[test]
    fn by_path_drops_what_a_later_file_replaces() {
        let entries = [deleted("a"), file("a/x", "x"), file("a", "file")];
        assert_eq!(check_order(&entries), Ok(()));
        assert_eq!(by_path(&entries), BTreeMap::from([file("a", "file")]));
        let base = BTreeMap::from([("a".to_owned(), leaf("old"))]);
        assert_eq!(
            apply(base, &entries, store),
            Ok(BTreeMap::from([("a".to_owned(), leaf("file"))]))
        );
    }

    /// A tree or a deletion is an entry for a directory: it may not follow
    /// the entries below it, whatever they are.
    #[test]
    fn a_tree_or_deletion_after_entries_below_it_is_refused() {
        for later in [deleted("d"), tree("d", "t1")] {
            for earlier in [deleted("d/x"), file("d/x", "x"), symlink("d/x", "t")] {
                let entries = [earlier.clone(), later.clone()];
                assert!(
                    check_order(&entries).is_err_and(|error| error.contains("comes after entry 0")),
                    "{entries:?}"
                );
            }
        }
    }

    #[test]
    fn an_entry_below_a_base_file_needs_a_deletion() {
        let base = BTreeMap::from([("a".to_owned(), leaf("old"))]);
        let error = apply(base, &[file("a/x", "new")], store).unwrap_err();
        assert!(error.contains("no earlier entry deleted"), "{error}");
    }

    /// jj trees cannot hold an empty directory, so no snapshot names one.
    #[test]
    fn a_tree_entry_of_an_empty_tree_is_refused() {
        let error = apply(BTreeMap::new(), &[tree("a", "empty")], store).unwrap_err();
        assert!(error.contains("empty directory"), "{error}");
    }

    /// jj-daemon refuses a whole snapshot with any of these entries (the
    /// protocol's path rules, and `.git`/`.jj` at any depth, which stock jj
    /// never records), so a snapshot that carries one must not pass here.
    #[test]
    fn entries_jj_daemon_refuses_are_refused() {
        for path in [
            "",
            "/abs",
            "a/",
            "a//b",
            "./a",
            "a/../b",
            ".jj/x",
            ".git/HEAD",
            "sub/.git/config",
            "sub/.jj/x",
            "nul\0byte",
        ] {
            assert!(
                check_order(&[file(path, "x")]).is_err(),
                "{path:?} was accepted"
            );
        }
    }

    #[test]
    fn a_reserved_name_is_reported_as_such() {
        let error = check_paths(&[file("sub/.git/config", "x")]).unwrap_err();
        assert!(error.contains("reports a reserved name"), "{error}");
        let error = check_paths(&[file("a//b", "x")]).unwrap_err();
        assert!(!error.contains("reports a reserved name"), "{error}");
    }

    #[test]
    fn ordinary_paths_pass_the_path_rules() {
        let entries = [
            file("a", "x"),
            tree("d", "t1"),
            file("d/.gitignore", "x"),
            file(".jjignore", "x"),
            file("sub/.github/w", "x"),
        ];
        assert_eq!(check_paths(&entries), Ok(()));
    }

    /// A deletion of nothing, also of what an earlier entry deleted already.
    #[test]
    fn a_deletion_of_nothing_is_refused() {
        let base = || BTreeMap::from([("d/x".to_owned(), leaf("x"))]);
        for entries in [
            vec![deleted("gone")],
            vec![deleted("d"), deleted("d/x")],
            vec![deleted("d/x/y")],
        ] {
            assert!(apply(base(), &entries, store).is_err(), "{entries:?}");
        }
        assert_eq!(apply(base(), &[deleted("d")], store), Ok(BTreeMap::new()));
        let empty = BTreeMap::from([("e".to_owned(), Entry::EmptyDir)]);
        assert_eq!(apply(empty, &[deleted("e")], store), Ok(BTreeMap::new()));
    }

    #[test]
    fn apply_refuses_the_paths_jj_daemon_refuses() {
        for path in ["", ".jj/x", ".jj", "a//b", "/abs"] {
            let applied = apply(BTreeMap::new(), &[file(path, "x")], store);
            assert!(applied.is_err(), "{path:?} was applied");
        }
    }

    #[test]
    fn an_unknown_tree_id_is_refused() {
        let error = apply(BTreeMap::new(), &[tree("a", "t2")], store).unwrap_err();
        assert!(error.contains("does not have"), "{error}");
    }
}
