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
//! Ignore rules that change between snapshots and with checkouts, both those
//! What a checkout and a snapshot do to names that the kernel has seen, and
//! what programs do in an ignored directory. The expectations are written
//! down instead of taken from the default jjfsd. A kernel that keeps an old
//! answer shows here as a wrong one.

use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;

use crate::checkouts::checkout;
use crate::checkouts::start_which;
use crate::checkouts::with_changes;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::grpc_common::Session;
use crate::jjfsd_guard::Jjfsd;
use crate::snapshots::attached;
use crate::snapshots::reported;
use crate::snapshots::snapshot;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::output_of;
use crate::writing::kill;

/// One of the two on a mount, and its jj-daemon.
struct Mounted {
    jjfsd: Jjfsd,
    session: Session,
    server: Server,
    place: Place,
    base: Tree,
}

impl Mounted {
    fn new(which: Which, base: Tree) -> Self {
        let mut server = Server::new(&base);
        let place = Place::new();
        let jjfsd = start_which(which, &place, &server);
        let session = attached(&mut server);
        Self {
            jjfsd,
            session,
            server,
            place,
            base,
        }
    }

    fn at(&self, name: &str) -> PathBuf {
        self.place.mount().join(name)
    }

    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.at(name)).unwrap()
    }

    fn links(&self, name: &str) -> u64 {
        fs::metadata(self.at(name)).unwrap().nlink()
    }

    fn target(&self, name: &str) -> String {
        let target = fs::read_link(self.at(name)).unwrap();
        target.to_str().unwrap().to_owned()
    }

    fn check_out(&mut self, tree: &Tree, keep_after: Option<u64>) {
        let root = tree.load(&self.server.daemon.fake);
        checkout(&self.server, &mut self.session, &root, keep_after, &[]).unwrap();
    }

    /// The names that a snapshot reports, with their bytes, its generation, and
    /// the commit that jj-daemon makes of it.
    fn snapshot(&mut self) -> (Vec<(String, String)>, u64, Tree) {
        let result = snapshot(&self.server, &mut self.session).unwrap();
        let names = reported(&self.server, &result).into_iter();
        let names = names.map(|(name, (bytes, _))| (name, bytes)).collect();
        let commit = with_changes(&self.server, &self.base, &result);
        (names, result.snapshot_gen, commit)
    }

    /// Nothing here is about the stop.
    fn end(self) {
        kill(self.jjfsd);
    }
}

fn entry(name: &str, bytes: &str) -> (String, String) {
    (name.to_owned(), bytes.to_owned())
}

/// Runs `test` with both.
fn with_both(base: &Tree, test: impl Fn(&mut Mounted, Which)) {
    if !can_mount() {
        return;
    }
    for which in [Which::Legacy, Which::CoreVfs] {
        let mut mounted = Mounted::new(which, base.clone());
        test(&mut mounted, which);
        mounted.end();
    }
}

fn ignoring(rules: &str) -> Tree {
    Tree::new()
        .file(".gitignore", rules)
        .file("a.txt", "alpha")
        .file("src/lib.rs", "lib")
}

/// A directory that is a file now, a file that is a directory, and a symlink
/// that is a file.
#[test]
fn a_checkout_shows_another_kind_in_place_of_an_ignored_entry() {
    let base = ignoring("out\ngen\nln\n");
    with_both(&base, |it, which| {
        fs::create_dir(it.at("out")).unwrap();
        fs::write(it.at("out/f"), "build output").unwrap();
        fs::write(it.at("gen"), "generated").unwrap();
        symlink("a.txt", it.at("ln")).unwrap();
        assert!(it.at("out").is_dir());
        let before = ["out/f", "gen", "ln"].map(|name| it.text(name));
        assert_eq!(before, ["build output", "generated", "alpha"], "{which:?}");

        let tracked = base
            .clone()
            .file("out", "tracked file")
            .file("gen/a", "in gen")
            .file("ln", "tracked in place of the link");
        it.check_out(&tracked, None);
        let after = ["out", "gen/a", "ln"].map(|name| it.text(name));
        let expected = ["tracked file", "in gen", "tracked in place of the link"];
        assert_eq!(after, expected, "{which:?}");
        assert!(it.at("gen").is_dir(), "{which:?}");
    });
}

/// `a.o` and `b.o` are one ignored file until the rules show `b.o`. Then what
/// is written to `b.o` must not go into `a.o`.
#[test]
fn a_name_that_a_snapshot_splits_off_is_a_file_of_its_own() {
    with_both(&ignoring("*.o\n"), |it, which| {
        fs::write(it.at("a.o"), "object").unwrap();
        fs::hard_link(it.at("a.o"), it.at("b.o")).unwrap();
        assert_eq!(it.text("a.o"), "object");
        assert_eq!(it.text("b.o"), "object");
        assert_eq!(it.links("a.o"), 2);

        fs::write(it.at(".gitignore"), "a.o\n").unwrap();
        let (names, ..) = it.snapshot();
        assert!(names.contains(&entry("b.o", "object")), "{names:?}");
        assert_eq!(it.links("a.o"), 1, "{which:?}");
        fs::write(it.at("b.o"), "edited").unwrap();
        assert_eq!(it.text("a.o"), "object", "{which:?}: the edit is in a.o");
        let (names, ..) = it.snapshot();
        assert!(names.contains(&entry("b.o", "edited")), "{names:?}");
    });
}

/// The new tree has `b.o`, a name of an ignored file that `a.o` names, too.
#[test]
fn a_linked_name_that_a_checkout_tracks_is_a_file_of_its_own() {
    let base = ignoring("*.o\n");
    with_both(&base, |it, which| {
        fs::write(it.at("a.o"), "object").unwrap();
        fs::hard_link(it.at("a.o"), it.at("b.o")).unwrap();
        assert_eq!(it.text("a.o"), "object");
        assert_eq!(it.text("b.o"), "object");
        assert_eq!(it.links("a.o"), 2);

        it.check_out(&base.clone().file("b.o", "committed"), None);
        assert_eq!(it.text("b.o"), "committed", "{which:?}");
        assert_eq!(it.text("a.o"), "object", "{which:?}");
        assert_eq!(it.links("a.o"), 1, "{which:?}");
        fs::write(it.at("b.o"), "edited").unwrap();
        assert_eq!(it.text("a.o"), "object", "{which:?}: the edit is in a.o");
        let (names, ..) = it.snapshot();
        assert_eq!(names, [entry("b.o", "edited")], "{which:?}");
    });
}

/// The new tree has a file `target` in place of the ignored directory, in
/// which `b.o` had its other name.
#[test]
fn a_checkout_over_an_ignored_directory_takes_a_link_away() {
    let base = ignoring("*.o\ntarget/\n");
    with_both(&base, |it, which| {
        fs::create_dir(it.at("target")).unwrap();
        fs::write(it.at("target/x"), "object").unwrap();
        fs::hard_link(it.at("target/x"), it.at("b.o")).unwrap();
        assert_eq!(it.links("b.o"), 2);
        let (_, generation, _) = it.snapshot();

        let next = base.clone().file("target", "a file now");
        it.check_out(&next, Some(generation));
        assert_eq!(it.links("b.o"), 1, "{which:?}");
        assert_eq!(it.text("b.o"), "object", "{which:?}");
        assert_eq!(it.text("target"), "a file now", "{which:?}");
    });
}

/// Files and symlinks that the new tree has as they are, and others that it
/// has with another content, as with `jj new` right after the snapshot.
#[test]
fn what_was_committed_is_shown_as_the_new_tree_has_it() {
    let base = workspace_tree();
    with_both(&base, |it, which| {
        fs::write(it.at("a.txt"), "written").unwrap();
        fs::write(it.at("src/main.rs"), "local main").unwrap();
        symlink("a.txt", it.at("kept")).unwrap();
        symlink("a.txt", it.at("moved")).unwrap();
        assert_eq!(it.text("src/main.rs"), "local main");
        let size = |it: &Mounted, name: &str| fs::metadata(it.at(name)).unwrap().len();
        assert_eq!((size(it, "a.txt"), size(it, "src/main.rs")), (7, 10));
        assert_eq!(it.target("moved"), "a.txt");

        let (_, generation, commit) = it.snapshot();
        let next = commit
            .without("src/main.rs")
            .file("src/main.rs", "the tree's main")
            .without("moved")
            .symlink("moved", "src");
        it.check_out(&next, Some(generation));
        assert_eq!((size(it, "a.txt"), size(it, "src/main.rs")), (7, 15));
        assert_eq!(it.text("a.txt"), "written", "{which:?}");
        assert_eq!(it.text("src/main.rs"), "the tree's main", "{which:?}");
        assert_eq!(
            (&*it.target("kept"), &*it.target("moved")),
            ("a.txt", "src")
        );
        assert_eq!(it.snapshot().0, [], "{which:?}");
    });
}

/// The kernel has just heard that they are not there. With and without a
/// snapshot before the checkout.
#[test]
fn a_name_that_a_checkout_adds_is_found_at_once() {
    let base = workspace_tree();
    for keeping in [false, true] {
        with_both(&base, |it, which| {
            let what = format!("{which:?}, keeping: {keeping}");
            let next = base.clone().file("new.txt", "new").file("src/new.rs", "rs");
            let keep_after = keeping.then(|| it.snapshot().1);
            for name in ["new.txt", "src/new.rs"] {
                let error = fs::symlink_metadata(it.at(name)).unwrap_err();
                assert_eq!(error.raw_os_error(), Some(libc::ENOENT), "{what}");
            }
            it.check_out(&next, keep_after);
            for (name, bytes) in [("new.txt", "new"), ("src/new.rs", "rs")] {
                let found = fs::read_to_string(it.at(name));
                assert_eq!(found.ok().as_deref(), Some(bytes), "{what}: {name}");
            }
        });
    }
}

#[test]
fn a_file_cut_after_a_read_shows_only_what_was_kept() {
    with_both(&workspace_tree(), |it, which| {
        assert_eq!(it.text("a.txt"), "alpha");
        let file = File::options().write(true).open(it.at("a.txt")).unwrap();
        file.set_len(2).unwrap();
        drop(file);
        assert_eq!(fs::metadata(it.at("a.txt")).unwrap().len(), 2);
        assert_eq!(it.text("a.txt"), "al", "{which:?}");
    });
}

/// As cargo does it: a build script is written once, linked to another name in
/// an ignored directory, and run by that name.
#[test]
fn a_build_script_runs_by_its_second_name() {
    with_both(&ignoring("target/\n"), |it, which| {
        let dir = it.at("target/debug/build/app-1234");
        fs::create_dir_all(&dir).unwrap();
        let (script, link) = (dir.join("script-1234"), dir.join("script"));
        // Another program writes it, as this one has threads that start others:
        // those could still have it open to write when it runs (ETXTBSY).
        let source = tempfile::tempdir().unwrap();
        let source = source.path().join("script");
        fs::write(&source, "#!/bin/sh\necho built\n").unwrap();
        let copied = output_of(Command::new("cp").arg(&source).arg(&script));
        assert!(copied.status.success(), "{which:?}: {copied:?}");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::hard_link(&script, &link).unwrap();
        let [one, other] = [&script, &link].map(|path| fs::metadata(path).unwrap());
        assert_eq!((one.ino(), one.nlink()), (other.ino(), 2), "{which:?}");
        let run = || {
            let output = output_of(&mut Command::new(&link));
            assert!(output.status.success(), "{which:?}: {output:?}");
            assert_eq!(output.stdout, b"built\n", "{which:?}");
        };
        for _ in 0..20 {
            run();
        }
        // What jj has is never linked.
        let refused = fs::hard_link(it.at("a.txt"), dir.join("a.txt")).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EPERM), "{which:?}");
        // One name goes, and the other keeps the bytes.
        fs::remove_file(&script).unwrap();
        assert_eq!(fs::metadata(&link).unwrap().nlink(), 1, "{which:?}");
        run();
        assert_eq!(it.snapshot().0, [], "{which:?}");
    });
}

/// Also through a second open file, whether the kernel reads and writes it by
/// itself (passthrough) or asks jjfsd.
#[test]
fn an_ignored_file_has_what_was_written_and_is_in_no_snapshot() {
    with_both(&workspace_tree(), |it, which| {
        fs::write(it.at(".gitignore"), "*.o\n").unwrap();
        let (names, ..) = it.snapshot();
        assert_eq!(names, [entry(".gitignore", "*.o\n")], "{which:?}");

        let path = it.at("build.o");
        let size = || fs::metadata(&path).unwrap().len();
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(true);
        let mut file = options.open(&path).unwrap();
        file.write_all(b"first, second").unwrap();
        assert_eq!((file.metadata().unwrap().len(), size()), (13, 13));
        file.set_len(5).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b" and more").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut seen = String::new();
        file.read_to_string(&mut seen).unwrap();
        assert_eq!((&*seen, size()), ("first and more", 14), "{which:?}");
        assert_eq!(it.text("build.o"), "first and more", "{which:?}");

        let mut again = File::options().append(true).open(&path).unwrap();
        again.write_all(b"!").unwrap();
        drop(again);
        assert_eq!(it.text("build.o"), "first and more!", "{which:?}");
        let (names, ..) = it.snapshot();
        assert_eq!(names, [entry(".gitignore", "*.o\n")], "{which:?}");
        drop(file);
        assert_eq!(it.text("build.o"), "first and more!", "{which:?}");
        assert_eq!(size(), 15);
    });
}

/// How often jj-daemon was asked for the content of a file.
fn fetches(it: &Mounted) -> usize {
    let seen = it.server.daemon.fake.seen();
    let fetches = seen.iter().filter(|call| call.starts_with("read_file "));
    fetches.count()
}

/// Whether a read of `a.txt` fetches nothing after `commit`, which returns the
/// bytes it committed. Neither jjfsd keeps a copy of a clean file, so the read
/// is served from the pages that the kernel kept, and the kernel may drop them
/// on its own under memory pressure. So this tries three times, with other
/// bytes each time: a checkout that drops the pages makes every read fetch.
fn a_read_after_a_commit_fetches_nothing(
    it: &mut Mounted,
    commit: impl Fn(&mut Mounted, &str) -> String,
) -> bool {
    (0..3).any(|attempt| {
        let content = commit(it, &attempt.to_string());
        let before = fetches(it);
        assert!(
            it.text("a.txt") == content,
            "the bytes of attempt {attempt}"
        );
        fetches(it) == before
    })
}

/// jj records only whether a file is executable, so the rest of the mode stays
/// as it was set. And its content is the same, so nobody fetches it.
#[test]
fn a_file_that_is_committed_as_it_is_keeps_its_mode_and_content() {
    with_both(&workspace_tree(), |it, which| {
        let without_fetch = a_read_after_a_commit_fetches_nothing(it, |it, attempt| {
            let content = format!("written {attempt}");
            fs::write(it.at("a.txt"), &content).unwrap();
            fs::set_permissions(it.at("a.txt"), fs::Permissions::from_mode(0o600)).unwrap();
            let mode = |it: &Mounted| fs::metadata(it.at("a.txt")).unwrap().mode() & 0o777;
            assert_eq!((it.text("a.txt"), mode(it)), (content.clone(), 0o600));
            let (_, generation, commit) = it.snapshot();
            it.check_out(&commit, Some(generation));
            assert_eq!(mode(it), 0o600, "{which:?}");
            content
        });
        assert!(without_fetch, "{which:?}: each read fetched");
    });
}

/// Nothing looks at the file between the write and the snapshot. The kernel
/// keeps only the pages that a write has filled, and a commit leaves them.
#[test]
fn the_first_read_after_a_commit_fetches_nothing() {
    with_both(&workspace_tree(), |it, which| {
        let without_fetch = a_read_after_a_commit_fetches_nothing(it, |it, attempt| {
            let content = attempt.repeat(16 * 4096);
            fs::write(it.at("a.txt"), &content).unwrap();
            let (_, generation, commit) = it.snapshot();
            it.check_out(&commit, Some(generation));
            content
        });
        assert!(without_fetch, "{which:?}: each read fetched");
    });
}
