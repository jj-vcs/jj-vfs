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

//! jj-daemon dies, freezes, is slow or lacks an object, and jjfsd runs out of
//! files, each while a program reads. A read never returns wrong bytes or
//! `ENOENT`, it ends, and the mount works again once the cause is gone.
//!
//! Each test prints how long things took, as a line that starts with
//! `MEASURED`.

use std::fs;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;
use std::time::Instant;

use rustix::process::Pid;
use rustix::process::Resource;

use crate::fixture::Tree;
use crate::jjfsd_guard::Jjfsd;
use crate::remote::BIG;
use crate::remote::RemoteDaemon;
use crate::remote::big;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::end;
use crate::subject::give_up_calls_soon;
use crate::subject::stop;
use crate::subject::within;

/// Longer than any read may take that fails: two call deadlines (10 s each,
/// or `SHORT_CALL_TIMEOUT`), and time for a loaded machine.
const FAILS_WITHIN: Duration = Duration::from_secs(60);

fn mount(daemon: &RemoteDaemon) -> (Place, Jjfsd) {
    mount_with(daemon, |command| command)
}

/// [`mount`], with `edit` applied to the command of jjfsd.
fn mount_with(
    daemon: &RemoteDaemon,
    edit: impl FnOnce(&mut Command) -> &mut Command,
) -> (Place, Jjfsd) {
    let place = Place::new();
    let mut command = place.command_to(Which::CoreVfs, &daemon.socket(), &place.state());
    let jjfsd = place.start_command(Which::CoreVfs, edit(&mut command));
    (place, jjfsd)
}

/// Reads one byte of `path`, tells `started`, then reads the rest.
fn read_slowly(path: PathBuf, started: std::sync::mpsc::Sender<()>) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let mut bytes = vec![0];
    file.read_exact(&mut bytes)?;
    started.send(()).unwrap();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Reads until it works, and tells how long that took.
fn read_again(path: PathBuf) -> (Vec<u8>, Duration) {
    within(FAILS_WITHIN, move || {
        loop {
            match fs::read(&path) {
                Ok(bytes) => return bytes,
                Err(error) => assert_eq!(error.raw_os_error(), Some(libc::EIO)),
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })
}

/// A daemon that is slow enough to be hit in the middle of a file.
fn slow() -> Option<Duration> {
    Some(Duration::from_millis(50))
}

/// Starts to read `big-0`, calls `harm`, and returns how the read ended.
fn read_while(place: &Place, harm: impl FnOnce()) -> (io::Result<Vec<u8>>, Duration) {
    let (started, wait) = std::sync::mpsc::channel();
    let path = place.mount().join("big-0");
    let reader = std::thread::spawn(move || read_slowly(path, started));
    wait.recv_timeout(FAILS_WITHIN).unwrap();
    harm();
    let start = Instant::now();
    let (result, _) = within(FAILS_WITHIN, move || reader.join().unwrap());
    (result, start.elapsed())
}

#[test]
fn a_killed_daemon_fails_reads_with_eio_until_it_is_back() {
    if !can_mount() {
        return;
    }
    let mut daemon = RemoteDaemon::start(slow());
    let (place, jjfsd) = mount(&daemon);
    let cold = place.mount().join("cold/b.txt");

    let (read, took) = read_while(&place, || daemon.kill());
    let error = read.unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    eprintln!("MEASURED killed mid-read: EIO after {took:?}");
    // The directory is known to exist, but not what is in it.
    let path = cold.clone();
    let (stat, took) = within(FAILS_WITHIN, move || fs::metadata(path));
    assert_eq!(stat.unwrap_err().raw_os_error(), Some(libc::EIO));
    eprintln!("MEASURED stat of a cold name with no daemon: EIO after {took:?}");

    daemon.start_again();
    let (bytes, took) = read_again(cold);
    assert_eq!(bytes, b"beta");
    eprintln!("MEASURED first good read after the restart: {took:?}");
    let (bytes, _) = read_again(place.mount().join("big-0"));
    assert!(bytes == big(0));
    stop(jjfsd);
}

#[test]
fn a_frozen_daemon_fails_reads_in_bounded_time_and_recovers() {
    if !can_mount() {
        return;
    }
    let daemon = RemoteDaemon::start(slow());
    let (place, jjfsd) = mount_with(&daemon, give_up_calls_soon);
    let cold = place.mount().join("cold/b.txt");

    let (read, took) = read_while(&place, || daemon.freeze());
    let error = read.unwrap_err();
    eprintln!("MEASURED frozen mid-read: {error} after {took:?}");
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    let path = cold.clone();
    let (stat, took) = within(FAILS_WITHIN, move || fs::metadata(path));
    let error = stat.unwrap_err();
    eprintln!("MEASURED stat of a cold name while frozen: {error} after {took:?}");
    assert_eq!(error.raw_os_error(), Some(libc::EIO));
    // What is here already needs no daemon.
    let root = place.mount();
    let (listed, took) = within(FAILS_WITHIN, move || fs::read_dir(root).unwrap().count());
    assert_eq!(listed, 7);
    eprintln!("MEASURED ls of a known directory while frozen: {took:?}");

    daemon.thaw();
    let (bytes, took) = read_again(cold);
    assert_eq!(bytes, b"beta");
    eprintln!("MEASURED first good read after the thaw: {took:?}");
    let (bytes, _) = read_again(place.mount().join("big-0"));
    assert!(bytes == big(0));
    stop(jjfsd);
}

#[test]
fn a_restart_after_both_died_serves_again() {
    if !can_mount() {
        return;
    }
    let mut daemon = RemoteDaemon::start(None);
    let (place, mut jjfsd) = mount(&daemon);
    assert!(fs::read(place.mount().join("big-1")).unwrap() == big(1));
    daemon.kill();
    jjfsd.kill().unwrap();
    // The guard removes the dead mount, as a user would.
    drop(jjfsd);
    daemon.start_again();
    let mut command = place.command_to(Which::CoreVfs, &daemon.socket(), &place.state());
    let jjfsd = place.start_command(Which::CoreVfs, &mut command);
    assert!(fs::read(place.mount().join("big-1")).unwrap() == big(1));
    stop(jjfsd);
}

#[test]
fn a_slow_link_delays_a_large_file_and_nothing_else() {
    if !can_mount() {
        return;
    }
    // 64 KiB every 100 ms: 6 MiB take about 10 s.
    let daemon = RemoteDaemon::start(Some(Duration::from_millis(100)));
    let (place, jjfsd) = mount(&daemon);
    let path = place.mount().join("big-0");
    let reader = std::thread::spawn(move || {
        let start = Instant::now();
        (fs::read(path), start.elapsed())
    });
    std::thread::sleep(Duration::from_millis(500));
    let path = place.mount().join("cold/b.txt");
    let (bytes, took) = within(FAILS_WITHIN, move || fs::read(path).unwrap());
    assert_eq!(bytes, b"beta");
    assert!(!reader.is_finished(), "the link was not slow");
    eprintln!("MEASURED a small cold file next to a slow large one: {took:?}");
    let ((bytes, took), _) = within(Duration::from_secs(120), move || reader.join().unwrap());
    assert!(bytes.unwrap() == big(0));
    let rate = BIG as f64 / took.as_secs_f64() / 1024.0;
    eprintln!("MEASURED 6 MiB over the slow link: {took:?}, {rate:.0} KiB/s");
    stop(jjfsd);
}

#[test]
fn an_object_that_is_missing_is_eio_and_is_read_once_it_is_there() {
    if !can_mount() {
        return;
    }
    let content = vec![7; 100];
    let tree = Tree::new()
        .file("late", content.clone())
        .file("dir/file", "inside");
    let server = Server::new(&tree);
    let fake = &server.daemon.fake;
    let id = crate::fixture::file_id(&content);
    let file = fake.files.lock().unwrap().remove(&id).unwrap();
    let dir_id = tree.subtree("dir").load(fake);
    let dir = fake.trees.lock().unwrap().remove(&dir_id).unwrap();
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    let late = place.mount().join("late");
    let below = place.mount().join("dir/file");

    for _ in 0..2 {
        let error = fs::read(&late).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        // Its name exists, and so does its size.
        assert_eq!(fs::metadata(&late).unwrap().len(), 100);
        let error = fs::metadata(&below).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        let error = fs::read_dir(place.mount().join("dir"))
            .and_then(|mut entries| entries.next().unwrap())
            .map(|_| ())
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }
    fake.files.lock().unwrap().insert(id, file);
    fake.trees.lock().unwrap().insert(dir_id, dir);
    for (path, expected) in [(late, &content[..]), (below, b"inside")] {
        // A failure may stand for a moment, so that not every call asks again.
        let (bytes, took) = read_again(path.clone());
        assert_eq!(bytes, expected);
        eprintln!("MEASURED {path:?} read {took:?} after its object appeared");
        assert!(took < Duration::from_secs(5), "{took:?}");
    }
    stop(jjfsd);
}

#[test]
fn a_directory_that_cannot_be_read_fails_to_open_as_with_jjfsd() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new().file("dir/file", "inside");
    let server = Server::new(&tree);
    let fake = &server.daemon.fake;
    let dir_id = tree.subtree("dir").load(fake);
    fake.trees.lock().unwrap().remove(&dir_id).unwrap();
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = Place::new();
        let jjfsd = place.start(which, &server);
        // The name is known without the tree of the directory.
        assert!(fs::metadata(place.mount().join("dir")).unwrap().is_dir());
        // This only opens it. Listing it would be the next step.
        let error = fs::read_dir(place.mount().join("dir"))
            .map(drop)
            .expect_err(&format!("{which:?}"));
        assert_eq!(error.raw_os_error(), Some(libc::EIO), "{which:?}");
        end(which, jjfsd);
    }
}

/// The limit counts what is open already, so a low one refuses every new file.
#[test]
fn without_free_descriptors_reads_fail_or_are_right_and_work_again_later() {
    if !can_mount() {
        return;
    }
    let mut tree = Tree::new()
        .file("small", "small")
        .file("dir/file", "inside");
    let content = |n: u8| vec![n; 600 << 10];
    for n in 0..8 {
        tree = tree.file(&format!("large-{n}"), content(n));
    }
    let server = Server::new(&tree);
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    let limit = |soft| {
        let process = Some(Pid::from_child(&jjfsd));
        let mut limits = rustix::process::getrlimit(Resource::Nofile);
        limits.current = soft;
        // Ours is the hard limit that it inherited.
        rustix::process::prlimit(process, Resource::Nofile, limits).unwrap();
    };
    let path = |n: u8| place.mount().join(format!("large-{n}"));

    assert!(fs::read(path(0)).unwrap() == content(0));
    limit(Some(3));
    let limits = fs::read_to_string(format!("/proc/{}/limits", jjfsd.id())).unwrap();
    let files = limits
        .lines()
        .find(|line| line.starts_with("Max open files"));
    assert_eq!(files.unwrap().split_whitespace().nth(3), Some("3"));
    let open = fs::read_dir(format!("/proc/{}/fd", jjfsd.id())).unwrap();
    assert!(open.count() > 3);
    let mut failed = 0;
    for n in 0..8 {
        match fs::read(path(n)) {
            Ok(bytes) => assert!(bytes == content(n), "{n}"),
            Err(error) => {
                assert_ne!(error.raw_os_error(), Some(libc::ENOENT), "{n}");
                failed += 1;
            }
        }
    }
    let small = fs::read(place.mount().join("small"));
    let listed = fs::read_dir(place.mount().join("dir")).map(Iterator::count);
    eprintln!(
        "MEASURED no free descriptor: {failed} of 8 large reads failed, small file {small:?}, \
         cold listing {listed:?}"
    );
    limit(Some(1024));
    for n in 0..8 {
        let (bytes, took) = read_again(path(n));
        assert!(bytes == content(n), "{n}");
        assert!(took < Duration::from_secs(5), "{took:?}");
    }
    assert_eq!(read_again(place.mount().join("dir/file")).0, b"inside");
    stop(jjfsd);
}
