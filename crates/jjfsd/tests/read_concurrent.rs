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

//! A clean file's `ReadFile`, and the first request for jj-daemon's
//! descriptor of a file over 512 KiB, run without the store lock: other
//! requests go on while they wait, and what they got is kept only if the file
//! is still the content asked for. Driven through vfs_core from several
//! threads, as FUSE request threads would, with `FakeCas` holding the call.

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
/// longer than 5 s, as it would waiting for a held call to jj-daemon.
fn finishes<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(f());
    });
    receiver
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| panic!("{what} waited for another file's call to jj-daemon"))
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

/// Content jj-daemon could not fetch fails the read, asked without the store
/// lock too, without a second wait through `ReadFile`.
#[test]
fn content_that_could_not_be_fetched_fails_the_read_without_read_file() {
    let cas = Arc::new(FakeCas::new());
    let content = vec![7; (512 << 10) + 1];
    let root = cas.insert_tree(vec![sized(&cas, "big", &content)]);
    cas.serve_content(Box::new(|content| Some(cached(content))));
    cas.inject_error(Rpc::OpenContent, VfsError::eio("jj-server sent nothing"));
    let m = Mount::new(cas, root);
    let (ino, fh) = open(&m, "big", libc::O_RDONLY);
    let error = m.fs.read(owner(), ino, fh, 0, 1 << 20).unwrap_err();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    let calls = m.env.cas.calls();
    assert_eq!((calls.open_content, calls.read_file), (1, 0));
}

/// A failure from a fetch made without the store lock, `ReadFile` or the
/// descriptor, fails the kernel's immediate retry of the read at once, with
/// no second call; a read after `FAILURE_HOLD` asks again.
#[test]
fn an_unlocked_fetch_failure_fails_the_retry_at_once_then_asks_again() {
    let cas = Arc::new(FakeCas::new());
    let content = vec![7; (512 << 10) + 1];
    let root = cas.insert_tree(vec![
        sized(&cas, "a.txt", b"alpha"),
        sized(&cas, "big", &content),
    ]);
    cas.serve_content(Box::new(|content| Some(cached(content))));
    cas.inject_error(Rpc::ReadFile, VfsError::eio("jj-server sent nothing"));
    cas.inject_error(Rpc::OpenContent, VfsError::eio("jj-server sent nothing"));
    let m = Mount::new(cas, root);
    for path in ["a.txt", "big"] {
        let (ino, fh) = open(&m, path, libc::O_RDONLY);
        m.fs.read(owner(), ino, fh, 0, 4096).unwrap_err();
        let retry = m.fs.read(owner(), ino, fh, 0, 4096).unwrap_err();
        assert_eq!(retry.errno(), libc::EIO, "{path}: {retry}");
    }
    let calls = m.env.cas.calls();
    assert_eq!((calls.read_file, calls.open_content), (1, 1));

    m.env.cas.clear_error(Rpc::ReadFile);
    m.env.cas.clear_error(Rpc::OpenContent);
    std::thread::sleep(Duration::from_millis(1100));
    for (path, want) in [("a.txt", &b"alpha"[..]), ("big", &content[..])] {
        let ino = m.ino(path);
        let fh =
            m.fs.open(owner(), ino, OpenFlags::new(libc::O_RDONLY))
                .unwrap()
                .fh;
        // The handles opened above are still open, so this is no new file.
        assert_eq!(
            m.fs.read(owner(), ino, fh, 0, 1 << 20).unwrap(),
            want,
            "{path}"
        );
    }
    let calls = m.env.cas.calls();
    assert_eq!((calls.read_file, calls.open_content), (2, 2));
}

/// A failed fetch stands while the file is open, and for the content that it
/// was about. A read right after the file was opened again asks jj-daemon.
#[test]
fn a_fetch_failure_does_not_outlive_the_last_handle() {
    let cas = Arc::new(FakeCas::new());
    let content = vec![7; (512 << 10) + 1];
    let root = cas.insert_tree(vec![
        sized(&cas, "a.txt", b"alpha"),
        sized(&cas, "big", &content),
    ]);
    cas.serve_content(Box::new(|content| Some(cached(content))));
    let away = VfsError::eio("jj-server sent nothing");
    cas.inject_error(Rpc::ReadFile, away.clone());
    cas.inject_error(Rpc::OpenContent, away);
    let m = Mount::new(cas, root);
    for path in ["a.txt", "big"] {
        let (ino, fh) = open(&m, path, libc::O_RDONLY);
        m.fs.read(owner(), ino, fh, 0, 4096).unwrap_err();
        m.fs.release(owner(), ino, fh).unwrap();
    }
    m.env.cas.clear_error(Rpc::ReadFile);
    m.env.cas.clear_error(Rpc::OpenContent);
    for (path, want) in [("a.txt", &b"alpha"[..]), ("big", &content[..])] {
        let (ino, fh) = open(&m, path, libc::O_RDONLY);
        let read = m.fs.read(owner(), ino, fh, 0, 1 << 20).unwrap();
        assert!(read == want, "{path}: {} bytes", read.len());
    }
}

/// The `ReadFile` made without the store lock gives the file's size too.
#[test]
fn an_unlocked_read_file_is_given_the_file_size() {
    let m = Mount::fixture();
    assert_eq!(m.read("a.txt"), b"alpha");
    assert_eq!(m.env.cas.read_sizes(), [Some(5)]);
}

/// Two unlocked fetches of one file over two windows, A at 0 and B at
/// 4 MiB, each held by its own gate; A fails and B succeeds, finishing in the
/// order `a_first` gives. Then a read C at 8 MiB, outside both, must ask
/// jj-daemon rather than get A's failure: B succeeded after A started.
fn a_fails_b_succeeds_then_c_asks(a_first: bool) {
    let cas = Arc::new(FakeCas::new());
    let content: Vec<u8> = (0..(9usize << 20)).map(|i| (i % 251) as u8).collect();
    let root = cas.insert_tree(vec![sized(&cas, "big", &content)]);
    let m = Arc::new(Mount::new(cas, root));
    let (ino, fh) = open(&m, "big", libc::O_RDONLY);
    let read_at = |offset: u64| {
        let m = Arc::clone(&m);
        std::thread::spawn(move || m.fs.read(owner(), ino, fh, offset, 4096))
    };
    let gate_a = m.env.cas.hold_read_file("big");
    let a = read_at(0);
    assert!(gate_a.wait_held(1));
    let gate_b = m.env.cas.hold_read_file("big");
    let b = read_at(4 << 20);
    assert!(gate_b.wait_held(1));

    let fail_a = || {
        m.env
            .cas
            .inject_error(Rpc::ReadFile, VfsError::eio("jj-server sent nothing"));
        gate_a.open();
        let error = a.join().unwrap().unwrap_err();
        m.env.cas.clear_error(Rpc::ReadFile);
        error
    };
    if a_first {
        fail_a();
        gate_b.open();
        assert_eq!(
            b.join().unwrap().unwrap(),
            content[4 << 20..(4 << 20) + 4096]
        );
    } else {
        gate_b.open();
        assert_eq!(
            b.join().unwrap().unwrap(),
            content[4 << 20..(4 << 20) + 4096]
        );
        fail_a();
    }
    let reads = m.env.cas.calls().read_file;
    m.env.cas.hold_read_file("big").open();
    let c = m.fs.read(owner(), ino, fh, 8 << 20, 4096).unwrap();
    assert_eq!(c, content[8 << 20..(8 << 20) + 4096]);
    assert_eq!(m.env.cas.calls().read_file, reads + 1);
}

/// A fails, then B, started after A, succeeds: B clears A's failure.
#[test]
fn a_later_success_clears_an_earlier_failure() {
    a_fails_b_succeeds_then_c_asks(true);
}

/// B succeeds, then A, started before B, fails: A's failure is not
/// remembered.
#[test]
fn an_earlier_fetch_failing_after_a_later_success_is_not_remembered() {
    a_fails_b_succeeds_then_c_asks(false);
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

/// A mount of a clean `big` file over 512 KiB whose content jj-daemon hands
/// over as a descriptor, and of `a.txt`, with a gate holding every request
/// for `big`'s descriptor.
fn held_descriptor_mount(content: &[u8]) -> (Arc<Mount>, ReadGate) {
    let cas = Arc::new(FakeCas::new());
    let root = cas.insert_tree(vec![
        sized(&cas, "a.txt", b"alpha"),
        sized(&cas, "big", content),
    ]);
    cas.serve_content(Box::new(|content| Some(cached(content))));
    let gate = cas.hold_open_content("big");
    (Arc::new(Mount::new(cas, root)), gate)
}

/// Whether no slot for open files is taken: with one slot in all, it can
/// be taken.
fn slots_all_free(m: &Mount) -> bool {
    let overlay = &m.env.overlay;
    overlay.set_max_held_files(1);
    let free = overlay.take_hold_slot();
    if free {
        overlay.give_back_hold_slot();
    }
    overlay.set_max_held_files(1 << 20);
    free
}

#[test]
fn a_read_of_another_file_goes_on_while_a_descriptor_is_asked_for() {
    let content = vec![7; (512 << 10) + 1];
    let (m, gate) = held_descriptor_mount(&content);
    let (big, big_fh) = open(&m, "big", libc::O_RDONLY);
    let (a, a_fh) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = read_on_thread(&m, big, big_fh);
    assert!(gate.wait_held(1));

    let other = Arc::clone(&m);
    let a_content = finishes("a read of a.txt", move || {
        other.fs.read(owner(), a, a_fh, 0, 1 << 20).unwrap()
    });
    assert_eq!(a_content, b"alpha");

    gate.open();
    assert_eq!(reader.join().unwrap(), content);
    let calls = m.env.cas.calls();
    assert_eq!((calls.open_content, calls.read_file), (1, 1));
}

#[test]
fn a_write_while_a_descriptor_is_asked_for_drops_it() {
    let (m, gate) = held_descriptor_mount(&vec![7; (512 << 10) + 1]);
    let (big, fh) = open(&m, "big", libc::O_RDONLY);
    let reader = read_on_thread(&m, big, fh);
    assert!(gate.wait_held(1));
    // The waiting request holds the one slot.
    m.env.overlay.set_max_held_files(1);
    assert!(
        !m.env.overlay.take_hold_slot(),
        "the request gave its slot back early"
    );

    let writer = Arc::clone(&m);
    finishes("a write of big", move || writer.write("big", b"new"));

    gate.open();
    assert_eq!(reader.join().unwrap(), b"new");
    assert!(slots_all_free(&m), "the dropped descriptor kept its slot");
}

#[test]
fn a_checkout_while_a_descriptor_is_asked_for_never_serves_the_old_content() {
    let size = (512 << 10) + 1;
    let (m, gate) = held_descriptor_mount(&vec![b'o'; size]);
    let (big, fh) = open(&m, "big", libc::O_RDONLY);
    let reader = read_on_thread(&m, big, fh);
    assert!(gate.wait_held(1));

    // Same size: only the file id tells the two contents apart.
    let cas = &m.env.cas;
    let other = cas.insert_tree(vec![
        sized(cas, "a.txt", b"alpha"),
        sized(cas, "big", &vec![b'n'; size]),
    ]);
    let checkout = Arc::clone(&m);
    finishes("a checkout", move || {
        checkout.handler().checkout(&other, None).unwrap()
    });

    gate.open();
    // The read ends after the checkout, so it reads the new content.
    assert_eq!(reader.join().unwrap(), vec![b'n'; size]);
    assert_eq!(
        m.fs.read(owner(), big, fh, 0, 1 << 20).unwrap(),
        vec![b'n'; size]
    );
}

#[test]
fn a_read_of_another_file_goes_on_while_a_file_without_a_descriptor_is_read() {
    let cas = Arc::new(FakeCas::new());
    let content = vec![7; (512 << 10) + 1];
    let root = cas.insert_tree(vec![
        sized(&cas, "a.txt", b"alpha"),
        sized(&cas, "big", &content),
    ]);
    // jj-daemon hands over no descriptor (as when it answers "use
    // ReadFile"): the read's ReadFile follows, still without the lock.
    cas.serve_content(Box::new(|_| None));
    let gate = cas.hold_read_file("big");
    let m = Arc::new(Mount::new(cas, root));
    let (big, big_fh) = open(&m, "big", libc::O_RDONLY);
    let (a, a_fh) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = read_on_thread(&m, big, big_fh);
    assert!(gate.wait_held(1));

    let other = Arc::clone(&m);
    let a_content = finishes("a read of a.txt", move || {
        other.fs.read(owner(), a, a_fh, 0, 1 << 20).unwrap()
    });
    assert_eq!(a_content, b"alpha");

    gate.open();
    assert_eq!(reader.join().unwrap(), content);
    let calls = m.env.cas.calls();
    assert_eq!((calls.open_content, calls.read_file), (1, 2));
}

/// Two first reads of one file over 512 KiB, at ranges no window shares, both
/// without a descriptor: each makes its `ReadFile` without the lock, and both
/// replies are kept, so nothing is fetched again under the lock.
#[test]
fn two_first_reads_without_a_descriptor_keep_both_read_files() {
    let cas = Arc::new(FakeCas::new());
    let size = (5 << 20) + 1;
    let content: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let root = cas.insert_tree(vec![sized(&cas, "big", &content)]);
    cas.serve_content(Box::new(|_| None));
    let gate = cas.hold_read_file("big");
    let m = Arc::new(Mount::new(cas, root));
    let (big, first) = open(&m, "big", libc::O_RDONLY);
    let (_, second) = open(&m, "big", libc::O_RDONLY);
    let head = read_on_thread(&m, big, first);
    let tail = {
        let m = Arc::clone(&m);
        std::thread::spawn(move || m.fs.read(owner(), big, second, 5 << 20, 4096).unwrap())
    };
    assert!(gate.wait_held(2));
    gate.open();
    assert_eq!(head.join().unwrap(), content[..1 << 20]);
    assert_eq!(tail.join().unwrap(), content[5 << 20..]);
    assert_eq!(m.env.cas.calls().read_file, 2);
}

/// A read without a slot whose `ReadFile` fails, while another read of the
/// same file waits for a descriptor: the failure does not settle the file on
/// `ReadFile`, so the descriptor is kept and serves the other read.
#[test]
fn a_failed_read_without_a_descriptor_keeps_another_reads_descriptor() {
    let content = vec![7; (512 << 10) + 1];
    let (m, gate) = held_descriptor_mount(&content);
    m.env.overlay.set_max_held_files(1);
    let (big, first) = open(&m, "big", libc::O_RDONLY);
    let (_, second) = open(&m, "big", libc::O_RDONLY);
    let reader = read_on_thread(&m, big, first);
    assert!(gate.wait_held(1));

    m.env
        .cas
        .inject_error(Rpc::ReadFile, VfsError::unavailable("jj-daemon is down"));
    let other = Arc::clone(&m);
    let failed = finishes("a read of big without a slot", move || {
        other.fs.read(owner(), big, second, 0, 4096)
    });
    assert!(failed.is_err());

    gate.open();
    assert_eq!(reader.join().unwrap(), content);
    assert_eq!(m.env.cas.calls().read_file, 1);
    m.env.overlay.set_max_held_files(1 << 20);
}

/// A `ReadFile` asked for at a path a checkout then moved the file away
/// from (same file id and size): jj-daemon may answer by path, so its
/// reply is not kept and the read runs again at the new path.
#[test]
fn a_read_file_for_a_path_a_checkout_moved_the_file_from_is_not_kept() {
    let cas = Arc::new(FakeCas::new());
    let id = cas.insert_file(b"alpha");
    let entry = |name: &str| TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: id.clone(),
            executable: false,
            size: Some(5),
        },
    };
    let root = cas.insert_tree(vec![entry("old")]);
    let other = cas.insert_tree(vec![entry("new")]);
    let gate = cas.hold_read_file("old");
    let m = Arc::new(Mount::new(cas, root));
    let (ino, fh) = open(&m, "old", libc::O_RDONLY);
    let reader = read_on_thread(&m, ino, fh);
    assert!(gate.wait_held(1));

    m.env.cas.inject_error_at(
        Rpc::ReadFile,
        "old",
        VfsError::permission_denied("no access to old"),
    );
    let moved = Arc::clone(&m);
    finishes("a rename, a snapshot and a checkout", move || {
        moved.rename("old", "new");
        let snapshot = moved.handler().snapshot().unwrap();
        moved
            .handler()
            .checkout(&other, Some(snapshot.snapshot_gen))
            .unwrap();
    });

    gate.open();
    assert_eq!(reader.join().unwrap(), b"alpha");
}

/// A `ReadFile` planned for a size that a checkout then changed (same file
/// id and path, the executable bit set, a tree that lists 3 bytes) is not
/// kept: the read is planned again for the new size, under the lock. (The
/// listing is shorter than the content, so that read fails, as any reply
/// longer than the size does.)
#[test]
fn a_read_file_for_a_size_a_checkout_changed_is_not_kept() {
    let cas = Arc::new(FakeCas::new());
    let id = cas.insert_file(b"alpha");
    let entry = |executable: bool, size: u64| TreeEntry {
        name: "a.txt".to_owned(),
        kind: TreeEntryKind::File {
            file_id: id.clone(),
            executable,
            size: Some(size),
        },
    };
    let root = cas.insert_tree(vec![entry(false, 5)]);
    let other = cas.insert_tree(vec![entry(true, 3)]);
    let gate = cas.hold_read_file("a.txt");
    let m = Arc::new(Mount::new(cas, root));
    let (ino, fh) = open(&m, "a.txt", libc::O_RDONLY);
    let reader = {
        let m = Arc::clone(&m);
        std::thread::spawn(move || m.fs.read(owner(), ino, fh, 0, 1 << 20))
    };
    assert!(gate.wait_held(1));

    let changed = Arc::clone(&m);
    finishes("a checkout", move || {
        let snapshot = changed.handler().snapshot().unwrap();
        changed
            .handler()
            .checkout(&other, Some(snapshot.snapshot_gen))
            .unwrap();
    });

    gate.open();
    assert!(reader.join().unwrap().is_err());
    assert_eq!(m.env.cas.read_ranges(), [(0, Some(6)), (0, Some(4))]);
}

/// A plain `ReadFile` that fails while another read kept a descriptor
/// (a checkout that set the executable bit, same file id, reset the answer
/// meanwhile) does not fail its read: the descriptor serves it.
#[test]
fn a_failed_read_file_is_served_by_a_descriptor_kept_meanwhile() {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    let cas = Arc::new(FakeCas::new());
    let content: Vec<u8> = (0..(5usize << 20) + 1).map(|i| (i % 251) as u8).collect();
    let id = cas.insert_file(&content);
    let entry = |executable: bool| TreeEntry {
        name: "big".to_owned(),
        kind: TreeEntryKind::File {
            file_id: id.clone(),
            executable,
            size: Some(content.len() as u64),
        },
    };
    let root = cas.insert_tree(vec![entry(false)]);
    let other = cas.insert_tree(vec![entry(true)]);
    // No descriptor at first: the file settles on `ReadFile`.
    let serve = Arc::new(AtomicBool::new(false));
    {
        let serve = Arc::clone(&serve);
        cas.serve_content(Box::new(move |content| {
            serve.load(Ordering::SeqCst).then(|| cached(content))
        }));
    }
    let m = Arc::new(Mount::new(cas, root));
    let (ino, fh) = open(&m, "big", libc::O_RDONLY);
    assert_eq!(
        m.fs.read(owner(), ino, fh, 0, 4096).unwrap(),
        content[..4096]
    );

    let gate = m.env.cas.hold_read_file("big");
    let far = 4 << 20;
    let reader = {
        let m = Arc::clone(&m);
        std::thread::spawn(move || m.fs.read(owner(), ino, fh, far as u64, 4096))
    };
    assert!(gate.wait_held(1));
    let changed = Arc::clone(&m);
    finishes("a checkout", move || {
        let snapshot = changed.handler().snapshot().unwrap();
        changed
            .handler()
            .checkout(&other, Some(snapshot.snapshot_gen))
            .unwrap();
    });
    serve.store(true, Ordering::SeqCst);
    let other = Arc::clone(&m);
    let first = finishes("a read that keeps a descriptor", move || {
        other.fs.read(owner(), ino, fh, 0, 10).unwrap()
    });
    assert_eq!(first, content[..10]);

    m.env
        .cas
        .inject_error(Rpc::ReadFile, VfsError::eio("jj-server sent nothing"));
    gate.open();
    assert_eq!(reader.join().unwrap().unwrap(), content[far..far + 4096]);
}

/// A handoff that fails while another read, without a slot, filled the
/// window does not fail its read: the window serves it.
#[test]
fn a_failed_handoff_is_dropped_when_another_reader_filled_the_window() {
    let content = vec![7; (512 << 10) + 1];
    let (m, gate) = held_descriptor_mount(&content);
    m.env.overlay.set_max_held_files(1);
    let (big, first) = open(&m, "big", libc::O_RDONLY);
    let (_, second) = open(&m, "big", libc::O_RDONLY);
    let reader = {
        let m = Arc::clone(&m);
        std::thread::spawn(move || m.fs.read(owner(), big, first, 0, 1 << 20))
    };
    assert!(gate.wait_held(1));

    let other = Arc::clone(&m);
    let read = finishes("a read of big without a slot", move || {
        other.fs.read(owner(), big, second, 0, 4096).unwrap()
    });
    assert_eq!(read, content[..4096]);

    m.env
        .cas
        .inject_error(Rpc::OpenContent, VfsError::eio("jj-server sent nothing"));
    gate.open();
    assert_eq!(reader.join().unwrap().unwrap(), content);
    m.env.overlay.set_max_held_files(1 << 20);
}

/// A descriptor asked for at a path a checkout then moved the file away
/// from (same file id and size) is not kept: jj-daemon may answer by path,
/// so the read asks again at the new path.
#[test]
fn a_descriptor_for_a_path_a_checkout_moved_the_file_from_is_not_kept() {
    let cas = Arc::new(FakeCas::new());
    let content = vec![7; (512 << 10) + 1];
    let id = cas.insert_file(&content);
    let entry = |name: &str| TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: id.clone(),
            executable: false,
            size: Some(content.len() as u64),
        },
    };
    let root = cas.insert_tree(vec![entry("old")]);
    let other = cas.insert_tree(vec![entry("new")]);
    cas.serve_content(Box::new(|content| Some(cached(content))));
    let gate = cas.hold_open_content("old");
    let m = Arc::new(Mount::new(cas, root));
    let (ino, fh) = open(&m, "old", libc::O_RDONLY);
    let reader = read_on_thread(&m, ino, fh);
    assert!(gate.wait_held(1));

    let moved = Arc::clone(&m);
    finishes("a rename, a snapshot and a checkout", move || {
        moved.rename("old", "new");
        let snapshot = moved.handler().snapshot().unwrap();
        moved
            .handler()
            .checkout(&other, Some(snapshot.snapshot_gen))
            .unwrap();
    });

    gate.open();
    assert_eq!(reader.join().unwrap(), content);
    let asked: Vec<_> = m
        .env
        .cas
        .call_log()
        .into_iter()
        .filter(|call| call.rpc == Rpc::OpenContent)
        .map(|call| call.repo_path)
        .collect();
    assert_eq!(asked, [Some("old".to_owned()), Some("new".to_owned())]);
}

/// A `ReadFile` reply dropped for its path does not settle the file on
/// `ReadFile`: the read after the checkout asks for the descriptor again.
#[test]
fn a_read_file_not_kept_for_its_path_leaves_the_descriptor_unasked() {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    let cas = Arc::new(FakeCas::new());
    let content: Vec<u8> = (0..(5usize << 20) + 1).map(|i| (i % 251) as u8).collect();
    let id = cas.insert_file(&content);
    let entry = |name: &str| TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: id.clone(),
            executable: false,
            size: Some(content.len() as u64),
        },
    };
    let root = cas.insert_tree(vec![entry("old")]);
    let other = cas.insert_tree(vec![entry("new")]);
    // No descriptor for the first request, one after the checkout.
    let serve = Arc::new(AtomicBool::new(false));
    {
        let serve = Arc::clone(&serve);
        cas.serve_content(Box::new(move |content| {
            serve.load(Ordering::SeqCst).then(|| cached(content))
        }));
    }
    let gate = cas.hold_read_file("old");
    let m = Arc::new(Mount::new(cas, root));
    let (ino, fh) = open(&m, "old", libc::O_RDONLY);
    let reader = read_on_thread(&m, ino, fh);
    assert!(gate.wait_held(1));
    let moved = Arc::clone(&m);
    finishes("a rename, a snapshot and a checkout", move || {
        moved.rename("old", "new");
        let snapshot = moved.handler().snapshot().unwrap();
        moved
            .handler()
            .checkout(&other, Some(snapshot.snapshot_gen))
            .unwrap();
    });
    serve.store(true, Ordering::SeqCst);
    gate.open();
    assert_eq!(reader.join().unwrap(), content[..1 << 20]);
    assert_eq!(m.env.cas.calls().open_content, 2);
}

/// A read without a slot whose `ReadFile` reply is too short fails, and does
/// not settle the file on `ReadFile`: another read's descriptor is kept.
#[test]
fn a_short_read_without_a_descriptor_keeps_another_reads_descriptor() {
    let content = vec![7; (512 << 10) + 1];
    let (m, gate) = held_descriptor_mount(&content);
    m.env.overlay.set_max_held_files(1);
    let (big, first) = open(&m, "big", libc::O_RDONLY);
    let (_, second) = open(&m, "big", libc::O_RDONLY);
    let reader = read_on_thread(&m, big, first);
    assert!(gate.wait_held(1));

    m.env.cas.cap_read_file(Some(100));
    let other = Arc::clone(&m);
    let failed = finishes("a read of big without a slot", move || {
        other.fs.read(owner(), big, second, 0, 4096)
    });
    assert!(failed.is_err());

    gate.open();
    assert_eq!(reader.join().unwrap(), content);
    assert_eq!(m.env.cas.calls().read_file, 1);
    m.env.overlay.set_max_held_files(1 << 20);
}
