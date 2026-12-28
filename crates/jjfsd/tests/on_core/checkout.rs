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

//! The `Control` handler of a mount: that of `jjfsd`, with uploads
//! through the client that a test names.

use std::sync::Arc;

use crate::cas::CasClient;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::control::ControlFailure;
use crate::control::ControlHandler;
use crate::control::SnapshotOutcome;
use crate::error::VfsError;
use crate::error::VfsResult;
use crate::overlay::Overlay;
use crate::read_only::WriteGate;
use crate::settings::Settings;
use crate::settling::NextStart;
use crate::snapshot::ChangesLeft;
use crate::vfs_core::VfsCore;
use crate::write_support::owner;

pub struct JjControlHandler {
    fs: Arc<VfsCore>,
    overlay: Arc<Overlay>,
    client: Arc<dyn CasClient>,
}

impl JjControlHandler {
    pub fn new(
        fs: Arc<VfsCore>,
        overlay: Arc<Overlay>,
        client: Arc<dyn CasClient>,
        _: WorkspaceRef,
    ) -> Self {
        Self {
            fs,
            overlay,
            client,
        }
    }

    /// One that never closes: the workspace itself refuses changes, so a
    /// `GatedFilesystem` with this gate shows what it does.
    pub fn write_gate(&self) -> Arc<WriteGate> {
        WriteGate::new()
    }

    pub fn changed_entry_count(&self) -> VfsResult<usize> {
        self.changes_left().map(|left| left.count)
    }

    /// Only jj-daemon can tell of what nobody has listed since the start.
    pub fn changes_left(&self) -> VfsResult<ChangesLeft> {
        let left = self.fs.workspace().changes_left()?;
        left.ok_or_else(|| VfsError::unavailable("not all that was left is known"))
    }

    fn with_client<T>(&self, call: impl FnOnce(&dyn ControlHandler) -> T) -> T {
        let _client = self.fs.client.replaced_by(self.client.clone());
        let answer = call(self.fs.control());
        self.fs.send_invalidations();
        answer
    }
}

impl ControlHandler for JjControlHandler {
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure> {
        self.with_client(|control| control.snapshot())
    }

    fn checkout(&self, root: &TreeId, keep_after: Option<u64>) -> Result<(), ControlFailure> {
        let done = self.with_client(|control| control.checkout(root, keep_after));
        self.fs.forget_removed(owner(), self.overlay.orphans());
        done
    }

    fn checkout_keeping(
        &self,
        root: &TreeId,
        keep_after: Option<u64>,
        keep_paths: &[String],
    ) -> Result<(), ControlFailure> {
        self.with_client(|control| control.checkout_keeping(root, keep_after, keep_paths))
    }

    fn attaches_with_changes(&self) -> bool {
        self.with_client(|control| control.attaches_with_changes())
    }

    fn answers_are_awaited(&self, awaited: bool) {
        self.fs.control().answers_are_awaited(awaited);
    }

    fn keeps_paths(&self) -> bool {
        self.fs.control().keeps_paths()
    }

    fn current_root(&self) -> TreeId {
        self.fs.control().current_root()
    }

    fn has_dirty_entries(&self) -> bool {
        self.with_client(|control| control.has_dirty_entries())
    }

    fn unsaved_changes(&self) -> Option<usize> {
        self.with_client(|control| control.unsaved_changes())
    }

    fn set_read_only(&self, read_only: bool) {
        self.fs.control().set_read_only(read_only);
    }

    fn at_the_next_start(&self) -> NextStart {
        self.fs.control().at_the_next_start()
    }

    fn apply_settings(&self, settings: &Settings) -> Result<(), ControlFailure> {
        self.with_client(|control| control.apply_settings(settings))
    }
}
