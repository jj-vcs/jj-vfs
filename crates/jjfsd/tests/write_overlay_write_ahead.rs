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

//! Every overlay operation that adds a line to the index writes that line
//! first. A line that cannot be written (a full disk) fails the operation
//! with `ENOSPC`, or `EIO` for any other error, and the operation is not
//! performed, so nothing was acknowledged that a restart could lose. The
//! index's reserve is for removal lines only.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::types::RenameFlags;
use jjfsd::control::ControlHandler as _;
use write_support::owner;
use write_support_dirs::Mount;

const RULES: &str = "*.o\nout*/\n";

fn mount() -> (Mount, jjfsd::cas::TreeId) {
    let (cas, root) = write_support_dirs::fixture_with_rules(RULES);
    (Mount::new(cas, root.clone()), root)
}

fn index_path(m: &Mount) -> std::path::PathBuf {
    m.env.state_dir.path().join("overlay/index")
}

fn index(m: &Mount) -> String {
    std::fs::read_to_string(index_path(m)).unwrap_or_default()
}

fn data_files(m: &Mount) -> usize {
    std::fs::read_dir(m.env.state_dir.path().join("overlay/data")).map_or(0, Iterator::count)
}

fn lost(m: &Mount) -> Vec<String> {
    std::fs::read_dir(m.env.state_dir.path())
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            name.starts_with("lost-").then_some(name)
        })
        .collect()
}

fn snapshot_paths(m: &Mount) -> Vec<String> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.repo_path)
        .collect()
}

fn create(m: &Mount, name: &str) -> core_vfs_reimpl::error::VfsResult<()> {
    let flags = OpenFlags::new(libc::O_RDWR);
    let (_, opened) = m.fs.create(
        owner(),
        core_vfs_reimpl::types::INodeNo::ROOT,
        name.as_ref(),
        0o100644,
        0o022,
        flags,
    )?;
    let ino = m.try_ino(name)?;
    m.fs.release(owner(), ino, opened.fh)
}

fn rename(m: &Mount, from: &str, to: &str) -> core_vfs_reimpl::error::VfsResult<()> {
    let root = core_vfs_reimpl::types::INodeNo::ROOT;
    m.fs.rename(
        owner(),
        root,
        from.as_ref(),
        root,
        to.as_ref(),
        RenameFlags::new(0),
    )
}

fn assert_enospc<T: std::fmt::Debug>(result: core_vfs_reimpl::error::VfsResult<T>) {
    let error = result.expect_err("the operation must fail on a full disk");
    assert_eq!(error.errno(), libc::ENOSPC, "{error}");
}

/// The disk is full for the index until the test ends the failure.
fn full(m: &Mount) {
    m.env.overlay.fail_index_appends(1000);
}

fn not_full(m: &Mount) {
    m.env.overlay.fail_index_appends(0);
}

#[test]
fn a_create_whose_index_line_cannot_be_written_fails_with_enospc() {
    let (m, root) = mount();
    full(&m);
    assert_enospc(create(&m, "x.o"));
    assert!(m.try_ino("x.o").is_err(), "nothing was created");
    assert_eq!(data_files(&m), 0, "no bytes were left behind");
    not_full(&m);
    create(&m, "x.o").unwrap();
    m.write("x.o", b"bytes");
    let m = m.restart(root);
    assert_eq!(m.read("x.o"), b"bytes");
}

#[test]
fn a_create_leaves_no_acknowledged_file_missing_after_a_restart() {
    let (m, root) = mount();
    m.write("one.o", b"1");
    full(&m);
    assert_enospc(create(&m, "two.o"));
    not_full(&m);
    m.write("three.o", b"3");
    let m = m.restart(root);
    assert_eq!(m.read("one.o"), b"1");
    assert!(m.try_ino("two.o").is_err());
    assert_eq!(m.read("three.o"), b"3");
    assert!(lost(&m).is_empty(), "{:?}", lost(&m));
}

#[test]
fn a_mkdir_whose_index_line_cannot_be_written_fails_with_enospc() {
    let (m, root) = mount();
    full(&m);
    let root_ino = core_vfs_reimpl::types::INodeNo::ROOT;
    assert_enospc(m.fs.mkdir(owner(), root_ino, "out1".as_ref(), 0o40700, 0o022));
    assert!(m.try_ino("out1").is_err());
    not_full(&m);
    m.mkdir("out1");
    let m = m.restart(root);
    assert!(m.list("").contains(&"out1".to_owned()));
}

#[test]
fn a_symlink_whose_index_line_cannot_be_written_fails_with_enospc() {
    let (m, root) = mount();
    full(&m);
    let root_ino = core_vfs_reimpl::types::INodeNo::ROOT;
    assert_enospc(m.fs.symlink(owner(), root_ino, "l.o".as_ref(), "a.txt".as_ref()));
    assert!(m.try_ino("l.o").is_err());
    not_full(&m);
    m.symlink("l.o", "a.txt");
    let m = m.restart(root);
    assert!(m.list("").contains(&"l.o".to_owned()));
}

#[test]
fn a_rename_within_the_overlay_whose_line_cannot_be_written_fails_and_changes_nothing() {
    let (m, root) = mount();
    m.write("a.o", b"alpha-o");
    full(&m);
    assert_enospc(rename(&m, "a.o", "b.o"));
    assert_eq!(m.read("a.o"), b"alpha-o", "the file is where it was");
    assert!(m.try_ino("b.o").is_err());
    not_full(&m);
    // Once the disk has room the same rename works.
    rename(&m, "a.o", "b.o").unwrap();
    let m = m.restart(root);
    assert_eq!(m.read("b.o"), b"alpha-o");
    assert!(m.try_ino("a.o").is_err());
}

#[test]
fn a_failed_rename_leaves_the_file_where_a_restart_finds_it() {
    let (m, root) = mount();
    m.write("a.o", b"alpha-o");
    full(&m);
    assert_enospc(rename(&m, "a.o", "b.o"));
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"alpha-o");
    assert!(m.try_ino("b.o").is_err());
}

#[test]
fn a_rename_of_an_ignored_directory_whose_line_cannot_be_written_fails() {
    let (m, root) = mount();
    m.mkdir("out1");
    m.write("out1/f.bin", b"inside");
    full(&m);
    assert_enospc(rename(&m, "out1", "out2"));
    assert_eq!(m.read("out1/f.bin"), b"inside");
    let m = m.restart(root);
    assert_eq!(m.read("out1/f.bin"), b"inside");
    assert!(m.try_ino("out2").is_err());
}

#[test]
fn a_chmod_whose_index_line_cannot_be_written_fails_and_keeps_the_mode() {
    let (m, root) = mount();
    m.write("x.o", b"x");
    let ino = m.ino("x.o");
    let before = m.fs.getattr(owner(), ino, None).unwrap().perm;
    full(&m);
    let result = m.fs.setattr(
        owner(),
        ino,
        None,
        SetAttrRequest {
            perm: Some(0o600),
            ..Default::default()
        },
    );
    assert_enospc(result);
    assert_eq!(m.fs.getattr(owner(), ino, None).unwrap().perm, before);
    not_full(&m);
    let m = m.restart(root);
    let ino = m.ino("x.o");
    assert_eq!(m.fs.getattr(owner(), ino, None).unwrap().perm, before);
}

#[test]
fn a_chmod_of_an_ignored_directory_whose_line_cannot_be_written_fails() {
    let (m, root) = mount();
    m.mkdir("out1");
    let ino = m.ino("out1");
    let before = m.fs.getattr(owner(), ino, None).unwrap().perm;
    full(&m);
    let result = m.fs.setattr(
        owner(),
        ino,
        None,
        SetAttrRequest {
            perm: Some(0o700),
            ..Default::default()
        },
    );
    assert_enospc(result);
    let m = m.restart(root);
    let ino = m.ino("out1");
    assert_eq!(m.fs.getattr(owner(), ino, None).unwrap().perm, before);
}

/// A new file renamed to an ignored name is moved into the overlay by the
/// next snapshot. If its line cannot be written then, the file stays a change
/// of the snapshot (visible, never hidden), and the bytes stay where they
/// are.
#[test]
fn a_snapshot_that_cannot_record_a_moved_file_leaves_it_dirty() {
    let (m, root) = mount();
    m.write("n.txt", b"new bytes");
    rename(&m, "n.txt", "n.o").unwrap();
    full(&m);
    assert!(snapshot_paths(&m).contains(&"n.o".to_owned()));
    assert_eq!(m.read("n.o"), b"new bytes");
    not_full(&m);
    drop(root);
}

/// The reserve is for removal lines: a refused create leaves it held, and the
/// removal of ignored files then still frees their bytes.
#[test]
fn a_create_does_not_use_the_index_reserve() {
    let (m, root) = mount();
    m.write("old.o", &vec![b'a'; 4096]);
    let index = index_path(&m);
    assert!(jjfsd::overlay_index::reserve_held(&index));
    m.env.overlay.fill_disk_until_reserve_released();
    assert_enospc(create(&m, "new.o"));
    assert!(
        jjfsd::overlay_index::reserve_held(&index),
        "a create must leave the reserve for removals"
    );
    m.unlink("old.o");
    assert_eq!(data_files(&m), 0);
    let m = m.restart(root);
    assert!(m.try_ino("old.o").is_err());
    assert!(m.try_ino("new.o").is_err());
}

/// A line that names a file whose bytes are not there (the operation failed
/// after the line was written, and the undo line failed too) loads as
/// nothing: no file, and nothing set aside.
#[test]
fn a_stale_line_for_a_missing_file_loads_as_absent() {
    let (m, root) = mount();
    m.write("real.o", b"real");
    let stale = format!("{}set\tghost.o\tf\t999-0\t644\n", index(&m));
    let path = index_path(&m);
    let m = m.restart(root.clone());
    std::fs::write(&path, stale).unwrap();
    let m = m.restart(root);
    assert!(m.try_ino("ghost.o").is_err(), "{:?}", m.list(""));
    assert_eq!(m.read("real.o"), b"real");
    assert!(lost(&m).is_empty(), "{:?}", lost(&m));
    assert!(!index(&m).contains("ghost.o"), "{}", index(&m));
}

/// A refused rename changes nothing: the file it would have replaced is still
/// there, in the mount and after a restart, and no bytes are set aside.
#[test]
fn a_refused_rename_over_an_ignored_file_keeps_the_target() {
    let (m, root) = mount();
    m.write("a.o", b"source");
    m.write("b.o", b"target");
    full(&m);
    assert_enospc(rename(&m, "a.o", "b.o"));
    not_full(&m);
    assert_eq!(m.read("a.o"), b"source");
    assert_eq!(m.read("b.o"), b"target");
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"source");
    assert_eq!(m.read("b.o"), b"target");
    assert!(lost(&m).is_empty(), "{:?}", lost(&m));
}

/// The same for an empty ignored directory as the target.
#[test]
fn a_refused_rename_over_an_ignored_directory_keeps_the_target() {
    let (m, root) = mount();
    m.mkdir("out1");
    m.mkdir("out2");
    full(&m);
    assert_enospc(rename(&m, "out1", "out2"));
    not_full(&m);
    assert!(m.try_ino("out1").is_ok());
    assert!(m.try_ino("out2").is_ok());
    let m = m.restart(root);
    assert!(m.try_ino("out1").is_ok());
    assert!(m.try_ino("out2").is_ok());
}

/// The line before the rename's own is written, and it is the rename's
/// that is refused, after the target was taken away: the rename's line was
/// to replace the target's record, so the index still holds it, and the
/// rollback that gives the target its name back has nothing to write.
#[test]
fn a_rename_refused_after_removing_its_target_puts_the_target_back() {
    let (m, root) = mount();
    m.write("a.o", b"source");
    m.write("b.o", b"target");
    // The room check fits; the rename's line, which also replaces the target's
    // record, does not.
    m.env.overlay.fail_index_appends_after(1, 1000);
    assert_enospc(rename(&m, "a.o", "b.o"));
    not_full(&m);
    assert_eq!(m.read("a.o"), b"source");
    assert_eq!(m.read("b.o"), b"target");
    snapshot_paths(&m);
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"source");
    assert_eq!(m.read("b.o"), b"target");
    assert!(lost(&m).is_empty(), "{:?}", lost(&m));
}

/// A visible file over an ignored one: the target's removal is written, the
/// backend refuses the name, and the disk is full. The rollback's line that
/// records the target again is queued, not refused, and a snapshot writes it.
#[test]
fn a_target_removed_from_the_index_is_recorded_again_on_a_full_disk() {
    let (m, root) = mount();
    m.write("new.txt", b"source");
    m.write("b.o", b"target");
    m.env.overlay.fail_index_appends_after(1, 1000);
    jjfsd::backends::jj_directory::fail_nth_add_child(0);
    let refused = rename(&m, "new.txt", "b.o");
    jjfsd::backends::jj_directory::fail_nth_add_child(-1);
    assert_eq!(refused.expect_err("the add fails").errno(), libc::EIO);
    not_full(&m);
    assert_eq!(m.read("new.txt"), b"source");
    assert_eq!(m.read("b.o"), b"target");
    snapshot_paths(&m);
    let m = m.restart(root);
    assert_eq!(m.read("b.o"), b"target");
}

fn mknod_error(m: &Mount, name: &str) -> i32 {
    m.fs.mknod(
        owner(),
        core_vfs_reimpl::types::INodeNo::ROOT,
        name.as_ref(),
        0o100644,
        0o022,
        0,
    )
    .expect_err("the name exists")
    .errno()
}

#[test]
fn a_mknod_at_an_existing_ignored_name_keeps_that_entrys_record() {
    let (m, root) = mount();
    m.write("x.o", b"bytes");
    assert_eq!(mknod_error(&m, "x.o"), libc::EEXIST);
    let m = m.restart(root);
    assert_eq!(m.read("x.o"), b"bytes");
    assert!(lost(&m).is_empty(), "{:?}", lost(&m));
}

#[test]
fn a_mkdir_at_an_existing_ignored_name_keeps_that_entrys_record() {
    let (m, root) = mount();
    let root_ino = core_vfs_reimpl::types::INodeNo::ROOT;
    m.fs.mkdir(owner(), root_ino, "out1".as_ref(), 0o40700, 0o022)
        .unwrap();
    let error =
        m.fs.mkdir(owner(), root_ino, "out1".as_ref(), 0o40755, 0o022)
            .expect_err("the name exists");
    assert_eq!(error.errno(), libc::EEXIST);
    let m = m.restart(root);
    let ino = m.ino("out1");
    assert_eq!(m.fs.getattr(owner(), ino, None).unwrap().perm, 0o700);
    assert!(lost(&m).is_empty(), "{:?}", lost(&m));
}

#[test]
fn a_symlink_at_an_existing_ignored_name_keeps_that_entrys_record() {
    let (m, root) = mount();
    m.write("x.o", b"bytes");
    let error =
        m.fs.symlink(
            owner(),
            core_vfs_reimpl::types::INodeNo::ROOT,
            "x.o".as_ref(),
            "a.txt".as_ref(),
        )
        .expect_err("the name exists");
    assert_eq!(error.errno(), libc::EEXIST);
    let m = m.restart(root);
    assert_eq!(m.read("x.o"), b"bytes");
    assert!(lost(&m).is_empty(), "{:?}", lost(&m));
}

/// An overlay file renamed to a visible name leaves the index by a removal
/// line, which the reserve is for. No other line is written after the rename,
/// so none waits at the head of the queue and keeps the removals behind it
/// from freeing space.
#[test]
fn a_rename_of_an_ignored_file_to_a_visible_name_writes_only_a_removal_on_a_full_disk() {
    let (m, root) = mount();
    m.write("x.o", b"moves out");
    m.write("y.o", &vec![b'y'; 4096]);
    let before = data_files(&m);
    m.env.overlay.fill_disk_until_reserve_released();
    rename(&m, "x.o", "x.txt").unwrap();
    m.unlink("y.o");
    assert_eq!(
        data_files(&m),
        before - 1,
        "the bytes of the removed file are freed"
    );
    let m = m.restart(root);
    assert!(m.try_ino("y.o").is_err());
}

/// A directory that keeps ignored entries below it moves out of the overlay
/// with a line written first, and is refused when the line cannot be.
#[test]
fn a_rename_of_an_ignored_directory_with_ignored_files_to_a_visible_name_is_refused_on_a_full_disk()
{
    let (m, root) = mount();
    m.mkdir("out1");
    m.write("out1/f.o", b"inside");
    full(&m);
    assert_enospc(rename(&m, "out1", "kept"));
    not_full(&m);
    assert_eq!(m.read("out1/f.o"), b"inside");
    assert!(m.try_ino("kept").is_err());
    let m = m.restart(root);
    assert_eq!(m.read("out1/f.o"), b"inside");
}

fn link(m: &Mount, from: &str, to: &str) -> core_vfs_reimpl::error::VfsResult<()> {
    m.link(from, to).map(|_| ())
}

fn link_lines(m: &Mount) -> usize {
    index(m)
        .lines()
        .filter(|line| line.starts_with("link\t"))
        .count()
}

#[test]
fn a_link_whose_index_line_cannot_be_written_fails_with_enospc() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    full(&m);
    assert_enospc(link(&m, "a.o", "b.o"));
    assert!(m.try_ino("b.o").is_err(), "no second name was made");
    assert_eq!(m.attr("a.o").nlink, 1);
    assert_eq!(link_lines(&m), 0, "{}", index(&m));
    not_full(&m);
    // Once the disk has room the same link works, and a restart keeps it.
    link(&m, "a.o", "b.o").unwrap();
    let m = m.restart(root);
    assert_eq!(m.attr("a.o").ino, m.attr("b.o").ino);
    assert_eq!(m.attr("a.o").nlink, 2);
}

#[test]
fn a_refused_link_leaves_no_second_name_after_a_restart() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    full(&m);
    assert_enospc(link(&m, "a.o", "b.o"));
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"object");
    assert!(m.try_ino("b.o").is_err());
    assert_eq!(m.attr("a.o").nlink, 1);
    assert!(lost(&m).is_empty(), "{:?}", lost(&m));
}

#[test]
fn a_link_of_a_symlink_whose_index_line_cannot_be_written_fails_with_enospc() {
    let (m, _) = mount();
    m.symlink("l.o", "a.txt");
    full(&m);
    assert_enospc(link(&m, "l.o", "k.o"));
    assert!(m.try_ino("k.o").is_err());
}

#[test]
fn a_link_does_not_use_the_index_reserve() {
    let (m, root) = mount();
    m.write("a.o", &vec![b'a'; 4096]);
    let index = index_path(&m);
    assert!(jjfsd::overlay_index::reserve_held(&index));
    m.env.overlay.fill_disk_until_reserve_released();
    assert_enospc(link(&m, "a.o", "b.o"));
    assert!(
        jjfsd::overlay_index::reserve_held(&index),
        "a link must leave the reserve for removals"
    );
    m.unlink("a.o");
    assert_eq!(data_files(&m), 0);
    let m = m.restart(root);
    assert!(m.try_ino("b.o").is_err());
}

/// The line is written before the name is made; if making it fails after
/// that, the line is taken back, so a restart does not bring back a name
/// whose `link` call failed.
#[test]
fn a_link_that_fails_after_its_line_was_written_takes_the_line_back() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    jjfsd::backends::jj_directory::fail_add_child(true);
    let result = link(&m, "a.o", "b.o");
    jjfsd::backends::jj_directory::fail_add_child(false);
    assert!(result.is_err());
    assert!(m.try_ino("b.o").is_err());
    let records = jjfsd::overlay_index::load(&index_path(&m)).unwrap();
    assert!(!records.contains_key("b.o"), "{records:?}");
    let m = m.restart(root);
    assert!(m.try_ino("b.o").is_err(), "{:?}", m.list(""));
    assert_eq!(m.attr("a.o").nlink, 1);
    assert_eq!(m.read("a.o"), b"object");
}

/// A rule change shows `b.o`, which the next snapshot splits off its link.
/// The split writes no new line (the name leaves the index with a removal,
/// which is queued and retried like any removal), so a full disk neither
/// refuses it nor loses a write: the name is reported, and a restart finds
/// both files.
#[test]
fn a_split_on_a_full_disk_is_reported_and_loses_nothing() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    link(&m, "a.o", "b.o").unwrap();
    m.write(".gitignore", b"a.o\n");
    full(&m);
    assert!(snapshot_paths(&m).contains(&"b.o".to_owned()));
    assert_eq!(m.read("b.o"), b"object");
    assert_eq!(m.read("a.o"), b"object");
    not_full(&m);
    snapshot_paths(&m);
    let tree = m.env.overlay.root_tree_id();
    let m = m.crash(tree);
    assert_eq!(m.read("a.o"), b"object");
    drop(root);
}

/// Unlinking one name of a linked file is a removal: it is acknowledged on a
/// full disk, its line is retried, and the other name keeps the bytes.
#[test]
fn an_unlink_of_one_name_on_a_full_disk_keeps_the_other_name() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    link(&m, "a.o", "b.o").unwrap();
    full(&m);
    m.unlink("b.o");
    assert_eq!(m.read("a.o"), b"object");
    not_full(&m);
    snapshot_paths(&m);
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"object");
    assert!(m.try_ino("b.o").is_err());
}

/// The first link rewrites the index to add its `version` header. When the
/// new file cannot be opened, the link is refused, and what is made afterwards
/// is still there after a restart.
#[test]
fn a_link_refused_by_a_failed_index_reopen_loses_nothing_made_later() {
    let (m, root) = mount();
    m.write("a.o", b"object");
    m.env.overlay.fail_next_index_reopen();
    let error = link(&m, "a.o", "b.o").expect_err("the index could not be opened");
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert!(m.try_ino("b.o").is_err(), "no second name was made");
    assert_eq!(m.attr("a.o").nlink, 1);
    m.write("c.o", b"made later");
    assert!(!m.env.overlay.classifier().index_unwritten());
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"object");
    assert!(m.try_ino("b.o").is_err());
    assert_eq!(m.read("c.o"), b"made later");
    assert!(lost(&m).is_empty(), "{:?}", lost(&m));
}

fn exchange(m: &Mount, a: &str, b: &str) -> core_vfs_reimpl::error::VfsResult<()> {
    let root = core_vfs_reimpl::types::INodeNo::ROOT;
    m.fs.rename(
        owner(),
        root,
        a.as_ref(),
        root,
        b.as_ref(),
        RenameFlags::EXCHANGE,
    )
}

/// The records of an exchange's first move (the other entry set aside, and the
/// entry moved to its name) are one append, so a refusal cannot leave the
/// other entry set aside without the move that follows (a crash that cuts the
/// append can, and the next start gives it a path again; see
/// `write_overlay_exchange_crash`). The exchange's appends: a room check for
/// each of the two names, then one line group for each of the two moves.
#[test]
fn an_exchange_writes_each_set_aside_and_its_move_as_one_append() {
    let (m, _root) = mount();
    m.write("a.o", b"A");
    m.write("b.o", b"B");
    let before = m.env.overlay.index_appends_made();
    exchange(&m, "a.o", "b.o").unwrap();
    assert_eq!(m.env.overlay.index_appends_made() - before, 4);
}

/// The disk fills at every point of an exchange of two ignored files: it is
/// either made, or refused with both names where they were. The lines that
/// undo a refused exchange are queued, never refused, so no name is lost, and
/// after a restart each file has its own bytes and nothing was set aside.
#[test]
fn an_exchange_refused_on_a_full_disk_puts_both_names_back() {
    let mut refused = 0;
    for pass in 0..8 {
        let (m, root) = mount();
        m.write("a.o", b"A");
        m.write("b.o", b"B");
        m.env.overlay.fail_index_appends_after(pass, 1000);
        let result = exchange(&m, "a.o", "b.o");
        not_full(&m);
        let (a, b): (&[u8], &[u8]) = match result {
            Ok(()) => (b"B", b"A"),
            Err(error) => {
                assert_eq!(error.errno(), libc::ENOSPC, "{error}");
                refused += 1;
                (b"A", b"B")
            }
        };
        assert_eq!(m.read("a.o"), a, "pass {pass}");
        assert_eq!(m.read("b.o"), b, "pass {pass}");
        snapshot_paths(&m);
        let m = m.restart(root);
        assert_eq!(m.read("a.o"), a, "pass {pass}, after a restart");
        assert_eq!(m.read("b.o"), b, "pass {pass}, after a restart");
        assert!(lost(&m).is_empty(), "pass {pass}: {:?}", lost(&m));
    }
    assert_eq!(
        refused, 4,
        "the seam must refuse the exchange at four passes"
    );
}

/// A name that waits to be linked gives way to a new entry, which then fails:
/// its bytes and its record come back. Meanwhile another inode lets go of the
/// same bytes: they are deleted before they come back, or not at all.
#[test]
fn bytes_that_come_back_are_not_deleted() {
    use std::sync::mpsc;
    use std::time::Duration;

    let state = tempfile::tempdir().unwrap();
    let (signal, _receiver) = jjfsd::control::DirtySignal::new();
    let (_cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let overlay = jjfsd::overlay::Overlay::new(state.path(), root, signal).unwrap();
    let bytes = overlay.new_ignored_path();
    std::fs::write(&bytes, b"bytes").unwrap();
    let entry = jjfsd::overlay_index::Persist {
        kind: jjfsd::overlay_index::PersistKind::File { executable: false },
        data: bytes.file_name().unwrap().to_str().unwrap().to_owned(),
        perm: None,
    };
    let classifier = overlay.classifier();
    classifier.restore_record("x.o", &entry);
    overlay.defer_link("", "x.o".to_owned(), entry);
    let claimed = overlay.claim_waiting("", "x.o");
    assert!(!bytes.exists(), "set aside");
    let (arrived, arrives) = mpsc::channel();
    let (go_on, goes_on) = mpsc::channel::<()>();
    classifier.before_delete(Box::new(move || {
        arrived.send(()).unwrap();
        // The other thread may have to wait for this one.
        let _ = goes_on.recv_timeout(Duration::from_secs(1));
    }));
    std::thread::scope(|scope| {
        scope.spawn(|| classifier.discard_bytes(bytes.clone()));
        arrives.recv_timeout(Duration::from_secs(20)).unwrap();
        overlay.restore_waiting(claimed);
        let _ = go_on.send(());
    });
    assert_eq!(std::fs::read(&bytes).unwrap(), b"bytes");
}

/// The same, but the deletion of the bytes already waits for a full disk, and
/// another request writes the index just when they are back.
#[test]
fn bytes_that_come_back_are_not_deleted_by_a_waiting_discard() {
    let state = tempfile::tempdir().unwrap();
    let (signal, _receiver) = jjfsd::control::DirtySignal::new();
    let (_cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let overlay = jjfsd::overlay::Overlay::new(state.path(), root, signal).unwrap();
    let overlay = std::sync::Arc::new(overlay);
    let bytes = overlay.new_ignored_path();
    std::fs::write(&bytes, b"bytes").unwrap();
    let entry = jjfsd::overlay_index::Persist {
        kind: jjfsd::overlay_index::PersistKind::File { executable: false },
        data: bytes.file_name().unwrap().to_str().unwrap().to_owned(),
        perm: None,
    };
    let classifier = overlay.classifier();
    classifier.restore_record("x.o", &entry);
    overlay.defer_link("", "x.o".to_owned(), entry.clone());
    classifier.fail_index_appends(1000, false);
    classifier.forget_path("other");
    assert!(classifier.index_unwritten());
    classifier.discard_bytes(bytes.clone());
    let claimed = overlay.claim_waiting("", "x.o");
    assert!(!bytes.exists(), "set aside");
    // The disk has room again.
    classifier.fail_index_appends(0, false);
    let settled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (hooked, seen) = (overlay.clone(), settled.clone());
    overlay.set_test_hook(Some(std::sync::Arc::new(move |point: &str| {
        if point == "waiting:bytes-back" {
            let other = hooked.clone();
            let settle = move || other.classifier().try_repair_index().unwrap();
            std::thread::spawn(settle).join().unwrap();
            seen.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    })));
    overlay.restore_waiting(claimed);
    // The hook holds the overlay.
    overlay.set_test_hook(None);
    assert!(settled.load(std::sync::atomic::Ordering::SeqCst));
    assert!(classifier.is_last_record("x.o", &entry));
    assert_eq!(std::fs::read(&bytes).ok().as_deref(), Some(&b"bytes"[..]));
}

/// `fsync` of an ignored file makes its name and its record durable too: the
/// bytes file's entry lives in `overlay/data` and its record in the index, so
/// both are synced, and the index first has its queued lines written. A
/// tracked or new visible file needs neither.
#[test]
fn fsync_of_an_ignored_file_syncs_the_overlay_data_directory_and_the_index() {
    let (m, _root) = mount();
    let fsync = |name: &str| {
        let (ino, fh) = m.open_write(name);
        m.fs.write(owner(), ino, fh, 0, b"bytes").unwrap();
        let before = m.env.overlay.overlay_syncs();
        m.fs.fsync(owner(), ino, fh, false).unwrap();
        m.fs.release(owner(), ino, fh).unwrap();
        let after = m.env.overlay.overlay_syncs();
        (after.0 - before.0, after.1 - before.1)
    };
    assert_eq!(fsync("x.o"), (1, 1), "an ignored file");
    assert_eq!(fsync("visible.txt"), (0, 0), "a visible file");
}

fn fsyncdir(m: &Mount) -> core_vfs_reimpl::error::VfsResult<()> {
    let root = core_vfs_reimpl::types::INodeNo::ROOT;
    let flags = OpenFlags::new(libc::O_RDONLY | libc::O_DIRECTORY);
    let opened = m.fs.opendir(owner(), root, flags)?;
    let result = m.fs.fsyncdir(owner(), root, opened.fh, false);
    m.fs.releasedir(owner(), root, opened.fh)?;
    result
}

/// The usual durable save writes a temporary file, syncs it, renames it over
/// the old one and syncs the directory. For ignored files the rename is a line
/// in the index, so that is what has to be on the disk then.
#[test]
fn fsyncdir_syncs_the_rename_of_an_ignored_file() {
    let (m, _root) = mount();
    m.write("x.o", b"old");
    let (ino, fh) = m.open_write("new.o");
    m.fs.write(owner(), ino, fh, 0, b"new").unwrap();
    m.fs.fsync(owner(), ino, fh, false).unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
    rename(&m, "new.o", "x.o").unwrap();
    let before = m.env.overlay.overlay_syncs();
    fsyncdir(&m).unwrap();
    let after = m.env.overlay.overlay_syncs();
    assert_eq!((after.0 - before.0, after.1 - before.1), (1, 1));
}

fn index_inode(m: &Mount) -> u64 {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(index_path(m)).unwrap().ino()
}

/// The kernel reports a failed write-back once and takes its pages for clean
/// then. So another sync of the same file would succeed without the lines.
#[test]
fn after_a_failed_index_sync_the_next_one_writes_the_index_anew() {
    let (m, _root) = mount();
    m.write("x.o", b"bytes");
    let classifier = m.env.overlay.classifier();
    classifier.before_index_sync(Box::new(|| {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }));
    let before = index_inode(&m);
    assert_eq!(fsyncdir(&m).unwrap_err().errno(), libc::EIO);
    fsyncdir(&m).unwrap();
    let anew = index_inode(&m);
    assert_ne!(anew, before, "the old file was only synced again");
    fsyncdir(&m).unwrap();
    assert_eq!(index_inode(&m), anew, "once is enough");
}

/// The index that is written anew takes the place of the old one by a rename,
/// which is on the disk only once the directory is. An fsync that says less
/// than that would lose what it promised with the power.
#[test]
fn an_fsync_succeeds_only_if_the_new_index_has_its_name_on_the_disk() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let error = || std::io::Error::from_raw_os_error(libc::EIO);
    // Which syncs of the directory fail, in the order in which they come, and
    // whether a file is synced or its directory.
    let fails = [[false, true], [true, false], [true, true]];
    for (fails, file) in fails.into_iter().flat_map(|it| [(it, true), (it, false)]) {
        let (m, _root) = mount();
        let (ino, fh) = m.open_write("x.o");
        m.fs.write(owner(), ino, fh, 0, b"bytes").unwrap();
        let classifier = m.env.overlay.classifier();
        classifier.before_index_sync(Box::new(move || Err(error())));
        let fsync = || match file {
            true => m.fs.fsync(owner(), ino, fh, false),
            false => fsyncdir(&m),
        };
        assert_eq!(fsync().unwrap_err().errno(), libc::EIO);

        // Which index each of them has found, and if it succeeded.
        let syncs = Rc::new(RefCell::new(Vec::new()));
        let index = index_path(&m);
        let log = syncs.clone();
        jjfsd::overlay_index::at_directory_sync(Some(Box::new(move || {
            use std::os::unix::fs::MetadataExt as _;
            let mut log = log.borrow_mut();
            let fails = fails.get(log.len()).copied().unwrap_or(false);
            log.push((std::fs::metadata(&index).unwrap().ino(), !fails));
            if fails { Err(error()) } else { Ok(()) }
        })));
        let is_durable = || syncs.borrow().last() == Some(&(index_inode(&m), true));
        let first = fsync();
        assert!(syncs.borrow().len() >= 2, "{fails:?} {file}: {syncs:?}");
        assert_eq!(first.is_ok(), is_durable(), "{fails:?} {file}: {syncs:?}");
        fsync().unwrap();
        assert!(is_durable(), "{fails:?} {file}: {syncs:?}");
        jjfsd::overlay_index::at_directory_sync(None);
        m.fs.release(owner(), ino, fh).unwrap();
    }
}

/// Every change of a name needs the index, so none may wait for the `fsync` of
/// somebody else.
#[test]
fn an_fsync_that_waits_for_the_disk_does_not_keep_the_index() {
    use std::sync::mpsc;
    use std::time::Duration;

    let (m, _root) = mount();
    let (ino, fh) = m.open_write("x.o");
    m.fs.write(owner(), ino, fh, 0, b"bytes").unwrap();
    let classifier = m.env.overlay.classifier();
    let (waiting, waits) = mpsc::channel();
    let (go_on, held) = mpsc::channel::<()>();
    classifier.before_index_sync(Box::new(move || {
        waiting.send(()).unwrap();
        // Ends also when the test fails.
        let _ = held.recv_timeout(Duration::from_secs(20));
        Ok(())
    }));
    let free = std::thread::scope(|scope| {
        let fsync = scope.spawn(|| m.fs.fsync(owner(), ino, fh, false));
        waits
            .recv_timeout(Duration::from_secs(20))
            .expect("the fsync does not use the way without the lock");
        let (used, uses) = mpsc::channel();
        scope.spawn(move || used.send(classifier.index_unwritten()));
        let free = uses.recv_timeout(Duration::from_secs(5));
        drop(go_on);
        fsync.join().unwrap().unwrap();
        free
    });
    assert_eq!(free, Ok(false), "the index was in use");
    m.fs.release(owner(), ino, fh).unwrap();
}

/// A sync that fails is the error of its `fsyncdir`, and the next one tries
/// again. Once it is made, there is nothing left to wait for.
#[test]
fn a_failed_index_sync_at_fsyncdir_is_returned_and_retried() {
    let (m, _root) = mount();
    m.write("x.o", b"bytes");
    let syncs = || m.env.overlay.overlay_syncs().1;
    m.env.overlay.classifier().before_index_sync(Box::new(|| {
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }));
    let error = fsyncdir(&m).expect_err("the disk failed");
    assert_eq!(error.errno(), libc::EIO, "{error}");
    let before = syncs();
    fsyncdir(&m).unwrap();
    assert_eq!(syncs(), before + 1, "tried again");
    fsyncdir(&m).unwrap();
    assert_eq!(syncs(), before + 1, "nothing is left to sync");
    m.write("y.o", b"bytes");
    fsyncdir(&m).unwrap();
    assert_eq!(syncs(), before + 2, "a new line");
}

/// A compaction puts another file in the place of the index while an fsyncdir
/// waits for the disk. What that wait has synced is the old file. Nothing else
/// waits meanwhile.
#[test]
fn a_sync_of_the_index_before_a_compaction_says_nothing_about_the_new_one() {
    use std::sync::mpsc;
    use std::time::Duration;

    let (m, _root) = mount();
    for n in 0..2 {
        m.write(&format!("f{n}.o"), b"bytes");
    }
    for (from, to) in [("f0.o", "g0.o"), ("g0.o", "h0.o"), ("h0.o", "i0.o")] {
        rename(&m, from, to).unwrap();
    }
    let classifier = m.env.overlay.classifier();
    let (waiting, waits) = mpsc::channel();
    let (go_on, held) = mpsc::channel::<()>();
    classifier.before_index_sync(Box::new(move || {
        waiting.send(()).unwrap();
        // Ends when the test lets it go on, or has failed.
        let _ = held.recv_timeout(Duration::from_secs(20));
        Ok(())
    }));
    std::thread::scope(|scope| {
        let synced = scope.spawn(|| fsyncdir(&m));
        let began = waits.recv_timeout(Duration::from_secs(20));
        began.expect("no sync began");
        let before = index_inode(&m);
        classifier.set_compaction_slack(0);
        m.env.overlay.compact_index();
        assert_ne!(index_inode(&m), before, "no compaction happened");
        // A line of the new index, after the old sync began. The rename waits
        // for no disk, though it is in the directory that is synced.
        rename(&m, "f1.o", "late.o").unwrap();
        assert!(go_on.send(()).is_ok(), "the rename waited for the sync");
        synced.join().unwrap().unwrap();
    });
    let before = m.env.overlay.overlay_syncs().1;
    fsyncdir(&m).unwrap();
    let after = m.env.overlay.overlay_syncs().1;
    assert_eq!(after, before + 1, "the rename to late.o was never synced");
}
