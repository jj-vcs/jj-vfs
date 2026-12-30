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

//! Takes inodes that nobody needs out of memory.
//!
//! * **What goes:** an inode that nobody uses ([`Uses`]), that has no open
//!   file, and that its parent can make again from the tree as it is now. A
//!   directory takes its listing along, so it goes only after every inode below
//!   it. Going is the reverse of the first lookup: the number goes back to the
//!   parent's listing.
//! * **What was removed goes, too,** once nobody can get to it: it has no name,
//!   no open handle and no reference. A program may have looked a file up just
//!   before and open it just after, so the bytes stay as long as the inode.
//!   They are deleted only once the index says so and is synced. If that or the
//!   deletion fails, a later turn or snapshot tries again. What is left at the
//!   end is in `lost-*` after the next start.
//! * **What is not known stays.** The states say what they can be made again
//!   from (`made_again_from`), and name each of their fields for it, so that a
//!   new field does not compile before somebody has decided. A node without a
//!   state, as those of `.jj`, stays, and so does the root.
//! * **Who counts.** A request that answers with an entry counts the reference
//!   it is about to give before it lets the workspace's guard go. That is each
//!   lookup and each new entry. The transport gives back what the kernel forgot
//!   ([`Workspace::forgotten`]). So an answer that is on its way keeps its
//!   inode, whatever the kernel forgets meanwhile.
//! * **A lookup that waits** for jj-daemon keeps the inode it has found until
//!   it is answered.
//! * **Who removes.** Requests only put numbers in a queue. One job on the
//!   runtime's blocking threads takes them out, and checks everything under the
//!   exclusive guard, where nothing can change. Whatever ended the last use
//!   queues the number, so one that had to stay is looked at again.
//! * **Removals in a row share a sync.** The next request of a program can wait
//!   while the file system syncs, so the job makes a [`PAUSE`] between a sync
//!   and its next turn. A removal that comes alone starts a turn at once. A
//!   kill during the pause leaves the bytes of what was removed meanwhile, for
//!   `lost-*`. The end does not wait for it.
//! * **Every request waits for the guard,** so a turn ends after [`TURN`]
//!   inodes or entries of listings. What a listing holds is freed after it.
//! * **Locks:** the table here is taken for one access and calls nothing. The
//!   lock for deleting bytes is held while the disk works, and taken before all
//!   others.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::hash::BuildHasher;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::vfs_core::EntryResult;
use core_vfs::core_vfs::vfs_core::LookupResult;

use super::NotLocal;
use super::file::FileState;
use super::inode_states::Node;
use super::workspace::Workspace;

#[cfg(test)]
mod tests;

/// How much one turn looks at under the exclusive guard: each inode counts one,
/// and each entry of a directory's listing. Only one listing can exceed it.
const TURN: usize = 256;

/// From one sync for removed files to the next turn, at least. Short, as a kill
/// meanwhile leaves the bytes of what was removed since.
const PAUSE: Duration = Duration::from_millis(10);

/// Who uses an inode, besides open files, which the core counts.
#[derive(Default)]
struct Use {
    /// References that were given away and not taken back.
    given: u64,
    /// Lookups that found it and have no answer yet.
    lookups: u32,
    /// Open directory handles.
    directories: u32,
}

#[derive(Default)]
struct Table {
    /// Without an entry, nobody uses it.
    used: HashMap<InodeId, Use>,
    /// Numbers to look at. Each is there once, so there are never more than
    /// inodes that exist or have just gone.
    queue: VecDeque<InodeId>,
    queued: HashSet<InodeId>,
    /// When the bytes of removed files were last deleted, after a sync.
    synced: Option<Instant>,
    /// The mount is gone, so there are no more pauses.
    ending: bool,
    /// A job takes numbers out of the queue.
    running: bool,
    /// Removed files that are out of the store, and whose bytes are to go.
    removed: Vec<(InodeId, Arc<FileState>)>,
}

impl Table {
    /// Until when the next turn has to wait. That can be over.
    fn pause_ends(&self) -> Option<Instant> {
        if self.ending || self.queue.len() >= TURN {
            return None;
        }
        self.synced.map(|synced| synced + PAUSE)
    }
}

/// Which inodes are used, and which may not be needed any more.
#[derive(Default)]
pub(super) struct Uses {
    table: Mutex<Table>,
    /// Told when a pause is over before its time.
    go_on_now: Condvar,
    /// Held by who deletes bytes, so that the end waits for the job.
    deleting: Mutex<()>,
}

impl Uses {
    /// Nothing under this lock can panic half-way through a change.
    fn table(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, ino: InodeId, add: impl FnOnce(&mut Use)) {
        add(self.table().used.entry(ino).or_default());
    }

    /// Whether that was the last use of `ino`.
    fn end(&self, ino: InodeId, end: impl FnOnce(&mut Use)) -> bool {
        let mut table = self.table();
        let Some(found) = table.used.get_mut(&ino) else {
            tracing::warn!(%ino, "an inode was given back that nobody uses");
            return false;
        };
        end(found);
        let Use {
            given: 0,
            lookups: 0,
            directories: 0,
        } = found
        else {
            return false;
        };
        table.used.remove(&ino);
        give_back_room(&mut table.used);
        true
    }

    pub(super) fn is_used(&self, ino: InodeId) -> bool {
        self.table().used.contains_key(&ino)
    }

    pub(super) fn open_directory(&self, ino: InodeId) {
        self.add(ino, |found| found.directories += 1);
    }

    fn queue(&self, ino: InodeId) {
        let mut table = self.table();
        if table.queued.insert(ino) {
            table.queue.push_back(ino);
            if table.queue.len() == TURN {
                self.go_on_now.notify_all();
            }
        }
    }

    /// Waits as long as the next turn has to, at most [`PAUSE`].
    fn pause(&self) {
        let mut table = self.table();
        while let Some(end) = table.pause_ends() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let waited = self.go_on_now.wait_timeout(table, left);
            table = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// No turn waits from here on.
    fn end_pauses(&self) {
        self.table().ending = true;
        self.go_on_now.notify_all();
    }

    fn next(&self) -> Option<InodeId> {
        let mut table = self.table();
        let ino = table.queue.pop_front()?;
        table.queued.remove(&ino);
        Some(ino)
    }

    /// Whether the caller has to start the job.
    fn start(&self) -> bool {
        !std::mem::replace(&mut self.table().running, true)
    }

    /// Whether the job has more to do. If not, it has ended.
    fn go_on(&self) -> bool {
        let mut table = self.table();
        if table.queue.is_empty() {
            // With the room of the longest queue so far.
            table.queue = VecDeque::new();
            table.queued = HashSet::new();
            table.running = false;
        }
        table.running
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub(super) fn is_quiet(&self) -> bool {
        let table = self.table();
        table.queue.is_empty() && !table.running
    }
}

/// A map keeps the room it once needed. Frees most of it once few entries are
/// left, seldom enough to cost nothing.
pub(super) fn give_back_room<K: Eq + Hash, V, S: BuildHasher>(map: &mut HashMap<K, V, S>) {
    if map.capacity() > 1024 && map.len() < map.capacity() / 8 {
        map.shrink_to(map.len() * 2);
    }
}

/// What one request that answers with an entry has found, until it is answered.
pub(super) struct Search {
    workspace: Arc<Workspace>,
    waits_for: Mutex<Option<InodeId>>,
}

impl Search {
    pub(super) fn new(workspace: &Arc<Workspace>) -> Self {
        Self {
            workspace: Arc::clone(workspace),
            waits_for: Mutex::default(),
        }
    }

    /// To call for an entry that the request has made, under the guard that it
    /// was made with.
    pub(super) fn give(&self, entry: &EntryResult) {
        let uses = &self.workspace.uses;
        uses.add(entry.attr.ino, |found| found.given += 1);
    }

    /// To call with the core's answer to a lookup in `parent`, under the guard
    /// that the core was called with.
    pub(super) fn note(&self, parent: InodeId, answer: &VfsResult<LookupResult>) {
        match answer {
            Ok(LookupResult::Found(entry)) => self.give(entry),
            Ok(LookupResult::NotFound { .. }) => {}
            Err(error) => {
                if let Some(NotLocal { ino, .. }) = NotLocal::of(error)
                    && ino != parent
                {
                    self.wait_for(Some(ino));
                }
            }
        }
    }

    /// The reference to `ino` that was counted is not given after all.
    pub(super) fn withdraw(&self, ino: InodeId) {
        self.workspace.forgotten(ino, 1);
    }

    fn wait_for(&self, ino: Option<InodeId>) {
        let uses = &self.workspace.uses;
        if let Some(ino) = ino {
            uses.add(ino, |found| found.lookups += 1);
        }
        let before = std::mem::replace(
            &mut *self
                .waits_for
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            ino,
        );
        if let Some(ino) = before
            && uses.end(ino, |found| found.lookups = found.lookups.saturating_sub(1))
        {
            self.workspace.unused(ino);
        }
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        self.wait_for(None);
    }
}

/// Empties the queue.
struct Job {
    uses: Arc<Uses>,
    /// Weak, so that the job does not keep a workspace whose session is over,
    /// nor its state directory during a pause.
    workspace: Weak<Workspace>,
    ended: bool,
}

impl Job {
    fn run(mut self) {
        let mut count = 0;
        while self.uses.go_on() {
            self.uses.pause();
            let Some(workspace) = self.workspace.upgrade() else {
                return;
            };
            count += workspace.retire_some().gone;
        }
        self.ended = true;
        if count > 0 {
            tracing::debug!(count, "inodes left memory");
        }
    }
}

impl Drop for Job {
    /// After a panic, or if the runtime did not run it, the next number starts
    /// another one.
    fn drop(&mut self) {
        if !self.ended {
            self.uses.table().running = false;
        }
    }
}

/// What a turn did.
struct Turn {
    /// How many inodes went.
    gone: usize,
    /// Nothing was queued at its end, while it still had the guard. So no other
    /// turn had taken a number and not listed the bytes that go with it.
    emptied: bool,
}

/// What a turn took out.
#[derive(Default)]
struct Gone {
    /// The last reference to each state, which frees its listing.
    states: Vec<Node>,
    parents: HashSet<InodeId>,
}

impl Workspace {
    /// Takes back `references` to `ino`: each answer with its entry gave one,
    /// of a lookup or of what made it. The transport calls this when the kernel
    /// has forgotten the inode. Never waits.
    pub fn forgotten(self: &Arc<Self>, ino: InodeId, references: u64) {
        let last = self.uses.end(ino, |found| {
            if references > found.given {
                tracing::warn!(%ino, references, given = found.given, "forgotten too often");
            }
            found.given = found.given.saturating_sub(references);
        });
        if last {
            self.unused(ino);
        }
    }

    pub(super) fn directory_closed(self: &Arc<Self>, ino: InodeId) {
        // `releasedir` needs no `opendir` before, so there may be no entry.
        if self.uses.is_used(ino)
            && self.uses.end(ino, |found| {
                found.directories = found.directories.saturating_sub(1);
            })
        {
            self.unused(ino);
        }
    }

    pub(super) fn file_closed(self: &Arc<Self>, ino: InodeId) {
        if !self.uses.is_used(ino) {
            self.unused(ino);
        }
    }

    /// A use of `ino` has ended, and there may be no other.
    fn unused(self: &Arc<Self>, ino: InodeId) {
        self.uses.queue(ino);
        if self.uses.start() {
            let job = Job {
                uses: Arc::clone(&self.uses),
                workspace: Arc::downgrade(self),
                ended: false,
            };
            // Nobody waits for it.
            drop(self.source.runtime.spawn_blocking(move || job.run()));
        }
    }

    /// One turn of the job.
    fn retire_some(&self) -> Turn {
        let mut gone = Gone::default();
        let emptied;
        {
            let _alone = self.guard.exclusive();
            #[cfg(test)]
            let start = std::time::Instant::now();
            let mut seen = 0;
            while seen < TURN
                && let Some(ino) = self.uses.next()
            {
                seen += 1;
                // An error: a panic has left a state half-changed. It stays.
                if let Err(error) = self.retire(ino, &mut seen, &mut gone) {
                    tracing::warn!(%ino, %error, "an inode stays in memory");
                }
            }
            #[cfg(test)]
            self.turns.lock().unwrap().push(start.elapsed());
            emptied = self.uses.table().queue.is_empty();
        }
        for parent in gone.parents {
            if !self.uses.is_used(parent) {
                self.uses.queue(parent);
            }
        }
        self.delete_bytes();
        Turn {
            gone: gone.states.len(),
            emptied,
        }
    }

    /// Lets go of what lost its last name without a request of the kernel for
    /// it, as in a checkout or a snapshot, and of what those have made for
    /// themselves. All else is queued by the end of its last use, and so is
    /// what somebody still uses.
    pub(super) fn retire_removed(self: &Arc<Self>) {
        let Some(overlay) = self.states.overlay() else {
            return;
        };
        let made = std::mem::take(&mut *self.states.made_unasked());
        let removed = overlay.orphans().into_iter().map(InodeId::from);
        for ino in removed.chain(made) {
            if !self.uses.is_used(ino) {
                self.unused(ino);
            }
        }
    }

    /// Lets go of all that was removed, whatever references were counted. Only
    /// for the end, and only if the mount is gone for certain: until then the
    /// kernel can write back.
    ///
    /// Waits for a turn of the job, which is short and in memory, and for the
    /// disk that the index and the deletions need, but not for a pause of the
    /// job. Nothing here asks jj-daemon. There is no deadline, and nobody
    /// listens to signals any more, so on a disk that stands still only
    /// `SIGKILL` ends the process. The next start then moves the bytes that are
    /// left to `lost-*`.
    pub fn mount_gone(&self) {
        let Some(overlay) = self.states.overlay() else {
            return;
        };
        self.uses.end_pauses();
        self.uses.table().used.clear();
        for ino in overlay.orphans() {
            self.uses.queue(ino.into());
        }
        // An empty queue alone does not say that all is done: the job may have
        // taken the last number, and be about to list its bytes. A turn that
        // sees it empty under the guard has waited for that. After the guard it
        // may queue the directories of what it took out, which go, too.
        while !self.retire_some().emptied || !self.uses.table().queue.is_empty() {}
    }

    /// Logs who keeps the bytes of removed files, for an end that leaves them.
    pub fn log_removed(&self) {
        let Some(overlay) = self.states.overlay() else {
            return;
        };
        let open: Vec<InodeId> = self.handles().values().copied().collect();
        let table = self.uses.table();
        for ino in overlay.orphans().into_iter().map(InodeId::from) {
            tracing::debug!(
                %ino,
                references = table.used.get(&ino).map_or(0, |found| found.given),
                handles = open.iter().filter(|open| **open == ino).count(),
                queued = table.queued.contains(&ino),
                running = table.running,
                "a removed file is still there"
            );
        }
        for (ino, _) in &table.removed {
            tracing::debug!(%ino, "the bytes of a removed file are still to be deleted");
        }
    }

    /// Whether bytes of removed files are left, for one because the index had
    /// no room to say that they are removed.
    pub(super) fn has_bytes_to_delete(&self) -> bool {
        !self.uses.table().removed.is_empty()
    }

    /// Deletes the bytes of the removed files that are out of the store. Waits
    /// for the disk, so call it without a guard.
    pub(super) fn delete_bytes(&self) {
        let deleting = &self.uses.deleting;
        let _alone = deleting.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(overlay) = self.states.overlay() else {
            return;
        };
        if overlay.classifier().has_undeleted() {
            overlay.classifier().delete_again();
        }
        let files = std::mem::take(&mut self.uses.table().removed);
        if files.is_empty() {
            return;
        }
        overlay.test_point("bytes:left");
        // A restart must not find a record without its bytes.
        if let Err(error) = overlay.classifier().sync_index_apart() {
            tracing::warn!(
                files = files.len(),
                %error,
                "cannot record that files were removed, so their bytes stay for now"
            );
            self.uses.table().removed.extend(files);
            return;
        }
        overlay.test_point("bytes:recorded");
        for (ino, file) in files {
            if let Err(error) = file.delete_bytes() {
                tracing::warn!(%ino, %error, "the bytes of a removed file stay");
            }
        }
        self.uses.table().synced = Some(Instant::now());
    }

    /// Takes `ino` out of the store if it can go. The caller has the exclusive
    /// guard.
    fn retire(&self, ino: InodeId, seen: &mut usize, gone: &mut Gone) -> VfsResult<()> {
        if self.uses.is_used(ino) {
            return Ok(());
        }
        let (Some(node), Some(names)) = (self.states.node(ino), self.closed(ino)) else {
            return Ok(());
        };
        let parent = match names[..] {
            [] if node.is_unlinked()? => {
                self.retire_removed_node(ino, node, gone);
                return Ok(());
            }
            [parent] if parent != ino => parent,
            _ => return Ok(()),
        };
        if let Node::Directory(state) = &node {
            self.retire_rules(ino, seen, gone)?;
            *seen += state.listed()?;
        }
        let modes = self.states.overlay().map(|overlay| overlay.modes());
        let (Some(tree), Some(Node::Directory(above))) =
            (node.made_again_from(modes)?, self.states.node(parent))
        else {
            return Ok(());
        };
        if !above.makes(ino, &tree)? || self.states.lacks_time(&tree) {
            return Ok(());
        }
        let number = self.states.evict(ino, parent)?;
        above.put_back(&tree, number)?;
        if let (Node::Directory(_), Some(overlay)) = (&node, self.states.overlay()) {
            overlay.classifier().forget(ino.into());
        }
        gone.states.push(node);
        gone.parents.insert(parent);
        Ok(())
    }

    /// Takes `ino`, which has lost its last name, out of the store.
    fn retire_removed_node(&self, ino: InodeId, node: Node, gone: &mut Gone) {
        // After a panic nobody knows what is half done.
        let Some(overlay) = self
            .states
            .overlay()
            .filter(|_| !self.states.changes_ended())
        else {
            return;
        };
        overlay.test_point("bytes:decided");
        self.states.remove(ino);
        overlay.drop_orphan(ino.into());
        overlay.test_point("bytes:unlisted");
        overlay.classifier().forget(ino.into());
        if let Node::File(file) = &node {
            self.uses.table().removed.push((ino, Arc::clone(file)));
        }
        gone.states.push(node);
    }

    /// The `.gitignore` of the directory `dir` got its inode with the listing.
    /// Maybe nobody has ever looked it up, so that nothing has queued it.
    fn retire_rules(&self, dir: InodeId, seen: &mut usize, gone: &mut Gone) -> VfsResult<()> {
        let overlay = self.states.overlay();
        let file = overlay.and_then(|overlay| overlay.classifier().dir_gitignore(dir.into()));
        let Some(file) = file else {
            return Ok(());
        };
        *seen += 1;
        self.retire(file.into(), seen, gone)
    }

    /// The directory of each name of `ino`, if it is in the store and no open
    /// file.
    fn closed(&self, ino: InodeId) -> Option<Vec<InodeId>> {
        let inode = self.states.inode(ino)?;
        // Poisoned: the core fails on it, too.
        let inode = inode.lock().ok()?;
        if let InodeKind::File { open_count, .. } = &inode.inode_kind
            && *open_count > 0
        {
            return None;
        }
        Some(inode.parents.to_vec())
    }
}
