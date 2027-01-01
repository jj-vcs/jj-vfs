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

//! A jjfsd of either kind on a mount of its own, and the workspace it serves.

use std::collections::BTreeMap;
use std::fs;
use std::fs::File;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::process::Stdio;
use std::sync::LazyLock;
use std::sync::mpsc;
use std::time::Duration;
use std::time::Instant;

use jjfsd_proto::v1alpha::WorkspaceInfo;
use jjfsd_proto::v1alpha::WorkspaceRef;
use rustix::process::Pid;
use rustix::process::Signal;
use rustix::process::kill_process;
use tempfile::TempDir;

use crate::fixture::Tree;
use crate::grpc_common::Daemon;
use crate::jjfsd_guard::Jjfsd;
pub use crate::recorded::state_directory::contents;
use crate::writable::command;

/// Whether tests can mount. A machine that must be able to and cannot fails.
pub fn can_mount() -> bool {
    let found = File::options().read(true).write(true).open("/dev/fuse");
    if found.is_ok() {
        return true;
    }
    let required = std::env::var_os("JJ_VFS_REQUIRE_E2E").is_some_and(|value| value == "1");
    assert!(!required, "JJ_VFS_REQUIRE_E2E=1, and /dev/fuse: {found:?}");
    eprintln!("SKIPPED: no /dev/fuse");
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    /// `jjfsd-legacy`, the jjfsd of before on `core_vfs_reimpl`. Only tests
    /// use it.
    Legacy,
    /// `jjfsd`. The commands here start it with `--read-only`, but
    /// for [`Place::writable_command_to`].
    CoreVfs,
}

impl Which {
    pub fn binary(self) -> PathBuf {
        let ours = PathBuf::from(env!("CARGO_BIN_EXE_jjfsd"));
        if self == Self::CoreVfs {
            return ours;
        }
        if let Some(chosen) = std::env::var_os("JJFSD_LEGACY_BIN") {
            return chosen.into();
        }
        static BUILT: LazyLock<Result<PathBuf, String>> = LazyLock::new(|| {
            let sibling = Path::new(env!("CARGO_BIN_EXE_jjfsd")).with_file_name("jjfsd-legacy");
            let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
            check_fresh(&sibling, &LEGACY_SOURCES.map(|dir| crates.join(dir))).map(|()| sibling)
        });
        match &*BUILT {
            Ok(legacy) => legacy.clone(),
            Err(why) => panic!(
                "{why}; build it first: touch crates/jjfsd-legacy/src/main.rs && cargo build -p \
                 jjfsd-legacy"
            ),
        }
    }

    /// The crate that it serves with, as `--version` has to name it.
    fn dispatcher(self) -> &'static str {
        match self {
            Self::Legacy => "core_vfs_reimpl",
            Self::CoreVfs => "core_vfs",
        }
    }

    fn version(self) -> String {
        let output = output_of(Command::new(self.binary()).arg("--version"));
        String::from_utf8(output.stdout).unwrap()
    }

    /// Fails unless `process` runs the binary of this one, and that says that
    /// it is this one. The mounts of both have the same source.
    fn check(self, process: u32) {
        // One for each, as a test of ours needs no `jjfsd-legacy`.
        static LEGACY: LazyLock<String> = LazyLock::new(|| Which::Legacy.version());
        static OURS: LazyLock<String> = LazyLock::new(|| Which::CoreVfs.version());
        let runs = fs::read_link(format!("/proc/{process}/exe")).unwrap();
        assert_eq!(runs, fs::canonicalize(self.binary()).unwrap(), "{self:?}");
        let said: &str = match self {
            Self::Legacy => &LEGACY,
            Self::CoreVfs => &OURS,
        };
        let dispatcher = said.lines().find_map(|it| it.strip_prefix("dispatcher: "));
        assert_eq!(dispatcher, Some(self.dispatcher()), "{self:?}: {said}");
    }
}

/// The directories, next to this package, with the sources of `jjfsd-legacy`.
const LEGACY_SOURCES: [&str; 7] = [
    "core_vfs/src",
    "core_vfs_fuse/src",
    "core_vfs_reimpl/src",
    "jjfsd/src",
    "jjfsd-legacy/src",
    "jjfsd-proto/proto",
    "jjfsd-proto/src",
];

/// Fails if a source in `directories` changed after `binary` was built. `cargo
/// test -p` of this package alone does not build `jjfsd-legacy`.
pub fn check_fresh(binary: &Path, directories: &[PathBuf]) -> Result<(), String> {
    let failed = |path: &Path, error| format!("{}: {error}", path.display());
    let changed = |path: &Path| {
        let metadata = fs::metadata(path);
        metadata
            .and_then(|found| found.modified())
            .map_err(|error| failed(path, error))
    };
    let built = changed(binary)?;
    let mut todo = directories.to_vec();
    while let Some(path) = todo.pop() {
        if path.is_dir() {
            let entries = fs::read_dir(&path).map_err(|error| failed(&path, error))?;
            todo.extend(entries.map(|entry| entry.unwrap().path()));
            continue;
        }
        // Unit tests are not in the binary.
        let name = path.to_str().unwrap();
        let test = name.contains("/tests/") || name.ends_with("tests.rs");
        if !test && !name.ends_with("_test.rs") && changed(&path)? > built {
            return Err(format!("{} is older than {name}", binary.display()));
        }
    }
    Ok(())
}

/// The source of the mount at `path`, if there is one.
pub fn mounted_source(path: &Path) -> Option<String> {
    // Any mount of the machine may have a path that is not UTF-8.
    let table = fs::read("/proc/self/mountinfo").unwrap();
    let table = String::from_utf8_lossy(&table);
    table.lines().find_map(|line| {
        let (mount, filesystem) = line.split_once(" - ")?;
        let at = mount.split(' ').nth(4)?;
        (at == path.to_str()?).then(|| filesystem.split(' ').nth(1).unwrap().to_owned())
    })
}

/// Where the kernel has the setting `name` of the connection of `mount`.
pub fn connection_file(mount: &Path, name: &str) -> PathBuf {
    let device = fs::metadata(mount).unwrap().dev();
    let number = device & 0xff | device >> 12 & 0xfff00;
    PathBuf::from(format!("/sys/fs/fuse/connections/{number}/{name}"))
}

pub fn connection_setting(mount: &Path, name: &str) -> String {
    fs::read_to_string(connection_file(mount, name)).unwrap()
}

/// For a test whose stop has changes that no snapshot takes: the stop gives
/// up on jj-daemon at once, instead of after 5 s, or 15 s while a snapshot is
/// still to come.
pub const QUICK_STOP: [&str; 2] = ["--shutdown-wait", "0"];

/// A fake jj-daemon that serves one tree as `repo/ws`.
pub struct Server {
    pub runtime: tokio::runtime::Runtime,
    pub daemon: Daemon,
}

impl Server {
    pub fn new(tree: &Tree) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let guard = runtime.enter();
        let daemon = Daemon::start();
        drop(guard);
        let root_tree_id = tree.load(&daemon.fake);
        *daemon.fake.workspaces.lock().unwrap() = vec![WorkspaceInfo {
            workspace: Some(WorkspaceRef {
                repository_id: "repo".to_owned(),
                workspace_name: "ws".to_owned(),
            }),
            root_tree_id,
            operation_id: b"op".to_vec(),
        }];
        Self { runtime, daemon }
    }
}

/// How long jjfsd waits for each CAS call to jj-daemon in the tests that freeze
/// it, instead of `CALL_TIMEOUT`: the steps from the frozen call to what ends
/// it (the stop, a kill, an abort) must not outlast that wait, also on a busy
/// machine. Longer than the minute after which the `Deadline` of the stop tests
/// aborts a mount, so that a hang is reported as one.
pub const FROZEN_CALL_TIMEOUT: Duration = Duration::from_secs(90);

/// Has `command` wait [`FROZEN_CALL_TIMEOUT`] for each CAS call to jj-daemon.
pub fn outwait_the_freeze(command: &mut Command) -> &mut Command {
    call_timeout(command, FROZEN_CALL_TIMEOUT)
}

/// How long jjfsd waits for each CAS call to jj-daemon in the tests that wait
/// for it to give up the call of a frozen jj-daemon, instead of
/// `CALL_TIMEOUT`. It bounds a unary call, and each chunk of a stream; a
/// whole fetch gets [`jjfsd::cas_grpc::FETCH_TIMEOUTS`] of them plus time for
/// its size when the size is known. The fakes of these tests sleep 20 to
/// 50 ms before they send each 64 KiB chunk (the delay given to
/// [`crate::remote::RemoteDaemon::start`] or to
/// [`crate::remote::RemoteDaemon::ask_to_replace`]), so a call that works
/// waits for its next chunk far less than 3 s, unless the machine stalls
/// jjfsd or the fake for that long.
pub const SHORT_CALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Has `command` give up each CAS call to jj-daemon after
/// [`SHORT_CALL_TIMEOUT`].
pub fn give_up_calls_soon(command: &mut Command) -> &mut Command {
    call_timeout(command, SHORT_CALL_TIMEOUT)
}

fn call_timeout(command: &mut Command, timeout: Duration) -> &mut Command {
    let secs = timeout.as_secs().to_string();
    command.args(["--call-timeout", &secs])
}

/// The directories of one jjfsd. They outlive it, for a restart.
pub struct Place {
    dir: TempDir,
}

impl Place {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("mount")).unwrap();
        Self { dir }
    }

    pub fn mount(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("mount")
    }

    pub fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir.path().join("log")
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.log_path()).unwrap_or_default()
    }

    pub fn command(&self, which: Which, server: &Server) -> Command {
        self.command_with_state(which, server, &self.state())
    }

    pub fn command_with_state(&self, which: Which, server: &Server, state: &Path) -> Command {
        self.command_to(which, &server.daemon.socket, state)
    }

    pub fn command_to(&self, which: Which, socket: &Path, state: &Path) -> Command {
        let threads = std::env::var("JJFSD_MOUNT_FUSE_THREADS").ok();
        self.command_of(which, socket, state, threads.as_deref())
    }

    /// Of ours, for a mount that takes changes.
    pub fn writable_command_to(&self, socket: &Path, state: &Path) -> Command {
        let threads = std::env::var("JJFSD_MOUNT_FUSE_THREADS").ok();
        self.bare_command(Which::CoreVfs, socket, state, threads.as_deref())
    }

    pub fn writable_command_with_threads(&self, server: &Server, threads: &str) -> Command {
        let socket = &server.daemon.socket;
        self.bare_command(Which::CoreVfs, socket, &self.state(), Some(threads))
    }

    /// With this `--fuse-threads`, or without the option. The others take it
    /// from `JJFSD_MOUNT_FUSE_THREADS`, so that the tests can run with one.
    pub fn command_with_threads(
        &self,
        which: Which,
        server: &Server,
        threads: Option<&str>,
    ) -> Command {
        self.command_of(which, &server.daemon.socket, &self.state(), threads)
    }

    fn command_of(
        &self,
        which: Which,
        socket: &Path,
        state: &Path,
        threads: Option<&str>,
    ) -> Command {
        let mut command = self.bare_command(which, socket, state, threads);
        if which == Which::CoreVfs {
            command.arg("--read-only");
        }
        command
    }

    fn bare_command(
        &self,
        which: Which,
        socket: &Path,
        state: &Path,
        threads: Option<&str>,
    ) -> Command {
        let log = File::options()
            .create(true)
            .append(true)
            .open(self.dir.path().join("log"))
            .unwrap();
        let mut command = Command::new(which.binary());
        command
            .arg("--daemon-socket")
            .arg(socket)
            .args(["--workspace", "repo/ws", "--mount"])
            .arg(self.mount())
            .arg("--state-dir")
            .arg(state)
            .env("RUST_LOG", "info")
            .env_remove("JJFSD_PASSTHROUGH")
            .stdin(Stdio::null())
            .stderr(log);
        if let Some(threads) = threads {
            command.args(["--fuse-threads", threads]);
        }
        command
    }

    /// For `which` with a [`QUICK_STOP`]; of ours, for a mount that takes
    /// changes.
    pub fn quick_command(&self, which: Which, server: &Server) -> Command {
        let mut command = match which {
            Which::Legacy => self.command(which, server),
            Which::CoreVfs => self.writable_command_to(&server.daemon.socket, &self.state()),
        };
        command.args(QUICK_STOP);
        command
    }

    /// Starts a [`Self::quick_command`] and waits for its mount.
    pub fn start_quick(&self, which: Which, server: &Server) -> Jjfsd {
        self.start_command(which, &mut self.quick_command(which, server))
    }

    /// Starts one and waits for its mount.
    pub fn start(&self, which: Which, server: &Server) -> Jjfsd {
        self.start_command(which, &mut self.command(which, server))
    }

    pub fn start_command(&self, which: Which, command: &mut Command) -> Jjfsd {
        let log = self.dir.path().join("log");
        let mut jjfsd = Jjfsd::spawn_with_log(command, &self.mount(), Some(&log));
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(source) = mounted_source(&self.mount()) {
                assert_eq!(source, "jjfsd", "something else is mounted");
                which.check(jjfsd.id());
                return jjfsd;
            }
            if let Some(status) = jjfsd.try_wait().unwrap() {
                panic!(
                    "{which:?} ended before it mounted: {status}\n{}",
                    self.log()
                );
            }
            assert!(Instant::now() < deadline, "no mount\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Runs `work` on another thread and returns what it gave and how long it took.
/// Fails after `limit`, whatever `work` is stuck in.
pub fn within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> T + Send + 'static,
) -> (T, Duration) {
    let (done, result) = mpsc::channel();
    let start = Instant::now();
    std::thread::spawn(move || done.send(work()));
    let result = result.recv_timeout(limit).expect("not done in time");
    (result, start.elapsed())
}

/// The end and the output of `command`, which must not mount anything. Kills it
/// and fails if it takes longer than 20 s.
pub fn output_of(command: &mut Command) -> Output {
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let process = Pid::from_child(&child);
    let (done, output) = mpsc::channel();
    std::thread::spawn(move || done.send(child.wait_with_output()));
    match output.recv_timeout(Duration::from_secs(20)) {
        Ok(output) => output.unwrap(),
        Err(_) => {
            let _ = kill_process(process, Signal::KILL);
            panic!("{command:?} does not end");
        }
    }
}

/// Starts one in a place of its own on the state directory `state`, which
/// another jjfsd holds, and expects that it says so and ends.
pub fn expect_in_use(which: Which, server: &Server, state: &Path) {
    let own = Place::new();
    let mut command = own.command_with_state(which, server, state);
    let mut jjfsd = Jjfsd::spawn(&mut command, &own.mount());
    let status = exit_within(&mut jjfsd, Duration::from_secs(20));
    let text = own.log();
    assert_eq!(status.code(), Some(1), "{text}");
    assert!(text.contains("another jjfsd uses"), "{text}");
}

/// Waits for the end of `jjfsd`, for at most `limit`.
pub fn exit_within(jjfsd: &mut Jjfsd, limit: Duration) -> ExitStatus {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = jjfsd.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "still running after {limit:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Stops ours with a signal and expects a clean end, with nothing left behind.
#[track_caller]
pub fn stop(mut jjfsd: Jjfsd) {
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, Duration::from_secs(20));
    assert_eq!(status.code(), Some(0));
}

/// What a stop leaves behind, with status 3.
#[derive(Clone, Copy, Debug)]
pub enum Left {
    /// Changes that no checkout has retired.
    Changes,
    /// Ignored files, or files that an earlier jjfsd left, of which no snapshot
    /// has told since whether they are changes.
    Unchecked,
    /// A checkout that is still running.
    Unfinished,
}

impl Left {
    fn text(self) -> &'static str {
        match self {
            Self::Changes => "that jj-daemon has not snapshotted",
            Self::Unchecked => "unmounting, but ignored files could not be checked",
            Self::Unfinished => "retires the writes no snapshot had seen",
        }
    }
}

/// Stops ours, which takes changes, and expects that it tells of `left`.
#[track_caller]
pub fn stop_and_hear_of(left: Left, place: &Place, mut jjfsd: Jjfsd) {
    let logged = place.log().len();
    jjfsd.sigterm();
    let status = exit_within(&mut jjfsd, Duration::from_secs(20));
    let log = place.log().split_off(logged);
    assert_eq!(status.code(), Some(3), "{log}");
    assert!(log.contains(left.text()), "{left:?}: {log}");
}

/// [`stop_and_hear_of`], and expects that the next one, which `command`
/// starts, shows every file with the bytes that it has now.
#[track_caller]
pub fn stop_with(left: Left, place: &Place, command: &mut Command, jjfsd: Jjfsd) {
    let files = || {
        let mut files = contents(&place.mount());
        files.retain(|path, _| !path.is_dir());
        files.into_iter().map(|(path, (bytes, _))| (path, bytes))
    };
    let before: Vec<_> = files().collect();
    stop_and_hear_of(left, place, jjfsd);
    let mut next = place.start_command(Which::CoreVfs, command);
    let after: BTreeMap<_, _> = files().collect();
    for (path, bytes) in before {
        let same = after.get(&path) == Some(&bytes);
        assert!(same, "{path:?} is lost or has other bytes");
    }
    next.kill().unwrap();
    next.wait().unwrap();
}

/// Stops `process` with SIGSTOP and waits until each of its threads has
/// stopped. The signal alone is not enough: until a thread runs into it, it
/// goes on serving requests.
pub fn freeze(process: Pid) {
    kill_process(process, Signal::STOP).unwrap();
    let tasks = format!("/proc/{}/task", process.as_raw_nonzero());
    // The state follows the name, which is in parentheses. A thread that has
    // ended serves nothing either.
    let is_stopped = |stat: String| {
        let state = stat.rsplit_once(") ").map(|(_, state)| state);
        state.is_some_and(|state| state.starts_with(['T', 't', 'Z', 'X']))
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let mut stats = fs::read_dir(&tasks)
            .unwrap()
            .filter_map(|task| fs::read_to_string(task.ok()?.path().join("stat")).ok());
        if stats.all(is_stopped) {
            return;
        }
        assert!(Instant::now() < deadline, "it does not stop");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Ends the default jjfsd, which has no unsaved changes. How it stops is not
/// what these tests are about, and it waits without a limit for whoever holds
/// the mount, such as a sandbox that started meanwhile. So it is killed if it
/// takes long: it keeps nothing in memory that a restart needs.
pub fn end_default(mut jjfsd: Jjfsd) {
    jjfsd.sigterm();
    let deadline = Instant::now() + Duration::from_secs(20);
    while jjfsd.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            eprintln!("NOTE: the default jjfsd did not stop in time and is killed");
            jjfsd.kill().unwrap();
            jjfsd.wait().unwrap();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// [`stop`] or [`end_default`].
#[track_caller]
pub fn end(which: Which, jjfsd: Jjfsd) {
    match which {
        Which::CoreVfs => stop(jjfsd),
        Which::Legacy => end_default(jjfsd),
    }
}

/// [`stop_with`] or [`end_default`].
#[track_caller]
pub fn end_with(left: Left, which: Which, place: &Place, server: &Server, jjfsd: Jjfsd) {
    match which {
        Which::CoreVfs => stop_with(left, place, &mut command(place, server), jjfsd),
        Which::Legacy => end_default(jjfsd),
    }
}

/// Compares both answers with the recording `name`, see [`crate::recorded`].
#[track_caller]
pub fn both_as_recorded(name: &str, default: &str, ours: &str) {
    crate::recorded::both_as_recorded("tests/mount/recorded", name, default, ours);
}

/// What each attempt gave: its errno, or 0.
pub fn answers(results: &[(impl std::fmt::Display, i32)]) -> String {
    let results = results.iter();
    let lines = results.map(|(what, errno)| format!("{what}: {errno}\n"));
    lines.collect()
}

/// Bytes as the recordings have them. No two contents look alike: the quotes
/// leave no single backslash before a parenthesis or an `x`.
pub fn quoted(bytes: &[u8]) -> String {
    let mut text = String::new();
    for chunk in bytes.utf8_chunks() {
        let valid = format!("{:?}", chunk.valid());
        text += &valid[1..valid.len() - 1];
        for byte in chunk.invalid() {
            text += &format!("\\x{byte:02x}");
        }
    }
    let text = text.replace("(1000 zeros)", "\\(1000 zeros)");
    format!("\"{}\"", text.replace(&"\\0".repeat(1000), "(1000 zeros)"))
}

#[test]
fn different_bytes_are_quoted_differently() {
    let contents: [&[u8]; 9] = [
        &[0; 1000],
        b"(1000 zeros)",
        b"\\(1000 zeros)",
        b"\xff",
        b"\xfe",
        "\u{fffd}".as_bytes(),
        b"\\xff",
        b"\0",
        b"\\0",
    ];
    let quoted: std::collections::BTreeSet<_> = contents.iter().map(|it| quoted(it)).collect();
    assert_eq!(quoted.len(), contents.len(), "{quoted:?}");
}
