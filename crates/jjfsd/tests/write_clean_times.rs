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

//! A clean (tracked, unchanged) file keeps its mtime across a restart of
//! jjfsd, so a build tool that compares mtimes (`cargo`, `make`) does not
//! rebuild what did not change. A checkout that changes the file's content
//! moves the mtime forward, never backwards.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use core_vfs_reimpl::filesystem::Filesystem as _;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use write_support::owner;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::symlink;
use write_support_dirs::tree;

fn mtime(m: &Mount, path: &str) -> SystemTime {
    m.fs.getattr(owner(), m.ino(path), None).unwrap().mtime
}

fn pause() {
    std::thread::sleep(Duration::from_millis(20));
}

/// The fixture's root with `a.txt` and `src/main.rs` replaced.
fn root_with(m: &Mount, a: &[u8], main: &[u8]) -> TreeId {
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(main)),
        tree("deep", deep),
    ]);
    cas.insert_tree(vec![
        file("a.txt", cas.insert_file(a)),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

#[test]
fn a_clean_file_keeps_its_mtime_across_a_restart() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let before = mtime(&m, "a.txt");
    let deep = mtime(&m, "src/deep/x");
    pause();
    let m = m.restart(root);
    assert_eq!(mtime(&m, "a.txt"), before);
    assert_eq!(mtime(&m, "src/deep/x"), deep);
}

#[test]
fn a_clean_file_keeps_its_mtime_across_many_restarts() {
    let (cas, root) = write_support_dirs::fixture();
    let mut m = Mount::new(cas, root.clone());
    let before = mtime(&m, "a.txt");
    for _ in 0..3 {
        pause();
        m = m.restart(root.clone());
        assert_eq!(mtime(&m, "a.txt"), before);
    }
}

#[test]
fn a_checkout_that_leaves_a_file_alone_keeps_its_mtime_across_a_restart() {
    let m = Mount::fixture();
    let a = mtime(&m, "a.txt");
    let lib = mtime(&m, "src/lib.rs");
    pause();
    let other = root_with(&m, b"alpha", b"changed main");
    m.handler().checkout(&other, None).unwrap();
    pause();
    let m = m.restart(other);
    assert_eq!(mtime(&m, "a.txt"), a);
    assert_eq!(mtime(&m, "src/lib.rs"), lib);
}

#[test]
fn a_checkout_that_changes_a_file_moves_its_mtime_forward_across_a_restart() {
    let m = Mount::fixture();
    let main = mtime(&m, "src/main.rs");
    pause();
    let other = root_with(&m, b"alpha", b"changed main");
    m.handler().checkout(&other, None).unwrap();
    let after = mtime(&m, "src/main.rs");
    assert!(after > main);
    pause();
    let m = m.restart(other);
    assert_eq!(mtime(&m, "src/main.rs"), after, "stable once changed");
}

#[test]
fn a_file_changed_while_jjfsd_was_down_gets_a_later_mtime() {
    let m = Mount::fixture();
    let main = mtime(&m, "src/main.rs");
    let a = mtime(&m, "a.txt");
    pause();
    let other = root_with(&m, b"alpha", b"changed main");
    // The workspace moved to another tree while no jjfsd ran.
    let m = m.restart(other);
    assert!(mtime(&m, "src/main.rs") > main);
    assert_eq!(mtime(&m, "a.txt"), a);
}

#[test]
fn a_content_change_that_is_reverted_never_moves_the_mtime_backwards() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let original = mtime(&m, "src/main.rs");
    pause();
    let other = root_with(&m, b"alpha", b"changed main");
    m.handler().checkout(&other, None).unwrap();
    let changed = mtime(&m, "src/main.rs");
    pause();
    m.handler().checkout(&root, None).unwrap();
    let reverted = mtime(&m, "src/main.rs");
    assert!(changed > original);
    assert!(reverted > changed);
    pause();
    let m = m.restart(root);
    assert_eq!(mtime(&m, "src/main.rs"), reverted);
}

#[test]
fn a_file_committed_by_a_snapshot_keeps_its_mtime_across_a_restart() {
    let m = Mount::fixture();
    m.write("a.txt", b"v1");
    let outcome = m.handler().snapshot().unwrap();
    let new_root = root_with(&m, b"v1", b"main");
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    let committed = mtime(&m, "a.txt");
    pause();
    let m = m.restart(new_root);
    assert_eq!(mtime(&m, "a.txt"), committed);
}

#[test]
fn a_dirty_file_keeps_its_own_mtime() {
    let m = Mount::fixture();
    m.write("a.txt", b"edited");
    let edited = mtime(&m, "a.txt");
    pause();
    m.write("a.txt", b"edited again");
    assert!(mtime(&m, "a.txt") > edited);
}

fn wide_tree(files: usize) -> (Arc<FakeCas>, TreeId) {
    let cas = Arc::new(FakeCas::new());
    let entries = (0..files)
        .map(|i| {
            file(
                &format!("f{i:05}.rs"),
                cas.insert_file(format!("c{i}").as_bytes()),
            )
        })
        .collect();
    let root = cas.insert_tree(entries);
    (cas, root)
}

#[test]
fn ten_thousand_files_keep_their_mtimes_and_the_state_stays_small() {
    const FILES: usize = 10_000;
    let (cas, root) = wide_tree(FILES);
    let m = Mount::new(cas, root.clone());
    let started = std::time::Instant::now();
    let before: Vec<SystemTime> = (0..FILES)
        .map(|i| mtime(&m, &format!("f{i:05}.rs")))
        .collect();
    eprintln!("stat of {FILES} clean files: {:?}", started.elapsed());
    pause();
    let m = m.restart(root.clone());
    let started = std::time::Instant::now();
    let after: Vec<SystemTime> = (0..FILES)
        .map(|i| mtime(&m, &format!("f{i:05}.rs")))
        .collect();
    eprintln!("stat after a restart: {:?}", started.elapsed());
    assert_eq!(before, after);

    // One record per file, and restarts do not make it grow.
    let size = |m: &Mount| {
        std::fs::read_dir(m.env.state_dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.metadata().unwrap().len())
            .sum::<u64>()
    };
    let first = size(&m);
    assert!(first < FILES as u64 * 200, "state is {first} bytes");
    let mut m = m;
    for _ in 0..3 {
        m = m.restart(root.clone());
        for i in 0..FILES {
            mtime(&m, &format!("f{i:05}.rs"));
        }
    }
    assert!(size(&m) <= first + 1024, "state grew to {}", size(&m));
}

#[test]
fn a_restore_after_a_dirty_edit_moves_the_mtime_forward() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let original = mtime(&m, "a.txt");
    pause();
    m.write("a.txt", b"edited");
    let edited = mtime(&m, "a.txt");
    assert!(edited > original);
    pause();
    // `jj restore`: snapshot the edit, then check out the original tree.
    let outcome = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(&root, Some(outcome.snapshot_gen))
        .unwrap();
    let restored = mtime(&m, "a.txt");
    assert!(
        restored > edited,
        "restored {restored:?} <= edited {edited:?} (original {original:?})"
    );
}

#[test]
fn a_revert_across_a_restart_moves_the_mtime_forward() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let original = mtime(&m, "src/main.rs");
    pause();
    let other = root_with(&m, b"alpha", b"changed main");
    m.handler().checkout(&other, None).unwrap();
    let changed = mtime(&m, "src/main.rs");
    assert!(changed > original);
    pause();
    let m = m.restart(other);
    assert_eq!(mtime(&m, "src/main.rs"), changed);
    m.handler().checkout(&root, None).unwrap();
    assert!(mtime(&m, "src/main.rs") > changed);
    pause();
    let m = m.restart(root.clone());
    let r = mtime(&m, "src/main.rs");
    assert!(r > changed);
}

#[test]
fn a_tree_reverted_while_jjfsd_was_down_gets_a_later_mtime() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let original = mtime(&m, "src/main.rs");
    pause();
    let other = root_with(&m, b"alpha", b"changed main");
    m.handler().checkout(&other, None).unwrap();
    let changed = mtime(&m, "src/main.rs");
    pause();
    let m = m.restart(root.clone());
    assert!(mtime(&m, "src/main.rs") > changed, "original {original:?}");
}

#[test]
fn a_restart_while_a_file_is_dirty_never_brings_back_an_older_time() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let original = mtime(&m, "a.txt");
    pause();
    m.write("a.txt", b"edited");
    pause();
    // The dirty bytes are set aside by the restart; the tree is unchanged.
    let m = m.restart(root);
    assert!(mtime(&m, "a.txt") > original);
}

#[test]
fn a_deleted_and_recreated_path_does_not_get_an_older_time() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let original = mtime(&m, "a.txt");
    pause();
    m.unlink("a.txt");
    pause();
    let m = m.restart(root);
    assert!(mtime(&m, "a.txt") > original);
}

#[test]
fn a_file_moved_away_then_recreated_and_committed_never_goes_back_in_time() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let original = mtime(&m, "a.txt");
    pause();
    m.rename("a.txt", "b.txt");
    m.write("a.txt", b"changed");
    let changed = mtime(&m, "a.txt"); // a build tool sees this
    assert!(changed > original);
    pause();
    m.write("a.txt", b"alpha"); // back to the committed bytes
    let back = mtime(&m, "a.txt");
    let outcome = m.handler().snapshot().unwrap();
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let new_root = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        file("b.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    pause();
    let m = m.restart(new_root);
    let after = mtime(&m, "a.txt");
    assert!(
        after > changed,
        "after {after:?} <= changed {changed:?} (original {original:?}, back {back:?})"
    );
}

#[test]
fn a_committed_edit_then_a_restart_then_a_restore_moves_the_mtime_forward() {
    // Write in place (forget runs), commit, restart without a stat, restore.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let original = mtime(&m, "a.txt");
    pause();
    m.write("a.txt", b"edited");
    let edited = mtime(&m, "a.txt");
    let outcome = m.handler().snapshot().unwrap();
    let edited_root = root_with(&m, b"edited", b"main");
    m.handler()
        .checkout(&edited_root, Some(outcome.snapshot_gen))
        .unwrap();
    pause();
    let m = m.restart(edited_root);
    m.handler().checkout(&root, None).unwrap();
    let r = mtime(&m, "a.txt");
    assert!(
        r > edited,
        "r {r:?} edited {edited:?} original {original:?}"
    );
}

#[test]
fn an_ignored_file_where_an_unread_checkout_dropped_a_record_never_brings_it_back() {
    // `d/gen.rs` is tracked in A and stat'ed (T1). After a restart `d` is
    // unread, so the checkout to B (which drops `d/gen.rs`, ignored there)
    // only resets `d`. The build then generates an ignored `d/gen.rs` (shown
    // at T2 > T1) and cleans it. After another restart the checkout back to A
    // again only resets the unread `d`. The file must not show T1 again.
    let cas = Arc::new(FakeCas::new());
    let rules = cas.insert_file(b"gen.rs\n");
    let keep = cas.insert_file(b"keep");
    let tree_a = cas.insert_tree(vec![
        file("gen.rs", cas.insert_file(b"generated in A")),
        file("keep.rs", keep.clone()),
    ]);
    let tree_b = cas.insert_tree(vec![file("keep.rs", keep)]);
    let root_a = cas.insert_tree(vec![file(".gitignore", rules.clone()), tree("d", tree_a)]);
    let root_b = cas.insert_tree(vec![file(".gitignore", rules), tree("d", tree_b)]);
    let m = Mount::new(cas, root_a.clone());
    let original = mtime(&m, "d/gen.rs");
    pause();
    let m = m.restart(root_a.clone());
    m.handler().checkout(&root_b, None).unwrap();
    m.write("d/gen.rs", b"built in B");
    let built = mtime(&m, "d/gen.rs"); // a build tool sees this
    assert!(built > original);
    m.unlink("d/gen.rs");
    pause();
    let m = m.restart(root_b);
    m.handler().checkout(&root_a, None).unwrap();
    let back = mtime(&m, "d/gen.rs");
    assert!(
        back > built,
        "back {back:?} <= built {built:?} (original {original:?})"
    );
}

#[test]
fn a_file_in_a_new_directory_where_an_unread_checkout_dropped_a_record_moves_forward() {
    // `d/sub/f` is tracked in A and stat'ed (T1). After a restart `d` is
    // unread, so the checkout to B (no `d/sub`) forgets nothing. The user
    // makes `d/sub` again and writes `d/sub/f` (shown at T2 > T1), then
    // removes both. After a restart and the checkout back to A (again with
    // `d` unread), `d/sub/f` must not show T1.
    let cas = Arc::new(FakeCas::new());
    let keep = cas.insert_file(b"keep");
    let sub = cas.insert_tree(vec![file("f", cas.insert_file(b"in A"))]);
    let tree_a = cas.insert_tree(vec![file("keep.rs", keep.clone()), tree("sub", sub)]);
    let tree_b = cas.insert_tree(vec![file("keep.rs", keep)]);
    let root_a = cas.insert_tree(vec![tree("d", tree_a)]);
    let root_b = cas.insert_tree(vec![tree("d", tree_b)]);
    let m = Mount::new(cas, root_a.clone());
    let original = mtime(&m, "d/sub/f");
    pause();
    let m = m.restart(root_a.clone());
    m.handler().checkout(&root_b, None).unwrap();
    m.mkdir("d/sub");
    m.write("d/sub/f", b"in B");
    let written = mtime(&m, "d/sub/f"); // a build tool sees this
    assert!(written > original);
    m.unlink("d/sub/f");
    m.rmdir("d/sub").unwrap();
    pause();
    let m = m.restart(root_b);
    m.handler().checkout(&root_a, None).unwrap();
    let back = mtime(&m, "d/sub/f");
    assert!(
        back > written,
        "back {back:?} <= written {written:?} (original {original:?})"
    );
}

#[test]
fn a_file_a_checkout_removed_and_a_build_regenerated_does_not_get_its_first_time_back() {
    // `src/gen.rs` is tracked in A and untracked and ignored in B. Stat it in
    // A, check out B, let the build generate another `src/gen.rs` and clean
    // it, restart, check out A: the file must not show its first time.
    let cas = Arc::new(FakeCas::new());
    let rules = cas.insert_file(b"gen.rs\n");
    let keep = cas.insert_file(b"keep");
    let src_a = cas.insert_tree(vec![
        file("gen.rs", cas.insert_file(b"generated in A")),
        file("keep.rs", keep.clone()),
    ]);
    let src_b = cas.insert_tree(vec![file("keep.rs", keep)]);
    let root_a = cas.insert_tree(vec![file(".gitignore", rules.clone()), tree("src", src_a)]);
    let root_b = cas.insert_tree(vec![file(".gitignore", rules), tree("src", src_b)]);
    let m = Mount::new(cas, root_a.clone());
    let original = mtime(&m, "src/gen.rs");
    pause();
    m.handler().checkout(&root_b, None).unwrap();
    m.write("src/gen.rs", b"built in B");
    let built = mtime(&m, "src/gen.rs");
    assert!(built > original);
    m.unlink("src/gen.rs");
    pause();
    let m = m.restart(root_b);
    m.handler().checkout(&root_a, None).unwrap();
    let back = mtime(&m, "src/gen.rs");
    assert!(
        back > built,
        "back {back:?} <= built {built:?} (original {original:?})"
    );
}

fn set_mtime(m: &Mount, path: &str, time: SystemTime) {
    let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
        mtime: Some(time),
        ..Default::default()
    };
    m.fs.setattr(owner(), m.ino(path), None, changes).unwrap();
}

#[test]
fn a_clean_tracked_symlink_keeps_its_mtime_across_a_restart() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let before = mtime(&m, "link");
    pause();
    let m = m.restart(root);
    assert_eq!(mtime(&m, "link"), before);
}

#[test]
fn a_tracked_symlink_with_a_set_mtime_keeps_it_across_a_restart() {
    // `touch -h -d 2020-01-02 link`: jj records no time, so the mount must.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_919_600);
    set_mtime(&m, "link", old);
    assert_eq!(mtime(&m, "link"), old);
    pause();
    let m = m.restart(root.clone());
    assert_eq!(mtime(&m, "link"), old);
    let m = m.restart(root);
    assert_eq!(mtime(&m, "link"), old);
}

#[test]
fn a_symlink_changed_while_jjfsd_was_down_gets_a_later_mtime() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_919_600);
    set_mtime(&m, "link", old);
    let a = mtime(&m, "a.txt");
    pause();
    let other = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        symlink("link", cas.insert_symlink("src/other")),
    ]);
    // The workspace moved to another tree while no jjfsd ran.
    let m = m.restart(other);
    assert!(mtime(&m, "link") > a, "an old time came back");
}

#[test]
fn a_checkout_that_changes_a_symlink_moves_its_mtime_forward_across_a_restart() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let before = mtime(&m, "link");
    pause();
    let other = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        symlink("link", cas.insert_symlink("src/other")),
    ]);
    m.handler().checkout(&other, None).unwrap();
    let after = mtime(&m, "link");
    assert!(after > before);
    pause();
    let m = m.restart(other);
    assert_eq!(mtime(&m, "link"), after, "stable once changed");
}

#[test]
fn a_renamed_clean_file_does_not_record_its_time_for_its_old_path() {
    // Rename tracked `a.txt` to `b.txt`, create a new `a.txt`, touch `b.txt`,
    // edit `a.txt` (a build sees it), restart on the original tree: `a.txt`
    // must not show `b.txt`'s touch time, which is older than the edit.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    mtime(&m, "a.txt");
    m.rename("a.txt", "b.txt");
    m.write("a.txt", b"new a");
    pause();
    set_mtime(&m, "b.txt", SystemTime::now());
    let touched = mtime(&m, "b.txt");
    pause();
    m.write("a.txt", b"new a, edited");
    let edited = mtime(&m, "a.txt"); // a build tool sees this
    assert!(edited > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "a.txt");
    assert!(
        after > edited,
        "after {after:?} <= edited {edited:?} (touched {touched:?})"
    );
}

#[test]
fn a_clean_file_in_a_renamed_directory_does_not_record_its_time_for_its_old_path() {
    // Rename tracked `src` to `src2`, build a new `src/main.rs`, touch the
    // old file at `src2/main.rs`, restart on the original tree: `src/main.rs`
    // must not show that touch, which is older than the build's file.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    mtime(&m, "src/main.rs");
    m.rename("src", "src2");
    m.mkdir("src");
    m.write("src/main.rs", b"built");
    pause();
    set_mtime(&m, "src2/main.rs", SystemTime::now());
    let touched = mtime(&m, "src2/main.rs");
    pause();
    m.write("src/main.rs", b"built again");
    let built = mtime(&m, "src/main.rs"); // a build tool sees this
    assert!(built > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "src/main.rs");
    assert!(
        after > built,
        "after {after:?} <= built {built:?} (touched {touched:?})"
    );
}

#[test]
fn a_renamed_clean_symlink_does_not_record_its_time_for_its_old_path() {
    // Rename tracked `link` to `link2`, create a new `link`, `touch -h`
    // `link2`, rewrite `link` (a build sees it), restart on the original
    // tree: `link` must not show `link2`'s touch time.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    mtime(&m, "link");
    m.rename("link", "link2");
    m.write("link", b"new link");
    pause();
    set_mtime(&m, "link2", SystemTime::now());
    let touched = mtime(&m, "link2");
    pause();
    m.write("link", b"new link, edited");
    let edited = mtime(&m, "link"); // a build tool sees this
    assert!(edited > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "link");
    assert!(
        after > edited,
        "after {after:?} <= edited {edited:?} (touched {touched:?})"
    );
}

/// What happens between a rename and the touches that follow: a checkout.
type Between = fn(&Mount, &TreeId);

/// A checkout that keeps what the rename changed (it came after the snapshot).
fn keeping_checkout(m: &Mount, root: &TreeId) {
    m.handler().checkout(root, Some(0)).unwrap();
}

/// A checkout refused before its apply pass: the workspace has changes no
/// snapshot saw.
fn refused_checkout(m: &Mount, root: &TreeId) {
    m.handler().checkout(root, None).unwrap_err();
}

/// A checkout that fails in its read pass (its tree cannot be read), before
/// anything changed.
fn failed_checkout(m: &Mount, _root: &TreeId) {
    let missing = TreeId::new(b"missing".to_vec());
    m.handler().checkout(&missing, Some(0)).unwrap_err();
}

fn renamed_symlink_then(between: Between) {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    mtime(&m, "link");
    m.rename("link", "link2");
    between(&m, &root);
    m.write("link", b"new link");
    pause();
    set_mtime(&m, "link2", SystemTime::now());
    let touched = mtime(&m, "link2");
    pause();
    m.write("link", b"new link, edited");
    let edited = mtime(&m, "link");
    assert!(edited > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "link");
    assert!(
        after > edited,
        "after {after:?} <= edited {edited:?} (touched {touched:?})"
    );
}

fn file_in_renamed_directory_then(between: Between) {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    mtime(&m, "src/main.rs");
    m.rename("src", "src2");
    between(&m, &root);
    m.mkdir("src");
    m.write("src/main.rs", b"built");
    pause();
    set_mtime(&m, "src2/main.rs", SystemTime::now());
    let touched = mtime(&m, "src2/main.rs");
    pause();
    m.write("src/main.rs", b"built again");
    let built = mtime(&m, "src/main.rs");
    assert!(built > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "src/main.rs");
    assert!(
        after > built,
        "after {after:?} <= built {built:?} (touched {touched:?})"
    );
}

fn renamed_file_then(between: Between) {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    mtime(&m, "a.txt");
    m.rename("a.txt", "b.txt");
    between(&m, &root);
    m.write("a.txt", b"new a");
    pause();
    set_mtime(&m, "b.txt", SystemTime::now());
    let touched = mtime(&m, "b.txt");
    pause();
    m.write("a.txt", b"new a, edited");
    let edited = mtime(&m, "a.txt");
    assert!(edited > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "a.txt");
    assert!(
        after > edited,
        "after {after:?} <= edited {edited:?} (touched {touched:?})"
    );
}

#[test]
fn a_renamed_clean_symlink_kept_by_a_checkout_does_not_record_its_time_for_its_old_path() {
    renamed_symlink_then(keeping_checkout);
}

#[test]
fn a_clean_file_in_a_renamed_directory_kept_by_a_checkout_records_no_time_for_its_old_path() {
    file_in_renamed_directory_then(keeping_checkout);
}

#[test]
fn a_renamed_clean_file_kept_by_a_checkout_does_not_record_its_time_for_its_old_path() {
    renamed_file_then(keeping_checkout);
}

#[test]
fn a_renamed_symlink_and_a_checkout_refused_before_the_apply_pass_records_no_old_time() {
    renamed_symlink_then(refused_checkout);
}

#[test]
fn a_file_in_a_renamed_directory_and_a_checkout_refused_before_the_apply_pass_records_no_old_time()
{
    file_in_renamed_directory_then(refused_checkout);
}

#[test]
fn a_renamed_symlink_and_a_checkout_failing_in_the_read_pass_records_no_old_time() {
    renamed_symlink_then(failed_checkout);
}

#[test]
fn a_file_in_a_renamed_directory_and_a_checkout_failing_in_the_read_pass_records_no_old_time() {
    file_in_renamed_directory_then(failed_checkout);
}

#[test]
fn a_file_renamed_twice_around_a_snapshot_does_not_record_its_time_for_its_old_path() {
    // `a.txt` goes to `b.txt`, a snapshot sees that, then `b.txt` goes to
    // `c.txt`. The checkout of the snapshot's tree keeps only the second
    // rename, so it places `a.txt` again (the set of moved-away paths drops
    // it) while the file, still holding the origin `a.txt`, lives at
    // `c.txt`: only the file's own `moved` flag then stops its time from
    // being recorded for `a.txt`.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    mtime(&m, "a.txt");
    m.rename("a.txt", "b.txt");
    let outcome = m.handler().snapshot().unwrap();
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let snapshotted = cas.insert_tree(vec![
        file("b.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    m.rename("b.txt", "c.txt");
    m.handler()
        .checkout(&snapshotted, Some(outcome.snapshot_gen))
        .unwrap();
    m.write("a.txt", b"new a");
    pause();
    set_mtime(&m, "c.txt", SystemTime::now());
    let touched = mtime(&m, "c.txt");
    pause();
    m.write("a.txt", b"new a, edited");
    let edited = mtime(&m, "a.txt");
    assert!(edited > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "a.txt");
    assert!(
        after > edited,
        "after {after:?} <= edited {edited:?} (touched {touched:?})"
    );
}

#[test]
fn a_symlink_renamed_twice_around_a_snapshot_does_not_record_its_time_for_its_old_path() {
    // `link` goes to `link2`, a snapshot sees that, then `link2` goes to
    // `link3`. The checkout of the snapshot's tree keeps only the second
    // rename and drops `link` from the moved-away set, while the symlink at
    // `link3` still has the origin `link`, and symlinks have no `moved` flag.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    mtime(&m, "link");
    m.rename("link", "link2");
    let outcome = m.handler().snapshot().unwrap();
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let snapshotted = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link2", cas.insert_symlink("a.txt")),
    ]);
    m.rename("link2", "link3");
    m.handler()
        .checkout(&snapshotted, Some(outcome.snapshot_gen))
        .unwrap();
    m.write("link", b"new link");
    pause();
    set_mtime(&m, "link3", SystemTime::now());
    let touched = mtime(&m, "link3");
    pause();
    m.write("link", b"new link, edited");
    let edited = mtime(&m, "link");
    assert!(edited > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "link");
    assert!(
        after > edited,
        "after {after:?} <= edited {edited:?} (touched {touched:?})"
    );
}

#[test]
fn a_file_in_a_directory_renamed_twice_around_a_snapshot_records_no_time_for_its_old_path() {
    // `src` goes to `src2`, a snapshot sees that, then `src2` goes to `src3`.
    // The checkout keeps only the second rename and drops `src` from the
    // moved-away set; `src3/main.rs` still has the origin `src/main.rs`.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    mtime(&m, "src/main.rs");
    m.rename("src", "src2");
    let outcome = m.handler().snapshot().unwrap();
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let snapshotted = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src2", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    m.rename("src2", "src3");
    m.handler()
        .checkout(&snapshotted, Some(outcome.snapshot_gen))
        .unwrap();
    m.mkdir("src");
    m.write("src/main.rs", b"built");
    pause();
    set_mtime(&m, "src3/main.rs", SystemTime::now());
    let touched = mtime(&m, "src3/main.rs");
    pause();
    m.write("src/main.rs", b"built again");
    let built = mtime(&m, "src/main.rs");
    assert!(built > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "src/main.rs");
    assert!(
        after > built,
        "after {after:?} <= built {built:?} (touched {touched:?})"
    );
}

/// `a.txt` goes to `b.txt`, a snapshot sees that, and a checkout of the first
/// tree brings `a.txt` back: it is clean again, so its time survives a
/// restart. An ignored build directory, whose entries every checkout keeps,
/// must not change that.
fn renamed_back_by_a_checkout(with_ignored_build_dir: bool) {
    let (cas, root) = write_support_dirs::fixture_with_rules("target/\n");
    let m = Mount::new(cas, root.clone());
    if with_ignored_build_dir {
        m.mkdir("target");
        m.write("target/out", b"built");
    }
    mtime(&m, "a.txt");
    m.rename("a.txt", "b.txt");
    let outcome = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(&root, Some(outcome.snapshot_gen))
        .unwrap();
    let clean = mtime(&m, "a.txt");
    pause();
    let m = m.restart(root);
    assert_eq!(mtime(&m, "a.txt"), clean);
}

#[test]
fn a_file_a_checkout_brings_back_after_a_rename_keeps_its_mtime_across_a_restart() {
    renamed_back_by_a_checkout(false);
}

#[test]
fn a_file_a_checkout_brings_back_next_to_an_ignored_directory_keeps_its_mtime_across_a_restart() {
    renamed_back_by_a_checkout(true);
}

#[test]
fn a_renamed_symlink_and_a_checkout_failing_after_the_read_pass_records_no_old_time() {
    // The only test whose checkout reaches the `if applied.is_ok()` guard
    // before `placed_again` with an `Err`. `link` goes to `link2` and a
    // snapshot sees that, so the checkout of its tree keeps no change at
    // `link`: a checkout that went through would place `link2` and end the
    // moved-away `link`. This one cannot: the new tree untracks the ignored
    // `.local.env`, which it keeps as an overlay entry, and the index line
    // cannot be written (a full disk). It fails in its recording pass, after
    // the read pass went through and before it placed anything, so the
    // symlink still has the origin `link` and the path must stay moved away.
    let cas = Arc::new(FakeCas::new());
    let rules = cas.insert_file(b"*.env\n");
    let src = cas.insert_tree(vec![file("lib.rs", cas.insert_file(b"lib"))]);
    let root = cas.insert_tree(vec![
        file(".gitignore", rules.clone()),
        file(".local.env", cas.insert_file(b"SECRET")),
        file("a.txt", cas.insert_file(b"alpha")),
        symlink("link", cas.insert_symlink("a.txt")),
        tree("src", src.clone()),
    ]);
    let renamed = cas.insert_tree(vec![
        file(".gitignore", rules),
        file("a.txt", cas.insert_file(b"alpha")),
        symlink("link2", cas.insert_symlink("a.txt")),
        tree("src", src),
    ]);
    let m = Mount::new(cas, root.clone());
    mtime(&m, "link");
    m.rename("link", "link2");
    let outcome = m.handler().snapshot().unwrap();
    m.env.overlay.fail_index_appends(2);
    m.handler()
        .checkout_keeping(
            &renamed,
            Some(outcome.snapshot_gen),
            &[".local.env".to_owned()],
        )
        .unwrap_err();
    m.env.overlay.fail_index_appends(0);
    m.write("link", b"new link");
    pause();
    set_mtime(&m, "link2", SystemTime::now());
    let touched = mtime(&m, "link2");
    pause();
    m.write("link", b"new link, edited");
    let edited = mtime(&m, "link");
    assert!(edited > touched);
    pause();
    let m = m.restart(root);
    let after = mtime(&m, "link");
    assert!(
        after > edited,
        "after {after:?} <= edited {edited:?} (touched {touched:?})"
    );
}

#[test]
fn entries_a_checkout_removed_and_a_later_checkout_restored_get_a_later_mtime() {
    // A build that ran while they were absent must not trust their first
    // times: a file, a symlink, and a file in a removed directory.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let paths = ["a.txt", "link", "src/lib.rs"];
    let first: Vec<SystemTime> = paths.iter().map(|path| mtime(&m, path)).collect();
    pause();
    let empty = cas.insert_tree(vec![file("other", cas.insert_file(b"other"))]);
    m.handler().checkout(&empty, None).unwrap();
    pause();
    m.handler().checkout(&root, None).unwrap();
    for (path, first) in paths.iter().zip(&first) {
        let back = mtime(&m, path);
        assert!(back > *first, "{path}: back {back:?} <= first {first:?}");
    }
    pause();
    let m = m.restart(root);
    for (path, first) in paths.iter().zip(&first) {
        let after = mtime(&m, path);
        assert!(
            after > *first,
            "{path} after a restart: {after:?} <= first {first:?}"
        );
    }
}

#[test]
fn the_end_of_a_removed_file_leaves_the_time_of_the_file_that_took_its_path() {
    // A program holds `a.txt` open while a checkout removes it and another one
    // puts it back, with the same content: only the times differ.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let old = mtime(&m, "a.txt");
    let (ino, fh) = m.open_write("a.txt");
    let empty = cas.insert_tree(vec![file("other", cas.insert_file(b"other"))]);
    pause();
    m.handler().checkout(&empty, None).unwrap();
    m.handler().checkout(&root, None).unwrap();
    let new = mtime(&m, "a.txt");
    assert!(new > old);
    m.fs.release(owner(), ino, fh).unwrap();
    pause();
    let m = m.restart(root);
    assert_eq!(
        mtime(&m, "a.txt"),
        new,
        "the time of the first file: {old:?}"
    );
}

#[test]
fn a_time_set_on_a_removed_file_ends_with_it() {
    // As above, but the program sets an old time on the file it holds: that
    // is recorded for the path, and must not be what the new file shows.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    mtime(&m, "a.txt");
    let (ino, fh) = m.open_write("a.txt");
    let empty = cas.insert_tree(vec![file("other", cas.insert_file(b"other"))]);
    pause();
    m.handler().checkout(&empty, None).unwrap();
    m.handler().checkout(&root, None).unwrap();
    let new = mtime(&m, "a.txt");
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
    let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
        mtime: Some(old),
        ..Default::default()
    };
    m.fs.setattr(owner(), ino, Some(fh), changes).unwrap();
    m.fs.getattr(owner(), ino, Some(fh)).unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
    let m = m.restart(root);
    let after = mtime(&m, "a.txt");
    assert!(after >= new, "after {after:?} < before {new:?}");
}

/// The root of the untrack tests: a `.gitignore` ignoring `*.env`, and
/// `src/local.env` with `env` when given.
fn root_with_env(cas: &FakeCas, env: Option<&[u8]>) -> TreeId {
    let mut src = vec![file("lib.rs", cas.insert_file(b"lib"))];
    if let Some(bytes) = env {
        src.push(file("local.env", cas.insert_file(bytes)));
    }
    let src = cas.insert_tree(src);
    cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.env\n")),
        tree("src", src),
    ])
}

#[test]
fn an_untracked_file_edited_and_committed_again_does_not_show_its_first_time() {
    // `src/local.env` is tracked with "A" and stat'ed (T1); a build reads it
    // after T1. `jj file untrack` keeps it as an overlay entry, which the user
    // edits to "B" (shown at T2 > T1). `jj undo` tracks it again, and the
    // next commit records "B". The committed "B" must not show T1: a build
    // output made from "A" after T1 would then look newer than its input.
    let cas = Arc::new(FakeCas::new());
    let tracked_a = root_with_env(&cas, Some(b"A"));
    let untracked = root_with_env(&cas, None);
    let tracked_b = root_with_env(&cas, Some(b"B"));
    let m = Mount::new(cas, tracked_a.clone());
    let first = mtime(&m, "src/local.env");
    pause();
    m.handler()
        .checkout_keeping(&untracked, Some(0), &["src/local.env".to_owned()])
        .unwrap();
    m.write("src/local.env", b"B");
    let edited = mtime(&m, "src/local.env"); // a build tool sees this
    assert!(edited > first);
    pause();
    // `jj undo`: the tree tracks the path again; the edit is now a change.
    m.handler().checkout(&tracked_a, Some(0)).unwrap();
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(outcome.entries.len(), 1, "the edit is reported");
    // The commit of that snapshot.
    m.handler()
        .checkout(&tracked_b, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("src/local.env"), b"B");
    let committed = mtime(&m, "src/local.env");
    assert!(
        committed >= edited,
        "committed {committed:?} < edited {edited:?} (first {first:?})"
    );
    let m = m.restart(tracked_b);
    let after = mtime(&m, "src/local.env");
    assert!(
        after >= edited,
        "after restart {after:?} < edited {edited:?} (first {first:?})"
    );
}

#[test]
fn an_untracked_file_edited_and_reverted_does_not_show_its_first_time_after_a_restart() {
    // `src/local.env` is tracked with "A" and stat'ed (T1). `jj file untrack`
    // keeps it as an overlay entry, which a build rewrites to "B" (T2 > T1)
    // and then back to "A". `jj undo` tracks the path again. After a restart
    // the file must not show T1: an output built from "B" after T2 would
    // look newer than the restored "A".
    let cas = Arc::new(FakeCas::new());
    let tracked_a = root_with_env(&cas, Some(b"A"));
    let untracked = root_with_env(&cas, None);
    let m = Mount::new(cas, tracked_a.clone());
    let first = mtime(&m, "src/local.env");
    pause();
    m.handler()
        .checkout_keeping(&untracked, Some(0), &["src/local.env".to_owned()])
        .unwrap();
    m.write("src/local.env", b"B");
    let edited = mtime(&m, "src/local.env"); // a build tool sees this
    assert!(edited > first);
    pause();
    m.write("src/local.env", b"A");
    m.handler().checkout(&tracked_a, Some(0)).unwrap();
    let outcome = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(&tracked_a, Some(outcome.snapshot_gen))
        .unwrap();
    let m = m.restart(tracked_a);
    assert_eq!(m.read("src/local.env"), b"A");
    let after = mtime(&m, "src/local.env");
    assert!(
        after > edited,
        "after {after:?} <= edited {edited:?} (first {first:?})"
    );
}

/// The fixture's root with `src/new.rs` added, and `src/deep/y` too when
/// `in_deep` is set.
fn root_with_new_entries(m: &Mount, in_deep: bool) -> TreeId {
    let cas = &m.env.cas;
    let mut deep_entries = vec![file("x", cas.insert_file(b"x"))];
    if in_deep {
        deep_entries.push(file("y", cas.insert_file(b"y")));
    }
    let deep = cas.insert_tree(deep_entries);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        file("new.rs", cas.insert_file(b"new")),
        tree("deep", deep),
    ]);
    cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

#[test]
fn a_clean_tracked_directory_keeps_its_mtime_across_a_restart() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    // `src` is read (its children are looked up), `src/deep` is only stat'ed.
    let src = mtime(&m, "src");
    let lib = mtime(&m, "src/lib.rs");
    let deep = mtime(&m, "src/deep");
    pause();
    let m = m.restart(root.clone());
    assert_eq!(mtime(&m, "src"), src);
    assert_eq!(mtime(&m, "src/deep"), deep);
    assert_eq!(mtime(&m, "src/lib.rs"), lib);
    let m = m.restart(root);
    assert_eq!(mtime(&m, "src"), src, "stable across many restarts");
}

#[test]
fn adding_an_entry_to_a_directory_moves_its_mtime_forward_and_the_new_time_survives_a_restart() {
    let m = Mount::fixture();
    let before = mtime(&m, "src");
    pause();
    m.write("src/new.rs", b"new");
    let after = mtime(&m, "src");
    assert!(after > before, "after {after:?} <= before {before:?}");
    // The snapshot commits the new file; the checkout that follows it
    // changes nothing in the directory's listing.
    let outcome = m.handler().snapshot().unwrap();
    let new_root = root_with_new_entries(&m, false);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(mtime(&m, "src"), after, "the commit leaves it alone");
    pause();
    let m = m.restart(new_root);
    assert_eq!(mtime(&m, "src"), after, "stable once changed");
}

#[test]
fn a_checkout_that_changes_a_directorys_entries_gives_it_a_later_mtime() {
    let m = Mount::fixture();
    // `src` is hydrated, `src/deep` is not.
    let src = mtime(&m, "src");
    mtime(&m, "src/lib.rs");
    let deep = mtime(&m, "src/deep");
    let a = mtime(&m, "a.txt");
    pause();
    let other = root_with_new_entries(&m, true);
    m.handler().checkout(&other, None).unwrap();
    let src_after = mtime(&m, "src");
    let deep_after = mtime(&m, "src/deep");
    assert!(src_after > src, "src {src_after:?} <= {src:?}");
    assert!(deep_after > deep, "deep {deep_after:?} <= {deep:?}");
    assert_eq!(mtime(&m, "a.txt"), a);
    pause();
    let m = m.restart(other);
    assert_eq!(mtime(&m, "src"), src_after, "stable once changed");
    assert_eq!(mtime(&m, "src/deep"), deep_after, "stable once changed");
}

#[test]
fn a_directory_changed_while_jjfsd_was_down_does_not_get_its_old_time_back() {
    let m = Mount::fixture();
    let src = mtime(&m, "src");
    let deep = mtime(&m, "src/deep");
    pause();
    // The workspace moved to a tree that adds a file to `src` only, while no
    // jjfsd ran.
    let other = root_with_new_entries(&m, false);
    let m = m.restart(other);
    assert!(mtime(&m, "src") > src, "an old time came back");
    // `src/deep` has the same tree, so it keeps its time.
    assert_eq!(mtime(&m, "src/deep"), deep);
}

#[test]
fn a_directory_a_checkout_removed_does_not_get_its_old_time_back_when_it_returns() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let before = mtime(&m, "src");
    mtime(&m, "src/lib.rs");
    pause();
    let without = cas.insert_tree(vec![file("a.txt", cas.insert_file(b"alpha"))]);
    m.handler().checkout(&without, None).unwrap();
    pause();
    // The tree with `src` comes back while no jjfsd runs.
    let m = m.restart(root);
    assert!(mtime(&m, "src") > before, "an old time came back");
}

/// The fixture's root with `src/deep` gone.
fn root_without_deep(cas: &FakeCas) -> TreeId {
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
    ]);
    cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

/// The fixture's root with `src/lib.rs` gone.
fn root_without_lib(cas: &FakeCas) -> TreeId {
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

/// The fixture's root with `a.txt` gone.
fn root_without_a(cas: &FakeCas) -> TreeId {
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    cas.insert_tree(vec![
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

/// The fixture's root with `src/main.rs` changed.
fn root_with_changed_main(cas: &FakeCas) -> TreeId {
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"changed main")),
        tree("deep", deep),
    ]);
    cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

// `src` is read after the first checkout: that is what makes the removal of
// `src/deep` visible to a program. (Before that nothing can have seen the
// directory missing, and its old time is the time of the same content.)
#[test]
fn records_below_an_unread_directory_do_not_outlive_a_checkout() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let deep = mtime(&m, "src/deep");
    pause();
    let m = m.restart(root.clone());
    mtime(&m, "src"); // src is stat'ed only; src/deep is unread
    let without = root_without_deep(&cas);
    m.handler().checkout(&without, None).unwrap();
    // A program lists `src` and sees `deep` missing.
    assert_eq!(m.list("src"), ["lib.rs", "main.rs"]);
    pause();
    m.handler().checkout(&root, None).unwrap();
    assert!(
        mtime(&m, "src/deep") > deep,
        "src/deep got its old time back"
    );
}

#[test]
fn a_directory_seen_missing_before_a_restart_does_not_get_its_old_time_back_after_a_checkout() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let deep = mtime(&m, "src/deep");
    let x = mtime(&m, "src/deep/x");
    pause();
    let m = m.restart(root.clone());
    mtime(&m, "src");
    let without = root_without_deep(&cas);
    m.handler().checkout(&without, None).unwrap();
    assert_eq!(m.list("src"), ["lib.rs", "main.rs"]);
    pause();
    // Another restart: `src` is unread again when the checkout brings
    // `deep` back.
    let m = m.restart(without);
    mtime(&m, "src");
    m.handler().checkout(&root, None).unwrap();
    assert!(
        mtime(&m, "src/deep") > deep,
        "src/deep got its old time back"
    );
    assert!(
        mtime(&m, "src/deep/x") > x,
        "src/deep/x got its old time back"
    );
}

#[test]
fn a_directory_and_its_files_removed_and_returned_while_jjfsd_was_down_get_later_times() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let deep = mtime(&m, "src/deep");
    let x = mtime(&m, "src/deep/x");
    pause();
    let m = m.restart(root_without_deep(&cas));
    // A program sees `deep` missing, with no checkout involved.
    assert_eq!(m.list("src"), ["lib.rs", "main.rs"]);
    pause();
    let m = m.restart(root);
    assert!(
        mtime(&m, "src/deep") > deep,
        "src/deep got its old time back"
    );
    assert!(
        mtime(&m, "src/deep/x") > x,
        "src/deep/x got its old time back"
    );
}

#[test]
fn a_file_removed_and_returned_while_jjfsd_was_down_gets_a_later_mtime() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let lib = mtime(&m, "src/lib.rs");
    let main = mtime(&m, "src/main.rs");
    pause();
    let m = m.restart(root_without_lib(&cas));
    assert_eq!(m.list("src"), ["deep", "main.rs"]);
    pause();
    let m = m.restart(root);
    assert!(
        mtime(&m, "src/lib.rs") > lib,
        "src/lib.rs got its old time back"
    );
    assert_eq!(mtime(&m, "src/main.rs"), main, "an unchanged file keeps it");
}

#[test]
fn a_root_file_removed_and_returned_while_jjfsd_was_down_gets_a_later_mtime() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let a = mtime(&m, "a.txt");
    let src = mtime(&m, "src");
    pause();
    let m = m.restart(root_without_a(&cas));
    assert_eq!(m.list(""), ["link", "src"]);
    pause();
    let m = m.restart(root);
    assert!(mtime(&m, "a.txt") > a, "a.txt got its old time back");
    assert_eq!(mtime(&m, "src"), src, "an unchanged directory keeps it");
}

#[test]
fn unchanged_entries_below_an_unread_changed_directory_keep_their_times() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let lib = mtime(&m, "src/lib.rs");
    let x = mtime(&m, "src/deep/x");
    let deep = mtime(&m, "src/deep");
    pause();
    let m = m.restart(root);
    mtime(&m, "src");
    m.handler()
        .checkout(&root_with_changed_main(&cas), None)
        .unwrap();
    assert_eq!(mtime(&m, "src/lib.rs"), lib, "lib.rs lost its time");
    assert_eq!(mtime(&m, "src/deep/x"), x, "deep/x lost its time");
    assert_eq!(mtime(&m, "src/deep"), deep, "deep lost its time");
}

#[test]
fn a_restored_ignored_directory_mtime_does_not_go_back() {
    let (cas, root) = write_support_dirs::fixture_with_rules("build/\n");
    let m = Mount::new(cas, root.clone());
    m.mkdir("src/build");
    pause();
    m.write("src/build/out", b"o");
    let build = mtime(&m, "src/build");
    pause();
    let m = m.restart(root);
    mtime(&m, "src");
    assert!(
        mtime(&m, "src/build") >= build,
        "src/build's mtime went backwards"
    );
}

#[test]
fn a_restored_ignored_root_directory_tree_does_not_go_back() {
    let (cas, root) = write_support_dirs::fixture_with_rules("target/\n");
    let m = Mount::new(cas, root.clone());
    m.mkdir("target");
    pause();
    m.mkdir("target/debug");
    pause();
    m.write("target/debug/out", b"o");
    let target = mtime(&m, "target");
    let debug = mtime(&m, "target/debug");
    pause();
    let m = m.restart(root);
    let target_after = mtime(&m, "target");
    let debug_after = mtime(&m, "target/debug");
    assert!(
        target_after >= target,
        "target went back: {target_after:?} < {target:?}"
    );
    assert!(
        debug_after >= debug,
        "target/debug went back: {debug_after:?} < {debug:?}"
    );
}

#[test]
fn a_restart_that_discards_a_new_file_does_not_keep_the_directory_time() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    mtime(&m, "src");
    pause();
    m.write("src/new.rs", b"new");
    let shown = mtime(&m, "src");
    pause();
    // The restart sets the uncommitted file aside: the listing is the
    // tree's again, so the directory must show a different, later time.
    let m = m.restart(root);
    assert_eq!(m.list("src"), ["deep", "lib.rs", "main.rs"]);
    assert!(mtime(&m, "src") > shown, "the mtime of a reverted listing");
}

#[test]
fn a_restart_that_discards_a_removal_does_not_keep_the_directory_time() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    mtime(&m, "src");
    pause();
    m.unlink("src/lib.rs");
    let shown = mtime(&m, "src");
    pause();
    let m = m.restart(root);
    assert_eq!(m.list("src"), ["deep", "lib.rs", "main.rs"]);
    assert!(mtime(&m, "src") > shown, "the mtime of a reverted listing");
}

/// Sets the mtime of `ino` to a time long ago, and has it shown.
fn set_old_time(m: &Mount, ino: core_vfs_reimpl::types::INodeNo) {
    let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
        mtime: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1000)),
        ..Default::default()
    };
    m.fs.setattr(owner(), ino, None, changes).unwrap();
    m.fs.getattr(owner(), ino, None).unwrap();
}

/// A program holds `name` while it is removed (by a checkout, or by the user)
/// and a checkout puts one with the same content there. A time the program
/// then sets on what it holds is not the new one's: not after a crash either,
/// which comes before the program lets go. The new one may not have shown a
/// time yet when that happens.
fn old_time_of_removed(name: &str) {
    let mut wrong = Vec::new();
    for by_user in [false, true] {
        for shown_first in [false, true] {
            let (cas, root) = write_support_dirs::fixture();
            let m = Mount::new(cas.clone(), root.clone());
            let first = mtime(&m, name);
            let ino = m.ino(name);
            let _open = (name == "a.txt").then(|| m.open_write(name));
            pause();
            let generation = by_user.then(|| {
                m.unlink(name);
                m.handler().snapshot().unwrap().snapshot_gen
            });
            let empty = cas.insert_tree(vec![file("other", cas.insert_file(b"other"))]);
            m.handler().checkout(&empty, generation).unwrap();
            m.handler().checkout(&root, None).unwrap();
            let shown = shown_first.then(|| mtime(&m, name));
            set_old_time(&m, ino);
            let new = shown.unwrap_or_else(|| mtime(&m, name));
            let m = m.crash(root);
            let after = mtime(&m, name);
            if new <= first || after < new {
                wrong.push(format!(
                    "by user {by_user}, shown first {shown_first}: {first:?}, {new:?}, after a \
                     crash {after:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn a_time_set_on_a_removed_open_file_is_not_recorded_for_its_path() {
    old_time_of_removed("a.txt");
}

#[test]
fn a_time_set_on_a_removed_symlink_is_not_recorded_for_its_path() {
    old_time_of_removed("link");
}

/// The same for a file that a checkout gave new content while a program held
/// it, and that has shown no time since: nothing it recorded tells the two
/// files apart.
#[test]
fn a_time_set_on_a_removed_file_that_showed_none_is_not_recorded_for_its_path() {
    let mut wrong = Vec::new();
    for by_user in [false, true] {
        for shown_first in [false, true] {
            let cas = Arc::new(FakeCas::new());
            let one = cas.insert_tree(vec![file("a.txt", cas.insert_file(b"one"))]);
            let two = cas.insert_tree(vec![file("a.txt", cas.insert_file(b"two"))]);
            let empty = cas.insert_tree(vec![file("other", cas.insert_file(b"other"))]);
            let m = Mount::new(cas.clone(), one);
            mtime(&m, "a.txt");
            let (ino, _open) = m.open_write("a.txt");
            m.handler().checkout(&two, None).unwrap();
            let generation = by_user.then(|| {
                let root = core_vfs_reimpl::types::INodeNo::ROOT;
                m.fs.unlink(owner(), root, "a.txt".as_ref()).unwrap();
                m.handler().snapshot().unwrap().snapshot_gen
            });
            m.handler().checkout(&empty, generation).unwrap();
            m.handler().checkout(&two, None).unwrap();
            let shown = shown_first.then(|| mtime(&m, "a.txt"));
            set_old_time(&m, ino);
            let new = shown.unwrap_or_else(|| mtime(&m, "a.txt"));
            let m = m.crash(two);
            let after = mtime(&m, "a.txt");
            if after < new || new < SystemTime::UNIX_EPOCH + Duration::from_secs(2000) {
                wrong.push(format!(
                    "by user {by_user}, shown first {shown_first}: {new:?}, after a crash \
                     {after:?}"
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// As `the_end_of_a_removed_file_leaves_the_time_of_the_file_that_took_its_path`,
/// but a first checkout changes the held file in place, so it has no recorded
/// time when it ends.
#[test]
fn the_end_of_a_removed_file_changed_in_place_leaves_the_time_of_the_new_one() {
    let cas = Arc::new(FakeCas::new());
    let one = cas.insert_tree(vec![file("a.txt", cas.insert_file(b"one"))]);
    let two = cas.insert_tree(vec![file("a.txt", cas.insert_file(b"two"))]);
    let empty = cas.insert_tree(vec![file("other", cas.insert_file(b"other"))]);
    let m = Mount::new(cas.clone(), one);
    mtime(&m, "a.txt");
    let (ino, fh) = m.open_write("a.txt");
    m.handler().checkout(&two, None).unwrap();
    pause();
    m.handler().checkout(&empty, None).unwrap();
    m.handler().checkout(&two, None).unwrap();
    let new = mtime(&m, "a.txt");
    m.fs.release(owner(), ino, fh).unwrap();
    pause();
    let m = m.restart(two);
    assert_eq!(
        mtime(&m, "a.txt"),
        new,
        "the new file's time after a restart"
    );
}
