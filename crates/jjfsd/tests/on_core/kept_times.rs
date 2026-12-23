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

//! The time that a changed file shows after a restart, at a path that something
//! else had before.
//!
//! `write_clean_times` asks the same of the default jjfsd. There other content
//! is back at the path after a restart, so it wants a later time. Here the
//! change itself is back, so the time has to be exactly the one from before.
//! What both guard against is the time of what was there first, which has
//! another name by now.

use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use crate::cas::TreeEntry;
use crate::cas::TreeId;
use crate::control::ControlHandler as _;
use crate::fake_cas::FakeCas;
use crate::filesystem::Filesystem as _;
use crate::filesystem::SetAttrRequest;
use crate::write_support::owner;
use crate::write_support_dirs::Mount;
use crate::write_support_dirs::file;
use crate::write_support_dirs::fixture;
use crate::write_support_dirs::symlink;
use crate::write_support_dirs::tree;

fn mtime(m: &Mount, path: &str) -> SystemTime {
    m.fs.getattr(owner(), m.ino(path), None).unwrap().mtime
}

fn pause() {
    std::thread::sleep(Duration::from_millis(20));
}

fn touch(m: &Mount, path: &str) -> SystemTime {
    let time = SystemTime::now();
    let changes = SetAttrRequest {
        mtime: Some(time),
        ..Default::default()
    };
    m.fs.setattr(owner(), m.ino(path), None, changes).unwrap();
    assert_eq!(mtime(m, path), time);
    time
}

/// What is renamed: a file, a symlink, or the directory of a file.
#[derive(Clone, Copy, Debug)]
enum Renamed {
    File,
    Symlink,
    Directory,
}

impl Renamed {
    /// The old name, and what is below it.
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::File => ("a.txt", ""),
            Self::Symlink => ("link", ""),
            Self::Directory => ("src", "/main.rs"),
        }
    }

    /// The tree of the fixture once this has the name `to`.
    fn tree(self, cas: &FakeCas, to: &str) -> TreeId {
        let name = |of: Self| match std::mem::discriminant(&of) == std::mem::discriminant(&self) {
            true => to,
            false => of.names().0,
        };
        let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
        let src = cas.insert_tree(vec![
            file("lib.rs", cas.insert_file(b"lib")),
            file("main.rs", cas.insert_file(b"main")),
            tree("deep", deep),
        ]);
        let mut entries: Vec<TreeEntry> = vec![
            file(name(Self::File), cas.insert_file(b"alpha")),
            tree(name(Self::Directory), src),
            symlink(name(Self::Symlink), cas.insert_symlink("a.txt")),
        ];
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        cas.insert_tree(entries)
    }
}

/// Makes a new file where the first one was, touches the first one at its name
/// `now`, changes the new file again and restarts.
fn the_new_file_keeps_its_own_time(m: Mount, root: TreeId, renamed: Renamed, now: &str) {
    let (old, below) = renamed.names();
    let (new_file, first) = (format!("{old}{below}"), format!("{now}{below}"));
    if !below.is_empty() {
        m.mkdir(old);
    }
    m.write(&new_file, b"new");
    pause();
    let touched = touch(&m, &first);
    pause();
    m.write(&new_file, b"new, edited");
    let edited = mtime(&m, &new_file);
    assert!(edited > touched);
    pause();
    let m = m.restart(root);
    assert_eq!(m.read(&new_file), b"new, edited");
    let after = mtime(&m, &new_file);
    assert_eq!(after, edited, "{renamed:?} (touched {touched:?})");
}

/// What happens between the rename and the rest.
type Between = fn(&Mount, &TreeId);

fn with_each_kind(between: Between) {
    for renamed in [Renamed::File, Renamed::Symlink, Renamed::Directory] {
        let (cas, root) = fixture();
        let m = Mount::new(cas, root.clone());
        let (old, below) = renamed.names();
        mtime(&m, &format!("{old}{below}"));
        m.rename(old, "second");
        between(&m, &root);
        the_new_file_keeps_its_own_time(m, root, renamed, "second");
    }
}

#[test]
fn a_new_file_at_an_old_name_keeps_its_own_time() {
    with_each_kind(|_, _| {});
}

#[test]
fn also_after_a_checkout_that_kept_the_rename() {
    with_each_kind(|m, root| m.handler().checkout(root, Some(0)).map(drop).unwrap());
}

#[test]
fn also_after_a_checkout_that_was_refused() {
    with_each_kind(|m, root| {
        m.handler().checkout(root, None).unwrap_err();
    });
}

#[test]
fn also_after_a_checkout_whose_tree_is_missing() {
    with_each_kind(|m, _| {
        let missing = TreeId::new(b"missing".to_vec());
        m.handler().checkout(&missing, Some(0)).unwrap_err();
    });
}

/// The checkout commits the first rename, and keeps the second.
#[test]
fn also_after_two_renames_around_a_snapshot() {
    for renamed in [Renamed::File, Renamed::Symlink, Renamed::Directory] {
        let (cas, root) = fixture();
        let m = Mount::new(cas.clone(), root.clone());
        let (old, below) = renamed.names();
        mtime(&m, &format!("{old}{below}"));
        m.rename(old, "second");
        let outcome = m.handler().snapshot().unwrap();
        m.rename("second", "third");
        let snapshotted = renamed.tree(&cas, "second");
        m.handler()
            .checkout(&snapshotted, Some(outcome.snapshot_gen))
            .unwrap();
        the_new_file_keeps_its_own_time(m, root, renamed, "third");
    }
}

/// The checkout keeps an ignored file that the new tree lacks, and has no room
/// for its record. So it fails after it has read all, before it changed
/// anything.
#[test]
fn also_after_a_checkout_that_could_not_record_what_it_keeps() {
    let cas = Arc::new(FakeCas::new());
    let rules = cas.insert_file(b"*.env\n");
    let link = |name| symlink(name, cas.insert_symlink("a.txt"));
    let a = file("a.txt", cas.insert_file(b"alpha"));
    let root = cas.insert_tree(vec![
        file(".gitignore", rules.clone()),
        file(".local.env", cas.insert_file(b"SECRET")),
        a.clone(),
        link("link"),
    ]);
    let renamed = cas.insert_tree(vec![file(".gitignore", rules), a, link("second")]);
    let m = Mount::new(cas.clone(), root.clone());
    mtime(&m, "link");
    m.rename("link", "second");
    let outcome = m.handler().snapshot().unwrap();
    m.env.overlay.fail_index_appends(2);
    let keep = [".local.env".to_owned()];
    m.handler()
        .checkout_keeping(&renamed, Some(outcome.snapshot_gen), &keep)
        .unwrap_err();
    m.env.overlay.fail_index_appends(0);
    the_new_file_keeps_its_own_time(m, root, Renamed::Symlink, "second");
}
