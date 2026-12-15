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

//! The settings value and handle, without a stream.

use jj_lib::repo_path::RepoPath;
use jjfsd::settings::IgnoreFile;
use jjfsd::settings::JJ_LIB_VERSION;
use jjfsd::settings::Settings;
use jjfsd::settings::SettingsHandle;

fn file(origin: &str, content: &str) -> IgnoreFile {
    IgnoreFile {
        origin: origin.to_owned(),
        content: content.as_bytes().to_vec(),
    }
}

fn settings(excludes: Vec<IgnoreFile>) -> Settings {
    Settings {
        excludes,
        jj_lib_version: JJ_LIB_VERSION.to_owned(),
    }
}

#[test]
fn the_jj_lib_version_is_the_one_in_the_lock_file() {
    // build.rs reads it from Cargo.lock; the workspace requires jj-lib 0.x.y
    // as a caret requirement, so the resolved one is a plain version.
    let parts: Vec<_> = JJ_LIB_VERSION.split('.').collect();
    assert_eq!(parts.len(), 3, "{JJ_LIB_VERSION}");
    assert!(parts.iter().all(|part| part.parse::<u32>().is_ok()));
    let lock =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock")).unwrap();
    assert!(
        lock.contains(&format!(
            "name = \"jj-lib\"\nversion = \"{JJ_LIB_VERSION}\""
        )),
        "Cargo.lock has no jj-lib {JJ_LIB_VERSION}"
    );
}

#[test]
fn the_excludes_chain_into_a_matcher_in_order_with_later_files_winning() {
    let matcher = settings(vec![
        file("global", ".idea/\n*.log\n"),
        file("info/exclude", "!keep.log\n"),
    ])
    .base_ignores()
    .unwrap();
    let path = |text| RepoPath::from_internal_string(text).unwrap();
    assert!(matcher.matches_dir(path(".idea")));
    assert!(matcher.matches_file(path("a.log")));
    assert!(!matcher.matches_file(path("keep.log")));
    assert!(!matcher.matches_file(path("a.rs")));
}

#[test]
fn a_settings_equal_to_the_stored_one_is_not_a_change() {
    let handle = SettingsHandle::new();
    assert!(handle.current().is_none());
    let mut changes = handle.subscribe();
    handle.replace(settings(vec![file("a", "x\n")]));
    assert!(changes.has_changed().unwrap());
    changes.mark_unchanged();
    handle.replace(settings(vec![file("a", "x\n")]));
    assert!(!changes.has_changed().unwrap());
    handle.replace(settings(vec![file("a", "y\n")]));
    assert!(changes.has_changed().unwrap());
    assert_eq!(handle.current().unwrap().excludes[0].content, b"y\n");
}

#[test]
fn clones_of_a_handle_share_one_value() {
    let handle = SettingsHandle::new();
    let other = handle.clone();
    handle.replace(settings(vec![]));
    assert!(other.current().is_some());
}

#[test]
fn the_jj_lib_version_satisfies_what_the_manifest_requests() {
    // A stale Cargo.lock cannot silently give another version: the workspace
    // asks for `jj-lib = "X.Y.Z"` (a caret requirement, so the same 0.Y and a
    // patch of at least Z), and the version taken from the lock must satisfy
    // it.
    let manifest =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.toml")).unwrap();
    let requested = manifest
        .lines()
        .find_map(|line| line.strip_prefix("jj-lib = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("the workspace Cargo.toml requests jj-lib as a plain version");
    let parse = |version: &str| -> Vec<u64> {
        version
            .split('.')
            .map(|part| part.parse().unwrap())
            .collect()
    };
    let (want, got) = (parse(requested), parse(JJ_LIB_VERSION));
    assert_eq!(want.len(), 3, "{requested}");
    assert_eq!(
        &got[..2],
        &want[..2],
        "{JJ_LIB_VERSION} vs requested {requested}"
    );
    assert!(
        got[2] >= want[2],
        "{JJ_LIB_VERSION} vs requested {requested}"
    );
    // jjfsd's own manifest takes the workspace's requirement.
    let own = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    assert!(own.contains("jj-lib = { workspace = true }"));
}
