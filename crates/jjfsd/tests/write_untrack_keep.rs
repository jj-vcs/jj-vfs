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

//! A checkout that carries `keep_paths` (what `jj file untrack` sends) keeps
//! the files at those paths that the new tree no longer has, as overlay
//! entries: visible, recorded in the overlay index, never snapshotted, and
//! still there after a restart. A checkout without the list still deletes
//! them, as before.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::symlink;
use write_support_dirs::tree;

/// The committed `.gitignore` of every tree below.
const RULES: &str = "*.env\n";

/// The root tree: a `.gitignore` ignoring `*.env`, `a.txt`, and `src` with
/// `lib.rs` and the tracked ignored `local.env` (when `with_env`), plus the
/// extra `src` entries.
fn tree_of(
    cas: &jjfsd::fake_cas::FakeCas,
    env: Option<&[u8]>,
    extra_src: Vec<jjfsd::cas::TreeEntry>,
) -> TreeId {
    let mut src = vec![file("lib.rs", cas.insert_file(b"lib"))];
    if let Some(bytes) = env {
        src.push(file("local.env", cas.insert_file(bytes)));
    }
    src.extend(extra_src);
    src.sort_by(|a, b| a.name.cmp(&b.name));
    let src = cas.insert_tree(src);
    cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(RULES.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
    ])
}

/// A mount on a tree that tracks the ignored `src/local.env`; and that tree.
fn mount() -> (Mount, TreeId) {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let root = tree_of(&cas, Some(b"SECRET"), vec![]);
    (Mount::new(cas, root.clone()), root)
}

fn keep(paths: &[&str]) -> Vec<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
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

/// What the overlay index amounts to now (it is a log of set, rm, del and mv
/// lines), by path.
fn index(m: &Mount) -> std::collections::BTreeMap<String, jjfsd::overlay_index::Persist> {
    jjfsd::overlay_index::load(&m.env.state_dir.path().join("overlay/index")).unwrap()
}

fn has_record(m: &Mount, path: &str) -> bool {
    index(m).contains_key(path)
}

fn lost_dirs(m: &Mount) -> Vec<String> {
    std::fs::read_dir(m.env.state_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("lost-"))
        .collect()
}

/// Checks the file is a settled overlay entry: visible with `bytes`, recorded
/// in the index, not in any snapshot, and not announcing itself as dirty.
fn assert_kept(m: &Mount, path: &str, bytes: &[u8]) {
    assert_eq!(m.read(path), bytes, "bytes of {path}");
    assert!(
        has_record(m, path),
        "no index record for {path}: {:?}",
        index(m)
    );
    assert!(
        snapshot_paths(m).is_empty(),
        "{path} must not be snapshotted"
    );
}

#[test]
fn a_clean_ignored_tracked_file_is_kept_as_an_overlay_entry() {
    let (m, _root) = mount();
    let outcome = m.handler().snapshot().unwrap();
    let untracked = tree_of(&m.env.cas, None, vec![]);

    m.handler()
        .checkout_keeping(
            &untracked,
            Some(outcome.snapshot_gen),
            &keep(&["src/local.env"]),
        )
        .unwrap();

    assert_eq!(m.handler().current_root(), untracked);
    assert!(m.list("src").contains(&"local.env".to_owned()));
    assert_kept(&m, "src/local.env", b"SECRET");
    assert_eq!(m.env.overlay.current_generation(), 0);
}

#[test]
fn it_works_for_a_directory_nobody_looked_at() {
    // `src` was never listed: the checkout must still find the file to keep.
    let (m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap();
    assert_kept(&m, "src/local.env", b"SECRET");
}

#[test]
fn a_kept_file_survives_a_restart() {
    let (m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap();

    let m = m.restart(untracked);
    assert!(m.list("src").contains(&"local.env".to_owned()));
    assert_kept(&m, "src/local.env", b"SECRET");
    assert!(lost_dirs(&m).is_empty(), "{:?}", lost_dirs(&m));
}

#[test]
fn a_dirty_file_keeps_its_latest_bytes() {
    let (m, _root) = mount();
    m.write("src/local.env", b"edited before the snapshot");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(outcome.entries.len(), 1);
    let untracked = tree_of(&m.env.cas, None, vec![]);

    m.handler()
        .checkout_keeping(
            &untracked,
            Some(outcome.snapshot_gen),
            &keep(&["src/local.env"]),
        )
        .unwrap();

    assert_kept(&m, "src/local.env", b"edited before the snapshot");
    let m = m.restart(untracked);
    assert_kept(&m, "src/local.env", b"edited before the snapshot");
}

#[test]
fn a_write_after_the_snapshot_is_the_content_that_is_kept() {
    let (m, _root) = mount();
    m.write("src/local.env", b"seen by the snapshot");
    let outcome = m.handler().snapshot().unwrap();
    // After the snapshot, before the checkout: newer than the threshold.
    m.write("src/local.env", b"written after the snapshot");
    let untracked = tree_of(&m.env.cas, None, vec![]);

    m.handler()
        .checkout_keeping(
            &untracked,
            Some(outcome.snapshot_gen),
            &keep(&["src/local.env"]),
        )
        .unwrap();

    assert_kept(&m, "src/local.env", b"written after the snapshot");
    let m = m.restart(untracked);
    assert_kept(&m, "src/local.env", b"written after the snapshot");
}

#[test]
fn a_handle_open_across_the_checkout_keeps_writing_to_the_kept_file() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let (m, _root) = mount();
    let (ino, fh) = m.open_write("src/local.env");
    m.fs.write(write_support::owner(), ino, fh, 0, b"first!")
        .unwrap();
    let outcome = m.handler().snapshot().unwrap();
    let untracked = tree_of(&m.env.cas, None, vec![]);

    m.handler()
        .checkout_keeping(
            &untracked,
            Some(outcome.snapshot_gen),
            &keep(&["src/local.env"]),
        )
        .unwrap();
    m.fs.write(write_support::owner(), ino, fh, 0, b"later!")
        .unwrap();
    m.fs.release(write_support::owner(), ino, fh).unwrap();

    assert_kept(&m, "src/local.env", b"later!");
}

#[test]
fn a_checkout_without_keep_still_deletes_the_file() {
    let (m, _root) = mount();
    let outcome = m.handler().snapshot().unwrap();
    let untracked = tree_of(&m.env.cas, None, vec![]);

    m.handler()
        .checkout(&untracked, Some(outcome.snapshot_gen))
        .unwrap();

    assert!(!m.list("src").contains(&"local.env".to_owned()));
    assert!(!has_record(&m, "src/local.env"));
    let m = m.restart(untracked);
    assert!(!m.list("src").contains(&"local.env".to_owned()));
}

#[test]
fn an_empty_keep_list_is_an_ordinary_checkout() {
    let (m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(&untracked, Some(0), &[])
        .unwrap();
    assert!(!m.list("src").contains(&"local.env".to_owned()));
}

#[test]
fn only_the_listed_paths_are_kept() {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let both = tree_of(
        &cas,
        Some(b"SECRET"),
        vec![file("other.env", cas.insert_file(b"OTHER"))],
    );
    let m = Mount::new(cas, both);
    let untracked = tree_of(&m.env.cas, None, vec![]);

    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap();

    assert_kept(&m, "src/local.env", b"SECRET");
    assert!(!m.list("src").contains(&"other.env".to_owned()));
}

#[test]
fn a_path_that_is_not_ignored_stays_visible_and_is_snapshotted_as_a_change() {
    // Guard against losing the file: jjfsd's own rules are asked at the next
    // snapshot, and a file they do not ignore is an ordinary change.
    let (m, _root) = mount();
    // A new tree that drops `src/lib.rs`, which no rule ignores.
    let cas = &m.env.cas;
    let dropped = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(RULES.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
        tree(
            "src",
            cas.insert_tree(vec![file("local.env", cas.insert_file(b"SECRET"))]),
        ),
    ]);
    m.handler()
        .checkout_keeping(&dropped, Some(0), &keep(&["src/lib.rs"]))
        .unwrap();

    assert_eq!(m.read("src/lib.rs"), b"lib", "never deleted");
    let outcome = m.handler().snapshot().unwrap();
    let paths: Vec<_> = outcome
        .entries
        .iter()
        .map(|e| e.repo_path.as_str())
        .collect();
    assert_eq!(paths, ["src/lib.rs"]);
    // The file's record stays in the index until the checkout that records
    // the snapshot's tree retires it, as the daemon does after the snapshot
    // lands.
    let landed = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(RULES.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
        tree(
            "src",
            cas.insert_tree(vec![
                file("lib.rs", cas.insert_file(b"lib")),
                file("local.env", cas.insert_file(b"SECRET")),
            ]),
        ),
    ]);
    m.handler()
        .checkout(&landed, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(
        m.read("src/lib.rs"),
        b"lib",
        "still there after the checkout"
    );
    assert!(
        !has_record(&m, "src/lib.rs"),
        "a normal change, not an overlay entry"
    );
}

#[test]
fn a_path_the_new_tree_has_something_at_follows_the_tree() {
    let (m, _root) = mount();
    let cas = &m.env.cas;
    let changed = tree_of(&m.env.cas, Some(b"COMMITTED"), vec![]);
    m.handler()
        .checkout_keeping(&changed, Some(0), &keep(&["src/local.env"]))
        .unwrap();
    assert_eq!(m.read("src/local.env"), b"COMMITTED");
    assert!(!has_record(&m, "src/local.env"));

    // The tree puts a directory there.
    let dir = cas.insert_tree(vec![file("inner", cas.insert_file(b"i"))]);
    let as_dir = tree_of(&m.env.cas, None, vec![tree("local.env", dir)]);
    m.handler()
        .checkout_keeping(&as_dir, Some(0), &keep(&["src/local.env"]))
        .unwrap();
    assert_eq!(m.list("src/local.env"), ["inner"]);
    assert!(!has_record(&m, "src/local.env"));
}

#[test]
fn a_kept_symlink_stays_as_a_link() {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let with_link = tree_of(
        &cas,
        None,
        vec![symlink("link.env", cas.insert_symlink("lib.rs"))],
    );
    let m = Mount::new(cas, with_link);
    let untracked = tree_of(&m.env.cas, None, vec![]);

    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/link.env"]))
        .unwrap();

    assert!(m.list("src").contains(&"link.env".to_owned()));
    assert_eq!(
        index(&m)
            .get("src/link.env")
            .map(|entry| entry.data.as_str()),
        Some("lib.rs")
    );
    assert!(snapshot_paths(&m).is_empty());
    let m = m.restart(untracked);
    assert!(m.list("src").contains(&"link.env".to_owned()));
}

#[test]
fn a_kept_file_in_a_directory_the_tree_drops_keeps_the_directory() {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let deep = cas.insert_tree(vec![file("x.env", cas.insert_file(b"deep secret"))]);
    let with_deep = tree_of(&cas, None, vec![tree("deep", deep)]);
    let m = Mount::new(cas, with_deep);
    let without = tree_of(&m.env.cas, None, vec![]);

    m.handler()
        .checkout_keeping(&without, Some(0), &keep(&["src/deep/x.env"]))
        .unwrap();

    assert_kept(&m, "src/deep/x.env", b"deep secret");
    let m = m.restart(without);
    assert_kept(&m, "src/deep/x.env", b"deep secret");
}

#[test]
fn a_kept_file_is_an_ordinary_overlay_file_afterwards() {
    let (mut m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap();

    assert_kept(&m, "src/local.env", b"SECRET");
    m.write("src/local.env", b"rewritten");
    assert_kept(&m, "src/local.env", b"rewritten");
    assert_eq!(m.env.drain_signals(), 0);

    m.unlink("src/local.env");
    assert!(snapshot_paths(&m).is_empty());
    assert!(!has_record(&m, "src/local.env"));
}

/// A write issued while the checkout runs waits for the store lock the checkout
/// holds, and lands in the kept file afterwards. (The copy and the switch
/// both run under that lock, so no write can interleave with them.)
#[test]
fn a_write_waiting_for_the_checkout_lands_in_the_kept_file() {
    use std::sync::Arc;
    use std::sync::Mutex;
    let (m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    let m = Arc::new(m);
    let writers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>> = Arc::default();
    {
        let (m, writers) = (Arc::clone(&m), Arc::clone(&writers));
        m.env.overlay.set_test_hook(Some(Arc::new({
            let m = Arc::clone(&m);
            move |point| {
                if point == "checkout:kept" {
                    // Runs under the store lock: the write waits for it.
                    let m = Arc::clone(&m);
                    writers.lock().unwrap().push(std::thread::spawn(move || {
                        m.write("src/local.env", b"raced");
                    }));
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
        })));
    }
    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap();
    m.env.overlay.set_test_hook(None);
    for writer in writers.lock().unwrap().drain(..) {
        writer.join().unwrap();
    }
    assert_kept(&m, "src/local.env", b"raced");
}

#[test]
fn a_failed_read_changes_nothing_and_leaves_no_copy_behind() {
    use jjfsd::fake_cas::Rpc;
    let (m, root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.env.cas.inject_error(
        Rpc::ReadFile,
        core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down"),
    );

    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap_err();

    m.env.cas.clear_error(Rpc::ReadFile);
    assert_eq!(m.handler().current_root(), root, "nothing was applied");
    assert!(index(&m).is_empty());
    let data = std::fs::read_dir(m.env.state_dir.path().join("overlay/data"))
        .unwrap()
        .count();
    assert_eq!(data, 0, "the copy of the failed attempt is removed");
    // Asking again works.
    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap();
    assert_kept(&m, "src/local.env", b"SECRET");
}

/// A clean file open after a partial read: keeping it fetches the whole file
/// anew, never from what the reads fetched, and a failed fetch rolls the
/// checkout back while the handle goes on reading the committed bytes.
#[test]
fn keeping_a_file_open_after_a_partial_read_fetches_it_whole() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    use jjfsd::fake_cas::Rpc;
    let (m, root) = mount();
    let owner = write_support::owner();
    let ino = m.ino("src/local.env");
    let flags = core_vfs_reimpl::types::OpenFlags::new(libc::O_RDONLY);
    let fh = m.fs.open(owner, ino, flags).unwrap().fh;
    assert_eq!(m.fs.read(owner, ino, fh, 2, 3).unwrap(), b"CRE");
    let untracked = tree_of(&m.env.cas, None, vec![]);

    m.env.cas.inject_error(
        Rpc::ReadFile,
        core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down"),
    );
    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap_err();
    m.env.cas.clear_error(Rpc::ReadFile);
    assert_eq!(m.handler().current_root(), root, "nothing was applied");
    assert!(index(&m).is_empty());
    assert_eq!(m.fs.read(owner, ino, fh, 0, 64).unwrap(), b"SECRET");

    let before = m.env.cas.read_ranges().len();
    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap();
    assert_eq!(m.env.cas.read_ranges()[before..], [(0, Some(7))]);
    assert_eq!(m.fs.read(owner, ino, fh, 0, 64).unwrap(), b"SECRET");
    m.fs.release(owner, ino, fh).unwrap();
    assert_kept(&m, "src/local.env", b"SECRET");
}

#[test]
fn keeping_reads_each_clean_file_once_and_uploads_nothing() {
    let (m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    let before = m.env.cas.calls();
    m.handler()
        .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
        .unwrap();
    let after = m.env.cas.calls();
    assert_eq!(after.read_file - before.read_file, 1, "one ReadFile");
    assert_kept(&m, "src/local.env", b"SECRET");
    let after = m.env.cas.calls();
    assert_eq!(after.write_file, before.write_file, "no upload");
    assert_eq!(after.write_symlink, before.write_symlink);
}

/// A handler that cannot keep (an older implementation of the trait) must
/// refuse a request that asks to keep, never delete what was to be kept.
#[test]
fn a_handler_that_cannot_keep_refuses_instead_of_deleting() {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use jjfsd::control::ControlFailure;
    use jjfsd::control::SnapshotOutcome;

    #[derive(Default)]
    struct Plain(AtomicUsize);
    impl jjfsd::control::ControlHandler for Plain {
        fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
            unreachable!()
        }
        fn checkout(&self, _: &TreeId, _: Option<u64>) -> Result<(), ControlFailure> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn current_root(&self) -> TreeId {
            TreeId::new(b"r".to_vec())
        }
        fn has_dirty_entries(&self) -> bool {
            false
        }
    }
    let plain = Plain::default();
    let root = TreeId::new(b"x".to_vec());
    let failure = plain
        .checkout_keeping(&root, Some(0), &keep(&["a"]))
        .unwrap_err();
    assert!(
        matches!(failure, ControlFailure::Internal(_)),
        "{failure:?}"
    );
    assert_eq!(plain.0.load(Ordering::SeqCst), 0, "nothing was checked out");
    plain.checkout_keeping(&root, Some(0), &[]).unwrap();
    assert_eq!(plain.0.load(Ordering::SeqCst), 1);
}

/// The index line of a kept entry that cannot be written (a full disk) is
/// written again before the checkout answers.
#[test]
fn a_queued_index_line_is_written_before_the_checkout_answers() {
    let (m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.env.overlay.fail_index_appends(1);
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap();
    // On disk now, not queued: a stop right after the answer loses nothing.
    assert!(has_record(&m, "src/local.env"), "{:?}", index(&m));
    let m = m.restart(untracked);
    assert_kept(&m, "src/local.env", b"SECRET");
}

/// If the line cannot be written even then, the checkout fails visibly. The
/// file is still there with its bytes, and asking again keeps it.
#[test]
fn a_record_that_cannot_be_written_fails_the_checkout_and_loses_nothing() {
    let (m, root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.env.overlay.fail_index_appends(2);
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap_err();
    assert_eq!(m.read("src/local.env"), b"SECRET", "still visible");
    assert!(lost_dirs(&m).is_empty());
    assert_ne!(
        m.handler().current_root(),
        untracked,
        "not answered as done"
    );
    // As jj-daemon does after a command that failed: its next snapshot takes
    // the file in (the failed keep left it tracked and to be re-evaluated, so
    // it is reported, with the tree's own bytes) and publishes it, which
    // retires the entry; then the command is run again.
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(outcome.entries.len(), 1, "{:?}", outcome.entries);
    m.handler()
        .checkout(&root, Some(outcome.snapshot_gen))
        .unwrap();
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap();
    assert_kept(&m, "src/local.env", b"SECRET");
    let m = m.restart(untracked);
    assert_kept(&m, "src/local.env", b"SECRET");
}

/// Scenario: `jj file untrack src/local.env` on a full disk. The apply pass
/// has already made the file an overlay entry when its index line cannot be
/// written, so the checkout fails and jj-daemon publishes nothing: `@` still
/// tracks the file, and the mount still serves the old tree. The user then
/// edits the file.
///
/// Passing means a failed keep leaves the file tracked: the edit is in the
/// next snapshot, never silently dropped.
#[test]
fn a_failed_keep_leaves_the_tracked_file_recorded() {
    let (m, root) = mount();
    m.handler().snapshot().unwrap();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.env.overlay.fail_index_appends(2);
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap_err();
    assert_eq!(m.handler().current_root(), root, "the checkout failed");

    m.write("src/local.env", b"EDITED");

    assert_eq!(
        snapshot_paths(&m),
        ["src/local.env"],
        "an edit of a tracked file"
    );
}

/// Scenario: `jj file untrack` of a clean, ignored, tracked file. Stock jj
/// never touches the file, so its mtime stays as it was.
///
/// Passing means the kept file shows the mtime it had before the checkout.
#[test]
fn keeping_a_clean_file_leaves_its_mtime_alone() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let mtime = |m: &Mount| {
        m.fs.getattr(write_support::owner(), m.ino("src/local.env"), None)
            .unwrap()
            .mtime
    };
    let (m, _root) = mount();
    let before = mtime(&m);
    std::thread::sleep(std::time::Duration::from_millis(20));
    m.handler().snapshot().unwrap();
    let untracked = tree_of(&m.env.cas, None, vec![]);

    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap();

    assert_kept(&m, "src/local.env", b"SECRET");
    assert_eq!(mtime(&m), before);
}

/// A stop after the failed checkout still writes the queued line, so the
/// file survives the restart even if nobody asked again.
#[test]
fn a_queued_record_is_written_at_shutdown() {
    let (m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.env.overlay.fail_index_appends(2);
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap_err();
    m.env.overlay.repair_index_at_shutdown();
    let m = m.restart(untracked);
    assert_eq!(m.read("src/local.env"), b"SECRET");
    assert!(lost_dirs(&m).is_empty(), "{:?}", lost_dirs(&m));
}

/// The copies the first pass made for entries before a failing one are
/// removed again (`Drop for Merge`).
#[test]
fn copies_of_a_failed_attempt_are_all_removed() {
    use jjfsd::fake_cas::Rpc;
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let with_two = tree_of(
        &cas,
        Some(b"SECRET"),
        vec![file("a.env", cas.insert_file(b"A"))],
    );
    let m = Mount::new(cas, with_two);
    // `a.env` is dirty (copied from its staging file); `local.env` is clean
    // and its read fails, after the first copy exists.
    m.write("src/a.env", b"A2");
    let outcome = m.handler().snapshot().unwrap();
    m.env.cas.inject_error(
        Rpc::ReadFile,
        core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down"),
    );
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(
            &untracked,
            Some(outcome.snapshot_gen),
            &keep(&["src/a.env", "src/local.env"]),
        )
        .unwrap_err();
    m.env.cas.clear_error(Rpc::ReadFile);
    let data = std::fs::read_dir(m.env.state_dir.path().join("overlay/data"))
        .unwrap()
        .count();
    assert_eq!(data, 0, "no copy left");
    assert!(index(&m).is_empty());
    assert_eq!(m.read("src/a.env"), b"A2");
}

// ---- strict checkouts, as jj-daemon sends them ----

/// As jj-daemon sends it: strict (no keep generation), after a snapshot.
#[test]
fn a_strict_keep_survives_later_strict_checkouts() {
    let (m, root) = mount();
    m.handler().snapshot().unwrap();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap();
    assert_kept(&m, "src/local.env", b"SECRET");
    // Another command's strict checkout.
    let other = {
        let cas = &m.env.cas;
        tree_of(cas, None, vec![file("new.rs", cas.insert_file(b"n"))])
    };
    m.handler().checkout(&other, None).unwrap();
    assert_kept(&m, "src/local.env", b"SECRET");
    // Revert to the old tree (publish failure): no deletion.
    m.write("src/local.env", b"NEWER");
    m.handler().checkout(&root, None).unwrap();
    assert_eq!(m.read("src/local.env"), b"NEWER");
}

#[test]
fn a_kept_file_in_a_dropped_directory_survives_later_strict_checkouts() {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let deep = cas.insert_tree(vec![file("x.env", cas.insert_file(b"deep secret"))]);
    let with_deep = tree_of(&cas, None, vec![tree("deep", deep)]);
    let m = Mount::new(cas, with_deep.clone());
    m.handler().snapshot().unwrap();
    let without = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(&without, None, &keep(&["src/deep/x.env"]))
        .unwrap();
    assert_kept(&m, "src/deep/x.env", b"deep secret");
    assert!(!m.handler().has_dirty_entries(), "dirty after keep");
    let other = {
        let cas = &m.env.cas;
        tree_of(cas, None, vec![file("new.rs", cas.insert_file(b"n"))])
    };
    m.handler().checkout(&other, None).unwrap();
    assert_kept(&m, "src/deep/x.env", b"deep secret");
    m.handler().checkout(&with_deep, None).unwrap();
    assert_eq!(m.read("src/deep/x.env"), b"deep secret");
    let m = m.restart(with_deep);
    assert_eq!(m.read("src/deep/x.env"), b"deep secret");
}

/// Keep a whole directory's files (`jj file untrack src/deep`), two files.
#[test]
fn two_kept_files_in_a_dropped_directory_survive_a_restart() {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let deep = cas.insert_tree(vec![
        file("x.env", cas.insert_file(b"x")),
        file("y.env", cas.insert_file(b"y")),
    ]);
    let with_deep = tree_of(&cas, None, vec![tree("deep", deep)]);
    let m = Mount::new(cas, with_deep);
    m.write("src/deep/y.env", b"y2");
    let sgen = m.handler().snapshot().unwrap().snapshot_gen;
    let without = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(
            &without,
            Some(sgen),
            &keep(&["src/deep/x.env", "src/deep/y.env"]),
        )
        .unwrap();
    assert_kept(&m, "src/deep/x.env", b"x");
    assert_kept(&m, "src/deep/y.env", b"y2");
    let m = m.restart(without);
    assert_kept(&m, "src/deep/x.env", b"x");
    assert_kept(&m, "src/deep/y.env", b"y2");
    assert!(lost_dirs(&m).is_empty());
}

/// A write after the snapshot, then a strict keep (refused), then a keeping
/// one.
#[test]
fn a_strict_keep_is_refused_while_a_write_is_unsnapshotted() {
    let (m, root) = mount();
    m.handler().snapshot().unwrap();
    m.write("src/local.env", b"late");
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap_err();
    assert_eq!(m.handler().current_root(), root);
    assert!(index(&m).is_empty());
    assert_eq!(m.read("src/local.env"), b"late");
}

/// Keep, restart, then the revert checkout to the old tree.
#[test]
fn a_kept_file_survives_a_restart_and_a_checkout_of_the_old_tree() {
    let (m, root) = mount();
    m.handler().snapshot().unwrap();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap();
    let m = m.restart(untracked);
    m.write("src/local.env", b"after restart");
    m.handler().checkout(&root, None).unwrap();
    assert_eq!(m.read("src/local.env"), b"after restart");
    assert!(lost_dirs(&m).is_empty());
}

/// A kept file that is then unlinked, with its removal line still queued (the
/// append failed), keeps its bytes until that line is on disk, as any overlay
/// file does: a crash before it must not bring the record back as an empty
/// file.
#[test]
fn an_unlinked_kept_file_keeps_its_bytes_until_its_removal_is_on_disk() {
    let (m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap();
    let data = m.env.state_dir.path().join("overlay/data");
    let count = || std::fs::read_dir(&data).unwrap().count();
    assert_eq!(count(), 1);
    m.env.overlay.fail_index_appends(1);
    m.unlink("src/local.env");
    assert!(has_record(&m, "src/local.env"), "removal line is queued");
    assert_eq!(count(), 1, "bytes stay while the record is on disk");
}

/// A root tree tracking the ignored `a/x.env` and `z/y.env`, and one that
/// tracks neither.
fn two_dirs() -> (Mount, TreeId, TreeId) {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let dir = |name: &str, env: &str| {
        let sub = cas.insert_tree(vec![file(env, cas.insert_file(b"SECRET"))]);
        tree(name, sub)
    };
    let gitignore = || file(".gitignore", cas.insert_file(RULES.as_bytes()));
    let with_envs = cas.insert_tree(vec![gitignore(), dir("a", "x.env"), dir("z", "y.env")]);
    let a_empty = cas.insert_tree(vec![]);
    let z_empty = cas.insert_tree(vec![]);
    let without = cas.insert_tree(vec![gitignore(), tree("a", a_empty), tree("z", z_empty)]);
    (Mount::new(cas, with_envs.clone()), with_envs, without)
}

/// Scenario: `jj file untrack a/x.env z/y.env` on a disk that fills up after
/// the first file's index line. The first file is kept, the second keep
/// fails, so the checkout fails and jj-daemon publishes nothing: `@` still
/// tracks `a/x.env`. The user then deletes `a/x.env`.
///
/// Passing means the next snapshot reports the deletion of the tracked file:
/// the failed checkout has not taken the tracked entry out of `a` on the
/// strength of a keep that never completed.
#[test]
fn a_deletion_after_a_checkout_that_failed_on_a_later_keep_is_reported() {
    let (m, root, without) = two_dirs();
    m.handler().snapshot().unwrap();
    m.env.overlay.fail_index_appends_after(1, 2);
    m.handler()
        .checkout_keeping(&without, None, &keep(&["a/x.env", "z/y.env"]))
        .unwrap_err();
    assert_eq!(m.handler().current_root(), root, "the checkout failed");

    m.unlink("a/x.env");

    assert!(
        snapshot_paths(&m).contains(&"a/x.env".to_owned()),
        "the deletion of a tracked file is reported"
    );
}

/// As above, then a restart on the tree the mount still serves (`root`),
/// where the queued line of the kept entry meets a tracked file at the same
/// path. The user's edit survives.
#[test]
fn a_queued_record_is_written_at_shutdown_and_meets_the_tracked_file_on_the_old_tree() {
    let (m, root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.env.overlay.fail_index_appends(2);
    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap_err();
    m.write("src/local.env", b"EDITED");
    m.env.overlay.repair_index_at_shutdown();
    let m = m.restart(root);
    assert_eq!(m.read("src/local.env"), b"EDITED");
    assert!(lost_dirs(&m).is_empty(), "{:?}", lost_dirs(&m));
}

/// Makes jj-daemon answer `code` for the tree of the directory `path`.
fn lose_tree(m: &Mount, path: &str, code: tonic::Code) {
    m.env.cas.inject_error_at(
        jjfsd::fake_cas::Rpc::ReadTree,
        path,
        jjfsd::cas_grpc::status_to_vfs_error(&tonic::Status::new(code, "injected")),
    );
}

/// An untrack that cannot read the directory of the file to keep fails and
/// changes nothing. It must not take the lost tree for a file that is not
/// there: it would then answer without having kept it.
#[test]
fn an_untrack_that_meets_a_lost_tree_fails_and_changes_nothing() {
    let (m, root) = mount();
    m.write("a.txt", b"EDITED");
    let snapshot_gen = m.handler().snapshot().unwrap().snapshot_gen;
    let untracked = tree_of(&m.env.cas, None, vec![]);
    lose_tree(&m, "src", tonic::Code::NotFound);

    m.handler()
        .checkout_keeping(&untracked, Some(snapshot_gen), &keep(&["src/local.env"]))
        .expect_err("the file was not kept");

    let error = m.try_ino("src/local.env").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    assert_eq!(m.handler().current_root(), root);
    assert_eq!(m.read("a.txt"), b"EDITED");
    assert_eq!(snapshot_paths(&m), ["a.txt"], "the edit is still unsaved");
    assert!(index(&m).is_empty(), "{:?}", index(&m));
}

/// A directory of the served commit whose tree is lost does not hold the
/// user there: a checkout of another commit names no path to keep, and needs
/// only the new trees. That holds after a restart too, whether or not a
/// program ran into the lost tree since, and with or without the directory
/// in the new commit. The ignored files below it are never lost.
#[test]
fn a_checkout_leaves_a_commit_whose_tree_is_lost() {
    for touched in [false, true] {
        for has_src in [true, false] {
            let what = format!("touched {touched}, src in the new commit {has_src}");
            let (m, _root) = mount();
            m.write("src/mine.env", b"MINE");
            assert_kept(&m, "src/mine.env", b"MINE");
            let rules = file(".gitignore", m.env.cas.insert_file(RULES.as_bytes()));
            // The store never had this tree.
            let lost = m.env.cas.insert_tree(vec![
                rules.clone(),
                tree("src", TreeId::new(b"lost".to_vec())),
            ]);
            let other = if has_src {
                let new = file("new.rs", m.env.cas.insert_file(b"new"));
                tree_of(&m.env.cas, None, vec![new])
            } else {
                m.env.cas.insert_tree(vec![rules])
            };

            let m = m.restart(lost.clone());
            if touched {
                // Already its lookup reads a directory with ignored files.
                let error = m.try_ino("src").unwrap_err();
                assert_eq!(error.errno(), libc::EIO, "{what}: {error}");
            }
            // An untrack below the lost tree can't tell what to keep.
            m.handler()
                .checkout_keeping(&other, Some(0), &keep(&["src/local.env"]))
                .expect_err(&what);
            assert_eq!(m.handler().current_root(), lost, "{what}");

            // `jj new` and `jj edit`: a snapshot, then a strict checkout.
            assert!(snapshot_paths(&m).is_empty(), "{what}");
            m.handler()
                .checkout(&other, None)
                .unwrap_or_else(|error| panic!("{what}: {error:?}"));

            assert_eq!(m.handler().current_root(), other, "{what}");
            assert!(has_record(&m, "src/mine.env"), "{what}: {:?}", index(&m));
            assert_eq!(m.read("src/mine.env"), b"MINE", "{what}");
            if has_src {
                assert_eq!(m.read("src/new.rs"), b"new", "{what}");
            }
            assert!(lost_dirs(&m).is_empty(), "{what}: {:?}", lost_dirs(&m));
        }
    }
}

/// A tree read that failed once with NOT_FOUND is cached as failed; once the
/// tree is back, `jj file untrack` below it must work, as after any other
/// failed read ("asking again works").
#[test]
fn untrack_works_once_a_lost_tree_is_back() {
    use jjfsd::fake_cas::Rpc;
    let (m, _root) = mount();
    let untracked = tree_of(&m.env.cas, None, vec![]);
    m.ino("src");
    m.env.cas.inject_error_at(
        Rpc::ReadTree,
        "src",
        jjfsd::cas_grpc::status_to_vfs_error(&tonic::Status::not_found("not yet")),
    );
    m.try_ino("src/lib.rs").unwrap_err();
    m.env.cas.clear_error(Rpc::ReadTree);
    std::thread::sleep(std::time::Duration::from_millis(1300));

    let mut last = None;
    for _ in 0..2 {
        last = m
            .handler()
            .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
            .err();
        if last.is_none() {
            break;
        }
    }
    assert!(last.is_none(), "untrack still fails: {last:?}");
    assert_kept(&m, "src/local.env", b"SECRET");
}

/// While the tree above a kept file is missing, the untrack fails and changes
/// nothing: it never answers without having kept the file. The next one asks
/// for the tree again, at once.
#[test]
fn untrack_fails_while_the_tree_above_a_kept_file_is_missing() {
    for code in [tonic::Code::NotFound, tonic::Code::Unavailable] {
        let (m, root) = mount();
        let untracked = tree_of(&m.env.cas, None, vec![]);
        m.ino("src");
        lose_tree(&m, "src", code);
        for attempt in 0..2 {
            m.handler()
                .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
                .expect_err(&format!(
                    "{code:?}, attempt {attempt}: the file was not kept"
                ));
            assert_eq!(m.handler().current_root(), root, "nothing changed");
        }
        m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
        m.handler()
            .checkout_keeping(&untracked, Some(0), &keep(&["src/local.env"]))
            .unwrap();
        assert_kept(&m, "src/local.env", b"SECRET");
    }
}

/// A checkout to the tree already served retries a directory whose read
/// failed for good, at any depth below directories it has no reason to read.
#[test]
fn a_checkout_to_the_same_tree_retries_a_lost_directory() {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let root = tree_of(&cas, None, vec![tree("deep", deep)]);
    let m = Mount::new(cas, root.clone());
    lose_tree(&m, "src/deep", tonic::Code::NotFound);
    m.try_ino("src/deep/x").unwrap_err();
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
    let error = m.try_ino("src/deep/x").unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "the failure is cached");
    let reads = m.env.cas.calls().read_tree;

    m.handler().checkout(&root, None).unwrap();
    assert_eq!(
        m.env.cas.calls().read_tree,
        reads,
        "the checkout reads none"
    );
    assert_eq!(m.read("src/deep/x"), b"x");
}
