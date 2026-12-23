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

//! What the state directory says of changed files. The linked tests ask that of
//! `staging`, `origins` and the inode store, which this workspace does without:
//! the overlay index has the path of every new and edited file, from its first
//! change on.

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use crate::control::ControlHandler as _;
use crate::filesystem::Filesystem as _;
use crate::overlay_index;
use crate::write_support::owner;
use crate::write_support_dirs::Mount;
use crate::write_support_dirs::file;

/// The bytes that the index has for each path.
fn recorded(m: &Mount) -> BTreeMap<String, Vec<u8>> {
    let overlay = m.env.state_dir.path().join("overlay");
    let records = overlay_index::load(&overlay.join("index")).unwrap();
    let bytes = |data: &str| std::fs::read(overlay.join("data").join(data)).unwrap();
    records
        .into_iter()
        .map(|(path, entry)| (path, bytes(&entry.data)))
        .collect()
}

fn of(entries: &[(&str, &[u8])]) -> BTreeMap<String, Vec<u8>> {
    let entries = entries.iter();
    entries
        .map(|(path, bytes)| ((*path).to_owned(), bytes.to_vec()))
        .collect()
}

fn data_files(m: &Mount) -> usize {
    let data = m.env.state_dir.path().join("overlay/data");
    std::fs::read_dir(data).unwrap().count()
}

/// The one file `name` in the state directory or in a `lost-*` of it.
fn find(state: &Path, name: &str) -> Option<PathBuf> {
    let lost = std::fs::read_dir(state).unwrap().filter_map(|entry| {
        let path = entry.unwrap().path();
        let is_lost = path.file_name()?.to_str()?.starts_with("lost-");
        is_lost.then_some(path)
    });
    let mut places = std::iter::once(state.to_owned()).chain(lost);
    places.find_map(|place| Some(place.join(name)).filter(|path| path.exists()))
}

/// What a person finds who follows the manifest by hand: the bytes of each path
/// that has some.
fn followed(state: &Path) -> BTreeMap<String, Vec<u8>> {
    let manifest = std::fs::read_to_string(find(state, "manifest").expect("a manifest")).unwrap();
    let mut found = BTreeMap::new();
    for line in manifest.lines().filter(|line| line.starts_with("file\t")) {
        let fields: Vec<_> = line.split('\t').collect();
        let [_, bytes, _, path] = fields[..] else {
            panic!("{line}");
        };
        let content = std::fs::read(state.join(bytes));
        found.insert(
            path.to_owned(),
            content.unwrap_or_else(|error| panic!("{line}: {error}")),
        );
    }
    found
}

fn changed() -> Mount {
    let m = Mount::fixture();
    m.write("a.txt", b"edited");
    m.write("src/new.rs", b"new");
    m.handler().snapshot().unwrap();
    m
}

const CHANGED: &[(&str, &[u8])] = &[("a.txt", b"edited"), ("src/new.rs", b"new")];

#[test]
fn the_manifest_leads_to_the_bytes_after_a_snapshot() {
    let m = changed();
    assert_eq!(followed(m.env.state_dir.path()), of(CHANGED));
}

/// The start puts the manifest into `lost-*`, and leaves the bytes.
#[test]
fn the_manifest_leads_to_the_bytes_after_a_stop_and_the_next_start() {
    let m = changed();
    let root = m.env.overlay.root_tree_id();
    let m = m.restart(root);
    assert_eq!(followed(m.env.state_dir.path()), of(CHANGED));
    assert_eq!(m.read("a.txt"), b"edited");
}

#[test]
fn the_manifest_leads_to_the_bytes_after_a_kill_and_the_next_start() {
    let m = changed();
    let root = m.env.overlay.root_tree_id();
    let m = m.crash(root);
    assert_eq!(followed(m.env.state_dir.path()), of(CHANGED));
    assert_eq!(m.read("src/new.rs"), b"new");
}

/// A stop that nobody took a snapshot for.
#[test]
fn the_manifest_of_the_count_at_a_stop_leads_to_the_bytes() {
    let m = Mount::fixture();
    m.write("src/new.rs", b"left");
    assert_eq!(m.handler().changed_entry_count().unwrap(), 1);
    let left = of(&[("src/new.rs", b"left")]);
    assert_eq!(followed(m.env.state_dir.path()), left);
}

#[test]
fn a_file_has_its_path_on_record_from_its_first_change_on() {
    let m = Mount::fixture();
    m.write("src/lib.rs", b"changed");
    m.write("src/new.rs", b"created");
    m.write("a\tb", b"tab");
    m.rename("src/new.rs", "moved.rs");
    let expected = [
        ("a\tb", &b"tab"[..]),
        ("moved.rs", b"created"),
        ("src/lib.rs", b"changed"),
    ];
    assert_eq!(recorded(&m), of(&expected));
}

#[test]
fn a_checkout_that_retires_a_change_forgets_its_record_and_no_other() {
    let m = Mount::fixture();
    m.write("a.txt", b"v2");
    let outcome = m.handler().snapshot().unwrap();
    m.write("later.rs", b"later");
    let cas = &m.env.cas;
    let root = cas.insert_tree(vec![file("a.txt", cas.insert_file(b"v2"))]);
    let generation = Some(outcome.snapshot_gen);
    m.handler().checkout(&root, generation).unwrap();
    assert_eq!(recorded(&m), of(&[("later.rs", b"later")]));

    m.write("a.txt", b"v3");
    let both = [("a.txt", &b"v3"[..]), ("later.rs", b"later")];
    assert_eq!(recorded(&m), of(&both));
}

/// The bytes of a removed file stay for who has it open, and go once the kernel
/// has forgotten it.
#[test]
fn the_bytes_of_a_removed_file_go_with_its_last_use() {
    let m = Mount::fixture();
    let (ino, fh) = m.open_write("a.txt");
    m.fs.write(owner(), ino, fh, 0, b"ALPHA").unwrap();
    m.unlink("a.txt");
    assert_eq!(recorded(&m), BTreeMap::new());
    m.fs.forget(ino, 1 << 32);
    m.fs.write(owner(), ino, fh, 5, b"!").unwrap();
    assert_eq!(m.fs.read(owner(), ino, fh, 0, 64).unwrap(), b"ALPHA!");
    assert_eq!(data_files(&m), 1);

    m.fs.release(owner(), ino, fh).unwrap();
    let start = Instant::now();
    while data_files(&m) > 0 {
        assert!(start.elapsed() < Duration::from_secs(10), "the bytes stay");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A broken jj-daemon is not asked by every lookup, and what it has mended is
/// there a second later.
#[test]
fn a_listing_that_never_ends_is_an_error_that_is_remembered_for_a_second() {
    let m = Mount::fixture();
    let src = m.ino("src");
    m.env.cas.repeat_page_token_at(Some("src"));
    let look = || m.fs.lookup(owner(), src, "lib.rs".as_ref());
    assert_eq!(look().unwrap_err().errno(), libc::EIO);
    let calls = m.env.cas.calls().read_tree;
    assert_eq!(look().unwrap_err().errno(), libc::EIO);
    assert_eq!(m.env.cas.calls().read_tree, calls);
    m.env.cas.repeat_page_token_at(None);
    std::thread::sleep(Duration::from_millis(1100));
    look().unwrap();
}
