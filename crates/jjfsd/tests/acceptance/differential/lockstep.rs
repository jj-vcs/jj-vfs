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

//! Runs a sequence on two mounts, one step at a time on each, and stops at
//! the first step after which they differ.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use super::meant::Expected;
use super::meant::Meant;
use super::meant::Start;
use super::meant::is_unjudged_in_lost;
use super::meant::may_refuse_exchange;
use super::side::Aspect;
use super::side::CouldNotAct;
use super::side::Facts;
use super::side::Marks;
use super::side::Side;
use super::side::View;
use super::trace::Mode;
use crate::binary::Binary;
use crate::harness::panic_message;
use crate::watch;

pub struct Pair<'a> {
    pub baseline: &'a Binary,
    pub candidate: &'a Binary,
    pub fuse_threads: u16,
    /// The differences that are meant to be there.
    pub meant: &'static [Meant],
    /// For the self test only: changes what was seen of the candidate.
    pub tamper: Option<fn(&mut Facts)>,
}

/// The first difference of a run.
#[derive(Debug)]
pub struct Mismatch {
    /// Counted from 1; the start, and what follows the last step, have no
    /// step of their own.
    pub index: usize,
    pub step: String,
    differences: Vec<String>,
    kinds: BTreeSet<Kind>,
}

/// A kind of difference: its aspect, and for a result or a failure what each
/// side said, as [`gist`]. The other aspects have only the aspect, because
/// their values depend on the steps before.
type Kind = (Aspect, Option<[String; 2]>);

impl Mismatch {
    /// Whether both are the same failure, which a shorter sequence has to show:
    /// the same operation makes the same kinds of difference. Paths, times and
    /// numbers may be others, they change with the steps that are left out. A
    /// sequence that fails in another way too is not taken: it may have lost
    /// the failure that was looked for.
    pub fn is_like(&self, other: &Mismatch) -> bool {
        let verb = |mismatch: &Mismatch| mismatch.step.split(' ').next().map(str::to_owned);
        verb(self) == verb(other) && self.kinds == other.kinds
    }
}

/// What a result or a failure says without what other steps would change: a
/// success is `ok`, a number is `#` and a word with a `/` is `<path>`.
fn gist(value: &str) -> String {
    if value.starts_with("ok") {
        return "ok".to_owned();
    }
    let words = value.split_whitespace().map(|word| {
        if word.contains('/') {
            return "<path>".to_owned();
        }
        let mut out = String::new();
        for letter in word.chars() {
            let letter = if letter.is_ascii_digit() { '#' } else { letter };
            if letter != '#' || !out.ends_with('#') {
                out.push(letter);
            }
        }
        out
    });
    words.collect::<Vec<_>>().join(" ")
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const SHOWN: usize = 12;
        write!(f, "at step {} ({}):", self.index, self.step)?;
        for difference in self.differences.iter().take(SHOWN) {
            write!(f, "\n  {difference}")?;
        }
        match self.differences.len().saturating_sub(SHOWN) {
            0 => Ok(()),
            more => write!(f, "\n  and {more} more"),
        }
    }
}

/// What a run did.
#[derive(Debug, Default)]
pub struct Report {
    /// The steps that ran, up to and with the one that differed.
    pub steps: Vec<String>,
    /// The operations of which a step succeeded.
    pub succeeded: BTreeSet<String>,
    /// The steps with another result than success.
    pub refused: Vec<String>,
    pub mismatch: Option<Mismatch>,
    /// The step that had nothing to act on; the run ended there.
    pub could_not_act: Option<String>,
    /// The meant differences that the run came across.
    pub applied: BTreeSet<Meant>,
    /// For each restart, in their order, the paths whose content it has put in
    /// `lost-*` of the candidate, and any file there that belongs to none, see
    /// [`Side::set_aside`]. Found only if [`Meant::EditsKept`] or
    /// [`Meant::ChangesKept`] is one of the pair's. What is there and did not
    /// have to be set aside is a difference.
    pub set_aside: Vec<BTreeSet<String>>,
}

impl Pair<'_> {
    pub fn run_steps(&self, mode: Mode, steps: &[String]) -> Report {
        let mut steps = steps.iter();
        self.run(mode, |_| steps.next().cloned())
    }

    /// Runs the steps `next` gives, until it gives none. It sees what the
    /// baseline showed last (in [`Mode::Sparse`], at the start).
    pub fn run(&self, mode: Mode, mut next: impl FnMut(&View) -> Option<String>) -> Report {
        let mut marks = Marks::start();
        // The start is a step for both sides together, from before the first
        // mount is there: anything may look into a mount as soon as it is, such
        // as the volume monitor of a desktop, and the baseline is there first.
        marks.next();
        let mut report = Report::default();
        let mut sides = Vec::new();
        for binary in [self.baseline, self.candidate] {
            match caught(|| Ok(Side::start(binary, self.fuse_threads))) {
                Ok(side) => sides.push(side),
                Err(error) => {
                    // Not compared: a side that does not start is a failure
                    // whatever the other does.
                    let role = ["baseline", "candidate"][sides.len()];
                    let said = format!("the {role} failed: {error}");
                    let kind = (Aspect::Failure, Some([gist(&said), String::new()]));
                    report.mismatch = Some(Mismatch {
                        index: 0,
                        step: "start".to_owned(),
                        differences: vec![said],
                        kinds: BTreeSet::from([kind]),
                    });
                    sides.into_iter().for_each(discard);
                    return report;
                }
            }
        }
        // What follows the last step is part of every run: everything the
        // mounts show, then how each jjfsd stops.
        let mut last = ["observe", "stop"].into_iter();
        let mut upcoming = Some(("start".to_owned(), false));
        let mut expected = Expected::new(self.meant, mode);
        // As `Marks` counts them: the start has no number.
        let mut number = 0;
        // Steps that no sequence names: they bring both sides together again.
        let mut added = VecDeque::new();
        while let Some((step, given)) = upcoming {
            let is_added = !given && matches!(&*step, "edit-again" | "commit");
            if !is_added && step != "start" {
                marks.next();
                number += 1;
            }
            watch::progress();
            if given {
                report.steps.push(step.clone());
            }
            let look = mode == Mode::EveryStep || !(given || is_added);
            // Only the baseline is asked. In a sparse run nothing looks at the
            // edits of the candidate before they are left behind.
            let left = (step == "restart" && expected.has(Meant::EditsKept))
                .then(|| caught(|| sides[0].edits()));
            let left_any = (step == "restart" && expected.has(Meant::ChangesKept)).then(|| {
                // A snapshot gives what was renamed to an ignored name a
                // record, without which the restart undoes the rename, and it
                // judges new directories by the rules of now. So both take it
                // then.
                if mode == Mode::Sparse && expected.needs_a_snapshot() {
                    caught(|| sides[1].edits())?;
                }
                caught(|| sides[0].edits_and_tree())
            });
            let committed = sides[0].committed().clone();
            let looks_at_lost = step == "restart"
                && (expected.has(Meant::EditsKept) || expected.has(Meant::ChangesKept));
            // Ignored files that have to go to `lost-*`, although no snapshot
            // reports them.
            let changes = left.iter().flatten();
            let changes = changes.chain(left_any.iter().flatten().map(|(changes, _)| changes));
            let changes: BTreeMap<_, _> = (changes.flatten())
                .map(|(path, change)| (path.clone(), change.clone()))
                .collect();
            let unreported = looks_at_lost.then(|| {
                let mut below = caught(|| sides[0].below_replaced_names(&changes))?;
                below.retain(|path, _| is_unjudged_in_lost(&committed, path));
                Ok::<_, CouldNotAct>(below)
            });
            // Nothing else may be new in `lost-*` of the candidate.
            let mut may_be_aside = BTreeSet::new();
            let mut seen = Vec::new();
            if let Some(refused) = expected
                .has(Meant::ExchangeRefused)
                .then(|| exchange_refused(&mut sides, &step, look, &marks))
                .flatten()
            {
                expected.applies(Meant::ExchangeRefused);
                seen = refused;
            } else {
                for side in &mut sides {
                    seen.push(caught(|| side.step(&step, look, &marks)));
                }
            }
            if let Some(Err(CouldNotAct::EmptySlot)) = seen
                .iter()
                .find(|one| matches!(one, Err(CouldNotAct::EmptySlot)))
            {
                report.could_not_act = Some(step);
                break;
            }
            let mut seen = seen.into_iter().map(|one| {
                one.unwrap_or_else(|error| {
                    Facts::from([((Aspect::Failure, String::new()), error.to_string())])
                })
            });
            let (Some(mut baseline), Some(mut candidate)) = (seen.next(), seen.next()) else {
                unreachable!("there are two sides")
            };
            if let Some(tamper) = self.tamper {
                tamper(&mut candidate);
            }
            if let Some(left) = left {
                match (left, caught(|| sides[1].edits())) {
                    (Ok(left), Ok(served)) => {
                        expected.restarted_with(&left, &served, &mut baseline, &candidate);
                        if !left.is_empty() {
                            for side in &mut sides {
                                side.edits_to_make_again.clone_from(&left);
                            }
                            added.extend(["edit-again", "commit"]);
                        }
                    }
                    (Err(error), _) | (_, Err(error)) => {
                        let key = (Aspect::Failure, "edits".to_owned());
                        baseline.insert(key, error.to_string());
                    }
                }
            }
            if let Some(left) = left_any {
                let outcome = left.and_then(|(left, then)| {
                    let start = Start::after(&left, &committed, &then);
                    // What both serve is no difference: a rule file that is
                    // back can make a change of what was ignored.
                    let theirs = caught(|| sides[0].edits())?;
                    let mut served = caught(|| sides[1].edits())?;
                    served.retain(|path, change| {
                        start.served.contains_key(path) || theirs.get(path) != Some(change)
                    });
                    let mut ignored = start.served.clone();
                    ignored.retain(|path, change| {
                        start.may_be_ignored.contains(path)
                            && !served.contains_key(path)
                            && sides[1].shows(path, change)
                    });
                    let mut aside = start.set_aside.clone();
                    let undone = start.undone(start.set_aside.keys());
                    aside.retain(|path, _| !undone.contains(path));
                    let lost = caught(|| Ok(sides[1].lost(&aside)))?;
                    may_be_aside.extend(start.set_aside.keys().cloned());
                    Ok((left, start, served, ignored, lost))
                });
                match outcome {
                    Ok((left, start, mut served, ignored, lost)) => {
                        let shown = &mut baseline;
                        expected.restarted(
                            &left,
                            &start,
                            [&served, &ignored],
                            &lost,
                            shown,
                            &candidate,
                        );
                        served.extend(ignored);
                        if !served.is_empty() {
                            for side in &mut sides {
                                side.edits_to_make_again.clone_from(&served);
                            }
                            added.extend(["edit-again", "commit"]);
                        }
                    }
                    Err(error) => {
                        let key = (Aspect::Failure, "edits".to_owned());
                        baseline.insert(key, error.to_string());
                    }
                }
            }
            if let Some(unreported) = unreported {
                let found = unreported.and_then(|unreported| {
                    let mut missing = caught(|| Ok(sides[1].lost(&unreported)))?;
                    missing.retain(|path| !sides[1].shows(path, &unreported[path]));
                    may_be_aside.extend(unreported.into_keys());
                    Ok((caught(|| Ok(sides[1].set_aside()))?, missing))
                });
                match found {
                    Ok((found, missing)) => {
                        if !missing.is_empty() {
                            let why = format!("ignored, and in no lost-*: {missing:?}");
                            baseline.insert((Aspect::Failure, "ignored".to_owned()), why);
                        }
                        // What else is missing there is in `lost` above.
                        let strays: Vec<_> = found.difference(&may_be_aside).collect();
                        if !strays.is_empty() {
                            let why = format!("new in lost-* without a reason: {strays:?}");
                            baseline.insert((Aspect::Failure, "strays".to_owned()), why);
                        }
                        report.set_aside.push(found);
                    }
                    Err(error) => {
                        let key = (Aspect::Failure, "lost-*".to_owned());
                        baseline.insert(key, error.to_string());
                    }
                }
            }
            if step.starts_with("checkout ") {
                expected.checked_out(number, [&committed, sides[0].committed()]);
            }
            expected.serves(sides[0].committed());
            expected.after(&step, number, &mut baseline, &candidate);
            let (differences, kinds) = differences(&baseline, &candidate);
            if !differences.is_empty() {
                report.mismatch = Some(Mismatch {
                    index: report.steps.len(),
                    step,
                    differences,
                    kinds,
                });
                break;
            }
            let result = baseline.get(&(Aspect::Result, String::new()));
            // Shown when the test fails, or with `--nocapture`.
            eprintln!("{step}: {}", result.map_or("failed", String::as_str));
            if given && result.is_some_and(|result| result.starts_with("ok")) {
                let verb = step.split(' ').next().unwrap_or_default();
                report.succeeded.insert(verb.to_owned());
            } else if given {
                report
                    .refused
                    .push(format!("{step}: {}", result.map_or("", String::as_str)));
            }
            if let Some(step) = added.pop_front() {
                upcoming = Some((step.to_owned(), false));
                continue;
            }
            upcoming = next(&sides[0].view())
                .map(|step| (step, true))
                .or_else(|| last.next().map(|step| (step.to_owned(), false)));
        }
        sides.into_iter().for_each(discard);
        report.applied.clone_from(expected.applied());
        report
    }
}

/// Tries `step` on the candidate first, if it is an exchange that it may
/// refuse, see [`Meant::ExchangeRefused`]. If it does, the baseline leaves it
/// out, and this returns what both show. Else nobody has made the step.
fn exchange_refused(
    sides: &mut [Side],
    step: &str,
    look: bool,
    marks: &Marks,
) -> Option<Vec<Result<Facts, CouldNotAct>>> {
    let words: Vec<&str> = step.split(' ').collect();
    let ["rename", from, to, "exchange"] = words[..] else {
        return None;
    };
    let [baseline, candidate] = sides else {
        unreachable!("there are two sides")
    };
    // Both are asked, as a look can move the time of the last access.
    let theirs = caught(|| baseline.there([from, to]));
    let ours = caught(|| candidate.there([from, to]));
    let (snapshot, then, there) = match probed(theirs, ours) {
        Ok(found) => found?,
        Err(failed) => return Some(failed),
    };
    let committed = baseline.committed();
    if !may_refuse_exchange([from, to], &snapshot.changes, committed, &then, &there) {
        return None;
    }
    let ours = caught(|| candidate.step(step, look, marks));
    let result = (Aspect::Result, String::new());
    let refused = std::io::Error::from_raw_os_error(18).to_string();
    let is_refused = ours
        .as_ref()
        .is_ok_and(|facts| facts.get(&result) == Some(&refused));
    let step = if is_refused { "observe" } else { step };
    let theirs = caught(|| baseline.step(step, look, marks)).map(|mut facts| {
        if is_refused {
            facts.insert(result, refused);
        }
        facts
    });
    Some(vec![theirs, ours])
}

/// What the two sides found at the paths of an exchange, as the baseline has
/// it. `None` if there is nothing at one of them: then the step is refused
/// alike. An error of a side fails the run.
fn probed<T>(
    theirs: Result<Option<T>, CouldNotAct>,
    ours: Result<Option<T>, CouldNotAct>,
) -> Result<Option<T>, Vec<Result<Facts, CouldNotAct>>> {
    match (theirs, ours) {
        (Ok(theirs), Ok(ours)) => Ok(theirs.filter(|_| ours.is_some())),
        (theirs, ours) => Err([theirs, ours].map(|side| side.map(|_| Facts::new())).into()),
    }
}

/// Runs `body`; a panic in it, which is how the subject reports a jjfsd that
/// misbehaves, becomes an error.
fn caught<T>(body: impl FnOnce() -> Result<T, CouldNotAct>) -> Result<T, CouldNotAct> {
    catch_unwind(AssertUnwindSafe(body))
        .unwrap_or_else(|payload| Err(CouldNotAct::Failed(panic_message(&*payload))))
}

/// Ends a side that a run is done with. After a whole run it has stopped, and
/// that was compared; after a mismatch how it stops says nothing more.
fn discard(side: Side) {
    let _ = catch_unwind(AssertUnwindSafe(|| drop(side)));
}

/// Where the two differ. A failure of a side is a difference even if the
/// other fails too: nothing a sequence does may make jjfsd fail.
fn differences(baseline: &Facts, candidate: &Facts) -> (Vec<String>, BTreeSet<Kind>) {
    let mut lines = Vec::new();
    let mut kinds = BTreeSet::new();
    let keys: BTreeSet<_> = baseline.keys().chain(candidate.keys()).collect();
    for key in keys {
        let (left, right) = (baseline.get(key), candidate.get(key));
        if left != right || key.0 == Aspect::Failure {
            let show = |value: Option<&String>| value.map_or("nothing", |value| value).to_owned();
            lines.push(format!(
                "{:?} {}: baseline {}, candidate {}",
                key.0,
                key.1,
                show(left),
                show(right)
            ));
            let said = matches!(key.0, Aspect::Failure | Aspect::Result)
                .then(|| [left, right].map(|value| gist(&show(value))));
            kinds.insert((key.0, said));
        }
    }
    (lines, kinds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_of_an_exchange_that_fails_is_a_failure() {
        let failed = || Err(CouldNotAct::Failed("snapshot: refused".to_owned()));
        for (theirs, ours) in [
            (failed(), Ok(Some(()))),
            (Ok(Some(())), failed()),
            (Ok(None), failed()),
            (failed(), failed()),
        ] {
            let Err(sides) = probed(theirs, ours) else {
                panic!("the error is gone")
            };
            assert!(sides.iter().any(Result::is_err));
        }
        for (theirs, ours) in [(None, Some(())), (Some(()), None), (None, None)] {
            assert!(matches!(probed(Ok(theirs), Ok(ours)), Ok(None)));
        }
        assert!(matches!(probed(Ok(Some(())), Ok(Some(()))), Ok(Some(()))));
    }

    fn facts(entries: &[(Aspect, &str)]) -> Facts {
        entries
            .iter()
            .map(|(aspect, value)| ((*aspect, "a".to_owned()), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn a_fact_that_only_one_side_has_differs() {
        let one = facts(&[(Aspect::Mode, "0644"), (Aspect::Size, "3")]);
        let other = facts(&[(Aspect::Mode, "0644")]);
        assert!(differences(&one, &one).0.is_empty());
        for (left, right) in [(&one, &other), (&other, &one)] {
            let (lines, kinds) = differences(left, right);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert_eq!(kinds, BTreeSet::from([(Aspect::Size, None)]));
        }
    }

    fn mismatch(step: &str, baseline: &[(Aspect, &str)], candidate: &[(Aspect, &str)]) -> Mismatch {
        let (differences, kinds) = differences(&facts(baseline), &facts(candidate));
        Mismatch {
            index: 1,
            step: step.to_owned(),
            differences,
            kinds,
        }
    }

    /// The shrinker goes on only with the failure it was given: a shared
    /// aspect is not enough.
    #[test]
    fn another_failure_in_the_same_aspect_is_not_the_same_one() {
        use Aspect::*;
        let original = mismatch(
            "rename a b plain",
            &[(Result, "ok "), (Times, "modified during step 7")],
            &[
                (Result, "No such file or directory (os error 2)"),
                (Times, "modified during step 3"),
            ],
        );
        let shorter = mismatch(
            "rename d/c b plain",
            &[(Result, "ok "), (Times, "modified during step 2")],
            &[
                (Result, "No such file or directory (os error 2)"),
                (Times, "modified during step 1"),
            ],
        );
        assert!(shorter.is_like(&original));
        let enoent = "No such file or directory (os error 2)";
        let others = [
            // Another errno.
            mismatch(
                "rename a b plain",
                &[(Result, "ok "), (Times, "1")],
                &[(Result, "Is a directory (os error 21)"), (Times, "2")],
            ),
            // The other side.
            mismatch(
                "rename a b plain",
                &[(Result, enoent), (Times, "1")],
                &[(Result, "ok "), (Times, "2")],
            ),
            // Only the times.
            mismatch("rename a b plain", &[(Times, "1")], &[(Times, "2")]),
            // One more difference.
            mismatch(
                "rename a b plain",
                &[(Result, "ok "), (Times, "1"), (Mode, "0644")],
                &[(Result, enoent), (Times, "2"), (Mode, "0755")],
            ),
            // Another operation.
            mismatch(
                "link a b",
                &[(Result, "ok "), (Times, "1")],
                &[(Result, enoent), (Times, "2")],
            ),
        ];
        for other in others {
            assert!(!other.is_like(&original), "{other}");
        }
    }

    #[test]
    fn a_failure_is_told_by_its_text_without_paths_and_numbers() {
        assert_eq!(
            gist("RED: no answer to /tmp/x1/mnt within 60s (os error 107)"),
            "RED: no answer to <path> within #s (os error #)"
        );
    }

    #[test]
    fn a_failure_of_both_sides_is_no_agreement() {
        let failed = facts(&[(Aspect::Failure, "died")]);
        assert_eq!(differences(&failed, &failed).0.len(), 1);
    }
}
