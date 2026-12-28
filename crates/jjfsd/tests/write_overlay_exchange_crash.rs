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

//! jjfsd dying at any moment of an exchange (`RENAME_EXCHANGE`) of ignored
//! entries: after the next start both entries are where they were, or both
//! are exchanged, each with its content or target, mode and hard links, and
//! nothing is moved to `lost-*`. Where no path an entry is known to be ignored
//! at is free, it is in `lost-*`, never at a path a snapshot would see. "Any
//! moment" is the index cut at every byte the exchange appended, and a
//! `SIGKILL` of a real process between two appends.
//!
//! An index of the jjfsd before does not say where a set-aside entry was: it
//! goes to `lost-*`, never to a guessed path.

mod write_support;
mod write_support_control;
mod write_support_crash;
mod write_support_dirs;

use std::io::BufRead as _;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::sync::PoisonError;
use std::time::Duration;

use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::RenameFlags;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use write_support::owner;
use write_support_crash::Node;
use write_support_crash::SPAWNING;
use write_support_crash::chmod;
use write_support_crash::copy;
use write_support_crash::lost;
use write_support_crash::no_spawn;
use write_support_crash::node;
use write_support_dirs::Mount;

const RULES: &str = "*.o\nout*/\n";

fn fixture() -> (std::sync::Arc<FakeCas>, TreeId) {
    write_support_dirs::fixture_with_rules(RULES)
}

/// Two entries to exchange, and how to make them.
struct Case {
    name: &'static str,
    make: fn(&Mount),
    /// The paths exchanged.
    exchange: (&'static str, &'static str),
    /// The paths whose state must be all old or all new after a restart.
    watched: &'static [&'static str],
    /// Where each watched path's content is after the exchange.
    swapped: &'static [&'static str],
    /// Whether some cut leaves an entry that nothing says is ignored at the
    /// only free path: one of a different kind than the entry that took its
    /// place, or one in a directory that is not itself ignored.
    may_be_lost: bool,
}

const CASES: &[Case] = &[
    Case {
        name: "files",
        make: |m| {
            m.write("a.o", b"A");
            chmod(m, "a.o", 0o755);
            m.write("b.o", b"B");
            chmod(m, "b.o", 0o600);
        },
        exchange: ("a.o", "b.o"),
        watched: &["a.o", "b.o"],
        swapped: &["b.o", "a.o"],
        may_be_lost: false,
    },
    Case {
        name: "symlink first",
        make: |m| {
            m.symlink("a.o", "precious-target");
            m.write("b.o", b"B");
        },
        exchange: ("a.o", "b.o"),
        watched: &["a.o", "b.o"],
        swapped: &["b.o", "a.o"],
        may_be_lost: false,
    },
    Case {
        name: "symlink second",
        make: |m| {
            m.write("a.o", b"A");
            m.symlink("b.o", "precious-target");
        },
        exchange: ("a.o", "b.o"),
        watched: &["a.o", "b.o"],
        swapped: &["b.o", "a.o"],
        may_be_lost: false,
    },
    // Names that both kinds are ignored at.
    Case {
        name: "directory and file",
        make: |m| {
            make_dir(m, "d.o", "one");
            m.write("b.o", b"B");
        },
        exchange: ("d.o", "b.o"),
        watched: &["d.o", "b.o"],
        swapped: &["b.o", "d.o"],
        may_be_lost: true,
    },
    Case {
        name: "two directories",
        make: |m| {
            make_dir(m, "out1", "one");
            make_dir(m, "out2", "two");
            chmod(m, "out2", 0o700);
        },
        exchange: ("out1", "out2"),
        watched: &["out1", "out2"],
        swapped: &["out2", "out1"],
        may_be_lost: false,
    },
    Case {
        name: "hard link",
        make: |m| {
            m.write("a.o", b"A");
            m.link("a.o", "h.o").unwrap();
            m.write("b.o", b"B");
        },
        exchange: ("a.o", "b.o"),
        watched: &["a.o", "b.o", "h.o"],
        swapped: &["b.o", "a.o", "h.o"],
        may_be_lost: false,
    },
    // Tracked and new directories that hold ignored files: their records move.
    Case {
        name: "directories holding ignored files",
        make: |m| {
            m.write("src/x.o", b"X");
            m.mkdir("d2");
            m.write("d2/y.o", b"Y");
        },
        exchange: ("src", "d2"),
        watched: &["src/x.o", "src/y.o", "d2/x.o", "d2/y.o"],
        swapped: &["d2/x.o", "d2/y.o", "src/x.o", "src/y.o"],
        may_be_lost: true,
    },
];

fn make_dir(m: &Mount, dir: &str, content: &str) {
    m.mkdir(dir);
    m.write(&format!("{dir}/f.o"), content.as_bytes());
    m.symlink(&format!("{dir}/s.o"), &format!("target-{content}"));
}

fn state(m: &Mount, case: &Case) -> Vec<Node> {
    case.watched.iter().map(|path| node(m, path)).collect()
}

/// `old` with the content of each path moved as the exchange moves it.
fn exchanged(case: &Case, old: &[Node]) -> Vec<Node> {
    case.swapped
        .iter()
        .map(|from| {
            let at = case.watched.iter().position(|path| path == from).unwrap();
            old[at].clone()
        })
        .collect()
}

fn exchange(m: &Mount, (a, b): (&str, &str)) -> core_vfs_reimpl::error::VfsResult<()> {
    m.fs.rename(
        owner(),
        INodeNo::ROOT,
        a.as_ref(),
        INodeNo::ROOT,
        b.as_ref(),
        RenameFlags::EXCHANGE,
    )
}

/// A start on a copy of `state_dir` whose index is `index`, then one more:
/// both show the entries all old or all exchanged, with nothing set aside.
/// With `older`, the index is in the older form, and a set-aside entry is in
/// `lost-*` instead.
fn check_start(
    (cas, root): (&std::sync::Arc<FakeCas>, &TreeId),
    state_dir: &Path,
    index: &[u8],
    case: &Case,
    old: &[Node],
    older: bool,
    at: &str,
) {
    let dir = tempfile::tempdir().unwrap();
    copy(state_dir, dir.path());
    std::fs::write(dir.path().join("overlay/index"), index).unwrap();
    let m = Mount::over(cas.clone(), root.clone(), dir);
    let first = state(&m, case);
    let new = exchanged(case, old);
    let shown = String::from_utf8_lossy(index).replace('\0', "\\0");
    let in_lost = kept(m.env.state_dir.path());
    let may_be_lost = older || case.may_be_lost;
    if older {
        // No path is guessed: what shows is where one of the two states has
        // it.
        // (Contents only: a name left of a hard-linked file counts one link
        // less.)
        let held = |node: &Node| {
            let mut held = Vec::new();
            leaves(node, &mut held);
            held
        };
        for ((shown_at, old), new) in first.iter().zip(old).zip(&new) {
            assert!(
                *shown_at == Node::Missing
                    || held(shown_at) == held(old)
                    || held(shown_at) == held(new),
                "{}, {at}: {first:?}\nindex:\n{shown}",
                case.name
            );
        }
    }
    if in_lost.is_empty() || !may_be_lost {
        assert!(
            first == old || first == new,
            "{}, {at}: {first:?}\nindex:\n{shown}",
            case.name
        );
        assert!(
            in_lost.is_empty(),
            "{}, {at}: {in_lost:?}\n{shown}",
            case.name
        );
    } else {
        // Each file and symlink is at a path the exchange gives it, or in
        // `lost-*`.
        let mut found = Vec::new();
        first.iter().for_each(|node| leaves(node, &mut found));
        found.extend(in_lost.iter().filter_map(|kept| match kept {
            Kept::File(content, _) => Some(content.clone()),
            Kept::Link(target) => Some(target.clone().into_encoded_bytes()),
            Kept::Dir(_) => None,
        }));
        let mut expected = Vec::new();
        old.iter().for_each(|node| leaves(node, &mut expected));
        found.sort();
        expected.sort();
        assert_eq!(found, expected, "{}, {at}\nindex:\n{shown}", case.name);
    }
    let m = m.restart(root.clone());
    assert_eq!(
        state(&m, case),
        first,
        "{}, {at}: a second start",
        case.name
    );
    assert_eq!(
        kept(m.env.state_dir.path()),
        in_lost,
        "{}, {at}: a second start",
        case.name
    );
}

/// The content of every file and the target of every symlink in `node`.
fn leaves(node: &Node, found: &mut Vec<Vec<u8>>) {
    match node {
        Node::Missing => {}
        Node::File { content, .. } => found.push(content.clone()),
        Node::Link(target) => found.push(target.clone().into_encoded_bytes()),
        Node::Dir { entries, .. } => entries.values().for_each(|node| leaves(node, found)),
    }
}

/// `index` as the jjfsd before wrote it: a set-aside path was `/aside-<inode>`
/// alone.
fn older_form(index: &[u8]) -> Vec<u8> {
    let text = String::from_utf8(index.to_vec()).unwrap();
    let older: Vec<String> = text
        .split_inclusive('\n')
        .map(|line| {
            line.split('\t')
                .map(|field| match field.split_once('\0') {
                    Some((aside, rest)) => {
                        let tail = &field[field.trim_end_matches('\n').len()..];
                        // Past the two paths the set-aside path holds.
                        let below = rest.splitn(3, '\0').nth(2).unwrap_or_default();
                        format!("{aside}{}{tail}", below.trim_end_matches('\n'))
                    }
                    None => field.to_owned(),
                })
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect();
    older.concat().into_bytes()
}

/// Runs `case`'s exchange with `before` applied to the mount, and checks a
/// start with the index cut at every byte the call appended, as written and as
/// the jjfsd before wrote it.
fn cut_everywhere(case: &Case, label: &str, before: impl FnOnce(&Mount)) {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas.clone(), root.clone());
    (case.make)(&m);
    let old = state(&m, case);
    let index = m.env.state_dir.path().join("overlay/index");
    let start = std::fs::read(&index).unwrap();
    before(&m);
    let _ = exchange(&m, case.exchange);
    jjfsd::backends::jj_directory::fail_nth_add_child(-1);
    let end = std::fs::read(&index).unwrap();
    assert!(end.starts_with(&start), "{}: only appends", case.name);
    let older = older_form(&end);
    assert!(!older.contains(&0));
    for (form, index, is_older) in [("as written", &end, false), ("older form", &older, true)] {
        for cut in start.len()..=index.len() {
            let at = format!(
                "{label}, {form}, cut at byte {} of {}",
                cut - start.len(),
                index.len() - start.len()
            );
            let state_dir = m.env.state_dir.path();
            let index = &index[..cut];
            check_start((&cas, &root), state_dir, index, case, &old, is_older, &at);
        }
    }
}

/// A rename that is no exchange writes one line, which a crash leaves whole or
/// not at all.
#[test]
fn a_cut_rename_leaves_the_entry_at_one_name() {
    type Move = (&'static str, fn(&Mount), (&'static str, &'static str));
    let moves: [Move; 3] = [
        ("file", |m| m.write("a.o", b"A"), ("a.o", "c.o")),
        (
            "directory",
            |m| make_dir(m, "out1", "one"),
            ("out1", "out2"),
        ),
        (
            "directory holding ignored files",
            |m| m.write("src/x.o", b"X"),
            ("src", "d3"),
        ),
    ];
    for (name, make, (from, to)) in moves {
        let _locks = no_spawn();
        let (cas, root) = fixture();
        let m = Mount::new(cas.clone(), root.clone());
        make(&m);
        let watch = |m: &Mount, at: &str| match from {
            // The tree's directory is back at its own name after any start;
            // the ignored file in it is what moves.
            "src" => node(m, &format!("{at}/x.o")),
            _ => node(m, at),
        };
        let old = watch(&m, from);
        let index = m.env.state_dir.path().join("overlay/index");
        let start = std::fs::read(&index).unwrap().len();
        m.fs.rename(
            owner(),
            INodeNo::ROOT,
            from.as_ref(),
            INodeNo::ROOT,
            to.as_ref(),
            RenameFlags::new(0),
        )
        .unwrap();
        let end = std::fs::read(&index).unwrap();
        for cut in start..=end.len() {
            let dir = tempfile::tempdir().unwrap();
            copy(m.env.state_dir.path(), dir.path());
            std::fs::write(dir.path().join("overlay/index"), &end[..cut]).unwrap();
            let after = Mount::over(cas.clone(), root.clone(), dir);
            let mut at = vec![watch(&after, from), watch(&after, to)];
            at.retain(|node| *node != Node::Missing);
            assert_eq!(
                at,
                std::slice::from_ref(&old),
                "{name}, cut at byte {}",
                cut - start
            );
            assert!(lost(after.env.state_dir.path()).is_empty(), "{name}");
        }
    }
}

fn every_cut(name: &str) {
    let case = CASES.iter().find(|case| case.name == name).unwrap();
    cut_everywhere(case, "made", |_| {});
}

/// A refused exchange takes its lines back with further ones.
fn every_cut_of_a_refused_exchange(name: &str) {
    let case = CASES.iter().find(|case| case.name == name).unwrap();
    for nth in 0..2 {
        cut_everywhere(case, &format!("add_child {nth} fails"), |_| {
            jjfsd::backends::jj_directory::fail_nth_add_child(nth);
        });
    }
}

#[test]
fn a_cut_exchange_of_files() {
    every_cut("files");
}

#[test]
fn a_cut_exchange_of_a_symlink_set_aside() {
    every_cut("symlink first");
}

#[test]
fn a_cut_exchange_with_a_symlink() {
    every_cut("symlink second");
}

#[test]
fn a_cut_exchange_of_a_directory_and_a_file() {
    every_cut("directory and file");
}

#[test]
fn a_cut_exchange_of_two_directories() {
    every_cut("two directories");
}

#[test]
fn a_cut_exchange_of_a_hard_linked_file() {
    every_cut("hard link");
}

#[test]
fn a_cut_exchange_of_directories_holding_ignored_files() {
    every_cut("directories holding ignored files");
}

#[test]
fn a_cut_rollback_of_files() {
    every_cut_of_a_refused_exchange("files");
}

#[test]
fn a_cut_rollback_with_a_symlink() {
    every_cut_of_a_refused_exchange("symlink first");
}

#[test]
fn a_cut_rollback_of_two_directories() {
    every_cut_of_a_refused_exchange("two directories");
}

#[test]
fn a_cut_rollback_of_directories_holding_ignored_files() {
    every_cut_of_a_refused_exchange("directories holding ignored files");
}

/// `out*/` ignores directories only, so the file that gets the directory's
/// name becomes a visible file, whose bytes, as of any visible file written
/// and not yet in a snapshot, no start brings back. The directory stays
/// ignored, and is at one of the two names whatever the cut.
#[test]
fn a_cut_exchange_in_which_the_file_leaves_keeps_the_directory() {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas.clone(), root.clone());
    make_dir(&m, "out1", "one");
    m.write("b.o", b"B");
    let old = node(&m, "out1");
    let index = m.env.state_dir.path().join("overlay/index");
    let start = std::fs::read(&index).unwrap().len();
    exchange(&m, ("out1", "b.o")).unwrap();
    let end = std::fs::read(&index).unwrap();
    for cut in start..=end.len() {
        let dir = tempfile::tempdir().unwrap();
        copy(m.env.state_dir.path(), dir.path());
        std::fs::write(dir.path().join("overlay/index"), &end[..cut]).unwrap();
        let after = Mount::over(cas.clone(), root.clone(), dir);
        let at = [node(&after, "out1"), node(&after, "b.o")];
        assert!(at.contains(&old), "cut at byte {}: {at:?}", cut - start);
    }
}

/// A start that recovers on a full disk cannot store what it recovered. The
/// lines on disk then still say set aside, so no further line may be added
/// to them: it would not apply to what the start shows.
#[test]
fn a_recovery_on_a_full_disk_holds_at_the_next_start() {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas.clone(), root.clone());
    m.symlink("a.o", "precious-target");
    m.write("b.o", b"B");
    exchange(&m, ("a.o", "b.o")).unwrap();
    let index = m.env.state_dir.path().join("overlay/index");
    let text = std::fs::read_to_string(&index).unwrap();
    let at = text.find("mv\ta.o\t/aside-").unwrap();
    let end = at + text[at..].find('\n').unwrap() + 1;
    let dir = tempfile::tempdir().unwrap();
    copy(m.env.state_dir.path(), dir.path());
    std::fs::write(dir.path().join("overlay/index"), &text[..end]).unwrap();
    jjfsd::overlay_index::fill_disk_for_rewrites(true);
    let m = Mount::over(cas, root.clone(), dir);
    let link = node(&m, "a.o");
    assert_eq!(link, Node::Link("precious-target".into()));
    // The user moves the recovered link while the disk is still full.
    let top = INodeNo::ROOT;
    let _ = m.fs.rename(
        owner(),
        top,
        "a.o".as_ref(),
        top,
        "c.o".as_ref(),
        RenameFlags::new(0),
    );
    let shown = [node(&m, "a.o"), node(&m, "c.o")];
    jjfsd::overlay_index::fill_disk_for_rewrites(false);
    let m = m.restart(root);
    assert_eq!([node(&m, "a.o"), node(&m, "c.o")], shown);
}

/// What the run's `lost-*` directories hold: the content and mode of each
/// file, and the target of each symlink.
fn kept(state_dir: &Path) -> Vec<Kept> {
    let mut kept: Vec<Kept> = lost(state_dir)
        .iter()
        .flat_map(|dir| std::fs::read_dir(state_dir.join(dir).join("overlay")).unwrap())
        .map(|entry| {
            let path = entry.unwrap().path();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            let bits = std::os::unix::fs::PermissionsExt::mode(&meta.permissions());
            let mode = u16::try_from(bits & 0o7777).unwrap();
            if meta.is_symlink() {
                Kept::Link(std::fs::read_link(&path).unwrap().into_os_string())
            } else if meta.is_dir() {
                Kept::Dir(mode)
            } else {
                Kept::File(std::fs::read(&path).unwrap(), mode)
            }
        })
        .collect();
    kept.sort();
    kept
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Clone)]
enum Kept {
    File(Vec<u8>, u16),
    Link(std::ffi::OsString),
    Dir(u16),
}

/// The names at the top of the mount that are not the tree's.
fn made_names(m: &Mount) -> Vec<String> {
    let mut names: Vec<String> = m
        .list("")
        .into_iter()
        .filter(|name| ![".", "..", ".gitignore", "a.txt", "src", "link"].contains(&name.as_str()))
        .collect();
    names.sort();
    names
}

/// The paths the next snapshot reports.
fn snapshot_paths(m: &Mount) -> Vec<String> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.repo_path)
        .collect()
}

/// A start on the index of a mount that `make` filled, after `edit`: the
/// entries of `shown` are at the top, `expected` is in `lost-*`, the next
/// snapshot reports nothing, and one more start changes none of it.
fn check_set_aside_in_lost(
    make: impl FnOnce(&Mount),
    edit: impl FnOnce(&str) -> String,
    shown: &[(&str, &str)],
    expected: &[Kept],
) {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas.clone(), root.clone());
    make(&m);
    let index = std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    copy(m.env.state_dir.path(), dir.path());
    std::fs::write(dir.path().join("overlay/index"), edit(&index)).unwrap();
    let mut m = Mount::over(cas, root.clone(), dir);
    for start in 0..2 {
        let names: Vec<&str> = shown.iter().map(|(name, _)| *name).collect();
        assert_eq!(made_names(&m), names, "start {start}");
        for (name, content) in shown {
            assert_eq!(m.read(name), content.as_bytes(), "start {start}: {name}");
        }
        assert_eq!(kept(m.env.state_dir.path()), expected, "start {start}");
        assert_eq!(snapshot_paths(&m), Vec::<String>::new(), "start {start}");
        m = m.restart(root.clone());
    }
}

/// The lines that set `a.o` aside and give both of its paths, `a.o` and
/// `b.o`, to others.
fn both_paths_taken(index: &str) -> String {
    let aside = jjfsd::overlay_index::aside_path(99, "a.o", Some("b.o"));
    format!("{index}mv\ta.o\t{aside}\nmv\tb.o\ta.o\nmv\tc.o\tb.o\n")
}

fn make_two_more(m: &Mount) {
    m.write("b.o", b"B");
    m.write("c.o", b"C");
}

#[test]
fn a_set_aside_file_with_both_paths_taken_is_kept_in_lost() {
    check_set_aside_in_lost(
        |m| {
            m.write("a.o", b"SECRET");
            chmod(m, "a.o", 0o600);
            make_two_more(m);
        },
        both_paths_taken,
        &[("a.o", "B"), ("b.o", "C")],
        &[Kept::File(b"SECRET".to_vec(), 0o600)],
    );
}

#[test]
fn a_set_aside_symlink_with_both_paths_taken_is_kept_in_lost() {
    check_set_aside_in_lost(
        |m| {
            m.symlink("a.o", "precious-target");
            make_two_more(m);
        },
        both_paths_taken,
        &[("a.o", "B"), ("b.o", "C")],
        &[Kept::Link("precious-target".into())],
    );
}

/// An index rewritten in the middle of a rename by the jjfsd before: nothing
/// says where the entry was.
#[test]
fn a_set_aside_entry_of_unknown_path_is_kept_in_lost() {
    check_set_aside_in_lost(
        |m| {
            m.write("a.o", b"SECRET");
            chmod(m, "a.o", 0o640);
            m.symlink("b.o", "precious-target");
            make_dir(m, "out1", "one");
            chmod(m, "out1", 0o700);
        },
        |index| {
            index
                .replace("\ta.o\t", "\t/aside-97\t")
                .replace("\tb.o\t", "\t/aside-98\t")
                .replace("\tout1\t", "\t/aside-99\t")
                .replace("\tout1/", "\t/aside-99/")
        },
        &[],
        // In the order of `Kept`: the two files (one of them the
        // directory's), the two symlinks, and the directory.
        &[
            Kept::File(b"SECRET".to_vec(), 0o640),
            Kept::File(b"one".to_vec(), 0o644),
            Kept::Link("precious-target".into()),
            Kept::Link("target-one".into()),
            Kept::Dir(0o700),
        ],
    );
}

/// `out*/` ignores directories only: the path the directory came from is not
/// one the file that took its place in an exchange is ignored at, so a start
/// must not put the file there.
#[test]
fn a_set_aside_file_never_gets_a_path_that_is_not_ignored() {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas.clone(), root.clone());
    m.write("a.o", b"SECRET");
    make_dir(&m, "out1", "one");
    let index = m.env.state_dir.path().join("overlay/index");
    let start = std::fs::read(&index).unwrap().len();
    exchange(&m, ("a.o", "out1")).unwrap();
    let end = std::fs::read(&index).unwrap();
    let older = older_form(&end);
    let mut set_aside_cuts = 0;
    for (form, index) in [("as written", &end), ("older form", &older)] {
        for cut in start..=index.len() {
            let dir = tempfile::tempdir().unwrap();
            copy(m.env.state_dir.path(), dir.path());
            std::fs::write(dir.path().join("overlay/index"), &index[..cut]).unwrap();
            // Whether the index, cut here, holds the file as set aside.
            let entries = jjfsd::overlay_index::load(&dir.path().join("overlay/index")).unwrap();
            let set_aside = entries.iter().any(|(path, entry)| {
                path.starts_with("/aside-")
                    && matches!(entry.kind, jjfsd::overlay_index::PersistKind::File { .. })
                    && !path.contains("f.o")
            });
            if !set_aside {
                continue;
            }
            set_aside_cuts += 1;
            let at = format!("{form}, cut at byte {}", cut - start);
            let after = Mount::over(cas.clone(), root.clone(), dir);
            let here = node(&after, "a.o");
            let in_lost = kept(after.env.state_dir.path())
                .iter()
                .any(|kept| matches!(kept, Kept::File(content, _) if content == b"SECRET"));
            assert!(
                matches!(&here, Node::File { content, .. } if content == b"SECRET") || in_lost,
                "{at}: {here:?}"
            );
            let there = node(&after, "out1");
            assert!(!matches!(there, Node::File { .. }), "{at}: {there:?}");
            let reported = snapshot_paths(&after);
            assert!(reported.is_empty(), "{at}: {reported:?}");
        }
    }
    assert!(set_aside_cuts > 0);
}

/// What cannot be moved to `lost-*` stays in the index, for a later start.
#[test]
fn a_set_aside_entry_stays_recorded_while_lost_cannot_be_made() {
    let _locks = no_spawn();
    let (cas, root) = fixture();
    let m = Mount::new(cas.clone(), root.clone());
    m.symlink("a.o", "precious-target");
    make_two_more(&m);
    let index = std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    copy(m.env.state_dir.path(), dir.path());
    std::fs::write(dir.path().join("overlay/index"), both_paths_taken(&index)).unwrap();
    jjfsd::overlay::fail_lost_dirs(true);
    let m = Mount::over(cas, root.clone(), dir);
    assert_eq!(made_names(&m), ["a.o", "b.o"]);
    let m = m.restart(root.clone());
    jjfsd::overlay::fail_lost_dirs(false);
    let m = m.restart(root);
    assert_eq!(
        kept(m.env.state_dir.path()),
        [Kept::Link("precious-target".into())]
    );
}

/// The environment variables that make [`killed_child`] do its work.
const CHILD_DIR: &str = "JJFSD_TEST_EXCHANGE_CHILD_DIR";
const CHILD_APPENDS: &str = "JJFSD_TEST_EXCHANGE_CHILD_APPENDS";

/// Not a test of its own: the process that `a_sigkill_between_appends` kills.
/// It makes the files, starts an exchange, and stops after some appends.
#[test]
fn killed_child() {
    let (Ok(parent), Ok(appends)) = (std::env::var(CHILD_DIR), std::env::var(CHILD_APPENDS)) else {
        return;
    };
    let (cas, root) = fixture();
    let dir = tempfile::tempdir_in(parent).unwrap();
    let m = Mount::over(cas, root, dir);
    let case = &CASES[1];
    (case.make)(&m);
    let state_dir = m.env.state_dir.path().to_owned();
    m.env.overlay.after_index_appends(
        appends.parse().unwrap(),
        Box::new(move || {
            println!("stopped {}", state_dir.display());
            // The parent kills this process here; the bound is for a parent
            // that died first.
            std::thread::sleep(Duration::from_secs(60));
            std::process::exit(3);
        }),
    );
    exchange(&m, case.exchange).unwrap();
}

/// A real jjfsd process killed with `SIGKILL` after each append of an
/// exchange (the two room checks, then the two line groups).
#[test]
fn a_sigkill_between_appends() {
    let case = &CASES[1];
    let (cas, root) = fixture();
    let old = {
        let _locks = no_spawn();
        let m = Mount::new(cas.clone(), root.clone());
        (case.make)(&m);
        state(&m, case)
    };
    for appends in 1..=4 {
        let parent = tempfile::tempdir().unwrap();
        let spawning = SPAWNING.write().unwrap_or_else(PoisonError::into_inner);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "killed_child", "--nocapture"])
            .env(CHILD_DIR, parent.path())
            .env(CHILD_APPENDS, appends.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        drop(spawning);
        let stdout = child.stdout.take().unwrap();
        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Some((_, path)) = line.split_once("stopped ") {
                    let _ = sender.send(path.to_owned());
                }
            }
        });
        let stopped = receiver.recv_timeout(Duration::from_secs(30));
        child.kill().unwrap();
        let status = child.wait().unwrap();
        reader.join().unwrap();
        let state_dir = std::path::PathBuf::from(stopped.expect("the child stopped"));
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGKILL)
        );
        let index = std::fs::read(state_dir.join("overlay/index")).unwrap();
        let at = format!("killed after append {appends}");
        let _locks = no_spawn();
        check_start((&cas, &root), &state_dir, &index, case, &old, false, &at);
    }
}
