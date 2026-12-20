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

//! A clean file's `ReadFile` runs without the store lock: other requests go
//! on while it waits, and what it fetched is kept only if the file is still
//! the content it read. Driven through vfs_core from several threads, as
//! FUSE request threads would, with `FakeCas` holding the `ReadFile`.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::io::Write as _;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenFlags;
use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeEntryKind;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use jjfsd::fake_cas::ReadGate;
use jjfsd::fake_cas::Rpc;
use write_support::owner;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::symlink;
use write_support_dirs::tree;

fn open(m: &Mount, path: &str, flags: i32) -> (INodeNo, FileHandle) {
    let ino = m.ino(path);
    (
        ino,
        m.fs.open(owner(), ino, OpenFlags::new(flags)).unwrap().fh,
    )
}

/// Reads all of `ino` through `fh` on another thread.
fn read_on_thread(
    m: &Arc<Mount>,
    ino: INodeNo,
    fh: FileHandle,
) -> std::thread::JoinHandle<Vec<u8>> {
    let m = Arc::clone(m);
    std::thread::spawn(move || m.fs.read(owner(), ino, fh, 0, 1 << 20).unwrap())
}

/// Runs `f` on another thread and returns its result; fails if it takes
/// longer than 5 s, as it would waiting for a held `ReadFile`.
fn finishes<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(f());
    });
    receiver
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| panic!("{what} waited for another file's ReadFile"))
}

/// A tree entry for a file of `content` whose size the tree gives.
fn sized(cas: &FakeCas, name: &str, content: &[u8]) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: cas.insert_file(content),
            executable: false,
            size: Some(content.len() as u64),
        },
    }
}

/// A mount on the fixture, and a gate holding every `ReadFile` of `a.txt`.
fn held_mount() -> (Arc<Mount>, ReadGate) {
    let m = Arc::new(Mount::fixture());
    let gate = m.env.cas.hold_read_file("a.txt");
    (m, gate)
}

#[test]
fn a_read_of_another_file_goes_on_while_a_fetch_waits() {
    let (m, gate) = held_mount();
    let (a, a_fh) = open(&m, "a.txt", libc::O_RDONLY);
    let (lib, lib_fh) = open(&m, "src/lib.rs", libc::O_RDONLY);
    let reader = read_on_thread(&m, a, a_fh);
    assert!(gate.wait_held(1));

    let other = Arc::clone(&m);
    let lib_content = finishes("a read of src/lib.rs", move || {
        other.fs.read(owner(), lib, lib_fh, 0, 1 << 20).unwrap()
    });
    assert_eq!(lib_content, b"lib");

    gate.open();
    assert_eq!(reader.join().unwrap(), b"alpha");
}

#[test]
fn two_readers_of_one_file_fetch_at_once() {
    let (m, gate) = held_mount();
    let (a, first) = open(&m, "a.txt", libc::O_RDONLY);
    let (_, second) = open(&m, "a.txt", libc::O_RDONLY);
    let readers = [read_on_thread(&m, a, first), read_on_thread(&m, a, second)];
    let both_held = gate.wait_held(2);
    gate.open();
    assert!(
        both_held,
        "the second reader waited for the first one's fetch"
    );
    for reader in readers {
        assert_eq!(reader.join().unwrap(), b"alpha");
    }
}

#[test]
fn a_write_during_the_fetch_is_what_the_read_returns() {
    let (m, gate) = held_mount();
    let (a, fh) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = read_on_thread(&m, a, fh);
    assert!(gate.wait_held(1));

    // A truncating write (`echo > a.txt`): it reads nothing of the old
    // content, so it need not wait for the held fetch.
    let writer = Arc::clone(&m);
    finishes("a write of a.txt", move || writer.write("a.txt", b"new"));

    gate.open();
    assert_eq!(reader.join().unwrap(), b"new");
    assert_eq!(m.fs.read(owner(), a, fh, 0, 1 << 20).unwrap(), b"new");
}

#[test]
fn a_checkout_during_the_fetch_never_shows_the_old_bytes_as_the_new_file() {
    let (m, gate) = held_mount();
    let (a, fh) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = read_on_thread(&m, a, fh);
    assert!(gate.wait_held(1));

    // Same size, so only the file id tells the two contents apart.
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let other = cas.insert_tree(vec![
        sized(cas, "a.txt", b"bravo"),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    let checkout = Arc::clone(&m);
    finishes("a checkout", move || {
        checkout.handler().checkout(&other, None).unwrap()
    });

    gate.open();
    // The read ends after the checkout, so it reads the new content.
    assert_eq!(reader.join().unwrap(), b"bravo");
    assert_eq!(m.fs.read(owner(), a, fh, 0, 1 << 20).unwrap(), b"bravo");
}

#[test]
fn a_rename_and_an_unlink_during_the_fetch_go_on() {
    let (m, gate) = held_mount();
    let (a, fh) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = read_on_thread(&m, a, fh);
    assert!(gate.wait_held(1));

    let other = Arc::clone(&m);
    finishes("a rename and an unlink", move || {
        other.rename("a.txt", "moved.txt");
        other.unlink("moved.txt");
    });

    gate.open();
    assert_eq!(reader.join().unwrap(), b"alpha");
    assert_eq!(m.fs.read(owner(), a, fh, 0, 1 << 20).unwrap(), b"alpha");
}

#[test]
fn a_fetch_error_reaches_the_reader_of_an_unchanged_file() {
    let (m, gate) = held_mount();
    let (a, fh) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = {
        let m = Arc::clone(&m);
        std::thread::spawn(move || m.fs.read(owner(), a, fh, 0, 1 << 20))
    };
    assert!(gate.wait_held(1));
    m.env
        .cas
        .inject_error(Rpc::ReadFile, VfsError::unavailable("jj-daemon is down"));
    gate.open();
    assert!(reader.join().unwrap().is_err());
}

#[test]
fn a_fetch_error_is_dropped_when_the_file_changed_meanwhile() {
    let (m, gate) = held_mount();
    let (a, fh) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = read_on_thread(&m, a, fh);
    assert!(gate.wait_held(1));
    m.env
        .cas
        .inject_error(Rpc::ReadFile, VfsError::unavailable("jj-daemon is down"));
    let writer = Arc::clone(&m);
    finishes("a write of a.txt", move || writer.write("a.txt", b"new"));
    gate.open();
    assert_eq!(reader.join().unwrap(), b"new");
}

#[test]
fn a_fetch_error_is_dropped_when_another_reader_filled_the_window() {
    let (m, held) = held_mount();
    let (a, first) = open(&m, "a.txt", libc::O_RDONLY);
    let (_, second) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = read_on_thread(&m, a, first);
    assert!(held.wait_held(1));
    // Later calls pass; the second reader fills the window.
    m.env.cas.hold_read_file("a.txt").open();
    let other = Arc::clone(&m);
    let content = finishes("a second read of a.txt", move || {
        other.fs.read(owner(), a, second, 0, 1 << 20).unwrap()
    });
    assert_eq!(content, b"alpha");
    // The held call fails when it goes on.
    m.env
        .cas
        .inject_error(Rpc::ReadFile, VfsError::unavailable("jj-daemon is down"));
    held.open();
    assert_eq!(reader.join().unwrap(), b"alpha");
}

#[test]
fn a_release_during_the_fetch_keeps_nothing() {
    let (m, gate) = held_mount();
    let (a, fh) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = {
        let m = Arc::clone(&m);
        std::thread::spawn(move || m.fs.read(owner(), a, fh, 0, 1 << 20))
    };
    assert!(gate.wait_held(1));
    // The kernel never does this; the check is defensive.
    m.fs.release(owner(), a, fh).unwrap();
    gate.open();
    assert!(reader.join().unwrap().is_err());
    assert_eq!(m.read("a.txt"), b"alpha");
}

/// A temporary file holding `content`, open read-only, as jj-daemon hands
/// over its cached copy.
fn cached(content: &[u8]) -> std::fs::File {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(content).unwrap();
    std::fs::File::open(file.path()).unwrap()
}

#[test]
fn a_file_over_512_kib_asks_for_the_descriptor_not_a_fetch() {
    let cas = Arc::new(FakeCas::new());
    let content = vec![7; (512 << 10) + 1];
    let root = cas.insert_tree(vec![sized(&cas, "big", &content)]);
    cas.serve_content(Box::new(|content| Some(cached(content))));
    let m = Mount::new(cas, root);
    assert_eq!(m.read("big"), content);
    let calls = m.env.cas.calls();
    assert_eq!((calls.open_content, calls.read_file), (1, 0));
}

#[test]
fn a_read_crossing_windows_is_wholly_old_or_wholly_new() {
    const WINDOW: usize = 4 << 20;
    let cas = Arc::new(FakeCas::new());
    let root = cas.insert_tree(vec![sized(&cas, "big", &vec![b'o'; 2 * WINDOW])]);
    // Same size: only the file id differs.
    let other = cas.insert_tree(vec![sized(&cas, "big", &vec![b'n'; 2 * WINDOW])]);
    let m = Arc::new(Mount::new(cas, root));
    let (big, fh) = open(&m, "big", libc::O_RDONLY);
    // The first window is kept; the read below starts in it.
    m.fs.read(owner(), big, fh, 0, 4096).unwrap();
    let gate = m.env.cas.hold_read_file("big");
    let reader = {
        let m = Arc::clone(&m);
        std::thread::spawn(move || {
            m.fs.read(owner(), big, fh, (WINDOW - 4096) as u64, 8192)
                .unwrap()
        })
    };
    assert!(gate.wait_held(1));
    let (sender, receiver) = mpsc::channel();
    let checkout = {
        let m = Arc::clone(&m);
        std::thread::spawn(move || {
            m.handler().checkout(&other, None).unwrap();
            let _ = sender.send(());
        })
    };
    // Give a checkout that does not wait for the read time to finish.
    let _ = receiver.recv_timeout(Duration::from_secs(1));
    gate.open();
    let reply = reader.join().unwrap();
    checkout.join().unwrap();
    assert_eq!(reply.len(), 8192);
    assert!(
        reply.iter().all(|byte| *byte == reply[0]),
        "the reply mixes the old and the new content"
    );
}
