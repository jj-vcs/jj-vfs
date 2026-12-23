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
//!   and counts as not ignored. After the first one nothing more is fetched. So
//!   with a jj-daemon that stands still a change waits for one deadline, not
//!   for one per rule file. The default jjfsd decides the same, but tries each.
//! * **Kept for later** by the classifier, for rule files, and by the overlay,
//!   for trees. Only failures live no longer than the request.

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_reimpl::types::INodeNo;

use super::workspace::RequestSource;
use crate::cas::FileId;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::classify::tree_tracks;
use crate::name_rules::Names;
use crate::name_rules::moves_links;
use crate::overlay::Overlay;
use crate::overlay::TreeListing;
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
}

/// What [`NewName`] asks.
type Question<'a, T> = &'a dyn Fn(&Names<'_>) -> T;

/// What was fetched for a question; `None` for what could not be.
#[derive(Clone, Default)]
pub(super) struct Answers {
    rules: HashMap<FileId, Option<Vec<u8>>>,
    trees: HashMap<TreeId, Option<Arc<TreeListing>>>,
}

impl NewName<'_> {
    fn ask<T>(
        &self,
        overlay: &Overlay,
        question: Question<'_, T>,
        rules: &dyn Fn(&FileId, &str) -> Option<Vec<u8>>,
        listing: &dyn Fn(&str, &TreeId) -> Option<Arc<TreeListing>>,
    ) -> T {
        let names = Names {
            overlay,
            dir: Some(INodeNo::from(self.dir)),
            base_path: self.base_path,
            tracks: &|path, is_dir| tree_tracks(listing, &overlay.root_tree_id(), "", path, is_dir),
            reader: rules,
        };
        question(&names)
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
        name.ask(
            overlay,
            &|names| {
                // Each fetches what it lacks, and what it says counts later.
                let _ = name.links_may_move(overlay, names);
                let _ = names.is_ignored(name.name, name.is_dir, name.base_kind);
            },
            &|id, path| {
                if let Some(known) = answers.borrow().rules.get(id) {
                    return known.clone();
                }
                let mut read = None;
                if try_next() {
                    let fetched = source.cas.read_file(&source.workspace, path, id, 0, None);
                    match source.wait(fetched).flatten() {
                        Ok(bytes) => read = Some(bytes),
                        Err(error) => keep(path, error),
                    }
                }
                answers.borrow_mut().rules.insert(id.clone(), read.clone());
                read
            },
            &|path, id| {
                let kept = overlay.kept_listing(id);
                if kept.is_some() {
                    return kept;
                }
                if let Some(known) = answers.borrow().trees.get(id) {
                    return known.clone();
                }
                let mut read = None;
                if try_next() {
                    let fetched = read_whole_tree(&*source.cas, &source.workspace, path, id);
                    match source.wait(fetched).flatten() {
                        Ok(entries) => {
                            let names = entries.into_iter().map(|entry| match entry.kind {
                                TreeEntryKind::Tree { tree_id } => (entry.name, Some(tree_id)),
                                _ => (entry.name, None),
                            });
                            read = Some(overlay.keep_listing(id, names.collect()));
                        }
                        Err(error) => keep(path, error),
                    }
                }
                answers.borrow_mut().trees.insert(id.clone(), read.clone());
                read
            },
        );
        match failed.into_inner() {
            Some(error) if error.kind() == VfsErrorKind::Cancelled => Err(error),
            _ => Ok(answers.into_inner()),
        }
    }
}
