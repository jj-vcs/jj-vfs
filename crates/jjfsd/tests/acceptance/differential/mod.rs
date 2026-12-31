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

//! Differential runs: the same sequence of operations on two jjfsd binaries,
//! in lockstep, compared after every step.
//!
//! * **Binaries.** The baseline and the candidate are named by
//!   `JJFSD_DIFF_{BASELINE,CANDIDATE}_BIN` and `_IMPL`. An unset baseline is
//!   the built legacy one, an unset candidate the binary the scenarios run
//!   (`JJFSD_ACCEPTANCE_BIN` and `_IMPL`). With no variable at all a run says
//!   whether legacy agrees with itself. One that names a binary fails if both
//!   sides are the same one. Both get the same trees, arguments and
//!   `--fuse-threads`.
//! * **Two passes.** A generated sequence is made while the first pass runs,
//!   each step from what the baseline's mount shows, and compared in full after
//!   each step ([`Mode::EveryStep`]). Looking at everything fetches and caches
//!   everything, which can hide a fault of a cold path, so the same steps run
//!   again on new mounts, where only a step's own result is compared and
//!   everything else at the end ([`Mode::Sparse`]). The two passes can have
//!   other results: a snapshot classifies files, for one.
//! * **What is not compared** is listed in `side`, where it is left out.
//! * **A mismatch** is written to a trace file and shrunk (`shrink`); a file
//!   replays with `JJFSD_DIFF_REPLAY`. A sequence is never tried again to make
//!   it pass: a mismatch that does not come back fails as such.
//! * **Nothing passes by not running.** A profile without steps, a step on a
//!   slot nothing was opened in, an operation that never succeeded and a
//!   workflow with a step that fails all fail the test.
//! * **Side by side.** A profile runs its seeds at once, half as many as the
//!   machine has threads over all generated profiles in one process (`cargo
//!   test`, as CI runs them; under nextest each profile has its own; `stress`
//!   runs outside it), each with mounts and a watchdog of its own. On a short
//!   step both sides act before both are looked at, so the wait for the coarse
//!   clock before a look comes once per step instead of once per side; a
//!   checkout or a restart is acted on and looked at one side after the other.
//!   What must come up over all seeds is checked after them all.
//! * **The stress profile** (`stress`) has no fixed order, so it checks what
//!   holds in every order and is neither shrunk nor replayed.

mod generate;
mod lockstep;
mod meant;
mod shrink;
mod side;
mod standing;
mod stress;
mod trace;

use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::PathBuf;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use generate::Rng;
use lockstep::Mismatch;
use lockstep::Pair;
use lockstep::Report;
use meant::Meant;
use trace::Mode;
use trace::Trace;

use crate::binary::BIN_VAR;
use crate::binary::Binary;
use crate::binary::path_from;
use crate::harness;
use crate::harness::Implementation;
use crate::manifest;
use crate::subject::FUSE_THREADS;
use crate::watch;

/// How long one step may take, on both sides together, before the watchdog
/// kills their jjfsd. The slowest is the start of two mounts.
const STEP_LIMIT: Duration = Duration::from_secs(300);

/// The most a mismatch may cost to shrink.
const SHRINK_RUNS: usize = 60;
const SHRINK_TIME: Duration = Duration::from_secs(180);

/// A kind of generated sequence: how often each operation comes, and what
/// runs by default.
struct Profile {
    name: &'static str,
    weights: &'static [(u32, &'static str)],
    seeds: &'static [u64],
    steps: usize,
    /// The differences of a jjfsd on core_vfs that are meant to be there.
    meant: &'static [Meant],
}

const FULL: Profile = Profile {
    name: "full",
    weights: generate::FULL,
    seeds: &[1, 2, 3, 4],
    steps: 80,
    meant: &[
        Meant::TimesOfRenamed,
        Meant::AccessTimes,
        Meant::IgnoredDirectories,
        Meant::TimeOfRoot,
        Meant::ExchangeRefused,
        Meant::ChangesKept,
        Meant::SymlinksKept,
        Meant::ChangesIgnoredAgain,
        Meant::TimesOfBroughtDirectories,
        Meant::RootTimeOfFirstLook,
        Meant::NewDirectoriesKept,
        Meant::TimesOfLinkDirectories,
        Meant::TimesOfUnwritten,
        Meant::TimesOfSplitLinks,
        Meant::LinksOfRemoved,
        Meant::NumbersOfForgotten,
        Meant::TimesAfterRefusal,
        Meant::TimesOfUnseenDirectories,
        Meant::TimesOfUnseenFiles,
    ],
};

/// [`FULL`] with seeds that agree with a jjfsd on core_vfs, and that need every
/// one of its differences. About a third of all seeds find one that
/// `docs/jjfsd-differences.md` does not name, or not fully, among them seed 3
/// of [`FULL`]: `full_profile` stays red there until the document says of each
/// whether it is meant. Some of the others agree only where the state directory
/// is on a file system with `relatime`: the new jjfsd shows the access time of
/// its copy of an ignored file. These agree on a tmpfs, too.
const AGREEING: Profile = Profile {
    seeds: &[8, 19, 205, 207, 310],
    ..FULL
};

/// Changes nothing through the mount, for a candidate that only reads. The
/// tree still changes under it, by checkouts.
const READ_ONLY: Profile = Profile {
    name: "read-only",
    weights: generate::READ_ONLY,
    seeds: &[1, 2],
    steps: 60,
    meant: &[
        Meant::AccessTimes,
        Meant::TimesOfBroughtDirectories,
        Meant::TimesNobodySaw,
    ],
};

/// The recorded workflows.
const WORKFLOWS: [(&str, &str); 3] = [
    ("editor-save", include_str!("traces/editor_save.trace")),
    ("cargo-build", include_str!("traces/cargo_build.trace")),
    ("restart", include_str!("traces/restart.trace")),
];

/// The meant differences in those.
const MEANT_IN_WORKFLOWS: &[Meant] = &[
    Meant::EditsKept,
    Meant::AccessTimes,
    Meant::IgnoredDirectories,
    Meant::TimeOfRoot,
];

const BASELINE_BIN: &str = "JJFSD_DIFF_BASELINE_BIN";
const CANDIDATE_BIN: &str = "JJFSD_DIFF_CANDIDATE_BIN";
const CANDIDATE_IMPL: &str = "JJFSD_DIFF_CANDIDATE_IMPL";

/// The variables that name the candidate and its implementation, when
/// `is_set` says which variables are there.
fn candidate_vars(is_set: impl Fn(&str) -> bool) -> (&'static str, &'static str) {
    if is_set(CANDIDATE_BIN) {
        (CANDIDATE_BIN, CANDIDATE_IMPL)
    } else if is_set(CANDIDATE_IMPL) {
        (BIN_VAR, CANDIDATE_IMPL)
    } else {
        (BIN_VAR, harness::IMPL_VAR)
    }
}

/// Refuses two sides that are one binary in a run that `is_named`, one that
/// names a binary: it would agree with itself and say nothing about the other.
fn check_two(is_named: bool, baseline: &Binary, candidate: &Binary) -> Result<(), String> {
    if is_named && baseline.sha256 == candidate.sha256 {
        return Err(format!(
            "the baseline {:?} and the candidate {:?} are the same binary: name two with \
             {BASELINE_BIN} and {CANDIDATE_BIN}",
            baseline.path, candidate.path
        ));
    }
    Ok(())
}

/// The two binaries of this run, identified once.
fn binaries() -> &'static (Binary, Binary) {
    static BINARIES: OnceLock<Result<(Binary, Binary), String>> = OnceLock::new();
    BINARIES
        .get_or_init(|| {
            let identify = |bin: &str, implementation: &str| {
                Binary::identify(&path_from(bin), Implementation::from_var(implementation))
            };
            let is_set = |name: &str| std::env::var_os(name).is_some();
            let baseline = identify(BASELINE_BIN, "JJFSD_DIFF_BASELINE_IMPL")?;
            let (bin, implementation) = candidate_vars(is_set);
            let candidate = identify(bin, implementation)?;
            let is_named = [BASELINE_BIN, CANDIDATE_BIN, BIN_VAR]
                .into_iter()
                .any(is_set);
            check_two(is_named, &baseline, &candidate)?;
            Ok((baseline, candidate))
        })
        .as_ref()
        .unwrap_or_else(|error| panic!("{error}"))
}

/// `meant` counts only between the two that differ so.
fn pair(meant: &'static [Meant]) -> Pair<'static> {
    let (baseline, candidate) = binaries();
    let is_meant = (baseline.implementation, candidate.implementation)
        == (Implementation::Legacy, Implementation::CoreVfs);
    Pair {
        meant: if is_meant { meant } else { &[] },
        baseline,
        candidate,
        fuse_threads: number("JJFSD_DIFF_FUSE_THREADS").unwrap_or(FUSE_THREADS),
        tamper: None,
    }
}

/// The number in the variable `name`, if it is set.
fn number<T: std::str::FromStr>(name: &str) -> Option<T> {
    let value = std::env::var(name).ok()?;
    let number = value.parse().ok();
    Some(number.unwrap_or_else(|| panic!("{name}={value:?} is not a number it can take")))
}

/// Runs `body` as the differential run `name`: checks the prerequisites and
/// records the outcome. `body` returns what to record besides.
fn run(
    name: &str,
    meant: &'static [Meant],
    body: impl FnOnce(&Pair) -> Vec<(&'static str, String)>,
) {
    let pair = pair(meant);
    let record = |outcome: &str, details: &[(&str, String)]| {
        let binaries = [("baseline", pair.baseline), ("candidate", pair.candidate)];
        manifest::record(&format!("differential/{name}"), outcome, &binaries, details);
    };
    if leaves_all_out(&pair) {
        // Every sequence snapshots and checks out at least.
        record(
            "left out",
            &[("left_out", "both mounts have to take changes".to_owned())],
        );
        harness::loud(&format!(
            "LEFT OUT differential/{name}: it needs two mounts that take changes"
        ));
        return;
    }
    let (result, expired) = watch::watched(STEP_LIMIT, || {
        harness::prerequisites(&format!("differential/{name}"), harness::MOUNT).then(|| body(&pair))
    });
    match harness::verdict(result, expired) {
        Ok(None) => record("skipped", &[]),
        Ok(Some(details)) => {
            record("agree", &details);
            harness::loud(&format!("AGREE differential/{name}: {details:?}"));
        }
        Err(error) => {
            record("failed", &[("error", error.clone())]);
            std::panic::resume_unwind(Box::new(error));
        }
    }
}

/// Whether a run leaves every sequence out: one of the two only reads.
fn leaves_all_out(pair: &Pair) -> bool {
    [pair.baseline, pair.candidate]
        .iter()
        .any(|binary| binary.implementation.only_reads())
}

/// How many seeds of the generated profiles run at once in this process, over
/// all of them (only one under nextest, which runs each test in its own
/// process); `stress` runs outside it. A seed keeps two jjfsd busy, so half as
/// many as the machine has threads: more makes a slow dirty notice likelier to
/// pass its bound of 10 s.
fn most_seeds() -> usize {
    std::thread::available_parallelism().map_or(1, |n| (n.get() / 2).max(1))
}

/// The seeds that run now, at most [`most_seeds`].
static SEED_SLOTS: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

/// One of [`SEED_SLOTS`], given back when dropped.
struct SeedSlot;

impl SeedSlot {
    fn take() -> Self {
        let most = most_seeds();
        let (taken, freed) = &SEED_SLOTS;
        let mut taken = taken.lock().unwrap_or_else(PoisonError::into_inner);
        while *taken >= most {
            taken = freed.wait(taken).unwrap_or_else(PoisonError::into_inner);
        }
        *taken += 1;
        Self
    }
}

impl Drop for SeedSlot {
    fn drop(&mut self) {
        let (taken, freed) = &SEED_SLOTS;
        *taken.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        freed.notify_one();
    }
}

/// What the runs of one seed have shown: the operations that succeeded, and
/// the meant differences that came up.
type Shown = (BTreeSet<String>, BTreeSet<Meant>);

fn run_profile(profile: &Profile) {
    let left_out = leaves_all_out(&pair(profile.meant));
    let seeds: Vec<u64> = match std::env::var("JJFSD_DIFF_SEEDS") {
        Err(_) => profile.seeds.to_vec(),
        Ok(list) => list
            .split(',')
            .map(|seed| {
                seed.trim()
                    .parse()
                    .expect("JJFSD_DIFF_SEEDS: seeds, by commas")
            })
            .collect(),
    };
    assert!(
        !seeds.is_empty(),
        "the profile {} has no seeds",
        profile.name
    );
    let length = number("JJFSD_DIFF_STEPS").unwrap_or(profile.steps);
    // Seeds side by side, each with mounts and a watchdog of its own. A pool of
    // as many workers as may run at once bounds the threads for a long
    // `JJFSD_DIFF_SEEDS`; each takes a slot of `SEED_SLOTS` per seed. A seed
    // that fails does not stop the others: every failure is told after all.
    let next = AtomicUsize::new(0);
    let ran = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..most_seeds().min(seeds.len()) {
            scope.spawn(|| {
                while let Some(&seed) = seeds.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let _slot = SeedSlot::take();
                    let one = catch_unwind(AssertUnwindSafe(|| {
                        run_seed(profile, seed, length, left_out)
                    }));
                    let mut ran = ran.lock().unwrap_or_else(PoisonError::into_inner);
                    ran.push((seed, one));
                }
            });
        }
    });
    let mut ran = ran.into_inner().unwrap_or_else(PoisonError::into_inner);
    ran.sort_by_key(|(seed, _)| *seed);
    let mut shown: Vec<Option<Shown>> = Vec::new();
    let mut failed = Vec::new();
    for (seed, one) in ran {
        match one {
            Ok(one) => shown.push(one),
            Err(panic) => failed.push((seed, panic)),
        }
    }
    if failed.len() == 1 {
        let (_, panic) = failed.remove(0);
        std::panic::resume_unwind(panic);
    }
    if !failed.is_empty() {
        let told: Vec<String> = (failed.iter())
            .map(|(seed, panic)| format!("seed {seed}: {}", harness::panic_message(&**panic)))
            .collect();
        panic!("{} seeds failed:\n{}", told.len(), told.join("\n"));
    }
    if left_out {
        return; // Nothing ran, so no operation has succeeded.
    }
    let Some(shown) = shown.into_iter().collect::<Option<Vec<_>>>() else {
        return; // FUSE is missing, and `run` has said so.
    };
    // By operation, over all seeds: a profile whose links all fail, say,
    // compares nothing about links.
    let (mut succeeded, mut applied) = (BTreeSet::new(), BTreeSet::new());
    for (seed_succeeded, seed_applied) in shown {
        succeeded.extend(seed_succeeded);
        applied.extend(seed_applied);
    }
    if std::env::var_os("JJFSD_DIFF_SEEDS").is_none() && length >= profile.steps {
        let idle: Vec<_> = (profile.weights.iter().map(|(_, verb)| *verb))
            .filter(|verb| !succeeded.contains(*verb))
            .collect();
        assert!(
            idle.is_empty(),
            "no step of these operations succeeded in the profile {}: {idle:?}",
            profile.name
        );
        check_applied(profile.name, profile.meant, &applied);
    }
}

/// Runs the sequence of `seed`, `length` steps long, in both passes. `None`
/// when FUSE is missing.
fn run_seed(profile: &Profile, seed: u64, length: usize, left_out: bool) -> Option<Shown> {
    let (mut succeeded, mut applied) = (BTreeSet::new(), BTreeSet::new());
    let mut trace = Trace {
        name: format!("{}-{seed}", profile.name),
        mode: Mode::EveryStep,
        steps: Vec::new(),
    };
    run(
        &format!("{}/every-step", trace.name),
        profile.meant,
        |pair| {
            let mut rng = Rng::new(seed);
            let mut queued = None;
            let mut made = 0;
            let report = pair.run(trace.mode, |view| {
                made += 1;
                (made <= length)
                    .then(|| generate::step(&mut rng, &mut queued, profile.weights, view))
            });
            trace.steps.clone_from(&report.steps);
            succeeded.extend(report.succeeded.iter().cloned());
            applied.extend(report.applied.iter().copied());
            settle(pair, &trace, &report)
        },
    );
    if trace.steps.is_empty() && !left_out {
        return None;
    }
    trace.mode = Mode::Sparse;
    run(&format!("{}/sparse", trace.name), profile.meant, |pair| {
        let report = pair.run_steps(trace.mode, &trace.steps);
        applied.extend(report.applied.iter().copied());
        settle(pair, &trace, &report)
    });
    Some((succeeded, applied))
}

/// Fails if one of the differences `meant` did not come up in any run: then
/// nothing shows that it is still there.
fn check_applied(name: &str, meant: &'static [Meant], applied: &BTreeSet<Meant>) {
    let mut unused = pair(meant).meant.to_vec();
    unused.retain(|meant| !applied.contains(meant));
    assert!(
        unused.is_empty(),
        "{name}: these meant differences never came up: {unused:?}"
    );
}

/// Runs the steps of `trace` as they are. Fails if both sides refused every
/// one: that shows nothing.
fn replay(pair: &Pair, trace: &Trace) -> Vec<(&'static str, String)> {
    let report = pair.run_steps(trace.mode, &trace.steps);
    let details = settle(pair, trace, &report);
    assert!(
        !report.succeeded.is_empty(),
        "{}: no step succeeded, so nothing was compared: {:?}",
        trace.name,
        report.refused
    );
    details
}

/// Turns a report into what the manifest says of it, or fails.
fn settle(pair: &Pair, trace: &Trace, report: &Report) -> Vec<(&'static str, String)> {
    if let Some(step) = &report.could_not_act {
        panic!("{}: a step was skipped: {step}", trace.name);
    }
    if let Some(mismatch) = &report.mismatch {
        panic!("{}", investigate(pair, trace, report, mismatch).message);
    }
    assert!(!report.steps.is_empty(), "{}: no steps", trace.name);
    let idle = (report.refused.iter())
        .filter(|step| step.ends_with(side::OPEN_FAILED))
        .count();
    vec![
        ("steps", report.steps.len().to_string()),
        ("refused", report.refused.len().to_string()),
        ("without_a_file", idle.to_string()),
        ("fuse_threads", pair.fuse_threads.to_string()),
    ]
}

/// A mismatch, saved and shrunk.
struct Finding {
    message: String,
    /// The file with the shortest sequence found; `None` when the mismatch
    /// did not come back.
    shrunk: Option<PathBuf>,
}

fn investigate(pair: &Pair, trace: &Trace, report: &Report, mismatch: &Mismatch) -> Finding {
    // The steps after the mismatch did not run; a trace holds those that did.
    let full = Trace {
        steps: report.steps.clone(),
        ..trace.clone()
    };
    let saved = full.save("", &mismatch.to_string());
    let mut message = format!(
        "RED: {}: the binaries differ {mismatch}\n  trace: {}",
        trace.name,
        saved.display()
    );
    let again = |steps: &[String]| {
        let report = pair.run_steps(trace.mode, steps);
        let found = report.mismatch?;
        (report.could_not_act.is_none() && found.is_like(mismatch)).then_some(found)
    };
    if again(&full.steps).is_none() {
        message += "\n  The same steps did not differ like this again: one of the binaries, or \
                    this harness, is not deterministic.";
        return Finding {
            message,
            shrunk: None,
        };
    }
    let deadline = Instant::now() + SHRINK_TIME;
    let steps = shrink::shrink(full.steps, SHRINK_RUNS, deadline, |steps| {
        again(steps).is_some()
    });
    let least = again(&steps).map_or_else(|| "(not seen again)".to_owned(), |m| m.to_string());
    let shrunk = Trace {
        steps,
        ..trace.clone()
    };
    let path = shrunk.save(".min", &least);
    // cargo-offload passes the variable to the build VM only when named there.
    let named = std::env::var("CARGO_OFFLOAD_FORWARD_ENV")
        .map_or_else(|_| String::new(), |named| format!("{named},"));
    message += &format!(
        "\n  shrunk to {} steps: {least}\n    {}\n  trace: {}\n  replay: \
         CARGO_OFFLOAD_FORWARD_ENV={named}JJFSD_DIFF_REPLAY JJFSD_DIFF_REPLAY={} cargo test -p \
         jjfsd --test acceptance differential::replay_a_trace",
        shrunk.steps.len(),
        shrunk.steps.join("\n    "),
        path.display(),
        path.display()
    );
    Finding {
        message,
        shrunk: Some(path),
    }
}

#[test]
fn full_profile() {
    run_profile(&FULL);
}

/// Its name must not contain that of `full_profile`, which CI leaves out.
#[test]
fn generated_restarts() {
    run_profile(&AGREEING);
}

#[test]
fn read_only_profile() {
    run_profile(&READ_ONLY);
}

#[test]
fn workflows() {
    let mut applied = BTreeSet::new();
    for (name, text) in WORKFLOWS {
        let mut trace = Trace::parse(text).unwrap();
        assert_eq!(trace.name, name);
        for mode in [Mode::EveryStep, Mode::Sparse] {
            trace.mode = mode;
            run(
                &format!("{name}/{}", mode.name()),
                MEANT_IN_WORKFLOWS,
                |pair| {
                    let report = pair.run_steps(trace.mode, &trace.steps);
                    applied.extend(report.applied.iter().copied());
                    let details = settle(pair, &trace, &report);
                    // A step that fails alike on both sides shows nothing.
                    assert!(report.refused.is_empty(), "{name}: {:?}", report.refused);
                    details
                },
            );
        }
    }
    // Without FUSE nothing ran, and `run` has said so.
    if harness::prerequisites("differential/workflows", harness::MOUNT) {
        check_applied("workflows", MEANT_IN_WORKFLOWS, &applied);
    }
}

/// Sequences around restarts that generated ones have not found.
const RESTARTS: [(&str, &str); 2] = [
    (
        "full-dir-became-file",
        include_str!("traces/dir_became_file.trace"),
    ),
    ("full-set-aside", include_str!("traces/set_aside.trace")),
];

#[test]
fn recorded_restarts() {
    for (name, text) in RESTARTS {
        let mut trace = Trace::parse(text).unwrap();
        assert_eq!(trace.name, name);
        for mode in [Mode::EveryStep, Mode::Sparse] {
            trace.mode = mode;
            run(&format!("{name}/{}", mode.name()), FULL.meant, |pair| {
                let report = pair.run_steps(trace.mode, &trace.steps);
                let details = settle(pair, &trace, &report);
                assert!(report.refused.is_empty(), "{name}: {:?}", report.refused);
                details
            });
        }
    }
}

#[test]
fn stress_profile() {
    let rounds = number("JJFSD_DIFF_ROUNDS").unwrap_or(2);
    assert!(rounds > 0, "the stress profile has no rounds");
    for round in 1..=rounds {
        run(&format!("stress-{round}"), &[], |pair| {
            stress::compare(pair);
            vec![("fuse_threads", pair.fuse_threads.to_string())]
        });
    }
}

/// Replays the file `JJFSD_DIFF_REPLAY` names; without it, a recorded
/// workflow through a file, so that the way from a file is always tested.
#[test]
fn replay_a_trace() {
    // Before the file is read: it may be one of another run, and gone.
    if leaves_all_out(&pair(MEANT_IN_WORKFLOWS)) {
        return run("replay", MEANT_IN_WORKFLOWS, |_| {
            unreachable!("a sequence that is left out does not run")
        });
    }
    let path = std::env::var_os("JJFSD_DIFF_REPLAY").map_or_else(
        || Trace::parse(WORKFLOWS[0].1).unwrap().save(".example", ""),
        PathBuf::from,
    );
    let trace = Trace::load(&path).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    let profile = [&FULL, &READ_ONLY]
        .into_iter()
        .find(|profile| trace.name.starts_with(profile.name));
    let meant = profile.map_or(MEANT_IN_WORKFLOWS, |profile| profile.meant);
    run(&format!("replay/{}", trace.name), meant, |pair| {
        replay(pair, &trace)
    });
}

mod self_test {
    use std::os::unix::ffi::OsStringExt as _;
    use std::panic::AssertUnwindSafe;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;

    use super::side::Aspect;
    use super::*;

    /// A step that fails alike on both sides shows nothing, so a trace of such
    /// steps alone compares nothing.
    #[test]
    fn a_replay_in_which_no_step_succeeds_does_not_agree() {
        let Some(pair) = legacy_twice(None) else {
            return;
        };
        let trace = Trace {
            name: "refused".to_owned(),
            mode: Mode::Sparse,
            steps: vec!["read missing.txt".to_owned()],
        };
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| replay(&pair, &trace)));
        let error = result.expect_err("a replay of refused steps alone agreed");
        let said = crate::harness::panic_message(&*error);
        assert!(said.contains("no step succeeded"), "{said}");
    }

    /// A run of a jjfsd that only reads leaves the replay out before it looks
    /// at the file, which may be of another run and gone.
    #[test]
    fn a_replay_is_left_out_without_its_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let stand_in = dir.path().join("jjfsd-core-vfs");
        std::fs::write(
            &stand_in,
            "#!/bin/sh\necho 'dispatcher: core_vfs'\necho 'jj-lib: none'\n",
        )
        .unwrap();
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o700)).unwrap();
        let output = std::process::Command::new("timeout")
            .arg("60")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "differential::replay_a_trace", "--nocapture"])
            .env(crate::harness::IMPL_VAR, "core_vfs_read_only")
            .env(BIN_VAR, &stand_in)
            .env("JJFSD_DIFF_REPLAY", dir.path().join("gone.trace"))
            // It is no part of the run that the manifest tells of.
            .env_remove(manifest::MANIFEST_VAR)
            .env_remove(BASELINE_BIN)
            .env_remove("JJFSD_DIFF_BASELINE_IMPL")
            .env_remove(CANDIDATE_BIN)
            .env_remove(CANDIDATE_IMPL)
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.status.success(), "{said}");
        assert!(said.contains("LEFT OUT differential/replay"), "{said}");
    }

    /// Every sequence of a profile is listed in the manifest as left out, so
    /// that a run of a jjfsd that only reads can be read back from it. The
    /// profile runs in a child, which names a stand-in for that jjfsd: nothing
    /// asks more of it than its `--version`.
    #[test]
    fn a_profile_left_out_is_recorded_sequence_by_sequence() {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let stand_in = dir.path().join("jjfsd-core-vfs");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&stand_in)
            .unwrap()
            .write_all(b"#!/bin/sh\necho 'dispatcher: core_vfs'\necho 'jj-lib: none'\n")
            .unwrap();
        let manifest = dir.path().join("manifest");
        let mut child = std::process::Command::new("timeout");
        child
            .arg("60")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "differential::read_only_profile"])
            .env(crate::harness::IMPL_VAR, "core_vfs_read_only")
            .env(BIN_VAR, &stand_in)
            .env(manifest::MANIFEST_VAR, &manifest);
        for name in [
            BASELINE_BIN,
            "JJFSD_DIFF_BASELINE_IMPL",
            CANDIDATE_BIN,
            CANDIDATE_IMPL,
            "JJFSD_DIFF_SEEDS",
        ] {
            child.env_remove(name);
        }
        let output = child.output().unwrap();
        assert!(output.status.success(), "{output:?}");

        let recorded = std::fs::read_to_string(&manifest).unwrap();
        assert_eq!(
            recorded.lines().count(),
            2 * READ_ONLY.seeds.len(),
            "{recorded}"
        );
        for seed in READ_ONLY.seeds {
            for mode in ["every-step", "sparse"] {
                let name = format!("\"differential/read-only-{seed}/{mode}\"");
                assert!(
                    recorded.lines().any(|line| line.contains(&name)
                        && line.contains("\"outcome\":\"left out\"")
                        && line.contains("\"left_out\":")),
                    "{name}: {recorded}"
                );
            }
        }
    }

    /// A fault of the observing side alone: the executable bits of the
    /// candidate's files are not seen. Production code knows nothing of it.
    fn hide_executable_bits(facts: &mut side::Facts) {
        let kinds = facts.clone();
        for ((aspect, path), value) in facts.iter_mut() {
            let kind = kinds.get(&(Aspect::Kind, path.clone()));
            if *aspect == Aspect::Mode && kind.is_some_and(|kind| kind.contains("is_file: true")) {
                *value = value.replace("0755", "0644");
            }
        }
    }

    fn legacy_twice(tamper: Option<fn(&mut side::Facts)>) -> Option<Pair<'static>> {
        let legacy = Binary::for_self_tests();
        harness::prerequisites("differential self test", harness::MOUNT).then_some(Pair {
            baseline: legacy,
            candidate: legacy,
            fuse_threads: FUSE_THREADS,
            meant: &[],
            tamper,
        })
    }

    /// A run about a binary must have it on one side only.
    #[test]
    fn a_named_binary_is_the_candidate_and_never_compared_with_itself() {
        let set = |names: &'static [&str]| candidate_vars(|name| names.contains(&name));
        assert_eq!(set(&[]), (BIN_VAR, harness::IMPL_VAR));
        assert_eq!(set(&[BIN_VAR]), (BIN_VAR, harness::IMPL_VAR));
        assert_eq!(set(&[CANDIDATE_IMPL]), (BIN_VAR, CANDIDATE_IMPL));
        assert_eq!(
            set(&[BIN_VAR, CANDIDATE_BIN]),
            (CANDIDATE_BIN, CANDIDATE_IMPL)
        );

        let one = Binary::for_self_tests();
        let mut other = one.clone();
        assert_eq!(check_two(false, one, &other), Ok(()));
        let error = check_two(true, one, &other).unwrap_err();
        assert!(error.contains("are the same binary"), "{error}");
        other.sha256.push('0');
        assert_eq!(check_two(true, one, &other), Ok(()));
    }

    fn steps(steps: &[&str]) -> Vec<String> {
        steps.iter().map(|step| (*step).to_owned()).collect()
    }

    /// The fault is found at the step that makes it visible, the sequence
    /// shrinks to the two steps it takes, and the saved file replays: with
    /// the fault it differs again, without it the binaries agree.
    #[test]
    fn a_discrepancy_is_found_shrunk_saved_and_replayed() {
        let _watch = watch::for_self_test(STEP_LIMIT);
        let Some(faulty) = legacy_twice(Some(hide_executable_bits)) else {
            return;
        };
        let trace = Trace {
            name: "self-test".to_owned(),
            mode: Mode::EveryStep,
            steps: steps(&[
                "mkdir d0 0755",
                "write f0 100 1",
                "create f1 0644",
                "rename f0 d0/f0 plain",
                "link d0/f0 f2",
                "chmod f1 0755",
                "unlink f2",
                "write f3 10 2",
            ]),
        };
        let report = faulty.run_steps(trace.mode, &trace.steps);
        let mismatch = report.mismatch.as_ref().expect("the fault was not found");
        assert_eq!(mismatch.step, "chmod f1 0755", "{mismatch}");
        assert_eq!(report.steps.len(), 6, "the run went on after the mismatch");

        let finding = investigate(&faulty, &trace, &report, mismatch);
        harness::loud(&format!("SELF TEST {}", finding.message));
        let saved = Trace::load(&finding.shrunk.expect("it did not come back")).unwrap();
        assert_eq!(saved.steps, ["create f1 0644", "chmod f1 0755"]);

        let again = faulty.run_steps(saved.mode, &saved.steps).mismatch;
        assert!(again.is_some_and(|again| again.is_like(mismatch)));
        let sound = legacy_twice(None).unwrap();
        let report = sound.run_steps(saved.mode, &saved.steps);
        assert!(report.mismatch.is_none(), "{}", report.mismatch.unwrap());
    }

    #[test]
    fn a_step_that_cannot_act_fails() {
        let _watch = watch::for_self_test(STEP_LIMIT);
        let Some(pair) = legacy_twice(None) else {
            return;
        };
        let trace = Trace {
            name: "self-test-skip".to_owned(),
            mode: Mode::Sparse,
            steps: steps(&["read-at s0 0 10"]),
        };
        let failed = std::panic::catch_unwind(AssertUnwindSafe(|| replay(&pair, &trace)))
            .expect_err("a step that cannot act passed");
        let message = harness::panic_message(&*failed);
        assert!(
            message.contains("a step was skipped: read-at s0 0 10"),
            "{message}"
        );
    }

    /// A look reads every file, and a later look reads it again. Neither may
    /// move the access time of a file that nothing changed in between, or it
    /// would depend on whether the first read came within the clock tick of
    /// the write: a busy machine then made `workflows` differ from itself.
    /// Only `relatime` and `noatime` keep an access time; a state directory on
    /// a file system with `strictatime` shows every read.
    #[test]
    fn a_look_does_not_move_the_access_time_of_an_unchanged_file() {
        use std::collections::BTreeMap;

        use rustix::fs::StatVfsMountFlags;

        let _watch = watch::for_self_test(STEP_LIMIT);
        if !harness::prerequisites("differential self test", harness::MOUNT) {
            return;
        }
        let mut side = side::Side::start(Binary::for_self_tests(), FUSE_THREADS);
        let flags = rustix::fs::statvfs(side.state_dir()).unwrap().f_flag;
        if !flags.intersects(StatVfsMountFlags::RELATIME | StatVfsMountFlags::NOATIME) {
            harness::loud("SKIPPED: the state directory shows every read (strictatime)");
            return;
        }
        let mut marks = side::Marks::start();
        // Ignored files, which bytes files in the state directory serve: each
        // is written in a step of its own and looked at in every later one.
        // Each write is a chance for a look to read within its tick.
        let files: Vec<String> = (0..8).map(|n| format!("target/f{n}")).collect();
        let writes = files
            .iter()
            .enumerate()
            .map(|(n, file)| format!("write {file} 177 {n}"));
        let steps: Vec<String> = std::iter::once("mkdir target 0755".to_owned())
            .chain(writes)
            .chain(["observe".to_owned()])
            .collect();
        // By file, the times of each look from its write on.
        let mut shown: BTreeMap<&str, Vec<Option<String>>> = BTreeMap::new();
        for (index, step) in steps.iter().enumerate() {
            marks.next();
            let facts = side.step(step, true, &marks).unwrap();
            // File `n` is written by step `n + 1`.
            for file in files.iter().take(index) {
                let times = facts.get(&(Aspect::Times, file.clone())).cloned();
                shown.entry(file).or_default().push(times);
            }
        }
        drop(side);
        for (file, times) in &shown {
            assert!(
                times.iter().all(|one| one.is_some() && *one == times[0]),
                "the access time of {file} moved, or a look missed it: {times:?}"
            );
        }
        assert_eq!(shown.len(), files.len(), "{shown:?}");
    }

    #[test]
    #[should_panic(expected = "no steps")]
    fn a_trace_without_steps_fails() {
        Trace::parse("jjfsd differential trace 1\nname x\nmode sparse\nsteps\n").unwrap();
    }

    /// Has the name of the one test that a process of [`run_alone`] runs.
    const ALONE: &str = "JJFSD_DIFF_SELF_TEST_ALONE";

    /// Runs the test `name` again in a process of its own, so that the only
    /// jjfsd below it are its own, and fails if it does. Returns false in that
    /// process, which has to go on with the test itself.
    fn run_alone(name: &str) -> bool {
        if std::env::var(ALONE).is_ok_and(|alone| alone == name) {
            return false;
        }
        let output = Command::new("timeout")
            .args(["-k", "5", "240"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(ALONE, name)
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let passed = output.status.success() && said.contains("1 passed");
        assert!(passed, "{}: {said}", output.status);
        true
    }

    /// The jjfsd that this process started, the oldest first, each with its
    /// mount point.
    fn own_jjfsd() -> Vec<(u32, PathBuf)> {
        let me = std::process::id().to_string();
        let mut found = Vec::new();
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let stat = std::fs::read_to_string(entry.path().join("stat"));
            let arguments = std::fs::read(entry.path().join("cmdline"));
            // It may have ended meanwhile.
            let (Ok(stat), Ok(arguments)) = (stat, arguments) else {
                continue;
            };
            // After the name, which may have blanks: the state, the parent, and
            // as the 20th the time of the start.
            let fields: Vec<_> = match stat.rsplit_once(") ") {
                Some((_, fields)) => fields.split(' ').collect(),
                None => continue,
            };
            if fields[1] != me {
                continue;
            }
            let mut arguments = arguments.split(|byte| *byte == 0);
            if arguments.any(|argument| argument == b"--mount")
                && let Some(mount) = arguments.next()
            {
                let started: u64 = fields[19].parse().unwrap();
                let mount = std::ffi::OsString::from_vec(mount.to_vec());
                found.push((started, pid, PathBuf::from(mount)));
            }
        }
        found.sort();
        found.into_iter().map(|(_, pid, at)| (pid, at)).collect()
    }

    /// The volume monitor of a desktop looks into a mount as soon as it is
    /// there. The baseline is there first, so its directories get their times
    /// while the candidate still starts, which is no difference between them.
    #[test]
    fn a_look_into_the_first_mount_during_the_start_is_no_difference() {
        const NAME: &str = "differential::self_test::\
                            a_look_into_the_first_mount_during_the_start_is_no_difference";
        if run_alone(NAME) {
            return;
        }
        let _watch = watch::for_self_test(STEP_LIMIT);
        let Some(pair) = legacy_twice(None) else {
            return;
        };
        let over = Arc::new(AtomicBool::new(false));
        let looks = std::thread::spawn({
            let over = Arc::clone(&over);
            move || {
                while !over.load(Ordering::SeqCst) {
                    // Only the mount has a `src`, not the directory below it.
                    if let Some((_, baseline)) = own_jjfsd().first()
                        && std::fs::read_dir(baseline.join("src")).is_ok_and(|it| it.count() > 0)
                    {
                        return true;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                false
            }
        });
        let report = pair.run_steps(Mode::EveryStep, &[]);
        over.store(true, Ordering::SeqCst);
        assert!(looks.join().unwrap(), "nobody looked into the baseline");
        assert!(report.mismatch.is_none(), "{}", report.mismatch.unwrap());
    }

    /// A candidate that hangs ends the run at the step where it does, and does
    /// not hold up the tests until somebody stops them.
    #[test]
    fn a_frozen_candidate_ends_the_run_at_its_step() {
        const NAME: &str = "differential::self_test::a_frozen_candidate_ends_the_run_at_its_step";
        // The start of two mounts has to be faster.
        const LIMIT: Duration = Duration::from_secs(20);
        // Ends the test if nothing else does, and leaves no mount behind.
        const SAFETY: Duration = Duration::from_secs(90);
        if run_alone(NAME) {
            return;
        }
        let Some(pair) = legacy_twice(None) else {
            return;
        };
        let signal = |name: &str, process: u32| {
            let process = process.to_string();
            let sent = Command::new("kill").args([name, &process]).status();
            assert!(sent.unwrap().success());
        };
        let (finished, is_finished) = mpsc::channel::<()>();
        let mut steps = steps(&["stat a.txt"]).into_iter();
        let mut is_finished = Some(is_finished);
        let mut safety = None;
        let (result, expired) = watch::watched(LIMIT, || {
            pair.run(Mode::EveryStep, |_| {
                let step = steps.next()?;
                let [_, (candidate, _)] = own_jjfsd()[..] else {
                    panic!("there are not two jjfsd");
                };
                signal("-STOP", candidate);
                let is_finished = is_finished.take()?;
                safety = Some(std::thread::spawn(move || {
                    let late = is_finished.recv_timeout(SAFETY);
                    let late = late == Err(mpsc::RecvTimeoutError::Timeout);
                    if late {
                        signal("-KILL", candidate);
                    }
                    late
                }));
                Some(step)
            })
        });
        drop(finished);
        let late = safety.expect("the step came").join().unwrap();
        assert!(!late, "nothing ended the run");
        let mismatch = result.unwrap().mismatch.expect("no mismatch");
        assert_eq!(mismatch.step, "stat a.txt", "{mismatch}");
        let expired = expired.expect("the watchdog did not expire");
        // Both, once: nothing else ended the wait.
        assert!(expired.contains("killed [2] jjfsd"), "{expired}");
    }
}
