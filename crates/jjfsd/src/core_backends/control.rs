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

//! Answers jj-daemon for a [`Workspace`] with local changes.
//!
//! The excludes of the settings are applied before the first snapshot, so that
//! it reports nothing that they ignore.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::checkout::KernelCaches;
use super::checkout::READS_MAY_TAKE;
use super::checkout::Waits;
use super::start::Began;
use super::start::LOOK_MAY_TAKE;
use super::workspace::Workspace;
use crate::cas::TreeId;
use crate::checkout::Invalidations;
use crate::control::ControlFailure;
use crate::control::ControlHandler;
use crate::control::SnapshotOutcome;
use crate::overlay::Overlay;
use crate::settings::Settings;
use crate::settling::NextStart;

/// How long a snapshot that gave a name of a hard link a file of its own waits
/// for the kernel to hear of it. Then it fails, and the next one waits again.
const SPLITS_MAY_TAKE: Duration = Duration::from_secs(5);

/// The [`ControlHandler`] of a mount that takes changes.
pub struct WorkspaceControl {
    workspace: Arc<Workspace>,
    overlay: Arc<Overlay>,
    kernel: Box<dyn KernelCaches>,
    /// What the kernel has not heard of yet for sure. Only one snapshot runs at
    /// a time, so its lock is held while that waits.
    split: Mutex<Invalidations>,
    /// See [`READS_MAY_TAKE`].
    reads_may_take: Duration,
    /// See [`SPLITS_MAY_TAKE`].
    splits_may_take: Duration,
    /// Whether jj-daemon still waits for the answer to the running request.
    is_awaited: AtomicBool,
    look: Arc<Mutex<Look>>,
}

/// How far it is known whether an earlier jjfsd left a change.
#[derive(Default)]
struct Look {
    /// Whether there was a reason to look yet.
    begun: bool,
    /// Whether the last look found no change, or the user has been told that
    /// files are back. If not, the next stream is a reason to look again.
    is_answered: bool,
    running: usize,
    /// The last look found none, when the classifier had asked for this many
    /// examinations.
    none_at: Option<u64>,
}

/// Counts a look as running, however it ends.
struct Running(Arc<Mutex<Look>>);

impl Running {
    fn new(look: &Arc<Mutex<Look>>) -> Self {
        let mut state = locked(look);
        (state.begun, state.none_at) = (true, None);
        state.running += 1;
        Self(look.clone())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        locked(&self.0).running -= 1;
    }
}

/// A panic leaves nothing half done in it.
fn locked(look: &Mutex<Look>) -> MutexGuard<'_, Look> {
    look.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WorkspaceControl {
    /// `overlay` has the changes of `workspace`, which `kernel` shows.
    pub fn new(
        workspace: Arc<Workspace>,
        overlay: Arc<Overlay>,
        kernel: Box<dyn KernelCaches>,
    ) -> Self {
        Self {
            workspace,
            overlay,
            kernel,
            split: Mutex::default(),
            reads_may_take: READS_MAY_TAKE,
            splits_may_take: SPLITS_MAY_TAKE,
            is_awaited: AtomicBool::new(true),
            look: Arc::default(),
        }
    }

    /// A look that still runs announces itself what it finds.
    fn has_changes_for_an_attach(&self) -> bool {
        let asked = self.overlay.classifier().examinations_asked();
        let is_left_to_the_look = {
            let look = locked(&self.look);
            !look.begun || look.running > 0 || look.none_at == Some(asked)
        };
        if is_left_to_the_look && self.overlay.classifier().examination_due() {
            return !self.overlay.writes_retired();
        }
        self.has_dirty_entries()
    }

    /// In the background, as it asks jj-daemon for rules and trees.
    fn look_for_what_was_left(&self) {
        let running = Running::new(&self.look);
        let (workspace, overlay) = (self.workspace.clone(), self.overlay.clone());
        // Now, and not on that thread: it may start late.
        let began = Began::now(&overlay);
        self.workspace.source.runtime.spawn_blocking(move || {
            overlay.test_point("start:scheduled");
            let none_at = workspace.look_for_left(began, LOOK_MAY_TAKE);
            let mut look = locked(&running.0);
            look.is_answered = none_at.is_some() || overlay.has_told_of_files();
            look.none_at = none_at;
        });
    }

    #[cfg(test)]
    pub(super) fn looks_at_the_start(&self) -> bool {
        locked(&self.look).running > 0
    }

    /// Ends the reads that hold up a checkout after another time.
    #[must_use]
    pub fn with_reads_that_take(mut self, limit: Duration) -> Self {
        self.reads_may_take = limit;
        self
    }

    /// Has a snapshot wait another time for the kernel.
    #[must_use]
    pub fn with_splits_that_take(mut self, limit: Duration) -> Self {
        self.splits_may_take = limit;
        self
    }
}

impl ControlHandler for WorkspaceControl {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        let outcome = self.workspace.snapshot();
        // Names that it split off a file are inodes of their own now.
        let mut split = self.split.lock().unwrap_or_else(PoisonError::into_inner);
        split.merge(self.overlay.take_invalidations());
        let told = self
            .workspace
            .tell_split(&*self.kernel, &split, self.splits_may_take);
        // Kept after a failure, for the next one: that has nothing to split.
        let outcome = outcome.and_then(|outcome| told.map(|()| outcome));
        if outcome.is_ok() {
            *split = Invalidations::default();
        }
        outcome.map_err(|error| ControlFailure::Internal(error.to_string()))
    }

    fn checkout(&self, root: &TreeId, keep_after: Option<u64>) -> Result<(), ControlFailure> {
        self.checkout_keeping(root, keep_after, &[])
    }

    fn checkout_keeping(
        &self,
        root: &TreeId,
        keep_after: Option<u64>,
        keep_paths: &[String],
    ) -> Result<(), ControlFailure> {
        let waits = Waits {
            reads_may_take: self.reads_may_take,
            is_awaited: &|| self.is_awaited.load(Ordering::SeqCst),
        };
        self.workspace
            .checkout(root, keep_after, keep_paths, &*self.kernel, &waits)
    }

    fn answers_are_awaited(&self, awaited: bool) {
        self.is_awaited.store(awaited, Ordering::SeqCst);
    }

    fn keeps_paths(&self) -> bool {
        true
    }

    fn current_root(&self) -> TreeId {
        self.overlay.root_tree_id()
    }

    /// If not, the mount may end while jj-daemon can take no snapshot. So what
    /// an earlier jjfsd left counts, unless the look has found no change in it:
    /// only a snapshot would tell more.
    ///
    /// After a refusal of jj-daemon, a write that comes after this answer is
    /// still taken. The stop tells of it with status 3, and the next start
    /// shows it. To refuse it would lose what a program has stored through a
    /// mapping, and no error would say so.
    fn has_dirty_entries(&self) -> bool {
        let none_at = {
            let look = locked(&self.look);
            look.none_at.filter(|_| look.running == 0)
        };
        if none_at.is_some_and(|asked| self.workspace.has_only_ignored_files(asked)) {
            return false;
        }
        self.workspace.has_changes().unwrap_or_else(|error| {
            tracing::error!("cannot tell whether the workspace is dirty: {error}");
            // Announcing too often is harmless; missing a change is not.
            true
        })
    }

    /// First it forgets what was announced to an earlier stream, and only then
    /// it looks. So a write in between announces itself, is seen here, or both.
    fn attaches_with_changes(&self) -> bool {
        self.overlay.forget_announcement();
        self.overlay.test_point("attach:forgotten");
        let attaches_with_changes = self.has_changes_for_an_attach();
        if attaches_with_changes {
            // The attach tells of them.
            self.overlay.keep_announced();
        }
        attaches_with_changes
    }

    fn unsaved_changes(&self) -> Option<usize> {
        let left = self.workspace.changes_left();
        let left = left.inspect_err(|error| tracing::warn!("cannot count the changes: {error}"));
        left.ok().flatten().map(|left| left.count)
    }

    fn set_read_only(&self, read_only: bool) {
        self.workspace.set_read_only(read_only);
    }

    fn at_the_next_start(&self) -> NextStart {
        NextStart::ShowsThem
    }

    fn apply_settings(&self, settings: &Settings) -> Result<(), ControlFailure> {
        let changed = self.overlay.apply_settings(settings);
        let is_open = {
            let look = locked(&self.look);
            !look.begun || look.running == 0 && !look.is_answered
        };
        if changed || is_open {
            self.look_for_what_was_left();
        }
        Ok(())
    }
}
