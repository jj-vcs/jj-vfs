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

//! Which implementation runs, what a scenario needs, and how it ends.
//!
//! Outcomes, as in the fork's end-to-end acceptance suite:
//!
//! * **green**: every check held.
//! * **known red**: the body is wrapped in [`expect_red_for`], the
//!   implementation under test is one of those it names, and the body failed
//!   with a `RED:` message containing the expected text. Printed as `KNOWN
//!   RED`. For any other implementation the body is an ordinary check.
//! * **fixed**: an [`expect_red_for`] body passed for a named implementation;
//!   the scenario fails with `FIXED:` so that the wrapper gets removed.
//! * **skipped**: a prerequisite is missing. Printed as `SKIPPED` on stderr,
//!   past libtest's capture, so a skip is never mistaken for a pass; with
//!   `JJ_VFS_REQUIRE_E2E=1` the scenario fails instead.
//! * **left out**: only in a run that names an implementation that only reads
//!   ([`Implementation::only_reads`]): the scenario changes something. Printed
//!   as `LEFT OUT`. A scenario with a part that only reads runs that part, and
//!   names what it left out (see [`run_reading`]).
//! * **failed**: a `RED:` check failed (the system under test is wrong), or
//!   anything else panicked (a harness error). A call that returned an errno
//!   where the scenario just unwraps the result is `RED:` too, and so is a
//!   scenario that its watchdog had to end (see [`crate::watch`]).

use std::cell::RefCell;
use std::io::Write as _;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use crate::binary::Binary;
use crate::manifest;
use crate::observe::HELPER_LIMIT;
use crate::observe::output_within;
use crate::subject::FUSE_THREADS;
use crate::watch;

/// How long a scenario may take before its watchdog kills the jjfsd it
/// started. Far above what the slowest takes on a loaded machine: it ends a
/// hang, it does not judge speed.
pub const SCENARIO_LIMIT: Duration = Duration::from_secs(600);

/// The variable that picks the implementation under test.
pub const IMPL_VAR: &str = "JJFSD_ACCEPTANCE_IMPL";

/// An implementation of the file system jjfsd serves.
///
/// Each is a binary of its own. [`Binary`] checks that the one that runs is
/// the implementation asked for; scenarios do not change with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Implementation {
    /// The implementation jjfsd is built with today, on `core_vfs_reimpl`.
    /// The scenarios' expectations were recorded from it.
    Legacy,
    /// The implementation on `core_vfs`. Its binary is not built here:
    /// `JJFSD_ACCEPTANCE_BIN` has to name it.
    CoreVfs,
    /// The one on `core_vfs` that serves the committed tree. It refuses every
    /// change and every checkout to another tree, and a snapshot finds no
    /// changes. A name of its own, so that no run about one that takes changes
    /// leaves scenarios out; and each start checks that the mount refuses a
    /// change.
    CoreVfsReadOnly,
}

impl Implementation {
    const ALL: [Self; 3] = [Self::Legacy, Self::CoreVfs, Self::CoreVfsReadOnly];

    /// The implementation `JJFSD_ACCEPTANCE_IMPL` names, or legacy.
    pub fn from_env() -> Self {
        Self::from_var(IMPL_VAR)
    }

    /// The implementation the variable `name` names; legacy when it is unset.
    /// Any other value is a harness error: a run never falls back to another
    /// implementation than the one asked for.
    pub fn from_var(name: &str) -> Self {
        match std::env::var(name) {
            Err(std::env::VarError::NotPresent) => Self::Legacy,
            Ok(value) => Self::ALL
                .into_iter()
                .find(|implementation| implementation.name() == value)
                .unwrap_or_else(|| {
                    panic!(
                        "{name}={value:?} names no implementation; use one of {:?}",
                        Self::ALL.map(Self::name)
                    )
                }),
            Err(error) => panic!("{name}: {error}"),
        }
    }

    /// The name in reports and in `JJFSD_ACCEPTANCE_IMPL`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::CoreVfs => "core_vfs",
            Self::CoreVfsReadOnly => "core_vfs_read_only",
        }
    }

    /// Whether its mount refuses every change, so that there is nothing for a
    /// snapshot to find or for a checkout to another tree to keep.
    pub fn only_reads(self) -> bool {
        self == Self::CoreVfsReadOnly
    }

    /// The `--fuse-threads` to give it where `wanted` were asked for: the one
    /// that only reads refuses more than one.
    pub fn fuse_threads(self, wanted: u16) -> u16 {
        if self.only_reads() { 1 } else { wanted }
    }

    /// The crate of its dispatcher, as `jjfsd --version` names it.
    pub fn dispatcher(self) -> &'static str {
        match self {
            Self::Legacy => "core_vfs_reimpl",
            Self::CoreVfs | Self::CoreVfsReadOnly => "core_vfs",
        }
    }
}

/// A prerequisite of a scenario.
#[derive(Clone, Copy, Debug)]
pub enum Need {
    /// A FUSE file system can be mounted: tried once per test process, with
    /// `fusermount3` (or `fusermount`) and an empty directory. That
    /// `/dev/fuse` opens and the tool runs is not enough, a container can
    /// have both and still refuse the mount.
    Fuse,
}

/// Every scenario mounts.
pub const MOUNT: &[Need] = &[Need::Fuse];

thread_local! {
    static CURRENT: RefCell<String> = const { RefCell::new(String::new()) };
    static KNOWN_RED: RefCell<Option<String>> = const { RefCell::new(None) };
    static IMPLEMENTATION: RefCell<Option<Implementation>> = const { RefCell::new(None) };
    static LEFT_OUT: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Fails the current check: the system under test does not behave as
/// recorded.
#[track_caller]
pub fn red(message: impl std::fmt::Display) -> ! {
    panic!("RED: {message}")
}

/// `assert!` for the system under test: fails with a `RED:` message.
macro_rules! check {
    ($condition:expr, $($message:tt)+) => {
        if !$condition {
            $crate::harness::red(format_args!($($message)+));
        }
    };
}

/// `assert_eq!` for the system under test.
macro_rules! check_eq {
    ($seen:expr, $expected:expr, $($message:tt)+) => {
        match (&$seen, &$expected) {
            (seen, expected) => {
                if seen != expected {
                    $crate::harness::red(format_args!(
                        "{}\n  seen:     {:?}\n  expected: {:?}",
                        format_args!($($message)+),
                        seen,
                        expected
                    ));
                }
            }
        }
    };
}

pub(crate) use check;
pub(crate) use check_eq;

/// Runs one scenario against the implementation `JJFSD_ACCEPTANCE_IMPL`
/// names: checks `needs`, runs `body`, prints the outcome. An implementation
/// that only reads does not run it.
pub fn run(scenario: &str, needs: &[Need], body: impl FnOnce(Implementation)) {
    run_parts(scenario, needs, false, body);
}

/// Like [`run`], for a scenario that also makes sense without a change, or
/// has a part that does. It asks [`takes_changes`] before every other part.
pub fn run_reading(scenario: &str, needs: &[Need], body: impl FnOnce(Implementation)) {
    run_parts(scenario, needs, true, body);
}

/// Whether the scenario may go on to `what`, a part that changes the mount or
/// asks for a snapshot or a checkout. `false` only for an implementation that
/// only reads; the outcome then names `what` as left out.
pub fn takes_changes(what: &str) -> bool {
    let current = IMPLEMENTATION
        .with(|current| *current.borrow())
        .expect("takes_changes outside harness::run");
    if current.only_reads() {
        LEFT_OUT.with(|left_out| left_out.borrow_mut().push(what.to_owned()));
    }
    !current.only_reads()
}

fn run_parts(scenario: &str, needs: &[Need], reads: bool, body: impl FnOnce(Implementation)) {
    let implementation = Implementation::from_env();
    let full_name = format!("{scenario}::{}", implementation.name());
    CURRENT.with(|current| *current.borrow_mut() = full_name.clone());
    KNOWN_RED.with(|known| known.borrow_mut().take());
    IMPLEMENTATION.with(|current| *current.borrow_mut() = Some(implementation));
    LEFT_OUT.with(|left_out| left_out.borrow_mut().clear());

    // Before anything can skip: a wrong or missing binary always fails.
    let binary = Binary::under_test(implementation);
    let record = |outcome: &str| {
        let threads = implementation.fuse_threads(FUSE_THREADS);
        let mut details = vec![("fuse_threads", threads.to_string())];
        let left_out = left_out();
        if !left_out.is_empty() {
            details.push(("left_out", left_out));
        }
        manifest::record(scenario, outcome, &[("binary", binary)], &details);
    };
    if implementation.only_reads() && !reads {
        takes_changes("all of it");
        record("left out");
        loud(&format!(
            "LEFT OUT {full_name}: it needs a mount that takes changes"
        ));
        return;
    }
    let (result, expired) = watch::watched(SCENARIO_LIMIT, || {
        let ready = prerequisites(&full_name, needs);
        if ready {
            body(implementation);
        }
        ready
    });
    match verdict(result, expired) {
        Ok(false) => record("skipped"),
        Ok(true) => match KNOWN_RED.with(|known| known.borrow_mut().take()) {
            Some(message) => {
                record("known red");
                loud(&format!("KNOWN RED {full_name}: {message}"));
                if !left_out().is_empty() {
                    loud(&format!("LEFT OUT of {full_name}: {}", left_out()));
                }
            }
            None => {
                record("green");
                match left_out() {
                    parts if parts.is_empty() => loud(&format!("GREEN {full_name}")),
                    parts => loud(&format!("GREEN {full_name}; LEFT OUT: {parts}")),
                }
            }
        },
        Err(message) => {
            record("failed");
            // The hook has printed the panic itself, with its place; the
            // verdict on it may say more.
            loud(&format!("FAILED {full_name}: {message}"));
            std::panic::resume_unwind(Box::new(message))
        }
    }
}

/// The parts the current scenario left out.
fn left_out() -> String {
    LEFT_OUT.with(|left_out| left_out.borrow().join("; "))
}

/// What a scenario's end means: its value, or the message it fails with.
/// `expired` is what its watchdog says, and fails it whatever its end was: a
/// check that expects a failure may have taken the kill for it.
pub fn verdict<T>(result: std::thread::Result<T>, expired: Option<String>) -> Result<T, String> {
    let ended = result.map_err(|payload| {
        let message = panic_message(&*payload);
        // How an `io::Error` with an errno prints from `unwrap` or `expect`.
        if !message.starts_with("RED:") && message.contains("Os { code: ") {
            format!("RED: a call failed that has to work: {message}")
        } else {
            message
        }
    });
    match (ended, expired) {
        (ended, None) => ended,
        (Ok(_), Some(expired)) => Err(format!("RED: {expired}")),
        (Err(message), Some(expired)) => Err(format!("RED: {expired}; then: {message}")),
    }
}

/// Whether everything in `needs` is there. If not, says so as `SKIPPED
/// <name>`, or fails with `JJ_VFS_REQUIRE_E2E=1`.
pub fn prerequisites(name: &str, needs: &[Need]) -> bool {
    let missing: Vec<String> = needs.iter().filter_map(|need| missing(*need)).collect();
    if missing.is_empty() {
        return true;
    }
    let what = missing.join("; ");
    assert!(
        std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"),
        "JJ_VFS_REQUIRE_E2E=1 but a prerequisite of {name} is missing: {what}"
    );
    loud(&format!("SKIPPED {name}: {what}"));
    false
}

/// Marks `body` as a known defect of the `implementations` it names: for
/// one of them it must fail with a `RED:` message that contains `expected`,
/// and `reason` says why. Any other implementation runs `body` as a plain
/// check: a failure is a failure, and a pass is a pass. Delete the wrapper
/// (keep the body) once the defect is fixed; a passing body of a named
/// implementation fails with `FIXED:`.
pub fn expect_red_for(
    implementations: &[Implementation],
    reason: &str,
    expected: &str,
    body: impl FnOnce(),
) {
    let current = IMPLEMENTATION
        .with(|current| *current.borrow())
        .expect("expect_red_for outside harness::run");
    if !implementations.contains(&current) {
        body();
        return;
    }
    let scenario = CURRENT.with(|current| current.borrow().clone());
    match std::panic::catch_unwind(AssertUnwindSafe(body)) {
        Ok(()) => panic!("FIXED: {scenario} passes now; remove expect_red_for(\"{reason}\")"),
        Err(payload) => {
            let message = panic_message(&*payload);
            if message.starts_with("RED:") && message.contains(expected) {
                KNOWN_RED.with(|known| *known.borrow_mut() = Some(message));
            } else if message.starts_with("RED:") {
                panic!(
                    "red for another reason than expected.\n  expected a RED: containing \
                     {expected:?} ({reason})\n  got: {message}"
                );
            } else {
                std::panic::resume_unwind(payload);
            }
        }
    }
}

/// The unmount tool: `fusermount3`, or `fusermount` when that is all there
/// is; `None` when neither runs. Probed once per test binary, so that the
/// cleanup of a failing scenario does not spawn probes (and cannot fail on
/// one).
pub fn fusermount() -> Option<&'static str> {
    static FUSERMOUNT: OnceLock<Option<&'static str>> = OnceLock::new();
    *FUSERMOUNT.get_or_init(|| {
        ["fusermount3", "fusermount"].into_iter().find(|name| {
            output_within(Command::new(name).arg("--version"), HELPER_LIMIT)
                .is_ok_and(|(status, _)| status.success())
        })
    })
}

/// What is missing for `need`, if anything.
fn missing(need: Need) -> Option<String> {
    match need {
        Need::Fuse => {
            static PROBED: OnceLock<Result<(), String>> = OnceLock::new();
            let probed = PROBED.get_or_init(|| {
                let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
                probe_mount(dir.path())
            });
            (probed.as_ref().err()).map(|error| format!("FUSE is unavailable ({error})"))
        }
    }
}

/// Mounts a FUSE file system on `dir` and unmounts it. Nothing serves it:
/// `fusermount` mounts it and passes the open `/dev/fuse` over the socket that
/// is its standard input here, which closes it with the socket.
fn probe_mount(dir: &Path) -> Result<(), String> {
    let fusermount = fusermount().ok_or("neither fusermount3 nor fusermount runs")?;
    let (ours, theirs) = UnixStream::pair().map_err(|error| error.to_string())?;
    let mounted = output_within(
        Command::new(fusermount)
            .args(["-o", "fsname=jjfsd-probe,nosuid,nodev", "--"])
            .arg(dir)
            .env("_FUSE_COMMFD", "0")
            .stdin(OwnedFd::from(theirs)),
        HELPER_LIMIT,
    );
    drop(ours);
    let unmount = || output_within(Command::new(fusermount).arg("-uz").arg(dir), HELPER_LIMIT);
    let (status, said) = mounted.map_err(|error| {
        // It may have mounted before it was killed.
        let _ = unmount();
        format!("{fusermount}: {error}")
    })?;
    if !status.success() {
        return Err(format!("a probe mount failed: {status}: {}", said.trim()));
    }
    let (status, said) = unmount().map_err(|error| format!("{fusermount}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "the probe mount on {dir:?} cannot be unmounted: {}",
            said.trim()
        ))
    }
}

/// Writes `line` to stderr directly: libtest captures only `eprintln!`, so
/// an outcome shows even in a passing `cargo test` run.
pub fn loud(line: &str) {
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}

pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "a panic without a message".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sets up what `run` sets up for a scenario of the legacy
    /// implementation, without its outcome line: the suite's GREEN and
    /// KNOWN RED lines stay one per scenario.
    fn in_scenario(body: impl FnOnce()) {
        CURRENT.with(|current| *current.borrow_mut() = "harness_self_test::legacy".to_owned());
        KNOWN_RED.with(|known| known.borrow_mut().take());
        IMPLEMENTATION.with(|current| *current.borrow_mut() = Some(Implementation::Legacy));
        body();
    }

    fn legacy_red(expected: &str, body: impl FnOnce()) {
        in_scenario(|| expect_red_for(&[Implementation::Legacy], "self test", expected, body));
    }

    #[test]
    fn a_known_red_with_its_message_passes() {
        legacy_red("the defect", || red("the defect, seen"));
        let known = KNOWN_RED.with(|known| known.borrow_mut().take());
        assert!(
            known.is_some_and(|message| message.contains("the defect, seen")),
            "the known red was not recorded"
        );
    }

    #[test]
    #[should_panic(expected = "red for another reason")]
    fn a_red_for_another_reason_fails() {
        legacy_red("the defect", || red("something else"));
    }

    #[test]
    #[should_panic(expected = "FIXED:")]
    fn a_passing_body_fails_as_fixed() {
        legacy_red("the defect", || {});
    }

    #[test]
    fn an_implementation_not_named_runs_the_body_as_a_check() {
        let mut ran = false;
        in_scenario(|| {
            expect_red_for(&[], "self test", "the defect", || ran = true);
        });
        assert!(ran, "the body did not run");
    }

    #[test]
    #[should_panic(expected = "RED: not named")]
    fn a_red_of_an_implementation_not_named_fails() {
        in_scenario(|| {
            expect_red_for(&[], "self test", "not named", || red("not named"));
        });
    }

    #[test]
    #[should_panic(expected = "a harness error")]
    fn a_harness_error_is_not_a_known_red() {
        legacy_red("harness error", || panic!("a harness error"));
    }

    /// The kill of the watchdog fails a scenario whatever became of its body:
    /// one that passes, or one whose expected failure the kill brought about.
    #[test]
    fn an_expired_watchdog_fails_the_scenario() {
        let expired = || Some("expired".to_owned());
        assert_eq!(verdict(Ok(()), expired()), Err("RED: expired".to_owned()));
        assert_eq!(
            verdict::<()>(Err(Box::new("RED: x")), expired()),
            Err("RED: expired; then: RED: x".to_owned())
        );
        assert_eq!(verdict(Ok(7), None), Ok(7));
    }

    /// A mount that is refused is what is missing, with the tool's reason,
    /// although `/dev/fuse` and the tool are there.
    #[test]
    fn a_refused_mount_is_a_missing_prerequisite() {
        if !prerequisites("probe mount self test", MOUNT) {
            return;
        }
        let error = probe_mount(Path::new("/proc/self/nothing-here")).unwrap_err();
        assert!(
            error.starts_with("a probe mount failed: exit status"),
            "{error}"
        );
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(probe_mount(dir.path()), Ok(()));
        assert!(!crate::subject::is_mounted(dir.path()), "left mounted");
    }

    /// An unwrapped errno is the file system's answer; any other panic is
    /// not taken for one.
    #[test]
    fn an_unwrapped_errno_is_red() {
        let ended = |body: fn()| verdict(std::panic::catch_unwind(body), None).unwrap_err();
        let enoent = ended(|| drop(std::fs::read("/nonexistent/file").unwrap()));
        assert!(enoent.starts_with("RED: a call failed"), "{enoent}");
        assert_eq!(ended(|| panic!("a harness error")), "a harness error");
    }

    #[test]
    #[should_panic(expected = "RED: later")]
    fn a_red_after_a_known_red_still_fails() {
        in_scenario(|| {
            expect_red_for(&[Implementation::Legacy], "self test", "known", || {
                red("known")
            });
            red("later");
        });
    }
}
