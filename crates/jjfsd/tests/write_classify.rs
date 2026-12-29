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

//! Classification at create time: an untracked new entry that the `.gitignore`
//! files on disk ignore lives in the overlay directory, is served like any
//! other file, and never reaches the dirty set or a snapshot; every other new
//! entry is dirty as before, and a tracked path stays tracked whatever the
//! rules say.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use jjfsd::control::ChangedEntry;
use jjfsd::control::ControlHandler as _;
use jjfsd::overlay::OVERLAY_DIR_NAME;
use write_support_control::entry;
use write_support_dirs::Mount;

fn snapshot_paths(m: &Mount) -> Vec<String> {
    let outcome = m.handler().snapshot().unwrap();
    outcome
        .entries
        .into_iter()
        .map(|ChangedEntry { repo_path, .. }| repo_path)
        .collect()
}

fn overlay_files(m: &Mount) -> usize {
    std::fs::read_dir(m.env.state_dir.path().join(OVERLAY_DIR_NAME).join("data"))
        .map_or(0, |entries| entries.count())
}

fn staging_files(m: &Mount) -> usize {
    std::fs::read_dir(m.env.state_dir.path().join("staging")).map_or(0, |entries| entries.count())
}

/// A mount whose root `.gitignore` holds `rules`, already snapshotted, so
/// later counters show only what the test does next.
fn mount_with_rules(rules: &str) -> Mount {
    let mut m = Mount::fixture();
    m.write(".gitignore", rules.as_bytes());
    m.handler().snapshot().unwrap();
    m.env.drain_signals();
    m
}

#[test]
fn an_ignored_build_output_is_served_but_never_dirty() {
    let mut m = mount_with_rules("target/\n");
    let generation = m.env.overlay.current_generation();

    m.mkdir("target");
    m.mkdir("target/debug");
    m.write("target/debug/app.o", b"object code");
    m.write("target/top.o", b"top");
    m.symlink("target/latest", "debug");
    m.write("target/top.o", b"top, rewritten");

    assert_eq!(m.read("target/debug/app.o"), b"object code");
    assert_eq!(m.read("target/top.o"), b"top, rewritten");
    assert_eq!(m.list("target"), ["debug", "latest", "top.o"]);
    assert_eq!(m.list(""), [".gitignore", "a.txt", "link", "src", "target"]);

    assert_eq!(
        m.env.overlay.current_generation(),
        generation,
        "an overlay entry takes no generation"
    );
    assert_eq!(m.env.drain_signals(), 0, "and sends no WorkspaceDirty");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![entry::file(
            ".gitignore",
            m.env.cas.insert_file(b"target/\n")
        )],
        "the snapshot lists no overlay entry"
    );
    assert_eq!(
        overlay_files(&m),
        2,
        "the two files are stored in the overlay"
    );
    assert_eq!(staging_files(&m), 1, "only .gitignore is staged");
}

#[test]
fn a_new_source_file_is_dirty() {
    let m = mount_with_rules("target/\n");
    m.write("src/new.rs", b"fn new() {}");
    m.write("notes.txt", b"notes");
    assert_eq!(
        snapshot_paths(&m),
        [".gitignore", "notes.txt", "src/new.rs"]
    );
}

#[test]
fn a_tracked_file_that_matches_a_rule_is_still_tracked() {
    let m = mount_with_rules("a.txt\n*.rs\n");
    m.write("a.txt", b"edited alpha");
    m.write("src/lib.rs", b"edited lib");
    m.write("src/extra.rs", b"untracked, ignored");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"a.txt".to_owned()), "{paths:?}");
    assert!(paths.contains(&"src/lib.rs".to_owned()), "{paths:?}");
    assert!(!paths.contains(&"src/extra.rs".to_owned()), "{paths:?}");
    assert_eq!(m.read("src/extra.rs"), b"untracked, ignored");
}

#[test]
fn a_tracked_name_recreated_under_a_rule_is_dirty() {
    let m = mount_with_rules("a.txt\n");
    m.unlink("a.txt");
    m.write("a.txt", b"again");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"a.txt".to_owned()), "{paths:?}");
}

#[test]
fn a_nested_gitignore_with_negation_gives_the_stock_answer() {
    let m = mount_with_rules("*.log\n");
    m.write("src/.gitignore", b"!keep.log\n");
    m.write("src/keep.log", b"kept");
    m.write("src/drop.log", b"dropped");
    m.write("top.log", b"dropped too");
    assert_eq!(
        snapshot_paths(&m),
        [".gitignore", "src/.gitignore", "src/keep.log"]
    );
}

#[test]
fn a_gitignore_edit_takes_effect_for_the_next_create() {
    let m = mount_with_rules("*.log\n");
    m.write("first.log", b"hidden");
    assert_eq!(snapshot_paths(&m), [".gitignore"]);

    m.write(".gitignore", b"*.tmp\n");
    m.write("second.log", b"now visible");
    m.write("third.tmp", b"now hidden");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"second.log".to_owned()), "{paths:?}");
    assert!(!paths.contains(&"third.tmp".to_owned()), "{paths:?}");
}

#[test]
fn rules_that_stop_matching_make_an_overlay_entry_visible() {
    let m = mount_with_rules("*.log\n");
    m.write("first.log", b"was hidden");
    m.write(".gitignore", b"*.tmp\n");
    let outcome = m.handler().snapshot().unwrap();
    assert!(
        outcome.entries.contains(&entry::file(
            "first.log",
            m.env.cas.insert_file(b"was hidden")
        )),
        "{:?}",
        outcome.entries
    );
    assert_eq!(m.read("first.log"), b"was hidden");
}

#[test]
fn rules_that_start_matching_leave_dirty_entries_dirty() {
    // Once a snapshot reported it, the entry is tracked (stock jj's
    // working-copy commit holds it): a rule does not take it out.
    let m = mount_with_rules("*.tmp\n");
    m.write("early.log", b"dirty before the rule");
    assert!(snapshot_paths(&m).contains(&"early.log".to_owned()));
    m.write(".gitignore", b"*.log\n");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"early.log".to_owned()), "{paths:?}");
}

/// A dirty entry no snapshot reported is untracked, as in stock jj: a rule
/// that starts matching it moves it into the overlay, bytes and all.
#[test]
fn rules_that_start_matching_move_an_unreported_dirty_entry_into_the_overlay() {
    let m = mount_with_rules("*.tmp\n");
    m.write("early.log", b"dirty before the rule");
    m.write(".gitignore", b"*.log\n");
    let paths = snapshot_paths(&m);
    assert!(!paths.contains(&"early.log".to_owned()), "{paths:?}");
    assert_eq!(m.read("early.log"), b"dirty before the rule");
    assert_eq!(overlay_files(&m), 1);
}

#[test]
fn renaming_an_overlay_entry_to_a_visible_path_makes_it_dirty() {
    let m = mount_with_rules("target/\n");
    m.mkdir("target");
    m.write("target/app.o", b"object");
    m.rename("target/app.o", "app.o");
    assert_eq!(m.read("app.o"), b"object");
    let outcome = m.handler().snapshot().unwrap();
    assert!(
        outcome
            .entries
            .contains(&entry::file("app.o", m.env.cas.insert_file(b"object"))),
        "{:?}",
        outcome.entries
    );
}

#[test]
fn renaming_an_overlay_directory_to_a_visible_path_makes_its_files_dirty() {
    let m = mount_with_rules("target/\n");
    m.mkdir("target");
    m.mkdir("target/debug");
    m.write("target/debug/app.o", b"object");
    m.rename("target", "out");
    assert_eq!(m.read("out/debug/app.o"), b"object");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"out/debug/app.o".to_owned()), "{paths:?}");
}

#[test]
fn renaming_an_overlay_entry_to_another_ignored_path_keeps_it_hidden() {
    let m = mount_with_rules("target/\nbuild/\n");
    m.mkdir("target");
    m.mkdir("build");
    m.write("target/app.o", b"object");
    m.rename("target/app.o", "build/app.o");
    assert_eq!(m.read("build/app.o"), b"object");
    assert_eq!(snapshot_paths(&m), [".gitignore"]);
}

#[test]
fn renaming_a_dirty_entry_to_an_ignored_path_keeps_its_bytes_in_the_snapshot() {
    // A path a snapshot reported is tracked until a checkout applies it, as
    // stock jj's working-copy commit holds it: a dirty entry renamed there
    // stays dirty although a rule now ignores the path.
    let m = mount_with_rules("# nothing yet\n");
    m.mkdir("target");
    m.write("target/notes.txt", b"notes");
    assert!(snapshot_paths(&m).contains(&"target/notes.txt".to_owned()));
    m.write(".gitignore", b"target/\n");
    m.write("notes.txt", b"notes 2");
    m.rename("notes.txt", "target/notes.txt");
    assert_eq!(m.read("target/notes.txt"), b"notes 2");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"target/notes.txt".to_owned()), "{paths:?}");
}

/// A new dirty file no snapshot reported, renamed to an ignored path, is
/// untracked and ignored there, as in stock jj: it moves into the overlay.
#[test]
fn renaming_an_unreported_dirty_file_to_an_ignored_path_moves_it_into_the_overlay() {
    let m = mount_with_rules("target/\n*.o\n");
    m.mkdir("target");
    m.write("notes.txt", b"notes");
    m.rename("notes.txt", "target/notes.txt");
    m.write("main.tmp", b"object");
    m.rename("main.tmp", "main.o");
    let paths = snapshot_paths(&m);
    assert_eq!(paths, [".gitignore"]);
    assert_eq!(m.read("target/notes.txt"), b"notes");
    assert_eq!(m.read("main.o"), b"object");
    assert_eq!(overlay_files(&m), 2);
    // Only the edited `.gitignore` is dirty.
    assert_eq!(staging_files(&m), 1);
}

/// A tracked file renamed to an ignored path stays a change: its old path
/// is deleted and the new one reported, never hidden.
#[test]
fn renaming_a_tracked_file_to_an_ignored_path_keeps_it_in_the_snapshot() {
    let m = mount_with_rules("*.o\n");
    m.write("a.txt", b"edited");
    m.rename("a.txt", "a.o");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"a.txt".to_owned()), "{paths:?}");
    // Edited, so its bytes are its own: untracked at the new path and never
    // reported there, it moves into the overlay; the old path is deleted.
    assert!(!paths.contains(&"a.o".to_owned()), "{paths:?}");
    assert_eq!(m.read("a.o"), b"edited");
}

#[test]
fn a_gitignore_that_arrives_by_rename_is_unknown_so_creates_stay_dirty() {
    let m = Mount::fixture();
    m.write(".gitignore.tmp", b"target/\n");
    m.rename(".gitignore.tmp", ".gitignore");
    m.mkdir("target");
    m.write("target/app.o", b"object");
    // In doubt about the rules the create is dirty; the snapshot learns them
    // first, and then, as nothing reported the entry, moves it into the
    // overlay, bytes and all.
    assert_eq!(staging_files(&m), 2);
    let paths = snapshot_paths(&m);
    assert!(!paths.contains(&"target/app.o".to_owned()), "{paths:?}");
    assert_eq!(m.read("target/app.o"), b"object");
    // The snapshot learned the file, so the next create is classified.
    m.write("target/second.o", b"two");
    let outcome = m.handler().snapshot().unwrap();
    assert!(
        !outcome
            .entries
            .iter()
            .any(|e| e.repo_path == "target/second.o"),
        "{:?}",
        outcome.entries
    );
}

#[test]
fn the_base_rules_given_from_outside_apply() {
    let mut m = Mount::fixture();
    m.env.overlay.set_base_ignore_rules(b"*.swp\n".to_vec());
    m.write("a.swp", b"swap");
    m.write("b.txt", b"text");
    assert_eq!(snapshot_paths(&m), ["b.txt"]);
    assert_eq!(m.env.drain_signals(), 1, "only b.txt announced");
}

/// The fixture's tree plus a root `.gitignore` of `rules`, as the commit
/// that a snapshot of `.gitignore` becomes.
fn root_with_rules(m: &Mount, rules: &str) -> jjfsd::cas::TreeId {
    use write_support_dirs::file;
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        write_support_dirs::tree("deep", deep),
    ]);
    cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(rules.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
        write_support_dirs::tree("src", src),
        write_support_dirs::symlink("link", cas.insert_symlink("a.txt")),
    ])
}

#[test]
fn a_checkout_neither_drops_overlay_entries_nor_counts_them_as_dirty() {
    let m = mount_with_rules("target/\n");
    m.mkdir("target");
    m.write("target/app.o", b"object");
    m.symlink("target/latest", "app.o");
    let outcome = m.handler().snapshot().unwrap();
    let committed = root_with_rules(&m, "target/\n");
    m.handler()
        .checkout(&committed, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("target/app.o"), b"object");
    assert_eq!(m.list("target"), ["app.o", "latest"]);
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
    assert_eq!(overlay_files(&m), 1, "the bytes were not deleted");
}

#[test]
fn a_strict_checkout_ignores_overlay_entries() {
    let m = mount_with_rules("target/\n");
    let outcome = m.handler().snapshot().unwrap();
    let committed = root_with_rules(&m, "target/\n");
    m.handler()
        .checkout(&committed, Some(outcome.snapshot_gen))
        .unwrap();
    m.mkdir("target");
    m.write("target/app.o", b"object");
    m.handler().checkout(&committed, None).unwrap();
    assert_eq!(m.read("target/app.o"), b"object");
}

/// Like [`root_with_rules`], plus extra root files.
fn committed_root(m: &Mount, rules: &str, extra: &[(&str, &[u8])]) -> jjfsd::cas::TreeId {
    use write_support_dirs::file;
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        write_support_dirs::tree("deep", deep),
    ]);
    let mut entries = vec![
        file(".gitignore", cas.insert_file(rules.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
        write_support_dirs::tree("src", src),
        write_support_dirs::symlink("link", cas.insert_symlink("a.txt")),
    ];
    for (name, bytes) in extra {
        entries.push(file(name, cas.insert_file(bytes)));
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    cas.insert_tree(entries)
}

fn snap(m: &Mount) -> (Vec<ChangedEntry>, u64) {
    let outcome = m.handler().snapshot().unwrap();
    (outcome.entries, outcome.snapshot_gen)
}

#[test]
fn a_checkout_that_keeps_an_overlay_file_leaves_no_trace_when_it_is_unlinked() {
    // A committed file must not be hidden, and then deleted by the next
    // snapshot, because an overlay file of that name once existed.
    let m = mount_with_rules("*.log\n");
    m.write("debug.log", b"local");
    let (_, generation) = snap(&m);
    let t2 = committed_root(&m, "*.log\n", &[]);
    m.handler().checkout(&t2, Some(generation)).unwrap();
    m.unlink("debug.log");
    let (_, generation) = snap(&m);
    let t3 = committed_root(&m, "*.log\n", &[("debug.log", b"teammate")]);
    m.handler().checkout(&t3, Some(generation)).unwrap();
    assert_eq!(m.read("debug.log"), b"teammate");
    let (entries, _) = snap(&m);
    assert!(
        !entries.iter().any(|e| e.repo_path == "debug.log"),
        "{entries:?}"
    );
}

#[test]
fn a_checkout_that_tracks_the_path_of_an_overlay_file_shows_edits_as_modifications() {
    let m = mount_with_rules("*.log\n");
    m.write("debug.log", b"local");
    let (_, generation) = snap(&m);
    let t3 = committed_root(&m, "*.log\n", &[("debug.log", b"committed")]);
    m.handler().checkout(&t3, Some(generation)).unwrap();
    m.write("debug.log", b"user edit of a tracked path");
    let (entries, _) = snap(&m);
    assert!(
        entries.iter().any(|e| e.repo_path == "debug.log"),
        "{entries:?}"
    );
    assert_eq!(m.read("debug.log"), b"user edit of a tracked path");
}

#[test]
fn a_promoted_entry_is_retired_like_any_other_and_later_commits_win() {
    let m = mount_with_rules("*.log\n");
    m.write("debug.log", b"local");
    let (_, generation) = snap(&m);
    let t2 = committed_root(&m, "*.log\n", &[]);
    m.handler().checkout(&t2, Some(generation)).unwrap();
    m.write(".gitignore", b"*.tmp\n");
    let (entries, generation) = snap(&m);
    assert!(
        entries.iter().any(|e| e.repo_path == "debug.log"),
        "{entries:?}"
    );
    let committed = committed_root(&m, "*.tmp\n", &[("debug.log", b"local")]);
    m.handler().checkout(&committed, Some(generation)).unwrap();
    let (entries, generation) = snap(&m);
    assert!(entries.is_empty(), "retired: {entries:?}");
    let t4 = committed_root(&m, "*.tmp\n", &[("debug.log", b"teammate")]);
    m.handler().checkout(&t4, Some(generation)).unwrap();
    assert_eq!(m.read("debug.log"), b"teammate");
    let (entries, _) = snap(&m);
    assert!(entries.is_empty(), "{entries:?}");
    m.handler().checkout(&t4, None).unwrap();
}

#[test]
fn rules_that_a_checkout_adds_are_read_before_any_entry_is_re_evaluated() {
    let mut m = Mount::fixture();
    m.env.overlay.set_base_ignore_rules(b"*.o\n".to_vec());
    m.write("src/x.o", b"object");
    let (_, generation) = snap(&m);
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![write_support_dirs::file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"# nothing\n")),
        write_support_dirs::file("lib.rs", cas.insert_file(b"lib")),
        write_support_dirs::file("main.rs", cas.insert_file(b"main")),
        write_support_dirs::tree("deep", deep),
    ]);
    let t = cas.insert_tree(vec![
        write_support_dirs::file("a.txt", cas.insert_file(b"alpha")),
        write_support_dirs::tree("src", src),
        write_support_dirs::symlink("link", cas.insert_symlink("a.txt")),
    ]);
    m.handler().checkout(&t, Some(generation)).unwrap();
    let (entries, _) = snap(&m);
    assert!(
        !entries.iter().any(|e| e.repo_path == "src/x.o"),
        "{entries:?}"
    );
    m.env.drain_signals();
}

#[test]
fn a_gitignore_saved_by_temp_and_rename_does_not_promote_the_overlay() {
    let m = mount_with_rules("target/\n");
    m.mkdir("target");
    m.write("target/app.o", b"object");
    m.write(".gitignore.tmp", b"target/\n# edited\n");
    m.rename(".gitignore.tmp", ".gitignore");
    let (entries, _) = snap(&m);
    assert!(
        !entries.iter().any(|e| e.repo_path.starts_with("target/")),
        "{entries:?}"
    );
    assert_eq!(m.read("target/app.o"), b"object");
}

#[test]
fn an_unlinked_overlay_entry_is_forgotten_and_its_bytes_deleted() {
    let m = mount_with_rules("*.log\n");
    m.write("a.log", b"x");
    let ino = m.ino("a.log");
    assert_eq!(overlay_files(&m), 1);
    m.unlink("a.log");
    snap(&m);
    assert!(!m.env.overlay.classifier().is_ignored_node(ino));
    assert_eq!(overlay_files(&m), 0);
}

#[test]
fn promoting_a_big_overlay_directory_is_fast() {
    // Sixteen thousand files: a scan of every overlay entry per promoted entry
    // takes seconds, a walk of the subtree takes milliseconds. Measured in
    // CPU time, which a loaded machine does not stretch as it does the wall
    // clock (from 25 ms to 400 ms).
    let m = mount_with_rules("target/\n");
    m.mkdir("target");
    for i in 0..16000 {
        m.write(&format!("target/f{i}.o"), b"o");
    }
    let started = thread_cpu_time();
    m.rename("target", "out");
    let used = thread_cpu_time() - started;
    assert!(used < std::time::Duration::from_millis(1000), "{used:?}");
}

/// The CPU time the calling thread has used so far.
fn thread_cpu_time() -> std::time::Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid `timespec` for the call to fill in.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    std::time::Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

#[test]
fn creates_do_not_ask_jj_daemon_for_rules_again() {
    let m = Mount::fixture();
    let cas = &m.env.cas;
    // A committed root `.gitignore`, read once, however many creates follow.
    let committed = committed_root(&m, "*.log\n", &[]);
    m.handler().checkout(&committed, None).unwrap();
    for i in 0..5 {
        m.write(&format!("a{i}.log"), b"x");
    }
    let reads = |cas: &jjfsd::fake_cas::FakeCas| {
        cas.call_log()
            .into_iter()
            .filter(|call| call.rpc == jjfsd::fake_cas::Rpc::ReadFile)
            .count()
    };
    let before = reads(cas);
    for i in 5..30 {
        m.write(&format!("a{i}.log"), b"x");
    }
    assert_eq!(reads(cas), before);
}

fn lost_bytes(m: &Mount) -> Vec<Vec<u8>> {
    fn walk(dir: &std::path::Path, out: &mut Vec<Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(m.env.state_dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("lost-")
        {
            walk(&path, &mut out);
        }
    }
    out
}

#[test]
fn a_committed_directory_wins_over_an_overlay_file_of_the_same_name() {
    let m = mount_with_rules("*.log\n");
    m.write("debug.log", b"local");
    let (_, generation) = snap(&m);
    let inner = m.env.cas.insert_tree(vec![write_support_dirs::file(
        "inner.txt",
        m.env.cas.insert_file(b"teammate"),
    )]);
    let committed = committed_root(&m, "*.log\n", &[]);
    // The same tree plus the directory `debug.log`.
    let with_dir = {
        use write_support_dirs::file;
        let cas = &m.env.cas;
        let src = cas.insert_tree(vec![
            file("lib.rs", cas.insert_file(b"lib")),
            file("main.rs", cas.insert_file(b"main")),
            write_support_dirs::tree(
                "deep",
                cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]),
            ),
        ]);
        let mut entries = vec![
            file(".gitignore", cas.insert_file(b"*.log\n")),
            file("a.txt", cas.insert_file(b"alpha")),
            write_support_dirs::tree("debug.log", inner),
            write_support_dirs::tree("src", src),
            write_support_dirs::symlink("link", cas.insert_symlink("a.txt")),
        ];
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        cas.insert_tree(entries)
    };
    let _ = committed;
    m.handler().checkout(&with_dir, Some(generation)).unwrap();
    assert_eq!(m.read("debug.log/inner.txt"), b"teammate");
    let (entries, _) = snap(&m);
    assert!(
        !entries.iter().any(|e| e.repo_path.starts_with("debug.log")),
        "{entries:?}"
    );
    assert!(lost_bytes(&m).contains(&b"local".to_vec()));
}

#[test]
fn a_committed_file_wins_over_an_overlay_directory_of_the_same_name() {
    let m = mount_with_rules("out/\n");
    m.mkdir("out");
    m.write("out/a.o", b"obj");
    let (_, generation) = snap(&m);
    let committed = committed_root(&m, "out/\n", &[("out", b"committed")]);
    m.handler().checkout(&committed, Some(generation)).unwrap();
    assert_eq!(m.read("out"), b"committed");
    let (entries, _) = snap(&m);
    assert!(
        !entries.iter().any(|e| e.repo_path.starts_with("out")),
        "{entries:?}"
    );
    assert!(lost_bytes(&m).contains(&b"obj".to_vec()));
}

/// Snapshots, and checks out a tree with a file `new`. It must be there then,
/// and nothing left to report: a snapshot that said `new` is deleted would
/// remove a file nobody touched.
#[track_caller]
fn check_a_committed_file_takes_the_name_new(m: &Mount) {
    let (_, generation) = snap(m);
    let committed = committed_root(m, "*.o\n", &[("new", b"committed")]);
    m.handler().checkout(&committed, Some(generation)).unwrap();
    assert_eq!(m.read("new"), b"committed");
    assert!(m.list("").contains(&"new".to_owned()), "{:?}", m.list(""));
    let (entries, _) = snap(m);
    assert_eq!(entries, []);
}

#[test]
fn a_committed_file_wins_over_a_directory_with_empty_directories() {
    let m = mount_with_rules("*.o\n");
    m.mkdir("new");
    m.mkdir("new/sub");
    m.mkdir("new/sub/sub");
    check_a_committed_file_takes_the_name_new(&m);
}

#[test]
fn a_committed_file_wins_over_a_directory_with_committed_files_and_an_empty_one() {
    let m = mount_with_rules("*.o\n");
    m.mkdir("new");
    m.mkdir("new/sub");
    m.write("new/f", b"in a commit");
    check_a_committed_file_takes_the_name_new(&m);
}

#[test]
fn a_committed_file_wins_over_a_directory_with_ignored_files_which_are_set_aside() {
    let m = mount_with_rules("*.o\n");
    m.mkdir("new");
    m.mkdir("new/sub");
    m.write("new/f", b"in a commit");
    m.write("new/x.o", b"object");
    m.write("new/sub/y.o", b"object below");
    check_a_committed_file_takes_the_name_new(&m);
    let lost = lost_bytes(&m);
    for bytes in [&b"object"[..], b"object below"] {
        assert!(lost.contains(&bytes.to_vec()), "{bytes:?}: {lost:?}");
    }
}

/// What nobody has committed yet keeps its place, and what is ignored next to
/// it stays too.
#[test]
fn a_directory_with_a_change_newer_than_the_snapshot_stays_over_a_committed_file() {
    let m = mount_with_rules("*.o\n");
    m.mkdir("new");
    m.mkdir("new/sub");
    m.write("new/f", b"in a commit");
    m.write("new/x.o", b"object");
    let (_, generation) = snap(&m);
    m.write("new/sub/late", b"late");
    let committed = committed_root(&m, "*.o\n", &[("new", b"committed")]);
    m.handler().checkout(&committed, Some(generation)).unwrap();
    assert_eq!(m.read("new/sub/late"), b"late");
    assert_eq!(m.read("new/x.o"), b"object");
    assert_eq!(m.list("new"), ["sub", "x.o"]);
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"new/sub/late".to_owned()), "{paths:?}");
}

/// Only a directory of that name is ignored, so the snapshot has the file.
#[test]
fn a_file_deleted_after_the_snapshot_stays_so_under_an_ignored_directory() {
    let m = mount_with_rules("new/\n");
    m.write("new", b"in a commit");
    let (_, generation) = snap(&m);
    m.unlink("new");
    m.mkdir("new");
    m.write("new/x", b"ignored");
    let committed = committed_root(&m, "new/\n", &[("new", b"in a commit")]);
    m.handler().checkout(&committed, Some(generation)).unwrap();
    assert_eq!(m.read("new/x"), b"ignored");
    let (entries, _) = snap(&m);
    assert_eq!(entries, [entry::deleted("new")]);
}

#[test]
fn a_nested_gitignore_edit_reaches_creates_after_the_matcher_was_cached() {
    let m = mount_with_rules("# nothing\n");
    m.write("src/.gitignore", b"*.dat\n");
    m.write("src/a.dat", b"hidden");
    m.write("src/b.dat", b"hidden too");
    m.write("src/.gitignore", b"*.bin\n");
    m.write("src/c.dat", b"now visible");
    m.write("src/d.bin", b"now hidden");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"src/c.dat".to_owned()), "{paths:?}");
    assert!(!paths.contains(&"src/d.bin".to_owned()), "{paths:?}");
}

#[test]
fn an_unlinked_but_still_open_overlay_file_keeps_the_cleanup_pending() {
    use core_vfs_reimpl::filesystem::Filesystem as _;
    let m = mount_with_rules("*.log\n");
    let (ino, fh) = m.open_write("open.log");
    m.fs.write(write_support::owner(), ino, fh, 0, b"hello")
        .unwrap();
    m.write("closed.log", b"x");
    m.unlink("open.log");
    m.unlink("closed.log");
    snap(&m);
    assert!(m.env.overlay.classifier().orphans_pending());
    m.fs.write(write_support::owner(), ino, fh, 5, b" world")
        .unwrap();
    assert_eq!(
        m.fs.read(write_support::owner(), ino, fh, 0, 100).unwrap(),
        b"hello world"
    );
    m.fs.release(write_support::owner(), ino, fh).unwrap();
    snap(&m);
    assert!(!m.env.overlay.classifier().orphans_pending());
}

#[test]
fn an_overlay_entry_a_checkout_displaced_is_unlinked_in_the_store_too() {
    let m = mount_with_rules("*.log\n");
    m.write("debug.log", b"local");
    let ino = m.ino("debug.log");
    let (_, generation) = snap(&m);
    let cas = m.env.cas.clone();
    let inner = cas.insert_tree(vec![write_support_dirs::file(
        "inner.txt",
        cas.insert_file(b"teammate"),
    )]);
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.log\n")),
        write_support_dirs::tree("debug.log", inner),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let committed = cas.insert_tree(entries);
    m.handler().checkout(&committed, Some(generation)).unwrap();
    snap(&m);
    let locked = core_vfs_reimpl::locking::lock_all(m.fs.store()).unwrap();
    let left_over = locked.get(ino).is_ok_and(|inode| !inode.parents.is_empty());
    assert!(!left_over, "the displaced inode still lists a parent");
}

/// Fixed regression (model seed 361): a directory holding an ignored file
/// moves onto a name whose path the base tree tracks.
#[test]
fn an_ignored_file_moved_with_its_directory_onto_a_tracked_path_is_a_change() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let t = cas.insert_tree(vec![write_support_dirs::file(
        "y.o",
        cas.insert_file(b"committed"),
    )]);
    let mut entries = Vec::new();
    for e in [
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("t", t),
    ] {
        entries.push(e);
    }
    let _ = root;
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    let m = Mount::new(cas, tree);
    m.mkdir("src");
    m.write("src/y.o", b"mine");
    m.rename("t", "src2");
    snap(&m);
    m.rename("src", "t");
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("t/y.o", m.env.cas.insert_file(b"mine"))),
        "{entries:?}"
    );
}

/// Fixed regression (model seed 1387): a new directory made over a tracked one
/// must not hide a file at a path the base tree tracks.
#[test]
fn a_directory_made_over_a_tracked_one_does_not_hide_files_at_tracked_paths() {
    let (cas, _root) = write_support_dirs::fixture_with_rules("*.o\n");
    let src = cas.insert_tree(vec![write_support_dirs::file(
        "y.o",
        cas.insert_file(b"committed"),
    )]);
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("src", src),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    let m = Mount::new(cas, tree);
    m.rename("src", "u");
    m.mkdir("src");
    m.write("x.o", b"mine");
    m.rename("x.o", "src/y.o");
    let (entries, _) = snap(&m);
    assert!(
        entries.contains(&entry::file("src/y.o", m.env.cas.insert_file(b"mine"))),
        "{entries:?}"
    );
}

/// Found by the model: when a directory stops being ignored, the files below
/// it are classified on their own, as stock jj does for every path.
#[test]
fn files_below_a_directory_that_stops_being_ignored_are_classified_on_their_own() {
    let m = mount_with_rules("target/\n");
    m.mkdir("target");
    m.write("target/a.o", b"object");
    m.write("target/notes.txt", b"notes");
    m.write(".gitignore", b"*.o\n");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"target/notes.txt".to_owned()), "{paths:?}");
    assert!(!paths.contains(&"target/a.o".to_owned()), "{paths:?}");
    assert_eq!(m.read("target/a.o"), b"object");
}

/// Replacing a tracked directory wholesale (a clean rebuild does `rm -rf` and
/// `mkdir`) must not make its build outputs visible: only the names the
/// replaced directory tracked are.
#[test]
fn outputs_in_a_directory_made_over_a_tracked_one_stay_ignored() {
    let (cas, _root) = write_support_dirs::fixture_with_rules("*.o\n");
    let src = cas.insert_tree(vec![write_support_dirs::file(
        "lib.rs",
        cas.insert_file(b"lib"),
    )]);
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("src", src),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    let m = Mount::new(cas, tree);
    m.unlink("src/lib.rs");
    m.rmdir("src").unwrap();
    m.mkdir("src");
    m.write("src/lib.rs", b"lib again");
    for i in 0..3 {
        m.write(&format!("src/f{i}.o"), b"object");
    }
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"src/lib.rs".to_owned()), "{paths:?}");
    assert!(!paths.iter().any(|p| p.ends_with(".o")), "{paths:?}");
}

#[test]
fn outputs_in_a_directory_renamed_over_a_tracked_one_stay_ignored() {
    let (cas, _root) = write_support_dirs::fixture_with_rules("*.o\n");
    let src = cas.insert_tree(vec![write_support_dirs::file(
        "lib.rs",
        cas.insert_file(b"lib"),
    )]);
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("src", src),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    let m = Mount::new(cas, tree);
    m.mkdir("tmp");
    m.write("tmp/lib.rs", b"lib2");
    m.write("tmp/x.o", b"object");
    m.unlink("src/lib.rs");
    m.rmdir("src").unwrap();
    m.rename("tmp", "src");
    m.write("src/y.o", b"object 2");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"src/lib.rs".to_owned()), "{paths:?}");
    assert!(!paths.iter().any(|p| p.ends_with(".o")), "{paths:?}");
}

/// Renaming a tracked directory: names its tree tracks are not tracked at the
/// new path, so outputs there stay ignored (stock jj looks at the path).
#[test]
fn outputs_in_a_renamed_tracked_directory_stay_ignored() {
    let (cas, _root) = write_support_dirs::fixture_with_rules("*.o\n");
    let src = cas.insert_tree(vec![write_support_dirs::file(
        "y.o",
        cas.insert_file(b"committed"),
    )]);
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("src", src),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    let m = Mount::new(cas, tree);
    m.rename("src", "u");
    m.unlink("u/y.o");
    m.write("u/y.o", b"object");
    let (entries, _) = snap(&m);
    let uploaded = entries.iter().any(|e| {
        e.repo_path == "u/y.o" && matches!(e.kind, jjfsd::control::ChangedEntryKind::File { .. })
    });
    assert!(!uploaded, "{entries:?}");
    // The clean subtree moves as a `Tree` entry, and the committed file is
    // deleted in it.
    assert!(entries.contains(&entry::deleted("u/y.o")), "{entries:?}");
}

/// Fixed regression (model seed 101914): a tracked file deleted in a renamed
/// directory and replaced by an ignored file of the same name stays deleted in
/// the snapshot (the clean subtree that moved would bring it back).
#[test]
fn an_ignored_file_replacing_a_tracked_one_in_a_renamed_directory_still_deletes_it() {
    let (cas, _root) = write_support_dirs::fixture_with_rules("*.o\n");
    let u = cas.insert_tree(vec![write_support_dirs::file(
        "y.o",
        cas.insert_file(b"committed"),
    )]);
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("u", u),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    let m = Mount::new(cas, tree);
    m.rename("u", "src");
    m.unlink("src/y.o");
    m.write("src/y.o", b"mine");
    let (entries, _) = snap(&m);
    assert!(entries.contains(&entry::deleted("src/y.o")), "{entries:?}");
    assert!(
        !entries.iter().any(
            |e| matches!(e.kind, jjfsd::control::ChangedEntryKind::File { .. })
                && e.repo_path == "src/y.o"
        ),
        "{entries:?}"
    );
}

/// A root with `.gitignore` = `*.o` and a committed directory `x.o/` holding
/// `f`.
fn tracked_directory_with_an_ignored_name()
-> (std::sync::Arc<jjfsd::fake_cas::FakeCas>, jjfsd::cas::TreeId) {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let dir = cas.insert_tree(vec![write_support_dirs::file(
        "f",
        cas.insert_file(b"committed"),
    )]);
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("x.o", dir),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    (cas, tree)
}

fn uploads(entries: &[ChangedEntry], path: &str) -> bool {
    entries.iter().any(|e| {
        e.repo_path == path
            && matches!(
                e.kind,
                jjfsd::control::ChangedEntryKind::File { .. }
                    | jjfsd::control::ChangedEntryKind::Symlink { .. }
            )
    })
}

/// Stock jj tracks files only: a new file where the tree has a directory of
/// that name is untracked, so a rule ignores it (jj-local-working-copy 0.48
/// skips a new file when it has no file state and `matches_file`). The
/// directory's removal is still reported.
#[test]
fn an_ignored_file_replacing_a_tracked_directory_is_not_uploaded() {
    let (cas, tree) = tracked_directory_with_an_ignored_name();
    let m = Mount::new(cas, tree);
    m.unlink("x.o/f");
    m.rmdir("x.o").unwrap();
    m.write("x.o", b"SECRET object");
    let (entries, _) = snap(&m);
    assert!(!uploads(&entries, "x.o"), "{entries:?}");
    assert!(entries.contains(&entry::deleted("x.o")), "{entries:?}");
    assert_eq!(m.read("x.o"), b"SECRET object");
}

/// The same for a symlink.
#[test]
fn an_ignored_symlink_replacing_a_tracked_directory_is_not_uploaded() {
    let (cas, tree) = tracked_directory_with_an_ignored_name();
    let m = Mount::new(cas, tree);
    m.unlink("x.o/f");
    m.rmdir("x.o").unwrap();
    m.symlink("x.o", "elsewhere");
    let (entries, _) = snap(&m);
    assert!(!uploads(&entries, "x.o"), "{entries:?}");
}

/// The same when the tracked directory moved away first, and an untracked
/// one took its name and was removed: the path is looked up in the tree.
#[test]
fn an_ignored_file_replacing_a_tracked_directory_moved_away_is_not_uploaded() {
    let (cas, tree) = tracked_directory_with_an_ignored_name();
    let m = Mount::new(cas, tree);
    m.rename("x.o", "keep");
    m.mkdir("sub");
    m.rename("sub", "x.o");
    m.rmdir("x.o").unwrap();
    m.write("x.o", b"SECRET object");
    let (entries, _) = snap(&m);
    assert!(!uploads(&entries, "x.o"), "{entries:?}");
}

/// The same for an ignored file renamed onto the name.
#[test]
fn an_ignored_file_renamed_over_a_removed_tracked_directory_is_not_uploaded() {
    let (cas, tree) = tracked_directory_with_an_ignored_name();
    let m = Mount::new(cas, tree);
    m.write("y.o", b"SECRET object");
    m.unlink("x.o/f");
    m.rmdir("x.o").unwrap();
    m.rename("y.o", "x.o");
    let (entries, _) = snap(&m);
    assert!(!uploads(&entries, "x.o"), "{entries:?}");
}

/// And it stays ignored when a rule change makes the snapshot re-evaluate
/// the overlay entries against the tree.
#[test]
fn an_ignored_file_replacing_a_tracked_directory_stays_ignored_when_rules_change() {
    let (cas, tree) = tracked_directory_with_an_ignored_name();
    let m = Mount::new(cas, tree);
    m.unlink("x.o/f");
    m.rmdir("x.o").unwrap();
    m.write("x.o", b"SECRET object");
    m.write(".gitignore", b"*.o\n*.tmp\n");
    let (entries, _) = snap(&m);
    assert!(!uploads(&entries, "x.o"), "{entries:?}");
}

/// A new directory where the tree has a file of that name is tested against
/// the rules like any directory, as in stock jj: files made in it are
/// ignored, and the tracked file's removal is reported.
#[test]
fn an_ignored_directory_replacing_a_tracked_file_ignores_its_files() {
    let (cas, _root) = write_support_dirs::fixture_with_rules("build/\n");
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"build/\n")),
        write_support_dirs::file("build", cas.insert_file(b"committed")),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    let m = Mount::new(cas, tree);
    m.unlink("build");
    m.mkdir("build");
    m.write("build/out", b"SECRET object");
    let (entries, _) = snap(&m);
    assert!(!uploads(&entries, "build/out"), "{entries:?}");
    assert!(entries.contains(&entry::deleted("build")), "{entries:?}");
}

/// The same where the path is looked up in the tree: in a new directory made
/// where the tree has one (its own tree does not answer), a new file at the
/// path of a tracked directory is untracked.
#[test]
fn an_ignored_file_at_the_path_of_a_tracked_directory_in_a_new_directory_is_not_uploaded() {
    let (cas, x_tree) = tracked_directory_with_an_ignored_name();
    let mut entries = vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\n")),
        write_support_dirs::tree("d", x_tree),
    ];
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let tree = cas.insert_tree(entries);
    let m = Mount::new(cas, tree);
    m.rename("d", "keep");
    m.mkdir("d");
    m.write("d/x.o", b"SECRET object");
    let (entries, _) = snap(&m);
    assert!(!uploads(&entries, "d/x.o"), "{entries:?}");
}

/// An ignored symlink that a committed entry of another kind displaces is
/// kept in `lost-` too (as a file holding its target), not only logged.
#[test]
fn a_committed_file_wins_over_an_overlay_symlink_which_is_kept_in_lost() {
    let m = mount_with_rules("*.log\n");
    m.symlink("debug.log", "where/it/pointed");
    let (_, generation) = snap(&m);
    let committed = committed_root(&m, "*.log\n", &[("debug.log", b"committed")]);
    m.handler().checkout(&committed, Some(generation)).unwrap();
    assert_eq!(m.read("debug.log"), b"committed");
    assert!(
        lost_bytes(&m).contains(&b"where/it/pointed".to_vec()),
        "{:?}",
        lost_bytes(&m)
    );
}

/// Cargo makes `target/` by writing `.tmpXXXX/CACHEDIR.TAG` and renaming
/// `.tmpXXXX` to `target`: the files of a new directory renamed to an ignored
/// name are untracked and ignored at their final paths, as stock jj leaves
/// them, so no snapshot reports them.
#[test]
fn a_new_directory_renamed_to_an_ignored_name_keeps_its_files_out_of_snapshots() {
    let cas = std::sync::Arc::new(jjfsd::fake_cas::FakeCas::new());
    let rules = cas.insert_file(b"/target\n");
    let a = cas.insert_file(b"a");
    let root = cas.insert_tree(vec![
        write_support_dirs::file(".gitignore", rules),
        write_support_dirs::file("a.txt", a),
    ]);
    let m = Mount::new(cas, root.clone());
    m.mkdir(".tmp1");
    m.write(".tmp1/CACHEDIR.TAG", b"sig");
    m.mkdir(".tmp1/sub");
    m.write(".tmp1/sub/x", b"x");
    m.rename(".tmp1", "target");
    m.write("target/more", b"more");
    let paths = snapshot_paths(&m);
    assert!(
        paths.iter().all(|p| !p.starts_with("target")),
        "ignored paths reached the snapshot: {paths:?}"
    );
    assert_eq!(m.read("target/CACHEDIR.TAG"), b"sig");
    // And they are overlay entries now: they survive a restart.
    let m = m.restart(root);
    assert_eq!(m.read("target/CACHEDIR.TAG"), b"sig");
    assert_eq!(m.read("target/sub/x"), b"x");
    assert_eq!(m.read("target/more"), b"more");
}

/// A CAS whose uploads first run `hook` (on another thread, as a concurrent
/// FUSE request would): a seam between a snapshot's walk and its upload.
struct Hooked<'a> {
    inner: &'a jjfsd::fake_cas::FakeCas,
    hook: &'a (dyn Fn(&str) + Send + Sync),
}

#[async_trait::async_trait]
impl jjfsd::cas::CasClient for Hooked<'_> {
    async fn hello(&self) -> core_vfs_reimpl::error::VfsResult<jjfsd::cas::HelloInfo> {
        self.inner.hello().await
    }
    async fn list_workspaces(
        &self,
    ) -> core_vfs_reimpl::error::VfsResult<Vec<jjfsd::cas::WorkspaceInfo>> {
        self.inner.list_workspaces().await
    }
    async fn read_tree(
        &self,
        w: &jjfsd::cas::WorkspaceRef,
        p: &str,
        t: &jjfsd::cas::TreeId,
        tok: &str,
        n: u32,
    ) -> core_vfs_reimpl::error::VfsResult<jjfsd::cas::TreePage> {
        self.inner.read_tree(w, p, t, tok, n).await
    }
    async fn stat_file(
        &self,
        w: &jjfsd::cas::WorkspaceRef,
        p: &str,
        f: &jjfsd::cas::FileId,
    ) -> core_vfs_reimpl::error::VfsResult<u64> {
        self.inner.stat_file(w, p, f).await
    }
    async fn read_file(
        &self,
        w: &jjfsd::cas::WorkspaceRef,
        p: &str,
        f: &jjfsd::cas::FileId,
        o: u64,
        l: Option<u64>,
    ) -> core_vfs_reimpl::error::VfsResult<Vec<u8>> {
        self.inner.read_file(w, p, f, o, l).await
    }
    async fn write_file(
        &self,
        w: &jjfsd::cas::WorkspaceRef,
        p: &str,
        l: Option<u64>,
        c: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
    ) -> core_vfs_reimpl::error::VfsResult<jjfsd::cas::FileId> {
        std::thread::scope(|s| {
            s.spawn(|| (self.hook)(p)).join().unwrap();
        });
        self.inner.write_file(w, p, l, c).await
    }
    async fn read_symlink(
        &self,
        w: &jjfsd::cas::WorkspaceRef,
        p: &str,
        i: &jjfsd::cas::SymlinkId,
    ) -> core_vfs_reimpl::error::VfsResult<String> {
        self.inner.read_symlink(w, p, i).await
    }
    async fn write_symlink(
        &self,
        w: &jjfsd::cas::WorkspaceRef,
        p: &str,
        t: &str,
    ) -> core_vfs_reimpl::error::VfsResult<jjfsd::cas::SymlinkId> {
        self.inner.write_symlink(w, p, t).await
    }
}

#[test]
fn a_file_a_snapshot_reports_is_not_moved_into_the_overlay_during_its_upload() {
    let m = mount_with_rules("# none\n");
    m.write("f.log", b"v1");
    let done = std::sync::atomic::AtomicBool::new(false);
    let hook = |path: &str| {
        if path == "f.log" && !done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            m.write(".gitignore", b"*.log\n");
            m.handler().has_dirty_entries();
        }
    };
    let cas = Hooked {
        inner: &m.env.cas,
        hook: &hook,
    };
    let outcome =
        jjfsd::snapshot::snapshot(&m.fs, &m.env.overlay, &cas, &write_support::workspace())
            .unwrap();
    let paths: Vec<_> = outcome
        .entries
        .iter()
        .map(|e| e.repo_path.clone())
        .collect();
    assert!(paths.contains(&"f.log".to_owned()));
    // S is published: its tree tracks f.log.
    let committed = committed_root(&m, "# none\n", &[("f.log", b"v1")]);
    m.handler()
        .checkout(&committed, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("f.log"), b"v1");
    m.write("f.log", b"v2");
    let p = snapshot_paths(&m);
    assert!(
        p.contains(&"f.log".to_owned()),
        "edit of tracked f.log not snapshotted: {p:?}"
    );
}

#[test]
fn a_file_a_snapshot_reports_reaches_the_next_one_although_a_rule_came_during_its_upload() {
    // Same race, but a second snapshot before S's checkout applies.
    let m = mount_with_rules("# none\n");
    m.write("f.log", b"v1");
    let done = std::sync::atomic::AtomicBool::new(false);
    let hook = |path: &str| {
        if path == "f.log" && !done.swap(true, std::sync::atomic::Ordering::SeqCst) {
            m.write(".gitignore", b"*.log\n");
            m.handler().has_dirty_entries();
        }
    };
    let cas = Hooked {
        inner: &m.env.cas,
        hook: &hook,
    };
    let s1 = jjfsd::snapshot::snapshot(&m.fs, &m.env.overlay, &cas, &write_support::workspace())
        .unwrap();
    assert!(s1.entries.iter().any(|e| e.repo_path == "f.log"));
    m.write("f.log", b"v2");
    let p = snapshot_paths(&m);
    // Without the race, f.log was reported by S1 and stays dirty, so S2 reports
    // it.
    assert!(
        p.contains(&"f.log".to_owned()),
        "S2 dropped f.log that S1 reported: {p:?}"
    );
}

/// Scenario: a tracked, unedited file is renamed to a name the rules ignore
/// (`mv a.txt a.bak` under `*.bak`). Stock jj reports only `D a.txt`: the new
/// path is untracked and ignored, so it is left out of the commit. The old
/// path counts as deleted, and the file moves into the overlay with its
/// current bytes; the committed content stays in the tree it came from.
/// Passing means the snapshot holds the deletion of `a.txt` and no `a.bak`
/// (the `.gitignore` the fixture wrote is reported as well), and `a.bak`
/// stays readable.
#[test]
fn renaming_a_clean_tracked_file_to_an_ignored_name_does_not_commit_it() {
    let m = mount_with_rules("*.bak\n");
    m.rename("a.txt", "a.bak");
    assert_eq!(snapshot_paths(&m), [".gitignore", "a.txt"]);
    assert_eq!(m.read("a.bak"), b"alpha");
    assert_eq!(overlay_files(&m), 1, "its bytes are an overlay entry now");
    assert_eq!(staging_files(&m), 1, "only .gitignore is staged");
}

/// A snapshot walk that finds nothing to report must not move clean files
/// that were never renamed: a tracked file under a rule that ignores its name
/// stays tracked.
#[test]
fn a_clean_tracked_file_that_matches_a_rule_stays_tracked_and_clean() {
    let m = mount_with_rules("a.txt\n");
    // Only the `.gitignore` the fixture wrote is reported.
    assert_eq!(snapshot_paths(&m), [".gitignore"]);
    assert_eq!(m.read("a.txt"), b"alpha");
    assert_eq!(overlay_files(&m), 0);
}

/// The same for a clean tracked symlink.
#[test]
fn renaming_a_clean_tracked_symlink_to_an_ignored_name_does_not_commit_it() {
    let m = mount_with_rules("*.bak\n");
    m.rename("link", "link.bak");
    assert_eq!(snapshot_paths(&m), [".gitignore", "link"]);
    {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let link = m.ino("link.bak");
        assert_eq!(
            m.fs.readlink(write_support::owner(), link).unwrap(),
            "a.txt"
        );
    }
    assert_eq!(overlay_files(&m), 0, "a symlink has no data file");
}

/// A clean file moved into the overlay by a snapshot and renamed back to its
/// tracked name is a visible entry again: the file is there with its bytes
/// and no ignored name is reported.
#[test]
fn a_clean_tracked_file_moved_into_the_overlay_can_be_renamed_back() {
    let m = mount_with_rules("*.bak\n");
    m.rename("a.txt", "a.bak");
    assert_eq!(snapshot_paths(&m), [".gitignore", "a.txt"]);
    m.rename("a.bak", "a.txt");
    assert_eq!(m.read("a.txt"), b"alpha");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"a.txt".to_owned()), "{paths:?}");
    assert!(!paths.contains(&"a.bak".to_owned()), "{paths:?}");
}

/// Stock jj decides what is tracked from the working-copy commit as of the
/// last snapshot, so a file a snapshot reported stays tracked when it is
/// deleted and made again before the next snapshot, whatever the rules say by
/// then.
#[test]
fn a_tracked_file_recreated_under_a_new_rule_before_a_snapshot_stays_tracked() {
    let m = mount_with_rules("# nothing yet\n");
    m.write("foo.txt", b"v1");
    assert!(snapshot_paths(&m).contains(&"foo.txt".to_owned()));
    m.write(".gitignore", b"foo.txt\n");
    m.unlink("foo.txt");
    m.write("foo.txt", b"v2");
    let outcome = m.handler().snapshot().unwrap();
    assert!(
        outcome
            .entries
            .contains(&entry::file("foo.txt", m.env.cas.insert_file(b"v2"))),
        "{:?}",
        outcome.entries
    );
    assert_eq!(m.read("foo.txt"), b"v2");
}

/// The same when an editor saves by renaming an ignored temporary file over
/// the tracked one: a rename is atomic, so no snapshot can fall between.
#[test]
fn a_tracked_file_replaced_by_a_renamed_ignored_file_stays_tracked() {
    let m = mount_with_rules("# nothing yet\n");
    m.write("foo.txt", b"v1");
    assert!(snapshot_paths(&m).contains(&"foo.txt".to_owned()));
    m.write(".gitignore", b"foo.txt\n*.tmp\n");
    m.write("foo.txt.tmp", b"v2");
    m.rename("foo.txt.tmp", "foo.txt");
    let outcome = m.handler().snapshot().unwrap();
    assert!(
        outcome
            .entries
            .contains(&entry::file("foo.txt", m.env.cas.insert_file(b"v2"))),
        "{:?}",
        outcome.entries
    );
}

/// A reported subtree does not make everything created below it tracked: new
/// build output under it stays an overlay entry, as before.
#[test]
fn new_ignored_output_below_a_reported_directory_stays_in_the_overlay() {
    let m = mount_with_rules("*.o\n");
    m.rename("src", "src2");
    assert!(snapshot_paths(&m).contains(&"src2".to_owned()));
    m.write("src2/new.o", b"object");
    let paths = snapshot_paths(&m);
    assert!(
        !paths.iter().any(|path| path.ends_with("new.o")),
        "{paths:?}"
    );
    assert_eq!(m.read("src2/new.o"), b"object");
    assert_eq!(overlay_files(&m), 1);
}

/// A directory renamed away and reported by a snapshot is a reported subtree,
/// not a reported file at each path below it. A tracked file moved into it
/// afterwards, to a name the rules ignore, is untracked there in stock jj
/// (the new path was never in the tree), so it is not committed.
#[test]
fn a_file_moved_into_a_reported_renamed_directory_at_an_ignored_name_is_not_committed() {
    let m = mount_with_rules("*.o\n");
    m.rename("src", "src2");
    assert!(snapshot_paths(&m).contains(&"src2".to_owned()));
    m.rename("a.txt", "src2/a.o");
    let paths = snapshot_paths(&m);
    assert!(!paths.iter().any(|path| path.ends_with("a.o")), "{paths:?}");
    assert!(paths.contains(&"a.txt".to_owned()), "{paths:?}");
    assert_eq!(m.read("src2/a.o"), b"alpha");
}

/// A tracked file that came into a renamed directory with it is tracked
/// content that moved: stock jj keeps it tracked, as a modification, even when
/// a rule matches its name by the time it is edited. Only what is new in the
/// directory, as the moved `a.o` above, can be ignored.
#[test]
fn a_tracked_file_in_a_renamed_directory_edited_under_a_new_rule_stays_tracked() {
    let m = mount_with_rules("*.o\n");
    m.rename("src", "src2");
    assert!(snapshot_paths(&m).contains(&"src2".to_owned()));
    m.write(".gitignore", b"*.o\n*.rs\n");
    m.write("src2/lib.rs", b"edited lib");
    let outcome = m.handler().snapshot().unwrap();
    assert!(
        outcome.entries.iter().any(|entry| {
            entry.repo_path == "src2/lib.rs"
                && matches!(entry.kind, jjfsd::control::ChangedEntryKind::File { .. })
        }),
        "{:?}",
        outcome.entries
    );
    assert_eq!(m.read("src2/lib.rs"), b"edited lib");
    assert_eq!(overlay_files(&m), 0, "nothing moved into the overlay");
}

/// Once a stop gave up on jj-daemon, a snapshot asks it for nothing more under
/// the store lock, neither rule files nor trees: one that needs any fails, and
/// reports nothing.
#[test]
fn a_snapshot_reads_nothing_once_fetching_is_closed() {
    let m = mount_with_rules("*.o\n");
    m.write("src/x.o", b"object");
    m.write("src/deep/y.o", b"object");
    let root = committed_root(&m, "*.tmp\n", &[]);
    // Restarted, nothing is hydrated: neither the rules nor the directories
    // that hold the ignored files.
    let m = m.restart(root);
    m.env.overlay.close_fetching();
    let before = m.env.cas.calls();
    m.handler().snapshot().unwrap_err();
    let after = m.env.cas.calls();
    assert_eq!(after.read_tree, before.read_tree);
    assert_eq!(after.read_file, before.read_file);
    assert!(m.handler().has_dirty_entries(), "nobody could tell");
    // A user's call right after reads what the snapshot was refused.
    assert_eq!(m.list("src"), ["deep", "lib.rs", "main.rs", "x.o"]);
    assert!(!m.env.overlay.nothing_to_snapshot(), "nobody could tell");

    // Nor the tree that tells whether a path is tracked.
    let m = mount_with_rules("*.o\n");
    m.write("src/x.o", b"object");
    let (_, generation) = snap(&m);
    let root = committed_root(&m, "*.o\n", &[]);
    m.handler().checkout(&root, Some(generation)).unwrap();
    m.env.overlay.close_fetching();
    let before = m.env.cas.calls().read_tree;
    m.handler().snapshot().unwrap_err();
    assert_eq!(m.env.cas.calls().read_tree, before);
    assert!(!m.env.overlay.nothing_to_snapshot(), "nobody could tell");

    // Refused before the walk, it makes no pin: nothing touches the directory.
    let m = mount_with_rules("*.o\n");
    m.write("src/x.o", b"object");
    m.write("a.txt", b"edited");
    let root = committed_root(&m, "*.o\n", &[]);
    m.handler().checkout(&root, Some(0)).unwrap();
    m.env.overlay.close_fetching();
    let pins = m.env.state_dir.path().join("pins");
    let touched = || std::fs::metadata(&pins).unwrap().modified().unwrap();
    let before = touched();
    std::thread::sleep(std::time::Duration::from_millis(50));
    m.handler().snapshot().unwrap_err();
    assert_eq!(touched(), before, "a pin was made");
    assert_eq!(m.read("a.txt"), b"edited");
    assert!(m.handler().changes_left().unwrap().count > 0);

    // Refused in the walk, by the content of a renamed file, it leaves none,
    // and sends no notice that would bring the next snapshot at once.
    let mut m = mount_with_rules("*.log\n");
    m.list("src");
    m.rename("src/main.rs", "src/main.log");
    snapshot_paths(&m);
    m.rename("src/lib.rs", "src/lib.log");
    m.env.overlay.close_fetching();
    m.env.drain_signals();
    m.handler().snapshot().unwrap_err();
    assert_eq!(m.env.drain_signals(), 0);
    let pins = std::fs::read_dir(m.env.state_dir.path().join("pins")).unwrap();
    assert_eq!(pins.count(), 0);
}

/// Ignored files in a directory that cannot be read are not checked by a
/// snapshot, and the next one that can read it checks them.
#[test]
fn ignored_files_in_an_unreadable_directory_stay_unchecked() {
    use jjfsd::fake_cas::Rpc;
    let m = mount_with_rules("*.o\n");
    m.write("src/x.o", b"object");
    let root = committed_root(&m, "*.tmp\n", &[]);
    let m = m.restart(root);
    let gone = core_vfs_reimpl::error::VfsError::unavailable("no jj-daemon");
    m.env.cas.inject_error_at(Rpc::ReadTree, "src", gone);
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
    assert!(!m.env.overlay.nothing_to_snapshot(), "nobody could tell");
    m.env.cas.clear_error(Rpc::ReadTree);
    // A directory that failed is not asked for again at once (`RETRY_PAUSE`).
    std::thread::sleep(std::time::Duration::from_millis(1100));
    assert_eq!(snapshot_paths(&m), ["src/x.o"]);
}

/// Ignored files in a directory that the tree no longer has do not stay
/// unchecked: else no stop would end early again.
#[test]
fn ignored_files_in_a_removed_directory_are_not_unchecked() {
    use write_support_dirs::file;
    for deep_only in [false, true] {
        let m = mount_with_rules("*.o\n");
        m.write("src/deep/x.o", b"object");
        let cas = m.env.cas.clone();
        let mut entries = vec![file(".gitignore", cas.insert_file(b"*.o\n"))];
        if deep_only {
            let src = cas.insert_tree(vec![file("lib.rs", cas.insert_file(b"lib"))]);
            entries.push(write_support_dirs::tree("src", src));
        }
        let m = m.restart(cas.insert_tree(entries));
        snapshot_paths(&m);
        assert!(m.env.overlay.nothing_to_snapshot(), "{deep_only}");
    }
}

/// New excludes can make a change of an ignored file as a checkout can.
#[test]
fn new_excludes_leave_ignored_files_to_be_checked() {
    let m = mount_with_rules("# nothing\n");
    let excludes = |rules: &[u8]| jjfsd::settings::Settings {
        excludes: vec![jjfsd::settings::IgnoreFile {
            origin: "global".to_owned(),
            content: rules.to_vec(),
        }],
        jj_lib_version: jjfsd::settings::JJ_LIB_VERSION.to_owned(),
    };
    m.env.overlay.apply_settings(&excludes(b"*.o\n"));
    m.write("x.o", b"object");
    snapshot_paths(&m);
    let asked = m.env.overlay.classifier().examinations_asked();
    m.env.overlay.apply_settings(&excludes(b"*.tmp\n"));
    assert_ne!(m.env.overlay.classifier().examinations_asked(), asked);
    assert!(m.env.overlay.classifier().examination_due());
    assert!(snapshot_paths(&m).contains(&"x.o".to_owned()));
}

/// The names of a hard link are in doubt while the rules cannot be read.
#[test]
fn a_link_whose_rules_cannot_be_read_stays_unchecked() {
    use jjfsd::fake_cas::Rpc;
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let (_, generation) = snap(&m);
    let root = committed_root(&m, "a.o\n", &[]);
    m.handler().checkout(&root, Some(generation)).unwrap();
    let gone = core_vfs_reimpl::error::VfsError::unavailable("no jj-daemon");
    m.env.cas.inject_error(Rpc::ReadFile, gone);
    snapshot_paths(&m);
    assert!(m.env.overlay.classifier().examination_due());
    m.env.cas.clear_error(Rpc::ReadFile);
    assert!(snapshot_paths(&m).contains(&"b.o".to_owned()));
    assert!(!m.env.overlay.classifier().examination_due());
}

/// The count of what a stop leaves behind, which must not call jj-daemon.
fn count_without_a_call(m: &Mount) -> usize {
    let before = m.env.cas.call_log().len();
    let left = m.handler().changes_left().unwrap();
    let calls = &m.env.cas.call_log()[before..];
    assert!(calls.is_empty(), "the count called jj-daemon: {calls:?}");
    left.count
}

/// The count asks jj-daemon for nothing, whatever a snapshot would have to read
/// in its place, and spoils nothing for the snapshot that can.
#[test]
fn the_count_at_a_stop_never_calls_jj_daemon() {
    // Rule files, and the trees that tell whether a path is tracked.
    let m = mount_with_rules("*.o\n");
    m.write("src/fresh.txt", b"fresh");
    m.write("fresh.tmp", b"fresh");
    let root = committed_root(&m, "*.tmp\n", &[]);
    m.handler().checkout(&root, Some(0)).unwrap();
    assert!(count_without_a_call(&m) > 0);

    // The content of a clean file that a rename brought to an ignored name.
    let m = mount_with_rules("*.log\n");
    // This one moves, so the rules and the trees' listings are in memory.
    m.list("src");
    m.rename("src/main.rs", "src/main.log");
    snapshot_paths(&m);
    m.rename("a.txt", "a.log");
    m.rename("src/lib.rs", "src/lib.log");
    let index = m.env.state_dir.path().join(OVERLAY_DIR_NAME).join("index");
    let lines = std::fs::read(&index).unwrap();
    assert_eq!(count_without_a_call(&m), 6, "with two from before");
    assert_eq!(std::fs::read(&index).unwrap(), lines, "nothing moved");
    let mut paths = snapshot_paths(&m);
    paths.sort();
    assert_eq!(paths, [".gitignore", "a.txt", "src/lib.rs", "src/main.rs"]);
    assert_eq!(m.read("a.log"), b"alpha");

    // The target of a clean symlink, at an ignored name and at another one.
    for name in ["link.log", "moved"] {
        let m = mount_with_rules("*.log\n");
        m.list("");
        m.rename("link", name);
        assert_eq!(count_without_a_call(&m), 3, "with `.gitignore`");
    }

    // Directories nobody read, with ignored files below them.
    let m = mount_with_rules("*.o\n");
    m.write("src/deep/y.o", b"object");
    let root = committed_root(&m, "*.o\n", &[]);
    let m = m.restart(root);
    m.write("fresh.txt", b"fresh");
    assert_eq!(count_without_a_call(&m), 1);
    assert_eq!(m.list("src/deep"), ["x", "y.o"]);

    // A tree entry that an ignored directory of its name displaced: the next
    // lookup in its directory reads it. The count makes one there for an entry
    // that nothing looked up: an ignored file that the tree tracks after a
    // restart.
    let m = mount_with_rules("*.log\nout/\n");
    m.write("t.log", b"local");
    m.mkdir("out");
    m.write("out/x", b"object");
    let root = committed_root(&m, "*.log\nout/\n", &[("t.log", b"tracked")]);
    let m = m.restart(root);
    m.list("");
    let entries = [("t.log", &b"tracked"[..]), ("out", b"tracked")];
    let root = committed_root(&m, "*.log\nout/\n", &entries);
    m.handler().checkout(&root, Some(0)).unwrap();
    assert_eq!(count_without_a_call(&m), 1);
    assert_eq!(m.read("out"), b"tracked");
    assert_eq!(m.read("t.log"), b"local");
}
