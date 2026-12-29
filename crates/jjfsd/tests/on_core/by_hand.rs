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

//! What linked tests guard that cannot get that far here. The list in
//! [`crate::expected`] says which.

use std::ffi::OsString;
use std::fs::File;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;

use crate::control::ControlHandler as _;
use crate::error::VfsError;
use crate::fake_cas::Rpc;
use crate::filesystem::Filesystem as _;
use crate::filesystem::SetAttrRequest;
use crate::types::FileHandle;
use crate::types::INodeNo;
use crate::types::OpenFlags;
use crate::types::RenameFlags;
use crate::write_support::owner;
use crate::write_support_control::entry;
use crate::write_support_crash::copy;
use crate::write_support_crash::lost;
use crate::write_support_dirs::Mount;
use crate::write_support_dirs::file;
use crate::write_support_dirs::fixture;
use crate::write_support_dirs::fixture_with_rules;
use crate::write_support_dirs::tree;

/// The content of the file at `path`, if there is one.
fn content(m: &Mount, path: &str) -> Option<Vec<u8>> {
    m.try_ino(path).ok().map(|_| m.read(path))
}

fn target(m: &Mount, path: &str) -> Option<OsString> {
    let ino = m.try_ino(path).ok()?;
    m.fs.readlink(owner(), ino).ok()
}

/// A path that a snapshot has reported is tracked until the next one, also if
/// the file is made again and a rule ignores the name by now.
#[test]
fn a_reported_file_that_is_made_again_under_a_rule_is_reported_again() {
    let m = Mount::fixture();
    m.write("src/y.o", b"first");
    m.handler().snapshot().unwrap();
    m.write(".gitignore", b"*.o\n");
    m.handler().snapshot().unwrap();
    m.unlink("src/y.o");
    m.write("src/y.o", b"second");
    let entries = m.handler().snapshot().unwrap().entries;
    let second = entry::file("src/y.o", m.env.cas.insert_file(b"second"));
    assert!(entries.contains(&second), "{entries:?}");
}

/// A file that a rename moved away, and the ones that came to its old name.
#[test]
fn files_that_follow_each_other_at_a_name_are_served_where_they_are() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.write("x.o", b"OLD");
    m.write(".gitignore", b"out*/\n");
    m.handler().snapshot().unwrap();
    m.rename("x.o", "y");
    m.write("x.o", b"OTHER");
    m.write("new", b"NEW");
    m.rename("new", "x.o");
    let m = m.crash(root);
    let found = ["y", "x.o", "new"].map(|name| content(&m, name));
    assert_eq!(found, [Some(b"OLD".to_vec()), Some(b"NEW".to_vec()), None]);
}

/// Wherever the index ends, the new bytes are at the old name or at the new
/// one.
#[test]
fn a_new_file_over_a_reported_one_is_never_at_neither_name() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let m = Mount::new(cas.clone(), root.clone());
    m.write("x.o", b"OLD");
    m.write(".gitignore", b"out*/\n");
    m.handler().snapshot().unwrap();
    m.write("new", b"NEW");
    let index = |dir: &Path| dir.join("overlay/index");
    let at = index(m.env.state_dir.path());
    let before = std::fs::read(&at).unwrap().len();
    m.rename("new", "x.o");
    let after = std::fs::read(&at).unwrap();
    assert!(after.len() > before);
    for cut in before..=after.len() {
        let dir = tempfile::tempdir().unwrap();
        copy(m.env.state_dir.path(), dir.path());
        std::fs::write(index(dir.path()), &after[..cut]).unwrap();
        let m = Mount::over(cas.clone(), root.clone(), dir);
        let found = ["new", "x.o"].map(|name| content(&m, name));
        let there = found.iter().flatten().filter(|bytes| *bytes == b"NEW");
        assert_eq!(there.count(), 1, "cut at {cut}: {found:?}");
    }
}

/// With a crash, and after an orderly stop.
#[test]
fn a_new_symlink_is_served_again() {
    type Change = fn(&Mount);
    let changes: [(&str, Change); 3] = [
        ("new", |m| m.symlink("plain", "TARGET")),
        ("renamed from an ignored name", |m| {
            m.symlink("x.o", "TARGET");
            m.rename("x.o", "plain");
        }),
        ("made again after a snapshot", |m| {
            m.symlink("plain", "SEEN");
            m.handler().snapshot().unwrap();
            m.unlink("plain");
            m.symlink("plain", "TARGET");
        }),
    ];
    for (what, change) in changes {
        for crash in [false, true] {
            let (cas, root) = fixture_with_rules("*.o\n");
            let m = Mount::new(cas, root.clone());
            change(&m);
            let m = if crash {
                m.crash(root)
            } else {
                m.restart(root)
            };
            assert_eq!(target(&m, "plain"), Some("TARGET".into()), "{what}");
        }
    }
}

/// The name shows what the tree has, and the target is not lost.
#[test]
fn a_symlink_in_the_place_of_a_tracked_name_is_set_aside() {
    for name in ["link", "a.txt"] {
        let (cas, root) = fixture_with_rules("*.o\n");
        let m = Mount::new(cas, root.clone());
        m.unlink(name);
        m.symlink(name, "TARGET");
        let m = m.crash(root);
        assert_ne!(target(&m, name), Some("TARGET".into()));
        let dir = m.env.state_dir.path();
        let kept = lost(dir).into_iter().any(|lost| {
            let files = std::fs::read_dir(dir.join(lost).join("overlay"));
            files.unwrap().any(|file| {
                let bytes = std::fs::read(file.unwrap().path());
                bytes.is_ok_and(|bytes| bytes == b"TARGET")
            })
        });
        assert!(kept, "{name}");
    }
}

/// The directory of one name can't be read at the start.
#[test]
fn a_link_is_there_again_once_its_directory_can_be_read() {
    let (cas, root) = fixture_with_rules("*.o\ntarget/\n");
    let m = Mount::new(cas.clone(), root.clone());
    m.mkdir("target");
    m.write("target/a.o", b"object");
    m.link("target/a.o", "src/x.o").unwrap();
    cas.inject_error(Rpc::ReadTree, VfsError::unavailable("jj-daemon is down"));
    let m = m.restart(root.clone());
    cas.clear_error(Rpc::ReadTree);
    // A failed read is retried after a pause.
    std::thread::sleep(Duration::from_millis(1100));
    // Until somebody looks into the directory, the file has a name less.
    let ino = m.ino("src/x.o");
    let other = m.attr("target/a.o");
    assert_eq!((other.ino, other.nlink), (ino, 2));
    m.unlink("target/a.o");
    m.handler().snapshot().unwrap();
    assert_eq!(m.read("src/x.o"), b"object");
    let m = m.crash(root);
    assert_eq!(content(&m, "src/x.o"), Some(b"object".to_vec()));
    assert_eq!(content(&m, "target/a.o"), None);
}

/// A removal whose record could not be written, then one more change.
#[test]
fn a_removal_that_was_not_recorded_at_first_is_not_undone() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let m = Mount::new(cas, root.clone());
    m.write("keep.o", b"KEEP");
    m.write("gone.o", b"gone");
    m.env.overlay.short_index_appends(1);
    m.unlink("gone.o");
    m.write("new.o", b"NEW");
    let m = m.crash(root);
    let found = ["keep.o", "gone.o", "new.o"].map(|name| content(&m, name));
    assert_eq!(found, [Some(b"KEEP".to_vec()), None, Some(b"NEW".to_vec())]);
}

/// A program holds the symlink while it is removed and another one with the
/// same target comes. A time that the program sets then is not that one's.
#[test]
fn the_time_of_a_removed_symlink_is_not_the_one_of_the_next() {
    let (cas, root) = fixture();
    let m = Mount::new(cas.clone(), root.clone());
    let ino = m.ino("link");
    // As with `O_PATH`, of which the kernel says nothing.
    m.fs.hold(ino);
    m.unlink("link");
    let generation = m.handler().snapshot().unwrap().snapshot_gen;
    let empty = cas.insert_tree(vec![file("other", cas.insert_file(b"other"))]);
    m.handler().checkout(&empty, Some(generation)).unwrap();
    m.handler().checkout(&root, None).unwrap();
    let shown = m.attr("link").mtime;
    let changes = SetAttrRequest {
        mtime: Some(SystemTime::UNIX_EPOCH),
        ..Default::default()
    };
    m.fs.setattr(owner(), ino, None, changes).unwrap();
    assert_eq!(m.attr("link").mtime, shown);
    let m = m.crash(root);
    assert!(m.attr("link").mtime >= shown);
}

/// A workspace that a snapshot found clean is not looked at again until there
/// is a change.
#[test]
fn every_kind_of_change_ends_that_a_workspace_is_clean() {
    type Change = fn(&Mount);
    fn set(m: &Mount, changes: SetAttrRequest) {
        m.fs.setattr(owner(), m.ino("a.txt"), None, changes)
            .unwrap();
    }
    let changes: [(&str, Change); 8] = [
        ("chmod", |m| {
            let perm = Some(0o755);
            set(
                m,
                SetAttrRequest {
                    perm,
                    ..Default::default()
                },
            );
        }),
        ("truncate", |m| {
            let size = Some(1);
            set(
                m,
                SetAttrRequest {
                    size,
                    ..Default::default()
                },
            );
        }),
        ("write", |m| m.write("a.txt", b"new")),
        ("create", |m| m.write("new", b"new")),
        ("rename", |m| m.rename("a.txt", "b.txt")),
        ("unlink", |m| m.unlink("a.txt")),
        ("mkdir", |m| m.mkdir("new")),
        ("symlink", |m| m.symlink("new", "a.txt")),
    ];
    for (what, change) in changes {
        let m = Mount::fixture();
        m.write(".swap", b"swap");
        m.unlink(".swap");
        assert!(!m.env.overlay.is_known_clean(), "{what}");
        assert!(m.handler().snapshot().unwrap().entries.is_empty());
        assert!(m.env.overlay.is_known_clean(), "{what}");
        change(&m);
        assert!(!m.env.overlay.is_known_clean(), "{what}");
        let reported = m.handler().snapshot().unwrap().entries;
        // jj has no empty directories.
        assert_eq!(reported.is_empty(), what == "mkdir", "{what}");
    }
}

fn with_rules(rules: &str) -> Mount {
    let (cas, root) = fixture_with_rules(rules);
    Mount::new(cas, root)
}

/// Opens the ignored file at `path` and has it lent, as for a passthrough open.
fn lend(m: &Mount, path: &str) -> (INodeNo, FileHandle, File) {
    let (ino, flags) = (m.ino(path), OpenFlags::new(libc::O_RDWR));
    let fh = m.fs.open(owner(), ino, flags).unwrap().fh;
    let lent = m.fs.backing_file(owner(), ino, flags).unwrap();
    (ino, fh, lent.file)
}

fn bytes_file(m: &Mount, path: &str) -> PathBuf {
    let node = m.env.overlay.classifier().entry_of(m.ino(path));
    node.unwrap().data.into()
}

/// Only a file that was lent goes to `lost-*` when a checkout replaces it.
#[test]
fn the_bytes_of_a_file_that_was_never_lent_are_deleted_by_a_checkout() {
    for is_lent in [false, true] {
        let m = with_rules("*.o\n");
        m.write("a.o", b"v1");
        if is_lent {
            let (ino, fh, _) = lend(&m, "a.o");
            m.fs.release(owner(), ino, fh).unwrap();
        }
        let bytes = bytes_file(&m, "a.o");
        m.write(".gitignore", b"# nothing\n");
        let first = m.handler().snapshot().unwrap();
        let cas = &m.env.cas;
        let tree = cas.insert_tree(vec![
            file(".gitignore", cas.insert_file(b"# nothing\n")),
            file("a.o", cas.insert_file(b"v1")),
        ]);
        let handler = m.handler();
        handler.checkout(&tree, Some(first.snapshot_gen)).unwrap();
        assert_eq!(m.read("a.o"), b"v1");
        assert!(!bytes.exists());
        let set_aside = lost(m.env.state_dir.path());
        assert_eq!(!set_aside.is_empty(), is_lent, "{set_aside:?}");
    }
}

/// Its bytes went to `lost-*`, where a mapping still writes to them. The file
/// has those of the commit then.
#[test]
fn a_lent_file_that_a_checkout_retires_is_not_mapped_any_more() {
    let m = with_rules("*.o\n");
    m.write("a.o", b"v1");
    let (ino, fh, _) = lend(&m, "a.o");
    m.fs.release(owner(), ino, fh).unwrap();
    assert!(m.fs.changes_unseen(ino));
    m.write(".gitignore", b"*.tmp\n");
    let first = m.handler().snapshot().unwrap();
    assert!(m.fs.changes_unseen(ino));
    let cas = &m.env.cas;
    let tree = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.tmp\n")),
        file("a.o", cas.insert_file(b"v1")),
    ]);
    let handler = m.handler();
    handler.checkout(&tree, Some(first.snapshot_gen)).unwrap();
    let ino = m.ino("a.o");
    assert!(!m.fs.changes_unseen(ino));
    // Nor when it is an ignored file again, which that snapshot makes it, and
    // is lent to a program that only reads.
    m.write("a.o", b"v2");
    m.rename("a.o", "a.tmp");
    m.handler().snapshot().unwrap();
    let reads = OpenFlags::new(libc::O_RDONLY);
    let fh = m.fs.open(owner(), ino, reads).unwrap().fh;
    assert!(m.fs.backing_file(owner(), ino, reads).is_some());
    assert!(!m.fs.changes_unseen(ino));
    m.fs.release(owner(), ino, fh).unwrap();
}

/// While the directory of its other name cannot be read, the checkout that
/// takes the directory of a lent file away fails. Then it goes through, and the
/// other name has the bytes.
#[test]
fn a_lent_file_keeps_its_bytes_for_a_name_that_could_not_be_read() {
    let m = with_rules("*.o\ntarget/\n");
    m.mkdir("target");
    m.write("target/a", b"object");
    m.link("target/a", "src/x.o").unwrap();
    let (ino, fh, _) = lend(&m, "target/a");
    m.fs.release(owner(), ino, fh).unwrap();
    let cas = m.env.cas.clone();
    cas.inject_error_at(Rpc::ReadTree, "src", VfsError::unavailable("it is down"));
    let src = cas.insert_tree(vec![file("lib.rs", cas.insert_file(b"lib"))]);
    let tree = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\ntarget/\n")),
        tree("src", src),
        file("target", cas.insert_file(b"a file now")),
    ]);
    let root = m.env.overlay.root_tree_id();
    let m = m.restart(root);
    assert_eq!(m.read("target/a"), b"object");
    let generation = m.env.overlay.current_generation();
    m.handler().checkout(&tree, Some(generation)).unwrap_err();
    assert_eq!(m.read("target/a"), b"object");
    cas.clear_error(Rpc::ReadTree);
    std::thread::sleep(Duration::from_millis(1100));
    m.handler().checkout(&tree, Some(generation)).unwrap();
    assert_eq!(m.read("target"), b"a file now");
    assert_eq!(m.read("src/x.o"), b"object");
}

/// Nobody closes a file that is not open, so it would be held for ever.
#[test]
fn a_file_is_lent_only_while_it_is_open() {
    let m = with_rules("*.o\n");
    m.write("a.o", b"v1");
    let (ino, flags) = (m.ino("a.o"), OpenFlags::new(libc::O_RDWR));
    assert!(m.fs.backing_file(owner(), ino, flags).is_none());
    let (_, first, _) = lend(&m, "a.o");
    // Served through jjfsd's own way, or lent, too: the last close ends it.
    let second = m.fs.open(owner(), ino, flags).unwrap().fh;
    m.fs.release(owner(), ino, first).unwrap();
    assert!(m.env.overlay.classifier().is_held(ino));
    m.fs.release(owner(), ino, second).unwrap();
    assert!(!m.env.overlay.classifier().is_held(ino));
}

/// An exchange, too, may not make a rule file of what the kernel writes to.
#[test]
fn a_lent_file_does_not_become_a_rule_file_by_an_exchange() {
    let m = with_rules("*.o\nsub/\n");
    m.mkdir("sub");
    m.write("sub/a", b"b\n");
    m.write("sub/.gitignore", b"# nothing\n");
    let exchange = || {
        let (dir, flags) = (m.ino("sub"), RenameFlags::new(libc::RENAME_EXCHANGE));
        let names = ["a".as_ref(), ".gitignore".as_ref()];
        m.fs.rename(owner(), dir, names[0], dir, names[1], flags)
    };
    let (ino, fh, lent) = lend(&m, "sub/a");
    assert_eq!(exchange().unwrap_err().errno(), libc::EBUSY);
    lent.write_all_at(b"c\n", 0).unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
    exchange().unwrap();
    assert_eq!(m.read("sub/.gitignore"), b"c\n");
}

/// The mapping of a lent file stays when an exchange makes it a rule file. The
/// default jjfsd has this at the root, where ours has no exchange.
#[test]
fn rules_that_an_exchange_brought_and_a_mapping_changes_count_at_once() {
    let m = with_rules("*.tmp\nsub/.gitignore\n");
    m.mkdir("sub");
    m.write("sub/rules.tmp", b"*.a\n");
    m.write("sub/.gitignore", b"# nothing\n");
    let (ino, fh, mapping) = lend(&m, "sub/rules.tmp");
    m.fs.release(owner(), ino, fh).unwrap();
    let (dir, flags) = (m.ino("sub"), RenameFlags::new(libc::RENAME_EXCHANGE));
    let names = ["rules.tmp".as_ref(), ".gitignore".as_ref()];
    let exchanged = m.fs.rename(owner(), dir, names[0], dir, names[1], flags);
    exchanged.unwrap();
    let reported = || {
        let entries = m.handler().snapshot().unwrap().entries;
        let paths = entries.into_iter().map(|entry| entry.repo_path);
        paths.collect::<Vec<_>>()
    };
    m.write("sub/early.a", b"a");
    assert_eq!(reported(), [""; 0]);
    mapping.write_all_at(b"*.b\n", 0).unwrap();
    m.write("sub/later.b", b"b");
    assert_eq!(reported(), ["sub/early.a"]);
}

/// The kernel serves every handle of a lent file, so jjfsd could not refuse the
/// writes of a new one later.
#[test]
fn a_lent_file_is_not_opened_for_writing_while_the_mount_is_read_only() {
    let m = with_rules("*.o\n");
    m.write("a.o", b"v1");
    m.write("b.o", b"v1");
    let (ino, first, _) = lend(&m, "a.o");
    let [reads, writes, both] = [libc::O_RDONLY, libc::O_WRONLY, libc::O_RDWR].map(OpenFlags::new);
    let handler = m.handler();
    handler.set_read_only(true);
    for flags in [writes, both] {
        let refused = m.fs.open(owner(), ino, flags).unwrap_err();
        assert_eq!(refused.errno(), libc::EROFS, "{flags:?}");
    }
    // A reader shares the loan, as the kernel mixes no two ways to a file.
    let reader = m.fs.open(owner(), ino, reads).unwrap().fh;
    assert!(m.fs.backing_file(owner(), ino, reads).is_some());
    // Nothing is lent anew, so jjfsd refuses the writes to it.
    let other = m.ino("b.o");
    let own = m.fs.open(owner(), other, both).unwrap().fh;
    assert!(m.fs.backing_file(owner(), other, both).is_none());
    assert!(!m.env.overlay.classifier().is_held(other));
    let refused = m.fs.write(owner(), other, own, 0, b"v2").unwrap_err();
    assert_eq!(refused.errno(), libc::EROFS);
    m.fs.release(owner(), other, own).unwrap();
    // It ends with the last handle, whichever that is.
    m.fs.release(owner(), ino, first).unwrap();
    assert!(m.env.overlay.classifier().is_held(ino));
    m.fs.release(owner(), ino, reader).unwrap();
    assert!(!m.env.overlay.classifier().is_held(ino));
    handler.set_read_only(false);
    let (_, fh, _) = lend(&m, "a.o");
    m.fs.release(owner(), ino, fh).unwrap();
}
