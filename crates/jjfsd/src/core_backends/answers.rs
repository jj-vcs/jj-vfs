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

//! What jj-daemon has to say before a new name can be judged ignored or not:
//! the rule files of the tree, and which paths the tree has.
//!
//! * **Two rounds with the same rules** (see [`Names::is_ignored`]). Under the
//!   lock of the directory the question is asked of what is here, and fails if
//!   something is missing. Then [`Answers::fetch`] asks it with no lock held
//!   and fetches on the way. The caller holds the [`Answers`] while it asks the
//!   core again.
//! * **A failure is an answer, too:** "not known", so that the name is in doubt
//!   and counts as not ignored. For one name nothing more is fetched after the
//!   first failure. A look at the whole workspace goes on with the rest if
//!   jj-daemon says that it does not have something, and ends the fetches only
//!   if there is no answer. So with a jj-daemon that stands still a change
//!   waits for one deadline, not for one per rule file. The default jjfsd
//!   decides the same, but tries each.
//! * **Whether a path came with a directory** that a snapshot has reported is
//!   asked the same way before a change at an ignored path is recorded
//!   ([`settle_doubt`]), as the record says so (see
//!   `Classifier::keep_tracked`).
//! * **Kept for later** by the classifier, for rule files, and by the overlay,
//!   for trees. Only failures live no longer than the request.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_reimpl::types::INodeNo;

use super::Missing;
use super::NotLocal;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::workspace::RequestSource;
use crate::cas::FileId;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::classify::Listings;
use crate::classify::tree_tracks;
use crate::name_rules::Names;
use crate::name_rules::moves_links;
use crate::overlay::Overlay;
use crate::overlay::TreeListing;
use crate::snapshot::join_path;
use crate::tree_pages::read_whole_tree;

/// A new entry of a directory.
pub(super) struct NewName<'a> {
    pub(super) dir: InodeId,
    /// The path of the tree that the directory was read from, if any.
    pub(super) base_path: Option<&'a str>,
    pub(super) name: &'a OsStr,
    pub(super) is_dir: bool,
    /// What that tree has under the name.
    pub(super) base_kind: Option<FileType>,
    /// The entry that a rename brings here. Then [`Self::check_links`] is asked
    /// for it, too.
    pub(super) moved: Option<INodeNo>,
    /// The entry that gives way to that one, if any.
    pub(super) replaced: Option<INodeNo>,
}

/// What [`NewName`] asks.
type Question<'a, T> = &'a dyn Fn(&Names<'_>) -> T;

/// What was fetched for a question; `None` for what could not be.
#[derive(Clone, Default)]
pub(super) struct Answers {
    rules: HashMap<FileId, Option<Vec<u8>>>,
    trees: HashMap<TreeId, Option<Arc<TreeListing>>>,
    /// The files whose content could not be fetched.
    unread: HashSet<InodeId>,
    /// The symlinks whose target could not be fetched, and why.
    no_target: HashMap<InodeId, VfsError>,
    /// jj-daemon did not answer. Then nothing more is fetched.
    no_answer: bool,
}

/// What a look at the whole workspace lacked, with the paths to ask with.
#[derive(Default)]
pub(super) struct Missed {
    pub(super) rules: HashMap<FileId, String>,
    pub(super) trees: HashMap<TreeId, String>,
    /// Files whose content is needed. [`Workspace::fetch_missed`] gets it.
    ///
    /// [`Workspace::fetch_missed`]: super::workspace::Workspace::fetch_missed
    pub(super) contents: BTreeSet<InodeId>,
    /// Symlinks whose target is needed. The same gets it.
    pub(super) targets: BTreeSet<InodeId>,
}

impl Missed {
    pub(super) fn is_empty(&self) -> bool {
        let nodes = self.contents.is_empty() && self.targets.is_empty();
        nodes && self.rules.is_empty() && self.trees.is_empty()
    }
}

fn read_rules(source: &RequestSource<'_>, path: &str, id: &FileId) -> VfsResult<Vec<u8>> {
    let read = source.cas.read_file(&source.workspace, path, id, 0, None);
    source.wait(read).flatten()
}

fn read_names(
    source: &RequestSource<'_>,
    overlay: &Overlay,
    path: &str,
    id: &TreeId,
) -> VfsResult<Arc<TreeListing>> {
    let read = read_whole_tree(&*source.cas, &source.workspace, path, id);
    let names = source.wait(read).flatten()?.into_iter();
    let names = names.map(|entry| match entry.kind {
        TreeEntryKind::Tree { tree_id } => (entry.name, Some(tree_id)),
        _ => (entry.name, None),
    });
    Ok(overlay.keep_listing(id, names.collect()))
}

/// Before the change of the file or symlink `name` in the directory `dir`,
/// which is at `path`, is recorded: fails if a tree has to be fetched to tell
/// whether the record needs a mark (see [`Overlay::needs_mark`]). Once that was
/// tried, the change goes on, with a doubt or without.
pub(super) fn settle_doubt(
    states: &InodeStates,
    overlay: &Overlay,
    path: &str,
    (dir, name): (InodeId, &str),
) -> VfsResult<()> {
    let answers = states.answers();
    let missed = Cell::new(false);
    let _ = overlay.needs_mark(path, Some((dir.into(), name)), &|_path, id| {
        let kept = overlay.kept_listing(id);
        if kept.is_some() {
            return kept;
        }
        let found = answers.iter().find_map(|it| it.trees.get(id));
        missed.set(missed.get() || found.is_none());
        found.cloned().flatten()
    });
    // It is the directory that fetches.
    if !missed.get() || !matches!(states.node(dir), Some(Node::Directory(_))) {
        return Ok(());
    }
    let missing = Missing::Answers {
        name: name.into(),
        is_dir: false,
        moved: None,
        replaced: None,
    };
    Err(NotLocal::error(dir, missing, path))
}

impl NewName<'_> {
    fn ask<T>(
        &self,
        overlay: &Overlay,
        question: Question<'_, T>,
        rules: &dyn Fn(&FileId, &str) -> Option<Vec<u8>>,
        listing: &dyn Fn(&str, &TreeId) -> Option<Arc<TreeListing>>,
    ) -> T {
        let tracks = |path: &str, is_dir: bool| {
            // Below a directory that moves other names are asked for, and
            // there only that directory takes the name of something.
            let replaces = if self.is_dir {
                Some(false)
            } else {
                self.replaces_tracked(overlay, path, listing)
            };
            if replaces == Some(false) {
                tree_tracks(listing, &overlay.root_tree_id(), "", path, is_dir)
            } else {
                replaces
            }
        };
        let names = Names {
            overlay,
            dir: Some(INodeNo::from(self.dir)),
            base_path: self.base_path,
            tracks: &tracks,
            reader: rules,
        };
        question(&names)
    }

    /// Whether the entry that gives way at `path`, where the new name is, is
    /// one that jj tracks since a snapshot reported its directory at a new
    /// place. The tree of the commit does not have that yet, but what takes the
    /// name is a change of the file, as an edit of it is. A name whose file is
    /// gone is free, and says nothing. So is one whose deletion a snapshot has
    /// reported, whatever came there since. `None` in doubt, if a listing is
    /// missing.
    fn replaces_tracked(
        &self,
        overlay: &Overlay,
        path: &str,
        listing: Listings<'_>,
    ) -> Option<bool> {
        let classifier = overlay.classifier();
        let gives_way = |replaced: INodeNo| !classifier.is_ignored_node(replaced);
        if !self.replaced.is_some_and(gives_way) {
            return Some(false);
        }
        classifier.is_in_a_reported_tree(path, listing)
    }

    fn links_may_move(&self, overlay: &Overlay, names: &Names<'_>) -> VfsResult<()> {
        let kind = if self.is_dir {
            FileType::Directory
        } else {
            FileType::RegularFile
        };
        match self.moved.filter(|ino| moves_links(overlay, *ino, kind)) {
            Some(ino) => names.check_links_move(self.name, ino, kind, self.base_kind),
            None => Ok(()),
        }
    }

    /// Whether the name is ignored, by what is here and in `answers`; `None` if
    /// something is missing. Waits for nothing.
    pub(super) fn is_ignored(&self, overlay: &Overlay, answers: &[Arc<Answers>]) -> Option<bool> {
        self.answer(overlay, answers, &|names| {
            names.is_ignored(self.name, self.is_dir, self.base_kind)
        })
    }

    /// The same for the question whether the hard links that move may do so
    /// (see [`Names::check_links_move`]).
    pub(super) fn check_links(
        &self,
        overlay: &Overlay,
        answers: &[Arc<Answers>],
    ) -> Option<VfsResult<()>> {
        self.answer(overlay, answers, &|names| {
            self.links_may_move(overlay, names)
        })
    }

    /// The same for the question whether the file or symlink `ino` can have the
    /// name, too (see [`Names::check_link`]).
    pub(super) fn check_new_link(
        &self,
        overlay: &Overlay,
        answers: &[Arc<Answers>],
        ino: INodeNo,
        kind: FileType,
    ) -> Option<VfsResult<INodeNo>> {
        self.answer(overlay, answers, &|names| {
            names.check_link(self.name, ino, kind, self.base_kind)
        })
    }

    fn answer<T>(
        &self,
        overlay: &Overlay,
        answers: &[Arc<Answers>],
        question: Question<'_, T>,
    ) -> Option<T> {
        let missed = Cell::new(false);
        let answer = self.ask(
            overlay,
            question,
            &|id, _path| {
                let found = answers.iter().find_map(|it| it.rules.get(id));
                missed.set(missed.get() || found.is_none());
                found.cloned().flatten()
            },
            &|_path, id| {
                let kept = overlay.kept_listing(id);
                if kept.is_some() {
                    return kept;
                }
                let found = answers.iter().find_map(|it| it.trees.get(id));
                missed.set(missed.get() || found.is_none());
                found.cloned().flatten()
            },
        );
        (!missed.get()).then_some(answer)
    }
}

impl Answers {
    /// The rule file `id`; `None` if it was not asked for, and `Some(None)` if
    /// it could not be read.
    pub(super) fn rules(&self, id: &FileId) -> Option<Option<Vec<u8>>> {
        self.rules.get(id).cloned()
    }

    /// The same for the names in the tree `id`.
    pub(super) fn tree(&self, id: &TreeId) -> Option<Option<Arc<TreeListing>>> {
        self.trees.get(id).cloned()
    }

    /// Whether the content of `ino` could not be fetched.
    pub(super) fn is_unread(&self, ino: InodeId) -> bool {
        self.unread.contains(&ino)
    }

    /// The content of `ino` could not be fetched because of `error`, or was not
    /// asked for.
    pub(super) fn note_unread(&mut self, ino: InodeId, error: Option<&VfsError>) {
        self.unread.insert(ino);
        self.no_answer |= error.is_some_and(is_no_answer);
    }

    /// Why the target of the symlink `ino` could not be fetched, if it could
    /// not.
    pub(super) fn target_error(&self, ino: InodeId) -> Option<&VfsError> {
        self.no_target.get(&ino)
    }

    /// The target of `ino` could not be fetched because of `error`.
    pub(super) fn note_no_target(&mut self, ino: InodeId, error: VfsError) {
        self.no_answer |= is_no_answer(&error);
        self.no_target.insert(ino, error);
    }

    /// Whether jj-daemon did not answer. Then nothing more is fetched, as each
    /// fetch could wait for a deadline.
    pub(super) fn has_no_answer(&self) -> bool {
        self.no_answer
    }

    /// The result of `read`, called unless jj-daemon did not answer before.
    /// `None` for a failure, which is an answer, too. An error for a cancel.
    fn try_read<T>(
        &mut self,
        path: &str,
        read: impl FnOnce() -> VfsResult<T>,
    ) -> VfsResult<Option<T>> {
        if self.no_answer {
            return Ok(None);
        }
        match read() {
            Ok(read) => Ok(Some(read)),
            Err(error) if error.kind() == VfsErrorKind::Cancelled => Err(error),
            Err(error) => {
                tracing::warn!("cannot tell yet what is ignored: {path}: {error}");
                self.no_answer = is_no_answer(&error);
                Ok(None)
            }
        }
    }

    /// Fetches the rules and the trees of `missed`, called with no lock held.
    /// Fails only if the request was cancelled. Once jj-daemon did not answer,
    /// nothing is fetched, in a later call neither.
    pub(super) fn fetch_missed(
        &mut self,
        missed: Missed,
        overlay: &Overlay,
        source: &RequestSource<'_>,
    ) -> VfsResult<()> {
        for (id, path) in missed.rules {
            let read = self.try_read(&path, || read_rules(source, &path, &id))?;
            self.rules.insert(id, read);
        }
        for (id, path) in missed.trees {
            let read = self.try_read(&path, || read_names(source, overlay, &path, &id))?;
            self.trees.insert(id, read);
        }
        Ok(())
    }

    /// Fetches what the question about `name` lacks, called with no lock held.
    /// `self` has what was fetched for it before. Fails only if the request was
    /// cancelled.
    pub(super) fn fetch(
        self,
        name: &NewName<'_>,
        overlay: &Overlay,
        source: &RequestSource<'_>,
    ) -> VfsResult<Self> {
        let answers = RefCell::new(self);
        // The error that ends the fetches.
        let failed: RefCell<Option<VfsError>> = RefCell::default();
        let try_next = || failed.borrow().is_none();
        let keep = |what: &str, error: VfsError| {
            tracing::warn!("cannot tell yet whether a new name is ignored: {what}: {error}");
            *failed.borrow_mut() = Some(error);
        };
        let listing = |path: &str, id: &TreeId| {
            let kept = overlay.kept_listing(id);
            if kept.is_some() {
                return kept;
            }
            if let Some(known) = answers.borrow().trees.get(id) {
                return known.clone();
            }
            let mut read = None;
            if try_next() {
                match read_names(source, overlay, path, id) {
                    Ok(names) => read = Some(names),
                    Err(error) => keep(path, error),
                }
            }
            answers.borrow_mut().trees.insert(id.clone(), read.clone());
            read
        };
        name.ask(
            overlay,
            &|names| {
                // Each fetches what it lacks, and what it says counts later.
                let _ = name.links_may_move(overlay, names);
                let _ = names.is_ignored(name.name, name.is_dir, name.base_kind);
                let dir = INodeNo::from(name.dir);
                if !name.is_dir
                    && let Some(text) = name.name.to_str()
                    && let Some(path) = overlay.classifier().dir_path(dir)
                {
                    let path = join_path(&path, text);
                    let _ = overlay.needs_mark(&path, Some((dir, text)), &listing);
                }
            },
            &|id, path| {
                if let Some(known) = answers.borrow().rules.get(id) {
                    return known.clone();
                }
                let mut read = None;
                if try_next() {
                    match read_rules(source, path, id) {
                        Ok(bytes) => read = Some(bytes),
                        Err(error) => keep(path, error),
                    }
                }
                answers.borrow_mut().rules.insert(id.clone(), read.clone());
                read
            },
            &listing,
        );
        match failed.into_inner() {
            Some(error) if error.kind() == VfsErrorKind::Cancelled => Err(error),
            _ => Ok(answers.into_inner()),
        }
    }
}

/// Whether `error` says that jj-daemon cannot be reached or is too late, not
/// that one thing cannot be read.
fn is_no_answer(error: &VfsError) -> bool {
    matches!(
        error.kind(),
        VfsErrorKind::Unavailable | VfsErrorKind::DeadlineExceeded
    )
}
