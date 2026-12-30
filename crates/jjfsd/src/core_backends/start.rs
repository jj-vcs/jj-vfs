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

//! Whether an earlier jjfsd left a change that jj-daemon must hear of.
//!
//! * **By the records alone.** The index names every file that was left. Each
//!   is judged by the tree and the rules, without listing a directory of the
//!   mount or making a node. So this holds up no program, no checkout and no
//!   settings, and decides nothing for the snapshot that may follow.
//! * **From the top.** What is in an ignored directory that the tree lacks is
//!   ignored with it, however much it is.
//! * **In doubt it announces.** An announcement too many costs a snapshot; one
//!   that is missing hides a change. So does whatever fails, panics or takes
//!   too long, and rules or a tree that go on changing meanwhile.
//! * **It tells the user, too,** if files of an earlier jjfsd are back.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Bound;
use std::sync::Arc;
use std::time::Duration;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use jj_lib::gitignore::GitIgnoreFile;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::workspace::RequestSource;
use super::workspace::Workspace;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::classify::is_aside;
use crate::ignore::chain_directory;
use crate::ignore::entry_matches;
use crate::name_rules::Restored;
use crate::name_rules::restored;
use crate::overlay::Overlay;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;
use crate::snapshot::join_path;
use crate::tree_pages::read_whole_tree;

/// How long a look may take before it counts as in doubt. Longer than one call
/// to jj-daemon, which ends after 10 s.
pub(super) const LOOK_MAY_TAKE: Duration = Duration::from_secs(30);

/// How often a look begins again because the rules or the tree have changed.
const ROUNDS: usize = 3;

const GITIGNORE: &str = ".gitignore";

/// Announces a change when it goes, unless there is none.
struct Doubt<'a>(Option<&'a Overlay>);

impl Drop for Doubt<'_> {
    fn drop(&mut self) {
        if let Some(overlay) = self.0 {
            overlay.announce();
        }
    }
}

/// What there was when a look was asked for.
pub(super) struct Began {
    snapshots: u64,
    root: TreeId,
    rules: u64,
    asked: u64,
}

impl Began {
    pub(super) fn now(overlay: &Overlay) -> Self {
        let classifier = overlay.classifier();
        Self {
            snapshots: overlay.snapshots_begun(),
            root: overlay.root_tree_id(),
            rules: classifier.base_rules().2,
            asked: classifier.examinations_asked(),
        }
    }

    /// Whether the tree and the rules are still those, and nothing came that
    /// asks to look at files again. A snapshot that began meanwhile and could
    /// read the rules has then judged what a look judges.
    fn still_holds(&self, overlay: &Overlay) -> bool {
        let classifier = overlay.classifier();
        overlay.root_tree_id() == self.root
            && classifier.base_rules().2 == self.rules
            && classifier.examinations_asked() == self.asked
    }
}

fn is_file(entry: &Persist) -> bool {
    matches!(entry.kind, PersistKind::File { .. })
}

/// A directory that has records, at or below it.
struct Place {
    path: String,
    /// What the tree has there.
    tree: Option<TreeId>,
    /// The rules of the directories above; `None` if one of them, or this one,
    /// is ignored. Then only what the tree has here can be a change.
    rules: Option<Arc<GitIgnoreFile>>,
}

/// A change that a look found.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Found {
    /// An earlier jjfsd left it.
    Left,
    /// It may be of this run.
    New,
}

struct Judge<'a> {
    overlay: &'a Overlay,
    source: &'a RequestSource<'a>,
    deadline: Instant,
    records: BTreeMap<String, Persist>,
    /// How many names each file of bytes still has. The last one keeps it, also
    /// if the tree has something there.
    names: RefCell<HashMap<String, usize>>,
    /// The paths among them that jj tracks although the tree may lack them,
    /// and all directories above those.
    tracked: HashSet<String>,
    /// Whether the excludes could be parsed.
    excludes_are_known: bool,
    /// Whether nothing has changed yet in this run.
    is_untouched: bool,
    /// Whether to pass over what may be of this run.
    only_left: bool,
}

impl Workspace {
    /// Announces a change if an earlier jjfsd left one, or if that cannot be
    /// told within `limit`. To be called once the settings are applied, and
    /// again when they change. Asks jj-daemon, so not on a thread that serves
    /// requests; it holds no lock meanwhile.
    ///
    /// A change that a snapshot has reported since this was called is not
    /// announced again.
    ///
    /// Tells the user once if files of an earlier jjfsd are back.
    ///
    /// If there is none, returns how many examinations the classifier had asked
    /// for: with a later one the answer no longer holds.
    pub fn announce_what_was_left(&self, limit: Duration) -> Option<u64> {
        let began = Began::now(self.changes_here().ok()?);
        self.look_for_left(began, limit)
    }

    /// [`Self::announce_what_was_left`], for a look asked for at `began`.
    pub(super) fn look_for_left(&self, began: Began, limit: Duration) -> Option<u64> {
        let overlay = self.changes_here().ok()?;
        let mut doubt = Doubt(Some(overlay));
        let cancelled = CancellationToken::new();
        let source = self.source.for_request(&cancelled);
        let deadline = Instant::now() + limit;
        let classifier = overlay.classifier();
        overlay.test_point("start:looks");
        for _ in 0..ROUNDS {
            let asked = classifier.examinations_asked();
            let (root, (excludes, excludes_are_known, version)) =
                (overlay.root_tree_id(), classifier.base_rules());
            let find = |only_left| {
                let records = classifier.records();
                let mut names = HashMap::new();
                for entry in records.values().filter(|entry| is_file(entry)) {
                    *names.entry(entry.data.clone()).or_default() += 1;
                }
                let mut tracked = HashSet::new();
                for path in classifier.reported_records() {
                    let above = path
                        .match_indices('/')
                        .map(|(end, _)| path[..end].to_owned());
                    tracked.extend(above);
                    tracked.insert(path);
                }
                let judge = Judge {
                    overlay,
                    tracked,
                    source: &source,
                    deadline,
                    records,
                    names: names.into(),
                    excludes_are_known,
                    is_untouched: overlay.current_generation() == 0,
                    only_left,
                };
                judge.finds_a_change(&root, excludes.clone())
            };
            match find(false) {
                Ok(None) => {}
                Ok(Some(found)) => {
                    // jj-daemon does not wait for what the user is told. A
                    // snapshot since then may have left the change out, if it
                    // could not read the rules: then an examination is still
                    // due.
                    if began.still_holds(overlay) && !classifier.examination_due() {
                        doubt.0 = None;
                        overlay.announce_unless_snapshot_since(began.snapshots);
                    }
                    drop(doubt);
                    if found == Found::Left
                        || !overlay.has_told_of_files() && matches!(find(true), Ok(Some(_)))
                    {
                        overlay.tell_that_files_are_back();
                    }
                    return None;
                }
                Err(error) => {
                    tracing::warn!(
                        "cannot tell whether an earlier jjfsd left a change, so jj-daemon is \
                         asked for a snapshot: {error}"
                    );
                    return None;
                }
            }
            overlay.test_point("start:judged");
            if overlay.root_tree_id() == root
                && classifier.base_rules().2 == version
                && classifier.examinations_asked() == asked
            {
                doubt.0 = None;
                return Some(asked);
            }
        }
        None
    }

    /// Whether there is certainly no change, after a look that returned
    /// `asked`: nothing was written since, and no reason came for another look.
    /// Then a stop has no ignored files to check either.
    pub fn has_only_ignored_files(&self, asked: u64) -> bool {
        let Ok(overlay) = self.changes_here() else {
            return false;
        };
        // It waits for the changes that have begun, and holds up new ones.
        let _alone = self.guard.exclusive();
        !self.states.changes_ended()
            && overlay.writes_retired()
            && overlay.classifier().note_judged(asked)
    }
}

impl Judge<'_> {
    /// The first change that it comes to, if there is any.
    fn finds_a_change(
        &self,
        root: &TreeId,
        excludes: Arc<GitIgnoreFile>,
    ) -> VfsResult<Option<Found>> {
        let mut places = vec![Place {
            path: String::new(),
            tree: Some(root.clone()),
            rules: Some(excludes),
        }];
        if self.records.keys().all(|path| is_aside(path)) {
            return Ok(None);
        }
        while let Some(place) = places.pop() {
            let found = self.change_in(&place, &mut places)?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// The first change among the names in `place`. Adds to `places` the
    /// directories that need a look of their own.
    fn change_in(&self, place: &Place, places: &mut Vec<Place>) -> VfsResult<Option<Found>> {
        let tree = match &place.tree {
            Some(id) => self.read_tree(&place.path, id)?,
            None => HashMap::new(),
        };
        let rules = match &place.rules {
            Some(above) => Some(self.rules(&place.path, above, tree.get(GITIGNORE))?),
            None => None,
        };
        for name in self.names_in(&place.path) {
            self.overlay.test_point("start:judges");
            let path = join_path(&place.path, &name);
            if self.overlay.classifier().is_reserved(&path) {
                continue;
            }
            let own = self.records.get(&path);
            let is_dir = own.is_none_or(|entry| entry.kind == PersistKind::Dir);
            let is_ignored = |rules| entry_matches(rules, &place.path, &name, is_dir);
            let rules = rules.as_ref().filter(|rules| !is_ignored(rules));
            let tree = match tree.get(&name) {
                Some(TreeEntryKind::Tree { tree_id }) if is_dir => Some(tree_id.clone()),
                Some(in_tree) => {
                    let in_tree = matches!(in_tree, TreeEntryKind::Tree { .. });
                    let change = own.filter(|entry| self.is_change(entry, in_tree));
                    if let Some(found) = change.and_then(|entry| self.found(entry)) {
                        return Ok(Some(found));
                    }
                    // What is below it, if anything, goes to `lost-*`.
                    continue;
                }
                None if rules.is_none() && !self.tracked.contains(&path) => continue,
                None if !is_dir => match own.and_then(|entry| self.found(entry)) {
                    Some(found) => return Ok(Some(found)),
                    None => continue,
                },
                None => None,
            };
            places.push(Place {
                path,
                tree,
                rules: rules.cloned(),
            });
        }
        Ok(None)
    }

    /// Whose change `entry` is, unless this look passes over it. Only the name
    /// of a file's bytes says which run made it.
    fn found(&self, entry: &Persist) -> Option<Found> {
        let is_left = if is_file(entry) {
            !self.overlay.is_file_of_this_run(entry)
        } else {
            self.is_untouched
        };
        match is_left {
            true => Some(Found::Left),
            false => (!self.only_left).then_some(Found::New),
        }
    }

    /// Whether the record `entry` comes back as a change of what the tree has
    /// at its name: a directory, or something else.
    fn is_change(&self, entry: &Persist, in_tree: bool) -> bool {
        let mut names = self.names.borrow_mut();
        let left = names.get_mut(&entry.data).filter(|_| is_file(entry));
        let is_shared = left.as_ref().is_some_and(|left| **left > 1);
        let becomes = restored(&entry.kind, Some(in_tree), is_shared, false);
        if becomes == Restored::ForgetRecord
            && let Some(left) = left
        {
            *left -= 1;
        }
        becomes == Restored::Change
    }

    /// The names in `dir` that have a record, or one below them.
    fn names_in(&self, dir: &str) -> Vec<String> {
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let mut names: Vec<String> = Vec::new();
        let mut from = Bound::Included(prefix.clone());
        while let Some((path, _)) = self.records.range((from, Bound::Unbounded)).next() {
            let Some(rest) = path.strip_prefix(&prefix) else {
                break;
            };
            let name = rest.split('/').next().unwrap_or(rest);
            from = if name == rest {
                Bound::Excluded(path.clone())
            } else {
                // Behind all that is below it: `0` follows `/`.
                Bound::Included(format!("{prefix}{name}0"))
            };
            if !is_aside(path) {
                names.push(name.to_owned());
            }
        }
        // `a`, `a.b` and `a/b` come in this order.
        names.sort_unstable();
        names.dedup();
        names
    }

    /// Whether the record `entry` comes back at its name, where the tree has
    /// `in_tree`. If not, what the tree has is there.
    fn comes_back(&self, entry: &Persist, in_tree: Option<&TreeEntryKind>) -> bool {
        let in_tree = in_tree.map(|kind| matches!(kind, TreeEntryKind::Tree { .. }));
        let names = self.names.borrow();
        let is_shared = is_file(entry) && names.get(&entry.data).is_some_and(|left| *left > 1);
        let becomes = restored(&entry.kind, in_tree, is_shared, false);
        matches!(becomes, Restored::Entry | Restored::Change)
    }

    /// The rules for the names in `dir`: those `above` it, and its rule file,
    /// which is `in_tree` unless an earlier jjfsd left one that comes back.
    fn rules(
        &self,
        dir: &str,
        above: &Arc<GitIgnoreFile>,
        in_tree: Option<&TreeEntryKind>,
    ) -> VfsResult<Arc<GitIgnoreFile>> {
        let path = join_path(dir, GITIGNORE);
        let left = self.records.get(&path);
        let left = left.filter(|entry| self.comes_back(entry, in_tree));
        let bytes = match (left, in_tree) {
            (Some(entry), _) if is_file(entry) => self.overlay.read_recorded(entry)?,
            (None, Some(TreeEntryKind::File { file_id, .. })) => {
                let (cas, workspace) = (&self.source.cas, &self.source.workspace);
                self.wait(cas.read_file(workspace, &path, file_id, 0, None))?
            }
            // Only a regular file has rules.
            _ => return self.checked(above.clone()),
        };
        let rules = chain_directory(above, dir, &bytes);
        let unreadable = || VfsError::internal(format!("cannot parse the rules in {path:?}"));
        self.checked(rules.ok_or_else(unreadable)?)
    }

    fn checked(&self, rules: Arc<GitIgnoreFile>) -> VfsResult<Arc<GitIgnoreFile>> {
        let unknown = || VfsError::internal("the excludes cannot be parsed");
        self.excludes_are_known.then_some(rules).ok_or_else(unknown)
    }

    fn read_tree(&self, path: &str, id: &TreeId) -> VfsResult<HashMap<String, TreeEntryKind>> {
        let (cas, workspace) = (&*self.source.cas, &self.source.workspace);
        let entries = self.wait(read_whole_tree(cas, workspace, path, id))?;
        let entries = entries.into_iter();
        Ok(entries.map(|entry| (entry.name, entry.kind)).collect())
    }

    fn wait<T>(&self, answer: impl Future<Output = VfsResult<T>>) -> VfsResult<T> {
        self.source.wait(before(self.deadline, answer))?
    }
}

async fn before<T>(deadline: Instant, answer: impl Future<Output = VfsResult<T>>) -> VfsResult<T> {
    let answer = tokio::time::timeout_at(deadline, answer).await;
    match answer {
        Ok(answer) if Instant::now() < deadline => answer,
        _ => Err(VfsError::deadline_exceeded(
            "jj-daemon does not answer in time",
        )),
    }
}

#[cfg(test)]
mod tests {
    use core_vfs::core_vfs::error::VfsErrorKind;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_frozen_jj_daemon_is_not_waited_for_for_ever() {
        let begun = Instant::now();
        let never = std::future::pending::<VfsResult<()>>();
        let error = before(begun + LOOK_MAY_TAKE, never).await.unwrap_err();
        assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded);
        assert_eq!(begun.elapsed(), LOOK_MAY_TAKE);
    }
}
