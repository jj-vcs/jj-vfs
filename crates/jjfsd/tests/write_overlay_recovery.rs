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

//! What a start makes of entries an interrupted exchange left set aside, when
//! the index alone does not say that a path is safe for them.
#![cfg(feature = "test-hooks")]

mod write_support;
mod write_support_control;
mod write_support_crash;
mod write_support_dirs;

use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::RenameFlags;
use jjfsd::cas::TreeId;
use jjfsd::control::ControlHandler as _;
use jjfsd::control::DirtySignal;
use jjfsd::overlay::Overlay;
use jjfsd::overlay_index::aside_path;
use write_support::owner;
use write_support_crash::Node;
use write_support_crash::copy;
use write_support_crash::lost;
use write_support_crash::node;
use write_support_dirs::Mount;

fn mount(rules: &str) -> (Mount, TreeId) {
    let (cas, root) = write_support_dirs::fixture_with_rules(rules);
    (Mount::new(cas, root.clone()), root)
}

fn index(m: &Mount) -> String {
    std::fs::read_to_string(m.env.state_dir.path().join("overlay/index")).unwrap()
}

fn records(m: &Mount) -> Vec<String> {
    jjfsd::overlay_index::load(&m.env.state_dir.path().join("overlay/index"))
        .unwrap()
        .into_iter()
        .map(|(path, entry)| format!("{path:?} {}", entry.data))
        .collect()
}

fn reported(m: &Mount) -> Vec<String> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.repo_path)
        .collect()
}

/// Every symlink, with its target, and every file, with its content, below
/// the `lost-` directories.
fn kept(m: &Mount) -> Vec<String> {
    fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_symlink() {
                let target = std::fs::read_link(&path).unwrap();
                out.push(format!("-> {}", target.display()));
            } else if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned());
            }
        }
    }
    let state_dir = m.env.state_dir.path();
    let mut out = Vec::new();
    for name in lost(state_dir) {
        walk(&state_dir.join(name), &mut out);
    }
    out
}

fn exchange(m: &Mount, a: &str, b: &str) {
    let top = INodeNo::ROOT;
    m.fs.rename(
        owner(),
        top,
        a.as_ref(),
        top,
        b.as_ref(),
        RenameFlags::EXCHANGE,
    )
    .unwrap();
}

/// A copy of `m`'s state directory that holds `text` as its index.
fn state_with(m: &Mount, text: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    copy(m.env.state_dir.path(), dir.path());
    std::fs::write(dir.path().join("overlay/index"), text).unwrap();
    dir
}

/// The symlink `a.o` set aside in an exchange whose two paths are taken.
fn homeless_symlink() -> (Mount, TreeId, String) {
    let (m, root) = mount("*.o\n");
    m.symlink("a.o", "precious-target");
    m.write("b.o", b"B");
    m.write("c.o", b"C");
    let aside = aside_path(99, "a.o", Some("b.o"));
    let text = format!(
        "{}mv\ta.o\t{aside}\nmv\tb.o\ta.o\nmv\tc.o\tb.o\n",
        index(&m)
    );
    (m, root, text)
}

#[test]
fn a_record_kept_for_a_later_start_survives_a_compaction() {
    let (m, root, text) = homeless_symlink();
    let dir = state_with(&m, &text);
    jjfsd::overlay::fail_lost_dirs(true);
    let m = Mount::over(m.env.cas.clone(), root.clone(), dir);
    jjfsd::overlay::fail_lost_dirs(false);
    m.env.overlay.set_compaction_slack(0);
    for _ in 0..20 {
        m.write("t.o", b"T");
        m.unlink("t.o");
    }
    reported(&m);
    let m = m.restart(root);
    assert!(
        kept(&m).contains(&"-> precious-target".to_owned()),
        "the target is gone: lost {:?}, records {:?}",
        kept(&m),
        records(&m)
    );
}

/// While the index cannot be rewritten the record stays, and every start
/// finds it again.
#[test]
fn a_homeless_symlink_is_kept_once() {
    let (m, root, text) = homeless_symlink();
    let dir = state_with(&m, &text);
    jjfsd::overlay_index::fill_disk_for_rewrites(true);
    let m = Mount::over(m.env.cas.clone(), root.clone(), dir);
    let m = m.restart(root.clone());
    std::fs::write(m.env.state_dir.path().join("overlay/index"), &text).unwrap();
    let m = m.restart(root);
    jjfsd::overlay_index::fill_disk_for_rewrites(false);
    let links = kept(&m);
    let links = links.iter().filter(|line| *line == "-> precious-target");
    assert_eq!(links.count(), 1, "{:?}", kept(&m));
}

/// A start that has nothing to keep makes no directory to keep it in, also if
/// the index still says that there is something.
#[test]
fn a_symlink_that_is_kept_already_leaves_no_empty_directory() {
    let (m, root, text) = homeless_symlink();
    let dir = state_with(&m, &text);
    jjfsd::overlay_index::fill_disk_for_rewrites(true);
    let mut m = Mount::over(m.env.cas.clone(), root.clone(), dir);
    let first = lost(m.env.state_dir.path());
    for _ in 0..3 {
        m = m.restart(root.clone());
    }
    jjfsd::overlay_index::fill_disk_for_rewrites(false);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(lost(m.env.state_dir.path()), first);
}

/// A record that stays set aside (`lost-` cannot be made) is no name in the
/// mount: nothing restores it, or what is below it, and it counts for no
/// hard link whose directory the start would read.
#[test]
fn a_record_still_set_aside_is_not_restored() {
    let (m, root) = mount("d/\ne/\nf/\n");
    m.mkdir("d");
    m.write("d/x", b"X");
    m.link("d/x", "d/y").unwrap();
    m.mkdir("e");
    m.mkdir("f");
    let aside = aside_path(99, "d", Some("e"));
    let text = format!("{}mv\td\t{aside}\nmv\te\td\nmv\tf\te\n", index(&m));
    let dir = state_with(&m, &text);
    jjfsd::overlay::fail_lost_dirs(true);
    let (signal, _receiver) = DirtySignal::new();
    let overlay = Overlay::new(dir.path(), root, signal);
    jjfsd::overlay::fail_lost_dirs(false);
    let overlay = overlay.unwrap();
    assert_eq!(overlay.take_link_dirs(), Vec::<String>::new());
    let top: Vec<String> = overlay
        .take_restored_children("")
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(top, ["d", "e"]);
    assert_eq!(overlay.take_restored_children(&aside), []);
}

/// An older index does not say where a set-aside entry was. The directory
/// kept here is private, and neither path of the exchange proves that it is
/// ignored.
#[test]
fn an_older_index_never_puts_a_private_directory_at_a_visible_path() {
    /// The set-aside paths as an older jjfsd wrote them: the inode alone.
    fn older(text: &str) -> String {
        text.split_inclusive('\n')
            .map(|line| {
                line.split('\t')
                    .map(|field| match field.split_once('\0') {
                        Some((aside, rest)) => {
                            let below = rest.splitn(3, '\0').nth(2).unwrap_or_default();
                            format!("{aside}{below}")
                        }
                        None => field.to_owned(),
                    })
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect()
    }
    let mut bad = Vec::new();
    for old_form in [false, true] {
        let (m, root) = mount("*.o\nout*/\n");
        m.mkdir("out1");
        m.write("out1/secret.txt", b"SECRET");
        m.mkdir("out2");
        m.write("out2/x.o", b"X");
        m.rename("out2", "vis");
        reported(&m);
        let start = index(&m).len();
        exchange(&m, "out1", "vis");
        let mut text = index(&m);
        if old_form {
            text = older(&text);
        }
        let cuts: Vec<usize> = text
            .match_indices('\n')
            .map(|(at, _)| at + 1)
            .filter(|at| *at >= start && *at < text.len())
            .collect();
        assert!(!cuts.is_empty());
        for cut in cuts {
            let dir = state_with(&m, &text[..cut]);
            let after = Mount::over(m.env.cas.clone(), root.clone(), dir);
            let reported = reported(&after);
            if reported
                .iter()
                .any(|path| path.contains("secret") || path == "vis")
            {
                bad.push((old_form, cut - start, reported));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// The rules changed after the other entry's record was written, so it proves
/// nothing about its path now. With `b.sec` held open, it is an entry whose
/// promotion waits.
#[test]
fn a_stale_record_is_no_proof_that_a_path_is_ignored() {
    for held in [false, true] {
        let (m, root) = mount("*.o\n");
        m.write(".gitignore", b"*.o\n*.sec\n");
        reported(&m);
        m.write("a.o", b"SECRET");
        m.write("b.sec", b"B");
        let open = held.then(|| m.open_write("b.sec"));
        m.write(".gitignore", b"*.o\n");
        let start = index(&m).len();
        exchange(&m, "a.o", "b.sec");
        let text = index(&m);
        let cuts: Vec<usize> = text
            .match_indices('\n')
            .map(|(at, _)| at + 1)
            .filter(|at| *at >= start)
            .collect();
        assert!(!cuts.is_empty());
        for cut in cuts {
            let dir = state_with(&m, &text[..cut]);
            let after = Mount::over(m.env.cas.clone(), root.clone(), dir);
            let secret = after.try_ino("b.sec").is_ok() && after.read("b.sec") == b"SECRET";
            assert!(
                !secret,
                "held {held}, cut {}: the private bytes are at a visible path",
                cut - start
            );
        }
        if let Some((ino, fh)) = open {
            m.fs.release(owner(), ino, fh).unwrap();
        }
    }
}

/// Exchanges `secret`, an ignored file or directory, with `dir`, and returns
/// the cuts after which a start shows the private bytes at `at`: the index cut
/// at each line of the exchange short of the whole of it.
fn private_bytes_at(m: &Mount, root: &TreeId, secret: &str, dir: &str, at: &str) -> Vec<usize> {
    let start = index(m).len();
    exchange(m, secret, dir);
    let text = index(m);
    let cuts: Vec<usize> = text
        .match_indices('\n')
        .map(|(end, _)| end + 1)
        .filter(|end| *end >= start && *end < text.len())
        .collect();
    assert!(!cuts.is_empty());
    cuts.into_iter()
        .filter(|cut| {
            let state = state_with(m, &text[..*cut]);
            let after = Mount::over(m.env.cas.clone(), root.clone(), state);
            let here = node(&after, at);
            matches!(here, Node::File { content, .. } if content == b"SECRET")
        })
        .map(|cut| cut - start)
        .collect()
}

/// A directory the tree tracks, holding an ignored file, has a name the rules
/// match: it is tracked all the same, and gets nothing private.
#[test]
fn a_tracked_directory_is_no_partner_path() {
    let (cas, _) = write_support_dirs::fixture_with_rules("*.o\n");
    let tracked = cas.insert_tree(vec![write_support_dirs::file(
        "f.txt",
        cas.insert_file(b"F"),
    )]);
    let root = cas.insert_tree(vec![
        write_support_dirs::file(".gitignore", cas.insert_file(b"*.o\nsub/\nout/\n")),
        write_support_dirs::tree("sub", tracked),
    ]);
    let m = Mount::new(cas, root.clone());
    m.write("sub/x.o", b"X");
    m.mkdir("out");
    m.write("out/key", b"SECRET");
    let published = private_bytes_at(&m, &root, "out", "sub", "sub/key");
    assert_eq!(published, Vec::<usize>::new());
}

/// A file a snapshot reported stays tracked at its path until the next one,
/// also with a directory there now.
#[test]
fn a_reported_file_s_path_is_no_partner_path() {
    let (m, root) = mount("*.o\n");
    m.write("p", b"P");
    assert!(reported(&m).contains(&"p".to_owned()));
    m.unlink("p");
    m.write(".gitignore", b"*.o\np\n");
    m.mkdir("p");
    m.write("p/y.o", b"Y");
    m.write("a.o", b"SECRET");
    let published = private_bytes_at(&m, &root, "a.o", "p", "p");
    assert_eq!(published, Vec::<usize>::new());
}

/// Only bytes that are not there make a record worthless. If they cannot be
/// looked at, the file would lose its path for good.
#[test]
fn a_start_that_cannot_look_at_the_bytes_fails_and_keeps_the_records() {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::geteuid().is_root() {
        return;
    }
    let (m, root) = mount("*.o\n");
    m.write("x.o", b"bytes");
    let dir = tempfile::tempdir().unwrap();
    copy(m.env.state_dir.path(), dir.path());
    let data = dir.path().join("overlay/data");
    let index = || std::fs::read_to_string(dir.path().join("overlay/index")).unwrap();
    let before = index();
    let set_mode = |mode| {
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    // Its names can be read, but nothing about the files.
    set_mode(0o600);
    let (signal, _receiver) = DirtySignal::new();
    let started = Overlay::new(dir.path(), root.clone(), signal);
    set_mode(0o700);
    let error = started.map(drop).unwrap_err();
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied,
        "{error}"
    );
    // Which one, and not only that something was refused.
    let text = error.to_string();
    assert!(text.contains(data.to_str().unwrap()), "{text}");
    assert!(text.contains("x.o"), "{text}");
    assert_eq!(index(), before);
    let m = Mount::over(m.env.cas.clone(), root, dir);
    assert_eq!(m.read("x.o"), b"bytes");
}

/// The kernel may still write to a file that it was lent. If nobody can look at
/// it, it is not taken for one that is gone: the log says that it could not be
/// moved, and it stays where it is.
#[test]
fn bytes_that_cannot_be_looked_at_are_not_set_aside_in_silence() {
    use std::os::unix::fs::PermissionsExt as _;

    if rustix::process::geteuid().is_root() {
        return;
    }
    let (m, _root) = mount("*.o\n");
    m.write("x.o", b"bytes");
    let data = m.env.state_dir.path().join("overlay/data");
    let files = std::fs::read_dir(&data).unwrap();
    let files: Vec<_> = files.map(|entry| entry.unwrap().path()).collect();
    let [file] = &files[..] else {
        panic!("{files:?}")
    };
    let set_mode = |mode| {
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let aside = m.env.overlay.lost_dir();

    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt().with_writer(log.reopen().unwrap());
    let subscriber = tracing::Dispatch::new(subscriber.finish());
    // With only one in the process, a line that another test reaches first is
    // off for all of them.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
    set_mode(0o600);
    tracing::dispatcher::with_default(&subscriber, || {
        aside.set_aside_data_file(file, "the reason");
    });
    set_mode(0o700);
    let logged = std::fs::read_to_string(log.path()).unwrap();
    assert!(logged.contains("ERROR"), "{logged:?}");
    let failed = format!("cannot move {} aside (the reason)", file.display());
    assert!(logged.contains(&failed), "{logged:?}");
    assert_eq!(std::fs::read(file).unwrap(), b"bytes");
    assert_eq!(kept(&m), Vec::<String>::new());

    // It can be moved once it can be looked at.
    aside.set_aside_data_file(file, "the reason");
    assert!(!file.exists());
    assert_eq!(kept(&m), ["bytes"]);
}
