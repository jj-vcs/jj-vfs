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

//! Answers jj-daemon for a mount that shows local changes and cannot hand them
//! over yet.
//!
//! * **Every snapshot and checkout is refused.** "Nothing changed" would be
//!   untrue as soon as an earlier jjfsd left a change, and jj-daemon would then
//!   move the workspace on without it.
//! * **`Internal`, not `Dirty`:** after `Dirty` jj-daemon asks again every
//!   second, without end.

use crate::cas::TreeId;
use crate::control::ControlFailure;
use crate::control::ControlHandler;
use crate::control::SnapshotOutcome;

/// The [`ControlHandler`] of a mount with `--writable`.
pub struct RefusingControl {
    root: TreeId,
}

impl RefusingControl {
    /// `root` is the tree under the changes, from the start to the end.
    pub fn new(root: TreeId) -> Self {
        Self { root }
    }
}

fn refused<T>(what: &str) -> Result<T, ControlFailure> {
    tracing::warn!("refused a {what}: --writable cannot do one yet");
    Err(ControlFailure::Internal(format!(
        "this jjfsd runs with --writable, which cannot do a {what} yet, so running the command \
         again does not help; the local changes are kept: stop this jjfsd and start the default \
         `jjfsd` with the same state directory instead"
    )))
}

impl ControlHandler for RefusingControl {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        refused("snapshot")
    }

    fn checkout(&self, _root: &TreeId, _keep_after: Option<u64>) -> Result<(), ControlFailure> {
        refused("checkout")
    }

    fn checkout_keeping(
        &self,
        _root: &TreeId,
        _keep_after: Option<u64>,
        _keep_paths: &[String],
    ) -> Result<(), ControlFailure> {
        refused("checkout")
    }

    fn current_root(&self) -> TreeId {
        self.root.clone()
    }

    /// It cannot tell. The start has announced what may be a change.
    fn has_dirty_entries(&self) -> bool {
        false
    }
}
