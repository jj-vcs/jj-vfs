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

//! The `Control` stream client (C-A). Owner: package A4; the types, the
//! [`ControlHandler`] trait and [`DirtySignal`] are the contract with package
//! A6, and [`run_control`] the one with the binary (A5).
//!
//! * Opens `VfsControl.Control` once per workspace after `Hello` and sends
//!   `ControlAttach` with [`ControlHandler::current_root`]. If jjfsd holds
//!   dirty entries ([`ControlHandler::has_dirty_entries`]), it sends
//!   `WorkspaceDirty` right after attaching, whatever the overlay's
//!   `dirty_announced` flag says.
//! * Serves requests one at a time, in the order they arrive (jj-daemon sends
//!   at most one at a time). Each `SnapshotRequest` and `CheckoutRequest` is
//!   answered exactly once, with the same request id: the handler's result, or
//!   `ControlError`.
//! * On a broken stream it reconnects once and attaches again; requests in
//!   flight are void. `FAILED_PRECONDITION` (jj-daemon does not serve the
//!   workspace) is final.
//! * **Threads.** Messages arrive on tokio. The handler is called inside
//!   `tokio::task::spawn_blocking`, never on a runtime thread, because it locks
//!   the inode store; it may call `Handle::block_on` for uploads, after
//!   releasing the store lock.
//! * `WorkspaceDirty` is sent whenever the overlay raises its [`DirtySignal`];
//!   the overlay decides when (the `dirty_announced` flag rule in the proto).

use std::sync::Arc;

use core_vfs::error::VfsResult;
use tokio::sync::mpsc;

use crate::cas::FileId;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;

/// What changed at one path, as reported by a snapshot (proto
/// `ChangedEntry`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ChangedEntryKind {
    File {
        file_id: FileId,
        executable: bool,
    },
    Symlink {
        target: String,
    },
    /// A whole clean subtree that moved, for example after a directory
    /// rename. Later entries below it apply on top.
    Tree {
        tree_id: TreeId,
    },
    /// Removes a file, a symlink or, recursively, a directory. A directory
    /// rename is `Deleted` at the old path plus `Tree` (or the entries) at
    /// the new one.
    Deleted,
}

/// One changed path: the current mount path, from the snapshot walk.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ChangedEntry {
    pub repo_path: String,
    pub kind: ChangedEntryKind,
}

/// The result of a snapshot (proto `SnapshotResult` without the request id).
/// Never contains `.jj`, ignore-filtered paths (v1alpha filters nothing) or
/// empty directories.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SnapshotOutcome {
    /// The `gen` counter at the start of the walk.
    pub snapshot_gen: u64,
    /// The root tree the entries apply to: the root served when the walk
    /// started.
    pub base_root_tree_id: TreeId,
    /// In walk order: a directory's entry before the entries below it.
    pub entries: Vec<ChangedEntry>,
}

/// Why a snapshot or checkout failed (proto `ControlErrorCode`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ControlFailure {
    /// The workspace changed beyond what the request allows.
    Dirty(String),
    /// Anything else.
    Internal(String),
}

/// jjfsd's side of snapshot and checkout, implemented by package A6. Every
/// method is called on a blocking thread, one at a time.
pub trait ControlHandler: Send + Sync + 'static {
    /// Walks the overlay, uploads dirty files, and reports the changes.
    /// Clears nothing.
    fn snapshot(&self) -> Result<SnapshotOutcome, ControlFailure>;

    /// Swaps the root to `root_tree_id`. With `keep_entries_after_gen`,
    /// drops dirty entries with `gen <= value` and keeps the rest; without
    /// it, fails with [`ControlFailure::Dirty`] if any dirty entry exists.
    fn checkout(
        &self,
        root_tree_id: &TreeId,
        keep_entries_after_gen: Option<u64>,
    ) -> Result<(), ControlFailure>;

    /// The root tree currently served, for `ControlAttach`.
    fn current_root(&self) -> TreeId;

    /// Whether any dirty entry exists, to re-announce after attaching.
    fn has_dirty_entries(&self) -> bool;
}

/// Raised by the overlay to send `WorkspaceDirty`. Cheap, non-blocking and
/// infallible, so it may be called with the store locked.
#[derive(Clone, Debug)]
pub struct DirtySignal {
    sender: mpsc::UnboundedSender<()>,
}

/// The `Control` stream's end of a [`DirtySignal`].
#[derive(Debug)]
pub struct DirtyReceiver {
    receiver: mpsc::UnboundedReceiver<()>,
}

impl DirtySignal {
    /// A signal and the receiver that [`run_control`] consumes.
    pub fn new() -> (DirtySignal, DirtyReceiver) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (DirtySignal { sender }, DirtyReceiver { receiver })
    }

    /// Queues one `WorkspaceDirty` message. Does nothing once the stream is
    /// gone.
    pub fn raise(&self) {
        // A closed receiver means jjfsd is shutting down; nothing to tell.
        let _ = self.sender.send(());
    }
}

impl DirtyReceiver {
    /// Waits for the next signal. Returns `false` once every
    /// [`DirtySignal`] is dropped.
    pub async fn recv(&mut self) -> bool {
        self.receiver.recv().await.is_some()
    }

    /// A pending signal, if any, without waiting.
    pub fn try_recv(&mut self) -> Option<()> {
        self.receiver.try_recv().ok()
    }
}

/// Runs the `Control` stream for `workspace` until it ends for good: attach,
/// serve requests through `handler`, forward `dirty` signals, reconnect
/// once. The binary spawns it on the runtime after mounting.
pub async fn run_control(
    channel: tonic::transport::Channel,
    workspace: WorkspaceRef,
    handler: Arc<dyn ControlHandler>,
    dirty: DirtyReceiver,
) -> VfsResult<()> {
    let _ = (channel, workspace, handler, dirty);
    todo!("A4: run_control")
}
