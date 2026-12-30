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

//! Checkouts of a [`Workspace`]: another tree takes the place of the one that
//! it shows.
//!
//! The merge is the one of the default jjfsd (see [`crate::checkout`]), so the
//! rules are the same: a change that no snapshot has seen is never
//! overwritten. This module says in which order it runs here.
//!
//! 1. What an earlier jjfsd left is listed. Until then it is only in the index,
//!    where the merge does not see it. If a directory of it cannot be read, the
//!    checkout fails.
//! 2. **Under the exclusive guard** the merge is prepared with what is here. If
//!    a tree or the content of an entry to keep is missing, nothing has
//!    changed. The guard goes, that is fetched, and it begins again. So nothing
//!    waits for jj-daemon under the guard, and a change that comes meanwhile is
//!    seen by the next round.
//! 3. **Without the guard** the kernel writes back what programs have stored
//!    through mappings of the files that go or get other content (see
//!    [`write_back`]). Then it begins again, and what was stored is a change.
//! 4. Under the same guard as a preparation that lacked nothing, the merge is
//!    published. From there on it needs only the disk.
//! 5. **Without the guard** the kernel forgets what it had cached. The checkout
//!    is done once the kernel has taken that. What it refuses, it is told
//!    again.
//!
//! * **A read that waits for replaced content** goes on with the new content.
//!   The kernel keeps the page of such a read locked, and an invalidation of
//!   the file waits for that. So these files come last, and if the kernel is
//!   not done after [`READS_MAY_TAKE`], the reads in the way end with `EIO`. A
//!   write that waits for the content of its file ends in the same way, before
//!   anything of it was accepted.
//! * **Once published it stays.** The tree is the new one then, whatever the
//!   kernel does.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use core_vfs::core_vfs::clock::Clock as _;
use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs_reimpl::types::INodeNo;
use futures::StreamExt as _;
use tokio_util::sync::CancellationToken;
use write_back::Replaced;
use write_back::WriteBack;

use super::answers::Answers;
use super::answers::Missed;
use super::change::Prepared;
use super::directory::DirectoryState;
use super::directory::Placed;
use super::directory::TreeDirectory;
use super::file::ChangePlan;
use super::file::FileState;
use super::file::TreeFile;
use super::inode_states::Node;
use super::locked::LockedNodes;
use super::snapshot::LostTrees;
use super::snapshot::all_is_listed;
use super::snapshot::settle;
use super::workspace::RequestSource;
use super::workspace::Workspace;
use crate::cas::FileId;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::checkout::Invalidations;
use crate::checkout::Merge;
use crate::checkout::TreeEntries;
use crate::checkout::TreeSource;
use crate::checkout::Unfinished;
use crate::checkout::paths_to_keep;
use crate::control::ControlFailure;
use crate::local_file::LocalFile;
use crate::name_rules::EntryChange;
use crate::nodes::JjNotHydrated;
use crate::nodes::MergeNodes;
use crate::nodes::Nodes as _;
use crate::nodes::Reachable as _;
use crate::overlay::Overlay;
use crate::snapshot::any_change;
use crate::snapshot::join_path;
use crate::tree_pages::read_whole_tree;

#[cfg(test)]
mod tests;
pub(super) mod write_back;

/// How long reads of replaced content may hold up a checkout before they end.
/// jj-daemon gives a checkout up after 120 s, and then nobody knows how it
/// ended. This leaves most of that for the merge.
pub const READS_MAY_TAKE: Duration = Duration::from_secs(30);

/// How soon a checkout that waits for the kernel notices that nobody waits for
/// its answer. Less than the 5 s that a new stream gives it.
const STREAM_IS_ASKED_EVERY: Duration = Duration::from_secs(1);

/// How long until the kernel hears again of what it refused to forget. Twice as
/// long each time, up to [`STREAM_IS_ASKED_EVERY`].
const FIRST_PAUSE: Duration = Duration::from_millis(10);

/// How long a checkout waits for the kernel.
pub struct Waits<'a> {
    /// See [`READS_MAY_TAKE`].
    pub reads_may_take: Duration,
    /// Whether the stream that asked is still there.
    pub is_awaited: &'a dyn Fn() -> bool,
}

/// How many trees are fetched at a time.
const TREES_AT_ONCE: usize = 8;

/// What the kernel has cached of the mount. Nothing here waits, but for
/// [`Self::flush`], which is called with no lock held.
pub trait KernelCaches: Send + Sync {
    /// `name` in `parent` appeared, went or is another inode.
    fn entry(&self, parent: InodeId, name: &OsStr);

    /// The lookups in `parent` that run now end before the kernel hears of
    /// what is told after this. The answer to one may be from before a change,
    /// and until it is there the kernel does not know the inode that changed.
    fn lookups(&self, parent: InodeId);

    /// The attributes of `ino` changed, and its data did not.
    fn attributes(&self, ino: InodeId);

    /// The attributes and the data of `ino` changed.
    fn inode(&self, ino: InodeId);

    /// Waits until the kernel has taken all of the above, in that order. Fails
    /// with the kind `DeadlineExceeded` after `limit`, and with another one if
    /// it refused something since the last call.
    fn flush(&self, limit: Duration) -> VfsResult<()>;

    /// Which inode that was, or in which directory a name.
    fn refused(&self) -> Option<InodeId>;
}

/// The trees that were fetched for a merge.
#[derive(Default)]
struct Trees {
    known: HashMap<TreeId, TreeEntries>,
    /// Asked for and not here, with the path to ask with.
    missed: HashMap<TreeId, String>,
}

impl TreeSource for Trees {
    fn entries(&mut self, path: &str, tree_id: &TreeId) -> VfsResult<Option<TreeEntries>> {
        let known = self.known.get(tree_id).cloned();
        if known.is_none() {
            self.missed.insert(tree_id.clone(), path.to_owned());
        }
        Ok(known)
    }
}

impl Trees {
    /// Called with no lock held.
    fn fetch_missed(&mut self, source: &RequestSource<'_>) -> VfsResult<()> {
        let missed = std::mem::take(&mut self.missed);
        let reads = missed.into_iter().map(|(id, path)| async move {
            let read = read_whole_tree(&*source.cas, &source.workspace, &path, &id).await;
            (id, read)
        });
        let mut reads = futures::stream::iter(reads).buffer_unordered(TREES_AT_ONCE);
        // Each read has its deadlines.
        let read = source.wait(async {
            let mut done = Vec::new();
            while let Some((id, read)) = reads.next().await {
                let entries = read?.into_iter().map(|entry| (entry.name, entry.kind));
                done.push((id, entries.collect::<TreeEntries>()));
            }
            Ok::<_, VfsError>(done)
        });
        self.known.extend(read.flatten()?);
        Ok(())
    }
}

/// What a round has to have before the next one.
#[derive(Default)]
struct Lacks {
    answers: Missed,
    /// Files whose content is to be kept.
    contents: Vec<InodeId>,
    /// Files that the kernel may have something to write back to.
    replaces: Vec<Replaced>,
}

/// How far a round came.
enum Round {
    /// Nothing has changed yet. The trees that it lacks are in [`Trees`].
    Lacks(Lacks),
    Done(Published),
}

/// What the kernel has to hear.
struct Published {
    invalidations: Invalidations,
    /// The files and directories that somebody waits for.
    awaited: BTreeSet<INodeNo>,
}

/// What a checkout has looked up, as the kernel does. It stays in memory until
/// this goes.
struct LookedUp<'a> {
    workspace: &'a Arc<Workspace>,
    inodes: Vec<InodeId>,
}

impl<'a> LookedUp<'a> {
    fn new(workspace: &'a Arc<Workspace>) -> Self {
        Self {
            workspace,
            inodes: Vec::new(),
        }
    }
}

impl Drop for LookedUp<'_> {
    fn drop(&mut self) {
        for ino in &self.inodes {
            self.workspace.forgotten(*ino, 1);
        }
    }
}

/// What a checkout is asked for.
struct Asked<'a> {
    root: &'a TreeId,
    keep_after: Option<u64>,
    keep_paths: &'a HashSet<String>,
    lost: &'a LostTrees,
}

fn internal(error: VfsError) -> ControlFailure {
    ControlFailure::Internal(error.to_string())
}

impl Workspace {
    /// Makes the workspace show `root`. Keeps the changes after the generation
    /// `keep_after`; without one it fails with `Dirty` if there is any change.
    /// The entries at `keep_paths` that `root` does not have stay as untracked
    /// ones. Waits for jj-daemon and for the kernel, so not on a thread that
    /// serves requests. After an error the tree is the old one, unless it says
    /// otherwise.
    pub fn checkout(
        self: &Arc<Self>,
        root: &TreeId,
        keep_after: Option<u64>,
        keep_paths: &[String],
        kernel: &dyn KernelCaches,
        waits: &Waits<'_>,
    ) -> Result<(), ControlFailure> {
        let overlay = self.changes_here().map_err(internal)?;
        let keep_paths = &paths_to_keep(keep_paths);
        overlay.start_checkout(root);
        // Every way out but success, a panic included, ends the phase.
        let mut unfinished = Unfinished::new(overlay);
        let lost = &self.list_what_was_left(overlay).map_err(internal)?;
        let asked = Asked {
            root,
            keep_after,
            keep_paths,
            lost,
        };
        let cancelled = CancellationToken::new();
        let source = self.source.for_request(&cancelled);
        let (mut trees, mut answers) = (Trees::default(), Answers::default());
        // Hold the entries to keep and their content until the end.
        let (mut looked_up, mut contents) = (LookedUp::new(self), Vec::new());
        let mut write_back = WriteBack::new(self);
        for path in keep_paths {
            let Some(ino) = self.look_at(path, &mut looked_up).map_err(internal)? else {
                continue;
            };
            match self.fetch_kept(ino, overlay, &source) {
                Ok(content) => contents.extend(content),
                Err(error) if error.kind() == VfsErrorKind::Cancelled => {
                    return Err(internal(error));
                }
                // If the merge does need it, it asks again.
                Err(error) => tracing::debug!("cannot read {path} ahead: {error}"),
            }
        }
        let published = loop {
            let round = self.checkout_round(
                overlay,
                &asked,
                (&mut trees, &answers, &mut write_back),
                &mut unfinished,
                kernel,
            );
            // Also what a failed one has removed.
            self.retire_removed();
            let lacks = match round? {
                Round::Done(published) => break published,
                Round::Lacks(lacks) => lacks,
            };
            overlay.test_point("checkout:lacks");
            trees.fetch_missed(&source).map_err(internal)?;
            let fetched = self.fetch_missed(lacks.answers, &mut answers, overlay, &source);
            contents.extend(fetched.map_err(internal)?);
            for ino in lacks.contents {
                let content = self.fetch_kept(ino, overlay, &source);
                contents.extend(content.map_err(internal)?);
            }
            write_back.run(lacks.replaces, overlay, &source, kernel, waits)?;
        };
        unfinished.done();
        overlay.test_point("checkout:published");
        self.tell(kernel, published, waits);
        // The program that stored it hears of it, but not from us.
        for path in write_back.refused() {
            tracing::error!(
                "{path}: a write was refused during a checkout; what a program stored through a \
                 mapping of it may be lost"
            );
        }
        Ok(())
    }

    /// Lists the directories on `path`, so that the merge sees the entry to
    /// keep, and returns that. A missing one is fine. Also reads a directory
    /// again whose read failed: that would refuse every `untrack` below it.
    fn look_at(
        self: &Arc<Self>,
        path: &str,
        looked_up: &mut LookedUp<'_>,
    ) -> VfsResult<Option<InodeId>> {
        let owner = self.states.owner();
        let owner = owner.ok_or_else(|| VfsError::internal("a checkout without changes"))?;
        let op = OpContext::new(owner);
        let mut parent = InodeId::ROOT;
        for part in path.split('/') {
            let Some(Node::Directory(directory)) = self.states.node(parent) else {
                return Ok(None);
            };
            directory.forget_failure()?;
            match self.lookup(&op, parent, OsStr::new(part)).wait()? {
                LookupResult::Found(entry) => {
                    parent = entry.attr.ino;
                    looked_up.inodes.push(parent);
                }
                LookupResult::NotFound { .. } => return Ok(None),
            }
        }
        Ok(Some(parent))
    }

    /// Fetches the content of the file `ino`, which the merge finds
    /// for as long as the result is held.
    pub(super) fn fetch_kept(
        &self,
        ino: InodeId,
        overlay: &Overlay,
        source: &RequestSource<'_>,
    ) -> VfsResult<Option<Arc<Prepared>>> {
        match self.states.node(ino) {
            // If it is replaced meanwhile, the next round asks again.
            Some(Node::File(file)) => file.fetch_all(source, overlay),
            // The lookup has fetched the target of a symlink.
            Some(Node::Symlink(_) | Node::Directory(_)) | None => Ok(None),
        }
    }

    /// Prepares the merge and publishes it if nothing is missing.
    fn checkout_round(
        &self,
        overlay: &Arc<Overlay>,
        asked: &Asked<'_>,
        (trees, answers, write_back): (&mut Trees, &Answers, &mut WriteBack<'_>),
        unfinished: &mut Unfinished<'_>,
        kernel: &dyn KernelCaches,
    ) -> Result<Round, ControlFailure> {
        let _alone = self.guard.exclusive();
        let _held = overlay.hold_store_for_checkout();
        write_back.check()?;
        all_is_listed(overlay, asked.lost).map_err(internal)?;
        write_back.look_who_maps();
        let mut nodes = LockedNodes::new(&self.states, overlay, answers);
        nodes.write_back = Some(write_back);
        let keep = match asked.keep_after {
            Some(keep) => keep,
            None => {
                settle(&mut nodes, overlay).map_err(internal)?;
                let changed = any_change(&mut nodes, overlay);
                // In doubt all is a change, so first what would tell.
                if nodes.missed() {
                    return Ok(Round::Lacks(Lacks {
                        answers: nodes.into_missed(),
                        ..Lacks::default()
                    }));
                }
                if changed.map_err(|error| internal(nodes.blame(error)))? {
                    return Err(ControlFailure::Dirty(
                        "the workspace has changes that no snapshot has seen".to_owned(),
                    ));
                }
                overlay.current_generation()
            }
        };
        let mut merge = Merge::new(&mut nodes, trees, overlay, keep, asked.keep_paths);
        let prepared = merge.prepare(asked.root);
        let lacks_nothing = matches!(prepared, Ok(true));
        if !lacks_nothing || !merge.nodes().replaces.is_empty() {
            drop(merge);
            if let Err(error) = prepared
                && nodes.lacks.is_empty()
                && !nodes.missed()
            {
                return Err(internal(nodes.blame(error)));
            }
            return Ok(Round::Lacks(Lacks {
                contents: std::mem::take(&mut nodes.lacks),
                replaces: std::mem::take(&mut nodes.replaces),
                answers: nodes.into_missed(),
            }));
        }
        // A stop that no longer waits for the answer: nothing may be retired.
        if !overlay.begin_checkout() {
            return Err(ControlFailure::Internal(
                "jjfsd is shutting down and no longer applies checkouts".to_owned(),
            ));
        }
        // From here on a failure may leave some entries retired.
        unfinished.applying();
        overlay.test_point("checkout:applying");
        let applied = merge.publish(asked.root, overlay.take_uploads());
        let mut invalidations = merge.take_invalidations();
        // Deletes unused kept copies.
        drop(merge);
        let applied = applied.and_then(|()| self.bring_back(overlay, &mut invalidations));
        if let Err(error) = applied {
            invalidations.merge(overlay.take_invalidations());
            let awaited = std::mem::take(&mut nodes.awaited);
            // What changed before the failure must reach the kernel, too. It
            // hears of it from another thread, so not under the guard.
            self.record(kernel, &invalidations, &awaited);
            return Err(internal(nodes.blame(error)));
        }
        overlay.set_root_tree_id(asked.root.clone());
        *self.known_lost() = LostTrees::default();
        overlay.classifier().checkout_applied(keep);
        overlay.end_checkout(keep);
        overlay.settle_detached(&mut nodes);
        invalidations.merge(overlay.take_invalidations());
        Ok(Round::Done(Published {
            invalidations,
            awaited: std::mem::take(&mut nodes.awaited),
        }))
    }

    /// Brings back what waits in a directory whose tree is lost and that the
    /// new tree does not have: nobody will list it. Below a directory that is
    /// not listed yet, that is done by its listing. Called under the guard.
    fn bring_back(&self, overlay: &Arc<Overlay>, told: &mut Invalidations) -> VfsResult<()> {
        for path in overlay.restored_dirs() {
            let (mut ino, mut above) = (InodeId::ROOT, String::new());
            for name in path.split('/') {
                let Some(Node::Directory(directory)) = self.states.node(ino) else {
                    break;
                };
                if !directory.is_listed()? {
                    break;
                }
                if let Some((child, FileType::Directory)) = directory.find(ino, OsStr::new(name))? {
                    ino = child;
                    above = join_path(&above, name);
                    continue;
                }
                directory.restore_more(&self.states, overlay, ino, above)?;
                told.entries.push((ino.into(), OsString::from(name)));
                told.inodes.insert(ino.into());
                break;
            }
        }
        Ok(())
    }

    /// Has the kernel forget what it cached, and waits for that. Called with no
    /// lock held.
    ///
    /// Old content must not pass for new, so this does not return before the
    /// kernel is done, also if it refuses at first. What bounds the wait is
    /// jj-daemon: it gives the checkout up after 120 s, reports the outcome as
    /// unknown and drops the stream, and with that the wait ends. The new
    /// stream names the tree that is shown.
    fn tell(&self, kernel: &dyn KernelCaches, published: Published, waits: &Waits<'_>) {
        let limit = waits.reads_may_take;
        let Published {
            invalidations,
            awaited,
        } = published;
        let record = || self.record(kernel, &invalidations, &awaited);
        record();
        if holds_up(kernel, waits, Some(limit), &record).is_none() {
            return;
        }
        let ended = self.end_waits(&invalidations);
        for path in &ended {
            tracing::warn!(
                "ended the requests that wait for the content of {path:?}: they held up a \
                 checkout for {limit:?}"
            );
        }
        let Some(late) = holds_up(kernel, waits, Some(limit), &record) else {
            return;
        };
        let refused = late.refused.map(|ino| self.path_of(ino));
        tracing::error!(
            "the workspace is at its new tree, but the kernel still has old content; the reads of \
             these files had held it up: {ended:?}; it last refused to forget: {refused:?}"
        );
        holds_up(kernel, waits, None, &record);
    }

    /// The path of `ino` for the log. Call it with no lock held.
    pub fn path_of(&self, ino: InodeId) -> String {
        let directory = |ino: InodeId| {
            let classifier = self.states.overlay()?.classifier();
            classifier.dir_path(INodeNo::from(ino))
        };
        let path = match self.states.node(ino) {
            Some(Node::File(file)) => file
                .place()
                .ok()
                .and_then(|(dir, name)| Some(join_path(&directory(dir)?, &name))),
            _ => directory(ino),
        };
        path.unwrap_or_else(|| format!("inode {ino}"))
    }

    /// Has the kernel forget what a snapshot has `split`: names of a hard link
    /// that are files of their own now. Until it has, a write to such a name
    /// goes to the other file, so this fails if that takes longer than `limit`.
    /// Called with no lock held.
    pub(super) fn tell_split(
        &self,
        kernel: &dyn KernelCaches,
        split: &Invalidations,
        limit: Duration,
    ) -> VfsResult<()> {
        let record = || self.record(kernel, split, &BTreeSet::new());
        record();
        let Some((parent, name)) = split.entries.first() else {
            // A link count is all that is old.
            return Ok(());
        };
        let waits = Waits {
            reads_may_take: limit,
            is_awaited: &|| true,
        };
        if holds_up(kernel, &waits, Some(limit), &record).is_none() {
            return Ok(());
        }
        let path = join_path(
            &self.path_of(InodeId::from(*parent)),
            &name.to_string_lossy(),
        );
        Err(VfsError::deadline_exceeded(format!(
            "{path}: it is no hard link any more, but the kernel still takes it for one"
        )))
    }

    /// Records all that the kernel has to forget. What waits for a running
    /// request comes last, so that it holds up nothing else.
    fn record(&self, kernel: &dyn KernelCaches, what: &Invalidations, awaited: &BTreeSet<INodeNo>) {
        let changed = what.inodes.union(&what.attributes);
        let changed: Vec<_> = changed
            .map(|ino| {
                let parents = self.states.parents(InodeId::from(*ino));
                let parents: Vec<_> = parents.into_iter().map(INodeNo::from).collect();
                let waits = std::iter::once(ino).chain(&parents);
                let last = waits.into_iter().any(|ino| awaited.contains(ino));
                (*ino, parents, last)
            })
            .collect();
        for last in [false, true] {
            for (parent, name) in &what.entries {
                if awaited.contains(parent) == last {
                    kernel.entry(InodeId::from(*parent), name);
                }
            }
            let now = || changed.iter().filter(|(.., late)| *late == last);
            let parents: BTreeSet<_> = now().flat_map(|(_, parents, _)| parents).collect();
            for parent in parents {
                kernel.lookups(InodeId::from(*parent));
            }
            for (ino, ..) in now() {
                if what.inodes.contains(ino) {
                    kernel.inode(InodeId::from(*ino));
                } else {
                    kernel.attributes(InodeId::from(*ino));
                }
            }
        }
    }

    /// Ends the requests that wait for content that a checkout replaced.
    /// Returns the paths of the files and directories.
    fn end_waits(&self, replaced: &Invalidations) -> Vec<String> {
        let parents = replaced.entries.iter().map(|(parent, _)| *parent);
        let inodes: BTreeSet<_> = replaced.inodes.iter().copied().chain(parents).collect();
        let mut paths = Vec::new();
        for ino in inodes {
            let ended = match self.states.node(ino.into()) {
                Some(Node::File(file)) => file.end_waits(),
                Some(Node::Directory(directory)) => directory.end_waits(),
                Some(Node::Symlink(_)) | None => Ok(None),
            };
            match ended {
                Ok(path) => paths.extend(path),
                Err(error) => tracing::warn!("cannot end the requests for inode {ino}: {error}"),
            }
        }
        paths
    }
}

/// The kernel is not done yet.
struct Late {
    /// The inode of what it refused last, if that is why.
    refused: Option<InodeId>,
}

/// Waits for the kernel, but not longer than `limit`, and not once nobody waits
/// for the answer: jj-daemon's next stream attaches only after this checkout.
/// `None` once the kernel is done, or nobody waits.
///
/// What the kernel refuses to forget it still has. So `record` tells it all of
/// it again, after a pause, for as long as it takes.
fn holds_up(
    kernel: &dyn KernelCaches,
    waits: &Waits<'_>,
    limit: Option<Duration>,
    record: &dyn Fn(),
) -> Option<Late> {
    let start = Instant::now();
    let mut pause = FIRST_PAUSE;
    loop {
        let left = limit.map(|limit| limit.saturating_sub(start.elapsed()));
        let next = left.map_or(STREAM_IS_ASKED_EVERY, |left| {
            left.min(STREAM_IS_ASKED_EVERY)
        });
        let refused = match kernel.flush(next) {
            Ok(()) => return None,
            Err(error) if error.kind() == VfsErrorKind::DeadlineExceeded => None,
            Err(error) => {
                let refused = kernel.refused();
                tracing::debug!("the kernel refused to forget {refused:?}: {error}");
                let left = limit.map(|limit| limit.saturating_sub(start.elapsed()));
                std::thread::sleep(left.map_or(pause, |left| left.min(pause)));
                pause = (pause * 2).min(STREAM_IS_ASKED_EVERY);
                record();
                refused
            }
        };
        if !(waits.is_awaited)() {
            return None;
        }
        if limit.is_some_and(|limit| start.elapsed() >= limit) {
            return Some(Late { refused });
        }
    }
}

/// For a changed file, which has all its bytes.
fn nothing_to_fetch(_file: &mut LocalFile, _keep: Option<u64>) -> VfsResult<Vec<u8>> {
    Err(VfsError::internal("a changed file has all its bytes"))
}

impl LockedNodes<'_> {
    fn directory_state(&mut self, ino: INodeNo) -> VfsResult<Arc<DirectoryState>> {
        match self.node(ino)? {
            Some(Node::Directory(state)) => Ok(state),
            _ => Err(VfsError::internal(format!("inode {ino} is no directory"))),
        }
    }

    fn file_state(&mut self, ino: INodeNo) -> VfsResult<Arc<FileState>> {
        match self.node(ino)? {
            Some(Node::File(state)) => Ok(state),
            _ => Err(VfsError::internal(format!("inode {ino} is no file"))),
        }
    }

    /// Notes that the entry `name` of `dir`, the node `ino`, is not in the
    /// workspace any more. If it is a directory, the merge has taken all out of
    /// it before.
    fn entry_gone(&mut self, dir: INodeNo, name: &OsString, ino: INodeNo) -> VfsResult<()> {
        let classifier = self.overlay.classifier();
        match self.node(ino)? {
            Some(Node::Directory(state)) => {
                state.unlink()?;
                // Nothing finds its record once it is forgotten.
                classifier.forget_directory_record(ino);
                // It has no path now, so nothing can be made in it.
                classifier.forget(ino);
            }
            Some(_) => {
                // The snapshot that this checkout applies has its bytes. A
                // record would bring it back after a kill.
                classifier.name_replaced(dir, name, ino, false, false);
                self.detached(ino)?;
            }
            None => return Ok(()),
        }
        self.overlay.add_orphan(ino);
        Ok(())
    }
}

impl MergeNodes for LockedNodes<'_> {
    fn reset_to_tree(&mut self, ino: INodeNo, path: &str, tree_id: &TreeId) -> VfsResult<()> {
        let now = RealClock.now();
        let tree = TreeDirectory {
            tree_id: tree_id.clone(),
            origin_path: path.to_owned(),
        };
        let placed = self.directory_state(ino)?.reset_to_tree(tree, now)?;
        let (Placed { time, moved_from }, awaited) = placed;
        let times = self.overlay.clean_times();
        if let Some(time) = time {
            times.put_directory(path, tree_id, time);
        }
        if let Some(from) = moved_from {
            times.place_moved_tree(&from, path);
        }
        if awaited {
            self.awaited.insert(ino);
        }
        Ok(())
    }

    fn forget_failure(&mut self, ino: INodeNo) -> VfsResult<()> {
        match self.node(ino)? {
            Some(Node::Directory(state)) => state.forget_failure(),
            _ => Ok(()),
        }
    }

    /// Never: a directory that lacks some is an error here.
    fn misses_entries(&mut self, _ino: INodeNo) -> VfsResult<bool> {
        Ok(false)
    }

    fn capture_base(&mut self, ino: INodeNo) -> VfsResult<()> {
        let classifier = self.overlay.classifier();
        self.directory_state(ino)?.note_base(classifier)
    }

    fn rebase(
        &mut self,
        ino: INodeNo,
        base: Option<JjNotHydrated>,
        entries: &TreeEntries,
        changes: BTreeMap<OsString, EntryChange>,
    ) -> VfsResult<Vec<(OsString, INodeNo)>> {
        let tree = base.map(|base| TreeDirectory {
            tree_id: base.tree_id,
            origin_path: base.origin_path,
        });
        let directory = self.directory_state(ino)?;
        directory.rebase(
            self.states,
            self.overlay,
            ino.into(),
            (tree, entries),
            changes,
        )
    }

    fn settle_times(
        &mut self,
        ino: INodeNo,
        path: &str,
        new_tree: Option<&TreeId>,
        listing_changed: bool,
    ) -> VfsResult<()> {
        let directory = self.directory_state(ino)?;
        let mut kept_ignored = HashSet::new();
        if ino == INodeNo::from(InodeId::ROOT) {
            let classifier = self.overlay.classifier();
            for (name, child, kind) in self.children(ino)? {
                if kind == FileType::Directory && classifier.is_ignored_node(child) {
                    kept_ignored.insert(name);
                }
            }
        }
        let time = directory.settle_times(RealClock.now(), listing_changed, kept_ignored)?;
        let times = self.overlay.clean_times();
        match (new_tree, time) {
            (Some(tree_id), Some(time)) => times.put_directory(path, tree_id, time),
            _ => times.forget(path),
        }
        if new_tree.is_none() {
            // It stays as a change, so a restart brings it back.
            self.states.record_time(ino.into())?;
        }
        Ok(())
    }

    fn remove_entry(&mut self, parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<()> {
        self.directory_state(parent)?.take_entry(name)?;
        self.states.remove_name(ino.into(), parent.into());
        self.entry_gone(parent, &name.to_owned(), ino)
    }

    fn insert_entry(
        &mut self,
        parent: INodeNo,
        name: &OsStr,
        _path: &str,
        entry: &TreeEntryKind,
    ) -> VfsResult<()> {
        let registration = self.states.reserve(parent.into())?;
        let directory = self.directory_state(parent)?;
        directory.insert_entry(name, entry.clone(), registration)
    }

    fn copy_for_overlay(&mut self, ino: INodeNo, dest: &Path) -> VfsResult<()> {
        let file = self.file_state(ino)?;
        match file.plan_change(None, file.now()?)? {
            ChangePlan::Ready(Some(prepared)) => {
                // Nobody writes to it: whoever else holds it asks again, as the
                // file has other content once it is kept.
                Ok(std::fs::hard_link(prepared.path(), dest)?)
            }
            ChangePlan::Ready(None) => file.locked()?.copy_for_overlay(dest, &mut nothing_to_fetch),
            ChangePlan::Size | ChangePlan::Content(_) => {
                self.lacks.push(ino.into());
                Err(VfsError::unavailable("the content of a file is not here"))
            }
        }
    }

    fn become_overlay(&mut self, ino: INodeNo, data: PathBuf) -> VfsResult<u16> {
        let file = self.file_state(ino)?;
        file.become_overlay(&RealClock, self.overlay, data, ino)
    }

    fn retire(
        &mut self,
        ino: INodeNo,
        file_id: FileId,
        origin_path: String,
        executable: bool,
        size: Option<u64>,
    ) -> VfsResult<()> {
        let fetched = self
            .write_back
            .and_then(|done| done.new_content(ino.into(), &file_id));
        let tree = TreeFile {
            file_id,
            origin_path,
            executable,
            size: size.or(fetched.and_then(|fetched| fetched.size)),
        };
        let all = fetched.map(|fetched| &fetched.all);
        if self.file_state(ino)?.retire(tree, all)? {
            self.awaited.insert(ino);
        }
        Ok(())
    }

    /// Only what a program may have changed through a mapping matters here.
    fn will_replace(
        &mut self,
        ino: INodeNo,
        path: &str,
        new: Option<&TreeEntryKind>,
    ) -> VfsResult<()> {
        let new = match new {
            Some(TreeEntryKind::File {
                file_id,
                executable,
                size,
            }) => Some(TreeFile {
                file_id: file_id.clone(),
                origin_path: path.to_owned(),
                executable: *executable,
                size: *size,
            }),
            _ => None,
        };
        let id = InodeId::from(ino);
        let file_id = new.as_ref().map(|new| &new.file_id);
        if !self.write_back.is_some_and(|it| it.has_to(id, file_id)) {
            return Ok(());
        }
        let uploaded = self.overlay.uploaded(ino);
        let state = self.file_state(ino)?;
        // As the snapshot took it: its pages stay, with what is stored there,
        // and the kernel writes that back at its time.
        let generation = state.locked()?.generation();
        let stays = uploaded
            .is_some_and(|(at, uploaded)| Some(at) == generation && Some(&uploaded) == file_id);
        if !stays && state.has_pages()? {
            self.replaces.push(Replaced {
                ino: id,
                path: path.to_owned(),
                new,
            });
        }
        Ok(())
    }

    fn is_open(&self, ino: INodeNo) -> VfsResult<bool> {
        Ok(self.reach_of(ino).is_some_and(|reach| reach.open))
    }
}
