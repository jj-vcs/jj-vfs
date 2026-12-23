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

//! The snapshot of a workspace: what changed in it since its tree.
//!
//! 1. **What an earlier jjfsd left comes in first.** A changed file from before
//!    a restart is only in the index until its directory is listed, and the
//!    walk does not look into a directory that nobody listed. So those
//!    directories are read, with no lock held. If one cannot be, the snapshot
//!    fails.
//! 2. **The walk** (see [`crate::snapshot`]) has the workspace for itself and
//!    waits for nothing but the disk. If it needs something that is not here,
//!    it stops, and begins again once that is fetched: a rule file, a tree, the
//!    content of a file of the tree that is ignored at its new name. It pins
//!    the bytes of each changed file, so that a write that comes after it
//!    changes neither the pin nor what the snapshot says. Such a write has a
//!    later generation, which the checkout of this snapshot keeps.
//! 3. **The upload** holds no lock. Its deadlines are those of the
//!    [`CasClient`], one for each file. A cancel ends it where it waits.
//!
//! A snapshot changes nothing that it reports: until a checkout, every change
//! is still one. So one that fails, is cancelled or is killed loses nothing,
//! and the next one finds the same.
//!
//! After a panic in a change, a snapshot still works if all there is can be
//! read (see [`super::locked`]). That is the way to save the rest.
//!
//! [`CasClient`]: crate::cas::CasClient

use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use tokio_util::sync::CancellationToken;

use super::answers::Answers;
use super::answers::Missed;
use super::change::Prepared;
use super::locked::LockedNodes;
use super::workspace::RequestSource;
use super::workspace::Workspace;
use crate::control::SnapshotOutcome;
use crate::overlay::Overlay;
use crate::overlay::StoreWalk;
use crate::settling::CountsChanges;
use crate::settling::NextStart;
use crate::snapshot::ChangesLeft;
use crate::snapshot::Taken;
use crate::snapshot::any_change;
use crate::snapshot::count_and_record;
use crate::snapshot::reclassify;
use crate::snapshot::take;

#[cfg(test)]
pub(super) mod tests;

/// How far a walk came.
enum Walked {
    Taken(Taken),
    /// It needs these first, and has reported nothing.
    Missed(Missed),
}

impl Workspace {
    /// Reports what changed, with the bytes at jj-daemon. Waits for that, so
    /// not on a thread that serves requests.
    pub fn snapshot(self: &Arc<Self>) -> VfsResult<SnapshotOutcome> {
        let overlay = self.changes_here()?;
        // Without a walk nothing else may do it for long.
        self.delete_bytes();
        if self.may_skip_the_walk()
            && let Some(start) = overlay.begin_clean_snapshot()
        {
            return Ok(SnapshotOutcome {
                snapshot_gen: start.snapshot_gen,
                base_root_tree_id: start.base_root_tree_id,
                entries: Vec::new(),
            });
        }
        self.list_what_was_left(overlay)?;
        let cancelled = CancellationToken::new();
        let source = self.source.for_request(&cancelled);
        let mut answers = Answers::default();
        // The walk finds them for as long as they are held.
        let mut contents = Vec::new();
        // Each round fetches something new, or learns that it cannot.
        let taken = loop {
            let walked = self.walk_for_snapshot(overlay, &answers);
            // The walk may have taken the last name of a file.
            self.retire_removed();
            let missed = match walked? {
                Walked::Taken(taken) => break taken,
                Walked::Missed(missed) => missed,
            };
            let fetched = self.fetch_missed(missed, &mut answers, overlay, &source);
            contents.extend(fetched.inspect_err(|_| overlay.reannounce())?);
            overlay.test_point("snapshot:fetched");
        };
        overlay.test_point("snapshot:walked");
        taken.write_manifest(overlay);
        let uploaded = source.wait(taken.upload(&*source.cas, &source.workspace));
        taken.finish(overlay, uploaded.and_then(|uploaded| uploaded))
    }

    /// Fetches what a walk has missed, called with no lock held. The next walk
    /// finds the contents for as long as the result is held. Fails only if the
    /// request was cancelled: what cannot be fetched is in `answers`, too.
    pub(super) fn fetch_missed(
        &self,
        mut missed: Missed,
        answers: &mut Answers,
        overlay: &Overlay,
        source: &RequestSource<'_>,
    ) -> VfsResult<Vec<Arc<Prepared>>> {
        let files = std::mem::take(&mut missed.contents);
        answers.fetch_missed(missed, overlay, source)?;
        let mut contents = Vec::new();
        for ino in files {
            if answers.has_no_answer() {
                answers.note_unread(ino, None);
                continue;
            }
            match self.fetch_kept(ino, overlay, source) {
                Ok(content) => contents.extend(content),
                Err(error) if error.kind() == VfsErrorKind::Cancelled => return Err(error),
                Err(error) => {
                    tracing::warn!("a file at an ignored name stays a change: {error}");
                    answers.note_unread(ino, Some(&error));
                }
            }
        }
        Ok(contents)
    }

    /// Fails if something here cannot be read. The changes count as announced
    /// again then.
    fn walk_for_snapshot(&self, overlay: &Overlay, answers: &Answers) -> VfsResult<Walked> {
        let _alone = self.guard.exclusive();
        all_is_listed(overlay)?;
        let reads = overlay.begin_walk(StoreWalk::Snapshot);
        let mut nodes = LockedNodes::new(&self.states, overlay, answers);
        settle(&mut nodes, overlay)?;
        // `take` would find it as well, but only with the pins made.
        if nodes.missed() {
            return Ok(Walked::Missed(nodes.into_missed()));
        }
        let start = overlay.begin_snapshot();
        overlay.compact_index();
        let taken = take(&mut nodes, overlay, start, |nodes| {
            reads.check()?;
            let missed = || VfsError::unavailable("a rule file, a tree or a content is not here");
            (!nodes.missed()).then_some(()).ok_or_else(missed)
        });
        match taken {
            Ok(taken) => Ok(Walked::Taken(taken)),
            Err(_) if nodes.missed() => {
                overlay.keep_announced();
                Ok(Walked::Missed(nodes.into_missed()))
            }
            Err(error) => {
                overlay.reannounce();
                Err(nodes.blame(error))
            }
        }
    }

    /// Whether a snapshot may report anything: it does not wait for jj-daemon,
    /// so what an earlier jjfsd left counts as a change until a snapshot has
    /// looked. An error if something here cannot be read.
    pub fn has_changes(&self) -> VfsResult<bool> {
        let overlay = self.changes_here()?;
        let _alone = self.guard.exclusive();
        if overlay.has_restored_pending() {
            return Ok(true);
        }
        if self.may_skip_the_walk() && overlay.is_known_clean() {
            return Ok(false);
        }
        let generation = overlay.current_generation();
        let answers = Answers::default();
        let mut nodes = LockedNodes::new(&self.states, overlay, &answers);
        settle(&mut nodes, overlay)?;
        let changed = any_change(&mut nodes, overlay).map_err(|error| nodes.blame(error))?;
        if !changed && nodes.missed() && overlay.classifier().examination_due() {
            // An ignored file may be a change: a rule that says so is not here.
            return Ok(true);
        }
        if !changed {
            overlay.mark_clean(generation);
        }
        Ok(changed)
    }

    /// What a stop leaves behind if no snapshot comes any more. `None` if that
    /// may be more than is here: what an earlier jjfsd left in a directory that
    /// nobody has listed since. An error if something here cannot be read.
    pub fn changes_left(&self) -> VfsResult<Option<ChangesLeft>> {
        let overlay = self.changes_here()?;
        let _alone = self.guard.exclusive();
        let all_is_here = !overlay.has_restored_pending();
        if all_is_here && self.may_skip_the_walk() && overlay.is_known_clean() {
            return Ok(Some(ChangesLeft::default()));
        }
        let answers = Answers::default();
        let mut nodes = LockedNodes::new(&self.states, overlay, &answers);
        let left = count_and_record(&mut nodes, overlay).map_err(|error| nodes.blame(error))?;
        if !all_is_here {
            return Ok(None);
        }
        if left.count == 0 {
            overlay.mark_clean(left.generation);
        }
        Ok(Some(left))
    }

    pub(super) fn changes_here(&self) -> VfsResult<&Arc<Overlay>> {
        let none = || VfsError::failed_precondition("this workspace takes no changes");
        self.states.overlay().ok_or_else(none)
    }

    /// Not after a panic: what it broke may have no generation yet. After a
    /// restart the overlay itself wants a walk, if anything was left.
    fn may_skip_the_walk(&self) -> bool {
        !self.states.changes_ended()
    }

    pub(super) fn list_what_was_left(self: &Arc<Self>, overlay: &Overlay) -> VfsResult<()> {
        let Some(owner) = self.states.owner() else {
            return Ok(());
        };
        let op = OpContext::new(owner);
        // Parents first. One that is listed can bring back what is below it.
        for path in overlay.restored_dirs() {
            if let Err(error) = self.list(&op, &path) {
                return Err(VfsError::new(
                    error.kind(),
                    format!(
                        "cannot read the directory {path:?}, where an earlier jjfsd left \
                         something: {error}"
                    ),
                ));
            }
        }
        Ok(())
    }
}

impl CountsChanges for Workspace {
    fn changes_left(&self) -> VfsResult<Option<ChangesLeft>> {
        Workspace::changes_left(self)
    }

    fn at_the_next_start(&self) -> NextStart {
        NextStart::ShowsThem
    }
}

/// Looks at the ignored files again if the rules may have changed. What is not
/// ignored any more is a change from then on. Fails if one can't become that,
/// as nothing would report it.
pub(super) fn settle(nodes: &mut LockedNodes<'_>, overlay: &Overlay) -> VfsResult<()> {
    overlay.settle_detached(nodes);
    if overlay.classifier().reclassify_pending() {
        reclassify(nodes, overlay)?;
        nodes.check_splits()?;
    }
    Ok(())
}

pub(super) fn all_is_listed(overlay: &Overlay) -> VfsResult<()> {
    match overlay.restored_dirs().first() {
        None => Ok(()),
        Some(path) => Err(VfsError::internal(format!(
            "what an earlier jjfsd left in the directory {path:?} has not come back"
        ))),
    }
}
