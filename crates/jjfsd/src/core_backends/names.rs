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

//! How the entries of a directory come and go.
//!
//! * **In this order:** what can be missing or refused, the state in memory,
//!   the record in the index.
//! * **The inode locks order it.** The core holds that of the directory, and
//!   that of an entry that goes. The guard is held with others, so no lookup in
//!   another directory waits while the index is written.
//! * **A deletion is in no record** if the tree has the name: after a crash it
//!   is back as in the tree, as with the default jjfsd. The record of what was
//!   deleted goes, but if the disk refuses that line, a crash can bring the
//!   file back, too.
//! * **A file without a name** lives on while it is open. It writes no record
//!   from then on: its path may belong to another file by now, whose record
//!   that would replace.

use std::ffi::OsStr;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs_reimpl::types::INodeNo;

use super::directory::DirectoryBinding;
use super::inode_states::InodeStates;
use super::inode_states::Node;
use super::read_only;
use crate::name_rules::EntryChange;
use crate::name_rules::check_name;
use crate::overlay::Overlay;
use crate::snapshot::join_path;

/// A name before it changes.
struct Before<'a> {
    name: &'a OsStr,
    text: &'a str,
    /// Of the tree that the directory was read from, if any.
    base_path: Option<String>,
    /// What that tree has under the name.
    base_kind: Option<FileType>,
    /// What has the name now.
    child: Option<(InodeId, FileType)>,
}

impl Before<'_> {
    /// Its path in the tree, which is what times are stored for.
    fn tree_path(&self) -> Option<String> {
        Some(join_path(self.base_path.as_ref()?, self.text))
    }
}

impl DirectoryBinding {
    /// Runs `change`. A panic in it is the last thing that changes here, as in
    /// [`super::Workspace`], and the core gets an error. Unwinding through the
    /// core would poison its lock of this directory, and then nothing in it
    /// could be looked up any more.
    pub(super) fn change_names<T>(
        &self,
        change: impl FnOnce(&Self) -> VfsResult<T>,
    ) -> VfsResult<T> {
        let states = self.states()?;
        // One that waited for the directory while another panicked.
        if states.changes_ended() {
            return Err(read_only());
        }
        // Nothing half done is seen by a further change: there is none.
        let done = catch_unwind(AssertUnwindSafe(|| change(self)));
        done.unwrap_or_else(|_panic| {
            tracing::error!(directory = %self.ino(), "a change of a name in it panicked");
            states.end_changes();
            // If the panic came under this lock, every use of it fails already.
            if let Ok(mut inner) = self.lock() {
                inner.half_changed = true;
            }
            Err(VfsError::internal("a change of a name panicked"))
        })
    }

    /// `EROFS` if there can be no changes.
    fn changes(&self) -> VfsResult<(Arc<InodeStates>, Arc<Overlay>)> {
        let states = self.states()?;
        let overlay = states.overlay().cloned().ok_or_else(read_only)?;
        Ok((states, overlay))
    }

    /// Looks at `name`, which is to change. Fails if the listing is not here.
    fn before<'a>(&self, overlay: &Overlay, name: &'a OsStr) -> VfsResult<Before<'a>> {
        check_name(name, self.ino() == InodeId::ROOT)?;
        let text = name
            .to_str()
            .ok_or_else(|| VfsError::invalid_argument("not UTF-8"))?;
        let classifier = overlay.classifier();
        let mut inner = self.lock()?;
        let children = self.children(&mut inner)?;
        let child = children.get(name).map(|child| (child.ino, child.kind));
        inner.capture_base(classifier);
        Ok(Before {
            name,
            text,
            base_path: inner.tree.as_ref().map(|tree| tree.origin_path.clone()),
            base_kind: inner.table.base_kind(name),
            child,
        })
    }

    /// Takes the name of a file or symlink away. `None` if nothing has it.
    pub(super) fn remove(&self, name: &OsStr) -> VfsResult<Option<InodeId>> {
        let (states, overlay) = self.changes()?;
        let before = self.before(&overlay, name)?;
        let Some((child, kind)) = before.child else {
            return Ok(None);
        };
        if kind == FileType::Directory {
            return Err(read_only());
        }
        overlay.test_point("remove:begin");
        let classifier = overlay.classifier();
        let (dir, ino) = (INodeNo::from(self.ino()), INodeNo::from(child));
        {
            let mut inner = self.lock()?;
            self.children(&mut inner)?.remove(before.text);
            inner.table.forget_overlay_change(name);
        }
        overlay.test_point("remove:listed");
        let ignored = classifier.is_ignored_node(ino);
        classifier.removed(ino, Some(dir), name, false);
        // The record of a changed file goes too: nothing may bring it back.
        classifier.name_replaced(dir, &before.name.to_owned(), ino, false, false);
        if !ignored || classifier.name_count(ino) == 0 {
            match states.node(child) {
                Some(Node::File(state)) => state.unlink()?,
                Some(Node::Symlink(state)) => state.unlink()?,
                Some(Node::Directory(_)) | None => {}
            }
        }
        overlay.test_point("remove:recorded");
        // Of an ignored entry a snapshot could report nothing, unless the tree
        // has the name.
        let reported = before.base_kind.is_some() || !ignored;
        let change = reported.then(|| overlay.record_mutation());
        overlay.add_orphan(ino);
        self.changed(&states, &before, change)?;
        Ok(Some(child))
    }

    /// Notes that the name has changed: what depends on it is up to date then.
    /// With a generation, it is a change that a snapshot has to report.
    fn changed(
        &self,
        states: &InodeStates,
        before: &Before<'_>,
        generation: Option<u64>,
    ) -> VfsResult<()> {
        let mut own_time = false;
        if let Some(generation) = generation {
            let mut inner = self.lock()?;
            let change = EntryChange {
                generation,
                base_kind: before.base_kind,
            };
            inner.table.record(before.name.to_owned(), change);
            // The listing is no longer the tree's, which is what a restart
            // brings back.
            own_time = inner.recorded.take().is_some();
        }
        // No older time may come back.
        if let Some(path) = before.tree_path() {
            states.forget_times_below(&path);
        }
        if let (true, Some(path)) = (own_time, &before.base_path) {
            states.forget_time(path);
        }
        Ok(())
    }
}
