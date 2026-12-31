# Differences between the two jjfsd binaries

## Summary

jjfsd is built on `core_vfs`. Before, it was built on `core_vfs_reimpl`. That one is now
`jjfsd-legacy`, for tests only, and is called the default here. Both speak the same protocol with
jj-daemon and use the same state directory, one at a time. Whatever a user or a program can notice
beyond that is listed here. A difference that is not listed is a fault.

These five matter most to a user:

1. **Unsaved work comes back by itself.** After a crash, a kill or a stop with changes left, new and
   edited files are at their paths again, apart from a few that change what a tracked name is. The
   default moves their bytes to `lost-*` in the state directory, and the user puts them back by
   hand. See [C1](#restart-and-crash).
2. **A `.git` or `.jj` inside the workspace no longer blocks jj.** Such names are ignored. With the
   default, jj-daemon refuses every snapshot that has one. See [S1](#snapshots).
3. **A slow or frozen jj-daemon holds up only those who need it.** With the default, 8 stuck reads
   stop the whole mount. A checkout waits at most 30 s for programs that read what it replaces. See
   [R1](#reads-and-errors) and [K1](#checkouts).
4. **What can't be done right fails and names the file.** The default goes on where a snapshot would
   miss a file, or where a checkout would mix old and new content. So `jj` can report an error where
   it said nothing before. See [S2](#snapshots) and [K3](#checkouts).
5. **One thing does less.** Some exchanges of two names give `EXDEV`. See [N1](#names-and-renames).

## How to read the tables

*Default* is the jjfsd of before, now `jjfsd-legacy`. *New* is `jjfsd`. *Why* begins with one of these:

* **Chosen:** the new behaviour is meant, and the old one was no fault.
* **Old fault:** the default is wrong there and stays so.
* **core_vfs:** follows from how that crate works.
* **Not built:** the new one lacks it so far.

A test is named by module and function. Many run only the new binary. The default's side of those
rows comes from its code and its own tests.

* Plain names are on real mounts, in [the mount tests](../crates/jjfsd/tests/mount).
* *state:* runs both sets of backends on one state directory, in
  [core_state_directory](../crates/jjfsd/tests/core_state_directory.rs).
* *unit:* is next to the [backends for core_vfs](../crates/jjfsd/src/core_backends).
* *shared:* is a test of the default that also [runs on them](../crates/jjfsd/tests/on_core).
* *Acceptance test* is one of the [random and recorded runs](../crates/jjfsd/tests/acceptance/differential)
  of both binaries. `JJFSD_DIFF_SEEDS` picks the seed, `JJFSD_DIFF_REPLAY` a file with steps.

## Keeping it up to date

Whoever adds, changes or removes a difference changes its row in the same commit, and the test with
it. A new row gets the next free number of its group. A number is never used again, so that commit
messages and reviews can name one. O2 and P1 are gone: they were about FUSE passthrough, which is
[the same on both](#the-same-on-both) now.

## Restart and crash

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| C1 | A new or edited file that no snapshot has taken, after a crash, a kill or a stop | The bytes go to `lost-*`. The path shows the committed file, or nothing | At its path again, and a change. That holds also at a path that a rule ignores, if the file came there with a directory of the tree that was renamed and a snapshot has reported that directory. A file that takes the name of such a file is a change of it, too (see S7). Both need jj-daemon to say that jj tracks the file, unless jjfsd still knows it. If it can't be reached then, the file is a change, but after a restart before the next snapshot it counts as ignored, with its bytes at its path. A file that is made there after the old one was deleted or renamed away is a change, too, until a snapshot has reported the deletion. If the start comes between the two and finds a commit that does not have the path yet, the file is ignored. Where one of another kind took the place of a tracked name, it goes to `lost-*`, as with the default: a file where the tree has a directory, or a directory and what is in it where the tree has a file or symlink | **Chosen:** nobody should have to search for work. If the workspace is at another commit by then, the edit lies on top of the newer file, and `jj diff` shows that | `naming::what_no_snapshot_has_taken_is_served_again_after_a_kill`, `snapshots::an_edit_of_a_tracked_file_at_an_ignored_path_is_still_a_change_after_a_kill` |
| C2 | A new symlink, in the same case | Its target goes to `lost-*` | At its path again. One in the place of a tracked name still goes to `lost-*`, as with the default | **Chosen**, as C1 | *shared:* `by_hand::a_new_symlink_is_served_again`, `by_hand::a_symlink_in_the_place_of_a_tracked_name_is_set_aside` |
| C3 | An edited file that was renamed, in the same case | The bytes go to `lost-*` | At the new name. The old name shows the committed file again, see [below](#the-same-on-both) | **Chosen**, as C1 | *state:* `rename::an_edited_file_that_was_renamed_is_at_its_new_name_after_a_crash` |
| C4 | A new or changed `.gitignore`, in the same case | The rules are gone with it, so files that it ignored become changes | The rules still count, and those files stay ignored | Follows from C1 | *shared:* `write_overlay_restart::a_restored_file_recreated_under_a_rule_before_a_snapshot_stays_tracked` |
| C5 | A further name of a hard link that is not ignored any more and got a file of its own in a snapshot, after a kill | The file goes to `lost-*` | At its path | Follows from C1 | `snapshots::what_is_not_ignored_any_more_is_still_there_after_a_kill` |
| C6 | What the log says at such a start | The bytes are in `lost-*`, with the folder | The files are at their places again, and renames and deletions of files that jj has may be undone. `lost-*` is named only if something went there | Follows from C1. If a deletion was the only change, no record tells of it, and the log says nothing | `stopping::the_start_names_lost_files_only_if_there_are_any` |
| C7 | Where the bytes of an edit are until it is committed | In `staging/`, with the path in `origins` | In `overlay/data/`, with a record in the overlay index, as for ignored files. `manifest` names the folder of each file | **Chosen:** the record is what makes C1 work. Scripts that look into `staging/` find nothing | *state:* `an_edit_is_there_after_a_crash_in_both` |
| C8 | The first message to jj-daemon after such a start | None: there is no change left | The workspace has changes | Follows from C1. Ignored files alone announce nothing on both | `writable::only_a_change_that_was_left_is_announced` |
| C9 | An earlier jjfsd left files in a directory whose tree jj-daemon has lost for good | Edits are in `lost-*` since the start. Ignored files stay, and the snapshot leaves them out | The snapshot succeeds without them, the log names the directory as an error, and a stop ends with status 3. The next checkout brings them back as changes, or puts them in `lost-*` if a file has the directory's name | **Chosen:** only the tree could say whether they are edits. Failing for good would hold the user in that commit. Costs one more second, once for each lost tree | *unit:* `checkout/tests/lost.rs`: `ignored_files_stay_when_the_user_leaves_a_commit_whose_tree_is_lost`, `an_edit_in_a_lost_tree_is_a_change_of_the_next_commit` |
| C10 | A panic in jjfsd during a change | Every later request that needs the store fails | Changes end with `EROFS` until a restart. Reads, `fsync` and the connection to jj-daemon go on, and a snapshot still works if it can read all that changed | **Chosen:** a fault in one change should not take the work away that is there | *state:* `a_panic_in_a_change_loses_nothing_after_a_restart` |
| C11 | A new file is moved over an ignored one (`mv v.txt t.o`), then a kill | `t.o` is gone. The new content is in `lost-*`, the old one is deleted | `t.o` has the new content | Follows from C1 | `differences::a_new_file_moved_over_an_ignored_one_is_there_after_a_kill_only_with_ours` |
| C12 | An ignored file was replaced by a rename shortly before a kill | Its old bytes are seldom in `lost-*` | They are there more often. Only small files pile up while programs replace them without a pause: 16 programs had up to 702 files on the disk of 100 bytes, or 367 of 100 KB, which is 36 MB. The default had 32. With files of 10 MB both had about as many | **Chosen:** a job deletes them in the background, so that no rename waits for the disk. Only old versions are there, never the last save. After a loss of power the last save is there only if the program called `fsync`, as on both | None: it depends on the moment of the kill |
| C13 | `kill -9` during a checkout, while a program looks up a name in a directory that the checkout changes, and jj-daemon doesn't answer | Hangs if the lookup came while the checkout was reading trees. Ends at once if the lookup was there first | Hangs if the lookup was there first. Ends at once if it came while the checkout was reading trees | **Chosen:** no lock is held while jj-daemon is asked. The default holds one, so there the other order hangs. The kernel can't forget the name before the lookup has its answer, and no signal ends that wait. The program hangs too, and the state directory stays locked, until somebody writes `1` to `/sys/fs/fuse/connections/<number>/abort`. A stop by signals ends, see T2 | None: measured by hand, with 1 and 8 threads |

## Stop

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| T1 | Changes that a stop leaves behind, with exit status 3 | The next start moves them to `lost-*` | The next start shows them, as in C1 | **Chosen.** A second stop can so end with 3 again, where the default ends with 0 and has the bytes in `lost-*` | `stopping::changes_from_before_a_restart_are_not_forgotten_by_the_stop`, and the acceptance test `graceful_stop` |
| T2 | A second signal while the stop waits for programs that use the unmounted files | No effect. It waits until they let go | The stop ends. If the kernel still waits then to forget a name, jjfsd aborts the connection of its own mount after 1 s, and the log says so | **Chosen:** a user who asks twice means it. What a program stored through a mapping, and the kernel has not written back, is lost then. A later write is refused, or counts as left behind | `stopping::a_second_signal_ends_a_stop_that_waits_for_a_program`, `stopping::no_write_is_answered_and_not_told_of_after_a_stop_is_cut_short`, `stopping::a_stop_that_is_cut_short_ends_while_the_kernel_waits_to_forget`, `stopping::a_stop_that_is_cut_short_ends_while_jj_daemon_is_frozen` |
| T3 | A program was killed while it waited for jj-daemon | The stop waits for the answer or its deadline | The stop gives such a wait up, within about a second. A change that has begun is not given up | **Chosen:** nobody is left to use the answer | `stopping::a_program_killed_while_it_waits_for_jj_daemon_does_not_hold_up_the_stop` |
| T4 | A snapshot that needs content from jj-daemon after the stop gave up | Fails | Is answered. Its checkout is refused on both, so the changes are still left behind | **core_vfs:** a fetch holds no lock that a stop has to take | `stopping::a_snapshot_after_the_stop_gave_up_saves_nothing_and_loses_nothing` |
| T5 | A stop soon after a start, before jjfsd could look at what an earlier one left | Says how many changes there are | Can say "an unknown number of changes" and end with status 3, also if only ignored files were left | **Chosen:** a record does not say whether its file is ignored, and a wrong 0 would hide work | *shared:* `write_classify::the_count_at_a_stop_never_calls_jj_daemon` |

## Snapshots

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| S1 | A new file, directory or symlink called `.git` or `.jj`, and all below it | A change. jj-daemon refuses every snapshot that has it, so every `jj` command fails | Ignored and kept, also through checkouts | **Old fault.** A change that a user makes to a file tracked below such a name is never committed. If the default uses the state directory later, these files are changes again | `reserved::a_moved_directory_takes_its_repository_along_and_no_snapshot_has_it`, `reserved::a_checkout_keeps_a_change_of_what_the_tree_has_at_a_reserved_name` |
| S2 | A further name of a hard link that is not ignored any more, and can't get a file of its own, for a full disk say | The snapshot leaves it out, and only the log says so | The snapshot fails and names the path | **Chosen:** no change is left out without a word. `jj` fails until there is room | `snapshots::a_full_disk_loses_nothing_in_a_snapshot` |
| S3 | Such a name, while the kernel still takes it for the other file | The snapshot is answered. A write to the name can go to the other file | The snapshot waits up to 5 s for the kernel. Then it fails and names a path, and the next one waits again | **Old fault:** a write could land in the wrong file | *unit:* `checkout/tests/links.rs`: `a_snapshot_that_splits_a_link_fails_until_the_kernel_knows` |
| S4 | A new file that only the user's excludes ignored, when jj-daemon comes back with others | Not announced. It is in the next snapshot that something else causes | Announced at once | **Old fault** | `reconnecting::a_file_that_new_excludes_do_not_ignore_is_announced` |
| S5 | A change that was undone, then the connection breaks, then another write | The write is not announced | Announced | **Old fault** | `reconnecting::a_write_after_a_break_is_announced_although_the_last_one_was_undone` |
| S6 | A directory in which an earlier jjfsd left something can't be read for now, because jj-daemon is away say | The snapshot leaves out what is there, without a word | The snapshot fails, and so does a checkout | **Chosen:** it may be an edit. It works again once the directory can be read. For a tree that is lost for good, see C9 | *unit:* `checkout/tests/lost.rs`: `a_tree_that_cannot_be_read_now_fails_the_snapshot_and_the_checkout` |
| S7 | A directory of the tree was renamed to a name that a rule ignores, and a snapshot has reported that. Then an editor saves a file in it: it renames another file over the old one, or it renames the old one to a backup and creates a new one, as Vim and Emacs do by default | The file is deleted, and the new content counts as ignored, so the next commit does not have the file. The bytes stay at their path | A change of the file, also after a restart. jj tracks a name as long as the last snapshot has it, also if its file is gone since. **The cost:** an ignored file, which may hold secrets, goes into the next commit if it is moved onto such a name, or is made at or moved to one whose file was just deleted or moved away. A hard link to such a name is refused with `EPERM`, as at any name that is not ignored. A rename of a file with several names onto such a name gives `EXDEV`, so `mv` deletes the old file and makes a copy, which is a change. A directory that is moved onto a tracked directory's name is judged by the rules, so an ignored one stays out of the commit with all that is in it, while a file made in a directory that is made there, at a tracked name, is a change. Once a snapshot that succeeded has reported that the file or its directory is gone, the name is free, and what comes there stays ignored, also a new file that is moved there. A directory that left its name and is back has the names that the last snapshot had in it. So if a snapshot comes in the middle of a save, between the backup and the new file, the next commit does not have the file. The bytes stay at their path. If a file in such a directory is new or changed, and jj-daemon does not give the tree of the directory when a snapshot comes, the snapshot fails and names the file: nothing tells then whether it is ignored, and an ignored one must not be uploaded. The next snapshot works once the tree can be read again, or once the file is deleted or has a name that no rule ignores. If jj-daemon can't be reached at the save, or jjfsd is restarted in the middle of it, see C1 | **Old fault:** a save dropped the file from the commit | `differences::a_save_by_rename_below_a_directory_moved_to_an_ignored_name_is_a_change_only_with_ours`, `differences::a_save_with_a_backup_in_a_directory_moved_to_an_ignored_name_is_a_change_only_with_ours`, `differences::an_ignored_file_after_a_reported_deletion_stays_out_of_the_commit`, *unit:* `snapshot/tests/tracked/replaced.rs`, `snapshot/tests/tracked/backup.rs` |

## Checkouts

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| K1 | A program waits for content of a file that the checkout replaces | The checkout waits for that read | The read goes on with the new content. A read or write that holds the checkout up for 30 s fails with `EIO` | **Chosen:** jj-daemon gives a checkout up after 120 s, and then nobody knows how it ended | `checkouts::requests_that_wait_for_replaced_content_hold_a_checkout_up_only_so_long` |
| K2 | The kernel does not confirm that it has forgotten the old content | Tried 5 times, then a warning in the log. The kernel can show old content for up to an hour | The checkout is not done before the kernel confirms. It ends with an error if jj-daemon closes the stream first | **Old fault:** `jj` said done while programs read the old tree | *unit:* `checkout/tests/limit.rs`: `a_checkout_is_not_done_while_the_kernel_refuses_and_ends_with_its_stream` |
| K3 | A program stored something through a mapping, the kernel has not written it back, and the checkout replaces the file | The page, from the old file, lies over the new content | The old file stays, with what was stored, as a change | **Old fault:** a mix of two files. Costs a fetch and a copy for each file that is open for reading and writing | `mapped::what_is_stored_before_a_checkout_is_a_change_after_it`, `mapped::the_default_jjfsd_puts_what_is_stored_over_the_new_content_or_removes_it` |
| K4 | The same, and the checkout removes the file | It goes with the file | The file stays, with it | **Old fault:** lost without a word | The same two |
| K5 | The same, and that write is refused, or would be: its content can't be fetched, the disk is full | The checkout goes on | It fails and names the file. The tree is the old one | **Chosen.** `jj` fails until there is room, or jj-daemon answers | `mapped::a_full_disk_refuses_the_checkout_and_costs_no_store`, `mapped::a_jj_daemon_that_stays_frozen_ends_the_checkout_and_costs_no_store` |
| K6 | The checkout brings back something of the tree that an ignored file had covered | It is read by the next one who looks | Read before the checkout ends. If that fails, so does the checkout, and nothing changes | **Chosen:** all errors come before the first change | *unit:* `checkout/tests.rs`: `a_checkout_that_cannot_fetch_changes_nothing` |

What a program stores through a mapping while a checkout runs can come after the kernel has
written the file back for it. It counts as made after the checkout then. In a file that was
replaced, the page with it, from the old file, lies over the new content, as a change. A file that
was removed is as after an `rm`: the program still has it, and it is gone once the program closes
it. If a write is refused at that time, the program hears of it from `msync`, and the log names the
file.

The room for such a write is taken before the kernel writes back: a copy of the file, and space at
the end of the index. A file system that copies on every write, such as btrfs or ZFS, needs new
blocks even so. On a full disk it can refuse the write. The checkout fails then, and what was stored
is lost, with an error for the program.

## Names and renames

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| N1 | An exchange (`RENAME_EXCHANGE`) of something as in the tree with something new or changed, or of two directories of the tree with something new or changed below either, an ignored file or a link, too | Done | `EXDEV` | **Chosen:** only one of the two has a record, so after a crash the other would be there twice, or not at all. Of two directories, what is below one would be in the other. An edit made after the exchange of two clean directories still is, with both. Few programs exchange names, and they have to handle `EXDEV` | *state:* `exchange::every_exchange_is_as_with_the_default_jjfsd_and_survives_a_crash`, `exchange::directories_of_the_tree_with_an_edit_below_are_not_exchanged` |
| N2 | A rename of something that is not ignored to `.git` or `.jj`, or below one | Done | `EXDEV`. `mv` copies then, and the copy is ignored | Follows from S1 | `reserved::mv_makes_a_repository_of_what_jj_has` |
| N3 | A file is renamed or exchanged to `.gitignore` | Its rules are unknown until the next snapshot, so no new file is ignored | They count at once | **Old fault** | *state:* `rename::a_rule_file_that_moves_takes_its_rules_along`, `exchange::rules_that_are_exchanged_count_at_once` |
| N4 | `mknod` of a FIFO, a socket or a device | `EPERM` | `EOPNOTSUPP` | **core_vfs.** Neither makes one | `differences::neither_makes_a_fifo_or_a_socket_and_the_errors_differ` |
| N5 | `mv -T` of a directory over `.jj` | `ENOTEMPTY` | `EPERM` | **Chosen:** as for every other change of `.jj` | `differences::neither_moves_a_directory_over_the_marker_and_the_errors_differ` |

## Hard links

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| H1 | At a start, the directory of a further name of an ignored file can't be read | The name waits in memory until it can | The link count is one less until somebody looks into the directory and it can be read. The record stays | **core_vfs:** it has no name without its directory | *shared:* `by_hand::a_link_is_there_again_once_its_directory_can_be_read` |
| H2 | The times of a name that a snapshot gave a file of its own | The time of the snapshot | The times of the link | **Chosen:** nobody wrote to it, so no build has to run again | `rules::a_link_that_is_not_ignored_any_more_keeps_its_time` |

## Times and link counts

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| A1 | A file whose content no program has written is renamed to an ignored name: as committed, new and empty, or with another mode only | The next snapshot moves its modification time and ctime forward. With another mode it moves only the modification time: to the time of the `chmod` if jj records the mode, or else to that of the snapshot. The rename itself moves none. If the file gets a normal name again, every snapshot moves its ctime and access time | Keeps its times. After a restart its ctime can be later: that of the first snapshot after the rename, when the file got its own copy on disk. The modification time stays. If the file gets a normal name again, snapshots move its ctime and access time only after a restart, but then every one does | **Chosen:** neither a rename nor a snapshot changes a file. No program can set a ctime, so keeping it over a restart would need a record of its own. Most Linux file systems change the ctime at a rename. Files that were written to, symlinks and directories keep their times on both | `differences::a_snapshot_after_a_rename_to_an_ignored_name_moves_times_only_with_the_default`, `differences::a_restart_moves_only_the_ctime_of_a_file_renamed_to_an_ignored_name`, `differences::a_file_with_a_normal_name_again_moves_with_snapshots_only_with_the_default_until_a_restart`, *state:* `rename::a_renamed_file_keeps_its_time_and_the_old_name_does_not_get_it_back` (new side) |
| A2 | `fstat` of an open file or directory that a checkout has removed | 1 link | 0 links, as Linux file systems say, for a directory, and for a file that was written and committed before. A file that was only read still shows 1, from the kernel's cache | **core_vfs** counts the names that are left | Acceptance test `differential::generated_restarts` expects it |
| A3 | A directory that a checkout brings into one that was read before, until somebody looks at it | The time of the checkout | The time of the first look, as for files on both. It stays from then on | **core_vfs** makes the directory at the first look | `differences::a_directory_that_a_checkout_brings_has_the_time_of_the_first_look` |
| A4 | After a restart, a directory of the tree that holds a further name of an ignored file | The time at which jjfsd put the name back | The time at which its names last changed | **Old fault:** a restart alone could make a build run again | `left_behind::a_directory_with_a_further_name_of_a_file_keeps_its_time_with_ours` |
| A5 | The access time of a directory after a restart | The time of the first look, or 0 | The stored time of its last change | **core_vfs.** Reading changes it on neither | Acceptance test `differential::workflows` expects it |
| A6 | The times of `.jj` | 0, so 1970 | A time from this run of jjfsd | **core_vfs.** What is below `.jj` shows such a time on both | `differences::only_the_default_jjfsd_shows_the_marker_as_from_1970` |
| A7 | The times of a new or edited file that C1 brings back | Nothing to compare: its bytes are in `lost-*` | The modification time that it showed before, also one that a program set. The ctime can be later. No time goes back behind one that somebody saw, with one exception: if a program sets an older modification time, or the mode, less than about 10 ms after somebody looked, the ctime after the restart can be up to 10 ms earlier than the one shown. The access time is the modification time. If nobody looked at the file after its last write, the time can be up to 10 ms earlier than it would have been shown | Follows from C1. So a restart alone does not make a build run again. No program can set a ctime, jjfsd included. Storing the time costs a third of a small write, so it is done when the time is first shown | `writing::a_restart_changes_the_time_of_no_changed_file`, `writing::no_time_goes_back_behind_one_that_was_seen`, `writing::the_first_look_at_a_change_is_no_change`, `writing::a_restart_gives_no_file_the_time_of_what_had_its_name`, [kept_times.rs](../crates/jjfsd/tests/on_core/kept_times.rs) without a mount, and *unit:* `an_older_time_that_a_program_sets_takes_no_status_change_back` |
| A8 | The times of an ignored directory after a restart | When jjfsd made it again. For one of the two that can be the start, and for the other the first look | The same | Nothing stores these times. They don't change between two looks on either | Acceptance test `differential::workflows` allows it |
| A9 | The time of a directory after a restart, if an ignored name in it changed and nobody looked at the directory since | The time of the change | The time of the first look after the restart. If somebody had looked, it is the time of the change on both | **Chosen:** the new one forgets the stored time before the change, and stores the next one at the next look. So of many files that are made in a directory only the first writes a line for it, where the default writes one for each. Linux below 7.2 looks at the directory before each create, so there every file writes two. Neither shows a time from before the change | `directory_times::no_directory_shows_a_time_from_before_a_change_of_an_ignored_name`, and *unit:* `a_look_after_each_new_file_writes_one_time_and_each_file_forgets_it`, `without_a_look_only_the_first_new_file_writes_a_line` |
| A10 | The modification time of the root after a restart | 0, so 1970, if another commit came meanwhile, or if a name in the root was changed that no commit has yet. Also with the same content, if the root held an ignored directory such as `target` at a commit | The time of the first look after the restart, or with the same content the one it had. One that holds a new file or directory which no commit has shows the time of the first look, also if that comes back, so a build that watches the root runs once more. Both show 1970 until something changes in it. Both also do so again if `clean-times` in the state directory is gone, which jjfsd removes when it can't write to it, as on a full disk. A mount with `--read-only` keeps that file, too | **Old fault:** a build that watches the root misses the change | `directory_times::the_root_shows_1970_with_another_tree_after_a_restart_only_with_the_default`, `directory_times::the_root_does_not_show_1970_again_after_a_change_in_it`, `directory_times::the_root_keeps_its_time_over_a_commit_and_a_restart` |
| A11 | The mode and the modification time of a new directory after a restart | Nothing to compare: it is gone, as its files are in `lost-*`. One that holds an ignored file comes back with the mode 0755 and the time at which jjfsd made it again | Those it had. If it held an empty directory, which does not come back, it shows the time of the first look. **Limit:** they are kept in `clean-times` in the state directory. If jjfsd can't write to that file, as on a full disk, it removes it and logs a warning, and after the next restart every new directory shows 0755. A unit test has checked this with `/dev/full`. A power loss can cost the last ones, which follows from the code and is not tested. The `mkdir` or `chmod` succeeds in any case, and nobody else can look into the mount, whatever the mode | Follows from C1 | `new_entries::new_directories_and_symlinks_keep_mode_and_time_over_a_restart`, `new_entries::renamed_new_directories_and_symlinks_keep_mode_and_time`, `new_entries::a_directory_that_lost_an_empty_one_with_a_restart_shows_a_later_time` |
| A12 | The modification time of a symlink that no commit has, after a restart; also of an ignored one | The time of the first look | The one it had | **Chosen,** so that a restart alone does not make a build run again. Costs one more small write for each new symlink. The limit is that of A11: then it is the time of the first look | `new_entries::new_directories_and_symlinks_keep_mode_and_time_over_a_restart`, `new_entries::odd_names_and_long_targets_are_kept` |
| A13 | The modification time of a directory below one that was renamed, after the next commit, if nobody has listed it since the start | The time of the commit | The one it had | **Chosen:** neither its content nor its name has changed. Listed ones keep their time on both. One less reason for a build to run again | *unit:* `checkout/tests/moved_times.rs`: `what_was_moved_shows_the_same_times_whether_the_kernel_forgot_it_or_not` |
| A14 | The modification time of an ignored file after a program has stored something through a mapping that is older than the last close, with FUSE passthrough | The kernel can show the old one for up to an hour | The current one | **Old fault:** a build could miss the change. Costs a request for each look at a file that a program had open for reading and writing. After a restart jjfsd does not know which files those were, so it costs that for every ignored or changed file from before, if the state directory ever lent one, also with `--no-passthrough` | `lent::a_store_after_the_last_close_shows_in_the_bytes_and_in_the_time`, `lent::a_store_through_a_mapping_older_than_a_restart_shows` |

## Reads and errors

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| R1 | Requests while others wait for jj-daemon | Each wait holds one of the `--fuse-threads`. With 8 stuck reads nothing on the mount answers | A wait takes a thread of its own: 256 each for sizes, listings and small files, 128 for large files. Everything else goes on | **Old fault.** Up to 896 idle threads in the worst case | `stuck_readers::listings_and_stats_answer_while_300_readers_are_stuck` |
| R2 | Two programs read different parts of one file that is not here | Both ask jj-daemon | The second waits for the first, then reads or asks | **Chosen:** a file is downloaded once. A slow fetch holds up the other readers of that file | *shared:* `read_concurrent::two_readers_of_one_file_fetch_at_once` |
| R3 | Many files are read at a time | As many downloads as threads | 8 files up to 512 KiB and 8 larger ones, of which 6 above 16 MiB. The next ones wait for their turn | **Chosen:** small files get through beside large ones. With a frozen jj-daemon the last ones fail after more than one deadline of 10 s | *unit:* `file/tests.rs`: `only_a_few_files_are_downloaded_at_a_time`, `a_stuck_large_file_delays_nothing_small` |
| R4 | A fetch of the content of a file failed, and somebody asks again | Asked again at once | For reads the error stands for one second. A change of the file (a write, an append, a truncate, what the kernel writes back of a mapping) and a checkout that needs the content ask again at once. One that comes while a fetch is running waits for it, and asks once more if it fails. All that wait by then share that answer. Bytes that are here are read all the same | **Chosen:** programs that retry a read don't flood jj-daemon, and no change is refused for an error that is over. With the default, a second read that asks during the fetch can also save the first one. Here it waits for the first, see R2 | *unit:* `file/tests.rs`: `a_failed_fetch_stands_for_a_second`, `a_failed_fetch_fails_no_read_whose_bytes_are_here`. *unit:* `change/tests.rs`: `a_change_does_not_take_the_failure_of_a_fetch_before_it`, `a_change_that_waited_for_a_failed_fetch_asks_once_more`, `changes_that_wait_together_share_a_failure`. `mapped::a_store_that_is_written_back_after_a_failed_fetch_is_kept`. *shared:* `read_concurrent::a_failed_read_file_is_served_by_a_descriptor_kept_meanwhile` |
| R5 | A directory whose tree jj-daemon does not have, or can't decode | Fails until the next start or checkout | Fails, and is asked for again after a second | **Old fault:** the error outlived its cause | `faults::an_object_that_is_missing_is_eio_and_is_read_once_it_is_there` |
| R6 | The system answers `ENOSYS` to jjfsd, from its disk or a seccomp filter, for `write`, `setattr`, `mkdir`, `symlink`, `unlink` or `rmdir` | `ENOSYS` | `EOPNOTSUPP` | **Chosen:** one rule for every change. For all other calls both give the same error | `an_enosys_fails_one_request_and_the_next_one_arrives` in [core_vfs_fuse](../crates/core_vfs_fuse) (new side) |
| R7 | A checkout moves a file, with the same content, while that content is fetched at the old path | The answer is dropped, and jj-daemon is asked again at the new path | The answer is used. After an error it asks again at the new path, too | **Chosen:** the content has the same id, so this saves a request. No program sees a difference | *shared:* `read_concurrent::a_descriptor_for_a_path_a_checkout_moved_the_file_from_is_not_kept`, `read_concurrent::a_read_file_not_kept_for_its_path_leaves_the_descriptor_unasked`. *unit:* `file/tests.rs`: `a_file_that_moves_during_the_fetch_is_read_once_or_asked_for_at_the_new_path` |
| R8 | How many requests the kernel sends in the background, such as reads ahead (`max_background`) | 64 | 512 | **Chosen:** a wait takes no serving thread here, see R1, so more of them can wait. Not measured | `differences::ours_lets_the_kernel_send_more_in_the_background` |

## Writes and full disk

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| W1 | A write at the largest offset that there is, or past it | Fails, but the file counts as changed | Fails with `EFBIG` at once, and the file is as before | **Old fault** | *unit:* `change/tests/content.rs`: `a_change_whose_bytes_have_no_place_changes_nothing` |
| W2 | The data of a write that jjfsd refused | Stays visible to readers, from the kernel's cache | Forgotten at once. If a program has the file open for reading and writing, it goes at the last such close, or with a checkout | **Old fault.** The delay is there because the same page can hold what a program stored through a mapping | `writable_caches::a_refused_write_does_not_stay_visible`, `writable_caches::a_checkout_replaces_a_refused_write_although_the_file_stays_open` |
| W3 | `fsync` of a file that is not ignored | Syncs the file, its folder and `origins` | Syncs the file, its folder and the overlay index | Follows from C7. The index has the records of all files, so there can be more to write. Not measured | *shared:* `write_overlay_write_ahead::fsync_of_an_ignored_file_syncs_the_overlay_data_directory_and_the_index` |
| W4 | An ignored file is renamed to a name that is not ignored, on a full disk | Done | `ENOSPC`, and both names are as before | Follows from C7: the file needs a record at the new name | *shared:* `write_overlay_write_ahead::a_rename_of_an_ignored_file_to_a_visible_name_writes_only_a_removal_on_a_full_disk` |
| W5 | `fsync` of a directory while the overlay index has no new line | Syncs nothing, unless `origins` has a new line, for a symlink say | Syncs `overlay/data`, the directory it is in, and the index each time | **Chosen:** the new one holds no lock while it waits for the disk, and a job syncs the index alone. So an index without a new line does not prove that the names in `overlay/data` are on the disk. Costs less than 1 ms. With a new line both sync, so a rename of an ignored file survives a power loss | *shared:* `write_overlay_write_ahead::fsyncdir_syncs_the_rename_of_an_ignored_file`. *unit:* `change/tests.rs`: `an_fsync_flushes_what_a_changed_file_needs` |
| W6 | Another version of jj-lib in jj-daemon has made the mount read-only, and a program opens for writing an ignored file that others have open with FUSE passthrough | It opens, and the kernel makes its writes without asking | `EROFS` | **Chosen:** jjfsd could not refuse the writes. The handles and mappings from before go on, with both | `lent::a_mount_that_becomes_read_only_opens_no_lent_file_for_writing` |

## Kernel cache and memory

The kernel keeps names, attributes and pages for the same time on both: up to an hour, and a second
for a name that does not exist.

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| M1 | Memory after a walk over many files | Kept until jjfsd ends | Given back when the kernel forgets the files | **Old fault** | `retire::a_crawl_does_not_fill_the_memory` |
| M2 | Inode number of a file that nobody has used for a while | Stays until a restart | Can change. A file that a program has open keeps its number | Follows from M1. `tail -F` can print a file again, and tools that compare numbers read it once more. The [integration contract](vfs-integration.md) lists the effects | `retire::what_was_changed_is_the_same_after_the_kernel_forgot_it`: all but the number stays. None expects a new number |

## Options and messages

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| O1 | `--read-only` | Unknown option | Serves the committed tree alone. It does not start on a state directory with local changes or ignored files, and refuses a checkout to another tree | **Chosen** | `command_line::a_mount_takes_changes_unless_it_is_told_only_to_read`, `state_directory::unsaved_changes_of_a_killed_jjfsd_are_refused_and_can_still_be_saved` |
| O3 | The texts of `--help` | Speak of `staging` and `lost-*` | Say what happens here: the next start shows new and edited files again | Follows from C1 | `command_line::the_help_is_about_this_binary` |
| O4 | The name in errors, the log and the mount table | `jjfsd` | `jjfsd` | No difference: the default one keeps the name although its program is `jjfsd-legacy` by now, and the new one is the `jjfsd` that users run. The two are told apart by O5 | `command_line::the_version_names_the_dispatcher` |
| O5 | `--version` | `dispatcher: core_vfs_reimpl` | `dispatcher: core_vfs` | **Chosen:** tells which one runs | The same |

## Protocol with jj-daemon

| | What | Default | New | Why, and what it costs | Test |
| --- | --- | --- | --- | --- | --- |
| J1 | The instance id at a start with unsaved edits | A new id. It holds no edits any more, so that is right | A new id, too, although it still holds edits. The protocol asks for the old id then | **Not built. Changes later:** the id can stay once renames and deletions of tracked files survive a crash. Before that, keeping it would claim more than is true. jj-daemon merges what it gets, and no test lost an edit | `writable::each_start_attaches_with_another_instance_id`, and the acceptance test `instance_id` |
| J2 | Errors of snapshots and checkouts | Rare, some problems are only in the log | Also for S2, S3, K1, K2, K5 and K6 | Follows from those | As there |

## The same on both

These have been taken for differences:

* **Renames and deletions of tracked files are not crash safe.** After a crash, or a stop with
  changes left, the committed file is back at its old name. No record says that it is gone.
  **Changes later**, with a new kind of record.
* **An empty new directory** that is not ignored is gone after a restart. jj has no empty
  directories.
* **A sandbox can hold up a stop.** A mount namespace made while the mount was there counts as a
  program that uses the files until it ends. jjfsd stays after a stop until every sandboxed Nix build
  that began meanwhile has ended. `unshare -m` does the same, but not with
  `--propagation slave`.
* **`kill -9` can hang** while a read waits for jj-daemon and a checkout replaces that file. The
  kernel waits for the read, and the state directory stays locked. Writing `1` to
  `/sys/fs/fuse/connections/<number>/abort` ends it. Measured by hand. See C13 for a lookup.
* **A store through a mapping while jj-daemon doesn't answer.** If the file is still as in the tree
  and its content can't be fetched within the deadline, the kernel throws the stored page away. Only
  `msync` or `fsync` reports it (`mapped::a_store_is_gone_with_both_if_jj_daemon_has_no_content_for_it`).
* **Hard links** exist only between ignored files.
* **A renamed file keeps its times,** except in the case of A1.
* **Every snapshot moves the ctime and the access time of a file that has stopped being ignored,**
  although nobody changed it. Its modification time stays. The kernel can show the old ones for a
  while. After a refused change, such as a hard link that is not possible, the new one shows the
  current ones at once, as it makes the kernel ask again
  (`differences::each_snapshot_moves_the_ctime_and_atime_of_a_file_that_is_no_longer_ignored`).
  Neither time moves if the file was written with FUSE passthrough
  (`differences::no_snapshot_moves_the_ctime_and_atime_of_such_a_file_that_was_lent`).
* **FUSE passthrough** is on unless `--no-passthrough` or `JJFSD_PASSTHROUGH=off` turns it off: the
  kernel reads and writes ignored files, such as build output, without jjfsd. It allows that only to
  a jjfsd with `CAP_SYS_ADMIN`. Otherwise jjfsd serves the files, and the log says so. A file that
  stops being ignored while a program has it open becomes a change at the last close, not before
  (`lent::the_kernel_serves_ignored_files_unless_it_is_told_not_to`). See A14 for what differs.
* **Extended attributes, `fallocate`, `O_TMPFILE` and reflinks** are not supported.
* **Another version of jj-lib in jj-daemon** makes the mount refuse changes, with `EROFS`.
* **A power loss** can cost what no `fsync` covered.
* **State directory:** each can start on what the other left. The default also serves the edits that
  the new one left, since they have a record in the index. It has no use for what
  the new one keeps in `clean-times` of new directories and symlinks, and reads past it.
