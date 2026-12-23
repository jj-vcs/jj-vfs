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

//! The `manifest` and `origins` files that name the staging files' paths,
//! so a user can put back by hand what a crashed jjfsd left in `lost-*`.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use jjfsd::control::ControlHandler as _;
use write_support_dirs::Mount;

/// The lines of `file` in the state directory without its comments; empty
/// if it is missing.
fn lines(m: &Mount, file: &str) -> Vec<String> {
    match std::fs::read_to_string(m.env.state_dir.path().join(file)) {
        Ok(text) => text
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(str::to_owned)
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("{file}: {error}"),
    }
}

/// The content of the staging file a manifest or origins line names.
fn staged(m: &Mount, name: &str) -> Vec<u8> {
    std::fs::read(m.env.state_dir.path().join(name)).unwrap()
}

/// The staging file of the `origins` line that ends with `kind_and_path`.
fn origin_of(m: &Mount, kind_and_path: &str) -> String {
    lines(m, "origins")
        .into_iter()
        .find_map(|line| {
            let (staging, rest) = line.split_once('\t')?;
            (rest == kind_and_path).then(|| staging.to_owned())
        })
        .unwrap_or_else(|| panic!("no origin {kind_and_path:?} in {:?}", lines(m, "origins")))
}

#[test]
fn every_staging_file_notes_what_it_was_made_for() {
    let m = Mount::fixture();
    m.write("src/lib.rs", b"changed");
    m.write("src/new.rs", b"created");
    assert_eq!(lines(&m, "origins").len(), 2, "{:?}", lines(&m, "origins"));
    let changed = origin_of(&m, "committed\tsrc/lib.rs");
    assert_eq!(staged(&m, &changed), b"changed");
    // A backend doesn't know its directory: only the name.
    let created = origin_of(&m, "new\tnew.rs");
    assert_eq!(staged(&m, &created), b"created");
    // No walk yet.
    assert!(lines(&m, "manifest").is_empty());
}

#[test]
fn a_snapshot_writes_every_change_with_its_staging_file() {
    let m = Mount::fixture();
    m.write("a.txt", b"new alpha");
    m.unlink("src/deep/x");
    m.rename("src/main.rs", "src/renamed.rs");
    m.symlink("l2", "src");
    let outcome = m.handler().snapshot().unwrap();
    let staging = origin_of(&m, "committed\ta.txt");
    assert_eq!(
        lines(&m, "manifest"),
        [
            format!("root-tree\t{}", outcome.base_root_tree_id),
            format!("generation\t{}", outcome.snapshot_gen),
            format!("file\t{staging}\t-\ta.txt"),
            "symlink\tl2\tsrc".to_owned(),
            "deleted\tsrc/deep/x".to_owned(),
            "deleted\tsrc/main.rs".to_owned(),
            // A rename: the committed file under its new name.
            format!(
                "file\tid:{}\t-\tsrc/renamed.rs",
                m.env.cas.insert_file(b"main")
            ),
        ]
    );
    // The staging file outlives the pin the upload read.
    assert_eq!(staged(&m, &staging), b"new alpha");
}

/// The manifest replaces the old one whole, through a temporary file that
/// does not stay, and `origins` and the state directory can be synced
/// (which a snapshot does after the walk, outside the store lock).
#[test]
fn a_snapshot_replaces_the_manifest_and_syncs_the_paths() {
    let m = Mount::fixture();
    m.env.overlay.sync_paths().unwrap();
    m.write("a.txt", b"one");
    m.handler().snapshot().unwrap();
    m.write("b.txt", b"two");
    m.handler().snapshot().unwrap();
    let manifest = lines(&m, "manifest");
    assert!(
        manifest.iter().any(|line| line.ends_with("\tb.txt")),
        "{manifest:?}"
    );
    assert!(!m.env.state_dir.path().join("manifest.new").exists());
    m.env.overlay.sync_paths().unwrap();
}

#[test]
fn a_checkout_that_retires_everything_forgets_the_paths() {
    let m = Mount::fixture();
    m.write("a.txt", b"v2");
    let outcome = m.handler().snapshot().unwrap();
    let new_root = m.env.cas.insert_tree(vec![write_support_dirs::file(
        "a.txt",
        m.env.cas.insert_file(b"v2"),
    )]);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert!(!m.env.state_dir.path().join("manifest").exists());
    assert!(!m.env.state_dir.path().join("origins").exists());

    // The next staging file starts `origins` again.
    m.write("a.txt", b"v3");
    let staging = origin_of(&m, "committed\ta.txt");
    assert_eq!(staged(&m, &staging), b"v3");
}

#[test]
fn a_checkout_that_keeps_later_changes_keeps_the_paths() {
    let m = Mount::fixture();
    m.write("a.txt", b"v2");
    let outcome = m.handler().snapshot().unwrap();
    m.write("src/new.rs", b"later");
    let new_root = m.env.cas.insert_tree(vec![write_support_dirs::file(
        "a.txt",
        m.env.cas.insert_file(b"v2"),
    )]);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    let staging = origin_of(&m, "new\tnew.rs");
    assert_eq!(staged(&m, &staging), b"later");
    assert!(!lines(&m, "manifest").is_empty());
}

#[test]
fn a_walk_that_finds_nothing_forgets_the_paths() {
    // A file created and deleted again leaves nothing to report.
    let m = Mount::fixture();
    m.write("tmp", b"x");
    m.unlink("tmp");
    assert!(!lines(&m, "origins").is_empty());
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
    assert!(!m.env.state_dir.path().join("origins").exists());
}

#[test]
fn counting_what_a_stop_leaves_behind_writes_the_manifest() {
    let m = Mount::fixture();
    m.write("src/new.rs", b"left");
    assert_eq!(m.handler().changed_entry_count().unwrap(), 1);
    let staging = origin_of(&m, "new\tnew.rs");
    let manifest = lines(&m, "manifest");
    assert_eq!(
        manifest.last().unwrap(),
        &format!("file\t{staging}\t-\tsrc/new.rs")
    );
}

#[test]
fn a_path_with_a_tab_is_escaped() {
    let m = Mount::fixture();
    m.write("a\tb", b"x");
    m.handler().snapshot().unwrap();
    let staging = origin_of(&m, "new\ta\\tb");
    assert!(
        lines(&m, "manifest").contains(&format!("file\t{staging}\t-\ta\\tb")),
        "{:?}",
        lines(&m, "manifest")
    );
}

/// The bytes of a file that was ignored stay among those of the ignored files.
/// Whoever puts the changes back by hand finds both kinds, and the head of the
/// manifest says where.
#[test]
fn the_manifest_names_the_bytes_of_a_file_that_was_ignored() {
    let m = Mount::fixture();
    m.write(".gitignore", b"*.o\n");
    m.write("src/x.o", b"object");
    m.write("a.txt", b"new alpha");
    m.handler().snapshot().unwrap();
    let head = |m: &Mount| {
        let text = std::fs::read_to_string(m.env.state_dir.path().join("manifest")).unwrap();
        let head = text.lines().take_while(|line| line.starts_with('#'));
        head.collect::<Vec<_>>().join("\n")
    };
    assert!(
        head(&m).starts_with("# jjfsd: the changes"),
        "{:?}",
        head(&m)
    );
    assert!(!head(&m).contains("overlay/data"), "{:?}", head(&m));
    m.write(".gitignore", b"");
    m.handler().snapshot().unwrap();
    m.write("src/x.o", b"edited object");
    m.handler().snapshot().unwrap();
    assert!(head(&m).contains("overlay/data/<file>"), "{:?}", head(&m));
    let manifest = lines(&m, "manifest");
    for (path, bytes) in [
        ("a.txt", &b"new alpha"[..]),
        ("src/x.o", b"edited object"),
        (".gitignore", b""),
    ] {
        let end = format!("\t-\t{path}");
        let line = manifest.iter().find_map(|line| line.strip_suffix(&end));
        let place = line.and_then(|line| line.strip_prefix("file\t"));
        let place = place.unwrap_or_else(|| panic!("no {path} in {manifest:?}"));
        let is_ignored_place = place.starts_with("overlay/data/");
        assert_eq!(is_ignored_place, path == "src/x.o", "{place}");
        assert_eq!(staged(&m, place), bytes, "{path}");
    }
}
