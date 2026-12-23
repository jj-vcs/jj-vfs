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
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::checkout::KernelCaches;
use super::checkout::READS_MAY_TAKE;
use super::checkout::Waits;
use super::checkout::tell;
use super::workspace::Workspace;
use crate::cas::TreeId;
use crate::control::ControlFailure;
use crate::control::ControlHandler;
use crate::control::SnapshotOutcome;
use crate::overlay::Overlay;
use crate::settings::Settings;
use crate::settling::NextStart;

/// The [`ControlHandler`] of a mount with `--writable`.
pub struct WorkspaceControl {
    workspace: Arc<Workspace>,
    overlay: Arc<Overlay>,
    kernel: Box<dyn KernelCaches>,
    /// See [`READS_MAY_TAKE`].
    reads_may_take: Duration,
    /// Whether jj-daemon still waits for the answer to the running request.
    is_awaited: AtomicBool,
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
            reads_may_take: READS_MAY_TAKE,
            is_awaited: AtomicBool::new(true),
        }
    }

    /// Ends the reads that hold up a checkout after another time.
    #[must_use]
    pub fn with_reads_that_take(mut self, limit: Duration) -> Self {
        self.reads_may_take = limit;
        self
    }
}

impl ControlHandler for WorkspaceControl {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        let outcome = self.workspace.snapshot();
        // Names that it split off a file are inodes of their own now.
        tell(&*self.kernel, &self.overlay.take_invalidations());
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

    fn has_dirty_entries(&self) -> bool {
        self.workspace.has_changes().unwrap_or_else(|error| {
            tracing::error!("cannot tell whether the workspace is dirty: {error}");
            // Announcing too often is harmless; missing a change is not.
            true
        })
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
        self.overlay.apply_settings(settings);
        Ok(())
    }
}
