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

//! Names that come and go on a writable mount, next to the default jjfsd.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::checkouts::lines;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::jjfsd_guard::Jjfsd;
use crate::state_directory::lost;
use crate::state_directory::lost_bytes;
use crate::subject::Left;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::answers;
use crate::subject::both_as_recorded;
use crate::subject::can_mount;
use crate::subject::contents;
use crate::subject::exit_within;
use crate::subject::stop;
use crate::subject::stop_with;
use crate::writable::command;
use crate::writable::shown;
use crate::writable::start;

/// Makes and removes files in every way that programs do. Returns what each
/// attempt gave: an errno, or 0.
pub fn change_names(mount: &Path) -> Vec<(&'static str, i32)> {
    let at = |name: &str| mount.join(name);
    let new = |name: &str, mode: u32| {
        let mut options = File::options();
        options.write(true).create_new(true).mode(mode);
        options.open(at(name)).map(drop)
    };
    // A file lives on without its name.
    let nameless = |name: &str| -> io::Result<()> {
        let mut options = File::options();
        let mut file = options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(at(name))?;
        fs::remove_file(at(name))?;
        file.write_all(b"still here")?;
        assert_eq!(file.metadata()?.nlink(), 0);
        let mut again = File::open(format!(
            "/proc/self/fd/{}",
            std::os::fd::AsRawFd::as_raw_fd(&file)
        ))?;
        let mut read = Vec::new();
        again.read_to_end(&mut read)?;
        assert!(read.starts_with(b"still here"));
        // Another one of this name has nothing to do with it.
        fs::write(at(name), "another")?;
        file.write_all(b"!")?;
        assert_eq!(fs::read(at(name))?, b"another");
        Ok(())
    };
    let chmod = |name: &str, mode| fs::set_permissions(at(name), fs::Permissions::from_mode(mode));
    let odd = OsStr::from_bytes(b"caf\xe9");
    let private = |path: &Path| fs::DirBuilder::new().mode(0o700).create(path);
    let fifo = Command::new("mkfifo").arg(at("fifo")).output().unwrap();
    assert!(!fifo.status.success());
    let results = [
        ("create", fs::write(at("new.txt"), "new")),
        ("create empty", new("src/empty", 0o600)),
        ("create executable", new("src/run", 0o755)),
        ("create setuid", new("src/setuid", 0o4755)),
        ("create read-only", new("src/fixed", 0o444)),
        ("create an ignored file", fs::write(at("target/o"), "o")),
        ("create what is there", new("a.txt", 0o644)),
        ("create over a directory", new("src", 0o644)),
        ("create .jj", new(".jj", 0o644)),
        ("create .jj below", new("src/.jj", 0o644)),
        ("create in .jj", new(".jj/new", 0o644)),
        ("create in no directory", new("none/new", 0o644)),
        ("create in a file", new("a.txt/new", 0o644)),
        ("create a long name", new(&"n".repeat(255), 0o644)),
        ("create a longer name", new(&"n".repeat(256), 0o644)),
        ("unlink", fs::remove_file(at("src/lib.rs"))),
        ("unlink a symlink", fs::remove_file(at("link"))),
        ("unlink an ignored file", fs::remove_file(at("target/out"))),
        ("unlink nothing", fs::remove_file(at("none"))),
        ("unlink a directory", rustix_unlink(&at("src"))),
        ("unlink .jj", rustix_unlink(&at(".jj"))),
        (
            "unlink in .jj",
            fs::remove_file(at(".jj/working_copy/type")),
        ),
        ("a tracked file without a name", nameless("a.txt")),
        ("a new file without a name", nameless("src/nameless")),
        (
            "an ignored file without a name",
            nameless("target/nameless"),
        ),
        ("symlink", symlink("a.txt", at("soft"))),
        ("symlink to nothing", symlink("no/such", at("src/dangling"))),
        ("an ignored symlink", symlink("../a.txt", at("target/soft"))),
        ("symlink over a file", symlink("x", at("a.txt"))),
        ("symlink over a symlink", symlink("x", at("soft"))),
        ("symlink to no text", symlink(odd, at("odd"))),
        ("symlink .jj", symlink("x", at(".jj"))),
        ("symlink in .jj", symlink("x", at(".jj/new"))),
        ("symlink, longer name", symlink("x", at(&"s".repeat(256)))),
        (
            "symlink, long target",
            symlink("t".repeat(4095), at("long")),
        ),
        (
            "symlink, longer target",
            symlink("t".repeat(4096), at("longer")),
        ),
        ("a new file through it", fs::write(at("src/dangling"), "x")),
        ("times of a symlink", old_times(&at("soft"))),
        ("chmod through a symlink", chmod("soft", 0o600)),
        ("cp -a", copy_all(&at("src"), &at("copy"))),
        ("mkdir", fs::create_dir(at("dir"))),
        ("mkdir below", fs::create_dir(at("dir/below"))),
        ("a file in it", fs::write(at("dir/below/x"), "x")),
        ("mkdir, private", private(&at("target/private"))),
        ("chmod of a directory", chmod("src", 0o700)),
        ("chmod of a new directory", chmod("dir", 0o1777)),
        ("chmod of an ignored one", chmod("target/private", 0o2750)),
        ("chmod of the root", chmod("", 0o750)),
        ("chmod of .jj", chmod(".jj", 0o700)),
        ("mkdir over a directory", fs::create_dir(at("src"))),
        ("mkdir over a file", fs::create_dir(at("a.txt"))),
        ("mkdir over a new file", fs::create_dir(at("src/run"))),
        ("mkdir .jj", fs::create_dir(at(".jj"))),
        ("mkdir in .jj", fs::create_dir(at(".jj/new"))),
        ("mkdir, long name", fs::create_dir(at(&"d".repeat(255)))),
        ("mkdir, longer name", fs::create_dir(at(&"d".repeat(256)))),
        ("rmdir", fs::remove_dir(at(&"d".repeat(255)))),
        ("rmdir, not empty", fs::remove_dir(at("dir"))),
        ("rmdir, not empty in the tree", fs::remove_dir(at("src"))),
        ("rmdir of a file", fs::remove_dir(at("a.txt"))),
        ("rmdir of nothing", fs::remove_dir(at("none"))),
        ("rmdir .jj", fs::remove_dir(at(".jj"))),
        ("rm -r", fs::remove_dir_all(at("src/deep"))),
        ("it is made again", fs::create_dir(at("src/deep"))),
        ("a file in that", fs::write(at("src/deep/x"), "x")),
        ("rules", fs::write(at("src/.gitignore"), "*.tmp\n")),
        ("a file by the rules", fs::write(at("src/a.tmp"), "tmp")),
        ("rules go", fs::remove_file(at("src/.gitignore"))),
        (
            "a file without the rules",
            fs::write(at("src/b.tmp"), "tmp"),
        ),
    ];
    let errno = |result: io::Result<()>| result.err().map_or(0, |it| it.raw_os_error().unwrap());
    let results = results.map(|(what, result)| (what, errno(result)));
    results.to_vec()
}

fn old_times(path: &Path) -> io::Result<()> {
    use rustix::fs::AtFlags;
    use rustix::fs::Timespec;
    use rustix::fs::Timestamps;
    let old = Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let times = Timestamps {
        last_access: old,
        last_modification: old,
    };
    rustix::fs::utimensat(rustix::fs::CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)?;
    assert_eq!(fs::symlink_metadata(path)?.mtime(), 1);
    Ok(())
}

fn copy_all(from: &Path, to: &Path) -> io::Result<()> {
    let copied = Command::new("cp").arg("-a").args([from, to]).output()?;
    assert!(copied.status.success(), "{copied:?}");
    Ok(())
}

/// `fs::remove_file` looks at the kind first on some systems.
fn rustix_unlink(path: &Path) -> io::Result<()> {
    rustix::fs::unlink(path).map_err(io::Error::from)
}

pub fn kill(mut jjfsd: Jjfsd) {
    jjfsd.kill().unwrap();
}

#[test]
fn names_change_as_with_the_default_jjfsd_and_stay_after_a_kill() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let mut seen = Vec::new();
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = crate::writing::with_an_ignored_file();
        let begin = || match which {
            Which::Legacy => place.start(which, &server),
            Which::CoreVfs => start(&place, &server),
        };
        let jjfsd = begin();
        let results = change_names(&place.mount());
        let now = shown(&place);
        let text = answers(&results) + &lines(&server, &place);
        kill(jjfsd);
        let jjfsd = begin();
        let after = shown(&place);
        kill(jjfsd);
        // The other one finds the same.
        let other = match which {
            Which::Legacy => start(&place, &server),
            Which::CoreVfs => place.start(Which::Legacy, &server),
        };
        let mut expected = after.clone();
        if which == Which::CoreVfs {
            // The default one does not know the mode that ours keeps of it.
            let dir = expected.iter_mut().find(|(path, ..)| path == "dir");
            let mode = &mut dir.unwrap().1;
            assert_eq!(*mode & 0o7777, 0o1777);
            *mode = *mode & !0o7777 | 0o755;
        }
        assert_eq!(shown(&place), expected, "{which:?}");
        kill(other);
        seen.push((text, now, after));
    }
    let [legacy, ours] = &seen[..] else {
        unreachable!()
    };
    both_as_recorded("names-that-change", &legacy.0, &ours.0);
    // After a kill the default one has set aside what no snapshot took.
    let of = |name: &str| ours.2.iter().find(|(path, ..)| path == name);
    for new in [
        "new.txt",
        "src/empty",
        "src/run",
        "target/o",
        "src/a.tmp",
        "dir",
        "dir/below",
        "dir/below/x",
        "soft",
        "src/dangling",
        "target/soft",
        "long",
        "copy/run",
        "copy/dangling",
        "target/private",
        "src/deep/x",
    ] {
        assert_eq!(of(new), ours.1.iter().find(|(path, ..)| path == new));
        assert!(of(new).is_some(), "{new}");
    }
    assert_eq!(of("a.txt").unwrap().3, b"another");
    assert!(of("target/out").is_none());
}

/// A difference on purpose, which `docs/jjfsd-differences.md` lists.
#[test]
fn what_no_snapshot_has_taken_is_served_again_after_a_kill() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let at = |name: &str| place.mount().join(name);
    let change = || {
        symlink("a.txt", at("soft")).unwrap();
        fs::write(at("new.txt"), "new").unwrap();
        fs::write(at("a.txt"), "edited").unwrap();
    };

    let legacy = place.start(Which::Legacy, &server);
    change();
    kill(legacy);
    let legacy = place.start(Which::Legacy, &server);
    assert!(fs::symlink_metadata(at("soft")).is_err());
    assert!(!at("new.txt").exists());
    assert_eq!(fs::read(at("a.txt")).unwrap(), b"alpha");
    kill(legacy);
    let set_aside = lost(&place.state());
    assert!(!set_aside.is_empty());

    let ours = start(&place, &server);
    change();
    kill(ours);
    let ours = start(&place, &server);
    assert_eq!(fs::read_link(at("soft")).unwrap(), Path::new("a.txt"));
    assert_eq!(fs::read(at("new.txt")).unwrap(), b"new");
    assert_eq!(fs::read(at("a.txt")).unwrap(), b"edited");
    assert_eq!(lost(&place.state()), set_aside);
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// `rm -r` and a listing while others make files, with several request threads.
#[test]
fn many_programs_make_and_remove_files_in_one_directory() {
    const THREADS: usize = 8;
    const FILES: usize = 40;
    if !can_mount() {
        return;
    }
    let server = Server::new(
        &Tree::new()
            .file(".gitignore", b"*.o\n".to_vec())
            .file("d/x", b"x".to_vec()),
    );
    let place = Place::new();
    let ours = start(&place, &server);
    let dir = place.mount().join("d");
    let name = |thread: usize, file: usize| {
        let suffix = if thread.is_multiple_of(2) { "o" } else { "txt" };
        format!("{thread}-{file}.{suffix}")
    };
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let dir = &dir;
            scope.spawn(move || {
                for file in 0..FILES {
                    let path = dir.join(name(thread, file));
                    fs::write(&path, path.to_str().unwrap()).unwrap();
                    assert!(dir.join("x").exists());
                    // Every other one goes again.
                    if file % 2 == 1 {
                        fs::remove_file(&path).unwrap();
                        assert!(!path.exists());
                    }
                }
            });
        }
        scope.spawn(|| {
            for _ in 0..20 {
                let names = fs::read_dir(&dir)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name());
                let names: Vec<_> = names.collect();
                let once: BTreeSet<_> = names.iter().collect();
                assert_eq!(once.len(), names.len());
                assert!(names.iter().any(|name| name == "x"));
            }
        });
    });
    let check = || {
        for thread in 0..THREADS {
            for file in 0..FILES {
                let path = dir.join(name(thread, file));
                let expected = (file % 2 == 0).then(|| path.to_str().unwrap().as_bytes().to_vec());
                assert_eq!(fs::read(&path).ok(), expected, "{path:?}");
            }
        }
        assert_eq!(fs::read_dir(&dir).unwrap().count(), THREADS * FILES / 2 + 1);
    };
    check();
    kill(ours);
    let ours = start(&place, &server);
    check();
    let removed = Command::new("rm").arg("-rf").arg(&dir).output().unwrap();
    assert!(removed.status.success(), "{removed:?}");
    assert!(!dir.exists());
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// A program that looked the file up just before it went may open it just
/// after: it gets the file, or hears that it is gone, but never an I/O error.
#[test]
fn a_file_that_goes_while_others_read_it_is_whole_or_gone() {
    const READERS: usize = 6;
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file(".gitignore", b"*.o\n".to_vec()));
    let place = Place::new();
    let ours = start(&place, &server);
    for name in ["t.o", "t.txt"] {
        let path = place.mount().join(name);
        let done = AtomicBool::new(false);
        let (mut found, mut gone) = (0, 0);
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..READERS)
                .map(|_| {
                    scope.spawn(|| {
                        let (mut found, mut gone) = (0, 0);
                        while !done.load(Ordering::SeqCst) {
                            match fs::read(&path) {
                                // It is made empty and then written.
                                Ok(bytes) if bytes.is_empty() || bytes == b"content" => found += 1,
                                Err(error) if error.kind() == io::ErrorKind::NotFound => gone += 1,
                                other => panic!("{name}: {other:?}"),
                            }
                        }
                        (found, gone)
                    })
                })
                .collect();
            let write = scope.spawn(|| {
                for _ in 0..300 {
                    fs::write(&path, "content").unwrap();
                    fs::remove_file(&path).unwrap();
                }
            });
            let written = write.join();
            // Before a panic, or the readers never end.
            done.store(true, Ordering::SeqCst);
            for reader in readers {
                let (some, none) = reader.join().unwrap();
                found += some;
                gone += none;
            }
            written.unwrap();
        });
        eprintln!("MEASURED {name}: {found} reads found it, {gone} did not");
        assert!(found > 0 && gone > 0);
    }
    stop(ours);
}

/// The same, but surely in between: a path handle is a lookup without an open.
#[test]
fn a_removed_file_that_was_looked_up_can_still_be_opened() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    for name in ["new.o", "new.txt", "a.txt"] {
        let path = place.mount().join(name);
        fs::write(&path, "content").unwrap();
        let found = File::options()
            .read(true)
            .custom_flags(libc::O_PATH)
            .open(&path)
            .unwrap();
        fs::remove_file(&path).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let again = format!("/proc/self/fd/{}", found.as_raw_fd());
        assert_eq!(fs::read(&again).unwrap(), b"content", "{name}");
        drop(found);
        until_bytes_files(&place, 0);
    }
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
}

/// How many bytes files jjfsd keeps.
fn bytes_files(place: &Place) -> usize {
    fs::read_dir(place.state().join("overlay/data"))
        .unwrap()
        .count()
}

pub fn until_bytes_files(place: &Place, count: usize) {
    let start = Instant::now();
    while bytes_files(place) != count {
        let left = bytes_files(place);
        assert!(start.elapsed() < SOON, "{left} bytes files, not {count}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

const SOON: Duration = Duration::from_secs(20);

#[test]
fn removed_files_leave_the_disk_but_not_while_they_are_open() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    let at = |name: &str| place.mount().join(name);
    let mut held = Vec::new();
    for name in ["new.o", "new.txt", "a.txt"] {
        fs::write(at(name), "content").unwrap();
        held.push(
            File::options()
                .read(true)
                .write(true)
                .open(at(name))
                .unwrap(),
        );
        fs::remove_file(at(name)).unwrap();
        fs::write(at("other"), name).unwrap();
        fs::remove_file(at("other")).unwrap();
    }
    until_bytes_files(&place, held.len());
    std::thread::sleep(Duration::from_millis(200));
    for file in &mut held {
        file.write_all(b"CON").unwrap();
        file.sync_all().unwrap();
        let mut bytes = [0; 7];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"CONtent");
    }
    drop(held);
    until_bytes_files(&place, 0);
    assert!(!at("new.o").exists() && !at("a.txt").exists());
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
    let ours = start(&place, &server);
    assert!(lost_bytes(&place.state()).is_empty());
    stop(ours);
}

/// With programs that still have a removed file open, or only a path to it,
/// which jjfsd knows as a reference and not as a handle.
#[test]
fn a_stop_deletes_what_was_removed_only_if_the_mount_is_gone() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    for (closed, flags) in [
        (true, 0),
        (true, libc::O_PATH),
        (false, 0),
        (false, libc::O_PATH),
    ] {
        let place = Place::new();
        let wait = if closed { "20" } else { "1" };
        let mut command = command(&place, &server);
        command.args(["--shutdown-wait", wait]);
        let mut ours = place.start_command(Which::CoreVfs, &mut command);
        let path = place.mount().join("new.o");
        fs::write(&path, "content").unwrap();
        let held = File::options()
            .read(true)
            .custom_flags(flags)
            .open(&path)
            .unwrap();
        fs::remove_file(&path).unwrap();
        ours.sigterm();
        if closed {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
            assert!(exit_within(&mut ours, SOON).success());
        } else {
            // Past what the option limits, it still waits for the program.
            std::thread::sleep(Duration::from_secs(4));
            assert!(ours.try_wait().unwrap().is_none());
            ours.sigterm();
            assert!(exit_within(&mut ours, SOON).success());
            drop(held);
        }
        let ours = start(&place, &server);
        let set_aside = lost(&place.state()).len();
        assert_eq!(
            set_aside,
            usize::from(!closed),
            "closed: {closed}, flags: {flags}"
        );
        stop(ours);
    }
}

/// Python, as mapping a file needs `unsafe` here. It closes the file, removes
/// it, changes the mapping, and lets go.
#[test]
fn a_mapping_of_a_removed_file_can_be_written() {
    if !can_mount() {
        return;
    }
    const SCRIPT: &str = "import mmap, os, sys
f = open(sys.argv[1], 'r+b')
m = mmap.mmap(f.fileno(), 0)
f.close()
os.unlink(sys.argv[1])
m[0:3] = b'CON'
m.flush()
assert m[:] == b'CONtent'
m[3:7] = b'TENT'
m.close()
";
    let server = Server::new(&workspace_tree());
    let place = Place::new();
    let ours = start(&place, &server);
    for name in ["new.o", "new.txt", "a.txt"] {
        let path = place.mount().join(name);
        fs::write(&path, "content").unwrap();
        let mut python = Command::new("python3");
        assert!(
            python
                .args(["-c", SCRIPT])
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        assert!(!path.exists());
        until_bytes_files(&place, 0);
    }
    stop_with(Left::Changes, &place, &mut command(&place, &server), ours);
    let ours = start(&place, &server);
    assert!(!place.mount().join("new.o").exists() && !place.mount().join("new.txt").exists());
    assert!(lost_bytes(&place.state()).is_empty());
    stop(ours);
}

/// The kernel answers for both: a file whose last name went gets no other.
#[test]
fn a_removed_file_gets_no_new_name() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    for which in [Which::Legacy, Which::CoreVfs] {
        let place = Place::new();
        let jjfsd = match which {
            Which::Legacy => place.start(which, &server),
            Which::CoreVfs => start(&place, &server),
        };
        let script = "echo content > old.o; exec 3< old.o; rm old.o; ln -L /proc/self/fd/3 \
                      again.o 2>&1; cat <&3; ls";
        let mut shell = Command::new("sh");
        shell.args(["-c", script]).current_dir(place.mount());
        let output = String::from_utf8(shell.output().unwrap().stdout).unwrap();
        assert!(output.contains("No such file or directory"), "{output}");
        assert!(
            output.contains("content\n") && !output.contains("again.o\n"),
            "{output}"
        );
        kill(jjfsd);
    }
}

/// A real kill, wherever it comes.
#[test]
fn a_kill_while_files_come_and_go_loses_none_that_has_a_name() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&workspace_tree());
    for round in 0..5 {
        let place = Place::new();
        let ours = start(&place, &server);
        let mount = place.mount();
        // Each says what it was told about its files.
        let (first, has_both) = std::sync::mpsc::channel();
        let (kept, removed) = std::thread::scope(|scope| {
            let programs: Vec<_> = (0..4)
                .map(|n| {
                    let (mount, first) = (&mount, first.clone());
                    scope.spawn(move || {
                        let (mut kept, mut removed) = (Vec::new(), Vec::new());
                        for at in 0.. {
                            let end = if at % 2 == 0 { "o" } else { "txt" };
                            let name = format!("{n}-{at}.{end}");
                            if fs::write(mount.join(&name), &name).is_err() {
                                break;
                            }
                            if at % 3 == 0 {
                                kept.push(name);
                            } else if fs::remove_file(mount.join(&name)).is_ok() {
                                removed.push(name);
                            } else {
                                break;
                            }
                            if at == 1 {
                                first.send(()).unwrap();
                            }
                        }
                        (kept, removed)
                    })
                })
                .collect();
            for _ in 0..4 {
                has_both.recv_timeout(Duration::from_secs(20)).unwrap();
            }
            std::thread::sleep(Duration::from_millis(50 + 70 * round));
            kill(ours);
            let all = programs.into_iter().map(|program| program.join().unwrap());
            let (kept, removed): (Vec<_>, Vec<_>) = all.unzip();
            (kept.concat(), removed.concat())
        });
        assert!(!kept.is_empty() && !removed.is_empty());
        eprintln!(
            "MEASURED {} files kept, {} removed",
            kept.len(),
            removed.len()
        );

        let copied = place.state().with_file_name("copied");
        let copy = Command::new("cp")
            .arg("-a")
            .args([&place.state(), &copied])
            .status();
        assert!(copy.unwrap().success());
        let ours = start(&place, &server);
        for name in &kept {
            let found = fs::read(mount.join(name)).unwrap();
            assert_eq!(found, name.as_bytes(), "{name}");
        }
        for name in &removed {
            assert!(!mount.join(name).exists(), "{name}");
        }
        for dir in lost(&place.state()) {
            for (path, (bytes, _)) in contents(&dir) {
                let named = kept.iter().any(|name| name.as_bytes() == bytes);
                assert!(!named, "{} is set aside", path.display());
            }
        }
        stop_with(Left::Unchecked, &place, &mut command(&place, &server), ours);

        // The default one serves only what is ignored after a kill.
        let mut legacy = place.command_with_state(Which::Legacy, &server, &copied);
        let legacy = place.start_command(Which::Legacy, &mut legacy);
        for name in kept.iter().filter(|name| name.ends_with("o")) {
            let found = fs::read(mount.join(name)).unwrap();
            assert_eq!(found, name.as_bytes(), "{name}");
        }
        for name in &removed {
            assert!(!mount.join(name).exists(), "{name}");
        }
        kill(legacy);
    }
}
