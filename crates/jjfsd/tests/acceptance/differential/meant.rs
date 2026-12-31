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

//! The differences between the default jjfsd and the one on core_vfs that are
//! meant to be there. A run of any other two binaries has none.
//!
//! * **Not left out, but expected.** Where one applies, what was seen of the
//!   baseline is changed to what the candidate has to show, and the two are
//!   compared exactly after that. [`Meant::AccessTimes`] and
//!   [`Meant::IgnoredDirectories`] are weaker, and say so.
//! * **Each profile names its own.** Any other difference fails the run.
//! * **None outlives its cause.** If the baseline shows by itself what is
//!   expected of the candidate, the run fails ([`Aspect::Failure`]). A profile
//!   also fails if one that it names never applied.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::side::Aspect;
use super::side::Facts;
use super::standing::Standing;
use super::standing::Step;
use super::trace::Mode;
use crate::fixture::Entry;
use crate::fixture::IGNORE_RULES;
use crate::fixture::Tree;
use crate::observe::Node;
use crate::subject::Change;
use crate::subject::Exit;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Meant {
    /// A tracked, unchanged file that is renamed to an ignored name keeps its
    /// three times: a rename writes nothing. The default jjfsd copies the file,
    /// and shows the time of that.
    TimesOfRenamed,
    /// An edit that a stop leaves behind is served again after the start, at
    /// its path, as a change. The default jjfsd moves its bytes to `lost-*`.
    /// Then it is made again on both and committed, so that all after it is
    /// compared as before.
    EditsKept,
    /// After a restart the access time of a directory is the stored time of
    /// its last change. The default jjfsd shows the time of the first look, or
    /// 0. So it is not compared until one of the two shows another one than at
    /// the first look after the restart. Listing a directory changes it on
    /// neither.
    AccessTimes,
    /// Nothing stores the times of an ignored directory, so after a restart it
    /// shows when jjfsd made it again: at the start, or at the first look. They
    /// only may not be from before the restart, nor change between two looks.
    IgnoredDirectories,
    /// After a restart the root shows the times that it showed before. The
    /// default jjfsd shows 0, if a commit came while it held an ignored
    /// directory. A build that watches the root would then miss a change.
    TimeOfRoot,
    /// A directory that a checkout brings has the time of the first look. The
    /// default jjfsd shows the time of the checkout. Only a run that does not
    /// look after each step can tell the two apart.
    TimesOfBroughtDirectories,
    /// Only in a sparse run: a time that nobody has seen since the last
    /// checkout, commit or restart can be another one on each. The candidate
    /// may not show one from before the last change of the content, nor, for a
    /// directory, one that was seen before its names changed.
    TimesNobodySaw,
    /// An exchange of something as in the tree with something new or changed,
    /// or of two directories of the tree with such a thing below, is `EXDEV`
    /// and changes nothing. The default jjfsd does it. So the baseline leaves
    /// that step out, and all that both show after it is compared.
    ExchangeRefused,
    /// Of the changes that a stop leaves behind, a start serves new and edited
    /// files as in [`Meant::EditsKept`], also in new directories. Deletions and
    /// renames are undone on both, and what took the place of a tracked name of
    /// another kind is in `lost-*` on both.
    ChangesKept,
    /// As [`Meant::ChangesKept`], for a new symlink where the tree has nothing.
    SymlinksKept,
    /// As [`Meant::ChangesKept`], but the edit is no change any more: a rule
    /// file was deleted or renamed, which is undone on both, and its rules
    /// ignore the path. It is still there. The default jjfsd has it in
    /// `lost-*`.
    ChangesIgnoredAgain,
    /// After a restart the root shows the time of the first look, if another
    /// tree was committed meanwhile, or if it has a name that is in no commit.
    /// The default jjfsd shows 0.
    RootTimeOfFirstLook,
    /// A new directory has the mode and the times after a restart that it had
    /// before. If it held an empty directory, which is gone, it has the time of
    /// the first look. The default jjfsd makes it again, for an ignored file.
    NewDirectoriesKept,
    /// After a restart a directory of the tree that holds a further name of an
    /// ignored file shows the times from before. The default jjfsd shows when
    /// it put the name back.
    TimesOfLinkDirectories,
    /// As [`Meant::TimesOfRenamed`], for any file that no program has written:
    /// one that is new and empty, or has another mode only, too. The default
    /// jjfsd moves its times with later snapshots. After a restart the ctime
    /// can be that of the candidate's own copy.
    TimesOfUnwritten,
    /// A name of a hard link that is not ignored any more keeps its
    /// modification time when a snapshot gives it a file of its own. The
    /// default jjfsd shows the time of the snapshot.
    TimesOfSplitLinks,
    /// The inode number of what is as in the tree can change once the kernel
    /// has forgotten it, if no program has it open.
    NumbersOfForgotten,
    /// After a refused change of a file that has stopped being ignored, the
    /// candidate shows at once that a snapshot has moved its ctime and access
    /// time. The kernel shows the old ones of the default jjfsd for a while.
    TimesAfterRefusal,
    /// Only in a sparse run: a directory in which a name changed, and at which
    /// nobody looked before the restart, shows the time of the first look after
    /// it. The default jjfsd shows the time of the change.
    TimesOfUnseenDirectories,
    /// Only in a sparse run: what is as in the tree shows the time of the first
    /// look on both. What a step looks at besides the file that it names is not
    /// the same on both.
    TimesOfUnseenFiles,
    /// `fstat` of an open file that a checkout has removed says 0 links. The
    /// default jjfsd says 1.
    LinksOfRemoved,
}

/// Which of the changes that a stop left behind the next start has to serve.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Start {
    /// At their paths, as changes.
    pub served: BTreeMap<String, Change>,
    /// The paths in `served` that a rename alone may have made: the committed
    /// tree has the same content at a path that was left without it. Such a
    /// rename is undone on both, which loses nothing.
    pub may_be_undone: BTreeSet<String>,
    /// For each of `may_be_undone`, the paths that the rename may have come
    /// from. Each of them excuses one.
    undo_from: BTreeMap<String, BTreeSet<String>>,
    /// Not at their paths, so their content has to be in `lost-*`.
    pub set_aside: BTreeMap<String, Change>,
    /// The paths in `served` that a rule file ignores which was gone, and which
    /// the start brings back.
    pub may_be_ignored: BTreeSet<String>,
}

/// Whether [`IGNORE_RULES`] ignore a new file at `path`.
fn ignores(path: &str) -> bool {
    above(path).any(|dir| dir == "target" || dir.ends_with("/target"))
        || path.split('/').any(|name| name.ends_with(".env"))
}

fn as_entry(change: &Change) -> Option<Entry> {
    match change.clone() {
        Change::File { bytes, executable } => Some(Entry::File { bytes, executable }),
        Change::Symlink { target } => Some(Entry::Symlink { target }),
        Change::Tree { .. } | Change::Deleted => None,
    }
}

/// What a start serves for `change`, in words.
fn described(change: Option<&Change>) -> String {
    match change {
        None => "nothing".to_owned(),
        Some(Change::File { bytes, executable }) => {
            let not = if *executable { "" } else { "not " };
            format!("a file (size {}, {not}executable)", bytes.len())
        }
        Some(Change::Symlink { target }) => format!("a symlink to {target:?}"),
        Some(Change::Tree { .. }) => "a directory of the tree".to_owned(),
        Some(Change::Deleted) => "a deletion".to_owned(),
    }
}

/// The directories above `path`, the nearest last.
fn above(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(end, _)| &path[..end])
}

impl Start {
    /// `left` are the changes to `committed` when jjfsd stopped, and `then` is
    /// the tree with them.
    pub fn after(left: &BTreeMap<String, Change>, committed: &Tree, then: &Tree) -> Self {
        let tree = committed.entries();
        let is_tree_dir = |path: &str| {
            let below = format!("{path}/");
            tree.keys().any(|name| name.starts_with(&below))
        };
        // Its content is committed, and the start shows it there again.
        let moved_from = |path: &str, entry: &Entry| -> BTreeSet<String> {
            tree.iter()
                .filter(|(from, committed)| {
                    *from != path
                        && *committed == entry
                        && then.entries().get(*from) != Some(*committed)
                })
                .map(|(from, _)| from.clone())
                .collect()
        };
        let is_moved = |path: &str, entry: &Entry| !moved_from(path, entry).is_empty();
        let mut start = Self::default();
        for (path, change) in left {
            let Some(entry) = as_entry(change) else {
                continue;
            };
            let takes_a_place = above(path).any(|dir| tree.contains_key(dir))
                || is_tree_dir(path)
                || (matches!(entry, Entry::Symlink { .. }) && tree.contains_key(path));
            let from = moved_from(path, &entry);
            // A program may have added lines.
            let has_rules = |tree: &BTreeMap<String, Entry>| match tree.get(".gitignore") {
                Some(Entry::File { bytes, .. }) => bytes.starts_with(IGNORE_RULES.as_ref()),
                _ => false,
            };
            let are_rules_back = has_rules(tree)
                && !has_rules(then.entries())
                && match left.get(".gitignore").and_then(as_entry) {
                    // A file of the tree that was moved there goes back.
                    Some(entry @ Entry::File { .. }) => is_moved(".gitignore", &entry),
                    _ => true,
                };
            if are_rules_back && ignores(path) {
                start.may_be_ignored.insert(path.clone());
            }
            if !from.is_empty() {
                start.may_be_undone.insert(path.clone());
                start.undo_from.insert(path.clone(), from);
            }
            let to = if takes_a_place {
                &mut start.set_aside
            } else {
                &mut start.served
            };
            to.insert(path.clone(), change.clone());
        }
        start
    }

    /// Those of `missing` that a rename that was undone explains: one for each
    /// path that it may have come from.
    pub fn undone<'a>(&self, missing: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
        let mut used = BTreeMap::<&BTreeSet<String>, usize>::new();
        let mut undone = BTreeSet::new();
        for path in missing {
            if let Some(from) = self.undo_from.get(path) {
                let used = used.entry(from).or_default();
                if *used < from.len() {
                    *used += 1;
                    undone.insert(path.clone());
                }
            }
        }
        undone
    }
}

/// Whether no snapshot tells that `path` has to go to `lost-*`: an ignored one
/// below a name that is a file or a symlink in `committed`, so what was there
/// took the place of that name. It goes there with its directory, so what the
/// mount showed before the restart tells it.
pub fn is_unjudged_in_lost(committed: &Tree, path: &str) -> bool {
    ignores(path) && above(path).any(|dir| committed.entries().contains_key(dir))
}

/// Whether the differences document says that an exchange of `one` and `other`
/// is refused. `left` are the changes to `committed`, `then` the tree with them
/// and `there` what the mount shows at the two paths and below them.
pub fn may_refuse_exchange(
    [one, other]: [&str; 2],
    left: &BTreeMap<String, Change>,
    committed: &Tree,
    then: &Tree,
    there: &BTreeMap<String, Node>,
) -> bool {
    let is_dir = |path: &str| matches!(there.get(path), Some(Node::Dir { .. }));
    // New, changed or ignored.
    let is_own = |path: &str| left.contains_key(path) || !then.entries().contains_key(path);
    // A file or a symlink that a rename moved is as in the tree, too.
    let is_committed = |path: &str| {
        let entry = then.entries().get(path);
        !is_own(path) || entry.is_some_and(|it| committed.entries().values().any(|old| old == it))
    };
    let below = |dir: &str| {
        let dir = dir.to_owned();
        there
            .keys()
            .filter(move |path| **path != dir && is_at_or_below(path, &dir))
    };
    let own_below = |dir: &str| below(dir).any(|path| !is_dir(path) && is_own(path));
    let is_tree_dir =
        |path: &str| (committed.entries().keys()).any(|it| it != path && is_at_or_below(it, path));
    let of_the_tree = |path: &str| {
        if is_dir(path) {
            is_tree_dir(path) || below(path).any(|path| !is_dir(path) && is_committed(path))
        } else {
            is_committed(path)
        }
    };
    let of_the_mount = |path: &str| {
        if is_dir(path) {
            !is_tree_dir(path)
        } else {
            is_own(path)
        }
    };
    let both_dirs = is_dir(one) && is_dir(other);
    (of_the_tree(one) && of_the_mount(other))
        || (of_the_tree(other) && of_the_mount(one))
        || (both_dirs && (own_below(one) || own_below(other)))
}

/// The times of one path as [`super::side`] writes them: `modified`,
/// `changed`, `accessed`.
pub type Times = [String; 3];

pub fn times_of(value: &str) -> Option<Times> {
    let rest = value.strip_prefix("modified ")?;
    let (modified, rest) = rest.split_once(", changed ")?;
    let (changed, accessed) = rest.split_once(", accessed ")?;
    Some([modified, changed, accessed].map(str::to_owned))
}

pub fn times_text([modified, changed, accessed]: &Times) -> String {
    format!("modified {modified}, changed {changed}, accessed {accessed}")
}

/// How [`super::side`] writes the time 0.
pub const NEVER: &str = "0.000000000";

/// The step a time falls into; `None` for one that is from before the run, or
/// that a step has set.
pub fn step_of(time: &str) -> Option<usize> {
    time.strip_prefix("during step ")?.parse().ok()
}

pub fn is_at_or_below(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What a file shows on each side since it was renamed.
#[derive(Clone, Debug)]
struct Renamed {
    step: usize,
    /// Known only if there was a look before the rename and one after it.
    times: Option<[Times; 2]>,
}

/// What a run has done so far, as far as the differences depend on it.
#[derive(Clone)]
pub struct Expected {
    meant: &'static [Meant],
    mode: Mode,
    applied: BTreeSet<Meant>,
    renamed: BTreeMap<String, Renamed>,
    /// The step of the last restart, and by path the access times that both
    /// sides showed at the first look after it.
    restarted: Option<usize>,
    accessed: BTreeMap<String, [String; 2]>,
    /// The first two times of the root that each side showed after a restart,
    /// if [`Meant::TimeOfRoot`] applies, until one of them moves.
    root: Option<[[String; 2]; 2]>,
    /// The step that last changed a name in the root. `None` if that is not
    /// known, as after a checkout.
    root_changed: Option<usize>,
    /// Nobody has looked at the root since the last restart.
    is_root_unseen: bool,
    /// The checkouts, by step.
    checkouts: BTreeSet<usize>,
    /// By slot, the path of the open file.
    open: BTreeMap<String, String>,
    /// By path, the step at which a file last got other content.
    written: BTreeMap<String, usize>,
    /// By path, the step at which a `stat` or a look at all last showed the
    /// times, and what the candidate showed.
    shown: BTreeMap<String, (usize, Times)>,
    /// By path, the times that nobody had seen when they were compared.
    unseen: BTreeMap<String, [Times; 2]>,
    /// The step of the last checkout, commit or restart.
    turned: usize,
    /// Whether a snapshot has judged the ignored files since a checkout may
    /// have made one of them a change.
    is_judged: bool,
    /// What both showed at the last look, as it was seen.
    before: Option<[Facts; 2]>,
    /// What jj-daemon serves.
    committed: Tree,
    standing: Standing,
    /// By slot, the path of the open file, and whether a checkout removed it.
    held: BTreeMap<String, (String, bool)>,
    needs_a_snapshot: bool,
    /// The step of the last commit.
    committed_at: usize,
    /// At the last restart another tree was served than at the start before
    /// it, or the root had a changed name that no commit has.
    is_root_new: bool,
    /// The first restart since which that is so.
    root_new_since: Option<usize>,
    started_with: Option<Tree>,
    unseen_now: Unseen,
}

/// For a sparse run: which times nobody has seen.
#[derive(Clone, Default)]
struct Unseen {
    /// By directory, the steps that may have changed a name in it.
    names_changed: BTreeMap<String, BTreeSet<usize>>,
    /// By directory, the mode that a step gave it.
    modes: BTreeMap<String, String>,
    /// The commits, checkouts and restarts.
    turns: BTreeSet<usize>,
    /// By path, the step that last changed the file there.
    changed: BTreeMap<String, usize>,
    /// By path, the step of the last look at the times.
    looks: BTreeMap<String, usize>,
    /// By path, the two times of which nobody had seen one before.
    first: BTreeMap<String, [Times; 2]>,
    /// The files that were linked.
    linked: BTreeSet<String>,
    /// The paths of a refused step.
    refused: BTreeSet<String>,
}

impl Expected {
    pub fn new(meant: &'static [Meant], mode: Mode) -> Self {
        Self {
            meant,
            mode,
            applied: BTreeSet::new(),
            renamed: BTreeMap::new(),
            restarted: None,
            accessed: BTreeMap::new(),
            root: None,
            root_changed: None,
            is_root_unseen: false,
            checkouts: BTreeSet::new(),
            open: BTreeMap::new(),
            written: BTreeMap::new(),
            shown: BTreeMap::new(),
            unseen: BTreeMap::new(),
            turned: 0,
            is_judged: true,
            before: None,
            committed: Tree::new(),
            standing: Standing::default(),
            held: BTreeMap::new(),
            needs_a_snapshot: false,
            committed_at: 0,
            is_root_new: false,
            root_new_since: None,
            started_with: None,
            unseen_now: Unseen::default(),
        }
    }

    pub fn has(&self, meant: Meant) -> bool {
        self.meant.contains(&meant)
    }

    /// Whether what a restart brings back depends on a snapshot: a name has
    /// moved since the last one of both, or a rule file was changed.
    pub fn needs_a_snapshot(&self) -> bool {
        self.needs_a_snapshot
    }

    /// jj-daemon serves `tree` since the last step. To be called before
    /// [`Self::after`].
    pub fn serves(&mut self, tree: &Tree) {
        self.committed.clone_from(tree);
    }

    /// Notes that `meant` came up, which only the caller saw.
    pub fn applies(&mut self, meant: Meant) {
        self.applied.insert(meant);
    }

    /// Those that applied in this run.
    pub fn applied(&self) -> &BTreeSet<Meant> {
        &self.applied
    }

    /// Changes `facts` of the baseline at `key` to `value`, which the candidate
    /// has to show.
    fn expect(
        &mut self,
        meant: Meant,
        facts: &mut Facts,
        key: (Aspect, String),
        value: Option<String>,
    ) {
        self.applied.insert(meant);
        if facts.get(&key) == value.as_ref() {
            let stale = format!(
                "the baseline shows {:?} of {:?} like the candidate, so {meant:?} is no \
                 difference any more",
                key.0, key.1
            );
            facts.insert((Aspect::Failure, format!("{meant:?}")), stale);
        } else if let Some(value) = value {
            facts.insert(key, value);
        } else {
            facts.remove(&key);
        }
    }

    /// Takes in the step `step`, the number `number` of the run, and changes
    /// what it showed of the baseline to what the candidate has to show.
    pub fn after(&mut self, step: &str, number: usize, baseline: &mut Facts, candidate: &Facts) {
        if self.meant.is_empty() {
            return;
        }
        let seen = [baseline.clone(), candidate.clone()];
        let words: Vec<&str> = step.split(' ').collect();
        let result = baseline.get(&(Aspect::Result, String::new()));
        let is_ok = result.is_some_and(|result| result.starts_with("ok"));
        if self.has(Meant::TimesOfRenamed) {
            if is_ok {
                self.follow_names(&words, number, &seen);
            }
            self.times_of_renamed(&words, baseline, candidate);
        }
        if words[0] == "checkout" && is_ok {
            self.checkouts.insert(number);
        }
        if self.has(Meant::TimesOfBroughtDirectories) && self.mode == Mode::Sparse {
            self.times_of_brought(&words, baseline, candidate);
        }
        if matches!(words[0], "start" | "restart") {
            // Until somebody looks at it.
            self.is_root_new |= self.started_with.as_ref() != Some(&self.committed)
                || self
                    .root_changed
                    .is_some_and(|step| step > self.committed_at);
            if self.is_root_new && step == "restart" {
                self.root_new_since.get_or_insert(number);
            }
            self.started_with = Some(self.committed.clone());
        }
        if words[0] == "commit" && is_ok {
            self.committed_at = number;
        }
        if words[0] == "restart" && is_ok {
            self.restarted = Some(number);
            self.accessed.clear();
        }
        if let Some(restarted) = self.restarted {
            self.times_after_restart(&words, restarted, baseline, candidate);
            if let ["stat", path] = *words {
                self.access_time_of_stat(path, baseline, candidate);
            }
        }
        if self.has(Meant::TimeOfRoot) {
            if is_ok {
                self.follow_root(&words, number);
            }
            self.time_of_root(baseline, candidate);
        }
        if self.has(Meant::TimesNobodySaw) && self.mode == Mode::Sparse {
            self.times_nobody_saw(&words, number, is_ok, baseline, candidate);
        }
        match words[0] {
            "rename" => self.needs_a_snapshot |= is_ok,
            "commit" | "snapshot" | "restart" => self.needs_a_snapshot = false,
            _ => self.needs_a_snapshot |= step.contains(".gitignore"),
        }
        if self.has(Meant::LinksOfRemoved) {
            self.links_of_removed(&words, is_ok, baseline, candidate);
        }
        if is_ok && matches!(words[0], "commit" | "checkout" | "restart") {
            self.unseen_now.turns.insert(number);
        }
        if self.has(Meant::TimesOfUnseenDirectories) && self.mode == Mode::Sparse {
            self.times_of_unseen(&words, number, is_ok, baseline, candidate);
        }
        let is_looked_at = seen[0].keys().any(|key| key.0 == Aspect::Kind);
        if self.mode == Mode::EveryStep && is_looked_at {
            let nothing = Default::default();
            let step = Step {
                words: &words,
                number,
                is_ok,
                before: self.before.as_ref().unwrap_or(&nothing),
                seen: &seen,
                committed: &self.committed,
            };
            let applied = self.standing.after(&step, self.meant, baseline);
            self.applied.extend(applied);
        }
        match words[0] {
            "commit" | "checkout" | "restart" => self.is_judged = false,
            "snapshot" => self.is_judged = true,
            _ => {}
        }
        if seen[0].keys().any(|key| key.0 == Aspect::Kind) {
            self.is_judged = true;
            self.before = Some(seen);
        }
    }

    /// Follows what a sparse run says of names, contents and looks.
    fn follow_unseen(&mut self, words: &[&str], number: usize, is_ok: bool) {
        let unseen = &mut self.unseen_now;
        if !is_ok {
            if let ["link" | "rename", from, to, ..] = *words {
                unseen.refused.extend([from.to_owned(), to.to_owned()]);
            }
            return;
        }
        let names = match *words {
            ["mkdir" | "create" | "unlink" | "rmdir" | "write", name, ..]
            | ["symlink" | "link", _, name] => vec![name],
            ["rename", from, to, _] => vec![from, to],
            _ => vec![],
        };
        for name in names {
            let dir = name.rsplit_once('/').map_or("", |(dir, _)| dir);
            let steps = unseen.names_changed.entry(dir.to_owned());
            steps.or_default().insert(number);
        }
        if let ["mkdir" | "chmod", path, mode] = *words {
            unseen.modes.insert(path.to_owned(), mode.to_owned());
        }
        match *words {
            ["mkdir", path, _] => {
                unseen
                    .names_changed
                    .insert(path.to_owned(), BTreeSet::from([number]));
            }
            ["rename", from, to, how] => {
                let names_changed = std::mem::take(&mut unseen.names_changed);
                unseen.names_changed = names_changed
                    .into_iter()
                    .map(|(path, steps)| (after_rename(&path, from, to, how), steps))
                    .collect();
                let modes = std::mem::take(&mut unseen.modes);
                unseen.modes = modes
                    .into_iter()
                    .map(|(path, mode)| (after_rename(&path, from, to, how), mode))
                    .collect();
                let changed = std::mem::take(&mut unseen.changed);
                unseen.changed = changed
                    .into_iter()
                    .map(|(path, step)| (after_rename(&path, from, to, how), step))
                    .collect();
                let linked = std::mem::take(&mut unseen.linked);
                unseen.linked = linked
                    .into_iter()
                    .map(|path| after_rename(&path, from, to, how))
                    .collect();
                for path in [from, to] {
                    unseen.looks.retain(|seen, _| !is_at_or_below(seen, path));
                    unseen.first.retain(|seen, _| !is_at_or_below(seen, path));
                }
            }
            ["link", from, to] => {
                unseen.linked.extend([from.to_owned(), to.to_owned()]);
                if let Some(step) = unseen.changed.get(from).copied() {
                    unseen.changed.insert(to.to_owned(), step);
                }
            }
            // Writes nothing.
            ["append", _, "0", _] => {}
            [
                "write" | "append" | "truncate" | "create" | "chmod" | "utimes",
                path,
                ..,
            ] => {
                unseen.changed.insert(path.to_owned(), number);
            }
            ["write-at" | "resize", slot, ..] => {
                if let Some((path, _)) = self.held.get(slot) {
                    unseen.changed.insert(path.clone(), number);
                }
            }
            _ => {}
        }
    }

    /// Expects a time of the candidate at a path that nobody looked at in a
    /// sparse run, where a row of the document says which one it has to be.
    fn times_of_unseen(
        &mut self,
        words: &[&str],
        number: usize,
        is_ok: bool,
        baseline: &mut Facts,
        candidate: &Facts,
    ) {
        self.follow_unseen(words, number, is_ok);
        let mut found = Vec::new();
        let named = match *words {
            ["stat", path] => Some(path.to_owned()),
            ["stat-open", slot] => self.held.get(slot).map(|(path, _)| path.clone()),
            _ => None,
        };
        if let Some(path) = &named
            && let Some((rest, theirs)) = result_with_times(baseline)
            && let Some((_, ours)) = result_with_times(candidate)
        {
            let is_dir = rest.contains("is_dir: true");
            if let Some(ours) = self.unseen_time(path, [is_dir, false], number, &theirs, &ours) {
                let key = (Aspect::Result, String::new());
                found.push((key, rest + &times_text(&ours)));
            }
        }
        let times = baseline.iter().filter(|(key, _)| key.0 == Aspect::Times);
        for (key, value) in times.map(|(key, value)| (key.clone(), value.clone())) {
            let is_dir = candidate
                .get(&(Aspect::Kind, key.1.clone()))
                .is_some_and(|kind| kind.contains("is_dir: true"));
            let is_reported = candidate.contains_key(&(Aspect::SnapshotTree, key.1.clone()));
            let is = [is_dir, is_reported];
            if let Some(theirs) = times_of(&value)
                && let Some(ours) = candidate.get(&key).and_then(|value| times_of(value))
                && let Some(ours) = self.unseen_time(&key.1, is, number, &theirs, &ours)
            {
                found.push((key, times_text(&ours)));
            }
        }
        baseline.extend(found);
        // A new directory has the mode of before a restart.
        for (path, mode) in &self.unseen_now.modes {
            let key = (Aspect::Mode, path.clone());
            let is_new = !self
                .committed
                .entries()
                .keys()
                .any(|it| is_at_or_below(it, path));
            if is_new
                && self.restarted.is_some()
                && self.has(Meant::NewDirectoriesKept)
                && baseline
                    .get(&key)
                    .is_some_and(|theirs| theirs == "0755" && theirs != mode)
                && candidate.get(&key) == Some(mode)
            {
                baseline.insert(key, mode.clone());
                self.applied.insert(Meant::NewDirectoriesKept);
            }
        }
    }

    /// The times that `path` has to show, if they are not those of the
    /// baseline.
    fn unseen_time(
        &mut self,
        path: &str,
        [is_dir, is_reported]: [bool; 2],
        number: usize,
        theirs: &Times,
        ours: &Times,
    ) -> Option<Times> {
        let unseen = &mut self.unseen_now;
        let last_look = unseen.looks.insert(path.to_owned(), number);
        if theirs == ours {
            return None;
        }
        let pair = [theirs.clone(), ours.clone()];
        if unseen.first.get(path) == Some(&pair) {
            return Some(ours.clone());
        }
        // Since then neither has shown a time that somebody saw: what both show
        // now is that of a first look, on each the one that it had.
        let since = (unseen.turns.iter())
            .find(|turn| last_look.is_none_or(|look| **turn >= look))
            .copied();
        let steps = |times: &Times| [0, 1].map(|at| step_of(&times[at]));
        let ([their_time, their_change], [our_time, our_change]) = (steps(theirs), steps(ours));
        let changed = unseen.changed.get(path).copied();
        let is_after = |time: Option<usize>, turn: Option<usize>| turn.is_some() && time >= turn;
        let are_first_looks = our_time == our_change
            && their_time == their_change
            && is_after(our_time, since)
            && is_after(their_time, since);
        let meant = if is_dir {
            let names_changed = unseen.names_changed.get(path);
            let is_of_the_change = |time: Option<usize>| {
                names_changed.is_some_and(|steps| time.is_some_and(|time| steps.contains(&time)))
            };
            // The candidate shows the time of the first look after the restart.
            let is_first_look = our_time == our_change && is_after(our_time, self.restarted);
            let is_unseen = since.is_some() && since <= self.restarted;
            let last_change = names_changed.and_then(|steps| steps.last().copied());
            let is_new = !(self.committed.entries().keys()).any(|it| is_at_or_below(it, path));
            if is_unseen && is_first_look && is_of_the_change(their_time) {
                Some(Meant::TimesOfUnseenDirectories)
            } else if is_new && is_after(their_time, self.restarted) && our_time == last_change {
                Some(Meant::NewDirectoriesKept)
            } else {
                // Not from before a change of its names.
                (are_first_looks && our_time >= last_change).then_some(Meant::TimesOfUnseenFiles)
            }
        } else if unseen.linked.contains(path) && is_reported && their_time == Some(number) {
            // Not from before the last change of the content. A program may
            // have set another one.
            let is_set = ours[0].starts_with(|digit: char| digit.is_ascii_digit());
            ((is_set || our_time >= changed) && our_change >= changed)
                .then_some(Meant::TimesOfSplitLinks)
        } else if unseen.refused.contains(path) && is_reported && our_time == their_time {
            (our_change >= their_change && our_change <= Some(number))
                .then_some(Meant::TimesAfterRefusal)
        } else {
            // As committed, so that each shows when it was first looked at.
            (are_first_looks && changed.is_none_or(|step| Some(step) < since))
                .then_some(Meant::TimesOfUnseenFiles)
        }?;
        if !self.meant.contains(&meant) {
            return None;
        }
        unseen.first.insert(path.to_owned(), pair);
        self.applied.insert(meant);
        Some(ours.clone())
    }

    /// The other parts of the result stay as they are.
    fn links_of_removed(
        &mut self,
        words: &[&str],
        is_ok: bool,
        baseline: &mut Facts,
        candidate: &Facts,
    ) {
        match *words {
            ["restart"] => self.held.clear(),
            ["open", slot, path, _] if is_ok => {
                self.held.insert(slot.to_owned(), (path.to_owned(), false));
            }
            ["rename", from, to, how] if is_ok => {
                for (path, _) in self.held.values_mut() {
                    *path = after_rename(path, from, to, how);
                }
            }
            ["stat-open", slot] if self.held.get(slot).is_some_and(|(_, removed)| *removed) => {
                const LINKS: [&str; 2] = [" bytes, 1 links,", " bytes, 0 links,"];
                let key = (Aspect::Result, String::new());
                let is_none = candidate.get(&key).is_some_and(|it| it.contains(LINKS[1]));
                if let Some(theirs) = baseline
                    .get(&key)
                    .filter(|it| is_none && it.contains(LINKS[0]))
                {
                    let expected = theirs.replace(LINKS[0], LINKS[1]);
                    self.expect(Meant::LinksOfRemoved, baseline, key, Some(expected));
                }
            }
            _ => {}
        }
    }

    fn follow_root(&mut self, words: &[&str], number: usize) {
        let names: &[&str] = match *words {
            ["restart"] => {
                self.is_root_unseen = true;
                &[]
            }
            ["checkout", ..] => {
                self.root_changed = None;
                &[]
            }
            ["mkdir" | "create" | "unlink" | "rmdir", ..] => &words[1..2],
            ["symlink", _, ref to @ ..] | ["link", _, ref to @ ..] => to,
            ["rename", ..] => &words[1..3],
            _ => &[],
        };
        if names.iter().any(|name| !name.contains('/')) {
            self.root_changed = Some(number);
        }
    }

    /// Only the time from before the restart may come back, and only for the 0
    /// of the baseline. It is what both showed at the look before the restart.
    /// In a sparse run nobody may have looked, so there it is the time of the
    /// last change of a name.
    fn time_of_root(&mut self, baseline: &mut Facts, candidate: &Facts) {
        let root = (Aspect::Times, String::new());
        let shown = |facts: &Facts| facts.get(&root).and_then(|value| times_of(value));
        let first_two =
            |facts: &Facts| shown(facts).map(|[modified, changed, _]| [modified, changed]);
        let (Some(theirs), Some(ours)) = (first_two(baseline), first_two(candidate)) else {
            return;
        };
        if std::mem::take(&mut self.is_root_unseen) {
            let is_kept = if self.mode == Mode::Sparse {
                let changed = self.root_changed.map(|step| format!("during step {step}"));
                // A `write` may have made its file.
                let named = self.unseen_now.names_changed.get("");
                let is_later = |step: usize| {
                    named.is_some_and(|steps| steps.contains(&step))
                        && self.root_changed.is_none_or(|changed| changed < step)
                };
                ours.iter().all(|time| Some(time) == changed.as_ref())
                    || (ours[0] == ours[1] && step_of(&ours[0]).is_some_and(is_later))
            } else {
                let before = self.before.as_ref();
                let was = before.map(|sides| sides.each_ref().map(first_two));
                was == Some([Some(ours.clone()), Some(ours.clone())])
            };
            let is_kept = is_kept || {
                // Another tree, or a name that no commit has.
                let is_new = self.has(Meant::RootTimeOfFirstLook)
                    && self.mode == Mode::Sparse
                    && self.is_root_new;
                let is_first_look = ours[0] == ours[1] && step_of(&ours[0]) >= self.root_new_since;
                is_new && is_first_look
            };
            // A further restart finds both as the one before has left them.
            let is_kept = is_kept || self.root == Some([theirs.clone(), ours.clone()]);
            let is_lost = theirs.iter().all(|time| time == NEVER) && ours != theirs;
            self.root = (is_kept && is_lost).then(|| [theirs.clone(), ours.clone()]);
        }
        // Somebody has looked.
        self.is_root_new = false;
        self.root_new_since = None;
        if self.root != Some([theirs, ours.clone()]) {
            self.root = None;
            return;
        }
        if let Some([_, _, accessed]) = shown(baseline) {
            let [modified, changed] = ours;
            baseline.insert(root, times_text(&[modified, changed, accessed]));
            self.applied.insert(Meant::TimeOfRoot);
        }
    }

    /// Notes where a file is after a rename or a link, and what it showed
    /// before.
    fn follow_names(&mut self, words: &[&str], number: usize, seen: &[Facts; 2]) {
        match *words {
            ["rename", from, to, how] => {
                let moved = |renamed: &BTreeMap<String, Renamed>, from: &str, to: &str| {
                    let below = renamed
                        .iter()
                        .filter(|(path, _)| is_at_or_below(path, from));
                    below
                        .map(|(path, file)| (format!("{to}{}", &path[from.len()..]), file.clone()))
                        .collect::<Vec<_>>()
                };
                let mut now = moved(&self.renamed, from, to);
                if how == "exchange" {
                    now.extend(moved(&self.renamed, to, from));
                }
                self.renamed
                    .retain(|path, _| !is_at_or_below(path, from) && !is_at_or_below(path, to));
                self.renamed.extend(now);
                if how != "exchange" && !self.renamed.contains_key(to) {
                    self.note_renamed(from, to, number, seen);
                }
            }
            ["link", from, to] => {
                if let Some(file) = self.renamed.get(from).cloned() {
                    self.renamed.insert(to.to_owned(), file);
                }
            }
            ["unlink", path] => {
                self.renamed.remove(path);
            }
            _ => {}
        }
    }

    fn note_renamed(&mut self, from: &str, to: &str, step: usize, seen: &[Facts; 2]) {
        let key = |aspect, path: &str| (aspect, path.to_owned());
        if self.mode == Mode::Sparse {
            let file = Renamed { step, times: None };
            self.renamed.insert(to.to_owned(), file);
            return;
        }
        let Some([_, before]) = &self.before else {
            return;
        };
        let is_file = before
            .get(&key(Aspect::Kind, from))
            .is_some_and(|kind| kind.contains("is_file: true"));
        let is_unchanged = before.contains_key(&key(Aspect::SnapshotTree, from))
            && !before.contains_key(&key(Aspect::SnapshotChange, from));
        let is_ignored = !seen[1].contains_key(&key(Aspect::SnapshotTree, to));
        if !is_file || !is_unchanged || !is_ignored {
            return;
        }
        let shown = |facts: &Facts, path| {
            let value = facts.get(&key(Aspect::Times, path))?;
            times_of(value)
        };
        if let (Some(theirs), Some(ours)) = (shown(&seen[0], to), shown(before, from)) {
            // The default jjfsd has a record of a time that a program has set,
            // and so keeps it.
            let is_set = |time: &str| time.starts_with(|digit: char| digit.is_ascii_digit());
            if theirs == ours && is_set(&ours[0]) {
                return;
            }
            let times = Some([theirs, ours]);
            self.renamed.insert(to.to_owned(), Renamed { step, times });
        }
    }

    /// A time that a later step changes is compared again: the baseline shows
    /// another one then than right after the rename.
    fn times_of_renamed(&mut self, words: &[&str], baseline: &mut Facts, candidate: &Facts) {
        let stat = match *words {
            ["stat", path] => Some(path.to_owned()),
            ["stat-open", slot] => self.held.get(slot).map(|(path, _)| path.clone()),
            _ => None,
        };
        if self.mode == Mode::Sparse
            && let Some(path) = stat
            && let Some(file) = self.renamed.get(&path).cloned()
            && let Some((rest, mut theirs)) = result_with_times(baseline)
            && let Some((_, ours)) = result_with_times(candidate)
        {
            let since = self.unseen_now.changed.get(&path).copied();
            let since = since.map_or(file.step, |step| step.min(file.step));
            for (time, ours) in theirs.iter_mut().zip(&ours) {
                let is_later = step_of(time).is_some_and(|theirs| theirs >= since);
                if is_later && step_of(ours).is_none_or(|ours| ours <= file.step) {
                    time.clone_from(ours);
                }
            }
            let result = (Aspect::Result, String::new());
            baseline.insert(result, rest + &times_text(&theirs));
        }
        for (path, file) in self.renamed.clone() {
            let key = (Aspect::Times, path);
            let shown = |facts: &Facts| facts.get(&key).and_then(|value| times_of(value));
            let (Some(theirs), Some(ours)) = (shown(baseline), shown(candidate)) else {
                continue;
            };
            let mut expected = theirs.clone();
            for (index, time) in expected.iter_mut().enumerate() {
                match &file.times {
                    Some([copied, kept]) if *time == copied[index] => {
                        time.clone_from(&kept[index]);
                    }
                    Some(_) => {}
                    // Nobody looked before the rename, so all that is known is
                    // that a kept time is older than it.
                    None => {
                        // The default jjfsd shows the time of a `chmod`, too.
                        let changed = self.unseen_now.changed.get(&key.1).copied();
                        let since = changed.map_or(file.step, |step| step.min(file.step));
                        let is_kept = step_of(time).is_some_and(|theirs| theirs >= since)
                            && step_of(&ours[index]).is_none_or(|ours| ours <= file.step)
                            && *time != ours[index];
                        if is_kept {
                            time.clone_from(&ours[index]);
                        }
                    }
                }
            }
            let is_right_after = file
                .times
                .as_ref()
                .is_some_and(|[copied, _]| *copied == theirs);
            if expected != theirs || is_right_after {
                let expected = Some(times_text(&expected));
                self.expect(Meant::TimesOfRenamed, baseline, key, expected);
            }
        }
    }

    fn times_after_restart(
        &mut self,
        words: &[&str],
        restarted: usize,
        baseline: &mut Facts,
        candidate: &Facts,
    ) {
        let paths: Vec<String> = baseline
            .keys()
            .filter(|key| key.0 == Aspect::Times)
            .map(|key| key.1.clone())
            .collect();
        for path in paths {
            let key = |aspect| (aspect, path.clone());
            let is_dir = baseline
                .get(&key(Aspect::Kind))
                .is_some_and(|kind| kind.contains("is_dir: true"));
            let shown = |facts: &Facts| {
                facts
                    .get(&key(Aspect::Times))
                    .and_then(|value| times_of(value))
            };
            let (Some(theirs), Some(ours)) = (shown(baseline), shown(candidate)) else {
                continue;
            };
            if !is_dir {
                continue;
            }
            let mut expected = theirs.clone();
            if self.has(Meant::AccessTimes) {
                let shown = [theirs[2].clone(), ours[2].clone()];
                let first = self.accessed.entry(path.clone());
                let is_as_at_first = *first.or_insert_with(|| shown.clone()) == shown;
                if is_as_at_first && theirs[2] != ours[2] {
                    expected[2].clone_from(&ours[2]);
                    self.applied.insert(Meant::AccessTimes);
                }
            }
            let has_tree_entry = baseline.keys().any(|(aspect, file)| {
                *aspect == Aspect::SnapshotTree && is_at_or_below(file, &path)
            });
            let is_ignored = !path.is_empty() && !has_tree_entry;
            if self.has(Meant::IgnoredDirectories) && is_ignored && theirs[..2] != ours[..2] {
                // A step in it changes the times of both, to the same.
                let names_it = |word: &&str| {
                    word.rsplit_once('/').is_some_and(|(dir, _)| dir == path) || **word == path
                };
                let is_quiet = !words.iter().any(names_it);
                let is_later = ours[..2]
                    .iter()
                    .all(|time| step_of(time).is_some_and(|step| step >= restarted));
                let last = self.before.as_ref().filter(|_| words[0] != "restart");
                let is_stable = last
                    .and_then(|[_, ours]| ours.get(&key(Aspect::Times)))
                    .and_then(|value| times_of(value))
                    .is_none_or(|last| last[..2] == ours[..2]);
                if is_quiet && is_later && is_stable {
                    expected[..2].clone_from_slice(&ours[..2]);
                    self.applied.insert(Meant::IgnoredDirectories);
                }
            }
            baseline.insert(key(Aspect::Times), times_text(&expected));
        }
    }

    /// The result of a `stat` ends with the times that a look shows as well.
    fn access_time_of_stat(&mut self, path: &str, baseline: &mut Facts, candidate: &Facts) {
        let key = (Aspect::Result, String::new());
        let split = |facts: &Facts| {
            let (rest, accessed) = facts.get(&key)?.rsplit_once(", accessed ")?;
            Some((rest.to_owned(), accessed.to_owned()))
        };
        let (Some((rest, theirs)), Some((_, ours))) = (split(baseline), split(candidate)) else {
            return;
        };
        let shown = [theirs, ours];
        if self.mode == Mode::Sparse && rest.contains("is_dir: true") {
            // This is the first look, if there was none.
            let is_new = step_of(&shown[0]).is_none_or(|theirs| Some(theirs) >= self.restarted);
            let is_kept = step_of(&shown[1]).is_none_or(|ours| Some(ours) < self.restarted);
            if is_new && is_kept && self.has(Meant::AccessTimes) {
                self.accessed
                    .entry(path.to_owned())
                    .or_insert_with(|| shown.clone());
            }
        }
        if shown[0] != shown[1] && self.accessed.get(path) == Some(&shown) {
            baseline.insert(key, format!("{rest}, accessed {}", shown[1]));
        }
    }

    /// In a sparse run, a directory of the tree that has the time of a checkout
    /// on the baseline may have a later one, which is that of the first look.
    fn times_of_brought(&mut self, words: &[&str], baseline: &mut Facts, candidate: &Facts) {
        let brought = |theirs: &Times, ours: &Times| {
            let step = step_of(&theirs[0]).unwrap_or(usize::MAX);
            let is_brought = self.checkouts.contains(&step) && theirs[0] == theirs[1];
            let is_later = ours[..2]
                .iter()
                .all(|time| step_of(time).is_some_and(|ours| ours >= step));
            if is_brought && is_later && ours[..2] != theirs[..2] {
                return Some(ours.clone());
            }
            // Its names have changed since, on both. The last access stays.
            let step = step_of(&theirs[2])?;
            let is_later = step_of(&ours[2]).is_some_and(|ours| ours >= step);
            let is_brought = self.checkouts.contains(&step) && theirs[2] != ours[2];
            (is_brought && is_later && ours[..2] == theirs[..2]).then(|| ours.clone())
        };
        let mut found = Vec::new();
        if let ["stat", _] = *words
            && let Some((rest, theirs)) = result_with_times(baseline)
            && let Some((_, ours)) = result_with_times(candidate)
            && rest.contains("is_dir: true")
            && let Some(ours) = brought(&theirs, &ours)
        {
            let key = (Aspect::Result, String::new());
            found.push((key, rest + &times_text(&ours)));
        }
        for (key, value) in baseline.iter().filter(|(key, _)| key.0 == Aspect::Times) {
            let is_dir = baseline
                .get(&(Aspect::Kind, key.1.clone()))
                .is_some_and(|kind| kind.contains("is_dir: true"));
            if let (true, Some(theirs), Some(ours)) = (
                is_dir,
                times_of(value),
                candidate.get(key).and_then(|value| times_of(value)),
            ) && let Some(ours) = brought(&theirs, &ours)
            {
                found.push((key.clone(), times_text(&ours)));
            }
        }
        if !found.is_empty() {
            self.applied.insert(Meant::TimesOfBroughtDirectories);
            baseline.extend(found);
        }
    }

    /// Notes which files got other content by the step `number`, a checkout
    /// from the first to the second of `trees`. To be called before
    /// [`Self::after`].
    pub fn checked_out(&mut self, number: usize, trees: [&Tree; 2]) {
        let [before, after] = trees.map(Tree::entries);
        let content = |entry: Option<&Entry>| match entry {
            Some(Entry::File { bytes, .. }) => Some(bytes.clone()),
            Some(Entry::Symlink { target }) => Some(target.clone().into_bytes()),
            Some(Entry::EmptyDir) | None => None,
        };
        for (path, is_removed) in self.held.values_mut() {
            *is_removed |= before.contains_key(path) && !after.contains_key(path);
        }
        for path in after.keys() {
            if content(before.get(path)) != content(after.get(path)) {
                self.written.insert(path.clone(), number);
            }
        }
    }

    /// In a sparse run, the times that nobody has seen may differ, unless one
    /// of the candidate hides a change.
    fn times_nobody_saw(
        &mut self,
        words: &[&str],
        number: usize,
        is_ok: bool,
        baseline: &mut Facts,
        candidate: &Facts,
    ) {
        match *words {
            ["commit" | "checkout" | "restart", ..] if is_ok => self.turned = number,
            ["write" | "append" | "truncate" | "create", path, ..] if is_ok => {
                self.written.insert(path.to_owned(), number);
            }
            ["rename", from, to, how] if is_ok => {
                let written = std::mem::take(&mut self.written);
                self.written = written
                    .into_iter()
                    .map(|(path, step)| (after_rename(&path, from, to, how), step))
                    .collect();
                for path in self.open.values_mut() {
                    *path = after_rename(path, from, to, how);
                }
                for path in [from, to] {
                    self.shown.retain(|shown, _| !is_at_or_below(shown, path));
                    self.unseen.retain(|shown, _| !is_at_or_below(shown, path));
                }
            }
            ["open", slot, path, _] if is_ok => {
                self.open.insert(slot.to_owned(), path.to_owned());
            }
            _ => {}
        }
        let mut found = Vec::new();
        let named = match *words {
            ["stat", path] => Some(path.to_owned()),
            ["stat-open", slot] => self.open.get(slot).cloned(),
            _ => None,
        };
        if let Some(path) = &named
            && let Some((rest, theirs)) = result_with_times(baseline)
            && let Some((_, ours)) = result_with_times(candidate)
        {
            let is_dir = rest.contains("is_dir: true");
            if self.is_unseen(path, is_dir, &theirs, &ours) {
                let key = (Aspect::Result, String::new());
                found.push((key, rest + &times_text(&ours)));
            }
            self.shown.insert(path.clone(), (number, ours));
        }
        let times = baseline.iter().filter(|(key, _)| key.0 == Aspect::Times);
        for (key, value) in times.map(|(key, value)| (key.clone(), value.clone())) {
            let is_dir = candidate
                .get(&(Aspect::Kind, key.1.clone()))
                .is_some_and(|kind| kind.contains("is_dir: true"));
            let Some(ours) = candidate.get(&key).and_then(|value| times_of(value)) else {
                continue;
            };
            if let Some(theirs) = times_of(&value)
                && self.is_unseen(&key.1, is_dir, &theirs, &ours)
            {
                found.push((key.clone(), times_text(&ours)));
            }
            // This look has seen them, too.
            self.shown.insert(key.1, (number, ours));
        }
        if !found.is_empty() {
            self.applied.insert(Meant::TimesNobodySaw);
            baseline.extend(found);
        }
    }

    fn is_unseen(&mut self, path: &str, is_dir: bool, theirs: &Times, ours: &Times) -> bool {
        let pair = [theirs.clone(), ours.clone()];
        if theirs == ours {
            return false;
        }
        if self.unseen.get(path) == Some(&pair) {
            return true;
        }
        let shown = self.shown.get(path);
        if shown.is_some_and(|(step, _)| *step >= self.turned) {
            return false;
        }
        let is_stale = if is_dir {
            shown.is_some_and(|(_, last)| last[0] == ours[0] && theirs[0] != ours[0])
        } else {
            let written = self.written.get(path).copied().unwrap_or(0);
            step_of(&ours[0]).is_none_or(|ours| ours < written)
        };
        if !is_stale {
            self.unseen.insert(path.to_owned(), pair);
        }
        !is_stale
    }

    /// The restart left the edits `left` behind, by path, as a snapshot of the
    /// baseline said just before it. `served` is what a snapshot of the
    /// candidate says after it. To be called before [`Self::after`].
    pub fn restarted_with(
        &mut self,
        left: &BTreeMap<String, Change>,
        served: &BTreeMap<String, Change>,
        baseline: &mut Facts,
        candidate: &Facts,
    ) {
        if served != left {
            let wrong = format!("the edits left were {left:?}, the start serves {served:?}");
            baseline.insert((Aspect::Failure, "edits".to_owned()), wrong);
            return;
        }
        // Status 3 says that changes are left, and only that.
        let result = candidate.get(&(Aspect::Result, String::new()));
        let says_left = result.is_some_and(|said| *said == format!("ok {:?}", Exit::Code(3)));
        if says_left == left.is_empty() {
            let wrong = format!("the stop said {result:?} with the edits {left:?}");
            baseline.insert((Aspect::Failure, "status".to_owned()), wrong);
        }
        if left.is_empty() {
            // The snapshot for `left` has judged those of the baseline only.
            let unchecked = format!("ok {:?}", Exit::Unchecked);
            if !self.is_judged && result == Some(&unchecked) {
                baseline.insert((Aspect::Result, String::new()), unchecked);
            }
            return;
        }
        self.applied.insert(Meant::EditsKept);
        let Some([_, before]) = self.before.clone().filter(|_| self.mode == Mode::EveryStep) else {
            return;
        };
        for path in left.keys() {
            let key = |aspect| (aspect, path.clone());
            for aspect in [Aspect::Kind, Aspect::Mode, Aspect::Size] {
                if let Some(shown) = before.get(&key(aspect)) {
                    baseline.insert(key(aspect), shown.clone());
                }
            }
            for aspect in [
                Aspect::Content,
                Aspect::SnapshotChange,
                Aspect::SnapshotTree,
            ] {
                let shown = before.get(&key(aspect)).cloned();
                self.expect(Meant::EditsKept, baseline, key(aspect), shown);
            }
            // The time of the edit stays, as a build goes by it. The last
            // access is not recorded. The change of the status is that of the
            // bytes file, which an `fsync` moves, too: not before the edit.
            let shown = |facts: &Facts| {
                facts
                    .get(&key(Aspect::Times))
                    .and_then(|value| times_of(value))
            };
            if let (Some([modified, edited, _]), Some([_, changed, accessed])) =
                (shown(&before), shown(candidate))
            {
                let is_later = step_of(&changed) >= step_of(&edited);
                let changed = if is_later { changed } else { edited };
                let expected = times_text(&[modified, changed, accessed]);
                baseline.insert(key(Aspect::Times), expected);
            }
        }
        let announced = "changed: true, announced: true".to_owned();
        baseline.insert((Aspect::Dirty, String::new()), announced);
    }

    /// As [`Self::restarted_with`], for a sequence that may leave any change
    /// behind. `start` says what has to be `served`, as a change. `ignored` are
    /// those of `start.may_be_ignored` that are there and no change. `lost` are
    /// the paths of `start.set_aside` whose content is in no `lost-*` of the
    /// candidate.
    pub fn restarted(
        &mut self,
        left: &BTreeMap<String, Change>,
        start: &Start,
        [served, ignored]: [&BTreeMap<String, Change>; 2],
        lost: &[String],
        baseline: &mut Facts,
        candidate: &Facts,
    ) {
        let mut wrong = |what: &str, why: String| {
            baseline.insert((Aspect::Failure, what.to_owned()), why);
        };
        if !lost.is_empty() {
            wrong("lost", format!("neither served nor in lost-*: {lost:?}"));
        }
        let mut wanted = start.served.clone();
        let is_missing =
            |path: &&String| !served.contains_key(*path) && !ignored.contains_key(*path);
        let undone = start.undone(start.served.keys().filter(is_missing));
        wanted.retain(|path, _| {
            served.contains_key(path) || !(ignored.contains_key(path) || undone.contains(path))
        });
        if *served != wanted {
            let paths: BTreeSet<_> = wanted.keys().chain(served.keys()).collect();
            let why: Vec<_> = (paths.into_iter())
                .filter(|path| wanted.get(*path) != served.get(*path))
                .map(|path| {
                    let [has_to, does] = [&wanted, served].map(|it| described(it.get(path)));
                    let other = if has_to == does {
                        " with other content"
                    } else {
                        ""
                    };
                    format!("{path:?}: has to serve {has_to}, serves {does}{other}")
                })
                .collect();
            wrong("edits", format!("after the start, {}", why.join("; ")));
            return;
        }
        // Status 3 says that changes are left, and only that.
        let result = candidate.get(&(Aspect::Result, String::new()));
        let says_left = result.is_some_and(|said| *said == format!("ok {:?}", Exit::Code(3)));
        if says_left == left.is_empty() {
            wrong("status", format!("the stop said {result:?} with {left:?}"));
        }
        if left.is_empty() {
            // The snapshot for `left` has judged those of the baseline only.
            let unchecked = format!("ok {:?}", Exit::Unchecked);
            if !self.is_judged && result == Some(&unchecked) {
                baseline.insert((Aspect::Result, String::new()), unchecked);
            }
        }
        if !ignored.is_empty() {
            self.applied.insert(Meant::ChangesIgnoredAgain);
        }
        for change in served.values() {
            self.applied.insert(match change {
                Change::Symlink { .. } => Meant::SymlinksKept,
                _ => Meant::ChangesKept,
            });
        }
        let Some([_, before]) = self.before.clone().filter(|_| self.mode == Mode::EveryStep) else {
            return;
        };
        for path in ignored.keys() {
            for dir in above(path) {
                if !baseline.contains_key(&(Aspect::Kind, dir.to_owned())) {
                    self.shown_before(dir, &before, baseline, candidate);
                }
            }
            self.shown_before(path, &before, baseline, candidate);
        }
        if served.is_empty() {
            return;
        }
        for (path, change) in served {
            let meant = match change {
                Change::Symlink { .. } => Meant::SymlinksKept,
                _ => Meant::ChangesKept,
            };
            for dir in above(path) {
                if !baseline.contains_key(&(Aspect::Kind, dir.to_owned())) {
                    self.shown_before(dir, &before, baseline, candidate);
                }
            }
            self.shown_before(path, &before, baseline, candidate);
            for aspect in [Aspect::SnapshotChange, Aspect::SnapshotTree] {
                let key = (aspect, path.clone());
                let shown = before.get(&key).cloned();
                let is_as_committed =
                    as_entry(change).as_ref() == self.committed.entries().get(path);
                if is_as_committed && aspect == Aspect::SnapshotTree {
                    continue;
                }
                self.expect(meant, baseline, key, shown);
            }
        }
        let announced = "changed: true, announced: true".to_owned();
        baseline.insert((Aspect::Dirty, String::new()), announced);
    }

    /// Expects at `path` what it showed `before` a restart. The access time is
    /// not recorded, and the change of the status is that of the bytes file.
    fn shown_before(&self, path: &str, before: &Facts, baseline: &mut Facts, candidate: &Facts) {
        let key = |aspect| (aspect, path.to_owned());
        for aspect in [
            Aspect::Kind,
            Aspect::Mode,
            Aspect::Owner,
            Aspect::Size,
            Aspect::Content,
            Aspect::LinkCount,
        ] {
            match before.get(&key(aspect)) {
                Some(shown) => baseline.insert(key(aspect), shown.clone()),
                None => baseline.remove(&key(aspect)),
            };
        }
        let name = |path: &str| format!("first seen at {path:?} after \"restart\"");
        baseline.insert(key(Aspect::Identity), name(path));
        if before
            .get(&key(Aspect::Kind))
            .is_some_and(|kind| kind.contains("is_dir: true"))
        {
            let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            for (dot, dir) in [(".", path), ("..", parent)] {
                let key = (Aspect::Identity, format!("{path}/{dot}"));
                baseline.insert(key, name(dir));
            }
        }
        let shown = |facts: &Facts| {
            facts
                .get(&key(Aspect::Times))
                .and_then(|value| times_of(value))
        };
        if let (Some([modified, edited, _]), Some([_, changed, accessed])) =
            (shown(before), shown(candidate))
        {
            let is_later = step_of(&changed) >= step_of(&edited);
            let changed = if is_later { changed } else { edited };
            baseline.insert(
                key(Aspect::Times),
                times_text(&[modified, changed, accessed]),
            );
        }
    }
}

/// Where `path` is after a rename.
pub fn after_rename(path: &str, from: &str, to: &str, how: &str) -> String {
    if is_at_or_below(path, from) {
        format!("{to}{}", &path[from.len()..])
    } else if how == "exchange" && is_at_or_below(path, to) {
        format!("{from}{}", &path[to.len()..])
    } else {
        path.to_owned()
    }
}

/// The result of a `stat`, up to its times.
pub fn result_with_times(facts: &Facts) -> Option<(String, Times)> {
    let result = facts.get(&(Aspect::Result, String::new()))?;
    let start = result.find("modified ")?;
    let times = times_of(&result[start..])?;
    Some((result[..start].to_owned(), times))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &[Meant] = &[
        Meant::TimesOfRenamed,
        Meant::EditsKept,
        Meant::AccessTimes,
        Meant::IgnoredDirectories,
        Meant::TimeOfRoot,
    ];
    const FILE: &str = "FileType { is_file: true, is_dir: false }";
    const DIR: &str = "FileType { is_file: false, is_dir: true }";

    fn facts(entries: &[(Aspect, &str, &str)]) -> Facts {
        entries
            .iter()
            .map(|(aspect, path, value)| ((*aspect, (*path).to_owned()), (*value).to_owned()))
            .collect()
    }

    fn times(steps: [usize; 3]) -> String {
        times_text(&steps.map(|step| format!("during step {step}")))
    }

    fn differ(baseline: &Facts, candidate: &Facts) -> bool {
        baseline != candidate || baseline.keys().any(|key| key.0 == Aspect::Failure)
    }

    fn of_result(result: &str) -> Facts {
        facts(&[(Aspect::Result, "", result)])
    }

    /// Whether a run fails in which the root showed `before` on the two sides,
    /// and `after` once `step` was made.
    fn root_fails(step: &str, before: [&str; 2], after: [&str; 2]) -> bool {
        let mut run = Expected::new(ALL, Mode::EveryStep);
        let of = |time: &str| {
            let times = times_text(&[time, time, "during step 1"].map(str::to_owned));
            facts(&[
                (Aspect::Result, "", "ok"),
                (Aspect::Kind, "", DIR),
                (Aspect::Times, "", &times),
            ])
        };
        run.after("observe", 1, &mut of(before[0]), &of(before[1]));
        let (mut theirs, ours) = (of(after[0]), of(after[1]));
        run.after(step, 2, &mut theirs, &ours);
        let is_equal = !differ(&theirs, &ours);
        // It stands until something changes.
        let mut later = of(after[0]);
        run.after("observe", 3, &mut later, &ours);
        assert_eq!(!differ(&later, &ours), is_equal);
        !is_equal
    }

    #[test]
    fn only_the_root_time_from_before_a_restart_may_stand_for_the_lost_one() {
        let [first, second] = ["during step 1", "during step 2"];
        assert!(!root_fails("restart", [first, first], [NEVER, first]));
        // The time of the start, or another one than before.
        assert!(root_fails("restart", [first, first], [NEVER, second]));
        assert!(root_fails("restart", [second, second], [NEVER, first]));
        // The candidate loses it, too, or alone.
        assert!(!root_fails("restart", [first, first], [NEVER, NEVER]));
        assert!(root_fails("restart", [first, first], [first, NEVER]));
        // The two did not agree before.
        assert!(root_fails("restart", [NEVER, first], [NEVER, first]));
        // The default one shows another time than 0.
        assert!(root_fails("restart", [first, first], [second, first]));
        assert!(root_fails("commit", [first, first], [NEVER, first]));
    }

    #[test]
    fn in_a_sparse_run_the_root_time_is_that_of_the_last_changed_name() {
        let fails = |steps: &[&str], shown: usize| {
            let mut run = Expected::new(ALL, Mode::Sparse);
            let quiet = of_result("ok");
            for (at, step) in steps.iter().enumerate() {
                run.after(step, at + 1, &mut quiet.clone(), &quiet);
            }
            let of = |time: &str| {
                let times = times_text(&[time, time, "during step 1"].map(str::to_owned));
                facts(&[(Aspect::Kind, "", DIR), (Aspect::Times, "", &times)])
            };
            let mut theirs = of(NEVER);
            let ours = of(&format!("during step {shown}"));
            run.after("observe", steps.len() + 1, &mut theirs, &ours);
            differ(&theirs, &ours)
        };
        assert!(!fails(&["mkdir target 0755", "commit", "restart"], 1));
        let steps = ["mkdir target 0755", "mkdir src/new 0755", "restart"];
        assert!(!fails(&steps, 1));
        assert!(fails(&steps, 2));
        assert!(fails(&steps, 3));
        // An old time hides the second change.
        let steps = ["mkdir target 0755", "rename src/a b plain", "restart"];
        assert!(!fails(&steps, 2));
        assert!(fails(&steps, 1));
        let steps = ["mkdir target 0755", "checkout 1", "restart"];
        assert!(fails(&steps, 1));
        assert!(fails(&["mkdir target 0755", "commit"], 1));
    }

    #[test]
    fn the_lost_time_of_the_root_ends_with_the_next_change() {
        let mut run = Expected::new(ALL, Mode::EveryStep);
        let of = |time: &str| {
            let times = times_text(&[time, time, "during step 1"].map(str::to_owned));
            let shown = [
                (Aspect::Result, "", "ok"),
                (Aspect::Kind, "", DIR),
                (Aspect::Times, "", times.as_str()),
            ];
            facts(&shown)
        };
        let [first, third] = ["during step 1", "during step 3"].map(of);
        run.after("observe", 1, &mut first.clone(), &first);
        run.after("restart", 2, &mut of(NEVER), &first);
        let mut again = of(NEVER);
        run.after("restart", 3, &mut again, &first);
        assert!(!differ(&again, &first));
        let mut moved = of(NEVER);
        run.clone().after("restart", 4, &mut moved, &third);
        assert!(differ(&moved, &third));
        run.after("mkdir target", 3, &mut third.clone(), &third);
        let mut lost_again = of(NEVER);
        run.after("observe", 4, &mut lost_again, &first);
        assert!(differ(&lost_again, &first));
    }

    /// Whether a sparse run fails in which `step` is the second one, and the
    /// first look, a `stat` in the third, shows these times of `what`.
    fn first_look_fails(step: &str, what: &str, theirs: [usize; 3], ours: [usize; 3]) -> bool {
        let meant = &[Meant::AccessTimes, Meant::TimesOfBroughtDirectories];
        let mut run = Expected::new(meant, Mode::Sparse);
        let quiet = of_result("ok");
        run.after(step, 2, &mut quiet.clone(), &quiet);
        let of = |steps| of_result(&format!("ok {what} {}", times(steps)));
        let (mut theirs, ours) = (of(theirs), of(ours));
        run.after("stat src", 3, &mut theirs, &ours);
        differ(&theirs, &ours)
    }

    #[test]
    fn a_directory_that_a_checkout_brought_may_have_the_time_of_the_first_look() {
        assert!(!first_look_fails("checkout 1", DIR, [2; 3], [3; 3]));
        // Not one from before the checkout, not without one, and no file.
        assert!(first_look_fails("checkout 1", DIR, [2; 3], [1; 3]));
        assert!(first_look_fails("commit", DIR, [2; 3], [3; 3]));
        assert!(first_look_fails("checkout 1", DIR, [1; 3], [3; 3]));
        assert!(first_look_fails("checkout 1", FILE, [2; 3], [3; 3]));
    }

    #[test]
    fn the_first_look_after_a_restart_may_be_a_stat() {
        assert!(!first_look_fails("restart", DIR, [1, 1, 3], [1, 1, 1]));
        // Only ours keeps the time, and only the one of the last access.
        assert!(first_look_fails("restart", DIR, [1, 1, 1], [1, 1, 3]));
        assert!(first_look_fails("restart", DIR, [1, 1, 3], [1, 1, 2]));
        assert!(first_look_fails("restart", DIR, [3, 3, 3], [1, 1, 1]));
        assert!(first_look_fails("restart", FILE, [1, 1, 3], [1, 1, 1]));
        assert!(first_look_fails("commit", DIR, [1, 1, 3], [1, 1, 1]));
    }

    /// Whether the run fails if `x.env` shows these times on the two sides
    /// after the rename of `f`, which showed 1, 2 and 3.
    fn rename_fails(is_changed: bool, theirs: [usize; 3], ours: [usize; 3]) -> bool {
        let mut run = Expected::new(ALL, Mode::EveryStep);
        let mut before = facts(&[
            (Aspect::Result, "", "ok"),
            (Aspect::Kind, "f", FILE),
            (Aspect::SnapshotTree, "f", "3 bytes"),
            (Aspect::Times, "f", &times([1, 2, 3])),
        ]);
        if is_changed {
            before.insert((Aspect::SnapshotChange, "f".to_owned()), "3".to_owned());
        }
        run.after("observe", 3, &mut before.clone(), &before);
        let after = |shown| {
            facts(&[
                (Aspect::Result, "", "ok "),
                (Aspect::Kind, "x.env", FILE),
                (Aspect::Times, "x.env", &times(shown)),
            ])
        };
        let (mut theirs, ours) = (after(theirs), after(ours));
        run.after("rename f x.env plain", 4, &mut theirs, &ours);
        differ(&theirs, &ours)
    }

    #[test]
    fn only_an_unchanged_file_keeps_exactly_its_times() {
        assert!(!rename_fails(false, [4, 4, 4], [1, 2, 3]));
        for ours in [[4, 4, 4], [1, 2, 4], [1, 3, 3], [0, 2, 3]] {
            assert!(rename_fails(false, [4, 4, 4], ours), "{ours:?}");
        }
        assert!(rename_fails(true, [4, 4, 4], [1, 2, 3]));
        // The default one keeps them as well: no difference any more.
        assert!(rename_fails(false, [1, 2, 3], [1, 2, 3]));
    }

    #[test]
    fn an_edit_that_was_left_is_the_only_difference() {
        let shown = |content: &str, change: Option<&str>, other: &str| {
            let mut facts = facts(&[
                (Aspect::Result, "", "ok Code(3)"),
                (Aspect::Kind, "f", FILE),
                (Aspect::Content, "f", content),
                (Aspect::Content, "g", other),
                (Aspect::SnapshotTree, "f", change.unwrap_or("old")),
                (Aspect::Times, "f", &times([2, 2, 2])),
                (Aspect::Dirty, "", "changed: true, announced: true"),
            ]);
            if let Some(change) = change {
                facts.insert((Aspect::SnapshotChange, "f".to_owned()), change.to_owned());
            }
            facts
        };
        let edits = |bytes: &str| BTreeMap::from([("f".to_owned(), Change::file(bytes))]);
        for (theirs, ours, served, expected) in [
            (("old", None), ("new", Some("new"), "g"), "new", false),
            (("old", None), ("new", Some("new"), "h"), "new", true),
            (("old", None), ("old", None, "g"), "new", true),
            (("old", None), ("new", Some("new"), "g"), "other", true),
            // The default one serves it as well: no difference any more.
            (("new", Some("new")), ("new", Some("new"), "g"), "new", true),
        ] {
            let mut run = Expected::new(ALL, Mode::EveryStep);
            let before = shown("new", Some("new"), "g");
            run.after("write f 3 1", 2, &mut before.clone(), &before);
            let mut theirs = shown(theirs.0, theirs.1, "g");
            let ours = shown(ours.0, ours.1, ours.2);
            run.restarted_with(&edits("new"), &edits(served), &mut theirs, &ours);
            assert_eq!(differ(&theirs, &ours), expected, "{theirs:?} {ours:?}");
        }
        // A stop says so too if no snapshot has judged the ignored files since
        // the last checkout, but only then.
        for (steps, expected) in [
            (&["commit"][..], false),
            (&["checkout 1", "write f 3 1"], false),
            (&["commit", "snapshot"], true),
            (&[], true),
        ] {
            let mut run = Expected::new(ALL, Mode::Sparse);
            for step in steps {
                run.after(step, 1, &mut of_result("ok"), &of_result("ok"));
            }
            let mut theirs = of_result("ok Code(0)");
            let ours = of_result("ok Unchecked");
            run.restarted_with(&BTreeMap::new(), &BTreeMap::new(), &mut theirs, &ours);
            assert_eq!(differ(&theirs, &ours), expected, "{steps:?}");
        }
        // Status 3 needs a reason.
        let mut run = Expected::new(ALL, Mode::Sparse);
        for (exit, expected) in [("ok Code(0)", false), ("ok Code(3)", true)] {
            let (mut theirs, ours) = (of_result(exit), of_result(exit));
            run.restarted_with(&BTreeMap::new(), &BTreeMap::new(), &mut theirs, &ours);
            assert_eq!(differ(&theirs, &ours), expected, "{exit}");
        }
    }

    #[test]
    fn after_a_restart_only_the_times_that_nobody_kept_may_differ() {
        let shown = |kind: &str, is_ignored: bool, steps| {
            let mut facts = facts(&[
                (Aspect::Result, "", "ok"),
                (Aspect::Kind, "d", kind),
                (Aspect::Times, "d", &times(steps)),
            ]);
            if !is_ignored {
                facts.insert((Aspect::SnapshotTree, "d/f".to_owned()), "f".to_owned());
            }
            facts
        };
        // What it is, whether it is ignored, the step after the restart, and
        // the times on both then.
        for (kind, is_ignored, step, theirs, ours, expected) in [
            (DIR, false, "stat x", [1, 1, 5], [1, 1, 1], false),
            (DIR, false, "stat x", [1, 1, 6], [1, 1, 1], true),
            (DIR, false, "stat x", [1, 1, 5], [1, 1, 6], true),
            (DIR, false, "stat x", [1, 1, 6], [1, 1, 6], false),
            (DIR, false, "stat x", [1, 5, 5], [1, 1, 1], true),
            (FILE, false, "stat x", [1, 1, 5], [1, 1, 1], true),
            (DIR, true, "stat x", [6, 6, 5], [5, 5, 5], false),
            // From before the restart, or another one than at the last look.
            (DIR, true, "stat x", [6, 6, 5], [4, 4, 5], true),
            (DIR, true, "stat x", [5, 5, 5], [6, 6, 5], true),
            (DIR, true, "create d/n 0644", [6, 6, 5], [5, 5, 5], true),
        ] {
            let mut run = Expected::new(ALL, Mode::EveryStep);
            let ours_at_first = if is_ignored { [5, 5, 5] } else { [1, 1, 1] };
            let mut start = shown(kind, is_ignored, [ours_at_first[0], ours_at_first[1], 5]);
            let ours_at_first = shown(kind, is_ignored, ours_at_first);
            run.after("restart", 5, &mut start, &ours_at_first);
            let mut theirs = shown(kind, is_ignored, theirs);
            let ours = shown(kind, is_ignored, ours);
            run.after(step, 6, &mut theirs, &ours);
            assert_eq!(
                differ(&theirs, &ours),
                expected,
                "{step} {theirs:?} {ours:?}"
            );
        }
    }

    #[test]
    fn without_any_nothing_is_changed() {
        let mut run = Expected::new(&[], Mode::EveryStep);
        let (theirs, ours) = (of_result("ok 1 links,"), of_result("ok 0 links,"));
        for step in ["open s0 f r", "checkout 1", "stat-open s0", "restart"] {
            let mut seen = theirs.clone();
            run.after(step, 1, &mut seen, &ours);
            assert_eq!(seen, theirs, "{step}");
        }
        assert!(run.applied().is_empty());
    }

    #[test]
    fn a_time_that_hides_a_change_is_never_taken_for_unseen() {
        let shown = |kind: &str, steps| {
            facts(&[
                (Aspect::Result, "", "ok"),
                (Aspect::Kind, "x", kind),
                (Aspect::Times, "x", &times(steps)),
            ])
        };
        let stat =
            |is_dir: bool, steps| of_result(&format!("ok is_dir: {is_dir} {}", times(steps)));
        // What it is, the steps before, whether somebody saw the first times,
        // and the times of ours at the end.
        for (kind, steps, is_seen, ours, expected) in [
            (FILE, &["checkout 1"][..], false, [1, 1, 1], false),
            (FILE, &["write x 1 1", "checkout 1"], false, [1, 1, 1], true),
            (FILE, &[], true, [1, 1, 1], true),
            (
                DIR,
                &["create x/n 0644", "restart"],
                false,
                [1, 1, 1],
                false,
            ),
            (DIR, &["create x/n 0644", "restart"], true, [1, 1, 1], true),
        ] {
            let mut run = Expected::new(&[Meant::TimesNobodySaw], Mode::Sparse);
            if is_seen {
                let seen = stat(kind == DIR, [1, 1, 1]);
                run.after("stat x", 1, &mut seen.clone(), &seen);
            }
            for (index, step) in steps.iter().enumerate() {
                run.after(step, 2 + index, &mut of_result("ok"), &of_result("ok"));
            }
            let (mut theirs, ours) = (shown(kind, [9, 9, 9]), shown(kind, ours));
            run.after("observe", 9, &mut theirs, &ours);
            assert_eq!(
                differ(&theirs, &ours),
                expected,
                "{kind} {steps:?} {is_seen}"
            );
        }
    }

    /// A directory that shows the time that a look at all has seen, although a
    /// name in it changed since.
    #[test]
    fn a_look_at_all_has_seen_the_times() {
        let shown = |steps| {
            facts(&[
                (Aspect::Result, "", "ok"),
                (Aspect::Kind, "x", DIR),
                (Aspect::Times, "x", &times(steps)),
            ])
        };
        for (ours, expected) in [([1, 1, 1], true), ([5, 5, 5], false)] {
            let mut run = Expected::new(&[Meant::TimesNobodySaw], Mode::Sparse);
            let seen = shown([1, 1, 1]);
            run.after("observe", 1, &mut seen.clone(), &seen);
            for (step, number) in [("create x/n 0644", 2), ("restart", 3)] {
                run.after(step, number, &mut of_result("ok"), &of_result("ok"));
            }
            let (mut theirs, ours) = (shown([9, 9, 9]), shown(ours));
            run.after("observe", 9, &mut theirs, &ours);
            assert_eq!(differ(&theirs, &ours), expected, "{ours:?}");
        }
    }

    #[test]
    fn a_checkout_that_changes_a_file_ends_its_old_time() {
        // The step from which on the candidate may show a time.
        for (content, first) in [("old", 1), ("new", 2)] {
            for ours in [1, 2] {
                let mut run = Expected::new(&[Meant::TimesNobodySaw], Mode::Sparse);
                let tree = |text| Tree::new().file("x", text);
                run.after("open s0 x r", 1, &mut of_result("ok"), &of_result("ok"));
                run.checked_out(2, [&tree("old"), &tree(content)]);
                run.after("checkout 1", 2, &mut of_result("ok"), &of_result("ok"));
                let shown = |step| of_result(&format!("ok {FILE} {}", times([step; 3])));
                let (mut theirs, ours_shown) = (shown(3), shown(ours));
                run.after("stat-open s0", 3, &mut theirs, &ours_shown);
                assert_eq!(
                    differ(&theirs, &ours_shown),
                    ours < first,
                    "{content} {ours}"
                );
            }
        }
    }

    #[test]
    fn a_start_has_to_serve_every_edit_that_has_a_place() {
        let committed = Tree::new()
            .file("a", "alpha")
            .file("d/x", "x")
            .symlink("link", "a");
        let then = committed
            .clone()
            .without("d")
            .file("moved/x", "x")
            .file("a", "new");
        let of = |bytes: &str| Change::file(bytes);
        let left = BTreeMap::from(
            [
                ("a", of("new")),
                ("a2/f", of("f")),
                ("d", of("a file")),
                ("d2", Change::tree("id")),
                ("gone", Change::Deleted),
                ("link", of("a file, too")),
                ("link2", Change::symlink("a")),
                ("moved/x", of("x")),
                ("a/f", of("below a file")),
                ("d/x", Change::symlink("over a file")),
            ]
            .map(|(path, change)| (path.to_owned(), change)),
        );
        let start = Start::after(&left, &committed, &then);
        let served: Vec<_> = start.served.keys().map(String::as_str).collect();
        assert_eq!(served, ["a", "a2/f", "link", "link2", "moved/x"]);
        let aside: Vec<_> = start.set_aside.keys().map(String::as_str).collect();
        assert_eq!(aside, ["a/f", "d", "d/x"]);
        // The committed `d/x` is there again, and `link` is not gone.
        assert_eq!(start.may_be_undone, BTreeSet::from(["moved/x".to_owned()]));
    }

    #[test]
    fn only_what_is_ignored_in_the_place_of_a_name_is_not_judged_in_lost() {
        let committed = Tree::new().file("src/lib.rs", "lib").symlink("link", "src");
        for path in ["src/lib.rs/x.env", "link/target/o"] {
            assert!(is_unjudged_in_lost(&committed, path), "{path}");
        }
        for path in [
            // Not ignored: a snapshot reports it.
            "src/lib.rs/f",
            // Ignored, but it takes no place.
            "src/x.env",
            "src/lib.rs",
            // What belongs to no path.
            "lost-1/overlay/1",
        ] {
            assert!(!is_unjudged_in_lost(&committed, path), "{path}");
        }
    }

    /// Whether a restart fails that leaves a new file `d/f`, a new symlink and
    /// a moved file behind, and after which the candidate serves `served`.
    fn restart_fails(served: &[&str], lost: &[&str], exit: &str, is_shown: bool) -> bool {
        let committed = Tree::new().file("a", "alpha");
        let then = Tree::new().file("b", "alpha").file("d/f", "new");
        let left = BTreeMap::from([
            ("a".to_owned(), Change::Deleted),
            ("b".to_owned(), Change::file("alpha")),
            ("d/f".to_owned(), Change::file("new")),
            ("l".to_owned(), Change::symlink("a")),
        ]);
        let start = Start::after(&left, &committed, &then);
        let served: BTreeMap<_, _> = served
            .iter()
            .map(|path| ((*path).to_owned(), left[*path].clone()))
            .collect();
        let mut run = Expected::new(FULL_ONES, Mode::EveryStep);
        let new = [
            (Aspect::Kind, "d", DIR),
            (Aspect::Kind, "d/f", FILE),
            (Aspect::Content, "d/f", "new"),
            (Aspect::SnapshotChange, "d/f", "new"),
            (Aspect::SnapshotTree, "d/f", "new"),
            (Aspect::Kind, "l", "a symlink"),
            (Aspect::Content, "l", "a"),
            (Aspect::SnapshotChange, "l", "a"),
            (Aspect::SnapshotTree, "l", "a"),
        ];
        let mut before = facts(&new);
        before.insert((Aspect::Result, String::new()), "ok".to_owned());
        run.after("observe", 1, &mut before.clone(), &before);
        let mut ours = of_result(exit);
        if is_shown {
            ours.extend(facts(&new));
            let name = |path: &str| format!("first seen at {path:?} after \"restart\"");
            for (at, path) in [
                ("d", "d"),
                ("d/f", "d/f"),
                ("l", "l"),
                ("d/.", "d"),
                ("d/..", ""),
            ] {
                ours.insert((Aspect::Identity, at.to_owned()), name(path));
            }
            let announced = "changed: true, announced: true".to_owned();
            ours.insert((Aspect::Dirty, String::new()), announced);
        }
        let lost: Vec<_> = lost.iter().map(|path| (*path).to_owned()).collect();
        let mut theirs = of_result(exit);
        run.restarted(
            &left,
            &start,
            [&served, &BTreeMap::new()],
            &lost,
            &mut theirs,
            &ours,
        );
        differ(&theirs, &ours)
    }

    /// Two new files have the content of the one file that is gone. A rename
    /// that was undone explains that one of them is not served, not both.
    #[test]
    fn a_file_that_is_gone_excuses_one_file_with_its_content() {
        let committed = Tree::new().file("a", "alpha");
        let then = Tree::new().file("b", "alpha").file("c", "alpha");
        let left = BTreeMap::from([
            ("a".to_owned(), Change::Deleted),
            ("b".to_owned(), Change::file("alpha")),
            ("c".to_owned(), Change::file("alpha")),
        ]);
        let start = Start::after(&left, &committed, &then);
        let fails = |served: &[&str]| {
            let served: BTreeMap<_, _> = served
                .iter()
                .map(|path| ((*path).to_owned(), left[*path].clone()))
                .collect();
            let mut theirs = of_result("ok Code(3)");
            let ours = theirs.clone();
            Expected::new(FULL_ONES, Mode::Sparse).restarted(
                &left,
                &start,
                [&served, &BTreeMap::new()],
                &[],
                &mut theirs,
                &ours,
            );
            differ(&theirs, &ours)
        };
        assert!(!fails(&["b", "c"]));
        assert!(!fails(&["b"]));
        assert!(!fails(&["c"]));
        assert!(fails(&[]));
    }

    #[test]
    fn the_message_says_how_a_served_file_differs() {
        let file = |bytes: &str, executable| Change::File {
            bytes: bytes.into(),
            executable,
        };
        let left = BTreeMap::from([("f".to_owned(), file("new", true))]);
        let start = Start::after(&left, &Tree::new(), &Tree::new());
        for (served, expected) in [
            (file("new", false), "a file (size 3, not executable)"),
            (file("longer", true), "a file (size 6, executable)"),
            (
                file("old", true),
                "a file (size 3, executable) with other content",
            ),
            (Change::symlink("a"), "a symlink to \"a\""),
        ] {
            let served = BTreeMap::from([("f".to_owned(), served)]);
            let mut theirs = of_result("ok Code(3)");
            let ours = theirs.clone();
            Expected::new(FULL_ONES, Mode::Sparse).restarted(
                &left,
                &start,
                [&served, &BTreeMap::new()],
                &[],
                &mut theirs,
                &ours,
            );
            let said = &theirs[&(Aspect::Failure, "edits".to_owned())];
            let expected = format!(
                "after the start, \"f\": has to serve a file (size 3, executable), serves \
                 {expected}"
            );
            assert_eq!(*said, expected);
        }
    }

    const FULL_ONES: &[Meant] = &[Meant::ChangesKept, Meant::SymlinksKept];

    #[test]
    fn an_edit_that_a_restart_loses_or_hides_fails() {
        let code = "ok Code(3)";
        assert!(!restart_fails(&["d/f", "l"], &[], code, true));
        // A write is gone.
        assert!(restart_fails(&["l"], &[], code, true));
        assert!(restart_fails(&["d/f"], &[], code, true));
        assert!(restart_fails(&["d/f", "l"], &["x"], code, true));
        // It is a change, but not in the mount.
        assert!(restart_fails(&["d/f", "l"], &[], code, false));
        // The stop said nothing of it.
        assert!(restart_fails(&["d/f", "l"], &[], "ok Code(0)", true));
    }

    #[test]
    fn only_an_exchange_of_what_a_crash_would_mix_up_may_be_refused() {
        let committed = Tree::new()
            .file("a", "alpha")
            .file("b", "beta")
            .file("d/x", "x")
            .file("e/x", "y");
        let then = committed.clone().file("b", "edited").file("new", "new");
        let left = BTreeMap::from([
            ("b".to_owned(), Change::file("edited")),
            ("new".to_owned(), Change::file("new")),
        ]);
        let file = || Node::file(0o644, "");
        let mut there: BTreeMap<String, Node> = ["a", "b", "new", "x.env", "d/x", "e/x"]
            .map(|path| (path.to_owned(), file()))
            .into();
        for dir in ["d", "e", "target"] {
            there.insert(dir.to_owned(), Node::dir(0o755));
        }
        let may = |one, other, there: &BTreeMap<String, Node>| {
            let there = there
                .iter()
                .filter(|(path, _)| is_at_or_below(path, one) || is_at_or_below(path, other))
                .map(|(path, node)| (path.clone(), node.clone()))
                .collect();
            may_refuse_exchange([one, other], &left, &committed, &then, &there)
                && may_refuse_exchange([other, one], &left, &committed, &then, &there)
        };
        for (one, other) in [
            ("a", "b"),
            ("a", "new"),
            ("a", "x.env"),
            ("d", "target"),
            ("d", "b"),
        ] {
            assert!(may(one, other, &there), "{one} {other}");
        }
        for (one, other) in [
            ("b", "new"),
            ("b", "x.env"),
            ("a", "d"),
            ("d", "e"),
            ("new", "target"),
        ] {
            assert!(!may(one, other, &there), "{one} {other}");
        }
        there.insert("e/x.env".to_owned(), file());
        assert!(may("d", "e", &there));
    }

    #[test]
    fn only_what_a_checkout_removed_may_have_no_link() {
        let fails = |is_removed: bool, ours: &str| {
            let mut run = Expected::new(&[Meant::LinksOfRemoved], Mode::Sparse);
            run.after("open s0 f r", 1, &mut of_result("ok "), &of_result("ok "));
            let before = Tree::new().file("f", "text");
            let after = if is_removed {
                Tree::new()
            } else {
                before.clone()
            };
            run.checked_out(2, [&before, &after]);
            let mut theirs = of_result("ok 4 bytes, 1 links, x");
            let ours = of_result(ours);
            run.after("stat-open s0", 3, &mut theirs, &ours);
            differ(&theirs, &ours)
        };
        assert!(!fails(true, "ok 4 bytes, 0 links, x"));
        assert!(!fails(true, "ok 4 bytes, 1 links, x"));
        assert!(fails(true, "ok 5 bytes, 0 links, x"));
        assert!(fails(false, "ok 4 bytes, 0 links, x"));
    }
}
