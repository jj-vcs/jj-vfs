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

//! What fails against `core_backends`, and why.

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use Why::ByHand;
use Why::Documented;
use Why::Fault;

/// Why a test fails here.
#[derive(Debug)]
pub enum Why {
    /// It is wrong. The entry goes with the fault.
    Fault(&'static str),
    /// It is meant, and `docs/vfs-integration.md` says so.
    Documented(&'static str),
    /// Nobody has decided yet whether it is meant.
    Undecided(&'static str),
    /// The test looks at what only the default dispatcher has. What it guards
    /// needs a test of its own here.
    ByHand(&'static str),
}

const CHANGED_NAMES: Why = ByHand("reads the changed names of a directory from its backend");
const STAGING: Why = ByHand("the bytes are in `overlay/data`, not in `staging`");
const ORIGINS: Why = ByHand("the index has the path of every file, so there is no `origins`");
const SERVED_AGAIN: Why = Documented(
    "a new file that no snapshot has taken is served again after a crash, so an exchange that is \
     complete but for its last line is completed",
);

/// The path of each test.
const EXPECTED_TO_FAIL: &[(&str, Why)] = &[
    (
        "write_directories::a_file_that_becomes_a_directory",
        CHANGED_NAMES,
    ),
    (
        "write_directories::a_rename_whose_target_cannot_be_looked_up_changes_nothing",
        CHANGED_NAMES,
    ),
    (
        "write_directories::a_renamed_file_is_not_an_orphan",
        ByHand("deletes bytes with the inode store"),
    ),
    (
        "write_directories::an_unlinked_open_file_keeps_its_staging_file_until_released",
        STAGING,
    ),
    (
        "write_directories::creating_a_file_records_a_new_name_and_announces_once",
        CHANGED_NAMES,
    ),
    (
        "write_directories::local_directories_and_symlinks",
        CHANGED_NAMES,
    ),
    (
        "write_directories::reading_and_hydrating_record_nothing",
        CHANGED_NAMES,
    ),
    (
        "write_directories::rename_of_a_directory_records_both_names",
        CHANGED_NAMES,
    ),
    (
        "write_directories::rename_over_an_existing_file",
        CHANGED_NAMES,
    ),
    (
        "write_directories::rmdir_removes_only_empty_directories",
        CHANGED_NAMES,
    ),
    (
        "write_directories::staging_files_survive_a_shutdown_and_a_restart_moves_them_aside",
        Documented("the next start shows the changes that a stop leaves behind"),
    ),
    (
        "write_directories::the_editor_save_sequence_replaces_the_original",
        CHANGED_NAMES,
    ),
    (
        "write_directories::unlink_records_what_the_base_had",
        CHANGED_NAMES,
    ),
    (
        "write_manifest::a_checkout_that_keeps_later_changes_keeps_the_paths",
        ORIGINS,
    ),
    (
        "write_manifest::a_checkout_that_retires_everything_forgets_the_paths",
        ORIGINS,
    ),
    ("write_manifest::a_path_with_a_tab_is_escaped", ORIGINS),
    (
        "write_manifest::a_snapshot_writes_every_change_with_its_staging_file",
        Fault("the manifest names `staging/<file>`, but the bytes are in `overlay/data/<file>`"),
    ),
    (
        "write_manifest::a_walk_that_finds_nothing_forgets_the_paths",
        ORIGINS,
    ),
    (
        "write_manifest::counting_what_a_stop_leaves_behind_writes_the_manifest",
        Fault("the manifest names `staging/<file>`, but the bytes are in `overlay/data/<file>`"),
    ),
    (
        "write_manifest::every_staging_file_notes_what_it_was_made_for",
        ORIGINS,
    ),
    (
        "write_overlay_recovery::a_reported_file_s_path_is_no_partner_path",
        SERVED_AGAIN,
    ),
    (
        "write_overlay_recovery::a_stale_record_is_no_proof_that_a_path_is_ignored",
        SERVED_AGAIN,
    ),
    (
        "write_overlay_recovery::a_tracked_directory_is_no_partner_path",
        Documented("`EXDEV` for an exchange of something as in the tree with something new"),
    ),
    (
        "write_overlay_recovery::an_older_index_never_puts_a_private_directory_at_a_visible_path",
        SERVED_AGAIN,
    ),
];

/// Runs the test `path`, which has the name of this crate in front.
pub fn run(path: &str, test: impl FnOnce()) {
    let (_, name) = path.split_once("::").expect("a crate and a module");
    let Some((_, why)) = EXPECTED_TO_FAIL.iter().find(|(listed, _)| *listed == name) else {
        return test();
    };
    assert!(
        catch_unwind(AssertUnwindSafe(test)).is_err(),
        "{name} passes now. Take it off the list of those expected to fail: {why:?}"
    );
    println!("{name} fails as expected: {why:?}");
}

#[test]
fn every_test_on_the_list_exists_once() {
    let tests = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--list", "--format=terse"])
        .output()
        .unwrap();
    let tests = String::from_utf8(tests.stdout).unwrap();
    for (name, _) in EXPECTED_TO_FAIL {
        let line = format!("{name}: test");
        assert!(tests.lines().any(|test| test == line), "no test {name}");
        let entries = EXPECTED_TO_FAIL.iter().filter(|(other, _)| other == name);
        assert_eq!(entries.count(), 1, "{name}");
    }
}
