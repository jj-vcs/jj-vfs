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

//! Which new entries are ignored: the per-workspace classifier. Owner: package
//! A6.
//!
//! * A new entry is classified once, at create or rename-into, against the
//!   `.gitignore` files as they are then (rules and order as in `ignore`). A
//!   path the tree tracks is never ignored, decided by path (`base_tracks`); a
//!   new file or symlink is tracked only by a file or symlink (`tracks_new`).
//! * An ignored entry is an *overlay entry*: its inode is in `ignored`, its
//!   bytes are under `<state dir>/overlay`, it takes no generation and raises
//!   no dirty signal, and the snapshot walk skips it. Overlay files and
//!   symlinks carry [`OVERLAY_GENERATION`], so checkout keeps them.
//! * Backends never learn their inode, so the classifier keeps a model: per
//!   directory its parent, name and `.gitignore` inode, and per `.gitignore` a
//!   [`RuleCell`] its node keeps current. Matchers are cached per directory.
//! * The base rules are the excludes of jj-daemon's `Settings`, under every
//!   `.gitignore` ([`Classifier::apply_excludes`]): different bytes drop every
//!   cached matcher and make the next snapshot re-evaluate all overlay entries
//!   from the root; equal bytes change nothing. Before the first `Settings`
//!   there are none and nothing is promoted (jjfsd mounts only after them).
//!   Excludes jj-lib cannot parse are a doubt: nothing is promoted or hidden on
//!   them. An answer computed while they changed is not trusted either.
//! * Doubt keeps data: unknown rules make a new entry dirty, never move one. A
//!   rule change makes the next snapshot re-evaluate the overlay entries
//!   ([`Classifier::reclassify`]); one that no longer matches becomes dirty.
//!   The snapshot also moves into the overlay a dirty entry that the rules now
//!   ignore, unless tracked: in the base tree, or reported by a snapshot since
//!   the checkout that applied it (`note_reported`).
//! * An entry that is gone for good leaves the index at once. One that a rename
//!   moves is registered at its records' path for that rename only (at most one
//!   per path); a rename onto the path of the other entry it moves (an
//!   exchange) sets that one's records aside ([`ASIDE_PREFIX`]) first.
//! * Lock order: store lock, then this mutex, then a cell's. Index lines are
//!   written under this mutex; rule bytes are read outside it.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::INodeNo;
use jj_lib::gitignore::GitIgnoreError;
use jj_lib::gitignore::GitIgnoreFile;

use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::WorkspaceRef;
use crate::ignore::Entered;
use crate::ignore::RuleSource;
use crate::ignore::base_matcher;
use crate::ignore::enter;
use crate::ignore::entry_matches;
use crate::overlay_index::Change;
use crate::overlay_index::Journal;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;
use crate::settings::IgnoreFile;
use crate::settings::base_ignores;

/// The generation of an overlay file or symlink. See the module
/// documentation: above any checkout threshold, never handed out by the
/// counter.
pub const OVERLAY_GENERATION: u64 = u64::MAX;

/// The name of the rule file.
pub const GITIGNORE_NAME: &str = ".gitignore";

/// Where the bytes of one `.gitignore` file are, kept current by its node.
#[derive(Clone, Debug)]
pub enum RuleBytes {
    /// Unchanged since the tree: read them from jj-daemon, once.
    Clean {
        file_id: FileId,
        origin_path: String,
    },
    /// Changed locally: in a staging file, which may not exist yet for a
    /// file created and not written.
    Staging(PathBuf),
    /// The node no longer has content (retired, discarded): unknown.
    Gone,
}

#[derive(Debug)]
struct CellState {
    bytes: RuleBytes,
    /// The bytes of a clean file, fetched by the first classification.
    fetched: Option<Arc<Vec<u8>>>,
    /// Bumped by every change; a cached matcher is valid for one version.
    version: u64,
}

/// A `.gitignore` node's description of its own bytes.
#[derive(Debug)]
pub struct RuleCell(Mutex<CellState>);

impl RuleCell {
    fn new() -> Self {
        Self(Mutex::new(CellState {
            bytes: RuleBytes::Gone,
            fetched: None,
            version: 1,
        }))
    }

    fn state(&self) -> MutexGuard<'_, CellState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The node moved its bytes (made dirty, retired, discarded).
    pub fn set(&self, bytes: RuleBytes) {
        let mut state = self.state();
        state.bytes = bytes;
        state.fetched = None;
        state.version += 1;
    }

    /// The node's bytes changed in place (a write).
    pub fn touch(&self) {
        self.state().version += 1;
    }

    fn version(&self) -> u64 {
        self.state().version
    }

    fn is_gone(&self) -> bool {
        matches!(self.state().bytes, RuleBytes::Gone)
    }

    fn read(&self, reader: CleanReader<'_>) -> RuleSource {
        let (bytes, version) = {
            let state = self.state();
            if let Some(fetched) = &state.fetched {
                return RuleSource::Bytes(fetched.as_ref().clone());
            }
            (state.bytes.clone(), state.version)
        };
        match bytes {
            RuleBytes::Gone => RuleSource::Unknown,
            RuleBytes::Staging(path) => match fs::read(&path) {
                Ok(bytes) => RuleSource::Bytes(bytes),
                // Created and never written.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    RuleSource::Bytes(Vec::new())
                }
                Err(_) => RuleSource::Unknown,
            },
            RuleBytes::Clean {
                file_id,
                origin_path,
            } => match reader(&file_id, &origin_path) {
                Some(bytes) => {
                    let mut state = self.state();
                    if state.version == version {
                        state.fetched = Some(Arc::new(bytes.clone()));
                    }
                    RuleSource::Bytes(bytes)
                }
                None => RuleSource::Unknown,
            },
        }
    }
}

/// How a create was classified, passed from the directory that decides to the
/// child factory that builds the node, on the same thread and call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextClass {
    Dirty,
    Ignored,
}

thread_local! {
    static NEXT_CLASS: Cell<NextClass> = const { Cell::new(NextClass::Dirty) };
}

/// Runs `create` with the child factory told that the new node is `class`;
/// the factory reads it with [`take_next_class`]. Back to dirty afterwards.
pub fn with_next_class<T>(class: NextClass, create: impl FnOnce() -> T) -> T {
    NEXT_CLASS.with(|slot| slot.set(class));
    let result = create();
    NEXT_CLASS.with(|slot| slot.set(NextClass::Dirty));
    result
}

thread_local! {
    static NEXT_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Runs `create` with the child factory told that the new node is an ignored
/// file whose bytes are at `path`, a name the directory chose (and recorded in
/// the index) before the node exists.
pub fn with_next_ignored_path<T>(path: PathBuf, create: impl FnOnce() -> T) -> T {
    NEXT_PATH.with(|slot| *slot.borrow_mut() = Some(path));
    let result = with_next_class(NextClass::Ignored, create);
    NEXT_PATH.with(|slot| slot.borrow_mut().take());
    result
}

/// The path of the bytes the directory chose, if it did; resets it.
pub fn take_next_path() -> Option<PathBuf> {
    NEXT_PATH.with(|slot| slot.borrow_mut().take())
}

/// What the directory deciding this create said; resets it.
pub fn take_next_class() -> NextClass {
    NEXT_CLASS.with(|slot| slot.replace(NextClass::Dirty))
}

/// What is known of a directory's `.gitignore`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum GitignoreSlot {
    /// Nobody looked at the directory's entries yet (a directory made from
    /// the overlay index, until a call reaches it): its rules are in doubt,
    /// not absent.
    #[default]
    Unknown,
    /// The directory has no `.gitignore` regular file.
    Absent,
    /// The inode of the directory's `.gitignore` regular file.
    File(INodeNo),
}

impl GitignoreSlot {
    fn file(self) -> Option<INodeNo> {
        match self {
            Self::File(ino) => Some(ino),
            Self::Unknown | Self::Absent => None,
        }
    }
}

impl From<Option<INodeNo>> for GitignoreSlot {
    fn from(file: Option<INodeNo>) -> Self {
        file.map_or(Self::Absent, Self::File)
    }
}

#[derive(Default)]
struct DirInfo {
    /// Parent inode and name; `None` for the root and until known.
    link: Option<(INodeNo, OsString)>,
    /// The directory's `.gitignore` regular file, if it has one.
    gitignore: GitignoreSlot,
}

struct IgnoredNode {
    parent: INodeNo,
    name: OsString,
    entry: Persist,
    /// `false` once the entry lost its name (unlinked, or between the halves
    /// of a rename): it has no path, so nothing may write a record for it.
    attached: bool,
}

/// The prefix of the index paths that hold the record of an entry set aside
/// in the middle of a rename (see [`Classifier::move_ignored`]). No mount path
/// starts with `/`, so a restart never shows one.
pub const ASIDE_PREFIX: &str = "/aside-";

/// Whether the index path `path` is a record set aside mid-rename.
pub fn is_aside(path: &str) -> bool {
    path.starts_with(ASIDE_PREFIX)
}

/// The answer for one new entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Ignored,
    NotIgnored,
    /// Some rule source is unknown.
    Doubt,
}

/// A cached matcher, valid while every rule file on the way to the root has
/// the version it had and the base rules are unchanged.
struct CachedChain {
    base_version: u64,
    versions: Vec<(INodeNo, u64)>,
    chain: Arc<GitIgnoreFile>,
}

/// The excludes in force: the base rules under every `.gitignore`.
struct BaseRules {
    /// The bytes of each excludes file in order, which decide whether two
    /// `Settings` are the same; `None` before any arrived.
    key: Option<Vec<Vec<u8>>>,
    matcher: Arc<GitIgnoreFile>,
    /// `false` when no rules are known (none arrived yet, or jj-lib cannot
    /// parse them): `matcher` then holds only what could be read, so a "not
    /// ignored" answer is a doubt, never a reason to promote.
    known: bool,
}

struct State {
    base: BaseRules,
    base_version: u64,
    dirs: HashMap<INodeNo, DirInfo>,
    cells: HashMap<INodeNo, Arc<RuleCell>>,
    ignored: HashMap<INodeNo, IgnoredNode>,
    /// Parent to its overlay children, so a subtree is found without a scan.
    kids: HashMap<INodeNo, HashSet<INodeNo>>,
    chains: HashMap<INodeNo, CachedChain>,
    reclassify: bool,
    /// Paths a snapshot reported since the checkout that applied it, with
    /// that snapshot's generation: tracked as stock jj's working-copy commit
    /// tracks them, so a dirty entry there never moves into the overlay.
    /// The tree id for a whole subtree (a `Tree` entry): what moved there.
    reported: BTreeMap<String, (u64, Option<crate::cas::TreeId>)>,
    /// Bytes files of overlay files gone for good, waiting for the index on
    /// disk to drop their records (lines queued after a failed append).
    discards: Vec<PathBuf>,
    /// Bytes files a set-aside into `lost-` failed to move: kept in place.
    keep: HashSet<PathBuf>,
    /// Records that stay in the index for a file that stopped being an
    /// overlay entry, by the name of its bytes file, with the path and the
    /// record: the file is only reported by a snapshot, or shows as a change
    /// to a tracked file, and nothing has made its bytes safe elsewhere. The
    /// record goes when the checkout retires the file (`discard_bytes`); a
    /// restart before that finds the file where it was.
    retained: BTreeMap<String, (String, Persist)>,
    /// An overlay entry lost its last name since the last cleanup.
    orphans: HashSet<INodeNo>,
    /// Entries halfway through a rename, by the path their records are at:
    /// a rename's first half registers the entry it moves, if it has records,
    /// and its second half (or its rollback) takes it out again, so between
    /// operations this is empty. One path names at most one entry.
    moving: HashMap<String, INodeNo>,
    /// The same, by inode.
    moving_paths: HashMap<INodeNo, String>,
    /// Moves whose index lines were written before the move was made (see
    /// [`Classifier::record_move`]), until the move is made or abandoned.
    prepared: HashMap<INodeNo, PreparedMove>,
    /// Lines appended to the index since it was last rewritten.
    index_lines: usize,
    /// A compaction runs when dead lines exceed twice the live ones plus this.
    compact_slack: usize,
    index_path: Option<PathBuf>,
    /// Entries that stopped being overlay entries and still carry
    /// [`OVERLAY_GENERATION`]: a snapshot gives them real ones before its walk.
    promoted: Vec<(INodeNo, INodeNo, OsString)>,
    /// Where the overlay index is appended; `None` without one (tests).
    journal: Option<Journal>,
    /// The next compaction fails to open the index it wrote, for tests.
    #[cfg(feature = "test-hooks")]
    fail_compaction_reopen: bool,
    /// Rewrites of the index fail as on a full disk while its reserve is
    /// held.
    #[cfg(feature = "test-hooks")]
    full_disk: bool,
}

/// A move whose lines are in the index already.
struct PreparedMove {
    /// Where the moved entry's records were; `None` when it had none (its
    /// record at `new` was written whole).
    old: Option<String>,
    new: String,
    /// The entry that lost `new` in the same rename, set aside: its inode and
    /// the path it was set aside at. `displaced` is the same as the `(path,
    /// aside)` move the overlay's pending entries follow.
    other: Option<(INodeNo, String)>,
    /// Whether the moved entry is registered as moving (an overlay entry is,
    /// a tree directory is not).
    registered: bool,
}

/// What a failed index write is to the caller: `ENOSPC` on a full disk,
/// `EIO` otherwise. The operation was not performed.
pub fn index_error(error: &io::Error) -> VfsError {
    tracing::warn!("cannot write the overlay index: {error}");
    let errno = match error.raw_os_error() {
        Some(libc::ENOSPC) => libc::ENOSPC,
        _ => libc::EIO,
    };
    VfsError::from(io::Error::from_raw_os_error(errno))
}

/// The classifier of one workspace; see the module documentation.
pub struct Classifier {
    state: Mutex<State>,
}

impl Default for Classifier {
    fn default() -> Self {
        Self::new()
    }
}

/// Reads a clean `.gitignore` from jj-daemon; `None` when it cannot be read.
pub type CleanReader<'a> = &'a dyn Fn(&FileId, &str) -> Option<Vec<u8>>;

impl Classifier {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                // No excludes until the first `Settings`, and "not ignored" is
                // a doubt until then, so nothing is promoted on a guess.
                // jjfsd mounts only after them, so a real start never runs
                // in this state.
                base: BaseRules {
                    key: None,
                    matcher: base_matcher(b""),
                    known: false,
                },
                base_version: 1,
                dirs: HashMap::new(),
                cells: HashMap::new(),
                ignored: HashMap::new(),
                kids: HashMap::new(),
                chains: HashMap::new(),
                reclassify: false,
                reported: BTreeMap::new(),
                discards: Vec::new(),
                keep: HashSet::new(),
                retained: BTreeMap::new(),
                orphans: HashSet::new(),
                moving: HashMap::new(),
                moving_paths: HashMap::new(),
                prepared: HashMap::new(),
                index_lines: 0,
                compact_slack: 64,
                index_path: None,
                promoted: Vec::new(),
                journal: None,
                #[cfg(feature = "test-hooks")]
                fail_compaction_reopen: false,
                #[cfg(feature = "test-hooks")]
                full_disk: false,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Sets the rules that apply before every `.gitignore` (the excludes of
    /// the `Settings`, as raw bytes). See [`Self::apply_excludes`].
    pub fn set_base_rules(&self, rules: Vec<u8>) {
        self.apply_excludes(&[IgnoreFile {
            origin: "<excludes>".to_owned(),
            content: rules,
        }]);
    }

    /// Makes `excludes` (lowest precedence first) the base rules, chained as
    /// stock jj chains them. Returns whether anything changed: equal bytes,
    /// file by file, change nothing. Otherwise every cached matcher is dropped
    /// and the next snapshot re-evaluates all overlay entries from the root.
    /// A set that jj-lib cannot parse is a doubt: new entries are classified by
    /// the `.gitignore` files alone and "not ignored" is never trusted, so
    /// nothing is promoted or hidden on it until a good set arrives.
    pub fn apply_excludes(&self, excludes: &[IgnoreFile]) -> bool {
        let key: Vec<Vec<u8>> = excludes.iter().map(|file| file.content.clone()).collect();
        if self.state().base.key.as_ref() == Some(&key) {
            return false;
        }
        self.apply_base(key, base_ignores(excludes))
    }

    /// [`Self::apply_excludes`] with the key and the parse result given, so a
    /// parse failure can be told apart from a change of bytes.
    pub fn apply_base(
        &self,
        key: Vec<Vec<u8>>,
        parsed: Result<Arc<GitIgnoreFile>, GitIgnoreError>,
    ) -> bool {
        let (matcher, known) = match parsed {
            Ok(matcher) => (matcher, true),
            Err(error) => {
                tracing::warn!(
                    "cannot parse the excludes ({error}): ignored files stay as they are until \
                     good ones arrive"
                );
                (base_matcher(b""), false)
            }
        };
        let mut state = self.state();
        if state.base.key.as_ref() == Some(&key) {
            return false;
        }
        state.base = BaseRules {
            key: Some(key),
            matcher,
            known,
        };
        state.base_version += 1;
        state.chains.clear();
        state.reclassify = true;
        true
    }

    /// Records that the directory `ino` is the child `name` of `parent`.
    pub fn link_dir(&self, ino: INodeNo, parent: INodeNo, name: OsString) {
        let mut state = self.state();
        state.dirs.entry(ino).or_default().link = Some((parent, name));
        // Everything below it has a new path.
        state.chains.clear();
    }

    /// Records the inode of the directory's `.gitignore` regular file.
    pub fn set_dir_gitignore(&self, dir: INodeNo, file: Option<INodeNo>) {
        self.state().dirs.entry(dir).or_default().gitignore = file.into();
    }

    /// The inode last recorded as the directory's `.gitignore`.
    pub fn dir_gitignore(&self, dir: INodeNo) -> Option<INodeNo> {
        self.state()
            .dirs
            .get(&dir)
            .and_then(|info| info.gitignore.file())
    }

    /// The cell of the `.gitignore` file `ino`, made on first use.
    pub fn cell_for(&self, ino: INodeNo) -> Arc<RuleCell> {
        Arc::clone(
            self.state()
                .cells
                .entry(ino)
                .or_insert_with(|| Arc::new(RuleCell::new())),
        )
    }

    pub fn has_cell(&self, ino: INodeNo) -> bool {
        self.state().cells.contains_key(&ino)
    }

    /// The `(directory, .gitignore)` pairs whose rule file has no live cell:
    /// a node must report its bytes before they can be read.
    pub fn unbound_gitignores(&self) -> Vec<(INodeNo, INodeNo)> {
        let state = self.state();
        state
            .dirs
            .iter()
            .filter_map(|(dir, info)| Some((*dir, info.gitignore.file()?)))
            .filter(|(_, file)| state.cells.get(file).is_none_or(|cell| cell.is_gone()))
            .collect()
    }

    /// A rule file changed (written, replaced, removed, moved, checked out):
    /// the next snapshot re-evaluates the overlay entries.
    pub fn mark_rules_changed(&self) {
        self.state().reclassify = true;
    }

    /// Whether a snapshot must re-evaluate the overlay entries first.
    pub fn reclassify_pending(&self) -> bool {
        self.state().reclassify
    }

    /// Whether a change to the overlay index is not on disk yet.
    pub fn index_unwritten(&self) -> bool {
        self.state()
            .journal
            .as_ref()
            .is_some_and(Journal::has_unwritten)
    }

    /// Deletes the bytes file `path` of an overlay file gone for good, once
    /// the index on disk no longer records it: at once, or after the queued
    /// lines are written. Keeps a file a set-aside failed to move.
    pub fn discard_bytes(&self, path: PathBuf) {
        let mut state = self.state();
        // The file is retired: its record, kept until now, goes first.
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            Self::release_retained(&mut state, name, None);
        }
        state.discards.push(path);
        Self::settle_discards(&mut state);
    }

    /// Ends the retention of the record of the bytes file `data`: the record
    /// leaves the index, unless it is at `keep` (the entry is recorded there
    /// again) or names other bytes by now.
    fn release_retained(state: &mut State, data: &str, keep: Option<&str>) {
        let Some((path, _)) = state.retained.remove(data) else {
            return;
        };
        if keep == Some(path.as_str()) {
            return;
        }
        let names_it = state
            .journal
            .as_ref()
            .and_then(|journal| journal.get(&path))
            .is_some_and(|entry| entry.data == data);
        if names_it {
            Self::journal_rm(state, Some(path));
        }
    }

    /// The record `entry` at `path`, which the index holds, stays in it while
    /// the file shows as a change to a tracked file (see `retained`).
    pub fn retain_record(&self, path: &str, entry: &Persist) {
        if matches!(entry.kind, PersistKind::File { .. }) && !entry.data.is_empty() {
            self.state()
                .retained
                .insert(entry.data.clone(), (path.to_owned(), entry.clone()));
        }
    }

    /// The set-aside of the bytes file `path` into `lost-` failed: it stays
    /// where it is, and nothing deletes it.
    pub fn keep_bytes(&self, path: PathBuf) {
        self.state().keep.insert(path);
    }

    /// Deletes the waiting bytes files, if the index on disk is up to date.
    fn settle_discards(state: &mut State) {
        if state.discards.is_empty() || state.journal.as_ref().is_some_and(Journal::has_unwritten) {
            return;
        }
        for path in std::mem::take(&mut state.discards) {
            if state.keep.contains(&path) {
                tracing::warn!(
                    "keeping {}: it could not be set aside into lost-",
                    path.display()
                );
                continue;
            }
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!("cannot delete ignored bytes {}: {error}", path.display());
                }
            }
        }
    }

    /// Notes what a snapshot at `generation` reported: a file or symlink at
    /// `path` (`subtree` false), a whole subtree there (`subtree`), or, with
    /// `deleted`, that nothing is there any more.
    pub fn note_reported(
        &self,
        path: &str,
        generation: u64,
        subtree: Option<crate::cas::TreeId>,
        deleted: bool,
    ) {
        let mut state = self.state();
        let below = format!("{path}/");
        state
            .reported
            .retain(|reported, _| reported != path && !reported.starts_with(&below));
        if !deleted {
            state
                .reported
                .insert(path.to_owned(), (generation, subtree));
        }
    }

    /// A checkout applied the tree of the snapshots up to `generation`: what
    /// they reported is the tree's now.
    pub fn checkout_applied(&self, generation: u64) {
        self.state()
            .reported
            .retain(|_, (reported_at, _)| *reported_at > generation);
    }

    /// Whether a snapshot reported `path` since the checkout that applied it
    /// (as a file, or within a subtree it reported).
    pub fn was_reported(&self, path: &str) -> bool {
        let state = self.state();
        if state.reported.contains_key(path) {
            return true;
        }
        let mut at = path;
        while let Some((parent, _)) = at.rsplit_once('/') {
            if state
                .reported
                .get(parent)
                .is_some_and(|(_, subtree)| subtree.is_some())
            {
                return true;
            }
            at = parent;
        }
        false
    }

    /// Whether a snapshot reported a file or symlink at exactly `path` since
    /// the checkout that applied it (not merely something below a subtree it
    /// reported). Stock jj holds such a path as tracked until its next
    /// snapshot, so a file made again there is not ignored.
    pub fn was_reported_as_file(&self, path: &str) -> bool {
        self.state()
            .reported
            .get(path)
            .is_some_and(|(_, subtree)| subtree.is_none())
    }

    /// The subtrees a snapshot reported above `path` since the checkout that
    /// applied it, each as its path and the tree that moved there. A file the
    /// tree holds at the rest of the path came with the directory: stock jj
    /// holds it as tracked until the next snapshot, whatever the rules say.
    pub fn reported_trees_above(&self, path: &str) -> Vec<(String, crate::cas::TreeId)> {
        let state = self.state();
        let mut found = Vec::new();
        let mut at = path;
        while let Some((parent, _)) = at.rsplit_once('/') {
            if let Some((_, Some(tree_id))) = state.reported.get(parent) {
                found.push((parent.to_owned(), tree_id.clone()));
            }
            at = parent;
        }
        found
    }

    /// Whether any overlay entry exists.
    pub fn has_ignored(&self) -> bool {
        !self.state().ignored.is_empty()
    }

    /// Sets how many dead index lines beyond twice the live ones a compaction
    /// tolerates (64 by default); tests make it small.
    pub fn set_compaction_slack(&self, slack: usize) {
        self.state().compact_slack = slack;
    }

    /// Where the index is, for rewrites.
    pub fn set_index_path(&self, path: PathBuf) {
        self.state().index_path = Some(path);
    }

    /// Rewrites the index when most of its lines are dead: `pending` are the
    /// entries no hydration has made yet, with their full paths.
    pub fn compact_index(&self, pending: BTreeMap<String, Persist>) {
        let mut state = self.state();
        // Every snapshot writes what an earlier failed append left behind,
        // in case nothing else changes before a crash.
        if let Some(journal) = &mut state.journal
            && let Err(error) = journal.repair()
        {
            tracing::warn!("cannot write the overlay index yet: {error}");
        }
        Self::settle_discards(&mut state);
        let live = state.ignored.len() + pending.len();
        // Bytes wait for lines that still do not fit (a full disk): the
        // rewrite is the way out, whatever the dead lines count.
        let stuck = !state.discards.is_empty()
            && state.journal.as_ref().is_some_and(Journal::has_unwritten);
        if !stuck && state.index_lines < 2 * live + state.compact_slack {
            return;
        }
        let Some(path) = state.index_path.clone() else {
            return;
        };
        let mut entries = pending;
        // The records of files that only stopped being overlay entries.
        for (retained_path, entry) in state.retained.values() {
            entries.insert(retained_path.clone(), entry.clone());
        }
        // An entry that lost its name has no record to keep.
        for node in state.ignored.values().filter(|node| node.attached) {
            if let Some(entry_path) = Self::child_path(&state, node.parent, &node.name) {
                entries.insert(entry_path, node.entry.clone());
            }
        }
        #[cfg(feature = "test-hooks")]
        let reopen_fails = std::mem::take(&mut state.fail_compaction_reopen);
        #[cfg(not(feature = "test-hooks"))]
        let reopen_fails = false;
        if stuck {
            // The disk is full: the rewrite needs the room the reserve holds.
            crate::overlay_index::release_reserve(&path);
        }
        #[cfg(feature = "test-hooks")]
        let rewritten = if state.full_disk && crate::overlay_index::reserve_held(&path) {
            Err(crate::overlay_index::NotReplaced(
                io::Error::from_raw_os_error(libc::ENOSPC),
            ))
        } else {
            crate::overlay_index::rewrite(&path, &entries)
        };
        #[cfg(not(feature = "test-hooks"))]
        let rewritten = crate::overlay_index::rewrite(&path, &entries);
        if let Err(error) = rewritten {
            // The index is still the file the journal appends to, whole: the
            // journal goes on. The dead lines are counted afresh, so the next
            // attempt waits until they have doubled again.
            state.index_lines = entries.len();
            tracing::warn!("cannot compact the overlay index: {error}");
            return;
        }
        let reopened = if reopen_fails {
            Err(io::Error::from_raw_os_error(libc::EMFILE))
        } else {
            Journal::open(&path, entries.clone())
        };
        match reopened {
            Ok(journal) => {
                state.journal = Some(journal);
                state.index_lines = entries.len();
                // The index on disk records every removal now, though the
                // lines that would have said so never fit (a full disk): the
                // bytes that waited for them go, which is what frees the
                // space.
                Self::settle_discards(&mut state);
                crate::overlay_index::fill_reserve(&path);
            }
            Err(error) => {
                // The index was replaced under the journal's handle, which
                // now names the old file: the journal must rewrite the index
                // from memory, and open it again, before its next line.
                if let Some(journal) = &mut state.journal {
                    journal.mark_broken();
                }
                tracing::warn!("cannot open the compacted overlay index: {error}");
            }
        }
    }

    /// Makes the next `count` appends to the index fail, after writing half
    /// their line if `short`; see `Journal::fail_appends`.
    #[cfg(feature = "test-hooks")]
    pub fn fail_index_appends(&self, count: usize, short: bool) {
        if let Some(journal) = &mut self.state().journal {
            journal.fail_appends(count, short);
        }
    }

    /// Lets the next `pass` appends to the index succeed, then makes the
    /// `count` after them fail.
    #[cfg(feature = "test-hooks")]
    pub fn fail_index_appends_after(&self, pass: usize, count: usize) {
        if let Some(journal) = &mut self.state().journal {
            journal.fail_appends_after(pass, count);
        }
    }

    /// Writes the queued lines of the index and syncs it (see
    /// `Journal::sync`).
    pub fn sync_index(&self) -> io::Result<()> {
        match &mut self.state().journal {
            Some(journal) => journal.sync(),
            None => Ok(()),
        }
    }

    /// How many times the index was synced so far.
    #[cfg(feature = "test-hooks")]
    pub fn index_syncs_made(&self) -> usize {
        self.state()
            .journal
            .as_ref()
            .map_or(0, crate::overlay_index::Journal::syncs_made)
    }

    /// How many appends to the index were tried so far.
    #[cfg(feature = "test-hooks")]
    pub fn index_appends_made(&self) -> usize {
        self.state()
            .journal
            .as_ref()
            .map_or(0, crate::overlay_index::Journal::appends_made)
    }

    /// Makes the disk "full" for the index until its reserve is released:
    /// appends and rewrites fail with `ENOSPC` while it is held.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn fill_disk_until_reserve_released(&self) {
        let mut state = self.state();
        state.full_disk = true;
        if let Some(journal) = &mut state.journal {
            journal.fill_disk_until_reserve_released();
        }
    }

    /// Makes the next compaction fail after it replaced the index, when it
    /// opens the new one (as with no file descriptors left).
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn fail_next_compaction_reopen(&self) {
        self.state().fail_compaction_reopen = true;
    }

    /// How many entries are registered as halfway through a rename; between
    /// operations always none.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn moving_entries(&self) -> usize {
        self.state().moving.len()
    }

    /// Rewrites the index if an append to it failed (see `Journal`), without
    /// waiting: `Ok(false)` when another thread holds the classifier (a
    /// snapshot that outlived shutdown), so a stop is never held up here.
    pub fn try_repair_index(&self) -> io::Result<bool> {
        let mut state = match self.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(false),
        };
        if let Some(journal) = &mut state.journal {
            journal.repair()?;
        }
        Self::settle_discards(&mut state);
        Ok(true)
    }

    /// Writes the index lines still queued, waiting for the classifier.
    pub fn repair_index(&self) -> io::Result<()> {
        match &mut self.state().journal {
            Some(journal) => journal.repair(),
            None => Ok(()),
        }
    }

    /// Starts recording overlay entries in `journal`.
    pub fn set_journal(&self, journal: Journal) {
        self.state().journal = Some(journal);
    }

    /// The mount path of the entry `name` of the directory `dir`.
    fn child_path(state: &State, dir: INodeNo, name: &OsString) -> Option<String> {
        let chain = Self::chain_to_root(state, dir)?;
        let dir_path = chain.last().map_or("", |(path, _)| path.as_str());
        let name = name.to_str()?;
        Some(if dir_path.is_empty() {
            name.to_owned()
        } else {
            format!("{dir_path}/{name}")
        })
    }

    fn write_del(state: &mut State, path: &str) {
        state.index_lines += 1;
        if let Some(journal) = &mut state.journal
            && let Err(error) = journal.del(path)
        {
            tracing::warn!("cannot record the removal of {path} in the overlay index: {error}");
        }
        Self::settle_discards(state);
    }

    fn journal_set(state: &mut State, path: Option<String>, entry: &Persist) {
        let at = path.clone();
        Self::journal_set_only(state, path, entry);
        Self::release_retained_for(state, at.as_deref(), entry);
    }

    /// The entry `entry`, recorded at `at`, is the file a retained record
    /// stands for, at a new path: that record is no longer needed.
    fn release_retained_for(state: &mut State, at: Option<&str>, entry: &Persist) {
        if matches!(entry.kind, PersistKind::File { .. }) && !entry.data.is_empty() {
            Self::release_retained(state, &entry.data, at);
        }
    }

    fn journal_set_only(state: &mut State, path: Option<String>, entry: &Persist) {
        let Some(path) = path else {
            tracing::warn!("an ignored entry has no known path; it will not survive a restart");
            return;
        };
        // Its line was written before the entry was made (see `record_new`).
        if state
            .journal
            .as_ref()
            .is_some_and(|journal| journal.get(&path) == Some(entry))
        {
            return;
        }
        state.index_lines += 1;
        if let Some(journal) = &mut state.journal
            && let Err(error) = journal.set(&path, entry)
        {
            tracing::warn!("cannot record {path} in the overlay index: {error}");
        }
        Self::settle_discards(state);
    }

    fn journal_del(state: &mut State, path: Option<String>) {
        let Some(path) = path else {
            return;
        };
        Self::write_del(state, &path);
    }

    /// Removes `path` and everything below it from the index.
    pub fn forget_path(&self, path: &str) {
        let mut state = self.state();
        Self::journal_del(&mut state, Some(path.to_owned()));
    }

    fn journal_rm(state: &mut State, path: Option<String>) {
        state.index_lines += 1;
        if let (Some(path), Some(journal)) = (path, &mut state.journal)
            && let Err(error) = journal.rm(&path)
        {
            tracing::warn!("cannot record the removal of {path} in the overlay index: {error}");
        }
    }

    fn journal_mv(state: &mut State, old: &str, new: &str) {
        state.index_lines += 1;
        if let Some(journal) = &mut state.journal
            && let Err(error) = journal.mv(old, new)
        {
            tracing::warn!("cannot record the move of {old} in the overlay index: {error}");
        }
    }

    /// The tree directory `ino` moved to a new path (`old` is the path it
    /// had): overlay entries below it move in the index with it.
    /// Returns the records set aside on the way (see [`Self::displace`]).
    pub fn dir_moved(&self, old: &str, ino: INodeNo) -> Vec<(String, String)> {
        let mut state = self.state();
        let Some(chain) = Self::chain_to_root(&state, ino) else {
            return Vec::new();
        };
        let new = chain.last().map_or(String::new(), |(path, _)| path.clone());
        if let Some(prepared) = state.prepared.remove(&ino) {
            // The lines were written before the move.
            return prepared
                .other
                .map(|(_, aside)| (new, aside))
                .into_iter()
                .collect();
        }
        let displaced = Self::displace(&mut state, ino, &new);
        if old != new {
            Self::journal_mv(&mut state, old, &new);
        }
        displaced
    }

    /// Whether the index holds a record at `path` or below it.
    pub fn holds_records_at_or_below(&self, path: &str) -> bool {
        Self::holds_records(&self.state(), path)
    }

    /// Whether the index holds a record at `path` or below it.
    fn holds_records(state: &State, path: &str) -> bool {
        state
            .journal
            .as_ref()
            .is_some_and(|journal| journal.holds_at_or_below(path))
    }

    /// Whether the index holds a record at exactly `path`.
    fn holds_record(state: &State, path: &str) -> bool {
        state
            .journal
            .as_ref()
            .is_some_and(|journal| journal.holds(path))
    }

    /// Registers `ino`, whose records are at `path`, as halfway through a
    /// rename.
    fn register_moving(state: &mut State, ino: INodeNo, path: String) {
        // One path names at most one entry: two renames never overlap, and a
        // rename's first halves remove distinct paths. Only a rename whose
        // rollback failed too can leave an entry behind (its inode lost every
        // name and goes with the next cleanup); it is dropped here.
        if let Some(stale) = state.moving.insert(path.clone(), ino)
            && stale != ino
        {
            tracing::warn!(
                "inode {stale} was left halfway through a failed rename at {path}; dropping it \
                 for inode {ino}"
            );
            state.moving_paths.remove(&stale);
        }
        if let Some(old) = state.moving_paths.insert(ino, path.clone())
            && old != path
        {
            state.moving.remove(&old);
        }
    }

    /// Takes `ino` out of the entries halfway through a rename, with the path
    /// its records are at.
    fn take_moving(state: &mut State, ino: INodeNo) -> Option<String> {
        let path = state.moving_paths.remove(&ino)?;
        state.moving.remove(&path);
        Some(path)
    }

    /// The path a directory that is not an overlay entry had its records at
    /// when its rename's first half took its name, taken once; `None` when
    /// it had none, so there is nothing to move.
    pub fn take_moving_dir(&self, ino: INodeNo) -> Option<String> {
        Self::take_moving(&mut self.state(), ino)
    }

    /// The mount path of the directory `ino`, if known.
    pub fn dir_path(&self, ino: INodeNo) -> Option<String> {
        let state = self.state();
        Self::chain_to_root(&state, ino)?
            .last()
            .map(|(path, _)| path.clone())
    }

    /// Whether the classifier knows the mount path of the entry `name` of the
    /// directory `dir`, which an index record needs.
    pub fn child_path_known(&self, dir: INodeNo, name: &OsString) -> bool {
        Self::child_path(&self.state(), dir, name).is_some()
    }

    /// Records a new overlay entry, and in the index.
    pub fn mark_ignored(&self, ino: INodeNo, parent: INodeNo, name: OsString, entry: Persist) {
        let mut state = self.state();
        let path = Self::child_path(&state, parent, &name);
        Self::journal_set(&mut state, path, &entry);
        state.ignored.insert(
            ino,
            IgnoredNode {
                parent,
                name,
                entry,
                attached: true,
            },
        );
        state.kids.entry(parent).or_default().insert(ino);
    }

    /// Marks `ino`, made from the index by a hydration of `parent`, as the
    /// overlay entry `name`; the index already holds it. The rules may no
    /// longer ignore it, so the next snapshot re-evaluates.
    pub fn restore_ignored(&self, ino: INodeNo, parent: INodeNo, name: OsString, entry: Persist) {
        let mut state = self.state();
        state.reclassify = true;
        if entry.kind == PersistKind::Dir {
            state.dirs.entry(ino).or_default().link = Some((parent, name.clone()));
            state.chains.clear();
        }
        state.ignored.insert(
            ino,
            IgnoredNode {
                parent,
                name,
                entry,
                attached: true,
            },
        );
        state.kids.entry(parent).or_default().insert(ino);
    }

    /// The entry `ino` lost its name. `moving`: the first half of a rename,
    /// whose second half (or rollback) gives it a name again with
    /// [`Self::move_ignored`] or `dir_moved`; it is registered at the path its
    /// records are at, if it has any, until then. Otherwise it is gone for
    /// good (unlinked, removed, replaced): its records leave the index at
    /// once, so neither a crash nor a restart brings it back, and nothing
    /// answers for its path any more.
    pub fn removed(&self, ino: INodeNo, moving: bool) {
        let mut state = self.state();
        let Some(node) = state.ignored.get(&ino) else {
            // A directory that is not an overlay entry may have records at
            // or below its path: its own, kept while ignored entries were
            // below it, and theirs.
            let path = state
                .dirs
                .contains_key(&ino)
                .then(|| Self::chain_to_root(&state, ino))
                .flatten()
                .and_then(|chain| chain.last().map(|(path, _)| path.clone()))
                .filter(|path| Self::holds_records(&state, path));
            match path {
                Some(path) if moving => Self::register_moving(&mut state, ino, path),
                // A removed directory is empty; only its kept record is left.
                path => Self::journal_del(&mut state, path),
            }
            return;
        };
        if !node.attached {
            return;
        }
        let (parent, path) = (
            node.parent,
            Self::child_path(&state, node.parent, &node.name),
        );
        if let Some(node) = state.ignored.get_mut(&ino) {
            node.attached = false;
        }
        if let Some(kids) = state.kids.get_mut(&parent) {
            kids.remove(&ino);
        }
        match path {
            Some(path) if moving => Self::register_moving(&mut state, ino, path),
            path => Self::journal_del(&mut state, path),
        }
        // A directory that stopped being an overlay entry kept its own record
        // for the ignored entries below it; with the last of them gone, so is
        // the record, or a restart brings the directory back as ignored.
        let emptied = parent != INodeNo::ROOT
            && !state.ignored.contains_key(&parent)
            && state.kids.get(&parent).is_none_or(|kids| kids.is_empty());
        if emptied
            && let Some(dir_path) = Self::chain_to_root(&state, parent)
                .and_then(|chain| chain.last().map(|(path, _)| path.clone()))
            && Self::holds_record(&state, &dir_path)
        {
            Self::journal_rm(&mut state, Some(dir_path));
        }
    }

    /// Takes `ino` and everything below it out of the overlay for good, with
    /// their paths and index entries, and removes them from the index: the
    /// tree has an entry of another kind there, so the tree wins.
    pub fn take_subtree(&self, ino: INodeNo) -> Vec<(String, Persist)> {
        let mut state = self.state();
        let top = state
            .ignored
            .get(&ino)
            .and_then(|node| Self::child_path(&state, node.parent, &node.name));
        let mut found = Vec::new();
        let mut stack = vec![(ino, top.clone())];
        while let Some((at, path)) = stack.pop() {
            let Some(node) = state.ignored.get(&at) else {
                continue;
            };
            let entry = node.entry.clone();
            if let Some(kids) = state.kids.get(&at) {
                for kid in kids {
                    let name = state.ignored.get(kid).and_then(|n| n.name.to_str());
                    let path = path.as_ref().zip(name).map(|(p, n)| format!("{p}/{n}"));
                    stack.push((*kid, path));
                }
            }
            found.push((at, path, entry));
        }
        Self::journal_del(&mut state, top);
        found
            .into_iter()
            .map(|(at, path, entry)| {
                Self::unmark_locked(&mut state, at);
                state.kids.remove(&at);
                (path.unwrap_or_default(), entry)
            })
            .collect()
    }

    /// A checkout removed entries from the directory `dir` behind the
    /// classifier's back: overlay entries of `dir` that are not among
    /// `present` leave the table and the index, so a record cannot outlive
    /// its entry and be taken for the next one made at that path.
    pub fn drop_gone_kids(
        &self,
        dir: INodeNo,
        present: &HashSet<INodeNo>,
    ) -> Vec<(String, Persist)> {
        let gone: Vec<INodeNo> = self
            .state()
            .kids
            .get(&dir)
            .into_iter()
            .flatten()
            .filter(|kid| !present.contains(kid))
            .copied()
            .collect();
        gone.into_iter()
            .flat_map(|kid| self.take_subtree(kid))
            .collect()
    }

    /// The permission bits of the overlay file or directory `ino` changed (a
    /// chmod): the
    /// index keeps them for a restart.
    pub fn set_perm(&self, ino: INodeNo, perm: u16) {
        let mut state = self.state();
        let Some(node) = state.ignored.get_mut(&ino) else {
            return;
        };
        match &mut node.entry.kind {
            PersistKind::File { executable } => *executable = perm & 0o111 != 0,
            PersistKind::Dir => {}
            PersistKind::Symlink => return,
        }
        if node.entry.perm == Some(perm) {
            return;
        }
        node.entry.perm = Some(perm);
        if !node.attached {
            // Unlinked but open: no record to update.
            return;
        }
        let entry = node.entry.clone();
        let path = state
            .ignored
            .get(&ino)
            .and_then(|node| Self::child_path(&state, node.parent, &node.name));
        Self::journal_set(&mut state, path, &entry);
    }

    /// Writes the index line of an overlay entry about to be made, at `name`
    /// in `parent`, before it is made: with the line on disk a restart finds
    /// the entry whatever follows, and when the line cannot be written
    /// (`ENOSPC` on a full disk) the caller refuses the operation, so no
    /// operation was acknowledged without its line. [`Self::mark_ignored`]
    /// then registers the entry without writing the line again; if the
    /// operation fails after all, [`Self::unrecord_new`] takes the line back.
    pub fn record_new(&self, parent: INodeNo, name: &OsString, entry: &Persist) -> io::Result<()> {
        let mut state = self.state();
        let Some(path) = Self::child_path(&state, parent, name) else {
            tracing::warn!("an ignored entry has no known path; it will not survive a restart");
            return Ok(());
        };
        if let Some(journal) = &mut state.journal {
            journal.set_ahead(&path, entry)?;
            state.index_lines += 1;
        }
        Self::settle_discards(&mut state);
        Ok(())
    }

    /// Takes back the line [`Self::record_new`] wrote, for an operation that
    /// failed after it. If the removal line cannot be written either, the
    /// stale line stays: it names bytes that are not there, which a restart
    /// reads as nothing.
    pub fn unrecord_new(&self, parent: INodeNo, name: &OsString) {
        let mut state = self.state();
        let path = Self::child_path(&state, parent, name);
        Self::journal_rm(&mut state, path);
    }

    /// The entry [`Self::set_perm`] would record for `perm`, and where; `None`
    /// when nothing changes in the index.
    fn perm_entry(state: &State, ino: INodeNo, perm: u16) -> Option<(String, Persist)> {
        let node = state.ignored.get(&ino)?;
        if !node.attached {
            return None;
        }
        let mut entry = node.entry.clone();
        match &mut entry.kind {
            PersistKind::File { executable } => *executable = perm & 0o111 != 0,
            PersistKind::Dir => {}
            PersistKind::Symlink => return None,
        }
        if entry.perm == Some(perm) {
            return None;
        }
        entry.perm = Some(perm);
        let path = Self::child_path(state, node.parent, &node.name)?;
        Some((path, entry))
    }

    /// Writes the line of a chmod of the overlay entry `ino` before the mode
    /// changes; see [`Self::record_new`]. [`Self::set_perm`] then changes
    /// what jjfsd knows, and [`Self::unrecord_perm`] takes the line back.
    pub fn record_perm(&self, ino: INodeNo, perm: u16) -> io::Result<()> {
        let mut state = self.state();
        let Some((path, entry)) = Self::perm_entry(&state, ino, perm) else {
            return Ok(());
        };
        if let Some(journal) = &mut state.journal {
            journal.set_ahead(&path, &entry)?;
            state.index_lines += 1;
        }
        Ok(())
    }

    /// Takes back what [`Self::record_perm`] wrote: the entry as jjfsd still
    /// knows it is written again.
    pub fn unrecord_perm(&self, ino: INodeNo) {
        let mut state = self.state();
        let Some(node) = state.ignored.get(&ino) else {
            return;
        };
        if !node.attached {
            return;
        }
        let entry = node.entry.clone();
        let path = Self::child_path(&state, node.parent, &node.name);
        let Some(path) = path else {
            return;
        };
        state.index_lines += 1;
        if let Some(journal) = &mut state.journal
            && let Err(error) = journal.set(&path, &entry)
        {
            tracing::warn!("cannot take back the mode of {path} in the overlay index: {error}");
        }
    }

    /// Like [`Self::displace`], but only finds what is to be set aside: the
    /// lines are written (and the entry registered at its new place) by
    /// [`Self::prepare_move`], with the move's own.
    fn plan_displace(state: &State, ino: INodeNo, path: &str) -> Option<(INodeNo, String)> {
        let &other = state.moving.get(path)?;
        if other == ino {
            return None;
        }
        Some((other, format!("{ASIDE_PREFIX}{}", other.as_u64())))
    }

    /// Writes the lines of a move to `new` before it is made, as one append.
    /// `old` is where the records of what moves are (a move of an entry with
    /// none, `entry`, writes its record whole). Anything that must be set
    /// aside for it is set aside by the same append. With `queue` (a
    /// rollback) the lines are queued when the disk has no room, and the move
    /// is never refused.
    fn prepare_move(
        state: &mut State,
        ino: INodeNo,
        old: Option<String>,
        new: String,
        entry: Option<&Persist>,
        registered: bool,
        queue: bool,
    ) -> io::Result<()> {
        let other = Self::plan_displace(state, ino, &new);
        let mut changes = Vec::new();
        if let Some((_, aside)) = &other {
            changes.push(Change::Mv(new.clone(), aside.clone()));
        }
        match (&old, entry) {
            (Some(old), _) if *old != new => changes.push(Change::Mv(old.clone(), new.clone())),
            (None, Some(entry)) => changes.push(Change::Set(new.clone(), entry.clone())),
            _ => {}
        }
        if let Some(journal) = &mut state.journal
            && !changes.is_empty()
        {
            if queue {
                if let Err(error) = journal.changes_queued(&changes) {
                    tracing::warn!(
                        "cannot record the rollback of {new} in the overlay index: {error}"
                    );
                }
            } else {
                journal.changes_ahead(&changes)?;
            }
        }
        if let Some((other, aside)) = &other {
            if state.journal.is_some() {
                state.index_lines += 1;
            }
            Self::register_moving(state, *other, aside.clone());
        }
        state.index_lines += 1;
        if let (None, Some(entry)) = (&old, entry) {
            Self::release_retained_for(state, Some(&new), entry);
        }
        if registered && old.is_some() {
            // A rollback finds the records where they are now.
            Self::register_moving(state, ino, new.clone());
        }
        state.prepared.insert(
            ino,
            PreparedMove {
                old,
                new,
                other,
                registered,
            },
        );
        Ok(())
    }

    /// Writes the index lines for the overlay entry `ino` getting the name
    /// `name` in `parent` (the second half of a rename), before it does:
    /// [`Self::move_ignored`] then writes none. When the lines cannot be
    /// written the rename is refused, and the entry stays as it was.
    /// [`Self::abandon_move`] takes the lines back if the rename fails after
    /// all.
    pub fn record_move(
        &self,
        ino: INodeNo,
        parent: INodeNo,
        name: &OsString,
        rollback: bool,
    ) -> io::Result<()> {
        let mut state = self.state();
        let Some(node) = state.ignored.get(&ino) else {
            return Ok(());
        };
        let entry = node.entry.clone();
        let Some(new) = Self::child_path(&state, parent, name) else {
            return Ok(());
        };
        let old = state.moving_paths.get(&ino).cloned();
        Self::prepare_move(&mut state, ino, old, new, Some(&entry), true, rollback)
    }

    /// Whether the index can take a line now (see `Journal::check_room`); a
    /// rename that needs lines asks before it removes anything.
    pub fn check_index_room(&self) -> io::Result<()> {
        let mut state = self.state();
        let Some(journal) = &mut state.journal else {
            return Ok(());
        };
        journal.check_room()?;
        state.index_lines += 1;
        Ok(())
    }

    /// Whether `ino` is an overlay directory with overlay entries below it:
    /// were it to become a normal directory, its record would stay, for them
    /// (see [`Self::unmark`]).
    pub fn keeps_kids(&self, ino: INodeNo) -> bool {
        let state = self.state();
        Self::keeps_kids_locked(&state, ino)
    }

    fn keeps_kids_locked(state: &State, ino: INodeNo) -> bool {
        state
            .ignored
            .get(&ino)
            .is_some_and(|node| node.entry.kind == PersistKind::Dir)
            && state.kids.get(&ino).is_some_and(|kids| !kids.is_empty())
    }

    /// Whether `ino` is an overlay entry that lost its name for good (removed
    /// by the operation that now gives it back, as a rename's target is when
    /// the rename fails): its records are gone, and giving it a name again
    /// writes them anew.
    pub fn was_removed_for_good(&self, ino: INodeNo) -> bool {
        let state = self.state();
        state
            .ignored
            .get(&ino)
            .is_some_and(|node| !node.attached && !state.moving_paths.contains_key(&ino))
    }

    /// The path the records of the tree directory `ino`, halfway through a
    /// rename, are at; it stays registered.
    pub fn peek_moving_dir(&self, ino: INodeNo) -> Option<String> {
        self.state().moving_paths.get(&ino).cloned()
    }

    /// Writes the lines for the tree directory `ino`, whose records are at
    /// `old`, getting the name `name` in `parent`, before it does;
    /// [`Self::dir_moved`] then writes none. See [`Self::record_move`].
    pub fn record_dir_move(
        &self,
        old: &str,
        ino: INodeNo,
        parent: INodeNo,
        name: &OsString,
        rollback: bool,
    ) -> io::Result<()> {
        let mut state = self.state();
        let Some(new) = Self::child_path(&state, parent, name) else {
            return Ok(());
        };
        Self::prepare_move(
            &mut state,
            ino,
            Some(old.to_owned()),
            new,
            None,
            false,
            rollback,
        )
    }

    /// The move of `ino` that [`Self::record_dir_move`] prepared was made.
    pub fn forget_prepared(&self, ino: INodeNo) {
        self.state().prepared.remove(&ino);
    }

    /// The move of `ino` that [`Self::record_move`] or
    /// [`Self::record_dir_move`] prepared failed: the lines are taken back,
    /// and what was set aside gets its place again. The lines that do so may
    /// not fit on a full disk; they stay queued then.
    pub fn abandon_move(&self, ino: INodeNo) {
        let mut state = self.state();
        let Some(prepared) = state.prepared.remove(&ino) else {
            return;
        };
        match &prepared.old {
            Some(old) if *old != prepared.new => {
                Self::journal_mv(&mut state, &prepared.new, old);
                if prepared.registered {
                    Self::register_moving(&mut state, ino, old.clone());
                }
            }
            Some(_) => {}
            None => Self::journal_rm(&mut state, Some(prepared.new.clone())),
        }
        if let Some((other, aside)) = prepared.other {
            Self::journal_mv(&mut state, &aside, &prepared.new);
            Self::register_moving(&mut state, other, prepared.new.clone());
        }
    }

    /// Whether `ino` is an overlay entry.
    pub fn is_ignored_node(&self, ino: INodeNo) -> bool {
        self.state().ignored.contains_key(&ino)
    }

    /// An overlay entry got a name again (the second half of a rename);
    /// `leaving` when the name is not ignored, which [`Self::unmark`] settles.
    /// Returns the records set aside on the way (see [`Self::displace`]).
    pub fn move_ignored(
        &self,
        ino: INodeNo,
        parent: INodeNo,
        name: OsString,
        leaving: bool,
    ) -> Vec<(String, String)> {
        let mut state = self.state();
        let Some(node) = state.ignored.get_mut(&ino) else {
            return Vec::new();
        };
        node.attached = true;
        node.name.clone_from(&name);
        let old = std::mem::replace(&mut node.parent, parent);
        let old_path = Self::take_moving(&mut state, ino);
        if let Some(kids) = state.kids.get_mut(&old) {
            kids.remove(&ino);
        }
        state.kids.entry(parent).or_default().insert(ino);
        let Some(path) = Self::child_path(&state, parent, &name) else {
            tracing::warn!("an ignored entry has no known path; it will not survive a restart");
            return Vec::new();
        };
        if let Some(prepared) = state.prepared.remove(&ino) {
            // The lines were written before the move.
            return prepared
                .other
                .map(|(_, aside)| (path, aside))
                .into_iter()
                .collect();
        }
        let displaced = Self::displace(&mut state, ino, &path);
        let entry = state.ignored.get(&ino).map(|node| node.entry.clone());
        // `leaving`: the entry goes to a name that is not ignored, with no
        // overlay entries below it, so its record just leaves the index (a
        // removal, which the reserve is for), and no line writes it at the
        // new path.
        let leaves = leaving && !Self::keeps_kids_locked(&state, ino);
        match (old_path, entry) {
            (Some(old_path), _) if leaves => Self::journal_rm(&mut state, Some(old_path)),
            (None, _) if leaves => {}
            // Its records, and those below it, move.
            (Some(old_path), _) => Self::journal_mv(&mut state, &old_path, &path),
            // It lost them, as an entry gone for good does, and a rollback
            // gives it a name again: recorded anew.
            (None, Some(entry)) => Self::journal_set(&mut state, Some(path), &entry),
            (None, None) => {}
        }
        displaced
    }

    /// Before `ino` takes the path `path`: the entry that lost that path in
    /// the same rename, if any (an exchange swaps two entries, and a failed
    /// rename puts both back), gets a name again in it too, so its records
    /// are set aside, not overwritten, and move on from there when it does.
    /// Only entries halfway through a rename are found, and a path names at
    /// most one. Returns the `(path, aside)` move, which the overlay's pending
    /// entries follow too.
    fn displace(state: &mut State, ino: INodeNo, path: &str) -> Vec<(String, String)> {
        let Some(&other) = state.moving.get(path) else {
            return Vec::new();
        };
        if other == ino {
            return Vec::new();
        }
        let aside = format!("{ASIDE_PREFIX}{}", other.as_u64());
        state.index_lines += 1;
        if let Some(journal) = &mut state.journal
            && let Err(error) = journal.mv(path, &aside)
        {
            tracing::warn!("cannot record the move of {path} in the overlay index: {error}");
        }
        Self::register_moving(state, other, aside.clone());
        vec![(path.to_owned(), aside)]
    }

    fn unmark_locked(state: &mut State, ino: INodeNo) {
        if let Some(node) = state.ignored.remove(&ino)
            && let Some(kids) = state.kids.get_mut(&node.parent)
        {
            kids.remove(&ino);
        }
    }

    /// Makes `ino` alone a normal entry: what is below it is classified on
    /// its own at the next snapshot. A directory with overlay entries below
    /// it keeps its index record, which restores it; so does a file, until the
    /// checkout retires it; any other entry leaves the index.
    pub fn unmark(&self, ino: INodeNo) {
        let mut state = self.state();
        let Some(node) = state.ignored.get(&ino) else {
            return;
        };
        let (parent, name) = (node.parent, node.name.clone());
        let keeps_kids = node.entry.kind == PersistKind::Dir
            && state.kids.get(&ino).is_some_and(|kids| !kids.is_empty());
        if !keeps_kids {
            let path = Self::child_path(&state, parent, &name);
            let record = path
                .as_ref()
                .and_then(|path| state.journal.as_ref()?.get(path).cloned());
            match (path, record) {
                // A file's record stays until the checkout retires it (see
                // `retained`): until then its bytes are nowhere else, and a
                // restart must find it.
                (Some(path), Some(record))
                    if matches!(record.kind, PersistKind::File { .. })
                        && !record.data.is_empty() =>
                {
                    state.retained.insert(record.data.clone(), (path, record));
                }
                (path, Some(_)) => Self::journal_rm(&mut state, path),
                // Nothing to remove when the record left the index already (a
                // rename out of the overlay removed it).
                (_, None) => {}
            }
        }
        state.promoted.push((ino, parent, name));
        Self::unmark_locked(&mut state, ino);
        state.reclassify = true;
    }

    /// Takes the entries that stopped being overlay entries.
    pub fn take_promoted(&self) -> Vec<(INodeNo, INodeNo, OsString)> {
        std::mem::take(&mut self.state().promoted)
    }

    /// Notes that `ino` lost its last name, if it is an overlay entry, so a
    /// snapshot cleans up after it.
    pub fn note_orphan(&self, ino: INodeNo) {
        let mut state = self.state();
        if state.ignored.contains_key(&ino) {
            state.orphans.insert(ino);
        }
    }

    /// Whether an overlay entry lost its last name since the last cleanup.
    pub fn orphans_pending(&self) -> bool {
        !self.state().orphans.is_empty()
    }

    /// Forgets everything about the unlinked inode `ino`, and clears the
    /// orphan flag: called by the cleanup of closed, unlinked inodes.
    pub fn forget(&self, ino: INodeNo) {
        let mut state = self.state();
        state.orphans.remove(&ino);
        Self::take_moving(&mut state, ino);
        Self::unmark_locked(&mut state, ino);
        state.kids.remove(&ino);
        if state.dirs.remove(&ino).is_some() {
            state.chains.clear();
        }
        state.cells.remove(&ino);
    }

    /// Whether a new entry `name` in the directory `dir` is ignored. `false`
    /// on any doubt.
    pub fn classify_new(
        &self,
        dir: INodeNo,
        name: &str,
        is_dir: bool,
        reader: CleanReader<'_>,
    ) -> bool {
        self.verdict(dir, name, is_dir, reader) == Verdict::Ignored
    }

    /// Like [`Self::classify_new`], telling doubt from "not ignored".
    pub fn verdict(
        &self,
        dir: INodeNo,
        name: &str,
        is_dir: bool,
        reader: CleanReader<'_>,
    ) -> Verdict {
        let (base, base_version, known, path) = {
            let state = self.state();
            if state.ignored.contains_key(&dir) {
                return Verdict::Ignored;
            }
            let Some(path) = Self::chain_to_root(&state, dir) else {
                return Verdict::Doubt;
            };
            if let Some(chain) = Self::cached(&state, dir, &path) {
                let dir_path = path.last().map_or("", |(path, _)| path.as_str());
                return Self::trusted(
                    Self::answer(&chain, dir_path, name, is_dir),
                    state.base.known,
                );
            }
            (
                Arc::clone(&state.base.matcher),
                state.base_version,
                state.base.known,
                path,
            )
        };
        let versions = self.versions(&path);
        let dir_path = path.last().map_or("", |(path, _)| path.as_str()).to_owned();
        let dirs: Vec<&str> = dir_path
            .split('/')
            .filter(|part| !part.is_empty())
            .collect();
        let entered = enter(&base, &dirs, &mut |at| {
            let Some((_, slot)) = path.iter().find(|(path, _)| path == at) else {
                return RuleSource::Unknown;
            };
            let file = match slot {
                GitignoreSlot::Unknown => return RuleSource::Unknown,
                GitignoreSlot::Absent => return RuleSource::Absent,
                GitignoreSlot::File(file) => file,
            };
            let cell = self.state().cells.get(file).cloned();
            cell.map_or(RuleSource::Unknown, |cell| cell.read(reader))
        });
        let verdict = match entered {
            Entered::Ignored => Verdict::Ignored,
            Entered::Doubt => Verdict::Doubt,
            Entered::Chain(chain) => {
                if let Some(versions) = versions {
                    self.state().chains.insert(
                        dir,
                        CachedChain {
                            base_version,
                            versions,
                            chain: Arc::clone(&chain),
                        },
                    );
                }
                Self::answer(&chain, &dir_path, name, is_dir)
            }
        };
        // The excludes may have changed while the rules were read: an
        // "ignored" that rests on the old ones is not trusted, so the entry
        // stays visible and is classified again by the next snapshot.
        if verdict == Verdict::Ignored && self.state().base_version != base_version {
            return Verdict::Doubt;
        }
        Self::trusted(verdict, known)
    }

    /// With excludes that could not be parsed, "not ignored" is a doubt; an
    /// "ignored" stands, since the excludes sit under every `.gitignore`.
    fn trusted(verdict: Verdict, known: bool) -> Verdict {
        match verdict {
            Verdict::NotIgnored if !known => Verdict::Doubt,
            other => other,
        }
    }

    fn answer(chain: &Arc<GitIgnoreFile>, dir: &str, name: &str, is_dir: bool) -> Verdict {
        if entry_matches(chain, dir, name, is_dir) {
            Verdict::Ignored
        } else {
            Verdict::NotIgnored
        }
    }

    /// The versions of the rule files on the way to the root, `None` if one
    /// has no cell (its rules are unknown, so nothing is cached).
    fn versions(&self, path: &[(String, GitignoreSlot)]) -> Option<Vec<(INodeNo, u64)>> {
        let state = self.state();
        Self::versions_locked(&state, path)
    }

    fn versions_locked(
        state: &State,
        path: &[(String, GitignoreSlot)],
    ) -> Option<Vec<(INodeNo, u64)>> {
        path.iter()
            .filter_map(|(_, slot)| slot.file())
            .map(|file| Some((file, state.cells.get(&file)?.version())))
            .collect()
    }

    fn cached(
        state: &State,
        dir: INodeNo,
        path: &[(String, GitignoreSlot)],
    ) -> Option<Arc<GitIgnoreFile>> {
        let cached = state.chains.get(&dir)?;
        let versions = Self::versions_locked(state, path)?;
        (cached.base_version == state.base_version && cached.versions == versions)
            .then(|| Arc::clone(&cached.chain))
    }

    /// The directories from the root down to `dir` as `(path, .gitignore
    /// inode)`, or `None` when the chain of parents is broken.
    fn chain_to_root(state: &State, dir: INodeNo) -> Option<Vec<(String, GitignoreSlot)>> {
        let mut upward = Vec::new();
        let mut at = dir;
        while at != INodeNo::ROOT {
            let (parent, name) = state.dirs.get(&at)?.link.as_ref()?;
            upward.push((at, name.to_str()?.to_owned()));
            at = *parent;
        }
        let gitignore = |ino: INodeNo| {
            state
                .dirs
                .get(&ino)
                .map_or_else(GitignoreSlot::default, |info| info.gitignore)
        };
        let mut chain = vec![(String::new(), gitignore(INodeNo::ROOT))];
        let mut path = String::new();
        for (ino, name) in upward.into_iter().rev() {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(&name);
            chain.push((path.clone(), gitignore(ino)));
        }
        Some(chain)
    }

    /// Re-evaluates the overlay entries against the rules as they are now,
    /// top-down: an entry that no longer matches becomes a normal entry and
    /// what is below it is evaluated on its own (as stock jj does for every
    /// path). An entry whose rules are in doubt stays hidden and the
    /// re-evaluation stays pending: its bytes are on disk either way, and
    /// nothing is promoted on a guess. Returns whether any entry changed class.
    pub fn reclassify(
        &self,
        reader: CleanReader<'_>,
        tracked: &dyn Fn(&str) -> Option<bool>,
    ) -> bool {
        let mut work: Vec<INodeNo> = {
            let mut state = self.state();
            state.reclassify = false;
            state
                .ignored
                .iter()
                .filter(|(_, node)| node.attached && !state.ignored.contains_key(&node.parent))
                .map(|(ino, _)| *ino)
                .collect()
        };
        let mut changed = false;
        let mut doubt = false;
        let mut kept_records: Vec<(INodeNo, INodeNo, OsString)> = Vec::new();
        let mut emptied: Vec<INodeNo> = Vec::new();
        while let Some(ino) = work.pop() {
            let node = {
                let state = self.state();
                state
                    .ignored
                    .get(&ino)
                    .filter(|node| node.attached)
                    .map(|node| {
                        (
                            node.parent,
                            node.name.to_str().map(str::to_owned),
                            node.entry.kind == PersistKind::Dir,
                        )
                    })
            };
            let Some((parent, name, is_dir)) = node else {
                continue;
            };
            let Some(name) = name else {
                doubt = true;
                continue;
            };
            // A file or symlink at a path the base tree tracks is tracked,
            // whatever the rules say. A directory is never asked: stock jj
            // tests a directory against the rules whatever the tree holds
            // there, and the tracked files below it are tree entries of their
            // own, never overlay entries, so only the rules decide.
            let path = Self::child_path(&self.state(), parent, &OsString::from(&name));
            let tracked_now = match (&path, is_dir) {
                (Some(path), false) => tracked(path),
                _ => Some(false),
            };
            let verdict = match tracked_now {
                Some(true) => Verdict::NotIgnored,
                None => Verdict::Doubt,
                Some(false) => self.verdict(parent, &name, is_dir, reader),
            };
            match verdict {
                Verdict::Ignored => {}
                Verdict::Doubt => doubt = true,
                Verdict::NotIgnored => {
                    let kids: Vec<INodeNo> = self
                        .state()
                        .kids
                        .get(&ino)
                        .into_iter()
                        .flatten()
                        .copied()
                        .collect();
                    if !kids.is_empty() && is_dir {
                        kept_records.push((ino, parent, OsString::from(&name)));
                    }
                    emptied.push(parent);
                    self.unmark(ino);
                    work.extend(kids);
                    changed = true;
                }
            }
        }
        // A directory kept its record for the ignored entries below it; once
        // none is left, the record must go, or a restart brings it back as an
        // ignored directory.
        let mut state = self.state();
        for (ino, parent, name) in kept_records {
            if state.kids.get(&ino).is_none_or(|kids| kids.is_empty()) {
                let path = Self::child_path(&state, parent, &name);
                Self::journal_rm(&mut state, path);
            }
        }
        // So does a directory that was made visible earlier (renamed to a name
        // no rule ignores) and kept its record for the files that are now
        // visible too.
        for dir in emptied {
            let empty = state.kids.get(&dir).is_none_or(|kids| kids.is_empty());
            if empty
                && !state.ignored.contains_key(&dir)
                && dir != INodeNo::ROOT
                && let Some(path) = Self::chain_to_root(&state, dir)
                    .and_then(|chain| chain.last().map(|(path, _)| path.clone()))
            {
                Self::journal_rm(&mut state, Some(path));
            }
        }
        if doubt {
            state.reclassify = true;
        }
        changed
    }
}

/// A [`CleanReader`] over jj-daemon, for the context's workspace. It blocks
/// on the runtime like a hydration does, which the store lock allows.
pub fn clean_reader<'a>(
    context: &'a FsContext<'_>,
) -> impl Fn(&FileId, &str) -> Option<Vec<u8>> + 'a {
    move |file_id, origin_path| {
        let cas = context.extensions.get::<Arc<dyn CasClient>>()?;
        let workspace = context.extensions.get::<WorkspaceRef>()?;
        context
            .block_on(cas.read_file(workspace, origin_path, file_id, 0, None))
            .ok()
    }
}

impl Drop for Classifier {
    fn drop(&mut self) {
        // A failed write is made good before the process goes.
        let mut state = self.state();
        if let Some(journal) = &mut state.journal
            && let Err(error) = journal.repair()
        {
            tracing::error!("cannot rewrite the overlay index: {error}");
        }
        // Bytes whose records stay on disk stay too: a record never comes
        // back without its bytes.
        Self::settle_discards(&mut state);
    }
}

/// Whether a tree entry of kind `base_kind` at a path makes a new entry
/// there tracked. Stock jj tracks files only (its file states hold files and
/// symlinks, never directories), so a new file or symlink is tracked only
/// where the tree has a file or symlink. For a new directory any entry counts:
/// stock jj tests a directory against the rules whatever is tracked, and the
/// entries below it are classified on their own either way.
pub fn tracks_new(base_kind: Option<core_vfs_reimpl::types::FileType>, is_dir: bool) -> bool {
    match base_kind {
        None => false,
        Some(_) if is_dir => true,
        Some(kind) => kind != core_vfs_reimpl::types::FileType::Directory,
    }
}

/// Whether the working-copy commit's tree tracks a new entry at `path`, as
/// stock jj decides it: by path, not by which directory node holds the name
/// (see [`tracks_new`] for the kinds). `None` when a tree on the way cannot
/// be read.
pub fn base_tracks(
    context: &FsContext<'_>,
    overlay: &crate::overlay::Overlay,
    path: &str,
    is_dir: bool,
) -> Option<bool> {
    tree_tracks(context, overlay, &overlay.root_tree_id(), "", path, is_dir)
}

/// Like [`base_tracks`], for `path` relative to the tree `root`, which sits at
/// `root_path` in the mount.
pub fn tree_tracks(
    context: &FsContext<'_>,
    overlay: &crate::overlay::Overlay,
    root: &crate::cas::TreeId,
    root_path: &str,
    path: &str,
    is_dir: bool,
) -> Option<bool> {
    let mut tree = root.clone();
    let mut at = root_path.to_owned();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let listing = overlay.tree_listing(context, &at, &tree)?;
        let entry = listing.get(part);
        let Some(entry) = entry else {
            return Some(false);
        };
        if parts.peek().is_none() {
            return Some(is_dir || entry.is_none());
        }
        let Some(sub) = entry else {
            return Some(false);
        };
        tree = sub.clone();
        if !at.is_empty() {
            at.push('/');
        }
        at.push_str(part);
    }
    Some(false)
}
