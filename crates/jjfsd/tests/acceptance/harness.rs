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
//! * **failed**: a `RED:` check failed (the system under test is wrong), or
//!   anything else panicked (a harness error).

use std::cell::RefCell;
use std::io::Write as _;
use std::panic::AssertUnwindSafe;
use std::process::Command;
use std::sync::OnceLock;

use crate::binary::Binary;
use crate::manifest;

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
}

impl Implementation {
    const ALL: [Self; 2] = [Self::Legacy, Self::CoreVfs];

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
        }
    }

    /// The crate of its dispatcher, as `jjfsd --version` names it.
    pub fn dispatcher(self) -> &'static str {
        match self {
            Self::Legacy => "core_vfs_reimpl",
            Self::CoreVfs => "core_vfs",
        }
    }
}

/// A prerequisite of a scenario.
#[derive(Clone, Copy, Debug)]
pub enum Need {
    /// `/dev/fuse` opens for reading and writing, and `fusermount3` (or
    /// `fusermount`) runs.
    Fuse,
}

/// Every scenario mounts.
pub const MOUNT: &[Need] = &[Need::Fuse];

thread_local! {
    static CURRENT: RefCell<String> = const { RefCell::new(String::new()) };
    static KNOWN_RED: RefCell<Option<String>> = const { RefCell::new(None) };
    static IMPLEMENTATION: RefCell<Option<Implementation>> = const { RefCell::new(None) };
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
/// names: checks `needs`, runs `body`, prints the outcome.
pub fn run(scenario: &str, needs: &[Need], body: impl FnOnce(Implementation)) {
    let implementation = Implementation::from_env();
    let full_name = format!("{scenario}::{}", implementation.name());
    CURRENT.with(|current| *current.borrow_mut() = full_name.clone());
    KNOWN_RED.with(|known| known.borrow_mut().take());
    IMPLEMENTATION.with(|current| *current.borrow_mut() = Some(implementation));

    // Before anything can skip: a wrong or missing binary always fails.
    let binary = Binary::under_test(implementation);
    let record = |outcome: &str| manifest::record(scenario, outcome, &[("binary", binary)], &[]);
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let ready = prerequisites(&full_name, needs);
        if ready {
            body(implementation);
        }
        ready
    }));
    match result {
        Ok(false) => record("skipped"),
        Ok(true) => match KNOWN_RED.with(|known| known.borrow_mut().take()) {
            Some(message) => {
                record("known red");
                loud(&format!("KNOWN RED {full_name}: {message}"));
            }
            None => {
                record("green");
                loud(&format!("GREEN {full_name}"));
            }
        },
        Err(payload) => {
            record("failed");
            std::panic::resume_unwind(payload)
        }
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
            Command::new(name)
                .arg("--version")
                .output()
                .is_ok_and(|output| output.status.success())
        })
    })
}

/// What is missing for `need`, if anything.
fn missing(need: Need) -> Option<String> {
    match need {
        Need::Fuse => {
            let fuse = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/fuse")
                .is_ok();
            let fusermount = fusermount().is_some();
            (!(fuse && fusermount)).then(|| {
                format!("FUSE is unavailable (/dev/fuse: {fuse}, fusermount: {fusermount})")
            })
        }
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
