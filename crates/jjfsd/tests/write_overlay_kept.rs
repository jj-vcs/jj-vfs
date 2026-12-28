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

//! Records a start could not place, which later starts find again, and exchange
//! partners whose paths the tree or a snapshot has.
#![cfg(feature = "test-hooks")]

mod write_support;
mod write_support_control;
mod write_support_crash;
mod write_support_dirs;

use std::os::unix::fs::PermissionsExt as _;

use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::RenameFlags;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use jjfsd::overlay_index::aside_path;
use write_support_crash::copy;
use write_support_crash::node;
use write_support_dirs::Mount;
use write_support_dirs::file;

fn index(m: &Mount) -> String {
    std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap()
}
fn reported(m: &Mount) -> Vec<String> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|e| e.repo_path)
        .collect()
}
fn lost(m: &Mount) -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_symlink() {
                out.push(format!(
                    "{} -> {}",
                    path.display(),
                    std::fs::read_link(&path).unwrap().display()
                ));
            } else if path.is_dir() {
                out.push(format!("{}/", path.display()));
                walk(&path, out);
            } else {
                out.push(format!(
                    "{}: {}",
                    path.display(),
                    String::from_utf8_lossy(&std::fs::read(&path).unwrap())
                ));
            }
        }
    }
    let mut out = Vec::new();
    for name in write_support_crash::lost(m.env.state_dir.path()) {
        walk(&m.env.state_dir.path().join(name), &mut out);
    }
    out
}
fn exchange(m: &Mount, a: &str, b: &str) {
    let top = INodeNo::ROOT;
    m.fs.rename(
        write_support::owner(),
        top,
        a.as_ref(),
        top,
        b.as_ref(),
        RenameFlags::EXCHANGE,
    )
    .unwrap();
}
fn over(m: &Mount, text: &str, root: &TreeId) -> Mount {
    let dir = tempfile::tempdir().unwrap();
    copy(m.env.state_dir.path(), dir.path());
    std::fs::write(dir.path().join("overlay/index"), text).unwrap();
    Mount::over(m.env.cas.clone(), root.clone(), dir)
}
/// `a.o` (made by `make`) set aside under inode `inode`, both paths taken, on
/// a start that cannot make a `lost-` directory.
fn stuck(rules: &str, inode: u64, make: fn(&Mount)) -> (Mount, TreeId) {
    let (cas, root) = write_support_dirs::fixture_with_rules(rules);
    let m = Mount::new(cas, root.clone());
    make(&m);
    m.write("b.o", b"B");
    m.write("c.o", b"C");
    let aside = aside_path(inode, "a.o", Some("b.o"));
    let text = format!(
        "{}mv\ta.o\t{aside}\nmv\tb.o\ta.o\nmv\tc.o\tb.o\n",
        index(&m)
    );
    jjfsd::overlay::fail_lost_dirs(true);
    let m = over(&m, &text, &root);
    jjfsd::overlay::fail_lost_dirs(false);
    assert!(index(&m).contains("/aside-"), "{:?}", index(&m));
    (m, root)
}

/// The kept record comes back over a file committed at its path since.
#[test]
fn a_kept_record_does_not_come_back_over_a_committed_file() {
    let (m, _) = stuck("*.o\n", 99, |m| m.write("a.o", b"SECRET"));
    m.unlink("a.o");
    let cas = m.env.cas.clone();
    let committed = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        file("a.o", cas.insert_file(b"COMMITTED")),
    ]);
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    m.handler().checkout(&committed, Some(generation)).unwrap();
    assert_eq!(m.read("a.o"), b"COMMITTED");
    let m = m.restart(committed);
    let shown = String::from_utf8_lossy(&m.read("a.o")).into_owned();
    let reported = reported(&m);
    assert!(
        shown == "COMMITTED" && reported.is_empty(),
        "shows {shown:?}, reported {reported:?}, lost {:?}",
        lost(&m)
    );
}
/// The rules stop ignoring the partner's path before the next start.
#[test]
fn a_kept_record_does_not_go_to_a_path_no_longer_ignored() {
    let (m, _) = stuck("*.o\n", 99, |m| m.write("a.o", b"SECRET"));
    m.unlink("b.o");
    let cas = m.env.cas.clone();
    let committed = cas.insert_tree(vec![file(".gitignore", cas.insert_file(b"a.o\n"))]);
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    m.handler().checkout(&committed, Some(generation)).unwrap();
    let m = m.restart(committed);
    let reported = reported(&m);
    assert!(
        reported.is_empty(),
        "b.o {:?}, reported {reported:?}",
        node(&m, "b.o")
    );
}
/// A new exchange of an entry with the same inode number and paths.
#[test]
fn a_new_exchange_does_not_overwrite_a_kept_record() {
    let probe = stuck("*.o\n", 99, |m| m.symlink("a.o", "precious")).0;
    let inode = probe.ino("a.o").as_u64();
    let (m, root) = stuck("*.o\n", inode, |m| m.symlink("a.o", "precious"));
    // As the probe looked it up.
    assert_eq!(m.ino("a.o").as_u64(), inode);
    exchange(&m, "a.o", "b.o");
    println!("{:?}", index(&m));
    let m = m.restart(root);
    assert!(
        lost(&m).iter().any(|l| l.contains("precious")),
        "lost {:?}, index {:?}",
        lost(&m),
        index(&m)
    );
}
/// The same set-aside path for different targets, while the index cannot be
/// rewritten: how many copies?
#[test]
fn two_symlinks_with_one_key_are_each_kept_once() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.write("a.o", b"A");
    m.write("b.o", b"B");
    let aside = aside_path(6, "a.o", Some("b.o")).replace('\\', "\\\\");
    let base = index(&m);
    let one = format!("{base}set\t{aside}\tl\tONE\n");
    let two = format!("{base}set\t{aside}\tl\tTWO\n");
    jjfsd::overlay_index::fill_disk_for_rewrites(true);
    let mut m = over(&m, &one, &root);
    let path = |m: &Mount| m.env.state_dir.path().join("overlay/index");
    for n in 0..5 {
        let at = path(&m);
        m = m.restart(root.clone());
        std::fs::write(&at, if n == 0 { &one } else { &two }).unwrap();
        m = m.restart(root.clone());
        let links: Vec<_> = lost(&m).into_iter().filter(|l| l.contains("->")).collect();
        println!("start {n}: {} copies {links:?}", links.len());
    }
    jjfsd::overlay_index::fill_disk_for_rewrites(false);
    assert_eq!(lost(&m).iter().filter(|l| l.contains("TWO")).count(), 1);
    assert_eq!(lost(&m).iter().filter(|l| l.contains("ONE")).count(), 1);
}
/// Exchange with a rule file: what is judged while it is halfway.
#[test]
fn a_start_survives_every_cut_of_an_exchange_with_a_rule_file() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.mkdir("d");
    m.write("d/.gitignore", b"*\n");
    reported(&m);
    m.write("d/a", b"SECRET");
    let d = m.ino("d");
    for (x, y) in [("a", ".gitignore"), (".gitignore", "a")] {
        let start = index(&m).len();
        m.fs.rename(
            write_support::owner(),
            d,
            x.as_ref(),
            d,
            y.as_ref(),
            RenameFlags::EXCHANGE,
        )
        .unwrap();
        let text = index(&m);
        println!("{x} {y}: {:?}", &text[start..]);
        for (at, _) in text.match_indices('\n').filter(|(at, _)| at + 1 >= start) {
            let after = over(&m, &text[..=at], &root);
            println!(
                "  cut {}: a {:?} rules {:?} reported {:?} lost {:?}",
                at + 1 - start,
                node(&after, "d/a"),
                node(&after, "d/.gitignore"),
                reported(&after),
                lost(&after)
            );
        }
    }
}
/// The partner path is ignored by the rules but tracked by the tree, or was
/// reported by a snapshot: a start must not put the private file there. Then
/// the same with a start that cannot make a `lost-` directory, and a commit
/// that takes the private file's own path before the next start.
#[test]
fn a_partner_path_the_tree_or_a_snapshot_has_gets_nothing_private() {
    for tracked in [true, false] {
        let (cas, _) = write_support_dirs::fixture_with_rules("*.o\n");
        let rules = |text: &[u8]| file(".gitignore", cas.insert_file(text));
        let root = if tracked {
            cas.insert_tree(vec![rules(b"*.o\n"), file("b.o", cas.insert_file(b"B"))])
        } else {
            cas.insert_tree(vec![rules(b"a.o\n")])
        };
        let m = Mount::new(cas.clone(), root.clone());
        m.write("a.o", b"SECRET");
        if !tracked {
            m.write("b.o", b"B");
            assert!(reported(&m).contains(&"b.o".to_owned()));
            m.write(".gitignore", b"*.o\n");
        }
        let start = index(&m).len();
        exchange(&m, "a.o", "b.o");
        let text = index(&m);
        println!("tracked {tracked}: {:?}", &text[start..]);
        for (at, _) in text.match_indices('\n').filter(|(at, _)| at + 1 > start) {
            let cut = &text[..=at];
            let landed = if tracked {
                root.clone()
            } else {
                cas.insert_tree(vec![rules(b"*.o\n"), file("b.o", cas.insert_file(b"B"))])
            };
            let after = over(&m, cut, &landed);
            let shown = after.read("b.o");
            println!(
                "  cut {}: b.o {:?} a.o {:?} lost {:?}",
                at + 1 - start,
                String::from_utf8_lossy(&shown),
                node(&after, "a.o"),
                lost(&after)
            );
            assert!(
                at + 1 == text.len() || shown != b"SECRET",
                "tracked {tracked} cut {}",
                at + 1 - start
            );
            if !cut.lines().last().unwrap().starts_with("mv") && !cut.contains("aside") {
                continue;
            }
            // No room for lost-, then a commit at a.o.
            jjfsd::overlay::fail_lost_dirs(true);
            let kept = over(&m, cut, &landed);
            jjfsd::overlay::fail_lost_dirs(false);
            if !index(&kept).contains("/aside-") {
                continue;
            }
            if kept.try_ino("a.o").is_ok() {
                kept.unlink("a.o");
            }
            let committed = cas.insert_tree(vec![
                rules(b"*.o\n"),
                file("a.o", cas.insert_file(b"COMMITTED")),
                file("b.o", cas.insert_file(b"B")),
            ]);
            let generation = kept.handler().snapshot().unwrap().snapshot_gen;
            kept.handler()
                .checkout(&committed, Some(generation))
                .unwrap();
            let next = kept.restart(committed);
            println!(
                "kept, tracked {tracked} cut {}: a.o {:?} reported {:?}",
                at + 1 - start,
                String::from_utf8_lossy(&next.read("a.o")),
                reported(&next)
            );
        }
    }
}

#[test]
fn a_homeless_directory_is_kept_once() {
    let (cas, root) = write_support_dirs::fixture_with_rules("d/\ne/\nf/\n");
    let m = Mount::new(cas, root.clone());
    m.mkdir("d");
    m.mkdir("e");
    m.mkdir("f");
    let aside = aside_path(99, "d", Some("e"));
    let text = format!("{}mv\td\t{aside}\nmv\te\td\nmv\tf\te\n", index(&m));
    jjfsd::overlay_index::fill_disk_for_rewrites(true);
    let m = over(&m, &text, &root);
    let at = m.env.state_dir.path().join("overlay/index");
    let m = m.restart(root.clone());
    // The index could not be rewritten: the next start finds the record
    // again.
    std::fs::write(at, &text).unwrap();
    let m = m.restart(root);
    jjfsd::overlay_index::fill_disk_for_rewrites(false);
    let dirs: Vec<String> = lost(&m).into_iter().filter(|l| l.ends_with('/')).collect();
    let kept = dirs.iter().filter(|l| l.contains("/dir-"));
    assert_eq!(kept.count(), 1, "{dirs:?}");
}

/// The file at the homeless entry's path is one an earlier run lent to the
/// kernel, so a checkout sets its bytes aside instead of deleting them.
#[test]
fn a_committed_file_is_not_covered_by_an_entry_found_homeless_on_a_full_disk() {
    let mut bad = Vec::new();
    for full in [false, true] {
        for link in [false, true] {
            for lost_fails in [false, true] {
                let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
                let m = Mount::new(cas.clone(), root.clone());
                if link {
                    m.symlink("a.o", "SECRET")
                } else {
                    m.write("a.o", b"SECRET")
                }
                m.write("b.o", b"B");
                m.env.overlay.note_offer().unwrap();
                let text = format!(
                    "{}mv\ta.o\t{}\nmv\tb.o\ta.o\n",
                    index(&m),
                    aside_path(99, "a.o", None)
                );
                jjfsd::overlay::fail_lost_dirs(lost_fails);
                jjfsd::overlay_index::fill_disk_for_rewrites(full);
                let m = over(&m, &text, &root);
                jjfsd::overlay::fail_lost_dirs(false);
                assert_eq!(m.read("a.o"), b"B");
                for body in [&b"B"[..], b"COMMITTED"] {
                    let committed = cas.insert_tree(vec![
                        file(".gitignore", cas.insert_file(b"*.o\n")),
                        file("a.o", cas.insert_file(body)),
                    ]);
                    let generation = m.handler().snapshot().unwrap().snapshot_gen;
                    m.handler().checkout(&committed, Some(generation)).unwrap();
                }
                let committed = cas.insert_tree(vec![
                    file(".gitignore", cas.insert_file(b"*.o\n")),
                    file("a.o", cas.insert_file(b"COMMITTED")),
                ]);
                println!(
                    "shown before {:?} index {:?} lost {:?}",
                    node(&m, "a.o"),
                    index(&m),
                    lost(&m)
                );
                jjfsd::overlay_index::fill_disk_for_rewrites(false);
                let text = index(&m);
                let m = over(&m, &text, &committed);
                let shown = node(&m, "a.o");
                let secret = format!("{shown:?}").contains("SECRET")
                    || format!("{shown:?}").contains("[83, 69, 67, 82, 69, 84]");
                let line = format!(
                    "full {full} link {link} lost- fails {lost_fails}: SECRET at a.o {secret}, \
                     reported {:?}",
                    reported(&m)
                );
                println!("{line}");
                if secret {
                    bad.push(line);
                }
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The disk takes neither a rewrite of the index nor the lines that say an
/// entry has no path, unless the reserve is given up for them.
#[test]
fn a_start_that_cannot_store_that_an_entry_is_homeless_fails() {
    for reserve_helps in [true, false] {
        let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
        let m = Mount::new(cas.clone(), root.clone());
        m.symlink("a.o", "SECRET");
        m.write("b.o", b"B");
        let text = format!(
            "{}mv\ta.o\t{}\nmv\tb.o\ta.o\n",
            index(&m),
            aside_path(99, "a.o", None)
        );
        let state = tempfile::tempdir().unwrap();
        copy(m.env.state_dir.path(), state.path());
        let at = state.path().join("overlay/index");
        std::fs::write(&at, &text).unwrap();
        jjfsd::overlay_index::fill_disk_for_rewrites(true);
        jjfsd::overlay_index::fill_disk_for_marks(Some(reserve_helps));
        let (signal, _receiver) = jjfsd::control::DirtySignal::new();
        let started = jjfsd::overlay::Overlay::new(state.path(), root.clone(), signal);
        jjfsd::overlay_index::fill_disk_for_marks(None);
        jjfsd::overlay_index::fill_disk_for_rewrites(false);
        let stored = std::fs::read_to_string(&at).unwrap();
        if reserve_helps {
            assert!(started.is_ok());
            let lines = stored.strip_prefix(&text).unwrap();
            assert!(lines.starts_with("mv\t/aside-99"), "{lines:?}");
        } else {
            let error = started.err().unwrap();
            assert_eq!(error.kind(), std::io::ErrorKind::StorageFull);
            // Nothing of a line cut short stays, and a later start finds the
            // entry homeless again.
            assert_eq!(stored, text);
            drop(started_again(state.path(), &root));
            let kept = std::fs::read_to_string(&at).unwrap();
            assert!(!kept.contains("SECRET"), "{kept:?}");
        }
    }
}

fn started_again(state: &std::path::Path, root: &TreeId) -> jjfsd::overlay::Overlay {
    let (signal, _receiver) = jjfsd::control::DirtySignal::new();
    jjfsd::overlay::Overlay::new(state, root.clone(), signal).unwrap()
}

/// `a.o`, a read-only file whose other name `x.o` is in the mount, set aside
/// with both paths of its exchange taken.
fn homeless_linked_file() -> (Mount, TreeId, String) {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.write("a.o", b"LINKED");
    m.link("a.o", "x.o").unwrap();
    write_support_crash::chmod(&m, "a.o", 0o444);
    m.write("b.o", b"B");
    m.write("c.o", b"C");
    let aside = aside_path(99, "a.o", Some("b.o"));
    let text = format!(
        "{}mv\ta.o\t{aside}\nmv\tb.o\ta.o\nmv\tc.o\tb.o\n",
        index(&m)
    );
    (m, root, text)
}

/// The files kept in `lost-`, each with its mode and content.
fn kept_files(m: &Mount) -> Vec<(u32, Vec<u8>)> {
    let state = m.env.state_dir.path();
    write_support_crash::lost(state)
        .iter()
        .flat_map(|dir| std::fs::read_dir(state.join(dir).join("overlay")).unwrap())
        .map(|entry| {
            let path = entry.unwrap().path();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            (mode, std::fs::read(&path).unwrap())
        })
        .collect()
}

/// The bytes file of `path` in the state directory.
fn bytes_file(m: &Mount, path: &str) -> std::path::PathBuf {
    let overlay = m.env.state_dir.path().join("overlay");
    let entries = jjfsd::overlay_index::load(&overlay.join("index")).unwrap();
    m.env.overlay.restored_data_path(&entries[path])
}

/// Keeping one name of a linked file must not change the file its other name
/// still shows: neither its mode on disk nor, later, whether it can be written.
#[test]
fn keeping_a_linked_file_leaves_the_other_name_as_it_was() {
    for full in [false, true] {
        let (before, root, text) = homeless_linked_file();
        let mode = |m: &Mount| {
            std::fs::metadata(bytes_file(m, "x.o"))
                .unwrap()
                .permissions()
                .mode()
        };
        let mode_before = mode(&before);
        jjfsd::overlay::fail_lost_copies(full);
        let m = over(&before, &text, &root);
        jjfsd::overlay::fail_lost_copies(false);
        assert_eq!(mode(&m), mode_before, "full {full}");
        let kept = kept_files(&m);
        // With no room for a copy it is a link, which has the mode of the
        // bytes file.
        let kept_mode = if full { mode_before & 0o7777 } else { 0o444 };
        assert_eq!(kept, [(kept_mode, b"LINKED".to_vec())], "full {full}");
        assert_eq!(m.read("x.o"), b"LINKED");
        write_support_crash::chmod(&m, "x.o", 0o644);
        m.write("x.o", b"CHANGED");
        assert_eq!(m.read("x.o"), b"CHANGED");
    }
}

/// While the index cannot be rewritten every start finds the record again. A
/// copy it made before is enough, or each start would take more of the disk.
#[test]
fn a_linked_file_is_kept_once() {
    let (m, root, text) = homeless_linked_file();
    jjfsd::overlay_index::fill_disk_for_rewrites(true);
    let mut m = over(&m, &text, &root);
    for _ in 0..3 {
        m = m.restart(root.clone());
    }
    jjfsd::overlay_index::fill_disk_for_rewrites(false);
    assert_eq!(kept_files(&m), [(0o444, b"LINKED".to_vec())]);
}

/// `file` and `file/` are two targets: the second one fails on a file.
#[test]
fn symlink_targets_that_differ_in_a_slash_are_both_kept() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.write("a.o", b"A");
    m.write("b.o", b"B");
    let aside = aside_path(6, "a.o", Some("b.o")).replace('\\', "\\\\");
    let base = index(&m);
    let first = over(&m, &format!("{base}set\t{aside}\tl\tfile\n"), &root);
    let second = over(&first, &format!("{base}set\t{aside}\tl\tfile/\n"), &root);
    let mut targets: Vec<String> = lost(&second)
        .iter()
        .filter_map(|line| line.split_once(" -> "))
        .map(|(_, target)| target.to_owned())
        .collect();
    targets.sort();
    assert_eq!(targets, ["file", "file/"]);
}

/// What was judged for one exchange is not kept after it.
#[test]
fn an_exchange_leaves_no_judged_partner_behind() {
    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root);
    for n in 0..3 {
        let (a, b) = (format!("a{n}.o"), format!("b{n}.o"));
        m.write(&a, b"A");
        m.write(&b, b"B");
        exchange(&m, &a, &b);
        m.unlink(&a);
        m.unlink(&b);
    }
    assert_eq!(m.env.overlay.classifier().partners_noted(), 0);
}
