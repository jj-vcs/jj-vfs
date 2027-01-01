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

//! The kernel keeps what it read from the mount, never a failure, and a large
//! file stays right although only a part of it is ever fetched at a time.

use std::fs;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;
use tonic::Code;

use crate::fixture::Tree;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::exit_within;
use crate::subject::freeze;
use crate::subject::mounted_source;
use crate::subject::stop;
use crate::subject::within;

const SOON: Duration = Duration::from_secs(20);

/// What jjfsd fetches of a large file at a time.
const WINDOW: usize = 4 << 20;

/// No two parts of it are equal, so a wrong offset shows.
fn pattern(len: usize) -> Vec<u8> {
    (0..len as u64 / 8 + 1)
        .flat_map(|n| n.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_le_bytes())
        .take(len)
        .collect()
}

#[test]
fn what_was_read_is_there_while_jjfsd_stands_still() {
    if !can_mount() {
        return;
    }
    let content = pattern(300_000);
    let tree = Tree::new()
        .file("dir/file", content.clone())
        .symlink("link", "dir/file");
    let server = Server::new(&tree);
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    let mount = place.mount();
    assert!(fs::read(mount.join("dir/file")).unwrap() == content);
    let look = move |file: &File| {
        let mut bytes = vec![0; content.len()];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert!(bytes == content);
        assert_eq!(fs::metadata(mount.join("link")).unwrap().len(), 300_000);
        assert_eq!(
            fs::read_link(mount.join("link")).unwrap(),
            Path::new("dir/file")
        );
        let absent = fs::metadata(mount.join("dir/none")).unwrap_err();
        assert_eq!(absent.raw_os_error(), Some(libc::ENOENT));
    };
    // Opened again: its pages are those of the handle that was closed.
    let file = File::open(place.mount().join("dir/file")).unwrap();
    fs::metadata(place.mount().join("link")).unwrap();
    fs::read_link(place.mount().join("link")).unwrap();
    fs::metadata(place.mount().join("dir/none")).unwrap_err();
    let process = Pid::from_child(&jjfsd);
    freeze(process);
    // Longer than a mount that can change lets the kernel keep an answer.
    std::thread::sleep(Duration::from_millis(1500));
    let (file, _) = within(SOON, move || {
        look(&file);
        file
    });
    kill_process(process, Signal::CONT).unwrap();
    // Only now: a close asks jjfsd.
    drop(file);
    stop(jjfsd);
}

/// Asks until it works. Every failure before that has to be `EIO`: `ENOENT`
/// would be a lie about a file that is there.
fn until_it_works<T>(ask: impl Fn() -> io::Result<T>) -> T {
    let deadline = Instant::now() + SOON;
    loop {
        match ask() {
            Ok(answer) => return answer,
            Err(error) => assert_eq!(error.raw_os_error(), Some(libc::EIO)),
        }
        assert!(Instant::now() < deadline, "the failure stays");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_failure_is_never_kept() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new()
        .file("dir/file", "inside")
        .file("file", "text")
        .symlink("link", "file");
    let server = Server::new(&tree);
    let fake = server.daemon.fake.clone();
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    let mount = place.mount();
    // The names of the root, which the failures below are not about.
    assert_eq!(fs::read_dir(&mount).unwrap().count(), 4);
    let refuse = |code: Option<Code>| {
        *fake.read_tree_status.lock().unwrap() = code;
        *fake.read_file_status.lock().unwrap() = code;
        *fake.read_symlink_status.lock().unwrap() = code;
    };
    refuse(Some(Code::Unavailable));
    let eio = |result: io::Result<()>| {
        assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EIO));
    };
    for _ in 0..2 {
        eio(fs::metadata(mount.join("dir/file")).map(drop));
        eio(fs::metadata(mount.join("dir/none")).map(drop));
        eio(fs::read_dir(mount.join("dir")).map(drop));
        eio(fs::read(mount.join("file")).map(drop));
        eio(fs::read_link(mount.join("link")).map(drop));
    }
    refuse(None);
    assert_eq!(
        until_it_works(|| fs::read(mount.join("dir/file"))),
        b"inside"
    );
    assert_eq!(until_it_works(|| fs::read(mount.join("file"))), b"text");
    let target = until_it_works(|| fs::read_link(mount.join("link")));
    assert_eq!(target, Path::new("file"));
    let absent = fs::metadata(mount.join("dir/none")).unwrap_err();
    assert_eq!(absent.raw_os_error(), Some(libc::ENOENT));
    stop(jjfsd);
}

#[test]
fn a_file_of_several_windows_is_read_right_backwards_and_again() {
    if !can_mount() {
        return;
    }
    let content = pattern(WINDOW + 54_321);
    let server = Server::new(&Tree::new().file("big", content.clone()));
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    let path = place.mount().join("big");
    let file = File::open(&path).unwrap();
    // No multiple of a page, so that most pages are read twice.
    const STEP: usize = 1_000_003;
    for _ in 0..2 {
        for start in (0..content.len()).step_by(STEP).rev() {
            let expected = &content[start..content.len().min(start + STEP)];
            let mut bytes = vec![0; expected.len()];
            file.read_exact_at(&mut bytes, start as u64).unwrap();
            assert!(bytes == expected, "at {start}");
        }
    }
    drop(file);
    assert!(fs::read(&path).unwrap() == content);
    stop(jjfsd);
}

/// Also the part of the file that the kernel does not have yet.
#[test]
fn a_file_that_is_open_across_the_stop_is_read_to_its_end() {
    if !can_mount() {
        return;
    }
    let content = pattern(WINDOW + 54_321);
    let server = Server::new(&Tree::new().file("big", content.clone()));
    let place = Place::new();
    let mut command = place.command(Which::CoreVfs, &server);
    command.args(["--shutdown-wait", "60"]);
    let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
    let file = File::open(place.mount().join("big")).unwrap();
    let mut bytes = vec![0; content.len()];
    let (read, rest) = bytes.split_at_mut(10);
    file.read_exact_at(read, 0).unwrap();
    jjfsd.sigterm();
    let mount = place.mount();
    within(SOON, move || {
        while mounted_source(&mount).is_some() {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    file.read_exact_at(rest, 10).unwrap();
    assert!(bytes == content);
    assert!(jjfsd.try_wait().unwrap().is_none(), "it did not wait");
    drop(file);
    assert_eq!(exit_within(&mut jjfsd, SOON).code(), Some(0));
}

/// A restart onto another `@` is a new mount: nothing the kernel kept of the
/// old tree is shown, not even for a file of the same size.
#[test]
fn a_restart_onto_another_tree_shows_the_new_one() {
    if !can_mount() {
        return;
    }
    let before = Tree::new().file("f", "one").symlink("link", "f");
    let server = Server::new(&before);
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    let mount = place.mount();
    assert_eq!(fs::read(mount.join("f")).unwrap(), b"one");
    assert_eq!(fs::read_link(mount.join("link")).unwrap(), Path::new("f"));
    fs::metadata(mount.join("new")).unwrap_err();
    stop(jjfsd);

    let after = Tree::new()
        .file("f", "two")
        .symlink("link", "g")
        .file("new", "x");
    let root = after.load(&server.daemon.fake);
    server.daemon.fake.workspaces.lock().unwrap()[0].root_tree_id = root;
    let jjfsd = place.start(Which::CoreVfs, &server);
    assert_eq!(fs::read(mount.join("f")).unwrap(), b"two");
    assert_eq!(fs::read_link(mount.join("link")).unwrap(), Path::new("g"));
    assert_eq!(fs::read(mount.join("new")).unwrap(), b"x");
    stop(jjfsd);
}

/// A cold sequential read of a large file, in the pieces `dd` or a linker
/// reads, returns its bytes, on the mount that takes changes, as a workspace
/// has it. What it asked jj-daemon for is printed: reads that the kernel sends
/// at once may arrive out of order, and one that does fetches its exact range
/// beside the window, so the count varies from run to run.
#[test]
fn a_cold_sequential_read_returns_the_file() {
    if !can_mount() {
        return;
    }
    const SIZE: usize = 10 << 20;
    let pieces = [("big-1m", 1 << 20), ("big-128k", 128 << 10)];
    let mut tree = Tree::new();
    let mut contents = Vec::new();
    for (index, (name, _)) in pieces.iter().enumerate() {
        // Different content, so that no file id is shared.
        let mut content = pattern(SIZE);
        content[0] = index as u8;
        tree = tree.file(name, content.clone());
        contents.push(content);
    }
    let server = Server::new(&tree);
    // Fewer messages; what is asked for stays the same.
    *server.daemon.fake.read_chunk.lock().unwrap() = Some(64 << 10);
    let place = Place::new();
    let jjfsd = crate::writable::start(&place, &server);
    for ((name, piece), content) in pieces.into_iter().zip(contents) {
        let started = Instant::now();
        let mut file = File::open(place.mount().join(name)).unwrap();
        let mut buffer = vec![0; piece];
        let mut read = Vec::with_capacity(SIZE);
        loop {
            let n = io::Read::read(&mut file, &mut buffer).unwrap();
            if n == 0 {
                break;
            }
            read.extend_from_slice(&buffer[..n]);
        }
        assert!(read == content, "{name}");
        let took = started.elapsed();
        let ranges: Vec<_> = (server.daemon.fake.files_read.lock().unwrap().iter())
            .filter(|read| read.path == name)
            .map(|read| (read.offset, read.length))
            .collect();
        eprintln!("{name}: {took:?}, ReadFile ranges {ranges:?}");
    }
    stop(jjfsd);
}
