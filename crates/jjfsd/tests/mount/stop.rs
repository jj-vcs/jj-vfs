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

//! How a mount ends while programs use it.

use std::fs;
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use crate::fixture::Tree;
use crate::jjfsd_guard::Jjfsd;
use crate::remote::RemoteDaemon;
use crate::stopping::until;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::connection_file;
use crate::subject::connection_setting;
use crate::subject::exit_within;
use crate::subject::expect_in_use;
use crate::subject::mounted_source;
use crate::subject::output_of;
use crate::subject::outwait_the_freeze;
use crate::subject::stop;
use crate::subject::within;

const SOON: Duration = Duration::from_secs(20);

fn start_with_wait(place: &Place, server: &Server, which: Which, wait: &str) -> Jjfsd {
    let mut command = place.command(which, server);
    command.args(["--shutdown-wait", wait]);
    place.start_command(which, &mut command)
}

/// A shell with its working directory in the mount. Ends when dropped.
struct Shell(Child);

impl Shell {
    fn new(place: &Place) -> Self {
        let mut shell = Command::new("sh")
            .args(["-c", "echo ready; exec sleep 300"])
            .current_dir(place.mount())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0; 5];
        let output = shell.stdout.as_mut().unwrap();
        output.read_exact(&mut ready).unwrap();
        Self(shell)
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn one_signal_ends_it_within_the_wait_although_a_shell_sits_in_the_mount() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "2");
    let shell = Shell::new(&place);
    let file = File::open(place.mount().join("a.txt")).unwrap();
    let start = Instant::now();
    jjfsd.sigterm();
    std::thread::sleep(Duration::from_secs(1));
    // The mount has left the tree, and those who still use it are served.
    assert_eq!(mounted_source(&place.mount()), None);
    let mut bytes = [0; 5];
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"alpha");
    let status = exit_within(&mut jjfsd, SOON);
    let took = start.elapsed();
    eprintln!("MEASURED SIGTERM with a shell in the mount, a wait of 2 s: {took:?}");
    assert_eq!(status.code(), Some(0));
    assert!(took >= Duration::from_secs(2), "{took:?}");
    assert!(place.log().contains("--shutdown-wait is over"));
    // They see an error then, and nothing hangs.
    let (stat, _) = within(SOON, move || file.metadata());
    assert!(stat.is_err());
    drop(shell);
}

/// Once ours has left the tree, whatever is mounted at its path is not ours:
/// it is no reason to wait longer, nor to tell anyone to remove it.
#[test]
fn a_mount_that_takes_the_path_after_ours_is_not_taken_for_ours() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let other_server = Server::new(&Tree::new().file("b.txt", "beta"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "5");
    let file = File::open(place.mount().join("a.txt")).unwrap();
    let start = Instant::now();
    jjfsd.sigterm();
    while mounted_source(&place.mount()).is_some() {
        assert!(start.elapsed() < SOON, "ours is still in the tree");
        std::thread::sleep(Duration::from_millis(10));
    }
    let other_state = tempfile::tempdir().unwrap();
    let mut command = place.command_with_state(Which::CoreVfs, &other_server, other_state.path());
    let other = place.start_command(Which::CoreVfs, &mut command);
    assert!(jjfsd.try_wait().unwrap().is_none(), "it ended too early");
    let status = exit_within(&mut jjfsd, Duration::from_secs(30));
    let took = start.elapsed();
    eprintln!("MEASURED SIGTERM, a wait of 5 s, the path taken by another: {took:?}");
    let log = place.log();
    let theirs = fs::read(place.mount().join("b.txt"));
    drop(file);
    stop(other);
    assert!(!log.contains("remove it with"), "{log}");
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(took < Duration::from_secs(15), "{took:?}");
    assert_eq!(theirs.unwrap(), b"beta");
}

/// The same if someone else took ours out of the tree, and a signal then ends
/// the wait for the programs.
#[test]
fn a_mount_that_takes_the_path_after_an_unmount_from_outside_is_not_taken_for_ours() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let other_server = Server::new(&Tree::new().file("b.txt", "beta"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "0");
    let _shell = Shell::new(&place);
    let unmounted = output_of(Command::new("fusermount3").arg("-uz").arg(place.mount()));
    assert!(unmounted.status.success());
    // It has seen that ours is gone.
    let start = Instant::now();
    while !place
        .log()
        .contains("this process stays and holds the lock")
    {
        assert!(start.elapsed() < SOON, "{}", place.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    let other_state = tempfile::tempdir().unwrap();
    let mut command = place.command_with_state(Which::CoreVfs, &other_server, other_state.path());
    let other = place.start_command(Which::CoreVfs, &mut command);
    let start = Instant::now();
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, Duration::from_secs(30));
    let took = start.elapsed();
    let log = place.log();
    let theirs = fs::read(place.mount().join("b.txt"));
    stop(other);
    assert!(!log.contains("remove it with"), "{log}");
    assert_eq!(status.code(), Some(0), "{log}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert_eq!(theirs.unwrap(), b"beta");
}

#[test]
fn it_ends_at_once_when_the_last_program_lets_go() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "60");
    let shell = Shell::new(&place);
    jjfsd.sigterm();
    std::thread::sleep(Duration::from_secs(1));
    assert!(jjfsd.try_wait().unwrap().is_none(), "it did not wait");
    drop(shell);
    let start = Instant::now();
    let status = exit_within(&mut jjfsd, SOON);
    eprintln!("MEASURED end after the last program: {:?}", start.elapsed());
    assert_eq!(status.code(), Some(0));
}

#[test]
fn a_second_signal_ends_the_wait() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "60");
    let _shell = Shell::new(&place);
    jjfsd.sigterm();
    std::thread::sleep(Duration::from_secs(1));
    assert!(jjfsd.try_wait().unwrap().is_none(), "it did not wait");
    jjfsd.sigterm();
    let start = Instant::now();
    let status = exit_within(&mut jjfsd, SOON);
    eprintln!("MEASURED end after a second signal: {:?}", start.elapsed());
    assert_eq!(status.code(), Some(0));
}

#[test]
fn a_wait_of_zero_still_removes_the_mount() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "0");
    let _shell = Shell::new(&place);
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, SOON);
    assert_eq!(status.code(), Some(0));
    assert_eq!(mounted_source(&place.mount()), None);
}

/// A stop that was cut short leaves a session behind that still answers and
/// notes file times. Nobody else may take the state directory before it is
/// gone, and that is when the process is.
#[test]
fn the_state_directory_stays_locked_until_the_process_ends() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "0");
    let _shell = Shell::new(&place);
    let lock = File::open(place.state().join("lock")).unwrap();
    jjfsd.sigterm();
    let deadline = Instant::now() + SOON;
    // The lock first: then a process that still runs had let go of it.
    while lock.try_lock().is_err() {
        assert!(Instant::now() < deadline, "it keeps the lock");
        std::hint::spin_loop();
    }
    // An ending process loses its memory, and with it this link, before its
    // open files.
    let runs = fs::read_link(format!("/proc/{}/exe", jjfsd.id()));
    assert!(runs.is_err(), "it let go of the lock and still runs");
    assert_eq!(exit_within(&mut jjfsd, SOON).code(), Some(0));
}

/// A `fusermount3` in `dir` that runs `unmount` instead of unmounting.
fn write_helper(dir: &Path, unmount: &str) -> PathBuf {
    let helper = dir.join("helper");
    let script =
        format!("#!/bin/sh\ncase \"$1\" in -u) {unmount} ;; esac\nexec fusermount3 \"$@\"\n");
    // Written by another process, or a fork of ours could hold it open.
    let mut write = Command::new("sh");
    write.args(["-c", r#"printf %s "$1" > "$0" && chmod +x "$0""#]);
    assert!(output_of(write.arg(&helper).arg(script)).status.success());
    helper
}

/// Stops ours with `--shutdown-wait 0` and a helper that runs `unmount` instead
/// of unmounting. Returns the exit status, the log and the helper's directory.
fn stop_with_helper(unmount: &str) -> (Option<i32>, String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let helper = write_helper(dir.path(), unmount);

    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mut command = place.command(Which::CoreVfs, &server);
    command
        .args(["--shutdown-wait", "0"])
        .env("FUSERMOUNT_PATH", &helper);
    let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
    let start = Instant::now();
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, Duration::from_secs(40));
    eprintln!(
        "MEASURED SIGTERM, helper `{unmount}`: {:?}",
        start.elapsed()
    );
    (status.code(), place.log(), dir)
}

/// Without a wait for programs there is still one for the unmount. A helper
/// that stalls is killed, so that it cannot unmount later what is not ours.
#[test]
fn a_wait_of_zero_ends_only_after_a_helper_that_stalls() {
    // Root unmounts without a helper.
    if !can_mount() || rustix::process::getuid().is_root() {
        return;
    }
    let (status, log, dir) = stop_with_helper("echo $$ > \"$0.pid\"; exec sleep 120");
    let helper = fs::read_to_string(dir.path().join("helper.pid")).unwrap();
    let still = Path::new("/proc").join(helper.trim()).exists();
    if still {
        output_of(Command::new("kill").arg(helper.trim()));
    }
    assert!(!still, "the helper outlived it\n{log}");
    assert_eq!(status, Some(1), "{log}");
    assert!(log.contains("remove it with: fusermount3 -uz"), "{log}");
}

/// A mount that stays is an error that tells how to remove it, also if the
/// helper says that all went well.
#[test]
fn a_helper_that_does_not_unmount_is_an_error() {
    if !can_mount() || rustix::process::getuid().is_root() {
        return;
    }
    for unmount in ["exit 0", "exit 1"] {
        let (status, log, _dir) = stop_with_helper(unmount);
        assert_eq!(status, Some(1), "{unmount}: {log}");
        let advice = "remove it with: fusermount3 -uz";
        assert!(log.contains(advice), "{unmount}: {log}");
    }
}

/// The unmount went well, but nobody may look at the path for a moment. Then it
/// is not known whose mount is there, so nobody is told to remove it, and there
/// is nothing to wait for beyond the programs.
#[test]
fn a_look_that_fails_after_the_unmount_gives_no_advice() {
    if !can_mount() || rustix::process::getuid().is_root() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let other_server = Server::new(&Tree::new().file("b.txt", "beta"));
    for replaced in [false, true] {
        let place = Place::new();
        let mount = place.mount();
        let helper = tempfile::tempdir().unwrap();
        let closed = helper.path().join("helper.closed");
        let path = write_helper(
            helper.path(),
            &format!(
                "fusermount3 \"$@\"; rc=$?; chmod 000 '{0}'; : > \"$0.closed\"; (sleep 1; chmod \
                 700 '{0}') >/dev/null 2>&1 & exit $rc",
                mount.parent().unwrap().display()
            ),
        );
        let mut command = place.command(Which::CoreVfs, &server);
        command
            .args(["--shutdown-wait", "5"])
            .env("FUSERMOUNT_PATH", path);
        let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
        let file = File::open(mount.join("a.txt")).unwrap();
        let start = Instant::now();
        jjfsd.sigterm();
        while !closed.exists() || fs::metadata(&mount).is_err() {
            assert!(start.elapsed() < SOON, "the helper did not run");
            std::thread::sleep(Duration::from_millis(10));
        }
        let other_state = tempfile::tempdir().unwrap();
        let other = replaced.then(|| {
            let mut command =
                place.command_with_state(Which::CoreVfs, &other_server, other_state.path());
            place.start_command(Which::CoreVfs, &mut command)
        });
        let status = exit_within(&mut jjfsd, Duration::from_secs(40));
        let took = start.elapsed();
        eprintln!("MEASURED SIGTERM, a wait of 5 s, no look at the path: {took:?}");
        let log = place.log();
        drop(file);
        if let Some(other) = other {
            let theirs = fs::read(mount.join("b.txt"));
            stop(other);
            assert_eq!(theirs.unwrap(), b"beta");
        }
        assert!(!log.contains("remove it with"), "{replaced}: {log}");
        let left = format!("a mount may be left at {}", mount.display());
        assert!(log.contains(&left), "{replaced}: {log}");
        assert_eq!(status.code(), Some(0), "{replaced}: {log}");
        assert!(took < Duration::from_secs(15), "{replaced}: {took:?}");
    }
}

/// The unmount is refused, and nobody may look at the path for a moment. The
/// mount may be someone else's by then, so nobody is told to remove it.
#[test]
fn a_refused_unmount_and_a_look_that_fails_give_no_advice() {
    if !can_mount() || rustix::process::getuid().is_root() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mount = place.mount();
    let parent = mount.parent().unwrap().to_owned();
    let helper = tempfile::tempdir().unwrap();
    let path = write_helper(
        helper.path(),
        &format!(
            "chmod 000 '{0}'; (sleep 1; chmod 700 '{0}') >/dev/null 2>&1 & exit 1",
            parent.display()
        ),
    );
    let mut command = place.command(Which::CoreVfs, &server);
    command
        .args(["--shutdown-wait", "5"])
        .env("FUSERMOUNT_PATH", path);
    let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, Duration::from_secs(40));
    let start = Instant::now();
    while fs::read_dir(&parent).is_err() {
        assert!(start.elapsed() < SOON, "the parent stays closed");
        std::thread::sleep(Duration::from_millis(10));
    }
    output_of(Command::new("fusermount3").arg("-uz").arg(&mount));
    let log = place.log();
    assert!(!log.contains("remove it with"), "{log}");
    assert!(log.contains("left at"), "{log}");
    assert_ne!(status.code(), Some(0), "{log}");
}

/// The unmount is refused, and meanwhile the mount has moved away with the
/// directory above it. Another one is at the path then, which nobody is told to
/// remove.
#[test]
fn a_refused_unmount_of_a_mount_that_moved_away_gives_no_advice() {
    if !can_mount() || rustix::process::getuid().is_root() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let other_server = Server::new(&Tree::new().file("b.txt", "beta"));
    let place = Place::new();
    let mount = place.mount();
    let parent = mount.parent().unwrap().to_owned();
    let moved = parent.with_extension("moved");
    let helper = tempfile::tempdir().unwrap();
    let path = write_helper(
        helper.path(),
        &format!(
            "mv '{0}' '{1}' && mkdir -p '{2}'; : > \"$0.moved\"; while [ ! -e \"$0.go\" ]; do \
             sleep 0.1; done; exit 1",
            parent.display(),
            moved.display(),
            mount.display()
        ),
    );
    let at_helper = |name: &str| helper.path().join(format!("helper.{name}"));
    let mut command = place.command(Which::CoreVfs, &server);
    command
        .args(["--shutdown-wait", "5"])
        .env("FUSERMOUNT_PATH", path);
    let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
    let start = Instant::now();
    jjfsd.sigterm();
    while !at_helper("moved").exists() {
        assert!(start.elapsed() < SOON, "the helper did not run");
        std::thread::sleep(Duration::from_millis(10));
    }
    let other_state = tempfile::tempdir().unwrap();
    let mut command = place.command_with_state(Which::CoreVfs, &other_server, other_state.path());
    let other = place.start_command(Which::CoreVfs, &mut command);
    fs::write(at_helper("go"), "").unwrap();
    let status = exit_within(&mut jjfsd, Duration::from_secs(40));
    let theirs = fs::read(mount.join("b.txt"));
    stop(other);
    let ours = moved.join(mount.file_name().unwrap());
    output_of(Command::new("fusermount3").arg("-uz").arg(&ours));
    // It moved away, too. At its old path is that of the other one.
    let log = fs::read_to_string(moved.join("log")).unwrap();
    fs::remove_dir_all(&moved).unwrap();
    assert_eq!(theirs.unwrap(), b"beta");
    assert!(!log.contains("remove it with"), "{log}");
    assert!(log.contains("left at"), "{log}");
    assert_ne!(status.code(), Some(0), "{log}");
}

/// The connection dies during a stop, and the unmount fails. The mount is still
/// there then, so the process may not end before it has removed it.
#[test]
fn a_mount_that_dies_during_the_stop_is_removed() {
    if !can_mount() || rustix::process::getuid().is_root() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let helper = tempfile::tempdir().unwrap();
    // Slow the second time: whoever does not wait for it is gone by then.
    let path = write_helper(
        helper.path(),
        "if [ -e \"$0.ran\" ]; then sleep 1; exec fusermount3 \"$@\"; fi; : > \"$0.ran\"; echo 1 \
         > \"$(cat \"$0.abort\")\"; exit 1",
    );
    let mut command = place.command(Which::CoreVfs, &server);
    command
        .args(["--shutdown-wait", "0"])
        .env("FUSERMOUNT_PATH", path);
    let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
    let abort = connection_file(&place.mount(), "abort");
    fs::write(helper.path().join("helper.abort"), abort.to_str().unwrap()).unwrap();
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, SOON);
    let left = mounted_source(&place.mount());
    if left.is_some() {
        output_of(Command::new("fusermount3").arg("-uz").arg(place.mount()));
    }
    let log = place.log();
    assert!(helper.path().join("helper.ran").exists(), "{log}");
    assert_eq!(left, None, "{log}");
    assert_eq!(status.code(), Some(0), "{log}");
}

#[test]
fn a_signal_while_a_program_waits_in_a_read() {
    if !can_mount() {
        return;
    }
    let daemon = RemoteDaemon::start(None);
    let place = Place::new();
    let mut command = place.command_to(Which::CoreVfs, &daemon.socket(), &place.state());
    command.args(["--shutdown-wait", "2"]);
    let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
    let path = place.mount().join("big-0");
    fs::metadata(&path).unwrap();
    daemon.freeze();
    let reader = std::thread::spawn(move || fs::read(path));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!reader.is_finished());
    let start = Instant::now();
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, SOON);
    eprintln!(
        "MEASURED SIGTERM inside a read, frozen daemon, a wait of 2 s: {:?}",
        start.elapsed()
    );
    assert_eq!(status.code(), Some(0));
    let (read, _) = within(SOON, move || reader.join().unwrap());
    assert!(read.is_err());
    let log = place.log();
    assert!(!log.contains("panicked"), "{log}");
    daemon.thaw();
}

#[test]
fn an_unmount_from_outside_waits_for_programs_and_then_ends_it() {
    if !can_mount() {
        return;
    }
    let server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "0");
    let shell = Shell::new(&place);
    let unmounted = output_of(Command::new("fusermount3").arg("-uz").arg(place.mount()));
    assert!(unmounted.status.success());
    let stays = "this process stays and holds the lock";
    within(SOON, {
        let place = place.log_path();
        move || {
            while !fs::read_to_string(&place).unwrap().contains(stays) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    });
    assert!(jjfsd.try_wait().unwrap().is_none(), "it did not wait");
    // It does hold it.
    expect_in_use(Which::CoreVfs, &server, &place.state());
    drop(shell);
    assert_eq!(exit_within(&mut jjfsd, SOON).code(), Some(0));
    assert_eq!(place.log().matches(stays).count(), 1);
}

#[test]
fn an_aborted_connection_ends_it_and_leaves_no_dead_mount() {
    if !can_mount() {
        return;
    }
    let daemon = RemoteDaemon::start(None);
    let place = Place::new();
    let mut command = place.command_to(Which::CoreVfs, &daemon.socket(), &place.state());
    outwait_the_freeze(&mut command);
    let mut jjfsd = place.start_command(Which::CoreVfs, &mut command);
    let path = place.mount().join("big-0");
    let abort = connection_file(&place.mount(), "abort");
    fs::metadata(&path).unwrap();
    // Their handles are released only after everything was cancelled.
    let files = ["a.txt", "big-1"].map(|name| File::open(place.mount().join(name)).unwrap());
    let directories = ["", "cold"].map(|name| fs::read_dir(place.mount().join(name)).unwrap());
    // A read is waiting: it must not hold up the end. Opened first, so that
    // the read is the one request that the connection counts as waiting.
    let mut file = File::open(&path).unwrap();
    daemon.freeze();
    // One read: `read_to_end` would ask for the size first, and that request
    // could be the one counted as waiting.
    let reader = std::thread::spawn(move || file.read(&mut [0; 4096]));
    until("the read does not wait", || {
        connection_setting(&place.mount(), "waiting").trim() != "0"
    });
    assert!(!reader.is_finished(), "the read ended before the abort");
    let start = Instant::now();
    fs::write(&abort, "1").unwrap();
    let status = exit_within(&mut jjfsd, SOON);
    let took = start.elapsed();
    eprintln!("MEASURED end after an abort, a read waiting: {took:?}");
    assert_eq!(status.code(), Some(0));
    // Less than the deadline of the read: it was cancelled.
    assert!(took < Duration::from_secs(8), "{took:?}");
    assert_eq!(mounted_source(&place.mount()), None);
    let (read, _) = within(SOON, move || reader.join().unwrap());
    assert!(read.is_err());
    drop((files, directories));
    let log = place.log();
    assert!(!log.contains("cannot release"), "{log}");
    daemon.thaw();
}

#[test]
fn jj_daemon_hears_of_the_end_before_the_last_program_lets_go() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "60");
    let mut session = server.runtime.block_on(server.daemon.next_session());
    let shell = Shell::new(&place);
    jjfsd.sigterm();
    // Its stream ends, so that no command waits for a mount that is gone.
    server.runtime.block_on(async {
        let ended = async { while session.from_client.recv().await.is_some() {} };
        tokio::time::timeout(SOON, ended).await.unwrap();
    });
    assert!(jjfsd.try_wait().unwrap().is_none(), "it did not wait");
    drop(shell);
    assert_eq!(exit_within(&mut jjfsd, SOON).code(), Some(0));
}

#[test]
fn a_workspace_that_is_no_longer_served_is_an_error_and_unmounts() {
    if !can_mount() {
        return;
    }
    let mut server = Server::new(&Tree::new().file("a.txt", "alpha"));
    let place = Place::new();
    let mut jjfsd = start_with_wait(&place, &server, Which::CoreVfs, "0");
    let session = server.runtime.block_on(server.daemon.next_session());
    let refuse = Some(tonic::Code::FailedPrecondition);
    *server.daemon.fake.control_fail.lock().unwrap() = refuse;
    session.break_stream();
    let status = exit_within(&mut jjfsd, SOON);
    assert_eq!(status.code(), Some(1), "{}", place.log());
    assert_eq!(mounted_source(&place.mount()), None);
}
