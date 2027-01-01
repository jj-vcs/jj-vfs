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

//! The contract of [`core_vfs_fuse::Operations`] on a real mount: who may
//! answer, what counts as a reference, and how invalidations are sent. Needs
//! `/dev/fuse` and `fusermount3` like `tests/mount.rs`.

// The mounts of these tests, and what they ask of the kernel, need Linux.
#![cfg(target_os = "linux")]

mod common;

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::num::NonZeroU16;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;

use common::FlatFs;
use common::LONG;
use common::MountPoint;
use common::PATIENCE;
use common::abort_connection;
use common::can_mount;
use common::config;
use common::connection_setting;
use common::eventually;
use common::mount_entry;
use common::read_direct;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_fuse::CacheTtls;
use core_vfs_fuse::KernelOptions;
use core_vfs_fuse::SessionConfig;
use core_vfs_fuse::TransportError;

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn cached(workers: usize) -> SessionConfig {
    SessionConfig {
        cache: LONG,
        kernel: KernelOptions {
            readdirplus: true,
            ..KernelOptions::default()
        },
        ..config(workers)
    }
}

/// Makes the kernel drop every entry, and checks that every inode it was given
/// comes back with exactly the references it was given.
fn assert_references_return(fs: &FlatFs) {
    let entries: Vec<_> = fs.state().files.keys().cloned().collect();
    for name in entries {
        fs.invalidator.entry(InodeId::ROOT, &name);
    }
    fs.invalidator.flush(PATIENCE).unwrap();
    let all = |state: &common::State| state.returned.len() >= state.given.len();
    let state = fs.wait("the kernel to forget every inode", all);
    assert_eq!(state.returned, state.given);
}

/// More requests are held than there are workers. If one occupied its worker,
/// nothing else would be answered.
#[test]
fn a_request_is_answered_while_more_than_every_worker_could_hold_are_open() {
    if !can_mount() {
        return;
    }
    const WORKERS: usize = 2;
    const HELD: usize = 2 * WORKERS;
    let at = MountPoint::new();
    let held: Vec<_> = (0..HELD).map(|i| format!("held{i}")).collect();
    let fs = Arc::new(FlatFs::new(
        at.owner,
        held.iter().cloned().chain(names(&["free"])),
    ));
    let session = fs.mount(&at, &config(WORKERS));
    let readers: Vec<_> = held
        .iter()
        .map(|name| {
            let path = at.path.join(name);
            std::thread::spawn(move || fs::read(path).map_err(|error| error.to_string()))
        })
        .collect();
    drop(fs.wait("every read to be held", |state| {
        state.held_reads.len() == HELD
    }));

    let (done, answer) = mpsc::channel();
    let free = at.path.join("free");
    std::thread::spawn(move || done.send(fs::read(free).unwrap()));
    let answer = answer.recv_timeout(PATIENCE);

    // From this thread, which is none of the session's.
    let replies = std::mem::take(&mut fs.state().held_reads);
    for reply in replies {
        reply.data(b"later");
    }
    assert_eq!(answer.as_deref(), Ok(&b"hello"[..]));
    for reader in readers {
        assert_eq!(reader.join().unwrap().as_deref(), Ok(&b"later"[..]));
    }
    session.unmount().unwrap();
}

/// An operation may still run on another thread when the connection is gone.
/// `join` returns after it, or a daemon would tear down what it works on.
#[test]
fn a_session_ends_only_after_the_last_reply() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["held"])));
    let session = fs.mount(&at, &config(2));
    let path = at.path.join("held");
    let reader = std::thread::spawn(move || fs::read(path).unwrap_err());
    drop(fs.wait("the read", |state| state.held_reads.len() == 1));
    abort_connection(&at.path);
    reader.join().unwrap();

    let (done, joined) = mpsc::channel();
    std::thread::spawn(move || done.send(session.join().map_err(|error| error.to_string())));
    assert_eq!(
        joined.recv_timeout(Duration::from_millis(500)),
        Err(RecvTimeoutError::Timeout),
        "the session ended with a request open"
    );
    assert!(!fs.state().destroyed);
    let reply = fs.state().held_reads.pop().unwrap();
    // The kernel refuses it, which must not hurt.
    reply.data(b"too late");
    assert_eq!(joined.recv_timeout(PATIENCE), Ok(Ok(())));
    assert!(fs.state().destroyed);
    assert_eq!(mount_entry(&at.path), None);
}

/// An unmount waits for held requests, and each ends once: with its answer,
/// or with `EIO` if the reply is dropped, as when the thread that has it
/// panics.
#[test]
fn an_unmount_waits_for_held_replies_and_a_dropped_one_fails_its_request() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["held-a", "held-b"])));
    let session = fs.mount(&at, &config(1));
    let mut readers = Vec::new();
    for name in ["held-a", "held-b"] {
        let path = at.path.join(name);
        readers.push(std::thread::spawn(move || {
            read_direct(&path).map_err(|error| error.raw_os_error())
        }));
        let count = readers.len();
        drop(fs.wait("the read", |state| state.held_reads.len() == count));
    }

    let (done, unmounted) = mpsc::channel();
    std::thread::spawn(move || done.send(session.unmount().map_err(|error| error.to_string())));
    assert_eq!(
        unmounted.recv_timeout(Duration::from_millis(300)),
        Err(RecvTimeoutError::Timeout),
        "the unmount did not wait for the requests"
    );
    let mut replies = std::mem::take(&mut fs.state().held_reads).into_iter();
    replies.next().unwrap().data(b"later");
    let dropped = replies.next().unwrap();
    std::thread::spawn(move || drop(dropped)).join().unwrap();

    let results: Vec<_> = readers.into_iter().map(|r| r.join().unwrap()).collect();
    assert_eq!(results, [Ok(b"later".to_vec()), Err(Some(libc::EIO))]);
    assert_eq!(unmounted.recv_timeout(PATIENCE), Ok(Ok(())));
}

#[test]
fn every_kind_of_entry_gives_one_reference_and_all_come_back() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["a", "b", "c"])));
    let session = fs.mount(&at, &cached(2));
    // Entries from `create`, `lookup` and `readdirplus`.
    fs::write(at.path.join("made"), "").unwrap();
    fs::metadata(at.path.join("a")).unwrap();
    assert_eq!(fs::read_dir(&at.path).unwrap().count(), 4);
    assert_eq!(fs.calls("create"), 1);
    assert!(fs.calls("readdirplus") > 0);
    // `a` twice, once by its name and once in the listing.
    let a = fs.state().files[OsStr::new("a")];
    assert_eq!(fs.state().given[&a], 2);
    assert_references_return(&fs);
    session.unmount().unwrap();
}

/// The kernel got no inode, so nothing may be counted for it: the count would
/// never return to zero. A later lookup of the same inodes shows that.
#[test]
fn a_failed_or_dropped_reply_gives_no_reference() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["dropped", "failing", "x"])));
    let session = fs.mount(&at, &cached(2));
    let errno = |result: std::io::Result<()>| result.unwrap_err().raw_os_error();
    assert_eq!(
        errno(fs::write(at.path.join("refused"), "")),
        Some(libc::EBUSY)
    );
    assert_eq!(
        errno(fs::metadata(at.path.join("dropped")).map(drop)),
        Some(libc::EIO)
    );
    let listed = fs::read_dir(&at.path).unwrap().find_map(Result::err);
    assert_eq!(listed.unwrap().raw_os_error(), Some(libc::EIO));
    assert!(fs.state().given.is_empty());

    // The kernel looked this name up before the create, and it was absent.
    fs.invalidator.entry(InodeId::ROOT, OsStr::new("refused"));
    fs.invalidator.flush(PATIENCE).unwrap();
    for name in ["refused", "failing", "x"] {
        fs::metadata(at.path.join(name)).unwrap();
    }
    assert_references_return(&fs);
    session.unmount().unwrap();
}

#[test]
fn an_entry_that_did_not_fit_in_a_listing_gives_no_reference() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let files: Vec<_> = (0..400).map(|i| format!("{i:0>200}")).collect();
    let fs = Arc::new(FlatFs::new(at.owner, files.clone()));
    let session = fs.mount(&at, &cached(2));
    assert_eq!(fs::read_dir(&at.path).unwrap().count(), files.len());
    let refused = fs.state().refused.clone();
    assert!(!refused.is_empty(), "every entry fit in one reply");
    // The refused ones now get their one reference.
    for name in &files {
        fs::metadata(at.path.join(name)).unwrap();
    }
    assert!(refused.iter().all(|ino| fs.state().given.contains_key(ino)));
    assert_references_return(&fs);
    session.unmount().unwrap();
}

/// The kernel waits for the answer to a request it has sent, also when the
/// process that made it was killed, and keeps the entry.
#[test]
fn the_reference_of_a_killed_caller_comes_back() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["late"])));
    let session = fs.mount(&at, &cached(2));
    let mut caller = Command::new("cat")
        .arg(at.path.join("late"))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    drop(fs.wait("the lookup", |state| state.held_lookups.len() == 1));
    caller.kill().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let (reply, ino) = fs.state().held_lookups.pop().unwrap();
    let entry = fs.entry_of(ino);
    reply.entry(&entry);
    caller.wait().unwrap();
    assert_references_return(&fs);
    session.unmount().unwrap();
}

/// `mkdir` of [`FlatFs`] records an invalidation of the very entry it is asked
/// to make. Sent from the callback, it would wait for the directory, which the
/// kernel holds until the reply.
#[test]
fn an_invalidation_recorded_by_a_request_is_sent_after_it() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["a"])));
    let session = fs.mount(&at, &cached(1));
    let (done, made) = mpsc::channel();
    let dir = at.path.join("new");
    std::thread::spawn(move || done.send(fs::create_dir(dir).unwrap_err().raw_os_error()));
    assert_eq!(made.recv_timeout(PATIENCE), Ok(Some(libc::EDEADLK)));
    fs.invalidator.flush(PATIENCE).unwrap();
    session.unmount().unwrap();
}

#[test]
fn the_kernel_asks_again_only_after_an_invalidation() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["a"])));
    let session = fs.mount(&at, &cached(2));
    let size = || fs::metadata(at.path.join("a")).unwrap().len();
    let ino = InodeId::new(fs::metadata(at.path.join("a")).unwrap().ino());
    assert_eq!(size(), 5);
    fs.update(|state| state.size = 3);
    assert_eq!(size(), 5, "nothing was cached, so this test shows nothing");
    fs.invalidator.attributes(ino);
    fs.invalidator.flush(PATIENCE).unwrap();
    assert_eq!(size(), 3);

    // The data, and the size again.
    let mut content = String::new();
    let mut open = fs::File::open(at.path.join("a")).unwrap();
    open.read_to_string(&mut content).unwrap();
    assert_eq!(content, "hel");
    // An unmount waits for the last open file.
    drop(open);
    fs.update(|state| state.size = 4);
    fs.invalidator.inode(ino);
    fs.invalidator.flush(PATIENCE).unwrap();
    assert_eq!(fs::read(at.path.join("a")).unwrap(), b"hell");

    // A name the kernel knows to be absent.
    assert!(!at.path.join("b").exists());
    let lookups = fs.calls("lookup");
    assert!(!at.path.join("b").exists());
    assert_eq!(fs.calls("lookup"), lookups, "no negative entry was cached");
    fs.invalidator.entry(InodeId::ROOT, OsStr::new("b"));
    fs.invalidator.flush(PATIENCE).unwrap();
    assert!(!at.path.join("b").exists());
    assert_eq!(fs.calls("lookup"), lookups + 1);
    session.unmount().unwrap();
}

/// The timeouts of the session apply only to what may be cached.
#[test]
fn what_may_not_be_cached_is_asked_for_every_time() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["a"])).uncached());
    let session = fs.mount(&at, &cached(2));
    for name in ["a", "absent"] {
        let before = fs.calls("lookup");
        for _ in 0..3 {
            let _ = fs::metadata(at.path.join(name));
        }
        assert_eq!(fs.calls("lookup"), before + 3, "{name}");
    }
    let ino = fs.state().files[OsStr::new("a")];
    let open = fs::File::open(at.path.join("a")).unwrap();
    let before = fs.getattrs(ino);
    for _ in 0..3 {
        open.metadata().unwrap();
    }
    assert_eq!(fs.getattrs(ino), before + 3);
    drop(open);
    session.unmount().unwrap();
    eventually("the end", || fs.state().destroyed);
}

/// The kernel takes no reference to `.` and `..`, although they come with an
/// inode like every other entry. Counted, they would never come back.
#[test]
fn the_dots_of_a_listing_give_no_reference() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["a"])));
    fs.update(|state| {
        let a = state.files[OsStr::new("a")];
        for dots in [".", ".."] {
            state.files.insert(dots.into(), a);
        }
    });
    let session = fs.mount(&at, &cached(2));
    assert_eq!(fs::read_dir(&at.path).unwrap().count(), 1);
    assert!(fs.calls("readdirplus") > 0);
    fs.update(|state| state.files.retain(|name, _| name == "a"));
    let a = fs.state().files[OsStr::new("a")];
    assert_eq!(fs.state().given[&a], 1);
    assert_references_return(&fs);
    session.unmount().unwrap();
}

#[test]
fn entries_and_attributes_have_a_timeout_each() {
    if !can_mount() {
        return;
    }
    let short = Duration::ZERO;
    for (entry, attr) in [(LONG.entry, short), (short, LONG.attr)] {
        let at = MountPoint::new();
        let fs = Arc::new(FlatFs::new(at.owner, names(&["a"])));
        let cache = CacheTtls {
            entry,
            attr,
            ..CacheTtls::default()
        };
        let session = fs.mount(&at, &SessionConfig { cache, ..config(2) });
        let ino = fs.state().files[OsStr::new("a")];
        let asked = || (fs.calls("lookup"), fs.getattrs(ino));
        fs::metadata(at.path.join("a")).unwrap();
        let before = asked();
        // Of the open file, so the kernel looks up no name and the attributes
        // of the directory do not matter.
        let open = fs::File::open(at.path.join("a")).unwrap();
        let looked_up = asked().0 - before.0;
        let before = asked();
        for _ in 0..3 {
            open.metadata().unwrap();
        }
        let after = asked();
        assert_eq!(looked_up, usize::from(entry == short));
        assert_eq!(after.1 - before.1, if attr == short { 3 } else { 0 });
        drop(open);
        session.unmount().unwrap();
    }
}

#[test]
fn a_new_mode_comes_without_the_file_type() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["a"])));
    let session = fs.mount(&at, &cached(1));
    fs::set_permissions(at.path.join("a"), fs::Permissions::from_mode(0o4751)).unwrap();
    let perms: Vec<_> = fs.state().changes.iter().map(|made| made.perm).collect();
    assert_eq!(perms, [Some(0o4751)]);
    session.unmount().unwrap();
}

/// The kernel checks permissions, and nobody else gets in.
#[test]
fn a_mount_has_the_kernel_check_permissions_and_is_for_its_owner() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["a"])));
    let session = fs.mount(&at, &config(1));
    let entry = mount_entry(&at.path).unwrap();
    assert!(entry.contains(",default_permissions"), "{entry}");
    assert!(!entry.contains("allow_other"), "{entry}");
    session.unmount().unwrap();
}

#[test]
fn the_kernel_gets_the_background_limit_and_three_quarters_of_it() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["a"])));
    let mut asks = config(1);
    asks.kernel.max_background = NonZeroU16::new(100);
    let session = fs.mount(&at, &asks);
    assert_eq!(connection_setting(&at.path, "max_background"), 100);
    assert_eq!(connection_setting(&at.path, "congestion_threshold"), 75);
    session.unmount().unwrap();
}

#[test]
fn an_invalidator_is_free_again_after_its_mount() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, names(&["a"])));
    for _ in 0..2 {
        let session = fs.mount(&at, &cached(1));
        fs::metadata(at.path.join("a")).unwrap();
        session.unmount().unwrap();
    }
}

/// The kernel can forget an inode while the answer that hands it out once more
/// is on its way. It then gives back the references in two parts, and the file
/// system must hear of all of them at the end, and not of the last part.
#[test]
fn references_that_come_back_in_parts_are_reported_together() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, ["f", "d"].map(str::to_owned)));
    let [ino, directory] = ["f", "d"].map(|name| fs.state().files[OsStr::new(name)]);
    // Another name of the same file, whose answers are held. A lookup locks its
    // directory, so the first name has to go from another one.
    fs.update(|state| {
        state.files.insert("late".into(), ino);
        state.directories.push(directory);
    });
    let config = SessionConfig {
        cache: LONG,
        ..config(1)
    };
    let session = fs.mount(&at, &config);
    fs::metadata(at.path.join("f")).unwrap();
    let path = at.path.join("d/late");
    let second = thread::spawn(move || fs::metadata(path).map(drop));
    let held = {
        let mut state = fs.wait("the second lookup", |state| !state.held_lookups.is_empty());
        state.held_lookups.pop().unwrap()
    };
    // The only worker is busy, so the first part waits in the kernel.
    fs.update(|state| state.busy = true);
    let mut stat = Command::new("stat")
        .arg("-f")
        .arg(&at.path)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    drop(fs.wait("statfs", |state| state.calls.contains_key("statfs")));
    fs.invalidator.entry(InodeId::ROOT, OsStr::new("f"));
    fs.invalidator.flush(PATIENCE).unwrap();
    held.0.entry(&fs.entry_of(ino));
    fs.update(|state| state.busy = false);
    // It may ask for the attributes: the kernel does not trust those of an
    // answer that an eviction overtook.
    second.join().unwrap().unwrap();
    assert!(stat.wait().unwrap().success());
    assert!(fs.state().returned.is_empty());

    fs.invalidator.entry(directory, OsStr::new("late"));
    let state = fs.wait("the inode to come back", |state| !state.returned.is_empty());
    assert_eq!(state.returned, HashMap::from([(ino, 2)]));
    drop(state);
    session.unmount().unwrap();
}

/// `join` says so, and the invalidator is free for the next mount.
#[test]
fn a_panic_at_the_end_does_not_keep_the_invalidator() {
    if !can_mount() {
        return;
    }
    let at = MountPoint::new();
    let fs = Arc::new(FlatFs::new(at.owner, ["f".to_owned()]));
    fs.update(|state| state.panics_at_the_end = true);
    let failed = fs.mount(&at, &config(1)).unmount();
    assert!(matches!(failed, Err(TransportError::Session(_))));
    fs.update(|state| state.panics_at_the_end = false);
    let session = fs.mount(&at, &config(1));
    assert_eq!(read_direct(&at.path.join("f")).unwrap(), b"hello");
    session.unmount().unwrap();
}
