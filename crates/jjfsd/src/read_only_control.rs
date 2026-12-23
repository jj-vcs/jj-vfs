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
//! Answers jj-daemon for a mount that only shows one committed tree.
//!
//! * **A snapshot says "nothing changed"**, and names the tree that the mount
//!   shows as its base. That is the truth, always: the mount takes no changes,
//!   and one with changes of an earlier jjfsd does not start (see
//!   [`crate::read_only_state`]). So every command works that leaves the tree
//!   of `@` as it is. jj-daemon takes no more from the answer: it compares the
//!   base with the tree of `@`, and asks for a checkout if they differ.
//! * **A checkout to the shown tree is done** as it is asked for, whatever it
//!   says to keep: there is no change to drop, and no file goes away.
//! * **A checkout to any other tree is refused**, and the command with it. The
//!   mount goes on showing its tree and says so in every answer, so the
//!   recorded `@` and the shown tree never pass for the same. That includes an
//!   `@` that was moved with `--ignore-working-copy`: commands that look at the
//!   mount are refused until a restart shows the tree of the new `@`.
//! * **`Internal`, not `Dirty`:** jj-daemon asks again every second after
//!   `Dirty`, without end, as if there were changes to save first. After
//!   `Internal` it fails the command with our message, adds the hint to run it
//!   again (which the message contradicts), and retries on its own with a
//!   growing pause.

use crate::cas::TreeId;
use crate::control::ControlFailure;
use crate::control::ControlHandler;
use crate::control::SnapshotOutcome;

/// The [`ControlHandler`] of a read-only mount.
pub struct ReadOnlyControl {
    root: TreeId,
}

impl ReadOnlyControl {
    /// `root` is the tree that the mount shows, from its start to its end.
    pub fn new(root: TreeId) -> Self {
        Self { root }
    }
}

impl ControlHandler for ReadOnlyControl {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        Ok(SnapshotOutcome {
            // The counter of changes, which starts at 0.
            snapshot_gen: 0,
            base_root_tree_id: self.root.clone(),
            entries: Vec::new(),
        })
    }

    fn checkout(&self, root: &TreeId, _keep_after: Option<u64>) -> Result<(), ControlFailure> {
        if *root == self.root {
            return Ok(());
        }
        tracing::warn!(shown = %self.root, asked = %root, "refused a checkout: the mount is read-only");
        Err(ControlFailure::Internal(
            "this build of jjfsd serves the workspace read-only and cannot do a checkout to \
             another tree, so running the command again does not help; the same command with \
             --ignore-working-copy does not need the mount, which shows the new `@` once this \
             jjfsd is started again; to work here, stop this jjfsd and start the default `jjfsd` \
             instead"
                .to_owned(),
        ))
    }

    fn checkout_keeping(
        &self,
        root: &TreeId,
        keep_after: Option<u64>,
        _keep_paths: &[String],
    ) -> Result<(), ControlFailure> {
        self.checkout(root, keep_after)
    }

    fn current_root(&self) -> TreeId {
        self.root.clone()
    }

    fn has_dirty_entries(&self) -> bool {
        false
    }
}
