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

//! What the snapshots since the last checkout reported, by path: what jj tracks
//! although the tree of the working-copy commit does not have it yet. The
//! [classifier](crate::classify) asks it before it calls a name ignored.
//!
//! * **A file or symlink** is tracked at its path. **A directory with a tree**
//!   brings the names of that tree, wherever a rule would ignore them now.
//! * **A name is free again** once a snapshot that succeeded has reported it as
//!   deleted. The commit never had a directory that only a snapshot reported,
//!   so nobody reports that one as deleted: it is gone if a later snapshot does
//!   not report it again ([`Reports::all_noted`]).
//! * **A directory that is gone and comes back** to its name has the names that
//!   the last snapshot found in it, wherever it was then. It is told by its
//!   tree and its inode. The core gives no inode number twice, and a restart
//!   forgets all of this but the marks of the index.
//! * **A snapshot that has not succeeded** is not one that jj has. The
//!   classifier keeps what it reports apart, and tracks what either has.
//! * It knows paths and trees only by name: the caller reads the listings, with
//!   no lock held, as they may have to come from jj-daemon.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use core_vfs_reimpl::types::INodeNo;

use crate::cas::TreeId;

/// Of a path that a snapshot of an earlier jjfsd reported: later than any
/// checkout, so it counts until a snapshot of this one has looked.
const BEFORE_START: u64 = u64::MAX;

/// What a snapshot says of a path.
pub(crate) enum What {
    /// A file or symlink is there.
    Entry,
    /// A directory is there, with all of a tree but what is reported below it.
    Tree(TreeId, Option<INodeNo>),
    /// Nothing is there any more.
    Deleted,
}

struct Report {
    generation: u64,
    kind: Kind,
}

enum Kind {
    Entry {
        /// The path came with a directory that was reported before it, as the
        /// index says. Nobody may be left who knows that tree.
        came_along: bool,
    },
    Tree {
        id: TreeId,
        /// The directory it was reported for.
        dir: Option<INodeNo>,
        /// What the same snapshot reported as deleted in it: the tree still has
        /// that, but jj does not track it any more. The path itself, once the
        /// directory is gone.
        gone: BTreeSet<String>,
    },
}

/// Where a path is in what was reported.
pub(crate) enum Place {
    Tracked,
    Free,
    /// Tracked if the tree `id` of the directory `at` has it.
    In {
        at: String,
        id: TreeId,
    },
    /// The directory `left`, which is `at` or below it, is gone from there.
    Left {
        at: String,
        id: TreeId,
        left: String,
    },
}

#[derive(Default)]
pub(crate) struct Reports(BTreeMap<String, Report>);

/// The directories above `path` and `path` itself, from the top.
fn on_the_way(path: &str) -> impl Iterator<Item = &str> {
    let above = path.match_indices('/').map(|(end, _)| &path[..end]);
    above.chain([path])
}

impl Reports {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The index says of its record at `path` that jj tracks it there.
    pub(crate) fn restore(&mut self, path: String) {
        let report = Report {
            generation: BEFORE_START,
            kind: Kind::Entry { came_along: true },
        };
        self.0.insert(path, report);
    }

    /// Notes what the snapshot at `generation` reported at `path`.
    pub(crate) fn note(&mut self, path: &str, generation: u64, what: What, is_marked: bool) {
        let came_along = is_marked || self.came_along(path);
        self.0.remove(path);
        // A snapshot can have many entries, so this looks at no other path.
        let prefix = format!("{path}/");
        let below = self.0.range(prefix.clone()..);
        let below = below.take_while(|(it, _)| it.starts_with(&prefix));
        let below: Vec<String> = below.map(|(it, _)| it.clone()).collect();
        for it in below {
            self.0.remove(&it);
        }
        let kind = match what {
            What::Entry => Kind::Entry { came_along },
            What::Tree(id, dir) => Kind::Tree {
                id,
                dir,
                gone: BTreeSet::new(),
            },
            What::Deleted => {
                let above = self.nearest_above(path).map(str::to_owned);
                let above = above.and_then(|above| self.0.get_mut(&above));
                if let Some(Report {
                    kind: Kind::Tree { gone, .. },
                    ..
                }) = above
                {
                    gone.insert(path.to_owned());
                }
                return;
            }
        };
        self.0.insert(path.to_owned(), Report { generation, kind });
    }

    /// The snapshot at `generation` has noted all that it reports. What only
    /// came along and is not reported again is not there any more, so what
    /// comes to its path is new. One that is still marked is there: the
    /// snapshot could not look at it yet. A directory that is not reported
    /// again is gone, but its names count again once it is back.
    pub(crate) fn all_noted(&mut self, generation: u64, is_marked: impl Fn(&str) -> bool) {
        self.0.retain(|path, it| {
            let came_along = matches!(it.kind, Kind::Entry { came_along: true });
            !came_along || it.generation == generation || is_marked(path)
        });
        for (path, it) in &mut self.0 {
            if let Kind::Tree { gone, .. } = &mut it.kind
                && it.generation != generation
            {
                gone.insert(path.clone());
            }
        }
    }

    /// Forgets the snapshots up to `generation`. A checkout has applied their
    /// tree, so what they reported is the tree's now, or it is noted elsewhere.
    pub(crate) fn forget_up_to(&mut self, generation: u64) {
        self.0.retain(|_, it| it.generation > generation);
    }

    /// Whether something was reported at `path`, or a directory above it.
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.0.contains_key(path) || self.is_in_a_tree(path)
    }

    /// Whether a directory above `path` was reported.
    pub(crate) fn is_in_a_tree(&self, path: &str) -> bool {
        on_the_way(path).any(|at| at != path && self.tree(at).is_some())
    }

    /// Whether a file or symlink was reported at `path` itself.
    pub(crate) fn has_entry(&self, path: &str) -> bool {
        let found = self.0.get(path);
        found.is_some_and(|it| matches!(it.kind, Kind::Entry { .. }))
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = &String> {
        let entries = self.0.iter();
        let entries = entries.filter(|(_, it)| matches!(it.kind, Kind::Entry { .. }));
        entries.map(|(path, _)| path)
    }

    /// The files and symlinks that came with a directory, by the index.
    pub(crate) fn all_that_came_along(&self) -> impl Iterator<Item = &String> {
        self.entries().filter(|path| self.came_along(path))
    }

    pub(crate) fn came_along(&self, path: &str) -> bool {
        let found = self.0.get(path);
        found.is_some_and(|it| matches!(it.kind, Kind::Entry { came_along: true }))
    }

    fn tree(&self, at: &str) -> Option<(&TreeId, &BTreeSet<String>)> {
        match &self.0.get(at)?.kind {
            Kind::Tree { id, gone, .. } => Some((id, gone)),
            Kind::Entry { .. } => None,
        }
    }

    fn nearest_above<'p>(&self, path: &'p str) -> Option<&'p str> {
        let ends = path.rmatch_indices('/');
        let mut above = ends.map(|(end, _)| &path[..end]);
        above.find(|at| self.0.contains_key(*at))
    }

    pub(crate) fn place(&self, path: &str) -> Place {
        if self.came_along(path) {
            return Place::Tracked;
        }
        let Some(at) = self.nearest_above(path) else {
            return Place::Free;
        };
        let Some((id, gone)) = self.tree(at) else {
            return Place::Free;
        };
        let (at, id) = (at.to_owned(), id.clone());
        // The topmost, as all below it left with it.
        let mut on_the_way = on_the_way(path).filter(|it| it.len() >= at.len());
        match on_the_way.find(|it| gone.contains(*it)) {
            None => Place::In { at, id },
            Some(left) if left == path => Place::Free,
            Some(left) => Place::Left {
                left: left.to_owned(),
                at,
                id,
            },
        }
    }

    /// Where the last snapshot has the directory with the tree `id` that
    /// `is_it` says yes to. Not a place that it has left.
    pub(crate) fn last_place_of(
        &self,
        id: &TreeId,
        is_it: impl Fn(INodeNo) -> bool,
    ) -> Option<&str> {
        let trees = self.0.iter().filter_map(|(at, it)| match &it.kind {
            Kind::Tree {
                id: found,
                dir: Some(dir),
                gone,
            } if found == id && !gone.contains(at) && is_it(*dir) => Some((it.generation, at)),
            _ => None,
        });
        let last = trees.max_by_key(|(generation, _)| *generation);
        last.map(|(_, at)| at.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever follows a directory to its last place would never get to an end
    /// if that were one that it has left.
    #[test]
    fn a_place_that_was_left_is_not_the_last_one() {
        let (id, dir) = (TreeId::new(vec![1]), INodeNo::from(7));
        let mut reports = Reports::default();
        let tree = || What::Tree(id.clone(), Some(dir));
        reports.note("one", 1, tree(), false);
        reports.all_noted(1, |_| false);
        assert_eq!(reports.last_place_of(&id, |it| it == dir), Some("one"));
        reports.all_noted(2, |_| false);
        assert!(matches!(reports.place("one/file"), Place::Left { left, .. } if left == "one"));
        assert_eq!(reports.last_place_of(&id, |it| it == dir), None);
        reports.note("two", 3, tree(), false);
        reports.all_noted(3, |_| false);
        assert_eq!(reports.last_place_of(&id, |it| it == dir), Some("two"));
        assert_eq!(reports.last_place_of(&id, |_| false), None);
    }
}
