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

//! The meant differences of times, modes and link counts in a sequence that
//! changes files, on top of [`super::meant`].
//!
//! * **A difference needs a cause:** the step after which the two first show
//!   other values has to be one that a row of `docs/jjfsd-differences.md`
//!   names, for a path of the kind that it names, and the candidate has to show
//!   what the row says, as a rule the very time from before.
//! * **It stands only as it is.** If one of the two shows another value later,
//!   that needs a cause again. A renamed path takes it along.
//! * **Only where a look follows each step.** In a sparse run nobody has seen
//!   the values from before.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::meant::Meant;
use super::meant::NEVER;
use super::meant::Times;
use super::meant::after_rename;
use super::meant::is_at_or_below;
use super::meant::result_with_times;
use super::meant::step_of;
use super::meant::times_of;
use super::meant::times_text;
use super::side::Aspect;
use super::side::Facts;
use crate::fixture::Entry;
use crate::fixture::Tree;

/// Of the three times, by place in [`Times`].
const MODIFIED: usize = 0;
const CHANGED: usize = 1;
const ACCESSED: usize = 2;
/// The permission bits, next to the times.
const MODE: usize = 3;
/// The name of the inode, also of `.` and `..`.
const IDENTITY: usize = 4;
const ALL: [usize; 5] = [MODIFIED, CHANGED, ACCESSED, MODE, IDENTITY];

/// A file whose content no program has written, renamed to an ignored name.
#[derive(Clone, Debug)]
struct Unwritten {
    step: usize,
    /// What the candidate showed before the rename, or after the last step that
    /// changed the file's attributes.
    kept: Times,
}

/// One step, and what is known of the time before it.
pub struct Step<'a> {
    pub words: &'a [&'a str],
    pub number: usize,
    pub is_ok: bool,
    /// What the two showed at the last look.
    pub before: &'a [Facts; 2],
    /// What they show now.
    pub seen: &'a [Facts; 2],
    /// The tree that jj-daemon serves now.
    pub committed: &'a Tree,
}

#[derive(Clone, Default)]
pub struct Standing {
    pairs: BTreeMap<(String, usize), [String; 2]>,
    unwritten: BTreeMap<String, Unwritten>,
    /// By slot, the path of its file. `None` once a checkout has removed it.
    slots: BTreeMap<String, Option<String>>,
    /// The tree that was served when jjfsd started last.
    started_with: Option<Tree>,
}

fn key(aspect: Aspect, path: &str) -> (Aspect, String) {
    (aspect, path.to_owned())
}

fn is_kind(facts: &Facts, path: &str, kind: &str) -> bool {
    let wanted = format!("{kind}: true");
    facts
        .get(&key(Aspect::Kind, path))
        .is_some_and(|it| it.contains(&wanted))
}

fn shown(facts: &Facts, path: &str) -> Option<Times> {
    times_of(facts.get(&key(Aspect::Times, path))?)
}

fn value(facts: &Facts, path: &str, index: usize) -> Option<String> {
    match index {
        MODE => return facts.get(&key(Aspect::Mode, path)).cloned(),
        IDENTITY => return facts.get(&key(Aspect::Identity, path)).cloned(),
        _ => {}
    }
    shown(facts, path).map(|times| times[index].clone())
}

fn set(facts: &mut Facts, path: &str, index: usize, value: &str) {
    match index {
        MODE => {
            facts.insert(key(Aspect::Mode, path), value.to_owned());
        }
        IDENTITY => {
            facts.insert(key(Aspect::Identity, path), value.to_owned());
        }
        _ => {
            if let Some(mut times) = shown(facts, path) {
                times[index] = value.to_owned();
                facts.insert(key(Aspect::Times, path), times_text(&times));
            }
        }
    }
}

fn is_reported(facts: &Facts, path: &str) -> bool {
    facts.contains_key(&key(Aspect::SnapshotTree, path))
}

fn is_dir_of(tree: &Tree, path: &str) -> bool {
    path.is_empty()
        || (tree.entries().keys()).any(|name| name != path && is_at_or_below(name, path))
}

/// Where a step on `path` acts, by the symlinks that `facts` show.
fn resolved(facts: &Facts, path: &str) -> String {
    let mut path = path.to_owned();
    for _ in 0..8 {
        let ends = path.match_indices('/').map(|(end, _)| end);
        let link = ends
            .chain([path.len()])
            .find(|end| is_kind(facts, &path[..*end], "is_symlink"));
        let Some(end) = link else { break };
        let Some(target) = facts.get(&key(Aspect::Content, &path[..end])) else {
            break;
        };
        let dir = path[..end].rsplit_once('/').map_or("", |(dir, _)| dir);
        let slash = if dir.is_empty() { "" } else { "/" };
        path = format!("{dir}{slash}{target}{}", &path[end..]);
    }
    path
}

impl Standing {
    /// Whether the last step changed the file at `path` itself.
    fn acts_on(&self, step: &Step, path: &str) -> bool {
        let named = match *step.words {
            [
                "write" | "append" | "truncate" | "chmod" | "utimes" | "create",
                path,
                ..,
            ] => Some(path.to_owned()),
            ["write-at" | "resize", slot, ..] => self.slots.get(slot).cloned().flatten(),
            _ => None,
        };
        let Some(named) = named.filter(|_| step.is_ok) else {
            return false;
        };
        let named = resolved(&step.before[1], &named);
        let identity = |path: &str| step.seen[1].get(&key(Aspect::Identity, path));
        named == path || (identity(&named).is_some() && identity(&named) == identity(path))
    }

    /// Takes in what the step `step` did to names. To be called before
    /// [`Self::settle`].
    fn follow(&mut self, step: &Step) {
        match *step.words {
            ["start" | "restart"] => {
                self.slots.clear();
            }
            ["rename", from, to, how] if step.is_ok => {
                let moved = |path: &str| after_rename(path, from, to, how);
                let is_gone = |path: &str| {
                    how != "exchange" && is_at_or_below(path, to) && !is_at_or_below(path, from)
                };
                self.pairs = std::mem::take(&mut self.pairs)
                    .into_iter()
                    .filter(|((path, _), _)| !is_gone(path))
                    .map(|((path, index), pair)| ((moved(&path), index), pair))
                    .collect();
                self.unwritten = std::mem::take(&mut self.unwritten)
                    .into_iter()
                    .filter(|(path, _)| !is_gone(path))
                    .map(|(path, file)| (moved(&path), file))
                    .collect();
                for path in self.slots.values_mut().flatten() {
                    *path = moved(path);
                }
                self.note_unwritten(step, from, to);
                if how == "exchange" {
                    self.note_unwritten(step, to, from);
                }
            }
            ["link", from, to] if step.is_ok => {
                for index in ALL {
                    if let Some(pair) = self.pairs.get(&(from.to_owned(), index)).cloned() {
                        self.pairs.insert((to.to_owned(), index), pair);
                    }
                }
                if let Some(file) = self.unwritten.get(from).cloned() {
                    self.unwritten.insert(to.to_owned(), file);
                }
            }
            ["open", slot, path, _] if step.is_ok => {
                let path = resolved(&step.before[1], path);
                self.slots.insert(slot.to_owned(), Some(path));
            }
            _ => {}
        }
    }

    /// The files that the rename from `from` to `to` took to an ignored name,
    /// and that no program has written.
    fn note_unwritten(&mut self, step: &Step, from: &str, to: &str) {
        let [_, before] = step.before;
        let now = &step.seen[1];
        let files = before
            .keys()
            .filter(|(aspect, path)| *aspect == Aspect::Times && is_at_or_below(path, from));
        for (_, path) in files {
            let place = format!("{to}{}", &path[from.len()..]);
            if !is_kind(before, path, "is_file")
                || !is_reported(before, path)
                || is_reported(now, &place)
                || self.unwritten.contains_key(&place)
            {
                continue;
            }
            // As committed, there or elsewhere, or with another mode only.
            let content = before.get(&key(Aspect::Content, path));
            let is_committed = step.committed.entries().values().any(|entry| {
                matches!(entry, Entry::File { bytes, .. }
                    if Some(&super::side::digest(bytes)) == content)
            });
            let is_empty = before
                .get(&key(Aspect::Size, path))
                .is_some_and(|size| size == "0");
            if let Some(kept) = shown(before, path).filter(|_| is_committed || is_empty) {
                let step = step.number;
                self.unwritten.insert(place, Unwritten { step, kept });
            }
        }
    }

    /// The row that lets the two show the values `theirs` and `ours` at `path`,
    /// which they did not show at the last look.
    fn cause(
        &self,
        step: &Step,
        path: &str,
        index: usize,
        [theirs, ours]: [&str; 2],
    ) -> Option<Meant> {
        let [_, before] = step.before;
        let [_, now] = step.seen;
        let was = value(before, path, index);
        let is_kept = was.as_deref() == Some(ours);
        let is_now = |time: &str| step_of(time) == Some(step.number);
        let is_dir = is_kind(now, path, "is_dir");
        let is_committed = step.committed.entries().contains_key(path);
        if index == IDENTITY {
            // Of `.` and `..`, the directory.
            let of = match path.rsplit_once('/') {
                Some((dir, ".")) => dir,
                Some((dir, "..")) => dir.rsplit_once('/').map_or("", |(dir, _)| dir),
                _ => path,
            };
            let is_new = ours == format!("first seen at {of:?} after {:?}", step.words.join(" "));
            let is_open = self
                .slots
                .values()
                .flatten()
                .any(|open| is_at_or_below(open, of));
            let is_clean = !before.keys().any(|(aspect, name)| {
                *aspect == Aspect::SnapshotChange && is_at_or_below(name, of)
            }) && (is_committed || is_dir_of(step.committed, of));
            return (is_new && !is_open && is_clean).then_some(Meant::NumbersOfForgotten);
        }
        if *step.words == ["restart"] {
            if path.is_empty() {
                let is_first_look = index < ACCESSED && theirs == NEVER && is_now(ours);
                return (is_first_look && self.root_may_be_new(step))
                    .then_some(Meant::RootTimeOfFirstLook);
            }
            if is_dir && !is_dir_of(step.committed, path) {
                let lost_a_directory = before.keys().any(|(aspect, name)| {
                    *aspect == Aspect::Kind
                        && name.rsplit_once('/').is_some_and(|(dir, _)| dir == path)
                        && is_kind(before, name, "is_dir")
                        && !now.contains_key(&key(Aspect::Kind, name))
                });
                let is_meant = is_kept
                    || (index < MODE
                        && lost_a_directory
                        && is_now(ours)
                        && !is_ignored_dir(before, path));
                return is_meant.then_some(Meant::NewDirectoriesKept);
            }
            if is_dir && is_kept && index < ACCESSED {
                let holds_a_link = now.iter().any(|((aspect, name), links)| {
                    *aspect == Aspect::LinkCount
                        && links != "1"
                        && name.rsplit_once('/').is_some_and(|(dir, _)| dir == path)
                        && is_kind(now, name, "is_file")
                });
                return holds_a_link.then_some(Meant::TimesOfLinkDirectories);
            }
        }
        if index < MODE
            && let Some(file) = self.unwritten.get(path)
        {
            // What a step does to the file itself shows on both.
            let is_moved = index < ACCESSED && self.acts_on(step, path);
            let is_later = step_of(theirs).is_some_and(|theirs| theirs >= file.step);
            // The first snapshot after the rename comes with the same step.
            let is_copy = index == CHANGED
                && self.is_after_a_restart(step)
                && step_of(ours).is_some_and(|ours| ours >= file.step);
            if !is_moved && is_later && (*ours == file.kept[index] || is_copy) {
                return Some(Meant::TimesOfUnwritten);
            }
        }
        let was_link = before
            .get(&key(Aspect::LinkCount, path))
            .is_some_and(|links| links != "1");
        if [CHANGED, ACCESSED].contains(&index)
            && !step.is_ok
            && step.words.contains(&path)
            && !is_committed
            && is_reported(before, path)
            && is_reported(now, path)
        {
            // Not one from before what the other shows.
            let is_later = step_of(ours) > step_of(theirs);
            return is_later.then_some(Meant::TimesAfterRefusal);
        }
        if [MODIFIED, ACCESSED].contains(&index)
            && was_link
            && !is_reported(before, path)
            && is_reported(now, path)
        {
            return (is_kept && is_now(theirs)).then_some(Meant::TimesOfSplitLinks);
        }
        None
    }

    fn is_after_a_restart(&self, step: &Step) -> bool {
        *step.words == ["restart"]
    }

    /// Whether another tree was committed since the last start, or a name in
    /// the root is in no commit, or is something else there.
    fn root_may_be_new(&self, step: &Step) -> bool {
        let is_other = self.started_with.as_ref() != Some(step.committed);
        // By name, whether it is a symlink: a rename can put a file in the
        // place of one.
        let there: BTreeMap<&str, bool> = step.before[0]
            .iter()
            .filter(|((aspect, path), _)| {
                *aspect == Aspect::Kind && !path.is_empty() && !path.contains('/')
            })
            .map(|((_, path), kind)| (path.as_str(), kind.contains("is_symlink: true")))
            .collect();
        let committed: BTreeMap<&str, bool> = (step.committed.entries().iter())
            .map(|(path, entry)| {
                let name = path.split('/').next().unwrap_or_default();
                let is_symlink = name == path && matches!(entry, Entry::Symlink { .. });
                (name, is_symlink)
            })
            .collect();
        is_other || there != committed
    }

    /// Changes `baseline`, what the step showed of it, to what the candidate
    /// has to show. `baseline` may have been changed already. Returns the
    /// differences that came up.
    pub fn after(&mut self, step: &Step, has: &[Meant], baseline: &mut Facts) -> BTreeSet<Meant> {
        let mut applied = BTreeSet::new();
        let [theirs, ours] = step.seen;
        self.result(step, baseline);
        self.follow(step);
        let paths: BTreeSet<String> = theirs
            .keys()
            .filter(|(aspect, path)| {
                *aspect == Aspect::Identity && ours.contains_key(&key(*aspect, path))
            })
            .map(|(_, path)| path.clone())
            .collect();
        let mut standing = BTreeMap::new();
        for path in &paths {
            for index in ALL {
                let (Some(raw), Some(mine)) =
                    (value(theirs, path, index), value(ours, path, index))
                else {
                    continue;
                };
                if raw == mine {
                    // Whatever a rule has expected: the two agree.
                    set(baseline, path, index, &mine);
                    continue;
                }
                let at = (path.clone(), index);
                let pair = [raw, mine];
                // Or a rule of `Expected` has said so.
                let is_standing = self.pairs.get(&at) == Some(&pair)
                    || value(baseline, path, index).as_ref() == Some(&pair[1]);
                if !is_standing {
                    let [raw, mine] = pair.each_ref().map(String::as_str);
                    match self.cause(step, path, index, [raw, mine]) {
                        Some(meant) if has.contains(&meant) => applied.insert(meant),
                        _ => continue,
                    };
                }
                set(baseline, path, index, &pair[1]);
                standing.insert(at, pair);
            }
        }
        self.pairs = standing;
        let changed: Vec<String> = (self.unwritten.keys())
            .filter(|path| self.acts_on(step, path))
            .cloned()
            .collect();
        let is_written = matches!(
            step.words[0],
            "write" | "append" | "truncate" | "write-at" | "resize" | "create"
        );
        for path in changed {
            match shown(ours, &path) {
                Some(kept) if !is_written => {
                    self.unwritten
                        .entry(path)
                        .and_modify(|file| file.kept = kept);
                }
                _ => {
                    self.unwritten.remove(&path);
                }
            }
        }
        self.unwritten.retain(|path, _| paths.contains(path));
        if matches!(step.words[0], "start" | "restart") {
            self.started_with = Some(step.committed.clone());
        }
        applied
    }

    /// The result of a `stat` has the times and the mode of the last look.
    fn result(&self, step: &Step, baseline: &mut Facts) {
        let path = match *step.words {
            ["stat", path] => resolved(&step.before[1], path),
            ["stat-open", slot] => match self.slots.get(slot) {
                Some(Some(path)) => path.clone(),
                _ => return,
            },
            _ => return,
        };
        let (Some((rest, mut theirs)), Some((_, ours))) = (
            result_with_times(baseline),
            result_with_times(&step.seen[1]),
        ) else {
            return;
        };
        for index in [MODIFIED, CHANGED, ACCESSED] {
            let pair = [theirs[index].clone(), ours[index].clone()];
            if self.pairs.get(&(path.clone(), index)) == Some(&pair) {
                let [_, mine] = pair;
                theirs[index] = mine;
            }
        }
        baseline.insert(key(Aspect::Result, ""), rest + &times_text(&theirs));
    }
}

/// Whether `path` is a directory in which nothing is reported, so that it is
/// ignored or empty.
fn is_ignored_dir(facts: &Facts, path: &str) -> bool {
    let is_below = |name: &str| name != path && is_at_or_below(name, path);
    let has_leaf = facts.keys().any(|(aspect, name)| {
        *aspect == Aspect::Kind && is_below(name) && !is_kind(facts, name, "is_dir")
    });
    let is_reported = facts
        .keys()
        .any(|(aspect, name)| *aspect == Aspect::SnapshotTree && is_below(name));
    has_leaf && !is_reported
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "FileType { is_file: true, is_dir: false, is_symlink: false, .. }";
    const DIR: &str = "FileType { is_file: false, is_dir: true, is_symlink: false, .. }";
    const LINK: &str = "FileType { is_file: false, is_dir: false, is_symlink: true, .. }";

    const ROWS: &[Meant] = &[
        Meant::RootTimeOfFirstLook,
        Meant::NewDirectoriesKept,
        Meant::TimesOfLinkDirectories,
        Meant::TimesOfUnwritten,
        Meant::TimesOfSplitLinks,
        Meant::NumbersOfForgotten,
        Meant::TimesAfterRefusal,
    ];

    fn at(steps: [usize; 3]) -> String {
        times_text(&steps.map(|step| format!("during step {step}")))
    }

    /// What one side shows of a path: its kind, times, links and whether a
    /// snapshot has it.
    type Path<'a> = (&'a str, &'a str, String, usize, bool);

    fn facts(paths: &[Path]) -> Facts {
        let mut facts = Facts::from([(key(Aspect::Result, ""), "ok".to_owned())]);
        for (path, kind, times, links, is_reported) in paths {
            let mode = if *kind == DIR { "0700" } else { "0644" };
            facts.extend([
                (key(Aspect::Kind, path), (*kind).to_owned()),
                (key(Aspect::Mode, path), mode.to_owned()),
                (key(Aspect::Size, path), "0".to_owned()),
                (key(Aspect::Times, path), times.clone()),
                (key(Aspect::LinkCount, path), links.to_string()),
                (key(Aspect::Identity, path), format!("{path} itself")),
            ]);
            if *is_reported {
                facts.insert(key(Aspect::SnapshotTree, path), "content".to_owned());
            }
        }
        facts
    }

    /// Whether a run fails that makes `steps`, each with what the two show
    /// after it. Both show `before` at first. Their numbers begin with 5.
    fn fails(committed: &Tree, before: &Facts, steps: &[(&str, [&Facts; 2])]) -> bool {
        let mut standing = Standing {
            started_with: Some(committed.clone()),
            ..Standing::default()
        };
        let mut last = [before.clone(), before.clone()];
        for (index, (words, seen)) in steps.iter().enumerate() {
            let seen = seen.map(Facts::clone);
            let mut baseline = seen[0].clone();
            let step = Step {
                words: &words.split(' ').collect::<Vec<_>>(),
                number: 5 + index,
                is_ok: true,
                before: &last,
                seen: &seen,
                committed,
            };
            standing.after(&step, ROWS, &mut baseline);
            if baseline != seen[1] {
                return true;
            }
            last = seen;
        }
        false
    }

    #[test]
    fn a_restart_keeps_the_times_of_new_directories() {
        let committed = Tree::new().file("d/f", "f");
        // What it is, where, and the three times after the restart.
        for (path, kind, theirs, ours, expected) in [
            ("new", DIR, [5, 5, 5], [1, 2, 3], false),
            ("new", DIR, [5, 5, 5], [1, 2, 4], true),
            ("new", DIR, [5, 5, 5], [2, 2, 3], true),
            // One of the tree, without a link.
            ("d", DIR, [5, 5, 5], [1, 2, 3], true),
            // The document names only the first of the three times of a
            // symlink. They differ only together, so none is expected.
            ("l", LINK, [5, 5, 5], [1, 2, 3], true),
            ("l", LINK, [5, 2, 3], [1, 2, 3], true),
            ("f", FILE, [5, 2, 3], [1, 2, 3], true),
        ] {
            let of = |times| facts(&[(path, kind, at(times), 1, false)]);
            let (theirs, ours) = (of(theirs), of(ours));
            let step = [("restart", [&theirs, &ours])];
            let is_red = fails(&committed, &of([1, 2, 3]), &step);
            assert_eq!(is_red, expected, "{path}: {theirs:?} {ours:?}");
            // No other step may bring such a difference.
            let step = [("snapshot", [&theirs, &ours])];
            assert!(fails(&committed, &of([1, 2, 3]), &step));
        }
    }

    #[test]
    fn a_directory_of_the_tree_keeps_its_time_only_beside_a_link() {
        let committed = Tree::new().file("d/f", "f");
        let of = |times, links| {
            facts(&[
                ("d", DIR, at(times), 1, false),
                ("d/x.env", FILE, at([1; 3]), links, false),
            ])
        };
        for (links, ours, expected) in [
            (2, [1, 1, 1], false),
            (1, [1, 1, 1], true),
            (2, [4, 4, 1], true),
        ] {
            let (theirs, ours) = (of([5, 5, 1], links), of(ours, links));
            let step = [("restart", [&theirs, &ours])];
            assert_eq!(fails(&committed, &of([1; 3], links), &step), expected);
        }
    }

    #[test]
    fn the_root_may_show_the_first_look_only_if_it_is_new() {
        let committed = Tree::new().file("a", "a");
        let of = |time: &str, name: &str| {
            let times = times_text(&[time, time, "during step 1"].map(str::to_owned));
            facts(&[
                ("", DIR, times, 1, false),
                (name, FILE, at([1; 3]), 1, true),
            ])
        };
        for (name, ours, expected) in [
            ("b", "during step 5", false),
            ("b", "during step 4", true),
            ("a", "during step 5", true),
        ] {
            let step = [("restart", [&of(NEVER, name), &of(ours, name)])];
            let is_red = fails(&committed, &of("during step 1", name), &step);
            assert_eq!(is_red, expected, "{name} {ours}");
        }
    }

    #[test]
    fn an_unwritten_file_keeps_its_times_until_a_step_changes_it() {
        let committed = Tree::new();
        let of = |path, times, is_reported| facts(&[(path, FILE, at(times), 1, is_reported)]);
        let before = of("f", [1; 3], true);
        let renamed = [of("x.env", [5, 5, 5], false), of("x.env", [1; 3], false)];
        let rename = ("rename f x.env plain", renamed.each_ref());
        assert!(!fails(&committed, &before, &[rename]));
        let other = of("x.env", [4, 1, 1], false);
        assert!(fails(
            &committed,
            &before,
            &[(rename.0, [&renamed[0], &other])]
        ));
        // Of the next step: its text, what the two show, and whether that
        // fails.
        for (step, theirs, ours, expected) in [
            // The default jjfsd moves them again.
            ("snapshot", [6, 6, 5], [1, 1, 1], false),
            ("snapshot", [6, 6, 5], [2, 1, 1], true),
            // A `chmod` that the ctime does not show.
            ("chmod x.env 0600", [5, 6, 5], [1, 6, 1], false),
            ("chmod x.env 0600", [5, 6, 5], [1, 1, 1], true),
            // A write that the time of the content does not show.
            ("write x.env 1 1", [6, 6, 5], [1, 6, 1], true),
        ] {
            let seen = [of("x.env", theirs, false), of("x.env", ours, false)];
            let steps = [rename, (step, seen.each_ref())];
            assert_eq!(
                fails(&committed, &before, &steps),
                expected,
                "{step} {ours:?}"
            );
        }
        // A file that was not reported, so it was ignored before.
        let ignored = of("f", [1; 3], false);
        assert!(fails(&committed, &ignored, &[rename]));
    }

    #[test]
    fn a_link_that_a_snapshot_splits_keeps_exactly_its_time() {
        let committed = Tree::new();
        for (links, is_reported, ours, expected) in [
            (2, false, [1, 5, 1], false),
            (2, false, [2, 5, 1], true),
            (2, false, [1, 1, 1], true),
            (1, false, [1, 5, 1], true),
            (2, true, [1, 5, 1], true),
        ] {
            let before = facts(&[("f", FILE, at([1; 3]), links, is_reported)]);
            let of = |times| facts(&[("f", FILE, at(times), 1, true)]);
            let step = [("unlink .gitignore", [&of([5; 3]), &of(ours)])];
            assert_eq!(
                fails(&committed, &before, &step),
                expected,
                "{links} {ours:?}"
            );
        }
    }

    #[test]
    fn only_what_is_clean_and_closed_may_get_another_number() {
        let committed = Tree::new().file("f", "f");
        let of = |number: &str, is_changed: bool| {
            let mut facts = facts(&[("f", FILE, at([1; 3]), 1, true)]);
            facts.insert(key(Aspect::Identity, "f"), number.to_owned());
            if is_changed {
                facts.insert(key(Aspect::SnapshotChange, "f"), "new".to_owned());
            }
            facts
        };
        let new = "first seen at \"f\" after \"stat f\"";
        for (is_changed, ours, expected) in [
            (false, new, false),
            (true, new, true),
            (false, "first seen at \"f\" after \"commit\"", true),
        ] {
            let steps = [("stat f", [&of("old", is_changed), &of(ours, is_changed)])];
            assert_eq!(fails(&committed, &of("old", is_changed), &steps), expected);
        }
        let old = of("old", false);
        let steps = [
            ("open s0 f r", [&old, &old]),
            ("stat f", [&old, &of(new, false)]),
        ];
        assert!(fails(&committed, &old, &steps));
    }

    #[test]
    fn a_difference_stands_only_as_long_as_both_show_the_same() {
        let committed = Tree::new();
        let of = |path, times| facts(&[(path, DIR, at(times), 1, false)]);
        let before = of("d", [1; 3]);
        let (theirs, ours) = (of("d", [5; 3]), of("d", [1; 3]));
        let restart = ("restart", [&theirs, &ours]);
        assert!(!fails(
            &committed,
            &before,
            &[restart, ("stat d", restart.1)]
        ));
        let moved = [&of("e", [5; 3]), &of("e", [1; 3])];
        let rename = ("rename d e plain", moved);
        assert!(!fails(&committed, &before, &[restart, rename]));
        let later = of("d", [2, 1, 1]);
        assert!(fails(
            &committed,
            &before,
            &[restart, ("stat d", [&theirs, &later])]
        ));
        let later = of("d", [6, 5, 5]);
        assert!(fails(
            &committed,
            &before,
            &[restart, ("stat d", [&later, &ours])]
        ));
    }
}
