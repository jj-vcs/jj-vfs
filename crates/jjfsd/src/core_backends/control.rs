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
//! * **A checkout is refused**, as there is none yet. The changes stay changes,
//!   so the next snapshot reports them again.
//! * **`Internal`, not `Dirty`:** after `Dirty` jj-daemon asks again every
//!   second, without end.
//! * **The excludes of the settings are applied** before the first snapshot, so
//!   that it reports nothing that they ignore.

use std::sync::Arc;

use super::workspace::Workspace;
use crate::cas::TreeId;
use crate::control::ControlFailure;
use crate::control::ControlHandler;
use crate::control::SnapshotOutcome;
use crate::overlay::Overlay;
use crate::settings::Settings;

/// The [`ControlHandler`] of a mount with `--writable`.
pub struct WorkspaceControl {
    workspace: Arc<Workspace>,
    overlay: Arc<Overlay>,
}

impl WorkspaceControl {
    /// `overlay` has the changes of `workspace`.
    pub fn new(workspace: Arc<Workspace>, overlay: Arc<Overlay>) -> Self {
        Self { workspace, overlay }
    }
}

fn refuse_checkout() -> Result<(), ControlFailure> {
    tracing::warn!("refused a checkout: --writable cannot do one yet");
    Err(ControlFailure::Internal(
        "this jjfsd runs with --writable, which cannot do a checkout yet, so running the command \
         again does not help; the local changes are kept: stop this jjfsd and start the default \
         `jjfsd` with the same state directory instead"
            .to_owned(),
    ))
}

impl ControlHandler for WorkspaceControl {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        let outcome = self.workspace.snapshot();
        // The kernel caches nothing of this mount.
        drop(self.overlay.take_invalidations());
        outcome.map_err(|error| ControlFailure::Internal(error.to_string()))
    }

    fn checkout(&self, _root: &TreeId, _keep_after: Option<u64>) -> Result<(), ControlFailure> {
        refuse_checkout()
    }

    fn checkout_keeping(
        &self,
        _root: &TreeId,
        _keep_after: Option<u64>,
        _keep_paths: &[String],
    ) -> Result<(), ControlFailure> {
        refuse_checkout()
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

    fn apply_settings(&self, settings: &Settings) -> Result<(), ControlFailure> {
        self.overlay.apply_settings(settings);
        Ok(())
    }
}
