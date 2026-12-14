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
    assert_eq!(snapshot_paths(&m), ["src/lib.rs"]);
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

#[test]
fn a_write_racing_the_checkout_lands_in_the_kept_file() {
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
    assert!(!writers.lock().is_err());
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
    let _ = root;

    m.handler()
        .checkout_keeping(&untracked, None, &keep(&["src/local.env"]))
        .unwrap();
    assert_kept(&m, "src/local.env", b"SECRET");
    let m = m.restart(untracked);
    assert_kept(&m, "src/local.env", b"SECRET");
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

// ---- review probes ----

/// As jj-daemon sends it: strict (no keep generation), after a snapshot.
#[test]
fn probe_strict_keep_then_strict_checkouts() {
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
fn probe_kept_dir_then_strict_checkouts() {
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
fn probe_kept_two_files_in_dropped_dir_restart() {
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
fn probe_dirty_unsnapshotted_strict_refused_nothing_changes() {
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
fn probe_keep_restart_then_old_tree() {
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
