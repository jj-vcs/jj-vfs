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

/// Why a test fails here.
pub enum Why {
    /// It is wrong. The entry goes with the fault.
    Fault(&'static str),
    /// It is meant, and `docs/vfs-integration.md` says so.
    Documented(&'static str),
    /// The test looks at what only the default dispatcher has. What it guards
    /// needs a test of its own here.
    ByHand(&'static str),
}

impl std::fmt::Display for Why {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault(why) => write!(f, "a fault: {why}"),
            Documented(why) => write!(f, "meant: {why}"),
            ByHand(why) => write!(f, "only the default dispatcher has it: {why}"),
        }
    }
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

const EDIT_IS_BACK: Why = Documented(
    "a changed file that no snapshot has taken is served again after a restart, with the time of \
     its change. The test wants a later one, as the default dispatcher shows other content there. \
     See `kept_times`",
);
const LAYOUT: Why = ByHand(
    "every changed file has its bytes in `overlay/data` and a record in the index, so the numbers \
     and names it looks for are others. Without those checks the test passes",
);
const FULL_DISK: Why = Fault(
    "no snapshot rewrites the index if only ignored files have changed, so on a full disk the \
     bytes of removed ones stay until another file goes, or until a restart",
);
const LISTED_BEFORE: Why = ByHand(
    "a checkout reads what it uncovers before it ends, so no entry is left to be read later. See \
     `a_checkout_that_cannot_fetch_changes_nothing`",
);
const NO_WAITING: Why = ByHand(
    "a name whose directory could not be read at the start comes back with the first call that \
     can read it. The default dispatcher keeps it waiting. See `by_hand`",
);
const ONE_FETCH: Why = Documented(
    "one fetch at a time for each file: a second read of it waits, also one of other bytes. The \
     default dispatcher lets both ask",
);
const UNREADABLE: Why = Documented(
    "a directory in which an earlier jjfsd left something fails the snapshot while it cannot be \
     read. The default dispatcher leaves out what it holds",
);
const STORE_LOCK: Why =
    ByHand("holds the lock of the inode store to see whether a snapshot walks. See `by_hand`");
const SYMLINK_SERVED: Why = Documented(
    "a new symlink that no snapshot has taken is served again, so nothing is in `lost-*`. See \
     `by_hand`",
);
const SYMLINK_ORIGINS: Why = ByHand(
    "fails or counts the writes to `origins`. The index has the symlinks here. See \
     `core_state_directory`: `a_symlink_that_cannot_be_kept_is_refused`, and `change/tests.rs`: \
     `an_fsync_that_fails_says_so`",
);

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
    ("write_overlay_write_ahead::a_rename_of_an_ignored_file_to_a_visible_name_writes_only_a_removal_on_a_full_disk", Documented("`ENOSPC`: a file that is not ignored has a record here, which needs room. The default dispatcher makes the rename")),
    ("write_overlay_write_ahead::a_rename_refused_after_removing_its_target_puts_the_target_back", ONE_APPEND),
    ("write_overlay_write_ahead::a_split_on_a_full_disk_is_reported_and_loses_nothing", Documented("the snapshot fails and names the path if a name can't get a file of its own")),
    ("write_overlay_write_ahead::a_target_removed_from_the_index_is_recorded_again_on_a_full_disk", NO_ROLLBACK),
    ("write_overlay_write_ahead::an_exchange_refused_on_a_full_disk_puts_both_names_back", ONE_APPEND),
    ("write_overlay_write_ahead::an_exchange_writes_each_set_aside_and_its_move_as_one_append", ONE_APPEND),
    ("write_overlay_write_ahead::fsync_of_an_ignored_file_syncs_the_overlay_data_directory_and_the_index", Documented("a file that is not ignored has a record, too, and `fsync` syncs it")),
    ("read_concurrent::a_failed_handoff_is_dropped_when_another_reader_filled_the_window", ONE_FETCH),
    ("read_concurrent::a_failed_read_without_a_descriptor_keeps_another_reads_descriptor", ONE_FETCH),
    ("read_concurrent::a_fetch_error_is_dropped_when_another_reader_filled_the_window", ONE_FETCH),
    ("read_concurrent::a_later_success_clears_an_earlier_failure", ONE_FETCH),
    ("read_concurrent::a_short_read_without_a_descriptor_keeps_another_reads_descriptor", ONE_FETCH),
    ("read_concurrent::an_earlier_fetch_failing_after_a_later_success_is_not_remembered", ONE_FETCH),
    ("read_concurrent::two_first_reads_without_a_descriptor_keep_both_read_files", ONE_FETCH),
    ("read_concurrent::two_readers_of_one_file_fetch_at_once", ONE_FETCH),
    ("read_concurrent::a_descriptor_for_a_path_a_checkout_moved_the_file_from_is_not_kept", Documented("an answer for the old path of a file that moved serves the read: it has the same id. The default dispatcher asks again")),
    ("read_concurrent::a_read_file_not_kept_for_its_path_leaves_the_descriptor_unasked", Documented("an answer for the old path of a file that moved serves the read: it has the same id. The default dispatcher asks again")),
    ("read_concurrent::a_failed_read_file_is_served_by_a_descriptor_kept_meanwhile", ByHand("needs a second read that asks for a descriptor during the first fetch. Here one asks at a time. See `file/tests.rs`: `a_failed_fetch_fails_no_read_whose_bytes_are_here`")),
    ("read_concurrent::a_read_file_for_a_size_a_checkout_changed_is_not_kept", ByHand("one content with two sizes, which no store has. The read shows as much as the new size says")),
    ("read_concurrent::a_write_while_a_descriptor_is_asked_for_drops_it", ByHand("counts the slot of a descriptor from the question on, here from the answer on. See `file/tests.rs`: `content_replaced_during_the_fetch_is_never_mixed`")),
    ("write_manifest::the_manifest_names_the_bytes_of_a_file_that_was_ignored", LAYOUT),
    ("write_checkout::a_checkout_after_the_shutdown_closed_checkouts_retires_nothing", LAYOUT),
    ("write_checkout::checkout_retires_older_entries_and_keeps_newer_ones", LAYOUT),
    ("write_checkout::an_append_at_a_stale_offset_is_moved_and_invalidated", ByHand("what answers the kernel tells it, and that is not in `core_backends`. See `an_append_that_lands_elsewhere_makes_the_kernel_read_again` in `jjfsd-core-vfs`")),
    ("write_classify::a_clean_tracked_file_that_matches_a_rule_stays_tracked_and_clean", LAYOUT),
    ("write_classify::a_gitignore_that_arrives_by_rename_is_unknown_so_creates_stay_dirty", LAYOUT),
    ("write_classify::a_tracked_file_in_a_renamed_directory_edited_under_a_new_rule_stays_tracked", LAYOUT),
    ("write_classify::an_ignored_build_output_is_served_but_never_dirty", LAYOUT),
    ("write_classify::an_unlinked_overlay_entry_is_forgotten_and_its_bytes_deleted", LAYOUT),
    ("write_classify::new_ignored_output_below_a_reported_directory_stays_in_the_overlay", LAYOUT),
    ("write_classify::renaming_a_clean_tracked_file_to_an_ignored_name_does_not_commit_it", LAYOUT),
    ("write_classify::renaming_a_clean_tracked_symlink_to_an_ignored_name_does_not_commit_it", LAYOUT),
    ("write_classify::renaming_an_unreported_dirty_file_to_an_ignored_path_moves_it_into_the_overlay", LAYOUT),
    ("write_classify::rules_that_start_matching_move_an_unreported_dirty_entry_into_the_overlay", LAYOUT),
    ("write_classify::a_snapshot_reads_nothing_once_fetching_is_closed", Documented("a snapshot that needs content after the stop gave up is answered")),
    ("write_classify::an_overlay_entry_a_checkout_displaced_is_unlinked_in_the_store_too", ByHand("reads the parents of an inode in the store. See `checkout/tests`: `a_name_that_becomes_another_kind_is_another_inode`")),
    ("write_classify::ignored_files_in_a_removed_directory_are_not_unchecked", ByHand("asks the overlay of the default dispatcher whether a stop may end early. See `a_mount_may_end_if_only_ignored_files_were_left`")),
    ("write_classify::ignored_files_in_an_unreadable_directory_stay_unchecked", UNREADABLE),
    ("write_classify::the_count_at_a_stop_never_calls_jj_daemon", Documented("the count after a start is unknown until something has listed what was left. The default dispatcher counts without it")),
    ("write_clean_times::a_restart_that_discards_a_new_file_does_not_keep_the_directory_time", Documented("a new file that no snapshot has taken is served again")),
    ("write_clean_times::a_clean_file_in_a_renamed_directory_does_not_record_its_time_for_its_old_path", EDIT_IS_BACK),
    ("write_clean_times::a_clean_file_in_a_renamed_directory_kept_by_a_checkout_records_no_time_for_its_old_path", EDIT_IS_BACK),
    ("write_clean_times::a_file_in_a_directory_renamed_twice_around_a_snapshot_records_no_time_for_its_old_path", EDIT_IS_BACK),
    ("write_clean_times::a_file_in_a_renamed_directory_and_a_checkout_failing_in_the_read_pass_records_no_old_time", EDIT_IS_BACK),
    ("write_clean_times::a_file_in_a_renamed_directory_and_a_checkout_refused_before_the_apply_pass_records_no_old_time", EDIT_IS_BACK),
    ("write_clean_times::a_file_renamed_twice_around_a_snapshot_does_not_record_its_time_for_its_old_path", EDIT_IS_BACK),
    ("write_clean_times::a_renamed_clean_file_does_not_record_its_time_for_its_old_path", EDIT_IS_BACK),
    ("write_clean_times::a_renamed_clean_file_kept_by_a_checkout_does_not_record_its_time_for_its_old_path", EDIT_IS_BACK),
    ("write_clean_times::a_renamed_clean_symlink_does_not_record_its_time_for_its_old_path", EDIT_IS_BACK),
    ("write_clean_times::a_renamed_clean_symlink_kept_by_a_checkout_does_not_record_its_time_for_its_old_path", EDIT_IS_BACK),
    ("write_clean_times::a_renamed_symlink_and_a_checkout_failing_after_the_read_pass_records_no_old_time", EDIT_IS_BACK),
    ("write_clean_times::a_renamed_symlink_and_a_checkout_failing_in_the_read_pass_records_no_old_time", EDIT_IS_BACK),
    ("write_clean_times::a_renamed_symlink_and_a_checkout_refused_before_the_apply_pass_records_no_old_time", EDIT_IS_BACK),
    ("write_clean_times::a_symlink_renamed_twice_around_a_snapshot_does_not_record_its_time_for_its_old_path", EDIT_IS_BACK),
    ("write_clean_times::a_time_set_on_a_removed_symlink_is_not_recorded_for_its_path", ByHand("sets the time of a symlink that nobody has open and the kernel has forgotten. See `by_hand`")),
    ("write_overlay_kinds::a_compaction_on_a_full_disk_releases_the_reserve_for_its_rewrite", FULL_DISK),
    ("write_overlay_kinds::removing_ignored_files_on_a_full_disk_frees_their_bytes_after_a_compaction", FULL_DISK),
    ("write_overlay_kinds::a_displaced_entry_deleted_after_the_next_checkout_stays_deleted", LISTED_BEFORE),
    ("write_overlay_kinds::a_displaced_gitignore_that_is_read_late_still_ignores", LISTED_BEFORE),
    ("write_overlay_kinds::a_displaced_tree_entry_whose_read_fails_is_not_absent", LISTED_BEFORE),
    ("write_overlay_kinds::an_unreadable_displaced_entry_fails_only_the_calls_that_need_it", LISTED_BEFORE),
    ("write_overlay_kinds::page_tokens_that_go_round_fail_the_read_of_a_displaced_entry", LISTED_BEFORE),
    ("write_overlay_kinds::page_tokens_that_go_round_fail_the_read_of_a_displaced_entry_that_sorts_first", LISTED_BEFORE),
    ("write_overlay_kinds::broken_pages_fail_the_read_of_a_displaced_entry", LISTED_BEFORE),
    ("write_overlay_kinds::calls_about_other_names_do_not_read_an_unreadable_tree_again_at_once", LISTED_BEFORE),
    ("write_overlay_kinds::calls_about_other_names_read_an_unreadable_gitignore_again", LISTED_BEFORE),
    ("write_overlay_kinds::the_known_records_follow_a_compaction", EXCHANGE_REFUSED),
    ("write_overlay_kinds::the_known_records_follow_a_directory_rename", EXCHANGE_REFUSED),
    ("write_overlay_restart::exchanged_promoted_links_stay_removed_before_checkout", EXCHANGE_REFUSED),
    ("write_overlay_restart::exchanging_tracked_directories_keeps_their_ignored_outputs", EXCHANGE_REFUSED),
    ("write_overlay_kinds::a_directory_that_kept_its_record_takes_no_part_in_a_later_exchange_once_removed", EXCHANGE_REFUSED),
    ("write_overlay_kinds::a_removed_directory_takes_no_part_in_a_later_exchange_at_its_path", EXCHANGE_REFUSED),
    ("write_overlay_kinds::exchange_ignored_dir_with_tracked_dir_commit_restart", EXCHANGE_REFUSED),
    ("write_overlay_kinds::exchange_ignored_dir_with_tracked_dir_restart_without_snapshot", EXCHANGE_REFUSED),
    ("write_overlay_kinds::exchange_ignored_file_with_tracked_file_commit_restart", EXCHANGE_REFUSED),
    ("write_overlay_kinds::exchange_ignored_file_with_tracked_file_crash", EXCHANGE_REFUSED),
    ("write_overlay_kinds::a_failed_index_write_then_a_compaction_then_a_crash", ByHand("counts the writes that fail. A removal is written again at once here, before the next change. See `by_hand`")),
    ("write_overlay_kinds::a_short_index_write_is_cut_off_at_once", ByHand("counts the writes that fail. A removal is written again at once here, before the next change. See `by_hand`")),
    ("write_overlay_kinds::a_rename_whose_rollback_failed_does_not_block_a_later_one_at_its_path", NO_ROLLBACK),
    ("write_overlay_kinds::a_restored_file_the_rules_no_longer_ignore_reaches_the_first_snapshot_unlooked", Documented("a changed `.gitignore` is served again after a restart, so the file is still ignored")),
    ("write_overlay_kinds::deep_restored_files_the_rules_no_longer_ignore_reach_the_first_snapshot_unlooked", Documented("a changed `.gitignore` is served again after a restart, so the file is still ignored")),
    ("write_overlay_links::a_compaction_keeps_the_link", NO_COMPACTION),
    ("write_overlay_links::a_rule_change_that_shows_one_name_splits_it_off", LAYOUT),
    ("write_overlay_links::a_split_that_fails_keeps_the_name_hidden_and_is_retried", Documented("the snapshot fails and names the path if a name can't get a file of its own")),
    ("write_overlay_links::a_split_whose_bytes_file_is_lost_never_becomes_an_empty_file", Documented("the snapshot fails and names the path if a name can't get a file of its own")),
    ("write_overlay_links::a_checkout_that_tracks_a_live_name_never_shares_bytes_with_a_waiting_one", UNREADABLE),
    ("write_overlay_links::a_compaction_while_a_name_waits_keeps_its_record_and_bytes", UNREADABLE),
    ("write_overlay_links::a_file_is_not_made_visible_while_a_name_of_it_waits_to_be_linked", UNREADABLE),
    ("write_overlay_links::a_claimed_name_keeps_the_bytes_that_another_name_leaves", NO_WAITING),
    ("write_overlay_links::a_claimed_name_keeps_the_bytes_that_a_checkout_takes_from_another_name", NO_WAITING),
    ("write_overlay_links::a_claimed_name_keeps_the_bytes_that_another_claimed_name_leaves", NO_WAITING),
    ("write_overlay_links::a_name_that_is_claimed_during_a_checkout_does_not_lose_the_bytes", NO_WAITING),
    ("write_overlay_links::a_waiting_name_whose_place_was_taken_does_not_come_back_at_a_start", NO_WAITING),
    ("write_overlay_links::a_waiting_name_comes_back_after_a_failure_on_a_full_disk", NO_WAITING),
    ("write_overlay_links::a_waiting_name_that_gave_way_is_in_origins_with_the_last_one", NO_WAITING),
    ("write_overlay_links::a_waiting_name_whose_place_is_taken_keeps_its_path_on_a_full_disk", NO_WAITING),
    ("write_overlay_links::a_checkout_after_a_waiting_last_name_came_back_shows_its_bytes_as_a_change", NO_WAITING),
    ("write_overlay_links::a_checkout_that_tracks_a_waiting_name_keeps_the_other_name", NO_WAITING),
    ("write_overlay_links::a_checkout_that_tracks_the_last_waiting_name_shows_the_tree_and_sets_the_bytes_aside", NO_WAITING),
    ("write_overlay_links::a_create_refused_on_a_full_disk_gives_the_waiting_name_back", NO_WAITING),
    ("write_overlay_links::a_directory_made_at_the_name_of_a_waiting_link_survives_the_link_pass", NO_WAITING),
    ("write_overlay_links::a_failed_link_of_another_file_gives_the_waiting_name_back", NO_WAITING),
    ("write_overlay_links::a_failed_link_onto_a_waiting_name_leaves_no_name_without_a_record", NO_WAITING),
    ("write_overlay_links::a_failed_rename_onto_a_waiting_name_gives_the_waiting_name_back", NO_WAITING),
    ("write_overlay_links::a_file_made_at_the_last_waiting_name_sets_its_bytes_aside", NO_WAITING),
    ("write_overlay_links::a_file_made_at_the_name_of_a_waiting_link_survives_the_link_pass_and_a_restart", NO_WAITING),
    ("write_overlay_links::a_link_made_again_at_the_name_of_a_waiting_link_survives_the_link_pass_and_a_restart", NO_WAITING),
    ("write_overlay_links::a_live_name_with_a_waiting_one_is_not_renamed_to_a_visible_path", NO_WAITING),
    ("write_overlay_links::a_relink_after_a_restart_queues_the_attribute_invalidation", NO_WAITING),
    ("write_overlay_links::a_rename_onto_a_waiting_name_of_the_same_file_keeps_bytes_and_record", NO_WAITING),
    ("write_overlay_links::a_rename_refused_on_a_full_disk_gives_the_waiting_name_back", NO_WAITING),
    ("write_overlay_links::a_waiting_last_name_whose_directory_a_checkout_removes_is_set_aside", NO_WAITING),
    ("write_overlay_links::a_waiting_name_comes_back_after_its_directory_is_renamed", NO_WAITING),
    ("write_overlay_links::a_waiting_name_never_deletes_bytes_an_open_unlinked_name_still_uses", NO_WAITING),
    ("write_overlay_replaced_names::a_refused_rename_over_an_unmarked_symlink_keeps_its_target", NO_ROLLBACK),
    ("write_overlay_replaced_names::a_rename_refused_at_the_source_keeps_the_replaced_record", NO_ROLLBACK),
    ("write_overlay_replaced_names::a_rename_refused_at_the_target_keeps_the_replaced_record", NO_ROLLBACK),
    ("write_overlay_replaced_names::another_name_does_not_settle_what_a_rename_replaced", ByHand("makes the steps of a rename that no rename makes. Here a rename is one change of the index")),
    ("write_overlay_replaced_names::a_rename_over_a_later_file_keeps_the_moved_files_record", Documented("an edited file that was renamed is served at the new name")),
    ("write_overlay_replaced_names::a_visible_file_over_a_promoted_one", Documented("a new file that no snapshot has taken is served again, before the rename at its old name. See `by_hand`")),
    ("write_snapshot::a_clean_workspace_is_snapshotted_without_a_walk", STORE_LOCK),
    ("write_snapshot::a_failed_checkout_never_claims_clean", STORE_LOCK),
    ("write_snapshot::a_walk_that_finds_nothing_marks_the_workspace_clean", STORE_LOCK),
    ("write_snapshot::every_change_needs_a_walk_again", STORE_LOCK),
    ("write_snapshot::a_failed_walk_deletes_its_pins_and_announces_again", ByHand("breaks the backend of a file. See `snapshot/tests.rs`: `a_failed_upload_loses_nothing_and_leaves_no_pin`")),
    ("write_symlink_restart::control_a_new_file_no_snapshot_saw_is_kept_after_a_crash", SYMLINK_SERVED),
    ("write_symlink_restart::crash_a_new_symlink_no_snapshot_saw_survives", SYMLINK_SERVED),
    ("write_symlink_restart::crash_a_symlink_changed_after_the_last_walk_is_recorded", SYMLINK_SERVED),
    ("write_symlink_restart::an_ignored_symlink_renamed_into_a_tracked_directory_survives_a_crash", SYMLINK_SERVED),
    ("write_symlink_restart::an_ignored_symlink_renamed_to_a_tracked_name_survives_a_crash", SYMLINK_SERVED),
    ("write_symlink_restart::a_failed_sync_at_fsyncdir_is_returned_and_retried", SYMLINK_ORIGINS),
    ("write_symlink_restart::a_refused_retarget_leaves_the_name_removed_and_retrying_works", SYMLINK_ORIGINS),
    ("write_symlink_restart::a_refused_symlink_over_a_removed_file_changes_nothing", SYMLINK_ORIGINS),
    ("write_symlink_restart::a_refused_symlink_works_once_the_disk_has_room", SYMLINK_ORIGINS),
    ("write_symlink_restart::a_rename_to_a_tracked_name_whose_line_cannot_be_written_changes_nothing", SYMLINK_ORIGINS),
    ("write_symlink_restart::a_short_file_origin_does_not_swallow_the_next_symlink", SYMLINK_ORIGINS),
    ("write_symlink_restart::a_short_write_of_a_symlink_line_refuses_the_symlink_and_is_cut", SYMLINK_ORIGINS),
    ("write_symlink_restart::a_symlink_refused_on_a_full_disk_fails_with_enospc_and_changes_nothing", SYMLINK_ORIGINS),
    ("write_symlink_restart::a_symlink_refused_on_an_io_error_fails_with_eio_and_changes_nothing", SYMLINK_ORIGINS),
    ("write_symlink_restart::a_symlink_the_backend_refuses_leaves_no_line_in_origins", SYMLINK_ORIGINS),
    ("write_symlink_restart::fsyncdir_syncs_the_origins_line_of_a_new_symlink", SYMLINK_ORIGINS),
    ("write_symlink_restart::many_symlinks_do_not_sync_origins_one_by_one", SYMLINK_ORIGINS),
    ("write_symlink_restart::the_next_walk_syncs_the_symlink_line", SYMLINK_ORIGINS),
    ("write_untrack_keep::a_checkout_leaves_a_commit_whose_tree_is_lost", ByHand("wants the lookup of a directory whose tree is lost to fail. Here only reading what is in it fails. See `checkout/tests/lost.rs`: `ignored_files_stay_when_the_user_leaves_a_commit_whose_tree_is_lost`")),
    ("write_untrack_keep::a_strict_keep_is_refused_while_a_write_is_unsnapshotted", LAYOUT),
    ("write_untrack_keep::an_untrack_that_meets_a_lost_tree_fails_and_changes_nothing", LAYOUT),
    ("write_untrack_keep::copies_of_a_failed_attempt_are_all_removed", LAYOUT),
    ("write_untrack_keep::an_unlinked_kept_file_keeps_its_bytes_until_its_removal_is_on_disk", ByHand("counts the writes that fail. The removal is written again before the bytes go. See `core_state_directory`: `the_bytes_stay_as_long_as_the_removal_cannot_be_recorded`")),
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
    fails(name, why, test);
}

/// Runs `test`, which has to fail.
fn fails(name: &str, why: &impl std::fmt::Display, test: impl FnOnce()) {
    assert!(
        catch_unwind(AssertUnwindSafe(test)).is_err(),
        "{name} passes now. Take it off the list of those expected to fail: {why}"
    );
    println!("{name} fails as expected: {why}");
}

/// Or a list of tests that nobody runs would look the same.
#[test]
fn a_test_on_the_list_is_run_and_has_to_fail() {
    let mut runs = 0;
    fails("fails", &"on purpose", || {
        runs += 1;
        panic!("on purpose");
    });
    assert_eq!(runs, 1);
    let passes = catch_unwind(|| fails("passes", &"on purpose", || {}));
    let said = passes.unwrap_err();
    let said = said.downcast_ref::<String>().unwrap();
    assert!(said.contains("passes passes now"), "{said}");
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
