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

//! FUSE passthrough for overlay files, at the seam the adapter uses
//! (`Filesystem::supports_passthrough` and `Filesystem::backing_file`): only
//! overlay files are offered, and a file the kernel writes to directly keeps
//! every byte whatever its class does meanwhile.
//!
//! The rule every test checks: a write is never lost. A passthrough handle
//! bypasses jjfsd, so while one is open the file stays an overlay file (never
//! snapshotted, never retired by a checkout) and each change of its class is
//! deferred to the handle's last release, which then raises the dirty signal.
//! A visible conflict (an error) is acceptable; silent loss is not.
//!
//! "A passthrough handle is open" is modelled as the adapter does it: `open`,
//! then `backing_file`, then the test writes to the returned file itself.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::fs::File;
use std::os::unix::fs::FileExt as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;

use async_trait::async_trait;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::BackingScope;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::types::RenameFlags;
use jjfsd::cas::CasClient;
use jjfsd::cas::FileId;
use jjfsd::cas::HelloInfo;
use jjfsd::cas::SymlinkId;
use jjfsd::cas::TreeId;
use jjfsd::cas::TreePage;
use jjfsd::cas::WorkspaceInfo;
use jjfsd::cas::WorkspaceRef;
use jjfsd::control::ChangedEntryKind;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use jjfsd::overlay::OVERLAY_DIR_NAME;
use tokio::io::AsyncRead;
use write_support::owner;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::tree;

/// A mount whose root `.gitignore` holds `rules`, committed: snapshotted and
/// checked out, so later snapshots show only what a test does next.
fn mount_with_rules(rules: &str) -> Mount {
    let mut m = Mount::fixture();
    m.write(".gitignore", rules.as_bytes());
    let outcome = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(&root_with(&m, rules, &[]), Some(outcome.snapshot_gen))
        .unwrap();
    m.env.drain_signals();
    m
}

/// A passthrough handle as the adapter makes one: opened, then offered a
/// backing file, which the test writes to directly.
struct Held {
    ino: INodeNo,
    fh: FileHandle,
    file: File,
}

fn hold(m: &Mount, path: &str) -> Held {
    let ino = m.ino(path);
    let flags = OpenFlags::new(libc::O_RDWR);
    let opened = m.fs.open(owner(), ino, flags).unwrap();
    let backing =
        m.fs.backing_file(owner(), ino, flags)
            .unwrap_or_else(|| panic!("{path} is an overlay file and must be offered"));
    assert_eq!(backing.scope, BackingScope::Overlay);
    Held {
        ino,
        fh: opened.fh,
        file: backing.file,
    }
}

impl Held {
    /// Replaces the whole content, as a program writing straight to the
    /// backing file does.
    fn put(&self, bytes: &[u8]) {
        self.file.set_len(0).unwrap();
        self.file.write_all_at(bytes, 0).unwrap();
    }

    fn release(self, m: &Mount) {
        m.fs.release(owner(), self.ino, self.fh).unwrap();
    }
}

fn snapshot_files(m: &Mount) -> Vec<(String, FileId)> {
    m.handler()
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|entry| match entry.kind {
            ChangedEntryKind::File { file_id, .. } => Some((entry.repo_path, file_id)),
            _ => None,
        })
        .collect()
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

/// The snapshot reports `path` with exactly `bytes`.
fn assert_snapshots(m: &Mount, path: &str, bytes: &[u8]) {
    let files = snapshot_files(m);
    let id = m.env.cas.insert_file(bytes);
    assert!(
        files.iter().any(|(p, i)| p == path && *i == id),
        "{path} with {:?} is not in the snapshot: {files:?}",
        String::from_utf8_lossy(bytes)
    );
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

fn overlay_files(m: &Mount) -> usize {
    std::fs::read_dir(m.env.state_dir.path().join(OVERLAY_DIR_NAME).join("data"))
        .map_or(0, |entries| entries.count())
}

/// The committed root of the fixture with the rule file `rules` and `extra`
/// root files.
fn root_with(m: &Mount, rules: &str, extra: &[(&str, &[u8])]) -> TreeId {
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let mut entries = vec![
        file(".gitignore", cas.insert_file(rules.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        write_support_dirs::symlink("link", cas.insert_symlink("a.txt")),
    ];
    for (name, bytes) in extra {
        entries.push(file(name, cas.insert_file(bytes)));
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    cas.insert_tree(entries)
}

// ------------------------------------------------------------ what is offered

#[test]
fn jjfsd_asks_for_passthrough() {
    let m = Mount::fixture();
    assert!(m.fs.supports_passthrough());
}

#[test]
fn an_overlay_file_is_backed_by_its_data_file() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"through jjfsd");
    let held = hold(&m, "a.o");
    // The backing file holds exactly the bytes the mount shows, and what is
    // written to it is what the mount then shows.
    let mut seen = vec![0; 32];
    let n = held.file.read_at(&mut seen, 0).unwrap();
    assert_eq!(&seen[..n], b"through jjfsd");
    held.put(b"straight to disk");
    assert_eq!(m.read("a.o"), b"straight to disk");
    held.release(&m);
    assert_eq!(overlay_files(&m), 1, "the overlay's own file, no copy");
}

#[test]
fn a_new_overlay_file_is_offered_to_the_create_that_made_it() {
    let m = mount_with_rules("*.o\n");
    let flags = OpenFlags::new(libc::O_RDWR);
    let parent = m.ino("");
    let (attr, opened) =
        m.fs.create(owner(), parent, "fresh.o".as_ref(), 0o100644, 0o022, flags)
            .unwrap();
    let backing =
        m.fs.backing_file(owner(), attr.ino, flags)
            .expect("a new overlay file is offered");
    assert_eq!(backing.scope, BackingScope::Overlay);
    // Created empty and never written through jjfsd: the file exists now.
    backing.file.write_all_at(b"first bytes", 0).unwrap();
    assert_eq!(m.fs.getattr(owner(), attr.ino, None).unwrap().size, 11);
    m.fs.release(owner(), attr.ino, opened.fh).unwrap();
    assert_eq!(m.read("fresh.o"), b"first bytes");
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
}

#[test]
fn nothing_but_an_overlay_file_is_offered() {
    let m = mount_with_rules("*.o\ntarget/\n");
    m.write("dirty.txt", b"not ignored: dirty");
    m.mkdir("target");
    m.write("target/app.o", b"overlay");
    m.symlink("target/link.o", "app.o");
    m.write(
        "target/.gitignore",
        b"# rule file in an ignored directory\n",
    );
    let flags = OpenFlags::new(libc::O_RDWR);
    let offered = |path: &str| {
        let ino = m.ino(path);
        let kind = m.fs.getattr(owner(), ino, None).unwrap().kind;
        if kind == core_vfs_reimpl::types::FileType::RegularFile {
            let opened = m.fs.open(owner(), ino, flags).unwrap();
            let backing = m.fs.backing_file(owner(), ino, flags);
            m.fs.release(owner(), ino, opened.fh).unwrap();
            backing.is_some()
        } else {
            m.fs.backing_file(owner(), ino, flags).is_some()
        }
    };
    assert!(offered("target/app.o"), "an overlay file is");
    assert!(!offered("a.txt"), "a tracked clean file never is");
    assert!(!offered("dirty.txt"), "a dirty file never is");
    assert!(!offered("link"), "a tracked symlink never is");
    assert!(!offered("target/link.o"), "an overlay symlink never is");
    assert!(!offered("target"), "an overlay directory never is");
    assert!(!offered("src"), "a tracked directory never is");
    assert!(
        !offered("target/.gitignore"),
        "a rule file never is: writes to it must reach the classifier"
    );
}

// ----------------------------------------------------------------- attributes

#[test]
fn attributes_follow_writes_that_bypass_jjfsd() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"seed");
    let held = hold(&m, "a.o");
    let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    m.fs.setattr(
        owner(),
        held.ino,
        Some(held.fh),
        SetAttrRequest {
            mtime: Some(long_ago),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        m.fs.getattr(owner(), held.ino, None).unwrap().mtime,
        long_ago
    );

    held.put(b"a good deal longer than the seed");
    let attr = m.fs.getattr(owner(), held.ino, None).unwrap();
    assert_eq!(attr.size, 32, "the size is the backing file's");
    assert!(
        attr.mtime > long_ago,
        "the mtime is the backing file's: {:?}",
        attr.mtime
    );
    assert!(attr.ctime >= attr.mtime);
    let seen = attr.mtime;
    held.release(&m);
    // Once released, jjfsd's own record of the times must not be older.
    let attr = m.fs.getattr(owner(), m.ino("a.o"), None).unwrap();
    assert_eq!(attr.size, 32);
    assert_eq!(attr.mtime, seen, "a release never takes the mtime back");
}

/// A mapping stores into the file after its last handle is gone. What the
/// release recorded is out of date then, and a build tool that trusts it would
/// take a new output for the old one.
#[test]
fn attributes_follow_a_store_through_a_mapping_after_the_release() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"seed");
    let held = hold(&m, "a.o");
    held.put(b"one!");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let ino = m.ino("a.o");
    let before = m.fs.getattr(owner(), ino, None).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    mapping.write_all_at(b"two!", 0).unwrap();
    let backing = mapping.metadata().unwrap().modified().unwrap();
    assert!(backing > before.mtime);
    let after = m.fs.getattr(owner(), ino, None).unwrap();
    assert_eq!(after.mtime, backing);
    assert!(after.ctime > before.ctime);
    // A time that a program sets counts from then on, an older one too.
    let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let changes = SetAttrRequest {
        mtime: Some(long_ago),
        ..Default::default()
    };
    m.fs.setattr(owner(), ino, None, changes).unwrap();
    let set = m.fs.getattr(owner(), ino, None).unwrap();
    assert_eq!(set.mtime, long_ago);
}

// ---------------------------------------------------- class changes while held

/// A `.gitignore` edit stops ignoring the file while the kernel writes to
/// it. It is not promoted under the handle (the walk would pin and upload
/// bytes that keep changing, and a checkout would retire what it never saw),
/// and the last release makes it a normal entry with its final bytes.
#[test]
fn a_rule_change_does_not_promote_a_file_under_a_handle() {
    let mut m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"v2");
    m.write(".gitignore", b"# nothing is ignored now\n");

    let first = m.handler().snapshot().unwrap();
    let paths: Vec<_> = first.entries.iter().map(|e| e.repo_path.clone()).collect();
    assert_eq!(paths, [".gitignore"], "a.o waits for its handle");

    // More writes, after that snapshot, then a checkout that retires what
    // the snapshot reported.
    held.put(b"v3, written after the snapshot");
    let committed = root_with(&m, "# nothing is ignored now\n", &[]);
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.o"), b"v3, written after the snapshot");
    assert_eq!(overlay_files(&m), 1);

    m.env.drain_signals();
    held.release(&m);
    assert!(
        m.env.drain_signals() > 0,
        "the last release announces the file that was waiting"
    );
    assert_snapshots(&m, "a.o", b"v3, written after the snapshot");
    // And it is an ordinary dirty file from then on.
    m.write("a.o", b"v4 through jjfsd");
    assert_snapshots(&m, "a.o", b"v4 through jjfsd");
}

/// A checkout makes the tree track the file's path while the kernel writes to
/// it.
#[test]
fn a_file_that_a_checkout_makes_tracked_waits_for_its_handle() {
    let m = mount_with_rules("*.o\n");
    m.write("p.o", b"mine");
    let held = hold(&m, "p.o");
    held.put(b"mine, v2");

    let committed = root_with(&m, "*.o\n", &[("p.o", b"the tree's")]);
    m.handler().checkout(&committed, None).unwrap();
    assert_eq!(m.read("p.o"), b"mine, v2", "the bytes on disk win");

    let second = m.handler().snapshot().unwrap();
    assert!(
        second.entries.iter().all(|e| e.repo_path != "p.o"),
        "bytes that are still changing are not uploaded: {:?}",
        second.entries
    );
    held.put(b"mine, v3");
    // Whatever jj commits from that snapshot has no p.o of ours; checking
    // that tree out must not retire the file or give it the tree's bytes.
    m.handler()
        .checkout(&committed, Some(second.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("p.o"), b"mine, v3");
    held.release(&m);
    assert_snapshots(&m, "p.o", b"mine, v3");
}

/// A rename out of an ignored directory into a visible place.
#[test]
fn a_rename_out_of_an_ignored_directory_waits_for_the_handle() {
    let m = mount_with_rules("build/\n");
    m.mkdir("build");
    m.write("build/x.bin", b"one");
    let held = hold(&m, "build/x.bin");
    m.rename("build/x.bin", "x.bin");
    held.put(b"two");

    let snapshot = m.handler().snapshot().unwrap();
    assert!(
        snapshot.entries.iter().all(|e| e.repo_path != "x.bin"),
        "{:?}",
        snapshot.entries
    );
    held.put(b"three");
    m.handler()
        .checkout(&root_with(&m, "build/\n", &[]), Some(snapshot.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("x.bin"), b"three");

    held.release(&m);
    assert_snapshots(&m, "x.bin", b"three");
}

#[test]
fn a_rename_onto_a_tracked_file_waits_for_the_handle() {
    let m = mount_with_rules("build/\n");
    m.mkdir("build");
    m.write("build/x.bin", b"one");
    let held = hold(&m, "build/x.bin");
    m.rename("build/x.bin", "a.txt");
    held.put(b"replacement");
    let during = m.handler().snapshot().unwrap();
    assert!(
        during.entries.iter().all(|e| !matches!(
            (&e.kind, e.repo_path.as_str()),
            (ChangedEntryKind::File { .. }, "a.txt")
        )),
        "bytes that are still changing are not uploaded: {:?}",
        during.entries
    );
    held.put(b"replacement, final");
    held.release(&m);
    assert_snapshots(&m, "a.txt", b"replacement, final");
}

/// A directory renamed out of ignoring takes its files with it; the file
/// under a handle is the one that waits.
#[test]
fn a_file_below_a_directory_that_becomes_visible_waits_for_its_handle() {
    let m = mount_with_rules("build/\n");
    m.mkdir("build");
    m.write("build/x.bin", b"one");
    m.write("build/y.bin", b"free");
    let held = hold(&m, "build/x.bin");
    m.rename("build", "out");
    held.put(b"two");

    let files = snapshot_files(&m);
    assert!(
        files.iter().any(|(p, _)| p == "out/y.bin"),
        "the file without a handle is dirty at once: {files:?}"
    );
    assert!(files.iter().all(|(p, _)| p != "out/x.bin"), "{files:?}");
    held.put(b"three");
    held.release(&m);
    assert_snapshots(&m, "out/x.bin", b"three");
}

/// The tree gets another kind of entry at the path: the overlay file is set
/// aside in `lost-`, which is the same inode, so the bytes still arrive.
#[test]
fn a_file_set_aside_by_a_checkout_keeps_receiving_its_bytes() {
    let m = mount_with_rules("*.o\n");
    m.write("d.o", b"before");
    let first = m.handler().snapshot().unwrap();
    let held = hold(&m, "d.o");
    let inner = m
        .env
        .cas
        .insert_tree(vec![file("inner.txt", m.env.cas.insert_file(b"teammate"))]);
    let cas = &m.env.cas;
    let committed = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        file("a.txt", cas.insert_file(b"alpha")),
        tree("d.o", inner),
    ]);
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("d.o/inner.txt"), b"teammate");
    held.put(b"after the checkout");
    held.release(&m);
    let _ = snapshot_paths(&m);
    assert!(
        lost_bytes(&m).contains(&b"after the checkout".to_vec()),
        "{:?}",
        lost_bytes(&m)
    );
}

/// A held file cannot become a rule file: writes to it would no longer reach
/// the classifier. The rename fails (a visible conflict) and changes nothing.
#[test]
fn a_held_file_cannot_be_renamed_to_a_rule_file() {
    let m = mount_with_rules("build/\n");
    m.mkdir("build");
    m.write("build/x.bin", b"one");
    let held = hold(&m, "build/x.bin");
    let result = m.fs.rename(
        owner(),
        m.ino("build"),
        "x.bin".as_ref(),
        m.ino("build"),
        ".gitignore".as_ref(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    assert_eq!(
        result.unwrap_err().errno(),
        libc::EBUSY,
        "refused while the handle is open"
    );
    assert_eq!(m.list("build"), ["x.bin"]);
    held.put(b"still here");
    held.release(&m);
    assert_eq!(m.read("build/x.bin"), b"still here");
    // Closed, the same rename is fine.
    m.rename("build/x.bin", "build/.gitignore");
}

/// How a file that a program has mapped becomes a `.gitignore`.
#[derive(Clone, Copy, Debug)]
enum Becomes {
    Renamed,
    Exchanged,
}

/// A mount whose rules are `*.a`, in a file that was lent. The descriptor
/// stands for a mapping, which outlives the handle and the rename: a store
/// through it reaches nobody. `None` if this exchange is refused: `by_hand`
/// has one that is not.
fn with_mapped_rules(becomes: Becomes) -> Option<(Mount, File)> {
    let m = mount_with_rules("*.tmp\n");
    m.write("rules.tmp", b"*.a\n");
    let held = hold(&m, "rules.tmp");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let flags = match becomes {
        Becomes::Exchanged => libc::RENAME_EXCHANGE,
        Becomes::Renamed => 0,
    };
    let (root, flags) = (INodeNo::ROOT, RenameFlags::new(flags));
    let (from, to) = ("rules.tmp".as_ref(), ".gitignore".as_ref());
    match m.fs.rename(owner(), root, from, root, to, flags) {
        Err(error) if error.errno() == libc::EXDEV => return None,
        renamed => renamed.unwrap(),
    }
    assert_snapshots(&m, ".gitignore", b"*.a\n");
    Some((m, mapping))
}

/// The rules can change without a request: what is ignored has to follow the
/// bytes, or a snapshot publishes what the user ignores.
#[test]
fn rules_stored_through_an_old_mapping_count_at_once() {
    for becomes in [Becomes::Renamed, Becomes::Exchanged] {
        let Some((m, mapping)) = with_mapped_rules(becomes) else {
            assert!(matches!(becomes, Becomes::Exchanged));
            continue;
        };
        m.write("early.a", b"a");
        m.write("early.b", b"b");
        let paths = snapshot_paths(&m);
        assert!(!paths.contains(&"early.a".to_owned()), "{paths:?}");
        mapping.write_all_at(b"*.b\n", 0).unwrap();
        assert_eq!(m.read(".gitignore"), b"*.b\n");
        m.write("later.a", b"a");
        m.write("later.b", b"b");
        let paths = snapshot_paths(&m);
        let has = |name: &str| paths.contains(&name.to_owned());
        assert!(!has("later.b"), "{becomes:?}, it is ignored: {paths:?}");
        assert!(has("later.a"), "{becomes:?}, it is not ignored: {paths:?}");
        assert!(has("early.a"), "{becomes:?}, nor is this: {paths:?}");
        assert_snapshots(&m, ".gitignore", b"*.b\n");
    }
}

/// Nothing else happens in between that would make a snapshot look.
#[test]
fn a_snapshot_finds_rules_stored_through_an_old_mapping() {
    for becomes in [Becomes::Renamed, Becomes::Exchanged] {
        let Some((m, mapping)) = with_mapped_rules(becomes) else {
            assert!(matches!(becomes, Becomes::Exchanged));
            continue;
        };
        m.write("one.a", b"a");
        assert!(!snapshot_paths(&m).contains(&"one.a".to_owned()));
        mapping.write_all_at(b"*.b\n", 0).unwrap();
        let paths = snapshot_paths(&m);
        assert!(
            paths.contains(&"one.a".to_owned()),
            "{becomes:?}: {paths:?}"
        );
        // And back.
        mapping.write_all_at(b"*.c\n", 0).unwrap();
        m.write("one.c", b"c");
        mapping.write_all_at(b"*.d\n", 0).unwrap();
        let paths = snapshot_paths(&m);
        assert!(
            paths.contains(&"one.c".to_owned()),
            "{becomes:?}: {paths:?}"
        );
    }
}

/// The mapping outlives jjfsd as well, and the next one knows only that the
/// state directory has lent files.
#[test]
fn rules_stored_through_a_mapping_older_than_a_restart_count() {
    for renamed_first in [true, false] {
        // Only an ignored file comes back with the same bytes file.
        let rules = match renamed_first {
            true => "*.tmp\nsub/.gitignore\n",
            false => "*.tmp\n",
        };
        let m = mount_with_rules(rules);
        m.mkdir("sub");
        m.write("sub/rules.tmp", b"*.a\n");
        let held = hold(&m, "sub/rules.tmp");
        let mapping = held.file.try_clone().unwrap();
        held.release(&m);
        if renamed_first {
            m.rename("sub/rules.tmp", "sub/.gitignore");
        }
        let root = m.env.overlay.root_tree_id();
        let m = m.restart(root);
        if !renamed_first {
            m.rename("sub/rules.tmp", "sub/.gitignore");
        }
        assert_eq!(m.read("sub/.gitignore"), b"*.a\n");
        let reported = || {
            let mut paths = snapshot_paths(&m);
            paths.retain(|path| path != "sub/.gitignore");
            paths
        };
        reported();
        m.write("sub/early.a", b"a");
        assert_eq!(reported(), [""; 0], "{renamed_first}");
        mapping.write_all_at(b"*.b\n", 0).unwrap();
        m.write("sub/later.b", b"b");
        assert_eq!(reported(), ["sub/early.a"], "{renamed_first}");
    }
}

/// An unlinked file keeps its data file for as long as the handle lives.
#[test]
fn an_unlinked_file_keeps_its_data_while_the_handle_is_open() {
    let m = mount_with_rules("build/\n");
    m.mkdir("build");
    m.write("build/x.bin", b"one");
    let held = hold(&m, "build/x.bin");
    m.unlink("build/x.bin");
    let _ = snapshot_paths(&m);
    assert_eq!(overlay_files(&m), 1, "still open, so still stored");
    held.put(b"written after the unlink");
    let mut seen = vec![0; 64];
    let n = held.file.read_at(&mut seen, 0).unwrap();
    assert_eq!(&seen[..n], b"written after the unlink");
    held.release(&m);
    let _ = snapshot_paths(&m);
    assert_eq!(overlay_files(&m), 0, "closed, the next snapshot deletes it");
}

/// A restart brings the file back with the bytes the kernel wrote; nothing
/// about a registration is stored.
#[test]
fn a_restart_keeps_what_passthrough_wrote() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"seed");
    let held = hold(&m, "a.o");
    held.put(b"written behind jjfsd's back");
    let root = m.env.overlay.root_tree_id();
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"written behind jjfsd's back");
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
    // The file is offered again, to a new handle of the new session.
    let again = hold(&m, "a.o");
    again.release(&m);
}

/// While a rename onto a tracked path waits for the handle, the committed
/// file is neither reported deleted (a commit from that snapshot would record
/// a deletion that did not happen) nor replaced by bytes still changing.
#[test]
fn a_waiting_file_over_a_tracked_path_never_reports_the_path_deleted() {
    let m = mount_with_rules("build/\n");
    m.mkdir("build");
    m.write("build/x.bin", b"one");
    let held = hold(&m, "build/x.bin");
    m.rename("build/x.bin", "a.txt");
    held.put(b"replacement");
    let during = m.handler().snapshot().unwrap();
    assert!(
        during.entries.iter().all(|e| e.repo_path != "a.txt"),
        "the base entry stands until the handle closes: {:?}",
        during.entries
    );
    held.put(b"replacement, final");
    held.release(&m);
    assert_snapshots(&m, "a.txt", b"replacement, final");
}

// ------------------------------------------------- a data file that moved

/// A jjfsd-side truncate or write of a held file acts on the open data file,
/// not on the path it had, which a checkout may have vacated.
#[test]
fn jjfsd_side_changes_of_a_set_aside_held_file_reach_its_data_file() {
    let m = mount_with_rules("*.o\n");
    m.write("d.o", b"before the checkout");
    let first = m.handler().snapshot().unwrap();
    let held = hold(&m, "d.o");
    let cas = &m.env.cas;
    let inner = cas.insert_tree(vec![file("inner.txt", cas.insert_file(b"teammate"))]);
    let committed = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        file("a.txt", cas.insert_file(b"alpha")),
        tree("d.o", inner),
    ]);
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    let attr =
        m.fs.setattr(
            owner(),
            held.ino,
            Some(held.fh),
            SetAttrRequest {
                size: Some(6),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(attr.size, 6);
    m.fs.write(owner(), held.ino, held.fh, 6, b"+more").unwrap();
    let mut seen = vec![0; 64];
    let n = held.file.read_at(&mut seen, 0).unwrap();
    assert_eq!(&seen[..n], b"before+more");
    assert_eq!(m.fs.getattr(owner(), held.ino, None).unwrap().size, 11);
    held.release(&m);
    assert!(
        lost_bytes(&m).contains(&b"before+more".to_vec()),
        "{:?}",
        lost_bytes(&m)
    );
}

/// An fsync or a times-only setattr of a held file whose data file a checkout
/// set aside acts on the open data file: the fsync succeeds and the times
/// are the data file's, and no empty data file appears under the old name.
#[test]
fn fsync_and_times_of_a_set_aside_held_file_use_its_data_file() {
    let m = mount_with_rules("*.o\n");
    m.write("d.o", b"before the checkout");
    let first = m.handler().snapshot().unwrap();
    let held = hold(&m, "d.o");
    let cas = &m.env.cas;
    let inner = cas.insert_tree(vec![file("inner.txt", cas.insert_file(b"teammate"))]);
    let committed = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        file("a.txt", cas.insert_file(b"alpha")),
        tree("d.o", inner),
    ]);
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    m.fs.write(owner(), held.ino, held.fh, 0, b"BEFORE")
        .unwrap();
    m.fs.fsync(owner(), held.ino, held.fh, false).unwrap();
    m.fs.fsync(owner(), held.ino, held.fh, true).unwrap();
    let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    m.fs.setattr(
        owner(),
        held.ino,
        Some(held.fh),
        SetAttrRequest {
            mtime: Some(long_ago),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        held.file.metadata().unwrap().modified().unwrap(),
        long_ago,
        "the times went to the open data file"
    );
    assert_eq!(
        overlay_files(&m),
        0,
        "no stray data file under the old name"
    );
    held.release(&m);
    assert_eq!(overlay_files(&m), 0);
    assert!(
        lost_bytes(&m).contains(&b"BEFORE the checkout".to_vec()),
        "{:?}",
        lost_bytes(&m)
    );
}

// --------------------------------------------- an offer the kernel declined

/// The adapter tells the backend when an offered file was not used (the kernel
/// refused it): nothing writes behind jjfsd's back, so nothing waits.
#[test]
fn a_declined_offer_releases_the_hold() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let ino = m.ino("a.o");
    let flags = OpenFlags::new(libc::O_RDWR);
    let opened = m.fs.open(owner(), ino, flags).unwrap();
    assert!(m.fs.backing_file(owner(), ino, flags).is_some());
    m.fs.backing_file_unused(owner(), ino);
    m.write(".gitignore", b"# nothing\n");
    // Promoted at once, though the (normal) handle is still open.
    assert_snapshots(&m, "a.o", b"v1");
    m.fs.write(owner(), ino, opened.fh, 0, b"v2").unwrap();
    assert_snapshots(&m, "a.o", b"v2");
    m.fs.release(owner(), ino, opened.fh).unwrap();
}

/// A second open of an inode on passthrough joins the registration: it is
/// offered the file again and uses it (the adapter reports nothing unused),
/// and the hold lasts until the last handle of the inode is gone.
#[test]
fn a_second_open_joining_a_registration_keeps_the_hold_to_the_last_release() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let first = hold(&m, "a.o");
    let second = hold(&m, "a.o");
    m.write(".gitignore", b"# nothing\n");
    // The first handle goes; the inode still has one, so no release yet.
    m.fs.release(owner(), first.ino, first.fh).unwrap();
    second.put(b"v2");
    let paths = snapshot_paths(&m);
    assert!(!paths.contains(&"a.o".to_owned()), "{paths:?}");
    second.release(&m);
    assert_snapshots(&m, "a.o", b"v2");
}

// ------------------------------------------- stores through a mapping

/// A program maps the file MAP_SHARED, closes its fd and keeps storing
/// through the mapping (linkers do this). With FUSE passthrough the kernel's
/// mmap swaps the mapping's file to the backing file (`backing_file_mmap`),
/// so the FUSE file is released (and jjfsd drops the hold) while stores into
/// the data file go on. Modelled by keeping a clone of the backing file past
/// `release`.
#[test]
fn stores_through_a_mapping_after_release_reach_the_next_snapshot() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    // The release announced the waiting file: this snapshot promotes it.
    let first = m.handler().snapshot().unwrap();
    assert!(first.entries.iter().any(|e| e.repo_path == "a.o"));
    mapping.set_len(0).unwrap();
    mapping.write_all_at(b"final bytes", 0).unwrap();
    assert_snapshots(&m, "a.o", b"final bytes");
}

/// Same, with the commit of the first snapshot checked out (jj does this
/// after every snapshot it commits): the bytes stored after the snapshot
/// must survive, and be in the next one.
#[test]
fn stores_through_a_mapping_survive_the_checkout_of_the_snapshot() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let first = m.handler().snapshot().unwrap();
    let committed = root_with(&m, "# nothing is ignored now\n", &[("a.o", b"partial")]);
    mapping.set_len(0).unwrap();
    mapping.write_all_at(b"final bytes", 0).unwrap();
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.o"), b"final bytes");
    assert_snapshots(&m, "a.o", b"final bytes");
}

/// A store that lands after the checkout's check ends in a file somebody can
/// find: a lent file that a checkout retires is set aside in `lost-`, not
/// deleted.
#[test]
fn a_store_after_a_retire_lands_in_lost_not_in_a_deleted_file() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"committed bytes");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let first = m.handler().snapshot().unwrap();
    let committed = root_with(
        &m,
        "# nothing is ignored now\n",
        &[("a.o", b"committed bytes")],
    );
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    // Retired: nothing changed since the snapshot, so jj's tree is the file.
    assert_eq!(m.read("a.o"), b"committed bytes");
    mapping.write_all_at(b"LATE STORE!!!!!", 0).unwrap();
    assert!(
        lost_bytes(&m).contains(&b"LATE STORE!!!!!".to_vec()),
        "{:?}",
        lost_bytes(&m)
    );
}

/// A file that was never lent to the kernel is retired as before: deleted.
#[test]
fn a_file_never_lent_is_retired_and_deleted_as_before() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let first = m.handler().snapshot().unwrap();
    assert_eq!(overlay_files(&m), 1);
    let committed = root_with(&m, "# nothing is ignored now\n", &[("a.o", b"v1")]);
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.o"), b"v1");
    assert_eq!(overlay_files(&m), 0, "the data file is deleted");
    assert!(lost_bytes(&m).is_empty(), "{:?}", lost_bytes(&m));
}

/// The data file of a lent file is never replaced (the old scheme copied it
/// away when a write followed a snapshot's pin), so a mapping keeps naming it.
#[test]
fn a_mapping_still_names_the_file_after_a_snapshot_and_a_write() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let _ = m.handler().snapshot().unwrap();
    m.write("a.o", b"written through jjfsd");
    mapping.write_all_at(b"MAPPED", 0).unwrap();
    assert_eq!(m.read("a.o"), b"MAPPEDn through jjfsd");
}

// ---------------------------------------------------- a declined offer

/// Without CAP_SYS_ADMIN (the normal case) a declined offer must leave the
/// file as it was: its mtime must not go back.
#[test]
fn a_declined_offer_does_not_take_the_mtime_back() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"seed");
    let root = m.env.overlay.root_tree_id();
    std::thread::sleep(Duration::from_millis(50));
    let m = m.restart(root);
    let ino = m.ino("a.o");
    let before = m.fs.getattr(owner(), ino, None).unwrap().mtime;
    let flags = OpenFlags::new(libc::O_RDONLY);
    let opened = m.fs.open(owner(), ino, flags).unwrap();
    assert!(m.fs.backing_file(owner(), ino, flags).is_some());
    m.fs.backing_file_unused(owner(), ino);
    let after = m.fs.getattr(owner(), ino, None).unwrap().mtime;
    m.fs.release(owner(), ino, opened.fh).unwrap();
    assert!(after >= before, "mtime went back: {before:?} -> {after:?}");
}

/// Creating an overlay file already makes its (empty) data file, ahead of any
/// write. Offering that file for passthrough and declining the offer adds no
/// data file, and does not make the file count as lent.
#[test]
fn a_declined_offer_of_a_new_file_adds_no_data_file() {
    let m = mount_with_rules("*.o\n");
    let flags = OpenFlags::new(libc::O_RDWR);
    let (attr, opened) =
        m.fs.create(
            owner(),
            m.ino(""),
            "fresh.o".as_ref(),
            0o100644,
            0o022,
            flags,
        )
        .unwrap();
    let before_offer = overlay_files(&m);
    assert!(m.fs.backing_file(owner(), attr.ino, flags).is_some());
    assert_eq!(
        overlay_files(&m),
        before_offer,
        "the offer added a data file"
    );
    m.fs.backing_file_unused(owner(), attr.ino);
    assert_eq!(
        overlay_files(&m),
        before_offer,
        "the decline added a data file"
    );
    m.fs.release(owner(), attr.ino, opened.fh).unwrap();
    // Never lent: promoted and retired, its data file is deleted, not kept.
    m.write("fresh.o", b"bytes");
    m.write(".gitignore", b"# nothing\n");
    let first = m.handler().snapshot().unwrap();
    let committed = root_with(&m, "# nothing\n", &[("fresh.o", b"bytes")]);
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    assert!(lost_bytes(&m).is_empty(), "{:?}", lost_bytes(&m));
}

// ------------------------------------------ what the content says, not a stamp

/// A checkout that REMOVES a committed lent file (the new tree lacks it)
/// deletes its data file (orphan cleanup), where a retire would set it aside.
#[test]
fn a_checkout_that_removes_a_lent_file_sets_it_aside() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"committed bytes");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let first = m.handler().snapshot().unwrap();
    let without = root_with(&m, "# nothing is ignored now\n", &[]);
    m.handler()
        .checkout(&without, Some(first.snapshot_gen))
        .unwrap();
    mapping.write_all_at(b"LATE STORE!!!!!", 0).unwrap();
    assert!(
        lost_bytes(&m).contains(&b"LATE STORE!!!!!".to_vec()),
        "late store went to a deleted inode: lost={:?}",
        lost_bytes(&m)
    );
}

/// A file the user unlinks is deleted, lent or not (the base deletes the bytes
/// of a gone file): no entry is left for a late store to be lost from, and a
/// set-aside of every deleted build output would fill the disk.
#[test]
fn an_unlinked_lent_file_is_deleted_not_set_aside() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"written by the kernel");
    held.release(&m);
    m.unlink("a.o");
    let _ = snapshot_paths(&m);
    assert_eq!(overlay_files(&m), 0);
    assert!(lost_bytes(&m).is_empty(), "{:?}", lost_bytes(&m));
}

/// A checkout that removes a committed lent file while a handle is open: the
/// handle's close makes the file gone, and the file must go to `lost-`, not be
/// deleted (the user did not delete it, and a mapping may still store to it).
#[test]
fn a_lent_file_a_checkout_removed_under_an_open_handle_is_set_aside_at_close() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"committed bytes");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let first = m.handler().snapshot().unwrap();
    // A plain open that outlives the checkout.
    let ino = m.ino("a.o");
    let reader =
        m.fs.open(owner(), ino, OpenFlags::new(libc::O_RDONLY))
            .unwrap();
    let without = root_with(&m, "# nothing is ignored now\n", &[]);
    m.handler()
        .checkout(&without, Some(first.snapshot_gen))
        .unwrap();
    m.fs.release(owner(), ino, reader.fh).unwrap();
    mapping.write_all_at(b"LATE STORE!!!!!", 0).unwrap();
    assert!(
        lost_bytes(&m).contains(&b"LATE STORE!!!!!".to_vec()),
        "late store went to a deleted inode: lost={:?}",
        lost_bytes(&m)
    );
}

/// A same-size store in the same ctime tick as the snapshot's stamp is not
/// seen: the checkout retires the file and the visible file shows the older
/// committed bytes, the final ones only in lost-.
#[test]
fn a_same_tick_store_after_the_pin_is_kept_dirty() {
    for attempt in 0..200 {
        let m = mount_with_rules("*.o\n");
        m.write("a.o", b"v1");
        let held = hold(&m, "a.o");
        held.put(b"committed bytes");
        m.write(".gitignore", b"# nothing is ignored now\n");
        let mapping = held.file.try_clone().unwrap();
        held.release(&m);
        let first = m.handler().snapshot().unwrap();
        let before = mapping.metadata().unwrap();
        mapping.write_all_at(b"FINAL BYTES!!!!", 0).unwrap();
        let after = mapping.metadata().unwrap();
        use std::os::unix::fs::MetadataExt as _;
        // Where the filesystem has coarse timestamps the store can land in
        // the same tick as the snapshot's; where it has fine ones (multigrain
        // timestamps) it never does, and the last attempt asserts the same
        // thing without that precondition: the content decides, not the time.
        if (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
            && attempt < 199
        {
            continue;
        }
        eprintln!("same tick reached at attempt {attempt}");
        let committed = root_with(
            &m,
            "# nothing is ignored now\n",
            &[("a.o", b"committed bytes")],
        );
        m.handler()
            .checkout(&committed, Some(first.snapshot_gen))
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&m.read("a.o")),
            "FINAL BYTES!!!!",
            "visible file reverted; lost={:?}",
            lost_bytes(&m)
                .iter()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .collect::<Vec<_>>()
        );
        return;
    }
    unreachable!("the last attempt always asserts");
}

/// The same with a real shared mapping: stores to an already-dirty page take
/// no write fault, so they change no ctime.
#[test]
fn stores_to_a_dirty_mapped_page_are_kept_dirty() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(&[b'a'; 4096]);
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    use std::os::fd::AsRawFd as _;
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            4096,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            mapping.as_raw_fd(),
            0,
        )
    } as *mut u8;
    assert_ne!(ptr as *mut libc::c_void, libc::MAP_FAILED);
    unsafe { *ptr = b'b' };
    held.release(&m);
    let first = m.handler().snapshot().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    use std::os::unix::fs::MetadataExt as _;
    let before = mapping.metadata().unwrap();
    unsafe { *ptr.add(1) = b'c' };
    let after = mapping.metadata().unwrap();
    eprintln!(
        "ctime changed by the mapped store: {}",
        (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
    );
    let mut committed_bytes = vec![b'a'; 4096];
    committed_bytes[0] = b'b';
    let committed = root_with(
        &m,
        "# nothing is ignored now\n",
        &[("a.o", &committed_bytes)],
    );
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    let seen = m.read("a.o");
    unsafe { libc::munmap(ptr as *mut libc::c_void, 4096) };
    assert_eq!(&seen[..2], b"bc", "visible file lost the mapped store");
}

/// A second snapshot re-stamps the file without a new generation, so a
/// checkout that keeps entries after the FIRST snapshot retires bytes the
/// second one saw changed (a non-lent file would have a newer generation).
#[test]
fn a_change_seen_only_by_a_later_snapshot_keeps_a_new_generation() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let first = m.handler().snapshot().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    mapping.set_len(0).unwrap();
    mapping.write_all_at(b"final bytes", 0).unwrap();
    let _second = m.handler().snapshot().unwrap();
    let committed = root_with(&m, "# nothing is ignored now\n", &[("a.o", b"partial")]);
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&m.read("a.o")),
        "final bytes",
        "lost={:?}",
        lost_bytes(&m)
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect::<Vec<_>>()
    );
}

/// A store through a mapping lands while the second snapshot copies the file:
/// after the look for unseen changes, before the copy. The copy has it, so the
/// file is not what the first snapshot reported any more, and the checkout of
/// that one must keep it.
#[test]
fn a_store_between_the_look_and_the_copy_of_a_pin_keeps_a_new_generation() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let first = m.handler().snapshot().unwrap();
    let stored = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stores = stored.clone();
    m.env.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "pin:looked" {
            mapping.write_all_at(b"PARTIAL", 0).unwrap();
            stores.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    })));
    let _second = m.handler().snapshot().unwrap();
    m.env.overlay.set_test_hook(None);
    assert_eq!(stored.load(std::sync::atomic::Ordering::SeqCst), 1);
    let committed = root_with(&m, "# nothing is ignored now\n", &[("a.o", b"partial")]);
    m.handler()
        .checkout(&committed, Some(first.snapshot_gen))
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&m.read("a.o")), "PARTIAL");
    assert_snapshots(&m, "a.o", b"PARTIAL");
}

/// A data file that cannot be read when a checkout looks at it counts as
/// changed, never as unchanged: what a snapshot saw cannot be vouched for.
#[test]
fn an_unreadable_lent_file_is_kept_dirty_by_a_checkout() {
    use std::os::unix::fs::PermissionsExt as _;
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root reads files whatever their mode");
        return;
    }
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let first = m.handler().snapshot().unwrap();
    mapping.set_len(0).unwrap();
    mapping.write_all_at(b"final bytes", 0).unwrap();
    let data = m.env.state_dir.path().join(OVERLAY_DIR_NAME).join("data");
    let unreadable = |mode| {
        for entry in std::fs::read_dir(&data).unwrap() {
            let path = entry.unwrap().path();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    };
    unreadable(0o000);
    let committed = root_with(&m, "# nothing is ignored now\n", &[("a.o", b"partial")]);
    let result = m.handler().checkout(&committed, Some(first.snapshot_gen));
    unreadable(0o600);
    result.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&m.read("a.o")),
        "final bytes",
        "lost={:?}",
        lost_bytes(&m)
    );
}

// ------------------------------------------------- a pinned file is never lent

/// A `CasClient` that runs a callback when `write_file` is first called: the
/// moment a snapshot uploads, after it released the store lock and pinned
/// what it uploads.
struct UploadHook {
    inner: Arc<FakeCas>,
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[async_trait]
impl CasClient for UploadHook {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        self.inner.hello().await
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        self.inner.list_workspaces().await
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage> {
        self.inner
            .read_tree(workspace, repo_path, tree_id, page_token, page_size)
            .await
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64> {
        self.inner.stat_file(workspace, repo_path, file_id).await
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        self.inner
            .read_file(workspace, repo_path, file_id, offset, length)
            .await
    }

    async fn write_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        length: Option<u64>,
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        let hook = self.hook.lock().unwrap().take();
        if let Some(hook) = hook {
            // FUSE requests come from other threads; this one is the
            // snapshot's.
            std::thread::spawn(hook).join().unwrap();
        }
        self.inner
            .write_file(workspace, repo_path, length, content)
            .await
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        symlink_id: &SymlinkId,
    ) -> VfsResult<String> {
        self.inner
            .read_symlink(workspace, repo_path, symlink_id)
            .await
    }

    async fn write_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        target: &str,
    ) -> VfsResult<SymlinkId> {
        self.inner.write_symlink(workspace, repo_path, target).await
    }
}

/// Scenario: `foo.txt` is dirty and a snapshot is uploading it (its pin is a
/// hard link to the staging file). During the upload it is renamed to the
/// ignored `foo.o`, a walk moves it into the overlay, and the kernel is
/// offered it and writes to it directly. With `truncate`, jjfsd truncates it
/// through its own path first.
///
/// Passing means: the upload carries what `foo.txt` had, the kernel's bytes
/// are in `foo.o` after the close, and nothing is lost.
fn rename_to_ignored_during_upload(truncate: bool) {
    let mut m = mount_with_rules("*.o\n");
    m.write("foo.txt", b"original-content");
    m.env.drain_signals();

    let fs = m.fs.clone();
    let handler = Arc::new(m.handler());
    let during = {
        let handler = handler.clone();
        Box::new(move || {
            fs.rename(
                owner(),
                INodeNo::ROOT,
                "foo.txt".as_ref(),
                INodeNo::ROOT,
                "foo.o".as_ref(),
                core_vfs_reimpl::types::RenameFlags::new(0),
            )
            .unwrap();
            // The walk that moves the renamed file into the overlay.
            handler.has_dirty_entries();
            let ino = fs
                .lookup(owner(), INodeNo::ROOT, "foo.o".as_ref())
                .unwrap()
                .ino;
            let flags = OpenFlags::new(libc::O_RDWR);
            let opened = fs.open(owner(), ino, flags).unwrap();
            let backing = fs.backing_file(owner(), ino, flags);
            if truncate {
                let request = SetAttrRequest {
                    size: Some(0),
                    ..Default::default()
                };
                fs.setattr(owner(), ino, None, request).unwrap();
            }
            match backing {
                // What the kernel does with the offered file.
                Some(backing) => {
                    backing.file.set_len(0).unwrap();
                    backing.file.write_all_at(b"kernel-wrote-ths", 0).unwrap();
                }
                None => {
                    fs.write(owner(), ino, opened.fh, 0, b"kernel-wrote-ths")
                        .unwrap();
                }
            }
            fs.release(owner(), ino, opened.fh).unwrap();
        }) as Box<dyn FnOnce() + Send>
    };
    let client = Arc::new(UploadHook {
        inner: m.env.cas.clone(),
        hook: Mutex::new(Some(during)),
    });
    let outcome = m.handler_with(client).snapshot().unwrap();

    let original = m.env.cas.insert_file(b"original-content");
    assert!(
        outcome.entries.iter().any(|entry| entry.repo_path == "foo.txt"
            && matches!(&entry.kind, ChangedEntryKind::File { file_id, .. } if *file_id == original)),
        "the upload of foo.txt carried bytes it never had: {:?}",
        outcome.entries
    );
    assert_eq!(
        String::from_utf8_lossy(&m.read("foo.o")),
        "kernel-wrote-ths",
        "lost={:?}",
        lost_bytes(&m)
    );
}

#[test]
fn a_file_renamed_to_an_ignored_name_during_its_upload_does_not_share_its_inode_with_the_pin() {
    rename_to_ignored_during_upload(false);
}

#[test]
fn a_truncated_file_renamed_to_an_ignored_name_during_its_upload_keeps_the_kernels_writes() {
    rename_to_ignored_during_upload(true);
}

// ------------------------------------- what a restart assumes was lent

/// Restarts `m`, promotes `a.o` (the rules stop ignoring it), snapshots, and
/// checks out the commit of that snapshot, which retires the file.
fn restart_promote_and_retire(m: Mount, bytes: &[u8]) -> Mount {
    let root = m.env.overlay.root_tree_id();
    let m = m.restart(root);
    m.write(".gitignore", b"# nothing is ignored now\n");
    let snapshot = m.handler().snapshot().unwrap();
    let committed = root_with(&m, "# nothing is ignored now\n", &[("a.o", bytes)]);
    m.handler()
        .checkout(&committed, Some(snapshot.snapshot_gen))
        .unwrap();
    m
}

/// Scenario: a state directory that never lent a file to the kernel (no
/// offer was ever made, as on a mount without the privilege) restarts, and a
/// file of its overlay stops being ignored and is committed.
///
/// Passing means: the file is retired like any other, its data file deleted
/// and nothing moved to `lost-`: nothing was ever lent, so no mapping can
/// write to it.
#[test]
fn a_restart_does_not_count_files_as_lent_when_none_ever_was() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"never lent");
    let m = restart_promote_and_retire(m, b"never lent");
    assert_eq!(m.read("a.o"), b"never lent");
    assert_eq!(overlay_files(&m), 0, "the data file is deleted");
    assert!(lost_bytes(&m).is_empty(), "{:?}", lost_bytes(&m));
}

/// As above for a state directory whose only offer was declined (the kernel
/// refused the registration): nothing was lent either.
#[test]
fn a_restart_does_not_count_files_as_lent_when_every_offer_was_declined() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"declined");
    let ino = m.ino("a.o");
    let flags = OpenFlags::new(libc::O_RDWR);
    let opened = m.fs.open(owner(), ino, flags).unwrap();
    assert!(m.fs.backing_file(owner(), ino, flags).is_some());
    m.fs.backing_file_unused(owner(), ino);
    m.fs.release(owner(), ino, opened.fh).unwrap();
    let m = restart_promote_and_retire(m, b"declined");
    assert_eq!(overlay_files(&m), 0, "the data file is deleted");
    assert!(lost_bytes(&m).is_empty(), "{:?}", lost_bytes(&m));
}

/// A state directory that did lend a file keeps treating its restored files
/// as lent: a mapping made before the restart outlives jjfsd, so its data
/// file is set aside, never deleted.
#[test]
fn a_restart_still_counts_files_as_lent_when_one_was() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"lent once");
    m.write("b.o", b"never opened");
    let held = hold(&m, "a.o");
    held.release(&m);
    let m = restart_promote_and_retire(m, b"lent once");
    assert_eq!(m.read("a.o"), b"lent once");
    assert_eq!(overlay_files(&m), 0, "no data file stays in place");
    assert!(
        lost_bytes(&m).contains(&b"lent once".to_vec()),
        "{:?}",
        lost_bytes(&m)
    );
}

/// A mapping of the ignored `a.o`, made before a restart at which the committed
/// tree has a file at that name, so that what was there shows as an edit of it.
fn restart_over_a_tracked_name() -> (Mount, File) {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let root = root_with(&m, "*.o\n", &[("a.o", b"of the tree")]);
    let m = m.restart(root);
    assert_eq!(m.read("a.o"), b"v1");
    (m, mapping)
}

/// A store after the snapshot is in no commit, so the checkout of that one must
/// keep the file.
#[test]
fn a_store_after_a_restart_over_a_tracked_name_survives_the_checkout() {
    let (m, mapping) = restart_over_a_tracked_name();
    let snapshot = m.handler().snapshot().unwrap();
    mapping.write_all_at(b"v2", 0).unwrap();
    let committed = root_with(&m, "*.o\n", &[("a.o", b"v1")]);
    m.handler()
        .checkout(&committed, Some(snapshot.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.o"), b"v2");
    assert_snapshots(&m, "a.o", b"v2");
}

/// The same after the checkout, which has retired the file.
#[test]
fn a_store_after_a_file_restored_over_a_tracked_name_is_retired_lands_in_lost() {
    let (m, mapping) = restart_over_a_tracked_name();
    let snapshot = m.handler().snapshot().unwrap();
    let committed = root_with(&m, "*.o\n", &[("a.o", b"v1")]);
    m.handler()
        .checkout(&committed, Some(snapshot.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.o"), b"v1");
    mapping.write_all_at(b"v2", 0).unwrap();
    let lost = lost_bytes(&m);
    assert!(lost.contains(&b"v2".to_vec()), "{lost:?}");
}

/// Many restored files that stop being ignored and are committed share one
/// `lost-` directory, not one each.
#[test]
fn files_set_aside_together_share_one_lost_directory() {
    let m = mount_with_rules("*.o\n");
    for name in ["a.o", "b.o", "c.o", "d.o"] {
        m.write(name, name.as_bytes());
    }
    let held = hold(&m, "a.o");
    held.release(&m);
    let root = m.env.overlay.root_tree_id();
    let m = m.restart(root);
    m.write(".gitignore", b"# nothing is ignored now\n");
    let snapshot = m.handler().snapshot().unwrap();
    let committed = root_with(
        &m,
        "# nothing is ignored now\n",
        &[
            ("a.o", b"a.o"),
            ("b.o", b"b.o"),
            ("c.o", b"c.o"),
            ("d.o", b"d.o"),
        ],
    );
    m.handler()
        .checkout(&committed, Some(snapshot.snapshot_gen))
        .unwrap();
    let lost_dirs = std::fs::read_dir(m.env.state_dir.path())
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("lost-")
        })
        .count();
    assert_eq!(lost_bytes(&m).len(), 4, "{:?}", lost_bytes(&m));
    assert_eq!(lost_dirs, 1, "one lost- directory per run");
}

// ------------------------------------------------ digests and times of lent
// files

/// Scenario: a lent file is promoted and snapshotted (its pin records a
/// digest), then edited through jjfsd, snapshotted again, and that snapshot's
/// commit checked out.
///
/// Passing means: nothing is dirty after the checkout, as for a file never
/// lent. A jjfsd edit must not be mistaken for a write the kernel made
/// behind jjfsd's back (the digest of the first pin is stale after it).
#[test]
fn a_jjfsd_edit_of_a_lent_file_is_retired_by_the_checkout_of_its_snapshot() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"# nothing is ignored now\n");
    held.release(&m);
    let _first = m.handler().snapshot().unwrap();
    m.write("a.o", b"edited through jjfsd");
    let second = m.handler().snapshot().unwrap();
    let committed = root_with(
        &m,
        "# nothing is ignored now\n",
        &[("a.o", b"edited through jjfsd")],
    );
    m.handler()
        .checkout(&committed, Some(second.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.o"), b"edited through jjfsd");
    assert_eq!(
        snapshot_paths(&m),
        Vec::<String>::new(),
        "the committed file stays dirty"
    );
}

/// Scenario: a build output written before a restart is opened read-only, as
/// a linker reads an object file, and the kernel takes the offer; nothing
/// writes to it.
///
/// Passing means: opening, reading and closing the file through passthrough
/// leaves its mtime as it was, while held and after the release. A restored
/// file has no record of its times, so the times shown before the offer are
/// the floor, not the clock: make and ninja would rebuild everything.
#[test]
fn reading_an_overlay_file_through_passthrough_keeps_its_mtime() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"object code");
    let root = m.env.overlay.root_tree_id();
    let m = m.restart(root);
    let ino = m.ino("a.o");
    let before = m.fs.getattr(owner(), ino, None).unwrap().mtime;
    std::thread::sleep(Duration::from_millis(50));

    let flags = OpenFlags::new(libc::O_RDONLY);
    let opened = m.fs.open(owner(), ino, flags).unwrap();
    let backing = m.fs.backing_file(owner(), ino, flags).unwrap();
    let mut bytes = [0u8; 11];
    backing.file.read_exact_at(&mut bytes, 0).unwrap();
    let during = m.fs.getattr(owner(), ino, None).unwrap().mtime;
    m.fs.release(owner(), ino, opened.fh).unwrap();
    let after = m.fs.getattr(owner(), ino, None).unwrap().mtime;

    assert_eq!(during, before, "the mtime moved while the file was open");
    assert_eq!(after, before, "the release kept a new mtime");
}

// ------------------------------------------------------------ pins of lent
// files

/// Scenario: a lent file is promoted and a snapshot copies it into a pin, but
/// the copy fails half way (a full disk; here the process's file size limit
/// stops the write).
///
/// Passing means: the snapshot fails visibly and no partial pin stays behind.
#[test]
fn a_failed_copy_of_a_lent_file_into_a_pin_leaves_no_pin() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(&vec![7u8; 2 << 20]);
    m.write(".gitignore", b"# nothing is ignored now\n");
    held.release(&m);

    // A write past the limit fails with EFBIG once SIGXFSZ is ignored.
    // SAFETY: the calls only change this process's signal disposition and
    // limits, and the limit is put back below.
    let (old_signal, old_limit) = unsafe {
        let signal = libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        let mut limit = std::mem::zeroed::<libc::rlimit>();
        assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit), 0);
        let small = libc::rlimit {
            rlim_cur: 1 << 20,
            rlim_max: limit.rlim_max,
        };
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &small), 0);
        (signal, limit)
    };
    let result = m.handler().snapshot();
    // SAFETY: restores what was saved above.
    unsafe {
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &old_limit), 0);
        libc::signal(libc::SIGXFSZ, old_signal);
    }

    assert!(result.is_err(), "the copy cannot have succeeded");
    let pins = std::fs::read_dir(m.env.state_dir.path().join("pins")).unwrap();
    assert_eq!(pins.count(), 0, "a partial pin stays");
}

// -------------------------------------------------- descriptors of lent files

/// Scenario: more overlay files are opened than the bound on files held open
/// for passthrough (each holds a descriptor in jjfsd, and the process has a
/// limit).
///
/// Passing means: the files over the bound are served by jjfsd (no offer),
/// still read and write, and are offered again once a slot is free.
#[test]
fn files_held_for_passthrough_are_bounded() {
    let m = mount_with_rules("*.o\n");
    for name in ["a.o", "b.o", "c.o"] {
        m.write(name, name.as_bytes());
    }
    m.env.overlay.set_max_held_files(2);
    let first = hold(&m, "a.o");
    let second = hold(&m, "b.o");

    let ino = m.ino("c.o");
    let flags = OpenFlags::new(libc::O_RDWR);
    let opened = m.fs.open(owner(), ino, flags).unwrap();
    assert!(
        m.fs.backing_file(owner(), ino, flags).is_none(),
        "a third file is offered past the bound"
    );
    m.fs.write(owner(), ino, opened.fh, 0, b"C.O").unwrap();
    m.fs.release(owner(), ino, opened.fh).unwrap();
    assert_eq!(m.read("c.o"), b"C.O");

    first.release(&m);
    let third = hold(&m, "c.o");
    third.release(&m);
    second.release(&m);
}

// ------------------------------------------------ with hard links (#155)

/// Scenario: `target/a` was lent to the kernel and has a second name, `b.o`.
/// A checkout puts a file over the ignored directory `target`, and its
/// entries go away.
///
/// Passing means: `b.o` keeps the bytes (a name the checkout did not remove
/// still names them, so they are not set aside in `lost-`), and the data
/// file stays where its record names it. Setting a lent file aside must ask,
/// as deleting one does, whether another record still names the bytes.
#[test]
fn a_lent_file_with_a_name_outside_a_removed_directory_keeps_its_bytes() {
    let m = mount_with_rules("*.o\ntarget/\n");
    m.mkdir("target");
    m.write("target/a", b"object");
    m.link("target/a", "b.o").unwrap();
    let held = hold(&m, "target/a");
    held.release(&m);
    let snapshot = m.handler().snapshot().unwrap();
    let tree = root_with(&m, "*.o\ntarget/\n", &[("target", b"a file now")]);
    m.handler()
        .checkout(&tree, Some(snapshot.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("target"), b"a file now");
    assert_eq!(
        m.read("b.o"),
        b"object",
        "lost={:?} data files={}",
        lost_bytes(&m),
        overlay_files(&m)
    );
    assert_eq!(overlay_files(&m), 1, "the data file left its record");
    let m = m.restart(tree);
    assert_eq!(m.read("b.o"), b"object");
}

/// The same after a restart that could not read `src`: the second name,
/// `src/x.o`, waits to be linked, so no inode has it yet, only its record.
#[test]
fn a_lent_file_whose_other_name_waits_keeps_its_bytes_when_its_directory_goes() {
    let m = mount_with_rules("*.o\ntarget/\n");
    m.mkdir("target");
    m.write("target/a", b"object");
    m.link("target/a", "src/x.o").unwrap();
    let held = hold(&m, "target/a");
    held.release(&m);
    let unavailable = core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down");
    m.env
        .cas
        .inject_error_at(jjfsd::fake_cas::Rpc::ReadTree, "src", unavailable);
    let root = m.env.overlay.root_tree_id();
    let tree = root_with(&m, "*.o\ntarget/\n", &[("target", b"a file now")]);
    let m = m.restart(root);
    assert_eq!(m.read("target/a"), b"object");
    let generation = m.env.overlay.current_generation();
    m.handler().checkout(&tree, Some(generation)).unwrap();
    m.env.cas.clear_error(jjfsd::fake_cas::Rpc::ReadTree);
    std::thread::sleep(Duration::from_millis(1100));
    let _ = snapshot_paths(&m);
    assert_eq!(
        m.read("src/x.o"),
        b"object",
        "lost={:?} data files={}",
        lost_bytes(&m),
        overlay_files(&m)
    );
}

/// Scenario: a lent overlay file is discarded (a retired one, or one a
/// checkout removed) while another record, a name that waits to be linked,
/// still names its bytes file.
///
/// Passing means: the bytes file stays where it is. Setting a lent file aside
/// skipped the check that deleting one makes (`Classifier::discard_bytes`:
/// "a record still names it"), so a name that waited found its bytes in
/// `lost-` and read as an empty or missing file once linked.
#[test]
fn setting_a_lent_file_aside_keeps_a_bytes_file_another_record_names() {
    let m = mount_with_rules("*.o\n");
    let overlay = &m.env.overlay;
    let data = overlay.new_ignored_path();
    std::fs::write(&data, b"shared bytes").unwrap();
    let entry = jjfsd::overlay_index::Persist {
        kind: jjfsd::overlay_index::PersistKind::File { executable: false },
        data: data.file_name().unwrap().to_string_lossy().into_owned(),
        perm: Some(0o644),
    };
    // The record of a name that waits to be linked.
    overlay
        .classifier()
        .record_new(INodeNo::ROOT, &"waiting.o".into(), &entry)
        .unwrap();
    let mut file = jjfsd::backends::jj_file::JjFile::restored_overlay(
        data.clone(),
        false,
        Some(0o644),
        INodeNo::new(999),
        overlay.lost_dir(),
        true,
    );
    file.own_bytes_by(overlay.classifier_handle());
    file.discard_staging();
    assert!(data.exists(), "the bytes another record names were moved");
    assert!(lost_bytes(&m).is_empty(), "{:?}", lost_bytes(&m));
}

/// Scenario: `a.o` and `b.p` are one inode (hard links), `a.o` is held by a
/// passthrough handle that is writing to the data file, and a rule change
/// makes `b.p` visible, so it must be split off with a copy of the bytes.
///
/// Passing means: no copy is made of a data file the kernel may be writing
/// to. The split waits for the handle's last release (as a class change
/// does), then runs: `b.p` is reported with the bytes the handle finished
/// with, never with a torn copy.
#[test]
fn a_split_of_a_linked_name_waits_for_the_passthrough_handle() {
    let m = mount_with_rules("*.o\n*.p\n");
    m.write("a.o", b"one");
    m.link("a.o", "b.p").unwrap();
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"*.o\n");

    let during = snapshot_paths(&m);
    assert!(
        !during.contains(&"b.p".to_owned()),
        "split off while the kernel writes to the data file: {during:?}"
    );
    held.put(b"final bytes");
    held.release(&m);
    assert_snapshots(&m, "b.p", b"final bytes");
    assert_eq!(m.read("a.o"), b"final bytes");
}

fn is_deleted(entries: &[jjfsd::control::ChangedEntry], path: &str) -> bool {
    entries
        .iter()
        .any(|e| e.repo_path == path && matches!(e.kind, ChangedEntryKind::Deleted))
}

/// Removes the committed directory `src/` and puts the file `src` (ignored
/// by the rules every caller sets) in its place.
fn replace_src_with_a_file(m: &Mount) {
    m.unlink("src/lib.rs");
    m.unlink("src/main.rs");
    m.unlink("src/deep/x");
    m.rmdir("src/deep").unwrap();
    m.rmdir("src").unwrap();
    m.write("src", b"an ignored file");
}

/// Control for the two tests below: without a passthrough handle, the
/// committed `src/` replaced by an ignored file is reported deleted.
#[test]
fn a_directory_replaced_by_an_ignored_file_is_reported_deleted() {
    let m = mount_with_rules("src\n*.o\n");
    replace_src_with_a_file(&m);
    let snapshot = m.handler().snapshot().unwrap();
    assert!(
        is_deleted(&snapshot.entries, "src"),
        "{:?}",
        snapshot.entries
    );
}

/// Scenario: the committed directory `src/` is replaced by the ignored file
/// `src`, which a passthrough handle holds. A rule change un-ignores `src`:
/// its promotion waits for the handle, so the snapshot suppresses the
/// `Deleted` of `src` ("it becomes a normal entry then"). jj commits that
/// snapshot (which still has `src/`) and checks it out, as it does after
/// every snapshot it commits; the handle then writes and closes.
///
/// Passing means: the checkout leaves the held file at `src` (it does not
/// bring the deleted `src/` back and move the file to `lost-`), and the next
/// snapshot reports `src` with the bytes the handle wrote.
#[test]
fn a_held_file_over_a_deleted_directory_survives_the_checkout_of_its_snapshot() {
    let m = mount_with_rules("src\n");
    replace_src_with_a_file(&m);
    let held = hold(&m, "src");
    m.write(".gitignore", b"# nothing\n");
    let during = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(
            &root_with(&m, "# nothing\n", &[]),
            Some(during.snapshot_gen),
        )
        .unwrap();
    assert_eq!(
        m.attr("src").kind,
        core_vfs_reimpl::types::FileType::RegularFile,
        "the deleted directory came back over the held file; lost={:?}",
        lost_bytes(&m)
    );
    held.put(b"final");
    held.release(&m);
    assert_eq!(m.read("src"), b"final");
    assert_snapshots(&m, "src", b"final");
}

/// Scenario: as above (`src/` replaced by a held ignored file), but `src`
/// stays ignored throughout: its second name `k.o` (a hard link) is made
/// visible by a rule change, and that split waits for the handle. The wait
/// marks the inode deferred, which suppresses the `Deleted` of `src`, though
/// `src` is never promoted. jj commits that snapshot (with `src/`) and checks
/// it out.
///
/// Passing means: the deletion of `src/` reaches a snapshot, as in the
/// control test.
#[test]
fn a_deleted_directory_under_a_held_file_with_a_waiting_split_is_reported() {
    let m = mount_with_rules("src\n*.o\n");
    replace_src_with_a_file(&m);
    m.link("src", "k.o").unwrap();
    let held = hold(&m, "src");
    m.write(".gitignore", b"src\n");
    let during = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(&root_with(&m, "src\n", &[]), Some(during.snapshot_gen))
        .unwrap();
    held.release(&m);
    let after = m.handler().snapshot().unwrap();
    assert!(
        is_deleted(&during.entries, "src"),
        "the deletion of src/ was held back by a split that waits: during={:?} after={:?}",
        during.entries,
        after.entries
    );
}

/// Scenario: a lent file (a mapping outlives its handle) is promoted and
/// snapshotted, then `jj file untrack` keeps it at its path as an ignored
/// file (`checkout_keeping`). A store through the mapping follows.
///
/// Forced by: `keep_entry` copying the bytes into a new data file and
/// setting the lent one aside in `lost-`, where a rule-change demotion
/// renames the same inode.
///
/// Passing means: the store reaches the file kept at `a.o`, as it does after
/// a demotion by the rules, not a `lost-` file nobody reads.
#[test]
fn a_store_through_a_mapping_reaches_a_file_kept_by_untrack() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let _ = m.handler().snapshot().unwrap();
    m.write(".gitignore", b"*.o\n");
    let second = m.handler().snapshot().unwrap();
    // `jj file untrack a.o`: the tree drops it, the file stays.
    m.handler()
        .checkout_keeping(
            &root_with(&m, "*.o\n", &[]),
            Some(second.snapshot_gen),
            &["a.o".to_owned()],
        )
        .unwrap();
    assert_eq!(m.read("a.o"), b"partial");
    mapping.write_all_at(b"LATE!!!", 0).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&m.read("a.o")),
        "LATE!!!",
        "lost={:?}",
        lost_bytes(&m)
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect::<Vec<_>>()
    );
}

/// Scenario: as
/// `a_held_file_over_a_deleted_directory_survives_the_checkout_of_its_snapshot`,
/// but the handle closes between the snapshot and the checkout of it (the
/// upload runs in between, so a writer that finishes there is ordinary).
///
/// Passing means: the file keeps its name. The promotion still waits for the
/// next snapshot after the release, so the checkout must go on skipping the
/// file: the deleted directory does not come back and nothing goes to
/// `lost-`.
#[test]
fn a_held_file_closed_before_the_checkout_of_its_snapshot_keeps_its_name() {
    let m = mount_with_rules("src\n");
    replace_src_with_a_file(&m);
    let held = hold(&m, "src");
    m.write(".gitignore", b"# nothing\n");
    let during = m.handler().snapshot().unwrap();
    held.put(b"final");
    held.release(&m);
    m.handler()
        .checkout(
            &root_with(&m, "# nothing\n", &[]),
            Some(during.snapshot_gen),
        )
        .unwrap();
    assert_eq!(
        m.attr("src").kind,
        core_vfs_reimpl::types::FileType::RegularFile,
        "lost={:?}",
        lost_bytes(&m)
    );
    assert_eq!(m.read("src"), b"final");
    assert_snapshots(&m, "src", b"final");
}

/// Scenario: a held file waits for its promotion over a deleted directory,
/// and idle snapshots run (jj-daemon snapshots again after each signal).
///
/// Passing means: a snapshot that only restamps the held back change does
/// not announce the workspace dirty again, or the daemon would snapshot for
/// as long as the handle stays open.
#[test]
fn snapshots_while_a_promotion_waits_do_not_announce_the_workspace_dirty_again() {
    let mut m = mount_with_rules("src\n");
    replace_src_with_a_file(&m);
    let held = hold(&m, "src");
    m.write(".gitignore", b"# nothing\n");
    let during = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(
            &root_with(&m, "# nothing\n", &[]),
            Some(during.snapshot_gen),
        )
        .unwrap();
    m.env.drain_signals();
    let mut announced = Vec::new();
    for _ in 0..3 {
        let again = m.handler().snapshot().unwrap();
        announced.push((again.entries.len(), m.env.drain_signals()));
    }
    held.release(&m);
    assert_eq!(
        announced,
        vec![(0, 0); 3],
        "(entries, WorkspaceDirty) per idle snapshot"
    );
}

/// Scenario: the held file's last release still announces the change after
/// the idle snapshots above (the restamp raised no signal of its own).
#[test]
fn the_release_of_a_waiting_promotion_still_announces_the_workspace_dirty() {
    let mut m = mount_with_rules("src\n");
    replace_src_with_a_file(&m);
    let held = hold(&m, "src");
    m.write(".gitignore", b"# nothing\n");
    let during = m.handler().snapshot().unwrap();
    m.handler()
        .checkout(
            &root_with(&m, "# nothing\n", &[]),
            Some(during.snapshot_gen),
        )
        .unwrap();
    let _ = m.handler().snapshot().unwrap();
    m.env.drain_signals();
    held.put(b"final");
    held.release(&m);
    assert!(
        m.env.drain_signals() > 0,
        "the release of the last handle did not announce the change"
    );
    assert_snapshots(&m, "src", b"final");
}

/// Scenario: a held file stays deferred over a deleted directory, but its
/// handle closes before any checkout and the next snapshot promotes it.
///
/// Passing means: nothing stays deferred for ever: after the promotion a
/// later checkout of the tree treats the file like any normal entry.
#[test]
fn a_promotion_deferred_over_a_close_is_done_by_the_next_snapshot_and_forgotten() {
    let m = mount_with_rules("src\n");
    replace_src_with_a_file(&m);
    let held = hold(&m, "src");
    m.write(".gitignore", b"# nothing\n");
    let during = m.handler().snapshot().unwrap();
    held.put(b"final");
    held.release(&m);
    m.handler()
        .checkout(
            &root_with(&m, "# nothing\n", &[]),
            Some(during.snapshot_gen),
        )
        .unwrap();
    assert_snapshots(&m, "src", b"final");
    let ino = m.ino("src");
    assert!(
        !m.env.overlay.classifier().is_promotion_deferred(ino),
        "still deferred after the promotion"
    );
    assert!(!m.env.overlay.classifier().is_ignored_node(ino));
}

/// Scenario: a lent file with a second hard link (`a.o`, `b.o`) is made
/// tracked by a rule change, snapshotted, and then `jj file untrack a.o b.o`
/// keeps both names at their paths as ignored files.
///
/// Passing means: both names read the bytes the handle wrote, each has a data
/// file of its own, and nothing goes to `lost-`. This does not reach the
/// fallbacks of `move_lent_into` (the lent inode is moved for `a.o`, and
/// `b.o` is no longer lent).
#[test]
fn untracking_the_names_of_a_hard_linked_lent_file_keeps_their_bytes() {
    let m = mount_with_rules("*.o\n");
    m.write("a.o", b"v1");
    m.link("a.o", "b.o").unwrap();
    let held = hold(&m, "a.o");
    held.put(b"partial");
    m.write(".gitignore", b"# nothing is ignored now\n");
    let mapping = held.file.try_clone().unwrap();
    held.release(&m);
    let _ = m.handler().snapshot().unwrap();
    m.write(".gitignore", b"*.o\n");
    let second = m.handler().snapshot().unwrap();
    m.handler()
        .checkout_keeping(
            &root_with(&m, "*.o\n", &[]),
            Some(second.snapshot_gen),
            &["a.o".to_owned(), "b.o".to_owned()],
        )
        .unwrap();
    assert_eq!(m.read("a.o"), b"partial");
    assert_eq!(m.read("b.o"), b"partial");
    drop(mapping);
    assert_eq!(overlay_files(&m), 2);
    assert!(lost_bytes(&m).is_empty(), "{:?}", lost_bytes(&m));
}

/// What a stop asks ([`jjfsd::overlay::Overlay::nothing_to_snapshot`]): a file
/// no longer ignored that waits for its handle is no open question. Its release
/// announces it, and only then is there something to snapshot.
#[test]
fn a_held_file_no_longer_ignored_holds_a_stop_only_once_released() {
    let mut m = mount_with_rules("*.o\n");
    m.write("x.o", b"object");
    let held = hold(&m, "x.o");
    let root = root_with(&m, "*.tmp\n", &[]);
    m.handler().checkout(&root, None).unwrap();
    assert!(!m.env.overlay.nothing_to_snapshot(), "nobody looked yet");
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
    assert!(
        m.env.overlay.nothing_to_snapshot(),
        "it waits for its handle"
    );
    m.env.drain_signals();
    held.release(&m);
    assert!(!m.env.overlay.nothing_to_snapshot(), "it is a change now");
    assert_eq!(m.env.drain_signals(), 1);
    // The count at a stop does not look at ignored files, so what it finds
    // says nothing about this one.
    m.handler().changes_left().unwrap();
    assert!(!m.env.overlay.nothing_to_snapshot(), "still a change");
    assert_eq!(snapshot_paths(&m), ["x.o"]);
}

/// The same for one name of a hard link: its split waits for the handle.
#[test]
fn a_held_link_no_longer_ignored_holds_a_stop_only_once_released() {
    let mut m = mount_with_rules("*.o\n");
    m.write("a.o", b"object");
    m.link("a.o", "b.o").unwrap();
    let held = hold(&m, "a.o");
    let root = root_with(&m, "a.o\n", &[]);
    m.handler().checkout(&root, None).unwrap();
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
    assert!(
        m.env.overlay.nothing_to_snapshot(),
        "it waits for its handle"
    );
    m.env.drain_signals();
    held.release(&m);
    assert!(!m.env.overlay.nothing_to_snapshot(), "it is a change now");
    assert_eq!(m.env.drain_signals(), 1);
    // The count at a stop does not look at ignored files, so what it finds
    // says nothing about this one.
    m.handler().changes_left().unwrap();
    assert!(!m.env.overlay.nothing_to_snapshot(), "still a change");
    assert_eq!(snapshot_paths(&m), ["b.o"]);
}

/// A file deleted while a handle was open leaves nothing to check when the
/// handle closes: the stop does not wait for it.
#[test]
fn a_held_file_that_was_deleted_does_not_hold_a_stop() {
    let m = mount_with_rules("*.o\n*.log\n");
    m.write("x.o", b"object");
    // Stays ignored: without any ignored file there is no question to ask.
    m.write("y.log", b"log");
    let held = hold(&m, "x.o");
    let root = root_with(&m, "*.log\n", &[]);
    m.handler().checkout(&root, None).unwrap();
    assert_eq!(snapshot_paths(&m), Vec::<String>::new());
    m.unlink("x.o");
    held.release(&m);
    assert_eq!(m.handler().changes_left().unwrap().count, 0);
    assert!(m.env.overlay.nothing_to_snapshot());
}
