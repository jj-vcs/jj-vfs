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

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::types::FileType;

use super::super::test_support::*;
use super::super::*;
use super::*;
use crate::cas::FileId;
use crate::cas::SymlinkId;
use crate::fake_cas::Rpc;

fn size(result: VfsResult<AttrResult>) -> u64 {
    result.unwrap().attr.size
}

fn found(result: VfsResult<LookupResult>) -> (InodeId, u64) {
    match result.unwrap() {
        LookupResult::Found(entry) => (entry.attr.ino, entry.attr.size),
        LookupResult::NotFound { .. } => panic!("the name is not there"),
    }
}

fn symlink(f: &Fixture, name: &str, target: &str, inline: bool) -> TreeSymlink {
    TreeSymlink {
        symlink_id: f.daemon.fake.insert_symlink(target),
        origin_path: name.to_owned(),
        target: inline.then(|| target.to_owned()),
    }
}

#[test]
fn what_the_tree_entry_says_is_answered_at_once() {
    let f = fixture();
    let file = f.add_file(f.tree_file("f", b"hello", true));
    let link = f.add_symlink(symlink(&f, "l", "f", true));
    let (ws, op) = (&f.workspace, &f.op);
    assert_eq!(
        found(ready(ws.lookup(op, InodeId::ROOT, "f".as_ref()))),
        (file, 5)
    );
    assert_eq!(
        found(ready(ws.lookup(op, InodeId::ROOT, "l".as_ref()))),
        (link, 1)
    );
    assert_eq!(size(ready(ws.getattr(op, file))), 5);
    assert_eq!(ready(ws.readlink(op, link)).unwrap(), "f");
    let attr = ready(ws.getattr(op, link)).unwrap().attr;
    assert_eq!(
        (attr.size, attr.perm, attr.kind),
        (1, 0o777, FileType::Symlink)
    );
    let inode = f.store.get_inode(link).unwrap();
    assert_eq!(inode.lock().unwrap().file_type, FileType::Symlink);
    let absent = ready(ws.lookup(op, InodeId::ROOT, "absent".as_ref()));
    assert!(matches!(absent, Ok(LookupResult::NotFound { .. })));
    assert!(f.daemon.fake.call_log().is_empty());
}

#[test]
fn an_unknown_size_is_asked_for_once_and_by_the_pending_part_alone() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"hello", false));
    let (ws, op) = (&f.workspace, &f.op);
    // Given up twice, by each operation that needs the size.
    drop(pending(ws.getattr(op, ino)));
    drop(pending(ws.lookup(op, InodeId::ROOT, "f".as_ref())));
    assert!(f.daemon.fake.call_log().is_empty());

    let lookup = pending(ws.lookup(op, InodeId::ROOT, "f".as_ref()));
    let getattr = pending(ws.getattr(op, ino));
    assert_eq!(found(lookup.run()), (ino, 5));
    // What another one fetched meanwhile is not fetched again.
    assert_eq!(size(getattr.run()), 5);
    assert_eq!(size(ready(ws.getattr(op, ino))), 5);
    assert_eq!(f.daemon.fake.calls().stat_file, 1);
    let call = &f.daemon.fake.call_log()[0];
    assert_eq!(call.repo_path.as_deref(), Some("f"));
}

#[test]
fn an_unknown_target_is_fetched_for_readlink_too() {
    let f = fixture();
    let one = f.add_symlink(symlink(&f, "one", "../target", false));
    let two = f.add_symlink(symlink(&f, "two", "elsewhere", false));
    let (ws, op) = (&f.workspace, &f.op);
    drop(pending(ws.readlink(op, one)));
    // No `getattr` came first.
    assert_eq!(pending(ws.readlink(op, one)).run().unwrap(), "../target");
    assert_eq!(size(ready(ws.getattr(op, one))), 9);
    assert_eq!(size(pending(ws.getattr(op, two)).run()), 9);
    assert_eq!(ready(ws.readlink(op, two)).unwrap(), "elsewhere");
    assert_eq!(f.daemon.fake.calls().read_symlink, 2);
}

/// A name that the parent lists is never answered with `ENOENT`, and the next
/// call asks again.
#[test]
fn a_failed_fetch_is_eio_with_its_cause_in_the_kind() {
    let f = fixture();
    let file = f.add_file(f.tree_file("f", b"hello", false));
    let link = f.add_symlink(symlink(&f, "l", "f", false));
    let (ws, op) = (&f.workspace, &f.op);
    let check = |kind: VfsErrorKind| {
        let failed = [
            pending(ws.getattr(op, file)).run().map(drop),
            pending(ws.lookup(op, InodeId::ROOT, "f".as_ref()))
                .run()
                .map(drop),
            pending(ws.getattr(op, link)).run().map(drop),
            pending(ws.lookup(op, InodeId::ROOT, "l".as_ref()))
                .run()
                .map(drop),
            pending(ws.readlink(op, link)).run().map(drop),
        ];
        for result in failed {
            let error = result.unwrap_err();
            assert_eq!((error.kind(), error.errno()), (kind, libc::EIO));
        }
    };
    for error in [
        VfsError::unavailable("away"),
        VfsError::deadline_exceeded("late").with_errno(libc::EIO),
    ] {
        f.daemon.fake.inject_error(Rpc::StatFile, error.clone());
        f.daemon.fake.inject_error(Rpc::ReadSymlink, error.clone());
        check(error.kind());
    }
    f.daemon.fake.clear_error(Rpc::StatFile);
    f.daemon.fake.clear_error(Rpc::ReadSymlink);
    assert_eq!(size(pending(ws.getattr(op, file)).run()), 5);
    assert_eq!(pending(ws.readlink(op, link)).run().unwrap(), "f");
}

#[test]
fn an_object_that_the_store_lacks_is_eio() {
    let f = fixture();
    let file = f.add_file(TreeFile {
        file_id: FileId::new(b"gone".to_vec()),
        ..f.tree_file("f", b"", false)
    });
    let link = f.add_symlink(TreeSymlink {
        symlink_id: SymlinkId::new(b"gone".to_vec()),
        ..symlink(&f, "l", "", false)
    });
    let (ws, op) = (&f.workspace, &f.op);
    for result in [
        pending(ws.getattr(op, file)).run().map(drop),
        pending(ws.lookup(op, InodeId::ROOT, "f".as_ref()))
            .run()
            .map(drop),
        pending(ws.readlink(op, link)).run().map(drop),
        pending(ws.lookup(op, InodeId::ROOT, "l".as_ref()))
            .run()
            .map(drop),
    ] {
        let error = result.unwrap_err();
        assert_eq!(
            (error.kind(), error.errno()),
            (VfsErrorKind::DataLoss, libc::EIO)
        );
    }
    // An inode that does not exist is the core's to refuse, at once.
    let nobody = ready(ws.getattr(op, InodeId::new(999))).unwrap_err();
    assert_eq!(nobody.errno(), libc::ENOENT);
}

/// The size that jj-daemon answered with is one of the old content.
#[test]
fn a_size_fetched_for_replaced_content_is_never_shown() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"old", false));
    let state = f.states.file(ino).unwrap();
    let new = f.tree_file("f", b"longer", false);
    let calls = Arc::new(AtomicU64::new(0));
    f.daemon.meanwhile({
        let calls = calls.clone();
        move || {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                state.replace(new.clone());
            }
        }
    });
    let getattr = pending(f.workspace.getattr(&f.op, ino));
    assert_eq!(size(getattr.run()), 6);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

/// Nor is a failure to fetch it.
#[test]
fn a_failure_for_replaced_content_is_dropped() {
    let f = fixture();
    let gone = TreeFile {
        file_id: FileId::new(b"gone".to_vec()),
        ..f.tree_file("f", b"", false)
    };
    let ino = f.add_file(gone);
    let state = f.states.file(ino).unwrap();
    let new = f.tree_file("f", b"longer", true);
    f.daemon.meanwhile(move || state.replace(new.clone()));
    let getattr = pending(f.workspace.getattr(&f.op, ino));
    assert_eq!(size(getattr.run()), 6);
}

#[test]
fn content_that_is_always_replaced_ends_the_operation() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"0", false));
    let state = f.states.file(ino).unwrap();
    let next = f.tree_file("f", b"1", false);
    f.daemon.meanwhile(move || state.replace(next.clone()));
    let error = pending(f.workspace.getattr(&f.op, ino)).run().unwrap_err();
    assert_eq!(error.errno(), libc::EIO);
    assert_eq!(f.daemon.fake.calls().stat_file, TRIES as u64);

    f.daemon.nothing_meanwhile();
    assert_eq!(size(pending(f.workspace.getattr(&f.op, ino)).run()), 1);
}

/// More than any limit on fetches could let through at a time.
#[test]
fn a_stuck_fetch_delays_no_size_and_no_target() {
    let f = fixture();
    let hold = f.daemon.hold(|_, path| path.starts_with("stuck"));
    let stuck: Vec<_> = (0..100)
        .map(|n| {
            let name = format!("stuck{n}");
            if n % 2 == 0 {
                let ino = f.add_file(f.tree_file(&name, b"hello", false));
                let getattr = start(pending(f.workspace.getattr(&f.op, ino)));
                (Some(getattr), None)
            } else {
                let ino = f.add_symlink(symlink(&f, &name, "hello", false));
                let readlink = start(pending(f.workspace.readlink(&f.op, ino)));
                (None, Some(readlink))
            }
        })
        .collect();
    hold.wait_for(30);

    let file = f.add_file(f.tree_file("file", b"hello", false));
    let link = f.add_symlink(symlink(&f, "link", "file", false));
    let getattr = start(pending(f.workspace.getattr(&f.op, file)));
    let readlink = start(pending(f.workspace.readlink(&f.op, link)));
    assert_eq!(size(soon(&getattr)), 5);
    assert_eq!(soon(&readlink).unwrap(), "file");

    drop(hold);
    for (getattr, readlink) in stuck {
        if let Some(getattr) = getattr {
            assert_eq!(size(soon(&getattr)), 5);
        }
        if let Some(readlink) = readlink {
            assert_eq!(soon(&readlink).unwrap(), "hello");
        }
    }
}

/// A stat of the file, or of its directory, does not wait for the fetch.
#[test]
fn a_held_fetch_leaves_the_inode_and_its_parent_unlocked() {
    let f = fixture();
    let ino = f.add_file(f.tree_file("f", b"hello", false));
    let hold = f.daemon.hold(|_, path| path == "f");
    let unlocked = |ino: InodeId| f.store.get_inode(ino).unwrap().try_lock().is_ok();
    let getattr = start(pending(f.workspace.getattr(&f.op, ino)));
    hold.wait_for(1);
    // Before the lookup, which would wait for the lock.
    assert!(
        unlocked(ino) && unlocked(InodeId::ROOT),
        "a getattr's fetch holds a lock"
    );
    let lookup = f.workspace.lookup(&f.op, InodeId::ROOT, "f".as_ref());
    let lookup = start(pending(lookup));
    hold.wait_for(1);
    assert!(
        unlocked(ino) && unlocked(InodeId::ROOT),
        "a lookup's fetch holds a lock"
    );
    drop(hold);
    assert_eq!(size(soon(&getattr)), 5);
    assert_eq!(found(soon(&lookup)), (ino, 5));
}
