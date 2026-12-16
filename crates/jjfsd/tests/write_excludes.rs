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

//! The excludes of jj-daemon's `Settings` are the classifier's base rules:
//! lowest precedence, under the `.gitignore` files on disk, as stock jj chains
//! them. A change of their bytes makes the next snapshot re-evaluate every
//! overlay entry; an entry the new rules no longer ignore becomes dirty and is
//! reported, a dirty entry is never moved into the overlay, and equal bytes
//! change nothing.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::collections::BTreeSet;
use std::path::Path;

use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::repo_path::RepoPath;
use jjfsd::classify::Classifier;
use jjfsd::classify::RuleBytes;
use jjfsd::classify::Verdict;
use jjfsd::control::ChangedEntry;
use jjfsd::control::ControlHandler as _;
use jjfsd::settings::IgnoreFile;
use jjfsd::settings::JJ_LIB_VERSION;
use jjfsd::settings::Settings;
use write_support_control::entry;
use write_support_dirs::Mount;

fn excludes(files: &[(&str, &str)]) -> Settings {
    Settings {
        excludes: files
            .iter()
            .map(|(origin, text)| IgnoreFile {
                origin: (*origin).to_owned(),
                content: text.as_bytes().to_vec(),
            })
            .collect(),
        jj_lib_version: JJ_LIB_VERSION.to_owned(),
    }
}

/// Settings whose one excludes file holds `rules`.
fn rules(rules: &str) -> Settings {
    excludes(&[("excludes", rules)])
}

fn snapshot_paths(m: &Mount) -> Vec<String> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|ChangedEntry { repo_path, .. }| repo_path)
        .collect()
}

/// A mount that got `settings` the way a `Control` stream delivers them.
fn mount_with(settings: &Settings) -> Mount {
    let m = Mount::fixture();
    m.handler().apply_settings(settings).unwrap();
    m
}

#[test]
fn an_excludes_rule_ignores_a_new_file_at_create_time() {
    let mut m = mount_with(&rules("*.swp\n"));
    m.write("a.swp", b"swap");
    m.write("b.txt", b"text");
    assert_eq!(snapshot_paths(&m), ["b.txt"]);
    assert_eq!(m.read("a.swp"), b"swap", "served from the overlay");
    assert_eq!(m.env.drain_signals(), 1, "only b.txt announced");
}

#[test]
fn the_same_path_is_not_ignored_without_the_excludes() {
    let m = Mount::fixture();
    m.write("a.swp", b"swap");
    assert_eq!(snapshot_paths(&m), ["a.swp"]);
    let m = mount_with(&rules(""));
    m.write("a.swp", b"swap");
    assert_eq!(
        snapshot_paths(&m),
        ["a.swp"],
        "empty excludes ignore nothing"
    );
}

#[test]
fn an_excludes_directory_rule_hides_everything_below() {
    let m = mount_with(&rules("build/\n"));
    m.mkdir("build");
    m.write("build/out.bin", b"out");
    m.write("src/keep.rs", b"kept");
    assert_eq!(snapshot_paths(&m), ["src/keep.rs"]);
}

#[test]
fn a_gitignore_negation_overrides_an_excludes_rule() {
    let m = mount_with(&rules("*.o\n"));
    m.write(".gitignore", b"!x.o\n");
    m.handler().snapshot().unwrap();
    m.write("x.o", b"wanted");
    m.write("y.o", b"unwanted");
    assert_eq!(snapshot_paths(&m), [".gitignore", "x.o"]);
}

#[test]
fn an_excludes_negation_never_overrides_the_tree_gitignore() {
    let m = mount_with(&rules("!keep.log\n"));
    m.write(".gitignore", b"*.log\n");
    m.handler().snapshot().unwrap();
    m.write("keep.log", b"still ignored");
    m.write("a.log", b"ignored");
    m.write("a.txt", b"edited");
    assert_eq!(snapshot_paths(&m), [".gitignore", "a.txt"]);
}

#[test]
fn later_excludes_files_take_precedence_over_earlier_ones() {
    // The global excludes file first, `.git/info/exclude` over it.
    let m = mount_with(&excludes(&[
        ("global", "*.tmp\n"),
        ("info/exclude", "!keep.tmp\n"),
    ]));
    m.write("a.tmp", b"ignored");
    m.write("keep.tmp", b"visible");
    assert_eq!(snapshot_paths(&m), ["keep.tmp"]);
}

/// Parity with jj-lib's own chaining: the excludes first, then each
/// directory's `.gitignore` from the root down, and a directory that matches
/// hides what is below it. The reference is jj-lib's `GitIgnoreFile` chained
/// in the order stock jj's snapshot chains it.
#[test]
fn the_verdicts_equal_jj_libs_own_chaining() {
    let global = "*.o\n*.swp\nbuild/\n!pinned.swp\nsecret.*\n";
    let exclude = "!secret.pub\n";
    let root_gitignore = "!x.o\n*.tmp\n/only-root.dat\n";
    let sub_gitignore = "!y.tmp\n*.swp\ndeep/\n";
    let paths = [
        "x.o",
        "y.o",
        "sub/x.o",
        "sub/y.o",
        "sub/y.tmp",
        "sub/z.tmp",
        "z.tmp",
        "build/out.bin",
        "sub/build/out.bin",
        "pinned.swp",
        "sub/pinned.swp",
        "sub/a.swp",
        "secret.key",
        "secret.pub",
        "sub/secret.key",
        "notes.txt",
        "only-root.dat",
        "sub/only-root.dat",
        "sub/deep/y.tmp",
        "sub/deep/notes.txt",
        "sub/other/y.tmp",
        "sub/other/n.o",
    ];

    // What stock jj does.
    let mut chain = GitIgnoreFile::empty();
    for (origin, text) in [("global", global), ("info/exclude", exclude)] {
        chain = chain
            .chain(RepoPath::root(), Path::new(origin), text.as_bytes())
            .unwrap();
    }
    chain = chain
        .chain(
            RepoPath::root(),
            Path::new(".gitignore"),
            root_gitignore.as_bytes(),
        )
        .unwrap();
    chain = chain
        .chain(
            RepoPath::from_internal_string("sub").unwrap(),
            Path::new(".gitignore"),
            sub_gitignore.as_bytes(),
        )
        .unwrap();
    let stock_ignored = |path: &str| {
        let parts: Vec<&str> = path.split('/').collect();
        (1..parts.len()).any(|n| {
            chain.matches_dir(RepoPath::from_internal_string(&parts[..n].join("/")).unwrap())
        }) || chain.matches_file(RepoPath::from_internal_string(path).unwrap())
    };
    let expected: BTreeSet<String> = paths
        .iter()
        .filter(|path| !stock_ignored(path))
        .map(|path| (*path).to_owned())
        .collect();
    assert!(
        expected.len() > 3 && expected.len() < paths.len() - 3,
        "the rules must split the paths: {expected:?}"
    );

    // What jjfsd does with the same rules.
    let m = mount_with(&excludes(&[("global", global), ("info/exclude", exclude)]));
    m.write(".gitignore", root_gitignore.as_bytes());
    m.mkdir("sub");
    m.write("sub/.gitignore", sub_gitignore.as_bytes());
    m.handler().snapshot().unwrap();
    for path in paths {
        let parts: Vec<&str> = path.split('/').collect();
        for n in 1..parts.len() {
            let dir = parts[..n].join("/");
            if m.try_ino(&dir).is_err() {
                m.mkdir(&dir);
            }
        }
        m.write(path, path.as_bytes());
    }
    let reported: BTreeSet<String> = snapshot_paths(&m)
        .into_iter()
        .filter(|path| !path.ends_with(".gitignore"))
        .collect();
    assert_eq!(reported, expected);
    for path in paths {
        assert_eq!(m.read(path), path.as_bytes(), "{path} is served either way");
    }
}

#[test]
fn excludes_that_stop_matching_promote_a_hidden_file_at_the_next_snapshot() {
    let m = mount_with(&rules("*.swp\n"));
    m.write("a.swp", b"swap bytes");
    m.mkdir("tmp");
    m.write("tmp/b.swp", b"nested");
    assert!(snapshot_paths(&m).is_empty(), "hidden so far");

    m.handler().apply_settings(&rules("*.bak\n")).unwrap();
    let outcome = m.handler().snapshot().unwrap();
    assert!(
        outcome
            .entries
            .contains(&entry::file("a.swp", m.env.cas.insert_file(b"swap bytes"))),
        "{:?}",
        outcome.entries
    );
    assert!(
        outcome
            .entries
            .contains(&entry::file("tmp/b.swp", m.env.cas.insert_file(b"nested"))),
        "{:?}",
        outcome.entries
    );
    assert_eq!(m.read("a.swp"), b"swap bytes");
    // The promoted entry is a normal dirty one from now on, with a real
    // generation: it is reported again until a checkout retires it.
    assert!(snapshot_paths(&m).contains(&"a.swp".to_owned()));
    // And the new rules apply to new files at once.
    m.write("c.bak", b"now hidden");
    m.write("d.swp", b"now visible");
    let paths = snapshot_paths(&m);
    assert!(!paths.contains(&"c.bak".to_owned()), "{paths:?}");
    assert!(paths.contains(&"d.swp".to_owned()), "{paths:?}");
}

#[test]
fn a_promoted_file_gets_a_real_generation_and_signals_nothing_is_lost() {
    let m = mount_with(&rules("*.swp\n"));
    m.write("a.swp", b"swap bytes");
    let before = m.env.overlay.current_generation();
    m.handler().apply_settings(&rules("")).unwrap();
    let outcome = m.handler().snapshot().unwrap();
    assert!(outcome.entries.iter().any(|e| e.repo_path == "a.swp"));
    assert!(
        outcome.snapshot_gen > before,
        "promotion took a generation below the snapshot's"
    );
    // The commit that snapshot became, and the checkout that retires what the
    // snapshot saw: the promoted file is retired like any dirty one.
    let cas = &m.env.cas;
    let root = {
        use write_support_dirs::file;
        let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
        let src = cas.insert_tree(vec![
            file("lib.rs", cas.insert_file(b"lib")),
            file("main.rs", cas.insert_file(b"main")),
            write_support_dirs::tree("deep", deep),
        ]);
        cas.insert_tree(vec![
            file("a.swp", cas.insert_file(b"swap bytes")),
            file("a.txt", cas.insert_file(b"alpha")),
            write_support_dirs::tree("src", src),
            write_support_dirs::symlink("link", cas.insert_symlink("a.txt")),
        ])
    };
    m.handler()
        .checkout(&root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.swp"), b"swap bytes");
    assert!(
        snapshot_paths(&m).is_empty(),
        "retired, nothing left to report"
    );
}

/// A dirty file that a snapshot already reported is tracked, as in stock jj's
/// working-copy commit: excludes that start matching it do not move it.
#[test]
fn excludes_that_start_matching_leave_a_reported_dirty_file_dirty() {
    let m = mount_with(&rules("*.bak\n"));
    m.write("early.swp", b"dirty before the rule");
    assert!(snapshot_paths(&m).contains(&"early.swp".to_owned()));
    m.handler().apply_settings(&rules("*.swp\n")).unwrap();
    m.write("late.swp", b"hidden after the rule");
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"early.swp".to_owned()), "{paths:?}");
    assert!(!paths.contains(&"late.swp".to_owned()), "{paths:?}");
    // Still dirty on the next snapshot: it never moved into the overlay.
    assert!(snapshot_paths(&m).contains(&"early.swp".to_owned()));
}

/// A dirty file no snapshot reported is untracked: excludes that start
/// matching it move it into the overlay, and it is never reported.
#[test]
fn excludes_that_start_matching_an_unreported_dirty_file_move_it_into_the_overlay() {
    let m = mount_with(&rules("*.bak\n"));
    m.write("early.swp", b"dirty before the rule");
    m.handler().apply_settings(&rules("*.swp\n")).unwrap();
    assert!(snapshot_paths(&m).is_empty());
    assert_eq!(m.read("early.swp"), b"dirty before the rule");
    assert!(snapshot_paths(&m).is_empty(), "and it stays hidden");
}

#[test]
fn equal_excludes_cause_no_re_evaluation() {
    let m = mount_with(&excludes(&[("global", "*.swp\n"), ("info", "*.bak\n")]));
    m.write("a.swp", b"swap");
    m.handler().snapshot().unwrap();
    assert!(!m.env.overlay.classifier().reclassify_pending());

    // The same bytes, from other origins, in the same order: no change.
    m.handler()
        .apply_settings(&excludes(&[("other", "*.swp\n"), ("paths", "*.bak\n")]))
        .unwrap();
    assert!(
        !m.env.overlay.classifier().reclassify_pending(),
        "equal bytes registered an invalidation"
    );
    assert!(snapshot_paths(&m).is_empty());

    // Different bytes do.
    m.handler()
        .apply_settings(&rules("*.swp\n*.bak\n"))
        .unwrap();
    assert!(m.env.overlay.classifier().reclassify_pending());
}

#[test]
fn the_same_text_split_into_other_files_is_a_change() {
    let m = mount_with(&excludes(&[("a", "*.swp\n*.bak\n")]));
    m.handler().snapshot().unwrap();
    m.handler()
        .apply_settings(&excludes(&[("a", "*.swp\n"), ("b", "*.bak\n")]))
        .unwrap();
    assert!(
        m.env.overlay.classifier().reclassify_pending(),
        "the file boundary decides which negation applies where"
    );
}

#[test]
fn before_any_settings_there_are_no_base_rules() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new_unset(cas, root);
    m.write("a.swp", b"swap");
    assert_eq!(snapshot_paths(&m), ["a.swp"]);
}

#[test]
fn before_any_settings_nothing_is_promoted() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new_unset(cas, root);
    m.write(".gitignore", b"*.log\n");
    m.handler().snapshot().unwrap();
    m.write("a.log", b"hidden by the .gitignore");
    assert_eq!(snapshot_paths(&m), [".gitignore"]);
    // The rule goes, but the excludes are unknown: not ignored is a doubt.
    m.write(".gitignore", b"");
    assert!(!snapshot_paths(&m).contains(&"a.log".to_owned()));
    // The first settings settle it.
    m.handler().apply_settings(&rules("")).unwrap();
    assert!(snapshot_paths(&m).contains(&"a.log".to_owned()));
}

#[test]
fn excludes_that_jj_lib_cannot_parse_promote_nothing_and_hide_nothing_new() {
    let m = mount_with(&rules("*.swp\n"));
    m.write("a.swp", b"swap");
    assert!(snapshot_paths(&m).is_empty());

    // Excludes that jj-lib cannot read (it only fails on an I/O error, which
    // a buffer never has, so the failure is handed in): in doubt, a hidden
    // file stays hidden...
    m.env.overlay.classifier().apply_base(
        vec![b"unreadable".to_vec()],
        Err(jj_lib::gitignore::GitIgnoreError::ReadFile {
            path: "excludes".into(),
            source: std::io::Error::other("unreadable"),
        }),
    );
    assert!(snapshot_paths(&m).is_empty(), "promoted on a guess");
    assert_eq!(m.read("a.swp"), b"swap");
    // ...and a new file is dirty, so it is uploaded rather than hidden.
    m.write("b.swp", b"new");
    assert_eq!(snapshot_paths(&m), ["b.swp"]);
    // Good rules later settle it.
    m.handler().apply_settings(&rules("*.bak\n")).unwrap();
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"a.swp".to_owned()), "{paths:?}");
}

#[test]
fn across_a_restart_the_entries_follow_the_settings_of_the_new_attach() {
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    m.handler().apply_settings(&rules("*.swp\n")).unwrap();
    m.write("a.swp", b"swap bytes");
    m.mkdir("tmp");
    m.write("tmp/b.swp", b"nested");
    assert!(snapshot_paths(&m).is_empty());

    // The new attach brings other excludes.
    let m = m.restart(root.clone());
    m.handler().apply_settings(&rules("*.bak\n")).unwrap();
    let paths = snapshot_paths(&m);
    assert!(paths.contains(&"a.swp".to_owned()), "{paths:?}");
    assert!(paths.contains(&"tmp/b.swp".to_owned()), "{paths:?}");
    assert_eq!(m.read("a.swp"), b"swap bytes");

    // And the same excludes keep them hidden.
    let (cas, root) = write_support_dirs::fixture();
    let m = Mount::new(cas, root.clone());
    m.handler().apply_settings(&rules("*.swp\n")).unwrap();
    m.write("a.swp", b"swap bytes");
    let m = m.restart(root);
    m.handler().apply_settings(&rules("*.swp\n")).unwrap();
    assert!(snapshot_paths(&m).is_empty());
    assert_eq!(m.read("a.swp"), b"swap bytes");
}

/// A classifier with a root `.gitignore` that has to be fetched (so that
/// classifying calls the reader, the seam the next test uses).
fn classifier_with_remote_gitignore() -> Classifier {
    use core_vfs_reimpl::types::INodeNo;
    let classifier = Classifier::new();
    let file = INodeNo::new(7);
    classifier.set_dir_gitignore(INodeNo::ROOT, Some(file));
    classifier.cell_for(file).set(RuleBytes::Clean {
        file_id: jjfsd::cas::FileId::new(b"gitignore".to_vec()),
        origin_path: ".gitignore".to_owned(),
    });
    classifier
}

#[test]
fn a_create_that_races_a_change_of_the_excludes_is_not_hidden() {
    use core_vfs_reimpl::types::INodeNo;
    let classifier = classifier_with_remote_gitignore();
    classifier.apply_excludes(&rules("*.swp\n").excludes);
    // The new excludes arrive while the create reads the `.gitignore`: the
    // answer would rest on rules that no longer hold.
    let verdict = classifier.verdict(INodeNo::ROOT, "a.swp", false, &|_, _| {
        classifier.apply_excludes(&rules("").excludes);
        Some(Vec::new())
    });
    assert_ne!(verdict, Verdict::Ignored);
}
