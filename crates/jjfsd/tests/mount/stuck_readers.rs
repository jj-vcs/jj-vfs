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

//! Many programs wait for what never comes, and everything else on the mount
//! still answers.

use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use jjfsd::cas_grpc::CALL_TIMEOUT;

use crate::fixture::Tree;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::connection_setting;
use crate::subject::stop;
use crate::subject::within;

const READERS: usize = 300;
const LIMIT: Duration = Duration::from_secs(5);
/// How long one listing or stat may take next to stuck readers. A fifth of the
/// idle deadline of a jj-daemon call, which a stuck read waits out: far above
/// what a busy machine adds to a call, and still well short of that wait.
const ONE_LOOK: Duration = Duration::from_secs(CALL_TIMEOUT.as_secs() / 5);

/// Lists every directory under `root` and stats every name in it, one call
/// after another, as `ls -lR` does. Returns the number of calls and the slowest
/// of them, with its path.
fn look_at_everything(root: &Path) -> (usize, Duration, PathBuf) {
    let mut times = Vec::new();
    let mut time = |path: &Path, call: &mut dyn FnMut()| {
        let start = Instant::now();
        call();
        times.push((start.elapsed(), path.to_owned()));
    };
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        let mut names = Vec::new();
        time(&directory, &mut || {
            names = fs::read_dir(&directory)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
        });
        for path in names {
            time(&path, &mut || {
                if fs::symlink_metadata(&path).unwrap().is_dir() {
                    directories.push(path.clone());
                }
            });
        }
    }
    let calls = times.len();
    let (slowest, path) = times.into_iter().max().expect("the root is listed");
    (calls, slowest, path)
}

#[test]
fn listings_and_stats_answer_while_300_readers_are_stuck() {
    if !can_mount() {
        return;
    }
    let mut tree = Tree::new();
    for n in 0..READERS {
        let mut content = vec![0; 600 << 10];
        content[..8].copy_from_slice(&n.to_le_bytes());
        tree = tree.file(&format!("large/{n}"), content);
    }
    tree = tree.file("small", "small");
    // Nobody has looked at these yet.
    for n in 0..50 {
        tree = tree.file(&format!("cold/{n}/file"), format!("{n}"));
    }
    let server = Server::new(&tree);
    *server.daemon.fake.read_chunk.lock().unwrap() = Some(64 << 10);
    *server.daemon.fake.read_stall_after.lock().unwrap() = Some(0);
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);

    let ended = Arc::new(AtomicUsize::new(0));
    let opened = Arc::new(AtomicUsize::new(0));
    let readers: Vec<_> = (0..READERS)
        .map(|n| {
            let path = place.mount().join(format!("large/{n}"));
            let (ended, opened) = (ended.clone(), opened.clone());
            std::thread::spawn(move || {
                let mut file = File::open(path).unwrap();
                opened.fetch_add(1, Ordering::SeqCst);
                let mut bytes = [0; 8];
                let read = file.read_exact(&mut bytes);
                ended.fetch_add(1, Ordering::SeqCst);
                read.map(|()| assert_eq!(usize::from_le_bytes(bytes), n))
            })
        })
        .collect();
    let count = opened.clone();
    within(Duration::from_secs(30), move || {
        while count.load(Ordering::SeqCst) < READERS {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(ended.load(Ordering::SeqCst), 0, "they are not stuck");

    let mut slowest = Duration::ZERO;
    for n in 0..50 {
        let dir = place.mount().join(format!("cold/{n}"));
        let (_, took) = within(LIMIT, move || {
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
            assert_eq!(
                fs::metadata(dir.join("file")).unwrap().len(),
                1 + u64::from(n > 9)
            );
        });
        slowest = slowest.max(took);
    }
    // Each call is timed on its own: hundreds of them one after another add up
    // to more than any small limit on a busy machine. The overall limit only
    // catches a hang: 600 s is over a second for each of the ~470 calls, a
    // thousand times what they take on a busy machine.
    let mount = place.mount();
    let ((calls, slowest_look, slowest_path), took) =
        within(Duration::from_secs(600), move || look_at_everything(&mount));
    assert!(
        slowest_look < ONE_LOOK,
        "{slowest_path:?} took {slowest_look:?}"
    );
    let threads = fs::read_dir(format!("/proc/{}/task", jjfsd.id()))
        .unwrap()
        .count();
    assert_eq!(
        ended.load(Ordering::SeqCst),
        0,
        "they are not stuck any more"
    );
    eprintln!(
        "MEASURED {READERS} stuck readers: slowest of 50 cold ls+stat {slowest:?}, {calls} calls \
         listing all in {took:?}, slowest {slowest_look:?}, {threads} threads"
    );

    // jj-daemon answers new calls again. Those that are stuck stay so until
    // their deadline, and a small file does not wait for them.
    *server.daemon.fake.read_stall_after.lock().unwrap() = None;
    let small = place.mount().join("small");
    let (bytes, took) = within(LIMIT, move || fs::read(small).unwrap());
    assert_eq!(bytes, b"small");
    eprintln!("MEASURED a small file next to them: {took:?}");

    let (good, took) = within(Duration::from_secs(120), move || {
        readers
            .into_iter()
            .map(|reader| reader.join().unwrap())
            .filter(|read| match read {
                Ok(_) => true,
                Err(error) => {
                    assert_eq!(error.raw_os_error(), Some(libc::EIO));
                    false
                }
            })
            .count()
    });
    eprintln!("MEASURED all {READERS} readers ended after {took:?}, {good} of them with bytes");
    // Whoever failed can read it now.
    let mount = place.mount();
    let (_, took) = within(Duration::from_secs(120), move || {
        for n in 0..READERS {
            let mut bytes = [0; 8];
            let mut file = File::open(mount.join(format!("large/{n}"))).unwrap();
            file.read_exact(&mut bytes).unwrap();
            assert_eq!(usize::from_le_bytes(bytes), n);
        }
    });
    eprintln!("MEASURED all of them read again: {took:?}");
    stop(jjfsd);
}

/// On a slow link the later ones wait for several downloads of others. As long
/// as those move, nobody gives up, and a small file does not wait for any.
#[test]
fn every_reader_on_a_slow_link_gets_its_file() {
    if !can_mount() {
        return;
    }
    const READERS: usize = 32;
    const SIZE: usize = 1 << 20;
    let mut tree = Tree::new().file("small/file", "small");
    for n in 0..READERS {
        tree = tree.file(&format!("large/{n}"), vec![n as u8; SIZE]);
    }
    let server = Server::new(&tree);
    // 1.6 s for each.
    *server.daemon.fake.read_chunk.lock().unwrap() = Some(64 << 10);
    *server.daemon.fake.read_delay.lock().unwrap() = Duration::from_millis(100);
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    let readers: Vec<_> = (0..READERS)
        .map(|n| {
            let path = place.mount().join(format!("large/{n}"));
            std::thread::spawn(move || fs::read(path))
        })
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    let small = place.mount().join("small/file");
    let (bytes, _) = within(LIMIT, move || fs::read(small).unwrap());
    assert_eq!(bytes, b"small");
    assert!(readers.iter().any(|reader| !reader.is_finished()));
    let (read, took) = within(Duration::from_secs(120), move || {
        let join = |reader: std::thread::JoinHandle<_>| reader.join().unwrap();
        readers.into_iter().map(join).collect::<Vec<_>>()
    });
    for (n, bytes) in read.into_iter().enumerate() {
        assert!(bytes.unwrap() == vec![n as u8; SIZE], "{n}");
    }
    eprintln!("MEASURED {READERS} readers of 1 MiB over a slow link: {took:?}");
    stop(jjfsd);
}

/// As many files come slowly as there are threads that take requests. None of
/// those threads waits for them: whatever needs no jj-daemon answers at once.
#[test]
fn slow_downloads_hold_no_thread_that_takes_requests() {
    if !can_mount() {
        return;
    }
    const THREADS: usize = 8;
    const SIZE: usize = 1 << 20;
    let mut tree = Tree::new()
        .file("cached", "cached")
        .file("not looked at", "text");
    for n in 0..THREADS {
        tree = tree.file(&format!("slow-{n}"), vec![n as u8; SIZE]);
    }
    let server = Server::new(&tree);
    let fake = server.daemon.fake.clone();
    let place = Place::new();
    let threads = THREADS.to_string();
    let mut command = place.command_with_threads(Which::CoreVfs, &server, Some(&threads));
    let jjfsd = place.start_command(Which::CoreVfs, &mut command);
    let reads_of = move |what: &str| {
        let seen = fake.seen();
        let reads = seen.iter().filter(|call| call.starts_with("read_file"));
        reads.filter(|call| call.contains(what)).count()
    };
    // Past the page cache, so that each read reaches jjfsd.
    let mut direct = File::options();
    direct.read(true).custom_flags(libc::O_DIRECT);
    let cached = Arc::new(direct.open(place.mount().join("cached")).unwrap());
    let read_cached = move || {
        let mut bytes = [0; 4096];
        let count = cached.read_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes[..count], b"cached");
    };
    read_cached();
    assert_eq!(reads_of("cached"), 1);

    // 8 s for each, all at the same time. That is longer than `LIMIT`.
    *server.daemon.fake.read_chunk.lock().unwrap() = Some(64 << 10);
    *server.daemon.fake.read_delay.lock().unwrap() = Duration::from_millis(500);
    let readers: Vec<_> = (0..THREADS)
        .map(|n| {
            let path = place.mount().join(format!("slow-{n}"));
            std::thread::spawn(move || fs::read(path))
        })
        .collect();
    let start = Instant::now();
    while reads_of("slow-") < THREADS {
        assert!(start.elapsed() < LIMIT, "not all of them download");
        std::thread::sleep(Duration::from_millis(10));
    }

    let path = place.mount().join("not looked at");
    let (found, stat_took) = within(LIMIT, move || fs::metadata(path).unwrap());
    assert_eq!(found.len(), 4);
    let ((), read_took) = within(LIMIT, read_cached);
    assert_eq!(reads_of("cached"), 1, "it was not cached");
    assert!(readers.iter().all(|reader| !reader.is_finished()));
    eprintln!("MEASURED next to {THREADS} slow downloads: stat {stat_took:?}, read {read_took:?}");

    let (read, _) = within(Duration::from_secs(60), move || {
        let join = |reader: std::thread::JoinHandle<_>| reader.join().unwrap();
        readers.into_iter().map(join).collect::<Vec<_>>()
    });
    for (n, bytes) in read.into_iter().enumerate() {
        assert!(bytes.unwrap() == vec![n as u8; SIZE], "{n}");
    }
    stop(jjfsd);
}

/// How many wait at a time before one of them reads what does not come. Fewer
/// than the library downloads at a time, so that only threads can run out.
const WAITING: usize = 4;

/// Reads `path` on `WAITING` threads that get stuck, and `other` after that.
fn one_more_while_some_wait(size: usize) {
    if !can_mount() {
        return;
    }
    let mut tree = Tree::new().file("other", vec![7; size]);
    for n in 0..WAITING {
        tree = tree.file(&format!("stuck-{n}"), vec![n as u8; size]);
    }
    let server = Server::new(&tree);
    let fake = server.daemon.fake.clone();
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    *fake.read_stall_after.lock().unwrap() = Some(0);
    let readers: Vec<_> = (0..WAITING)
        .map(|n| {
            let path = place.mount().join(format!("stuck-{n}"));
            std::thread::spawn(move || fs::read(path))
        })
        .collect();
    let calls = fake.clone();
    within(LIMIT, move || {
        let reads = |seen: Vec<String>| seen.iter().filter(|c| c.starts_with("read_file")).count();
        // A pool that is too small lets fewer through, and then fails here.
        while reads(calls.seen()) < WAITING {
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    *fake.read_stall_after.lock().unwrap() = None;
    let other = place.mount().join("other");
    let (bytes, _) = within(LIMIT, move || fs::read(other).unwrap());
    assert!(bytes == vec![7; size]);
    assert!(readers.iter().all(|reader| !reader.is_finished()));
    // They end by the deadline of their calls.
    within(Duration::from_secs(60), move || {
        for reader in readers {
            let _ = reader.join().unwrap();
        }
    });
    stop(jjfsd);
}

#[test]
fn small_files_do_not_wait_for_each_other() {
    one_more_while_some_wait(100);
}

#[test]
fn large_files_do_not_wait_for_each_other() {
    one_more_while_some_wait(600 << 10);
}

#[test]
fn directories_do_not_wait_for_each_other() {
    if !can_mount() {
        return;
    }
    let tree = Tree::new().file("stuck/a", "a").file("other/b", "b");
    let server = Server::new(&tree);
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    // The root is here, so that the next tree is the one of `stuck`.
    assert_eq!(fs::read_dir(place.mount()).unwrap().count(), 3);
    let held = server.daemon.fake.tree_reply.arm();
    let path = place.mount().join("stuck/a");
    let reader = std::thread::spawn(move || fs::read(path).unwrap());
    let release = held.recv_timeout(LIMIT).unwrap();
    let path = place.mount().join("other/b");
    let (bytes, _) = within(LIMIT, move || fs::read(path).unwrap());
    assert_eq!(bytes, b"b");
    assert!(!reader.is_finished());
    release.send(()).unwrap();
    let (bytes, _) = within(LIMIT, move || reader.join().unwrap());
    assert_eq!(bytes, b"a");
    stop(jjfsd);
}

/// A build looks at many names in a directory whose tree comes slowly. All of
/// them wait for the one tree.
#[test]
fn links_answer_while_300_programs_wait_for_one_directory() {
    if !can_mount() {
        return;
    }
    let mut tree = Tree::new().symlink("link", "target");
    for n in 0..READERS {
        tree = tree.file(&format!("slow/{n}"), "text");
    }
    let server = Server::new(&tree);
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    // The root is here, so that the next tree is the one of `slow`.
    assert_eq!(fs::read_dir(place.mount()).unwrap().count(), 3);
    let held = server.daemon.fake.tree_reply.arm();
    let looks: Vec<_> = (0..READERS)
        .map(|n| {
            let path = place.mount().join(format!("slow/{n}"));
            std::thread::spawn(move || fs::metadata(path).map(|found| found.len()))
        })
        .collect();
    let release = held.recv_timeout(LIMIT).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    assert!(looks.iter().all(|look| !look.is_finished()));
    // jj-daemon has to be asked for its target.
    let link = place.mount().join("link");
    let (target, took) = within(LIMIT, move || fs::read_link(link).unwrap());
    assert_eq!(target.to_str(), Some("target"));
    eprintln!("MEASURED a link next to {READERS} looks into a slow directory: {took:?}");
    assert!(looks.iter().all(|look| !look.is_finished()));
    release.send(()).unwrap();
    let (sizes, _) = within(Duration::from_secs(30), move || {
        let join = |look: std::thread::JoinHandle<_>| look.join().unwrap();
        looks.into_iter().map(join).collect::<Vec<_>>()
    });
    assert!(sizes.into_iter().all(|size| size.unwrap() == 4));
    stop(jjfsd);
}

/// The kernel sends 16 reads ahead at a time, for all files together, unless it
/// is told more. A few stuck files would then hold back every other one.
#[test]
fn the_kernel_may_send_many_reads_ahead() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a", "a"));
    let place = Place::new();
    let jjfsd = place.start(Which::CoreVfs, &server);
    let setting = connection_setting(&place.mount(), "max_background");
    assert_eq!(setting.trim(), "512");
    stop(jjfsd);
}

/// Each large file that is open holds a descriptor, and shells start programs
/// with a low limit on them.
#[test]
fn the_limit_on_open_files_is_raised() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a", "a"));
    let place = Place::new();
    let direct = place.command(Which::CoreVfs, &server);
    let mut limited = Command::new("sh");
    limited
        .args(["-c", "ulimit -Sn 256 && exec \"$0\" \"$@\""])
        .arg(direct.get_program())
        .args(direct.get_args());
    let jjfsd = place.start_command(Which::CoreVfs, &mut limited);
    let limits = fs::read_to_string(format!("/proc/{}/limits", jjfsd.id())).unwrap();
    let files = limits
        .lines()
        .find(|line| line.starts_with("Max open files"))
        .unwrap();
    let [soft, hard] = [3, 4].map(|n| files.split_whitespace().nth(n).unwrap());
    assert_ne!(hard, "256", "this test needs a higher hard limit");
    assert_eq!(soft, hard);
    stop(jjfsd);
}
