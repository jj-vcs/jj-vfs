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
use std::sync::PoisonError;
use std::sync::RwLock;

use Why::ByHand;
use Why::Documented;
use Why::Fault;
use Why::Undecided;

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

const STAGING: Why = ByHand("the bytes are in `overlay/data`, not in `staging`. See `records`");
const ORIGINS: Why =
    ByHand("the index has the path of every file, so there is no `origins`. See `records`");
const SERVED_AGAIN: Why = Documented(
    "a new file that no snapshot has taken is served again after a crash, so an exchange that is \
     complete but for its last line is completed",
);

const NO_ROLLBACK: Why = ByHand(
    "makes the backend refuse a name after its line was written. Here everything is checked \
     before the line. See `core_state_directory`: `a_refused_rename_changes_nothing`, \
     `a_refused_exchange_changes_nothing` and `a_rename_that_ends_early_happens_or_not`, and \
     `link.rs` for links",
);
const ONE_APPEND: Why = ByHand(
    "counts the appends of a rename. Here it is one, with every line in it. See \
     `core_state_directory`: `a_rename_that_cannot_be_recorded_does_not_happen`, \
     `an_exchange_that_cannot_be_recorded_does_not_happen`, \
     `a_rename_that_ends_early_happens_or_not` and \
     `an_exchange_that_is_cut_anywhere_happened_or_not`",
);
const NO_COMPACTION: Why = Fault(
    "the index is only rewritten by a snapshot that walks, and changes of ignored files alone \
     cause none. So it grows until something that is not ignored changes",
);
const EXCHANGE_REFUSED: Why =
    Documented("`EXDEV` for an exchange of something as in the tree with something new");

/// The path of each test.
const EXPECTED_TO_FAIL: &[(&str, Why)] = &[
    (
        "write_directories::a_renamed_file_is_not_an_orphan",
        ByHand("deletes bytes with the inode store. See `records`"),
    ),
    (
        "write_directories::an_unlinked_open_file_keeps_its_staging_file_until_released",
        STAGING,
    ),
    (
        "write_directories::staging_files_survive_a_shutdown_and_a_restart_moves_them_aside",
        Documented("the next start shows the changes that a stop leaves behind"),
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
        ORIGINS,
    ),
    (
        "write_manifest::a_walk_that_finds_nothing_forgets_the_paths",
        ORIGINS,
    ),
    (
        "write_manifest::counting_what_a_stop_leaves_behind_writes_the_manifest",
        ORIGINS,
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
    ("write_overlay_exchange_crash::a_cut_rollback_of_directories_holding_ignored_files", NO_ROLLBACK),
    ("write_overlay_exchange_crash::a_cut_rollback_of_files", NO_ROLLBACK),
    ("write_overlay_exchange_crash::a_cut_rollback_of_two_directories", NO_ROLLBACK),
    ("write_overlay_exchange_crash::a_cut_rollback_with_a_symlink", NO_ROLLBACK),
    ("write_overlay_exchange_crash::a_set_aside_file_never_gets_a_path_that_is_not_ignored", SERVED_AGAIN),
    ("write_overlay_exchange_crash::a_sigkill_between_appends", ONE_APPEND),
    ("write_overlay_kept::a_partner_path_the_tree_or_a_snapshot_has_gets_nothing_private", EXCHANGE_REFUSED),
    ("write_overlay_replace_crash::a_refused_add_leaves_both_names", NO_ROLLBACK),
    ("write_overlay_replace_crash::a_refused_append_leaves_both_names", ONE_APPEND),
    ("write_overlay_replace_crash::a_sigkill_between_appends", ONE_APPEND),
    ("write_overlay_replace_crash::the_replaced_bytes_outlive_the_line_that_replaces_them", ONE_APPEND),
    ("write_overlay_restart::a_promoted_file_renamed_before_a_restart_comes_back_at_its_promoted_path", Documented("an edited file that was renamed is served at the new name")),
    ("write_overlay_restart::a_restored_file_recreated_under_a_rule_before_a_snapshot_stays_tracked", Documented("a new `.gitignore` is served again after a restart, so the file is ignored. See `by_hand`")),
    ("write_overlay_restart::an_entry_that_became_visible_is_not_brought_back_as_ignored", Documented("a new file that no snapshot has taken is served again")),
    ("write_overlay_restart::clean_snapshots_do_not_starve_the_compaction", NO_COMPACTION),
    ("write_overlay_restart::the_index_is_rewritten_when_most_of_it_is_dead", NO_COMPACTION),
    ("write_overlay_write_ahead::a_link_that_fails_after_its_line_was_written_takes_the_line_back", NO_ROLLBACK),
    ("write_overlay_write_ahead::a_rename_of_an_ignored_file_to_a_visible_name_writes_only_a_removal_on_a_full_disk", Undecided("`ENOSPC`: a file that is not ignored has a record here, which needs room. The default dispatcher makes the rename")),
    ("write_overlay_write_ahead::a_rename_refused_after_removing_its_target_puts_the_target_back", ONE_APPEND),
    ("write_overlay_write_ahead::a_split_on_a_full_disk_is_reported_and_loses_nothing", Documented("the snapshot fails and names the path if a name can't get a file of its own")),
    ("write_overlay_write_ahead::a_target_removed_from_the_index_is_recorded_again_on_a_full_disk", NO_ROLLBACK),
    ("write_overlay_write_ahead::an_exchange_refused_on_a_full_disk_puts_both_names_back", ONE_APPEND),
    ("write_overlay_write_ahead::an_exchange_writes_each_set_aside_and_its_move_as_one_append", ONE_APPEND),
    ("write_overlay_write_ahead::fsync_of_an_ignored_file_syncs_the_overlay_data_directory_and_the_index", Documented("a file that is not ignored has a record, too, and `fsync` syncs it")),
];

/// Held alone by a test that starts a process. Until the child execs, it has
/// all that is open here, so also the locks of the state directories. Each file
/// has a lock like it, but here all of them are one process.
static PROCESSES: RwLock<()> = RwLock::new(());

const START_PROCESSES: &[&str] = &[
    "expected::every_test_on_the_list_exists_once",
    "write_overlay_exchange_crash::a_sigkill_between_appends",
    "write_overlay_replace_crash::a_sigkill_between_appends",
];

/// Runs the test `path`, which has the name of this crate in front.
pub fn run(path: &str, test: impl FnOnce()) {
    let (_, name) = path.split_once("::").expect("a crate and a module");
    let (_alone, _shared);
    if START_PROCESSES.contains(&name) {
        _alone = PROCESSES.write().unwrap_or_else(PoisonError::into_inner);
    } else {
        _shared = PROCESSES.read().unwrap_or_else(PoisonError::into_inner);
    }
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
