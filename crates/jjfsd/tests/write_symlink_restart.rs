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

//! A symlink the user made or changed, which no snapshot has seen, must not be
//! lost by a restart of jjfsd: it is either served again or kept in a `lost-`
//! directory. Never lose a write.
//!
//! `crash` restarts at once, as a killed jjfsd would leave the state
//! directory. `clean_stop` first counts the changes left behind, as `main`
//! does on SIGTERM before it unmounts (`checkout.rs`, `changed_entry_count`).

mod write_support;
mod write_support_control;
mod write_support_dirs;

use write_support_dirs::Mount;

/// Every file under the state directory, with its bytes, as lossy text.
fn state_dir_dump(m: &Mount) -> String {
    fn walk(dir: &std::path::Path, out: &mut String) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if let Ok(bytes) = std::fs::read(&path) {
                out.push_str(&format!(
                    "{}: {}\n",
                    path.display(),
                    String::from_utf8_lossy(&bytes)
                ));
            }
        }
    }
    let mut out = String::new();
    walk(m.env.state_dir.path(), &mut out);
    out
}

fn lost_dirs(m: &Mount) -> Vec<String> {
    std::fs::read_dir(m.env.state_dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("lost-"))
        .collect()
}

/// The change is visible after the restart, or kept under a `lost-` directory.
fn assert_kept(m: &Mount, visible: bool) {
    let dump = state_dir_dump(m);
    let on_disk = dump.contains("USER_TARGET");
    let in_lost = lost_dirs(m)
        .iter()
        .any(|d| dump.contains(&format!("/{d}/")) && on_disk);
    assert!(
        visible || in_lost,
        "the symlink change is neither served after the restart nor under a lost- directory; root \
         {:?}; lost dirs {:?}; target text anywhere in the state dir: {on_disk}",
        m.list(""),
        lost_dirs(m)
    );
}

/// The text of every file under a `lost-` directory.
fn lost_dump(m: &Mount) -> String {
    let mut out = String::new();
    for dir in lost_dirs(m) {
        let mut stack = vec![m.env.state_dir.path().join(dir)];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if let Ok(bytes) = std::fs::read(&path) {
                    out.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
        }
    }
    out
}

/// After a crash, `lost-` holds the symlink's path and target, as a person
/// needs to put it back.
fn assert_recoverable(m: &Mount, path: &str, target: &str) {
    let wanted = format!("symlink\t{path}\t{target}\t");
    let lost = lost_dump(m);
    assert!(
        lost.lines().any(|line| line.starts_with(&wanted)),
        "no `symlink {path} {target}` line under a lost- directory; lost dirs {:?}; text:\n{lost}",
        lost_dirs(m)
    );
}

enum Variant {
    New,
    Retargeted,
    ReplacesFile,
}

fn run(variant: Variant, clean_stop: bool) {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    let name = match variant {
        Variant::New => "plain",
        // `link` is tracked and points at a.txt.
        Variant::Retargeted => "link",
        Variant::ReplacesFile => "a.txt",
    };
    if !matches!(variant, Variant::New) {
        m.unlink(name);
    }
    m.symlink(name, "USER_TARGET");
    if clean_stop {
        m.handler().changed_entry_count().unwrap();
    }
    let m = m.restart(root);
    let visible = m.list("").contains(&name.to_owned()) && {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        m.fs.readlink(write_support::owner(), m.ino(name))
            .map(|t| String::from_utf8_lossy(t.as_encoded_bytes()).contains("USER_TARGET"))
            .unwrap_or(false)
    };
    assert_kept(&m, visible);
    if !clean_stop {
        assert_recoverable(&m, name, "USER_TARGET");
    }
}

#[test]
fn crash_a_new_symlink_no_snapshot_saw_survives() {
    run(Variant::New, false);
}

#[test]
fn crash_a_retargeted_symlink_no_snapshot_saw_survives() {
    run(Variant::Retargeted, false);
}

#[test]
fn crash_a_symlink_replacing_a_file_no_snapshot_saw_survives() {
    run(Variant::ReplacesFile, false);
}

#[test]
fn clean_stop_a_new_symlink_no_snapshot_saw_survives() {
    run(Variant::New, true);
}

#[test]
fn clean_stop_a_retargeted_symlink_no_snapshot_saw_survives() {
    run(Variant::Retargeted, true);
}

#[test]
fn clean_stop_a_symlink_replacing_a_file_no_snapshot_saw_survives() {
    run(Variant::ReplacesFile, true);
}

/// Control: a regular file written the same way is kept under `lost-`.
#[test]
fn control_a_new_file_no_snapshot_saw_is_kept_after_a_crash() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.write("plain", b"USER_TARGET");
    let m = m.restart(root);
    assert_kept(&m, false);
}

/// Removing a tracked symlink before a crash is handled as removing a tracked
/// file is: neither is recorded before a walk sees it, so after a crash both
/// are back as the committed tree has them and nothing about them is in
/// `lost-`. A removal is no better and no worse for a symlink.
#[test]
fn crash_a_removed_tracked_symlink_behaves_like_a_removed_file() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.unlink("link");
    m.unlink("a.txt");
    let m = m.restart(root);
    let names = m.list("");
    assert_eq!(
        names.contains(&"link".to_owned()),
        names.contains(&"a.txt".to_owned()),
        "a symlink and a file removed before a crash must end up the same way: {names:?}"
    );
    let lost = lost_dump(&m);
    assert!(
        !lost.contains("symlink\tlink\t"),
        "a removal recorded as a symlink: {lost}"
    );
}

/// A symlink changed after the last snapshot walk is recorded too, next to
/// one the walk saw.
#[test]
fn crash_a_symlink_changed_after_the_last_walk_is_recorded() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.symlink("first", "SEEN_TARGET");
    m.handler().changed_entry_count().unwrap();
    m.unlink("first");
    m.symlink("first", "UNSEEN_TARGET");
    m.symlink("second", "ALSO_UNSEEN");
    let m = m.restart(root);
    assert_recoverable(&m, "first", "UNSEEN_TARGET");
    assert_recoverable(&m, "second", "ALSO_UNSEEN");
}

// A symlink whose `origins` line cannot be written or synced is refused, as a
// create whose index line cannot be written is: nothing is made, and the same
// call works once the disk has room.

fn origins_text(m: &Mount) -> String {
    std::fs::read_to_string(m.env.state_dir.path().join("origins")).unwrap_or_default()
}

fn try_symlink(m: &Mount, path: &str, target: &str) -> core_vfs_reimpl::error::VfsResult<()> {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    let parent = m.ino(parent);
    m.fs.symlink(
        write_support::owner(),
        parent,
        name.as_ref(),
        target.as_ref(),
    )
    .map(|_| ())
}

fn errno_of(result: core_vfs_reimpl::error::VfsResult<()>) -> Option<i32> {
    result.err().map(|error| error.errno())
}

fn snapshot_paths(m: &Mount) -> Vec<String> {
    use jjfsd::control::ControlHandler as _;
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.repo_path)
        .collect()
}

/// A refused symlink leaves nothing: not the name, not a line in `origins`,
/// not a change for the next walk, and nothing after a restart.
fn assert_nothing_made(m: &Mount, name: &str) {
    assert!(m.try_ino(name).is_err(), "{name} exists after a refusal");
    assert!(
        !m.list("").contains(&name.to_owned()),
        "{name} is listed after a refusal"
    );
    assert!(
        !origins_text(m).contains("USER_TARGET"),
        "a line of the refused symlink is left: {}",
        origins_text(m)
    );
    assert!(
        origins_text(m).is_empty() || origins_text(m).ends_with('\n'),
        "a half line is left: {:?}",
        origins_text(m)
    );
    assert!(
        !snapshot_paths(m).contains(&name.to_owned()),
        "the walk reports {name}"
    );
}

fn refused_then_restart(errno: i32, variant: Variant) {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    let name = match variant {
        Variant::New => "plain",
        Variant::Retargeted => "link",
        Variant::ReplacesFile => "a.txt",
    };
    if !matches!(variant, Variant::New) {
        m.unlink(name);
    }
    m.env.overlay.fail_origin_appends(100, errno, false);
    assert_eq!(errno_of(try_symlink(&m, name, "USER_TARGET")), Some(errno));
    m.env.overlay.fail_origin_appends(0, errno, false);
    assert!(m.try_ino(name).is_err(), "{name} exists after a refusal");
    assert!(
        !origins_text(&m).contains("USER_TARGET"),
        "a line of the refused symlink is left: {}",
        origins_text(&m)
    );
    let m = m.restart(root);
    assert!(
        !lost_dump(&m).contains("USER_TARGET"),
        "the refused symlink shows after a restart: {}",
        lost_dump(&m)
    );
    if matches!(variant, Variant::New) {
        assert!(!m.list("").contains(&name.to_owned()));
    }
}

#[test]
fn a_symlink_refused_on_a_full_disk_fails_with_enospc_and_changes_nothing() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.env.overlay.fail_origin_appends(100, libc::ENOSPC, false);
    assert_eq!(
        errno_of(try_symlink(&m, "plain", "USER_TARGET")),
        Some(libc::ENOSPC)
    );
    assert_nothing_made(&m, "plain");
    m.env.overlay.fail_origin_appends(0, libc::ENOSPC, false);
    let m = m.restart(root);
    assert!(!m.list("").contains(&"plain".to_owned()));
    assert!(!lost_dump(&m).contains("USER_TARGET"), "{}", lost_dump(&m));
}

#[test]
fn a_symlink_refused_on_an_io_error_fails_with_eio_and_changes_nothing() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.env.overlay.fail_origin_appends(100, libc::EIO, false);
    assert_eq!(
        errno_of(try_symlink(&m, "plain", "USER_TARGET")),
        Some(libc::EIO)
    );
    assert_nothing_made(&m, "plain");
    m.env.overlay.fail_origin_appends(0, libc::EIO, false);
    let m = m.restart(root);
    assert!(!m.list("").contains(&"plain".to_owned()));
    assert!(!lost_dump(&m).contains("USER_TARGET"), "{}", lost_dump(&m));
}

#[test]
fn a_refused_symlink_works_once_the_disk_has_room() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.env.overlay.fail_origin_appends(1, libc::ENOSPC, false);
    assert_eq!(
        errno_of(try_symlink(&m, "plain", "USER_TARGET")),
        Some(libc::ENOSPC)
    );
    m.symlink("plain", "USER_TARGET");
    let m = m.crash(root);
    assert_recoverable(&m, "plain", "USER_TARGET");
}

/// A short write cuts its half line off, so the next line starts clean.
#[test]
fn a_short_write_of_a_symlink_line_refuses_the_symlink_and_is_cut() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    m.env.overlay.fail_origin_appends(1, libc::ENOSPC, true);
    assert_eq!(
        errno_of(try_symlink(&m, "plain", "USER_TARGET")),
        Some(libc::ENOSPC)
    );
    assert_nothing_made(&m, "plain");
}

#[test]
fn a_refused_retarget_leaves_the_name_removed_and_retrying_works() {
    refused_then_restart(libc::ENOSPC, Variant::Retargeted);
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.unlink("link");
    m.env.overlay.fail_origin_appends(1, libc::ENOSPC, false);
    assert_eq!(
        errno_of(try_symlink(&m, "link", "USER_TARGET")),
        Some(libc::ENOSPC)
    );
    assert!(m.try_ino("link").is_err());
    m.symlink("link", "USER_TARGET");
    let m = m.crash(root);
    assert_recoverable(&m, "link", "USER_TARGET");
}

#[test]
fn a_refused_symlink_over_a_removed_file_changes_nothing() {
    refused_then_restart(libc::EIO, Variant::ReplacesFile);
}

/// An ignored symlink has no `origins` line, so a full `origins` does not
/// refuse it.
#[test]
fn an_ignored_symlink_needs_no_origins_line() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    m.env.overlay.fail_origin_appends(100, libc::ENOSPC, false);
    m.symlink("x.o", "USER_TARGET");
    assert!(m.try_ino("x.o").is_ok());
}

/// A short write of a file's `origins` line is cut off too, so the next
/// symlink line, which is acknowledged, does not join the half line and
/// stays readable after a crash. The failure stays non-fatal for the file.
#[test]
fn a_short_file_origin_does_not_swallow_the_next_symlink() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.env.overlay.fail_origin_appends(1, libc::ENOSPC, true);
    m.write("plain", b"content");
    m.symlink("next", "USER_TARGET");
    let m = m.crash(root);
    assert_recoverable(&m, "next", "USER_TARGET");
}

/// An existing name is refused with `EEXIST` before anything is written, so
/// a full `origins` does not turn it into `ENOSPC`.
#[test]
fn an_existing_name_is_refused_with_eexist_even_when_origins_is_full() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    m.env.overlay.fail_origin_appends(1, libc::ENOSPC, false);
    assert_eq!(
        errno_of(try_symlink(&m, "a.txt", "USER_TARGET")),
        Some(libc::EEXIST)
    );
}

/// `ln -s T existing` leaves no line in `origins`.
#[test]
fn an_existing_name_leaves_no_line_in_origins() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    assert_eq!(
        errno_of(try_symlink(&m, "a.txt", "USER_TARGET")),
        Some(libc::EEXIST)
    );
    assert!(
        !origins_text(&m).contains("USER_TARGET"),
        "{}",
        origins_text(&m)
    );
}

fn fsyncdir(m: &Mount, path: &str) -> core_vfs_reimpl::error::VfsResult<()> {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    use core_vfs_reimpl::types::OpenFlags;
    let ino = m.ino(path);
    let opened = m.fs.opendir(
        write_support::owner(),
        ino,
        OpenFlags::new(libc::O_RDONLY | libc::O_DIRECTORY),
    )?;
    let result = m.fs.fsyncdir(write_support::owner(), ino, opened.fh, false);
    m.fs.releasedir(write_support::owner(), ino, opened.fh)?;
    result
}

/// A symlink call writes its line but does not sync it: 500 symlinks wait
/// for no disk sync of `origins`, while the whole inode store is locked.
#[test]
fn many_symlinks_do_not_sync_origins_one_by_one() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    let before = m.env.overlay.origin_syncs_made();
    let start = std::time::Instant::now();
    for i in 0..500 {
        m.symlink(&format!("link{i}"), "USER_TARGET");
    }
    let elapsed = start.elapsed();
    eprintln!("500 symlinks took {elapsed:?}");
    assert_eq!(m.env.overlay.origin_syncs_made(), before, "a per-call sync");
    assert_eq!(origins_text(&m).matches("USER_TARGET").count(), 500);
}

/// The line is in the file at once (a killed jjfsd keeps it), and an
/// `fsyncdir` of the symlink's directory syncs it; a second one has nothing
/// left to sync.
#[test]
fn fsyncdir_syncs_the_origins_line_of_a_new_symlink() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.symlink("plain", "USER_TARGET");
    let before = m.env.overlay.origin_syncs_made();
    fsyncdir(&m, "").unwrap();
    assert_eq!(m.env.overlay.origin_syncs_made(), before + 1);
    fsyncdir(&m, "").unwrap();
    assert_eq!(m.env.overlay.origin_syncs_made(), before + 1);
    let m = m.crash(root);
    assert_recoverable(&m, "plain", "USER_TARGET");
}

/// A sync that fails at `fsyncdir` goes back to that call, and the line is
/// still unsynced, so the next `fsyncdir` tries again.
#[test]
fn a_failed_sync_at_fsyncdir_is_returned_and_retried() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    m.symlink("plain", "USER_TARGET");
    m.env.overlay.fail_origin_syncs(1, libc::EIO);
    assert_eq!(errno_of(fsyncdir(&m, "")), Some(libc::EIO));
    let before = m.env.overlay.origin_syncs_made();
    fsyncdir(&m, "").unwrap();
    assert_eq!(m.env.overlay.origin_syncs_made(), before + 1);
}

/// The next snapshot walk syncs the line as well (`sync_paths`).
#[test]
fn the_next_walk_syncs_the_symlink_line() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    m.symlink("plain", "USER_TARGET");
    let before = m.env.overlay.origin_syncs_made();
    m.handler().changed_entry_count().unwrap();
    assert!(m.env.overlay.origin_syncs_made() > before);
}

// An ignored symlink becomes a tracked one through a rename or a rule change
// without a `symlink` call, so no line was written for it.

/// `ln -s T x.o && mv x.o plain` with `*.o` ignored: after a crash `lost-*`
/// holds the symlink under its new name.
#[test]
fn an_ignored_symlink_renamed_to_a_tracked_name_survives_a_crash() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.symlink("x.o", "USER_TARGET");
    m.rename("x.o", "plain");
    let m = m.crash(root);
    assert_recoverable(&m, "plain", "USER_TARGET");
}

/// The same rename in a subdirectory names the whole path.
#[test]
fn an_ignored_symlink_renamed_into_a_tracked_directory_survives_a_crash() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.symlink("x.o", "USER_TARGET");
    m.rename("x.o", "src/plain");
    let m = m.crash(root);
    assert_recoverable(&m, "src/plain", "USER_TARGET");
}

/// As for a new symlink, a rename whose line cannot be written is refused and
/// changes nothing: the ignored symlink keeps its name, and nothing is made.
#[test]
fn a_rename_to_a_tracked_name_whose_line_cannot_be_written_changes_nothing() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.symlink("x.o", "USER_TARGET");
    m.env.overlay.fail_origin_appends(100, libc::ENOSPC, false);
    let ino = m.ino("");
    let result = m.fs.rename(
        write_support::owner(),
        ino,
        "x.o".as_ref(),
        ino,
        "plain".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    assert_eq!(errno_of(result), Some(libc::ENOSPC));
    m.env.overlay.fail_origin_appends(0, libc::ENOSPC, false);
    assert!(
        m.try_ino("x.o").is_ok(),
        "the ignored symlink lost its name"
    );
    assert!(m.try_ino("plain").is_err(), "plain exists after a refusal");
    assert!(
        !origins_text(&m).contains("USER_TARGET"),
        "{}",
        origins_text(&m)
    );
    let m = m.crash(root);
    assert!(m.list("").contains(&"x.o".to_owned()), "{:?}", m.list(""));
}

/// A rename of an ignored symlink to another ignored name needs no line.
#[test]
fn an_ignored_symlink_renamed_to_an_ignored_name_needs_no_line() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    m.symlink("x.o", "USER_TARGET");
    m.env.overlay.fail_origin_appends(100, libc::ENOSPC, false);
    m.rename("x.o", "y.o");
    assert!(m.try_ino("y.o").is_ok());
}

/// A rule change that stops ignoring a symlink: after a walk promoted it and
/// a crash, the symlink is served again from its index record or is under
/// `lost-*`.
#[test]
fn a_symlink_a_rule_change_promotes_survives_a_crash() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.symlink("x.o", "USER_TARGET");
    m.write(".gitignore", b"# nothing\n");
    m.handler().changed_entry_count().unwrap();
    let m = m.crash(root);
    let served = m.list("").contains(&"x.o".to_owned())
        && m.fs
            .readlink(write_support::owner(), m.ino("x.o"))
            .is_ok_and(|t| t.to_string_lossy().contains("USER_TARGET"));
    if !served {
        assert_recoverable(&m, "x.o", "USER_TARGET");
    }
}

/// The backend refuses the symlink after its line was written: the line is
/// taken back, so `origins` holds nothing of the refused call.
#[test]
fn a_symlink_the_backend_refuses_leaves_no_line_in_origins() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    jjfsd::backends::jj_directory::fail_symlink_backend(true);
    let result = try_symlink(&m, "plain", "USER_TARGET");
    jjfsd::backends::jj_directory::fail_symlink_backend(false);
    assert_eq!(errno_of(result), Some(libc::EIO));
    assert_nothing_made(&m, "plain");
}

/// Names and targets must be UTF-8 (jj paths are): a target that is not is
/// refused with nothing made and no line, rather than written mangled.
#[test]
fn a_target_that_is_not_utf8_is_refused_and_leaves_no_line() {
    use std::os::unix::ffi::OsStrExt as _;

    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    let result =
        m.fs.symlink(
            write_support::owner(),
            m.ino(""),
            "plain".as_ref(),
            std::ffi::OsStr::from_bytes(b"bad\xff\xfe\ttarget"),
        )
        .map(|_| ());
    assert_eq!(errno_of(result), Some(libc::EINVAL));
    assert_nothing_made(&m, "plain");
    assert!(origins_text(&m).is_empty(), "{:?}", origins_text(&m));
}
/// When the directory's path is not known the line names the symlink alone,
/// as `symlink-name`, and is kept in `lost-*` like the others. No filesystem
/// call reaches this form today (every directory has a path), so the test
/// calls `note_symlink` as `symlink()` does.
#[test]
fn a_symlink_in_a_directory_of_unknown_path_is_noted_as_symlink_name() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.env
        .overlay
        .note_symlink("orphan", false, "USER_TARGET", 7)
        .unwrap();
    let m = m.crash(root);
    let wanted = "symlink-name\torphan\tUSER_TARGET\t7";
    assert!(
        lost_dump(&m).lines().any(|line| line == wanted),
        "no `{wanted}` line; lost text:\n{}",
        lost_dump(&m)
    );
}
