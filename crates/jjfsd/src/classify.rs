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
//! * A rule file that was lent to the kernel before it got its name can change
//!   through a mapping, of which nobody hears ([`RuleBytes::Lent`]). So its
//!   bytes are compared at each use of a cached matcher and before each
//!   snapshot ([`Classifier::reclassify_pending`]). Its times would not do: a
//!   store to a page that is dirty already changes none.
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
//!   the checkout that applied it (see `reported`).
//! * A held overlay file (the kernel writes to its data file directly, FUSE
//!   passthrough; see [`Classifier::hold`]) never stops being an overlay entry
//!   while held: [`Classifier::unmark`] defers, the re-evaluation stays
//!   pending, and the last release ([`Classifier::release_hold`]) tells the
//!   caller to announce it so the next snapshot promotes it with its final
//!   bytes.
//! * An entry that is gone for good leaves the index at once. One that a rename
//!   moves is registered at its records' path for that rename only (at most one
//!   per path); a rename onto the path of the other entry it moves (an
//!   exchange) sets that one's records aside ([`ASIDE_PREFIX`]) first; a start
//!   after a crash in between gives them a path again
//!   (`overlay_index::recover_set_aside`).
//! * Hard links: an overlay file or symlink can get further ignored names
//!   (`link`), each with a record of its own, naming one bytes file; the bytes
//!   go only once no name, no handle and no record is left. Never promoted
//!   whole: a name a rule change makes visible is split off by the next
//!   snapshot ([`Classifier::take_splits`]), with a copy of the bytes (a handle
//!   opened on the file before keeps writing to the other names), and a name
//!   that gives way to a tree entry leaves alone ([`Classifier::take_name`]). A
//!   rename never moves a linked name, alone or inside a directory, to where it
//!   would not stay ignored (`EXDEV`, see `jj_directory`).
//! * Lock order: store lock, then `discarding`
//!   ([`Classifier::hold_deletions`]), then this mutex, then a cell's. Index
//!   lines are written under this mutex; rule bytes are read outside it.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use core_vfs::core_vfs::error::VfsError;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::INodeNo;
use jj_lib::gitignore::GitIgnoreError;
use jj_lib::gitignore::GitIgnoreFile;

use crate::cas::FileId;
use crate::ignore::Entered;
use crate::ignore::RuleSource;
use crate::ignore::base_matcher;
use crate::ignore::enter;
use crate::ignore::entry_matches;
use crate::kept_records::KeptRecords;
use crate::overlay_index::Change;
use crate::overlay_index::Journal;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;
use crate::overlay_index::Unsynced;
use crate::overlay_index::aside_path;
use crate::reported::Place;
use crate::reported::Reports;
use crate::reported::What;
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
    /// The same, but a program may have it mapped from when it was lent to the
    /// kernel, and change it without a word.
    Lent(PathBuf),
    /// The node no longer has content (retired, discarded): unknown.
    Gone,
}

#[derive(Debug)]
struct CellState {
    bytes: RuleBytes,
    /// The bytes of a clean file, fetched by the first classification, or
    /// those that a lent one had when it was last looked at.
    fetched: Option<Arc<Vec<u8>>>,
    /// A lent file may have changed since a snapshot last asked.
    changed_unseen: bool,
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
            changed_unseen: false,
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
        // Nobody can compare what it had with what comes now.
        state.changed_unseen |= matches!(state.bytes, RuleBytes::Lent(_));
        state.bytes = bytes;
        state.fetched = None;
        state.version += 1;
    }

    /// The node's bytes changed in place (a write).
    pub fn touch(&self) {
        let mut state = self.state();
        state.version += 1;
        if matches!(state.bytes, RuleBytes::Lent(_)) {
            state.fetched = None;
        }
    }

    /// Reads the bytes of a lent file again, and counts it as a change if they
    /// are others than before. Does nothing for any other file.
    fn look(&self) {
        let (path, version) = {
            let state = self.state();
            let RuleBytes::Lent(path) = &state.bytes else {
                return;
            };
            (path.clone(), state.version)
        };
        let bytes = read_rules(&path).map(Arc::new);
        let mut state = self.state();
        if state.version != version || state.fetched == bytes {
            // Changed by jjfsd meanwhile, which says so itself.
            return;
        }
        state.changed_unseen |= state.fetched.is_some();
        state.fetched = bytes;
        state.version += 1;
    }

    /// Whether a lent file has changed since the last call.
    fn take_changed_unseen(&self) -> bool {
        if !self.may_change_unseen() {
            return false;
        }
        self.look();
        std::mem::take(&mut self.state().changed_unseen)
    }

    fn version(&self) -> u64 {
        self.state().version
    }

    /// Whether [`Self::take_changed_unseen`] can say yes.
    fn may_change_unseen(&self) -> bool {
        let state = self.state();
        state.changed_unseen || matches!(state.bytes, RuleBytes::Lent(_))
    }

    fn is_gone(&self) -> bool {
        matches!(self.state().bytes, RuleBytes::Gone)
    }

    fn read(&self, reader: CleanReader<'_>) -> RuleSource {
        self.look();
        let (bytes, version) = {
            let state = self.state();
            if let Some(fetched) = &state.fetched {
                return RuleSource::Bytes(fetched.as_ref().clone());
            }
            (state.bytes.clone(), state.version)
        };
        match bytes {
            RuleBytes::Gone => RuleSource::Unknown,
            // A lent one is here only if it could not be read, or changed
            // just now.
            RuleBytes::Staging(path) | RuleBytes::Lent(path) => {
                read_rules(&path).map_or(RuleSource::Unknown, RuleSource::Bytes)
            }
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

/// `None` if they cannot be read.
fn read_rules(path: &Path) -> Option<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Some(bytes),
        // Created and never written.
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(Vec::new()),
        Err(_) => None,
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
    /// Every name of the entry, as `(parent, name)`: one, or more for a file
    /// or symlink with hard links, each with a record of its own in the
    /// index. Empty once the entry lost its last name (unlinked, or between
    /// the halves of a rename): it has no path, so nothing may write a record
    /// for it.
    names: Vec<(INodeNo, OsString)>,
    entry: Persist,
}

impl IgnoredNode {
    fn new(parent: INodeNo, name: OsString, entry: Persist) -> Self {
        Self {
            names: vec![(parent, name)],
            entry,
        }
    }

    fn attached(&self) -> bool {
        !self.names.is_empty()
    }

    fn has_name_in(&self, dir: INodeNo) -> bool {
        self.names.iter().any(|(parent, _)| *parent == dir)
    }

    /// The name of the entry in `dir`, if it has one there.
    fn name_in(&self, dir: INodeNo) -> Option<&OsString> {
        self.names
            .iter()
            .find(|(parent, _)| *parent == dir)
            .map(|(_, name)| name)
    }
}

/// What [`Classifier::displaced_by`] asks about: the name `from_name` in
/// `from_dir`, at the path `from`, for an entry that is a directory or not.
#[derive(Debug)]
pub struct Displaced {
    pub from_dir: INodeNo,
    pub from_name: OsString,
    pub from: String,
    pub is_dir: bool,
}

/// A linked name below a directory that may move: its path relative to the
/// directory, and the `.gitignore` slot of each directory from the moved one
/// down to the one holding the name, as `(relative path, slot)`.
#[derive(Clone)]
pub struct LinkedBelow {
    pub rel: String,
    pub rules: Vec<(String, GitignoreSlot)>,
}

/// A name of a linked overlay file that no longer is ignored where it is: it
/// leaves the shared inode as a file of its own (see
/// [`Classifier::take_splits`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Split {
    pub ino: INodeNo,
    pub parent: INodeNo,
    pub name: OsString,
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

/// The names that jj records at no depth, for a file, a directory or a symlink:
/// jj-daemon refuses a snapshot with one of them in a path.
const RESERVED_NAMES: [&str; 2] = [".git", ".jj"];

/// A directory on the way to a file, by which a directory that is back at its
/// name is told from another.
#[derive(Clone, Copy)]
pub struct DirOnTheWay<'a> {
    pub dir: INodeNo,
    /// Its path.
    pub path: &'a str,
    /// The directory in it that a rename brings there.
    pub moving: Option<INodeNo>,
}

impl<'a> DirOnTheWay<'a> {
    /// The directory `dir` of the file at `path`.
    pub fn of(dir: INodeNo, path: &'a str) -> Self {
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        Self {
            dir,
            path: parent,
            moving: None,
        }
    }
}

/// A path at which a changed file or symlink arrives by a rename.
pub(crate) struct Arrival {
    pub(crate) path: String,
    /// Its new directory and name, if it moves itself. In a directory that
    /// moves, the rules of the new place cannot be asked yet.
    pub(crate) place: Option<(INodeNo, OsString)>,
    /// The directory that the move goes into, and its path.
    pub(crate) into: (INodeNo, String),
    /// The directory that moves, if the file is in one.
    pub(crate) moving: Option<INodeNo>,
    /// The index says that jj tracks the change where it is now.
    pub(crate) is_marked: bool,
}

struct State {
    /// See [`Classifier::ignore_reserved_names`].
    ignores_reserved: bool,
    base: BaseRules,
    base_version: u64,
    dirs: HashMap<INodeNo, DirInfo>,
    cells: HashMap<INodeNo, Arc<RuleCell>>,
    ignored: HashMap<INodeNo, IgnoredNode>,
    /// Parent to its overlay children, so a subtree is found without a scan.
    kids: HashMap<INodeNo, HashSet<INodeNo>>,
    chains: HashMap<INodeNo, CachedChain>,
    reclassify: bool,
    /// How many times something asked for a re-evaluation that may change what
    /// an ignored entry is. See [`Classifier::examination_due`].
    asked: u64,
    /// `asked` when the last re-evaluation began that decided every entry.
    decided: u64,
    /// `decided`, once what it made a change counts as a mutation.
    examined: u64,
    /// What the snapshots since the last checkout reported: tracked as stock
    /// jj's working-copy commit tracks it, so a dirty entry there never moves
    /// into the overlay. The index marks the records that a restart must know
    /// of (see [`Classifier::keep_tracked`]).
    reported: Reports,
    /// What the snapshot reports that is running, or that failed last. It is
    /// tracked as well, so no walk during the upload moves an entry into the
    /// overlay. But it neither frees a name that jj still has nor hides that
    /// one is free: jj may never get that snapshot.
    underway: Reports,
    /// Bytes files of overlay files gone for good, waiting for the index on
    /// disk to drop their records (lines queued after a failed append).
    discards: Vec<PathBuf>,
    /// The same, but the file system has refused to delete them: see
    /// [`Classifier::delete_again`].
    undeleted: Vec<PathBuf>,
    /// Bytes files that a claim keeps, by name (see [`ClaimedBytes`]).
    claimed: HashMap<String, usize>,
    #[cfg(feature = "test-hooks")]
    before_delete: Option<Box<dyn FnOnce() + Send>>,
    /// How many live inodes use each bytes file (see
    /// [`Classifier::add_bytes_user`]).
    bytes_users: HashMap<PathBuf, usize>,
    /// Bytes files a set-aside into `lost-` failed to move: kept in place.
    keep: HashSet<PathBuf>,
    /// Records that stay in the index for a file that stopped being an
    /// overlay entry, by the name of its bytes file, with the path and the
    /// record: the file is only reported by a snapshot, or shows as a change
    /// to a tracked file, and nothing has made its bytes safe elsewhere. The
    /// record goes when the checkout retires the file (`discard_bytes`); a
    /// restart before that finds the file where it was.
    retained: KeptRecords<(String, Persist)>,
    /// The same for a symlink, which has no bytes file to name it: by the
    /// path of its record, with the generation the snapshot that promoted it
    /// took (`None` until that snapshot names it, see
    /// [`Classifier::note_promoted_link`]). The record goes when the checkout
    /// that covers the promotion is applied (`checkout_applied`: the tree has
    /// the link then, or has not and the checkout removed it), or when the
    /// user removes the link, or when another record is written at its path.
    /// A rename of a directory above it moves the key with the index record
    /// (`dir_moved`). The inode is kept with the record: a rename of the link
    /// itself leaves the key where it was (the link is no longer an overlay
    /// entry, so nothing learns its new name), and the removal of the link
    /// under its new name finds the record by the inode.
    ///
    /// A link a checkout unmarks (the new tree tracks its path as a link
    /// too) keeps a record with no generation: that checkout cannot release
    /// it, so it waits for the next snapshot and the checkout after it.
    /// Nothing shows in the meantime.
    retained_links: KeptRecords<(Persist, Option<u64>)>,
    /// An overlay entry lost its last name since the last cleanup.
    orphans: HashSet<INodeNo>,
    /// Entries halfway through a rename, by the path their records are at:
    /// a rename's first half registers the entry it moves, if it has records,
    /// and its second half (or its rollback) takes it out again, so between
    /// operations this is empty. One path names at most one entry.
    moving: HashMap<String, INodeNo>,
    /// The same, by inode.
    moving_paths: HashMap<INodeNo, String>,
    /// The name each of them was taken out of, last.
    moving_from: HashMap<INodeNo, (INodeNo, OsString)>,
    /// For an entry about to take another's path: the path its records are
    /// at, when the rules of now ignore the other one there too (see
    /// [`Classifier::displaced_by`]). Judged before every move that can
    /// displace, and forgotten once it is made or refused.
    partner_ignored: HashMap<INodeNo, String>,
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
    /// Names of linked overlay files that are no longer ignored, for the
    /// snapshot to split off (see [`Classifier::take_splits`]).
    splits: Vec<Split>,
    /// `(inode, directory)` parent links the store still has for names the
    /// classifier dropped behind its back; the next snapshot removes them.
    detached: Vec<(INodeNo, INodeNo)>,
    /// Overlay files the kernel may write to directly (FUSE passthrough), from
    /// the open that was offered their data file until the inode's last
    /// release. Such a file stays an overlay entry: see [`Classifier::hold`].
    held: HashSet<INodeNo>,
    /// Held files that a class change was due for and that waited: the last
    /// release announces them so the next snapshot makes them normal entries.
    deferred: HashSet<INodeNo>,
    /// The subset of `deferred` whose own promotion waits (filled by
    /// [`Classifier::unmark`], not by a waiting split): only for these does
    /// the snapshot hold back a base entry's deletion, as the entry becomes
    /// a normal one, replacing it, once the handle closes.
    promotion_deferred: HashSet<INodeNo>,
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
    /// See [`Classifier::hold_deletions`].
    discarding: Mutex<()>,
}

impl Default for Classifier {
    fn default() -> Self {
        Self::new()
    }
}

/// Reads a clean `.gitignore` from jj-daemon; `None` when it cannot be read.
pub type CleanReader<'a> = &'a dyn Fn(&FileId, &str) -> Option<Vec<u8>>;

/// A rename that is about to be made: every check is done.
pub(crate) struct RenamedEntry {
    pub(crate) ino: INodeNo,
    pub(crate) is_dir: bool,
    /// The directory and the name there.
    pub(crate) from: (INodeNo, OsString),
    pub(crate) to: (INodeNo, OsString),
    /// It is an overlay entry, and is ignored at its new name, too.
    pub(crate) stays: bool,
    /// What has the new name until then.
    pub(crate) replaced: Option<INodeNo>,
}

/// What left the overlay because the tree has something else in its place. The
/// index still has its records, so that it can be kept elsewhere first.
#[derive(Default)]
#[must_use = "the records have to go"]
pub struct Taken {
    /// Each entry once, with one path.
    pub entries: Vec<(String, Persist)>,
    /// The records at these paths and below are to go.
    pub gone: Vec<String>,
    /// The names that files with others have lost: their bytes file and the
    /// path.
    pub left: Vec<(String, String)>,
    /// The tree has a directory at `gone`, whatever was there.
    pub by_directory: bool,
}

/// While this lives, nothing deletes the bytes file: an operation has taken the
/// record of a name of it away, and may give it back. If a deletion was asked
/// for meanwhile and no record names the file by the end, it happens then.
pub(crate) struct ClaimedBytes {
    classifier: Arc<Classifier>,
    data: String,
}

impl ClaimedBytes {
    pub(crate) fn new(classifier: Arc<Classifier>, data: &str) -> Self {
        let claimed = data.to_owned();
        *classifier.state().claimed.entry(claimed).or_insert(0) += 1;
        Self {
            classifier,
            data: data.to_owned(),
        }
    }
}

impl Drop for ClaimedBytes {
    fn drop(&mut self) {
        let mut state = self.classifier.state();
        if let Some(claims) = state.claimed.get_mut(&self.data) {
            *claims -= 1;
            if *claims == 0 {
                state.claimed.remove(&self.data);
            }
        }
        Classifier::settle_discards(&mut state);
    }
}

impl Classifier {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                ignores_reserved: false,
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
                asked: 0,
                decided: 0,
                examined: 0,
                reported: Reports::default(),
                underway: Reports::default(),
                discards: Vec::new(),
                undeleted: Vec::new(),
                claimed: HashMap::new(),
                #[cfg(feature = "test-hooks")]
                before_delete: None,
                bytes_users: HashMap::new(),
                keep: HashSet::new(),
                retained: KeptRecords::default(),
                retained_links: KeptRecords::default(),
                orphans: HashSet::new(),
                moving: HashMap::new(),
                moving_paths: HashMap::new(),
                moving_from: HashMap::new(),
                partner_ignored: HashMap::new(),
                prepared: HashMap::new(),
                index_lines: 0,
                compact_slack: 64,
                index_path: None,
                promoted: Vec::new(),
                splits: Vec::new(),
                detached: Vec::new(),
                held: HashSet::new(),
                deferred: HashSet::new(),
                promotion_deferred: HashSet::new(),
                journal: None,
                #[cfg(feature = "test-hooks")]
                fail_compaction_reopen: false,
                #[cfg(feature = "test-hooks")]
                full_disk: false,
            }),
            discarding: Mutex::new(()),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// From now on everything at or below a [reserved name](RESERVED_NAMES) is
    /// ignored, whatever the rules and the tree say. Without this a snapshot
    /// reports it, and jj-daemon refuses that snapshot.
    pub fn ignore_reserved_names(&self) {
        self.state().ignores_reserved = true;
    }

    /// Whether `path` is ignored because of [`Self::ignore_reserved_names`].
    pub fn is_reserved(&self, path: &str) -> bool {
        path.split('/').any(|name| RESERVED_NAMES.contains(&name)) && self.state().ignores_reserved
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
        Self::ask(&mut state);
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
        Self::ask(&mut self.state());
    }

    /// The next snapshot re-evaluates again: this one could not look at every
    /// entry. Unlike [`Self::mark_rules_changed`] this is no new reason to
    /// look.
    pub fn mark_unfinished(&self) {
        self.state().reclassify = true;
    }

    fn ask(state: &mut State) {
        state.reclassify = true;
        // Rules only matter for the entries there are (the index has them all):
        // one that comes later is classified by the rules of then.
        let any = state
            .journal
            .as_ref()
            .is_some_and(|journal| !journal.is_empty());
        if any {
            state.asked += 1;
        }
    }

    /// Every record of the index, for whoever judges them without the nodes.
    pub fn records(&self) -> BTreeMap<String, Persist> {
        let state = self.state();
        let journal = state.journal.as_ref();
        journal.map_or_else(BTreeMap::new, |journal| journal.entries().clone())
    }

    /// The rules that apply before every `.gitignore`, whether they could be
    /// parsed, and a number that changes with them.
    pub fn base_rules(&self) -> (Arc<GitIgnoreFile>, bool, u64) {
        let state = self.state();
        (
            Arc::clone(&state.base.matcher),
            state.base.known,
            state.base_version,
        )
    }

    /// Whether an ignored entry may be a change that nobody knows of: a
    /// checkout (or a restart, or new excludes) may have made it one, and no
    /// snapshot since has decided that for every entry.
    /// It stays `true` after one that could not read the rules, or not split
    /// a hard link, and while one still runs.
    ///
    /// Unlike [`Self::reclassify_pending`] it does not count a file no longer
    /// ignored that the kernel writes to directly: that one becomes a reason
    /// to look when its last handle closes ([`Self::release_hold`]).
    pub fn examination_due(&self) -> bool {
        let state = self.state();
        state.asked != state.examined
    }

    /// A value that changes with each new reason for [`Self::examination_due`].
    pub fn examinations_asked(&self) -> u64 {
        self.state().asked
    }

    /// Called under the store lock once every entry that the last
    /// re-evaluation made a change has its mutation: the overlay's counter
    /// tells of those from here on.
    pub fn note_examined(&self) {
        let mut state = self.state();
        state.examined = state.decided;
    }

    /// For whoever judged the records without a snapshot, and found that none
    /// is a change, when [`Self::examinations_asked`] was `asked`. Returns
    /// whether that still holds. If so, no examination is due any more.
    pub fn note_judged(&self, asked: u64) -> bool {
        let mut state = self.state();
        let holds = state.asked == asked;
        if holds {
            state.examined = asked;
        }
        holds
    }

    /// Whether a snapshot must re-evaluate the overlay entries first. Looks
    /// for that whether a program has changed rules through a mapping.
    pub fn reclassify_pending(&self) -> bool {
        let cells: Vec<_> = {
            let state = self.state();
            let cells = state.cells.values();
            let unseen = cells.filter(|cell| cell.may_change_unseen());
            unseen.cloned().collect()
        };
        for cell in cells {
            if cell.take_changed_unseen() {
                self.mark_rules_changed();
            }
        }
        self.state().reclassify
    }

    /// Has the matchers dropped that rest on rules which a program has changed
    /// through a mapping, for the directory `dir`.
    fn look_at_rules_above(&self, dir: INodeNo) {
        let cells: Vec<_> = {
            let state = self.state();
            if state.ignored.contains_key(&dir) {
                // What is in it is ignored whatever they say.
                return;
            }
            let above = std::iter::successors(Some(dir), |at| {
                let (parent, _) = state.dirs.get(at)?.link.as_ref()?;
                (*at != INodeNo::ROOT).then_some(*parent)
            });
            let files = above.filter_map(|at| state.dirs.get(&at)?.gitignore.file());
            let cells = files.filter_map(|file| state.cells.get(&file));
            let unseen = cells.filter(|cell| cell.may_change_unseen());
            unseen.cloned().collect()
        };
        for cell in cells {
            cell.look();
        }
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
        let _alone = self.hold_deletions();
        let mut state = self.state();
        // Another inode still uses the same bytes file (a name restored after
        // a restart got an inode of its own while the old one, unlinked, is
        // held open): the last one to be retired deletes it.
        match state.bytes_users.get_mut(&path) {
            Some(users) if *users > 1 => {
                *users -= 1;
                return;
            }
            Some(_) => {
                state.bytes_users.remove(&path);
            }
            None => {}
        }
        // The file is retired: its record, kept until now, goes first.
        if let Some(name) = path.file_name().and_then(|name| name.to_str()) {
            Self::release_retained(&mut state, name, None);
        }
        state.discards.push(path);
        let discards = Self::take_discards(&mut state);
        #[cfg(feature = "test-hooks")]
        let then = state.before_delete.take();
        // Every change of a name needs the state, and a disk can take longer
        // to delete a file than all the rest of such a change.
        drop(state);
        #[cfg(feature = "test-hooks")]
        if let Some(then) = then {
            then();
        }
        let refused = Self::delete(discards);
        if !refused.is_empty() {
            self.state().undeleted.extend(refused);
        }
    }

    /// Whether bytes files are left that the file system refused to delete.
    pub(crate) fn has_undeleted(&self) -> bool {
        !self.state().undeleted.is_empty()
    }

    /// Tries once more to delete the bytes files that the file system refused
    /// to delete. Not with every other file that goes: there can be many.
    pub(crate) fn delete_again(&self) {
        let _alone = self.hold_deletions();
        let discards = {
            let mut state = self.state();
            let undeleted = std::mem::take(&mut state.undeleted);
            state.discards.extend(undeleted);
            Self::take_discards(&mut state)
        };
        let refused = Self::delete(discards);
        self.state().undeleted.extend(refused);
    }

    /// Notes that one more inode uses the bytes file `path`, so that
    /// [`Self::discard_bytes`] deletes it only when the last of them is
    /// retired.
    pub fn add_bytes_user(&self, path: PathBuf) {
        *self.state().bytes_users.entry(path).or_insert(0) += 1;
    }

    /// Ends the retention of the record of the bytes file `data`: the record
    /// leaves the index, unless it is at `keep` (the entry is recorded there
    /// again) or names other bytes by now.
    fn release_retained(state: &mut State, data: &str, keep: Option<&str>) {
        let Some((_, (stored, _))) = state.retained.remove(data) else {
            return;
        };
        let path = Self::retained_path(state, data, &stored);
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

    /// Where the index holds the record of the retained bytes file `data`:
    /// `stored`, or where a rename of a directory above it moved the record
    /// to (`retained` keeps the path it had when the file was retained).
    fn retained_path(state: &State, data: &str, stored: &str) -> String {
        let Some(journal) = state.journal.as_ref() else {
            return stored.to_owned();
        };
        if journal.get(stored).is_some_and(|entry| entry.data == data) {
            return stored.to_owned();
        }
        // The record the file has is the one that names its bytes, when no
        // other record does.
        if journal.bytes_file_refs(data) == 1
            && let Some(path) = journal.path_of_bytes_file(data)
        {
            return path.to_owned();
        }
        stored.to_owned()
    }

    /// The record `entry` at `path`, which the index holds, stays in it while
    /// the file shows as a change to a tracked file (see `retained`).
    pub fn retain_record(&self, path: &str, entry: &Persist, ino: INodeNo) {
        if matches!(entry.kind, PersistKind::File { .. }) && !entry.data.is_empty() {
            self.state()
                .retained
                .insert(&entry.data, ino, (path.to_owned(), entry.clone()));
        }
    }

    /// Writes the record of a change to the tracked file at `path`, whose bytes
    /// are in the file that `entry` names. To be called before the change is
    /// answered: from then on a restart finds it. On an error the index has no
    /// such record. It is kept as [`Self::retain_record`] says. `tracked`: a
    /// restart has to know that jj tracks the path (see
    /// [`Self::keep_tracked`]).
    pub(crate) fn record_change_as(
        &self,
        path: &str,
        entry: &Persist,
        ino: INodeNo,
        tracked: bool,
    ) -> io::Result<()> {
        let mut state = self.state();
        Self::journal_change(&mut state, path, entry, tracked)?;
        let kept = (path.to_owned(), entry.clone());
        state.retained.insert(&entry.data, ino, kept);
        Self::settle_discards(&mut state);
        Ok(())
    }

    /// The same for a symlink at `path` that is no overlay entry: `entry` has
    /// its target. The record goes as that of a promoted one does (see
    /// `retained_links`).
    pub(crate) fn record_changed_link_as(
        &self,
        path: &str,
        entry: &Persist,
        ino: INodeNo,
        tracked: bool,
    ) -> io::Result<()> {
        let mut state = self.state();
        Self::journal_change(&mut state, path, entry, tracked)?;
        state
            .retained_links
            .insert(path, ino, (entry.clone(), None));
        Self::settle_discards(&mut state);
        Ok(())
    }

    /// Writes `perm` into the record of the changed tracked file whose bytes
    /// are in the file `data`, before the mode changes. On an error the record
    /// is as before.
    pub fn record_change_perm(&self, data: &str, perm: u16) -> io::Result<()> {
        let mut state = self.state();
        let Some((ino, (stored, entry))) = state.retained.get(data) else {
            return Err(io::Error::other("a changed file has no record"));
        };
        let entry = Persist {
            kind: PersistKind::File {
                executable: perm & 0o111 != 0,
            },
            perm: Some(perm),
            ..entry.clone()
        };
        let path = Self::retained_path(&state, data, stored);
        let tracked = Self::is_marked(&state, &path);
        Self::journal_change(&mut state, &path, &entry, tracked)?;
        state.retained.insert(data, ino, (path, entry));
        Ok(())
    }

    fn journal_change(
        state: &mut State,
        path: &str,
        entry: &Persist,
        tracked: bool,
    ) -> io::Result<()> {
        let journal = state.journal.as_mut();
        let journal = journal.ok_or_else(|| io::Error::other("there is no index"))?;
        journal.set_ahead_as(path, entry, tracked)?;
        state.index_lines += 1;
        Ok(())
    }

    /// Whether some record of the index still names the bytes file `path`: a
    /// further name of the file that waits to be linked again after a
    /// restart. Its bytes are that name's, whoever else lets go of them.
    pub fn names_bytes_file(&self, path: &Path) -> bool {
        let mut state = self.state();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        // The file is retired: its own record, kept until now, goes first.
        Self::release_retained(&mut state, name, None);
        state.claimed.contains_key(name)
            || state
                .journal
                .as_ref()
                .is_some_and(|journal| journal.names_bytes_file(name))
    }

    /// The set-aside of the bytes file `path` into `lost-` failed: it stays
    /// where it is, and nothing deletes it.
    pub fn keep_bytes(&self, path: PathBuf) {
        self.state().keep.insert(path);
    }

    /// Deletes the waiting bytes files, if the index on disk is up to date.
    fn settle_discards(state: &mut State) {
        let refused = Self::delete(Self::take_discards(state));
        state.undeleted.extend(refused);
    }

    /// Takes out the waiting bytes files to delete now: none while the index
    /// on disk is not up to date, and none that is claimed.
    fn take_discards(state: &mut State) -> Vec<PathBuf> {
        if state.discards.is_empty() || state.journal.as_ref().is_some_and(Journal::has_unwritten) {
            return Vec::new();
        }
        let is_claimed = |path: &PathBuf| {
            let name = path.file_name().and_then(|name| name.to_str());
            name.is_some_and(|name| state.claimed.contains_key(name))
        };
        let discards = std::mem::take(&mut state.discards);
        let (claimed, mut discards): (Vec<_>, Vec<_>) = discards.into_iter().partition(is_claimed);
        state.discards = claimed;
        discards.retain(|path| {
            // A record still names it (a further name of the file restored
            // after a restart, not linked yet): its bytes are that name's.
            let named = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    state
                        .journal
                        .as_ref()
                        .is_some_and(|journal| journal.names_bytes_file(name))
                });
            if named {
                tracing::debug!("keeping {}: a record still names it", path.display());
                return false;
            }
            if state.keep.contains(path) {
                tracing::warn!(
                    "keeping {}: it could not be set aside into lost-",
                    path.display()
                );
                return false;
            }
            true
        });
        discards
    }

    /// Returns those that are still there.
    fn delete(mut discards: Vec<PathBuf>) -> Vec<PathBuf> {
        discards.retain(|path| match fs::remove_file(path) {
            Ok(()) => false,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                tracing::warn!(
                    "cannot delete {}, which nothing uses any more, so it stays for now: {error}",
                    path.display()
                );
                true
            }
        });
        discards
    }

    /// Until the guard goes, [`Self::discard_bytes`] deletes nothing. For who
    /// gives a bytes file its record back: between the look for a record and
    /// the deletion, the file would be lost. Taken before `state`.
    ///
    /// It does not stop the deletion of a file that waits in `discards`: every
    /// change that settles the index makes that, without this lock. So call
    /// [`Self::cancel_discard`] too, before the file is back.
    pub(crate) fn hold_deletions(&self) -> MutexGuard<'_, ()> {
        self.discarding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The bytes file `path` comes back, so if it waits to be deleted, it does
    /// not any more. Called while [`Self::hold_deletions`] is held.
    pub(crate) fn cancel_discard(&self, path: &Path) {
        let mut state = self.state();
        state.discards.retain(|waiting| waiting != path);
        state.undeleted.retain(|waiting| waiting != path);
    }

    /// Before the snapshot at `generation` uploads: has what it `reports` as
    /// there count as tracked. It takes nothing back, as jj does not have the
    /// snapshot yet, and may never get it.
    pub(crate) fn note_underway<'e>(
        &self,
        reports: impl Iterator<Item = (&'e str, What)>,
        generation: u64,
    ) {
        let mut underway = Reports::default();
        for (path, what) in reports {
            underway.note(path, generation, what, false);
        }
        self.state().underway = underway;
    }

    /// Notes what the snapshot at `generation` `reports`, once it has
    /// succeeded.
    pub(crate) fn note_reported<'e>(
        &self,
        reports: impl Iterator<Item = (&'e str, What)>,
        generation: u64,
    ) {
        let state = &mut *self.state();
        for (path, what) in reports {
            let is_marked = Self::is_marked(state, path);
            state.reported.note(path, generation, what, is_marked);
        }
        let journal = state.journal.as_ref();
        state.reported.all_noted(generation, |path| {
            journal.is_some_and(|it| it.tracked().contains(path))
        });
        state.underway.forget_up_to(generation);
    }

    /// A checkout applied the tree of the snapshots up to `generation`: what
    /// they reported is the tree's now.
    pub fn checkout_applied(&self, generation: u64) {
        let mut state = self.state();
        state.reported.forget_up_to(generation);
        state.underway.forget_up_to(generation);
        // The links this checkout covers are the tree's now, or it removed
        // them: either way their kept records have done their job. A link
        // whose snapshot has not named it yet (no generation) stays.
        let covered: Vec<String> = state
            .retained_links
            .iter()
            .filter(|(_, (_, promoted_at))| promoted_at.is_some_and(|at| at <= generation))
            .map(|(path, _)| path.to_owned())
            .collect();
        for path in covered {
            let Some((_, (entry, _))) = state.retained_links.remove(&path) else {
                continue;
            };
            // Only the record that was kept: not one another entry has at the
            // path by now.
            if state
                .journal
                .as_ref()
                .is_some_and(|journal| journal.get(&path) == Some(&entry))
            {
                Self::journal_rm(&mut state, Some(path));
            }
        }
        // What was reported is the tree's now, so its marks say nothing more.
        let tracked = state.journal.as_ref().map(Journal::tracked);
        let over = tracked.into_iter().flatten();
        let over = over.filter(|path| !Self::is_reported(&state, path));
        let over: Vec<String> = over.cloned().collect();
        for path in over {
            state.index_lines += 1;
            if let Some(journal) = &mut state.journal
                && let Err(error) = journal.untrack(&path)
            {
                tracing::warn!(
                    "cannot record in the overlay index that {path} is settled: {error}"
                );
            }
        }
    }

    /// Has the index say of the record at `path`, a change, that jj tracks it
    /// there, whatever the rules say: a start knows of no snapshot, and would
    /// take the change for an ignored file if the rules ignore the path. On an
    /// error there is no such mark.
    ///
    /// The mark is part of the record's line, so it goes with that. Another
    /// file at the path never has it, unless it is a change there, too, and is
    /// recorded as one.
    pub fn keep_tracked(&self, path: &str) -> io::Result<()> {
        let mut state = self.state();
        let journal = state.journal.as_mut();
        if let Some(journal) = journal
            && let Some(entry) = journal.get(path).cloned()
        {
            journal.set_ahead_as(path, &entry, true)?;
            state.index_lines += 1;
        }
        Ok(())
    }

    /// Whether the index has a record at `path` without such a mark.
    pub fn lacks_mark(&self, path: &str) -> bool {
        let state = self.state();
        Self::holds_record(&state, path) && !Self::is_marked(&state, path)
    }

    fn is_marked(state: &State, path: &str) -> bool {
        let journal = state.journal.as_ref();
        journal.is_some_and(|journal| journal.tracked().contains(path))
    }

    /// Whether [`Self::came_with_a_reported_tree`] can say yes at all. It asks
    /// for listings only then.
    pub fn may_have_come_along(&self, path: &str) -> bool {
        let state = self.state();
        state.reported.came_along(path)
            || state.reported.is_in_a_tree(path)
            || state.underway.is_in_a_tree(path)
    }

    /// Whether `path` came with a directory that a snapshot reported: tracked
    /// content that moved with it, which stock jj keeps tracked (an edit of it
    /// is a modification) whatever the rules say now. A name that is new in the
    /// directory did not. jj tracks it by the last snapshot: not if that has
    /// reported the file as deleted, or has not found its directory there, as
    /// what is at the path since then came later. Until then jj tracks the
    /// path, also if nothing is there now. `None` in doubt, if a listing is
    /// missing.
    ///
    /// `dir` is a directory on the way to the file. If one has left its name
    /// and is back, what counts is what a snapshot last reported in it,
    /// wherever it was then.
    pub fn came_with_a_reported_tree(
        &self,
        path: &str,
        dir: DirOnTheWay<'_>,
        listing: Listings<'_>,
    ) -> Option<bool> {
        let by_last = self.came_with_a_tree_in(|state| &state.reported, path, dir, listing);
        if by_last == Some(true) {
            return by_last;
        }
        // Which has nothing in most cases.
        match self.came_with_a_tree_in(|state| &state.underway, path, dir, listing) {
            Some(false) => by_last,
            by_underway => by_underway,
        }
    }

    /// The same by one of the two.
    fn came_with_a_tree_in(
        &self,
        reports: fn(&State) -> &Reports,
        path: &str,
        dir: DirOnTheWay<'_>,
        listing: Listings<'_>,
    ) -> Option<bool> {
        // The path that the file had in that snapshot, as far as is known.
        let mut then = path.to_owned();
        loop {
            let place = reports(&self.state()).place(&then);
            let (at, id, left) = match place {
                Place::Tracked => return Some(true),
                Place::Free => return Some(false),
                Place::In { at, id } => {
                    return tree_tracks(listing, &id, &at, &then[at.len() + 1..], false);
                }
                Place::Left { at, id, left } => (at, id, left),
            };
            // What was in it, to tell whether the directory at the name now is
            // it.
            let Some(was) = subtree_at(listing, id, &at, &left)? else {
                return Some(false);
            };
            let below = &then[left.len()..];
            let here = &path[..path.len() - below.len()];
            let state = self.state();
            let is_it = |found| Self::is_at(&state, dir, here, found);
            // It is still there in that snapshot. So only a directory below it
            // can have left next, and this comes to an end.
            let Some(at) = reports(&state).last_place_of(&was, is_it) else {
                return Some(false);
            };
            then = format!("{at}{below}");
        }
    }

    /// Whether the directory `wanted` is the one at `here`: that of `on`, one
    /// above it, or the one that moves into it or one below that.
    fn is_at(state: &State, on: DirOnTheWay<'_>, here: &str, wanted: INodeNo) -> bool {
        let above = |dir: INodeNo| {
            let link = state.dirs.get(&dir).and_then(|it| it.link.as_ref());
            link.map(|(above, name)| (*above, name))
        };
        if here.len() <= on.path.len() {
            let (mut dir, mut path) = (on.dir, on.path);
            while path.len() > here.len() {
                let Some((parent, _)) = above(dir) else {
                    return false;
                };
                dir = parent;
                path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            }
            return path == here && dir == wanted;
        }
        // It is not at its new name yet, but what is below it goes along.
        let (mut dir, mut path) = (wanted, here);
        loop {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            if parent == on.path {
                return on.moving == Some(dir);
            }
            match above(dir) {
                Some((up, its)) if its == name => (dir, path) = (up, parent),
                _ => return false,
            }
        }
    }

    /// Where changes arrive if `moves` are made.
    pub(crate) fn arrivals(&self, moves: &[&RenamedEntry]) -> Vec<Arrival> {
        let state = self.state();
        let mut arrivals = Vec::new();
        let Some(journal) = &state.journal else {
            return arrivals;
        };
        // As for most renames.
        if state.reported.is_empty() && state.underway.is_empty() {
            return arrivals;
        }
        for entry in moves {
            let old = Self::child_path(&state, entry.from.0, &entry.from.1);
            let new = Self::child_path(&state, entry.to.0, &entry.to.1);
            let (Some(old), Some(new)) = (old, new) else {
                continue;
            };
            let parent = new.rsplit_once('/').map_or("", |(parent, _)| parent);
            let into = (entry.to.0, parent.to_owned());
            if !entry.is_dir {
                if !entry.stays && journal.holds(&old) {
                    arrivals.push(Arrival {
                        path: new,
                        place: Some(entry.to.clone()),
                        into,
                        moving: None,
                        is_marked: journal.tracked().contains(&old),
                    });
                }
                continue;
            }
            let rest = |path: &str, dir: &str| {
                let rest = path.strip_prefix(dir)?;
                rest.starts_with('/').then(|| rest.to_owned())
            };
            let files = state.retained.iter().map(|(_, (path, _))| path.as_str());
            let links = state.retained_links.iter().map(|(path, _)| path);
            let changes = files.chain(links).filter_map(|path| rest(path, &old));
            // What an earlier jjfsd left counts as ignored until a snapshot has
            // looked, and is a change then.
            let came_along = state.reported.all_that_came_along();
            let left = came_along.filter_map(|path| rest(path, &new));
            let rests: BTreeSet<String> = changes.chain(left).collect();
            let rests = rests.into_iter();
            let rests = rests.filter(|rest| journal.holds(&format!("{old}{rest}")));
            arrivals.extend(rests.map(|rest| Arrival {
                path: format!("{new}{rest}"),
                place: None,
                into: into.clone(),
                moving: Some(entry.ino),
                is_marked: journal.tracked().contains(&format!("{old}{rest}")),
            }));
        }
        arrivals
    }

    /// The lines that mark the records at the paths `tracked`, which `moves`
    /// bring there from the first path of a pair to the second.
    fn marks_after(journal: &Journal, moves: &[(&str, &str)], tracked: &[String]) -> Vec<Change> {
        let record = |path: &String| {
            moves.iter().find_map(|(old, new)| {
                let rest = path.strip_prefix(new)?;
                let is_below = rest.is_empty() || rest.starts_with('/');
                let entry = is_below.then(|| journal.get(&format!("{old}{rest}")))??;
                Some(Change::Track(path.clone(), entry.clone()))
            })
        };
        tracked.iter().filter_map(record).collect()
    }

    /// The files and symlinks that jj tracks at a path of the index because a
    /// snapshot reported them.
    pub fn reported_records(&self) -> Vec<String> {
        let state = self.state();
        let journal = state.journal.as_ref();
        let holds = |path: &&String| journal.is_some_and(|journal| journal.holds(path));
        state.reported.entries().filter(holds).cloned().collect()
    }

    /// The snapshot that is running took `generation` for the symlink `name`
    /// of the directory `parent`, which was promoted from the overlay: its
    /// kept record (see `retained_links`) goes with the checkout that applies
    /// a snapshot of that generation or a later one.
    pub fn note_promoted_link(&self, parent: INodeNo, name: &OsStr, generation: u64) {
        let mut state = self.state();
        let Some(path) = Self::child_path(&state, parent, &name.to_owned()) else {
            return;
        };
        if let Some((_, promoted_at)) = state.retained_links.get_mut(&path) {
            promoted_at.get_or_insert(generation);
        }
    }

    /// Whether a snapshot reported `path` since the checkout that applied it
    /// (as a file, or within a subtree it reported).
    pub fn was_reported(&self, path: &str) -> bool {
        Self::is_reported(&self.state(), path)
    }

    fn is_reported(state: &State, path: &str) -> bool {
        state.reported.covers(path) || state.underway.covers(path)
    }

    /// Whether a snapshot reported a file or symlink at exactly `path` since
    /// the checkout that applied it (not merely something below a subtree it
    /// reported). Stock jj holds such a path as tracked until its next
    /// snapshot, so a file made again there is not ignored.
    pub fn was_reported_as_file(&self, path: &str) -> bool {
        let state = self.state();
        state.reported.has_entry(path) || state.underway.has_entry(path)
    }

    /// Whether any overlay entry exists.
    pub fn has_ignored(&self) -> bool {
        !self.state().ignored.is_empty()
    }

    /// Whether a promoted symlink's record is kept (see `retained_links`).
    pub fn has_retained_links(&self) -> bool {
        !self.state().retained_links.is_empty()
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

    /// Whether most lines of the index are dead, so that
    /// [`Self::compact_index`] would rewrite it. `pending` counts the entries
    /// no hydration has made yet.
    pub fn mostly_dead_index(&self, pending: usize) -> bool {
        Self::mostly_dead(&self.state(), pending)
    }

    fn mostly_dead(state: &State, pending: usize) -> bool {
        // Until it is rewritten, an older jjfsd refuses it.
        let is_newer = |journal: &Journal| journal.is_newer_than_needed();
        if state.journal.as_ref().is_some_and(is_newer) {
            return true;
        }
        let too_many = |live: usize| state.index_lines >= 2 * live + state.compact_slack;
        // A file has at least one name, so that mostly nothing is to count.
        too_many(state.ignored.len() + pending) && {
            // One line per name: a file with hard links has several.
            let names = state.ignored.values().map(|node| node.names.len().max(1));
            too_many(names.sum::<usize>() + pending)
        }
    }

    /// Rewrites the index when most of its lines are dead: `pending` are the
    /// entries no hydration has made yet, with their full paths. `bytes_wait`:
    /// the caller has bytes to delete once the index has their removal.
    pub fn compact_index(&self, pending: BTreeMap<String, Persist>, bytes_wait: bool) {
        let mut state = self.state();
        // Every snapshot writes what an earlier failed append left behind,
        // in case nothing else changes before a crash.
        if let Some(journal) = &mut state.journal
            && let Err(error) = journal.repair()
        {
            tracing::warn!("cannot write the overlay index yet: {error}");
        }
        Self::settle_discards(&mut state);
        // Bytes wait for lines that still do not fit (a full disk): the
        // rewrite is the way out, whatever the dead lines count.
        let stuck = (bytes_wait || !state.discards.is_empty())
            && state.journal.as_ref().is_some_and(Journal::has_unwritten);
        if !stuck && !Self::mostly_dead(&state, pending.len()) {
            return;
        }
        let Some(path) = state.index_path.clone() else {
            return;
        };
        let mut entries = pending;
        // Nothing but the index knows of a record that is still set aside:
        // under the store lock, no rename is halfway.
        if let Some(journal) = &state.journal {
            for (path, entry) in journal.set_aside() {
                entries.insert(path.clone(), entry.clone());
            }
        }
        // The records of files that only stopped being overlay entries.
        for (data, (stored, entry)) in state.retained.iter() {
            entries.insert(Self::retained_path(&state, data, stored), entry.clone());
        }
        for (link_path, (entry, _)) in state.retained_links.iter() {
            entries
                .entry(link_path.to_owned())
                .or_insert_with(|| entry.clone());
        }
        // An entry that lost its name has no record to keep; one with hard
        // links has one per name.
        for node in state.ignored.values() {
            for (parent, name) in &node.names {
                if let Some(entry_path) = Self::child_path(&state, *parent, name) {
                    entries.insert(entry_path, node.entry.clone());
                }
            }
        }
        // A mark is of the record in the index, not of what else memory has at
        // the path.
        let mut tracked = std::collections::BTreeSet::new();
        if let Some(journal) = &state.journal {
            let is_same = |path: &&String| match (entries.get(*path), journal.get(path)) {
                (Some(entry), Some(old)) => entry.data == old.data,
                _ => false,
            };
            tracked.extend(journal.tracked().iter().filter(is_same).cloned());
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
            crate::overlay_index::rewrite_with(&path, &entries, &tracked)
        };
        #[cfg(not(feature = "test-hooks"))]
        let rewritten = crate::overlay_index::rewrite_with(&path, &entries, &tracked);
        let live = entries.len();
        let name_synced = match rewritten {
            Ok(name_synced) => name_synced,
            Err(error) => {
                // The index is still the file the journal appends to, whole:
                // the journal goes on. The dead lines are counted afresh, so
                // the next attempt waits until they have doubled again.
                state.index_lines = live;
                tracing::warn!("cannot compact the overlay index: {error}");
                return;
            }
        };
        let reopened = if reopen_fails {
            Err(io::Error::from_raw_os_error(libc::EMFILE))
        } else {
            Journal::open_with(&path, entries, tracked)
        };
        match reopened {
            Ok(mut journal) => {
                journal.set_name_synced(name_synced);
                state.journal = Some(journal);
                state.index_lines = live;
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

    /// See `Journal::set_no_room_aside`.
    #[cfg(feature = "test-hooks")]
    pub fn set_no_index_room_aside(&self) {
        if let Some(journal) = &mut self.state().journal {
            journal.set_no_room_aside();
        }
    }

    /// See `Journal::after_appends`.
    #[cfg(feature = "test-hooks")]
    pub fn after_index_appends(&self, count: usize, then: Box<dyn FnOnce() + Send>) {
        if let Some(journal) = &mut self.state().journal {
            journal.after_appends(count, then);
        }
    }

    /// Makes the index's next open after a rewrite of its own fail; see
    /// `Journal::fail_next_reopen`.
    #[cfg(feature = "test-hooks")]
    pub fn fail_next_index_reopen(&self) {
        if let Some(journal) = &mut self.state().journal {
            journal.fail_next_reopen();
        }
    }

    /// Writes the queued lines of the index and syncs it, with its directory if
    /// a rewrite could not do that. Nobody else waits for the disk meanwhile.
    pub fn sync_index_apart(&self) -> io::Result<()> {
        let unsynced = match &mut self.state().journal {
            Some(journal) => journal.sync_later()?,
            None => return Ok(()),
        };
        unsynced.sync_name()?;
        self.wait_for_index(unsynced)
    }

    /// The same. `names` runs before the wait: it syncs the directories of the
    /// index and of what its lines name. Not earlier: after a failed sync the
    /// index is replaced first, and then it needs its directory once more.
    pub fn sync_index_with(&self, names: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let unsynced = match &mut self.state().journal {
            Some(journal) => Some(journal.sync_later()?),
            None => None,
        };
        names()?;
        unsynced.map_or(Ok(()), |unsynced| self.wait_for_index(unsynced))
    }

    /// [`Self::sync_index_with`], but does nothing if no line is new.
    pub fn sync_new_index_lines(&self, names: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let unsynced = match &mut self.state().journal {
            Some(journal) if journal.has_unsynced() => journal.sync_later()?,
            _ => return Ok(()),
        };
        names()?;
        self.wait_for_index(unsynced)
    }

    /// The caller has synced the directory of the index, if that was due.
    fn wait_for_index(&self, mut unsynced: Unsynced) -> io::Result<()> {
        let synced = unsynced.sync();
        if let Some(journal) = &mut self.state().journal {
            journal.sync_ended(&unsynced, synced.is_err());
        }
        synced
    }

    /// Runs `then` where the next [`Self::sync_index_apart`] would wait.
    #[cfg(feature = "test-hooks")]
    pub fn before_index_sync(&self, then: Box<dyn FnOnce() -> io::Result<()> + Send>) {
        if let Some(journal) = &mut self.state().journal {
            journal.before_sync(then);
        }
    }

    /// Runs `then` before the next deletion of the bytes of a file that is
    /// gone for good.
    #[cfg(feature = "test-hooks")]
    pub fn before_delete(&self, then: Box<dyn FnOnce() + Send>) {
        self.state().before_delete = Some(then);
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

    /// Starts recording overlay entries in `journal`. What it marks as tracked
    /// is so.
    pub fn set_journal(&self, journal: Journal) {
        let mut state = self.state();
        for path in journal.tracked() {
            state.reported.restore(path.clone());
        }
        state.journal = Some(journal);
    }

    /// The mount path of the entry `name` of the directory `dir`.
    fn child_path(state: &State, dir: INodeNo, name: &OsString) -> Option<String> {
        Self::path_to(state, dir, name.to_str()?)
    }

    /// The path of `dir`, followed by `name` unless that is empty. `None` when
    /// the chain of parents is broken.
    fn path_to(state: &State, dir: INodeNo, name: &str) -> Option<String> {
        let mut names = Vec::new();
        let mut at = dir;
        while at != INodeNo::ROOT {
            let (parent, name) = state.dirs.get(&at)?.link.as_ref()?;
            names.push(name.to_str()?);
            at = *parent;
        }
        let length = names.iter().map(|name| name.len() + 1).sum::<usize>() + name.len();
        let mut path = String::with_capacity(length);
        let last = Some(name).filter(|name| !name.is_empty());
        for name in names.into_iter().rev().chain(last) {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(name);
        }
        Some(path)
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
        if let Some(path) = &at {
            state.retained_links.remove(path);
        }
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
            && let Err(error) = journal.record(&path, entry)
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
            // The lines were written before the move. What it set aside came
            // from `new`: its kept records go aside first, or the ones that
            // move into `new` would overwrite them.
            if let Some((_, aside)) = &prepared.other {
                Self::move_retained_links(&mut state, &new, aside);
            }
            Self::move_retained_links(&mut state, old, &new);
            return prepared
                .other
                .map(|(_, aside)| (new, aside))
                .into_iter()
                .collect();
        }
        let displaced = Self::displace(&mut state, ino, &new, Some(old));
        if old != new {
            Self::journal_mv(&mut state, old, &new);
        }
        Self::move_retained_links(&mut state, old, &new);
        displaced
    }

    /// The records of the directory moved from `old` to `new` moved in the
    /// index: the keys of the kept symlink records below it follow them.
    fn move_retained_links(state: &mut State, old: &str, new: &str) {
        if old == new || state.retained_links.is_empty() {
            return;
        }
        let below = format!("{old}/");
        let moved: Vec<String> = state
            .retained_links
            .iter()
            .filter(|(path, _)| path.starts_with(&below))
            .map(|(path, _)| path.to_owned())
            .collect();
        for path in moved {
            if let Some((ino, kept)) = state.retained_links.remove(&path) {
                let there = format!("{new}/{}", &path[below.len()..]);
                state.retained_links.insert(&there, ino, kept);
            }
        }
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
            state.moving_from.remove(&stale);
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
        state.moving_from.remove(&ino);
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
        Self::path_to(&self.state(), ino, "")
    }

    /// The mount paths of all names of the overlay entry `ino`; none if it is
    /// not one.
    pub fn ignored_paths(&self, ino: INodeNo) -> Vec<String> {
        let state = self.state();
        let names = state.ignored.get(&ino).map(|node| &node.names);
        let names = names.into_iter().flatten();
        names
            .filter_map(|(dir, name)| Self::child_path(&state, *dir, name))
            .collect()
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
        state
            .ignored
            .insert(ino, IgnoredNode::new(parent, name, entry));
        state.kids.entry(parent).or_default().insert(ino);
    }

    /// Whether the overlay entry `ino` can get a further name (a hard link):
    /// a file or symlink that has a name.
    pub fn can_link(&self, ino: INodeNo) -> bool {
        self.state().ignored.get(&ino).is_some_and(|node| {
            node.attached()
                && matches!(
                    node.entry.kind,
                    PersistKind::File { .. } | PersistKind::Symlink
                )
        })
    }

    /// Writes the index line of a further name `name` in `parent` of the
    /// overlay entry `ino` before the name is made, as [`Self::record_new`]
    /// does for a new entry: the caller refuses the link when the line cannot
    /// be written (`ENOSPC` on a full disk), and takes the line back with
    /// [`Self::unrecord_new`] if the link fails after it. [`Self::add_link`]
    /// then registers the name without writing the line again.
    pub fn record_link(&self, ino: INodeNo, parent: INodeNo, name: &OsString) -> io::Result<()> {
        let mut state = self.state();
        let Some(path) = Self::child_path(&state, parent, name) else {
            tracing::warn!("a linked name has no known path; it will not survive a restart");
            return Ok(());
        };
        let Some(entry) = state.ignored.get(&ino).map(|node| node.entry.clone()) else {
            return Ok(());
        };
        if let Some(journal) = &mut state.journal {
            journal.set_ahead_as(&path, &entry, false)?;
            state.index_lines += 1;
        }
        Self::settle_discards(&mut state);
        Ok(())
    }

    /// The overlay entry `ino` got the further name `name` in `parent` (a
    /// hard link): recorded in the index before the link returns.
    pub fn add_link(&self, ino: INodeNo, parent: INodeNo, name: OsString) {
        let mut state = self.state();
        let path = Self::child_path(&state, parent, &name);
        let Some(node) = state.ignored.get_mut(&ino) else {
            return;
        };
        node.names.push((parent, name));
        let entry = node.entry.clone();
        state.kids.entry(parent).or_default().insert(ino);
        Self::journal_set(&mut state, path, &entry);
    }

    /// Like [`Self::add_link`] for a name the index already records (a
    /// restart linking the names of one file again). The rules may no longer
    /// ignore it, so the next snapshot re-evaluates.
    pub fn restore_link(&self, ino: INodeNo, parent: INodeNo, name: OsString) {
        let mut state = self.state();
        state.reclassify = true;
        let Some(node) = state.ignored.get_mut(&ino) else {
            return;
        };
        node.names.push((parent, name));
        state.kids.entry(parent).or_default().insert(ino);
    }

    /// How many names the overlay entry `ino` has (0 if it is none).
    pub fn name_count(&self, ino: INodeNo) -> usize {
        self.state()
            .ignored
            .get(&ino)
            .map_or(0, |node| node.names.len())
    }

    /// Whether the overlay entry `ino` has a name `name` in some directory.
    pub fn has_name(&self, ino: INodeNo, name: &OsStr) -> bool {
        self.state()
            .ignored
            .get(&ino)
            .is_some_and(|node| node.names.iter().any(|(_, own)| own == name))
    }

    /// The first name of the overlay entry `ino`.
    pub fn first_name(&self, ino: INodeNo) -> Option<(INodeNo, OsString)> {
        self.state()
            .ignored
            .get(&ino)
            .and_then(|node| node.names.first().cloned())
    }

    /// How many records of the index name the bytes file `name`.
    pub fn bytes_file_refs(&self, name: &str) -> usize {
        self.state()
            .journal
            .as_ref()
            .map_or(0, |journal| journal.bytes_file_refs(name))
    }

    /// The record of the overlay entry `ino`.
    pub fn entry_of(&self, ino: INodeNo) -> Option<Persist> {
        self.state()
            .ignored
            .get(&ino)
            .map(|node| node.entry.clone())
    }

    /// Removes the record at `path` only if it still is `entry` (a name of a
    /// linked file waiting to be linked again): a record another entry wrote
    /// there since stays.
    pub fn forget_record(&self, path: &str, entry: &Persist) {
        let mut state = self.state();
        let same = state
            .journal
            .as_ref()
            .and_then(|journal| journal.record_at(path))
            .is_some_and(|record| record == entry);
        if same {
            Self::journal_rm(&mut state, Some(path.to_owned()));
            Self::settle_discards(&mut state);
        }
    }

    /// Removes the record of the directory `ino`, which a checkout has emptied
    /// and takes away, ignored or not. Without that a restart would take the
    /// file that is there by then for a directory.
    pub fn forget_directory_record(&self, ino: INodeNo) {
        let mut state = self.state();
        let Some(path) = Self::path_to(&state, ino, "").filter(|path| !path.is_empty()) else {
            return;
        };
        let journal = state.journal.as_ref();
        let own = journal.and_then(|journal| journal.get(&path));
        if own.is_some_and(|own| own.kind == PersistKind::Dir) {
            Self::journal_rm(&mut state, Some(path));
        }
    }

    /// Writes the record `entry` at `path` again: the waiting name it was of
    /// gets its place back (see `Overlay::restore_waiting`).
    pub fn restore_record(&self, path: &str, entry: &Persist) {
        let mut state = self.state();
        Self::journal_set(&mut state, Some(path.to_owned()), entry);
    }

    /// Moves the record `entry` at `path`, which gives the path away, to a path
    /// that is none in the mount, and returns that. What is below it goes
    /// along. The next start keeps the entry in `lost-`. `None` if the record
    /// is not there.
    pub fn set_record_aside(&self, path: &str, entry: &Persist) -> Option<String> {
        self.move_record_aside(path, entry, Some(path))
    }

    /// The same, but the next start gives the entry its path back if that is
    /// free, and decides anew what becomes of it. Of a file or symlink only its
    /// own record goes: what is below its path is in what took its place.
    pub fn put_record_aside(&self, path: &str, entry: &Persist) {
        self.move_record_aside(path, entry, None);
    }

    /// See [`aside_path`] for `partner`.
    fn move_record_aside(
        &self,
        path: &str,
        entry: &Persist,
        partner: Option<&str>,
    ) -> Option<String> {
        let mut state = self.state();
        let journal = state.journal.as_mut()?;
        if journal.record_at(path) != Some(entry) {
            return None;
        }
        let aside = (0..)
            .map(|number| aside_path(number, path, partner))
            .find(|aside| !journal.holds_at_or_below(aside))?;
        if entry.kind == PersistKind::Dir || !journal.holds_below(path) {
            Self::journal_mv(&mut state, path, &aside);
            return Some(aside);
        }
        // The new record first, so that one of them always names the bytes.
        let set = Change::Set(aside.clone(), entry.clone());
        if let Err(error) = journal.changes_queued(&[set]) {
            tracing::warn!("cannot record in the overlay index that {path} gave way: {error}");
        }
        state.index_lines += 1;
        Self::journal_rm(&mut state, Some(path.to_owned()));
        Some(aside)
    }

    /// The records at `paths` and below them.
    pub fn records_below(&self, paths: &[String]) -> BTreeMap<String, Persist> {
        let state = self.state();
        let journal = state.journal.iter();
        journal
            .flat_map(|journal| paths.iter().flat_map(|path| journal.records_below(path)))
            .collect()
    }

    /// Whether the record at `path` is `entry`.
    pub fn has_record(&self, path: &str, entry: &Persist) -> bool {
        let state = self.state();
        let journal = state.journal.as_ref();
        journal.is_some_and(|journal| journal.record_at(path) == Some(entry))
    }

    /// How many records name the bytes file `name`, and how many claims keep it
    /// (see [`ClaimedBytes`]). Both at once: a claim that ends may give a
    /// record back first, and one that begins takes one away.
    pub fn users_of_bytes_file(&self, name: &str) -> (usize, usize) {
        let state = self.state();
        let journal = state.journal.as_ref();
        (
            journal.map_or(0, |journal| journal.bytes_file_refs(name)),
            state.claimed.get(name).copied().unwrap_or(0),
        )
    }

    /// Whether the record at `path` is `entry` and the only one that names
    /// its bytes file.
    pub fn is_last_record(&self, path: &str, entry: &Persist) -> bool {
        let state = self.state();
        state.journal.as_ref().is_some_and(|journal| {
            journal.record_at(path) == Some(entry) && journal.bytes_file_refs(&entry.data) == 1
        })
    }

    /// Whether `ino` is halfway through a rename (its first half took a name
    /// that had records).
    pub fn is_moving(&self, ino: INodeNo) -> bool {
        self.state().moving_paths.contains_key(&ino)
    }

    /// The names of linked overlay files at or below the directory `dir`,
    /// with the rule files on the way to each. A file is linked while another
    /// record names its bytes too, though that name waits to be linked again.
    pub fn linked_names_below(&self, dir: INodeNo) -> Vec<LinkedBelow> {
        let state = self.state();
        let Some(top) = Self::chain_to_root(&state, dir).and_then(|chain| chain.last().cloned())
        else {
            return Vec::new();
        };
        let top = top.0;
        let mut found = Vec::new();
        let linked = |node: &IgnoredNode| {
            node.names.len() > 1
                || (matches!(node.entry.kind, PersistKind::File { .. })
                    && state
                        .journal
                        .as_ref()
                        .is_some_and(|journal| journal.bytes_file_refs(&node.entry.data) > 1))
        };
        for node in state.ignored.values().filter(|node| linked(node)) {
            for (parent, name) in &node.names {
                let Some(name) = name.to_str() else {
                    continue;
                };
                let Some(chain) = Self::chain_to_root(&state, *parent) else {
                    continue;
                };
                let Some(at) = chain.last().map(|(path, _)| path.clone()) else {
                    continue;
                };
                let inside = at == top || at.starts_with(&format!("{top}/"));
                if !inside {
                    continue;
                }
                let rest = at.strip_prefix(&top).unwrap_or("").trim_start_matches('/');
                let rel = if rest.is_empty() {
                    name.to_owned()
                } else {
                    format!("{rest}/{name}")
                };
                // The directories from `dir` down to the one holding the
                // name, as paths relative to `dir`.
                let rules = chain
                    .into_iter()
                    .filter_map(|(path, slot)| {
                        let below = path.strip_prefix(&top)?;
                        (below.is_empty() || below.starts_with('/'))
                            .then(|| (below.trim_start_matches('/').to_owned(), slot))
                    })
                    .collect();
                found.push(LinkedBelow { rel, rules });
            }
        }
        found
    }

    /// Whether the linked name `linked` of a directory that moved to `name`
    /// in `dest` is ignored at its new path. As [`Self::verdict`], with the
    /// rule files inside the moved directory counted: they move with it, so
    /// they ignore (or re-include) the names below as before, under the
    /// rules above the destination.
    pub fn verdict_after_move(
        &self,
        dest: INodeNo,
        name: &str,
        linked: &LinkedBelow,
        reader: CleanReader<'_>,
    ) -> Verdict {
        let (base, base_version, known, mut path) = {
            let state = self.state();
            let Some(path) = Self::chain_to_root(&state, dest) else {
                return Verdict::Doubt;
            };
            (
                Arc::clone(&state.base.matcher),
                state.base_version,
                state.base.known,
                path,
            )
        };
        let dest_path = path.last().map_or("", |(path, _)| path.as_str()).to_owned();
        let top = crate::snapshot::join_path(&dest_path, name);
        let below = |rel: &str| {
            if rel.is_empty() {
                top.clone()
            } else {
                crate::snapshot::join_path(&top, rel)
            }
        };
        for (rel, slot) in &linked.rules {
            path.push((below(rel), *slot));
        }
        let (rel_dir, entry) = linked.rel.rsplit_once('/').unwrap_or(("", &linked.rel));
        let dir_path = below(rel_dir);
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
            Entered::Chain(chain) => Self::answer(&chain, &dir_path, entry, false),
        };
        // As in [`Self::verdict`]: an "ignored" that rests on excludes that
        // changed meanwhile, or a "not ignored" under excludes that could not
        // be parsed, is a doubt.
        if verdict == Verdict::Ignored && self.state().base_version != base_version {
            return Verdict::Doubt;
        }
        Self::trusted(verdict, known)
    }

    /// Whether `ino`, halfway through a rename, comes back to the path its
    /// records are at, `name` in `dir` (a rename's rollback, or a rename
    /// onto the same name).
    pub fn returns_to_its_records(&self, ino: INodeNo, dir: INodeNo, name: &OsStr) -> bool {
        let state = self.state();
        let Some(moving) = state.moving_paths.get(&ino) else {
            return false;
        };
        let name = name.to_os_string();
        Self::child_path(&state, dir, &name).is_some_and(|path| path == *moving)
    }

    /// Takes the parent links the store must drop (see `detached`).
    pub fn take_detached(&self) -> Vec<(INodeNo, INodeNo)> {
        std::mem::take(&mut self.state().detached)
    }

    /// Takes the names of linked overlay files that the rules (or a rename)
    /// made visible: each must leave its inode as a file of its own, with a
    /// copy of the bytes, before the walk reports it (see `snapshot`).
    /// [`Self::finish_split`] then drops the name here and from the index.
    ///
    /// A split of a file the kernel may be writing to (see [`Self::hold`])
    /// waits for the last release, as every other class change does: the
    /// copy of a data file that is being written would be torn. It stays
    /// queued, and the release announces it ([`Self::release_hold`]).
    pub fn take_splits(&self) -> Vec<Split> {
        let mut state = self.state();
        let (waiting, ready): (Vec<Split>, Vec<Split>) = std::mem::take(&mut state.splits)
            .into_iter()
            .partition(|split| state.held.contains(&split.ino));
        for split in &waiting {
            state.deferred.insert(split.ino);
        }
        state.splits = waiting;
        ready
    }

    /// A split of `name` in `parent` off the overlay file `ino` is done: the
    /// directory names a file of its own there now. The name leaves the entry
    /// and the index; the bytes stay with the other names. If the new file is
    /// `recorded`, its record has replaced the one of the link.
    pub fn finish_split(&self, ino: INodeNo, parent: INodeNo, name: &OsString, recorded: bool) {
        let mut state = self.state();
        let Some(node) = state.ignored.get_mut(&ino) else {
            return;
        };
        let Some(index) = node
            .names
            .iter()
            .position(|(p, n)| *p == parent && n == name)
        else {
            return;
        };
        node.names.remove(index);
        let still_there = node.has_name_in(parent);
        if !still_there && let Some(kids) = state.kids.get_mut(&parent) {
            kids.remove(&ino);
        }
        if !recorded {
            let path = Self::child_path(&state, parent, name);
            Self::journal_del(&mut state, path);
        }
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
        state
            .ignored
            .insert(ino, IgnoredNode::new(parent, name, entry));
        state.kids.entry(parent).or_default().insert(ino);
    }

    /// Whether only a kept record holds the target of `ino`, a symlink that
    /// stopped being an overlay entry (see `retained_links`).
    pub fn keeps_link_record(&self, ino: INodeNo) -> bool {
        let state = self.state();
        !state.ignored.contains_key(&ino) && !state.retained_links.keys_of(ino).is_empty()
    }

    /// Takes the kept record of the promoted symlink `ino` out of the map and
    /// returns its key: the one at the path of `name` in `parent`, or, when
    /// the link was renamed since (the key stayed where it was), the one kept
    /// for the inode. `None` when there is none, or when the index holds a
    /// different record at that key by now (another entry's). The record that
    /// another link left at `name` when it was renamed is not touched.
    fn take_retained_link(
        state: &mut State,
        ino: INodeNo,
        parent: Option<INodeNo>,
        name: &OsStr,
    ) -> Option<String> {
        let by_name = parent
            .and_then(|parent| Self::child_path(state, parent, &name.to_owned()))
            .filter(|path| (state.retained_links.get(path)).is_some_and(|(kept, _)| kept == ino));
        let path = by_name.or_else(|| {
            let kept = state.retained_links.keys_of(ino);
            kept.first().map(|path| path.to_string())
        })?;
        let (_, (entry, _)) = state.retained_links.remove(&path)?;
        let is_ours = state
            .journal
            .as_ref()
            .is_none_or(|journal| journal.get(&path) == Some(&entry));
        is_ours.then_some(path)
    }

    /// The entry `ino` lost its name `name` in `parent` (its only name, or
    /// one of a file's hard links; `None` when the directory does not know
    /// its inode: then its first name). `moving`: the first half of a
    /// rename, whose second half (or rollback) gives it a name again with
    /// [`Self::move_ignored`] or `dir_moved`; it is registered at the path
    /// its records are at, if it has any, until then. Otherwise that name is
    /// gone for good (unlinked, removed, replaced): its records leave the
    /// index at once, so neither a crash nor a restart brings it back, and
    /// nothing answers for its path any more.
    pub fn removed(&self, ino: INodeNo, parent: Option<INodeNo>, name: &OsStr, moving: bool) {
        self.remove_name(ino, parent, name, moving, false);
    }

    /// Like [`Self::removed`], for the target of a rename over it whose source
    /// the rename records at the name. The record of the overlay entry `ino`
    /// stays for that line to replace, so a jjfsd that dies finds the old
    /// entry or the new one there, never neither. Its bytes are kept as long
    /// as a record names them (see [`Self::discard_bytes`]). Returns whether
    /// a record was left.
    pub fn replaced(&self, ino: INodeNo, parent: Option<INodeNo>, name: &OsStr) -> bool {
        self.remove_name(ino, parent, name, false, true)
    }

    /// The rename that took the name `name` in `parent` from the entry `old`
    /// has given it to another. With `record_left`, no line replaced the
    /// record that [`Self::replaced`] left there, so it goes now. So does the
    /// record kept for `old` as a file or symlink that stopped being an
    /// overlay entry: nothing may bring that one back. `recorded`: a line was
    /// written for the arriving entry, so the record at the name is its own.
    pub fn name_replaced(
        &self,
        parent: INodeNo,
        name: &OsString,
        old: INodeNo,
        record_left: bool,
        recorded: bool,
    ) {
        let mut state = self.state();
        let at = Self::child_path(&state, parent, name);
        if record_left && let Some(path) = at.clone() {
            Self::journal_del(&mut state, Some(path));
        }
        if let Some(path) = Self::take_retained_link(&mut state, old, Some(parent), name)
            && !(recorded && at.as_ref() == Some(&path))
        {
            Self::journal_rm(&mut state, Some(path));
        }
        for data in state.retained.keys_of(old) {
            Self::release_retained(&mut state, &data, None);
        }
    }

    fn remove_name(
        &self,
        ino: INodeNo,
        parent: Option<INodeNo>,
        name: &OsStr,
        moving: bool,
        replacing: bool,
    ) -> bool {
        let mut state = self.state();
        if !moving
            && !state.retained_links.is_empty()
            && !state.ignored.contains_key(&ino)
            && let Some(path) = Self::take_retained_link(&mut state, ino, parent, name)
        {
            // A promoted symlink the user unlinked is gone for good: its kept
            // record goes. One that a rename replaces keeps it until
            // `name_replaced`. (A checkout does not come through here;
            // `checkout_applied` releases the records it covers.)
            Self::journal_rm(&mut state, Some(path));
            return false;
        }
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
                Some(path) if moving => {
                    if let Some(parent) = parent {
                        state.moving_from.insert(ino, (parent, name.to_owned()));
                    }
                    Self::register_moving(&mut state, ino, path);
                }
                // A removed directory is empty; only its kept record is left.
                path => Self::journal_del(&mut state, path),
            }
            return false;
        };
        let index = node
            .names
            .iter()
            .position(|(p, n)| Some(*p) == parent && n == name)
            .or_else(|| (parent.is_none() && node.attached()).then_some(0));
        let Some(index) = index else {
            return false;
        };
        let Some(node) = state.ignored.get_mut(&ino) else {
            return false;
        };
        let (parent, name) = node.names.remove(index);
        let still_there = node.has_name_in(parent);
        let path = Self::child_path(&state, parent, &name);
        if !still_there && let Some(kids) = state.kids.get_mut(&parent) {
            kids.remove(&ino);
        }
        let record_left = replacing && path.is_some();
        match path {
            Some(path) if moving => {
                state.moving_from.insert(ino, (parent, name.clone()));
                Self::register_moving(&mut state, ino, path);
            }
            _ if replacing => {}
            path => Self::journal_del(&mut state, path),
        }
        Self::forget_emptied(&mut state, parent);
        record_left
    }

    /// The name `name` in `dir` of the overlay entry `ino` gives way to a
    /// tree entry. A file with other names only loses this one (its record
    /// goes, the bytes stay with the others) and nothing is returned;
    /// otherwise as [`Self::take_subtree`].
    pub fn take_name(&self, ino: INodeNo, dir: INodeNo, name: &OsStr) -> Vec<(String, Persist)> {
        self.without_records(self.take_name_first(ino, dir, name))
    }

    /// [`Self::take_name`], but the records of what is taken stay: see
    /// [`Taken`].
    pub fn take_name_first(&self, ino: INodeNo, dir: INodeNo, name: &OsStr) -> Taken {
        {
            let mut state = self.state();
            if let Some(node) = state.ignored.get_mut(&ino)
                && node.names.len() > 1
                && let Some(index) = node.names.iter().position(|(p, n)| *p == dir && n == name)
            {
                let (parent, name) = node.names.remove(index);
                let data = match node.entry.kind {
                    PersistKind::File { .. } => Some(node.entry.data.clone()),
                    _ => None,
                };
                let still_there = node.has_name_in(parent);
                if !still_there && let Some(kids) = state.kids.get_mut(&parent) {
                    kids.remove(&ino);
                }
                let path = Self::child_path(&state, parent, &name);
                let left = data.zip(path.clone()).into_iter().collect();
                Self::journal_del(&mut state, path);
                return Taken {
                    left,
                    ..Taken::default()
                };
            }
        }
        self.take_subtree_first(ino)
    }

    /// Takes `ino` and everything below it out of the overlay for good, with
    /// their paths and index entries, and removes them from the index: the
    /// tree has an entry of another kind there, so the tree wins.
    pub fn take_subtree(&self, ino: INodeNo) -> Vec<(String, Persist)> {
        self.without_records(self.take_subtree_first(ino))
    }

    fn without_records(&self, taken: Taken) -> Vec<(String, Persist)> {
        for path in &taken.gone {
            self.forget_path(path);
        }
        taken.entries
    }

    /// [`Self::take_subtree`], but the records of what is taken stay: see
    /// [`Taken`].
    pub fn take_subtree_first(&self, ino: INodeNo) -> Taken {
        let mut state = self.state();
        let top = state
            .ignored
            .get(&ino)
            .and_then(|node| node.names.first())
            .and_then(|(parent, name)| Self::child_path(&state, *parent, name));
        // Every entry below, once, with the path of its first name below.
        let mut found: Vec<(INodeNo, Option<String>, Persist)> = Vec::new();
        let mut seen = HashSet::new();
        let mut dirs = HashSet::new();
        let mut stack = vec![(ino, top.clone())];
        while let Some((at, path)) = stack.pop() {
            if !seen.insert(at) {
                continue;
            }
            let Some(node) = state.ignored.get(&at) else {
                continue;
            };
            let entry = node.entry.clone();
            if entry.kind == PersistKind::Dir {
                dirs.insert(at);
            }
            if let Some(kids) = state.kids.get(&at) {
                for kid in kids {
                    let name = state
                        .ignored
                        .get(kid)
                        .and_then(|n| n.name_in(at))
                        .and_then(|n| n.to_str());
                    let path = path.as_ref().zip(name).map(|(p, n)| format!("{p}/{n}"));
                    stack.push((*kid, path));
                }
            }
            found.push((at, path, entry));
        }
        // Every name of the entry itself goes (a file may have several in
        // one directory), and with the first, what is below it.
        let others: Vec<Option<String>> = state
            .ignored
            .get(&ino)
            .map(|node| {
                node.names
                    .iter()
                    .skip(1)
                    .map(|(parent, name)| Self::child_path(&state, *parent, name))
                    .collect()
            })
            .unwrap_or_default();
        let gone = std::iter::once(top).chain(others).flatten().collect();
        let (mut taken, mut left) = (Vec::new(), Vec::new());
        for (at, path, entry) in found {
            // A file with a hard link outside the subtree stays there: only
            // its names inside go (their records went with the subtree's).
            let outside = at != ino
                && state
                    .ignored
                    .get(&at)
                    .is_some_and(|node| node.names.iter().any(|(p, _)| !dirs.contains(p)));
            if outside {
                if matches!(entry.kind, PersistKind::File { .. })
                    && let Some(node) = state.ignored.get(&at)
                {
                    let names = node.names.iter().filter(|(p, _)| dirs.contains(p));
                    let paths = names.filter_map(|(p, name)| Self::child_path(&state, *p, name));
                    left.extend(paths.map(|path| (entry.data.clone(), path)));
                }
                if let Some(node) = state.ignored.get_mut(&at) {
                    let inside: Vec<INodeNo> = node
                        .names
                        .iter()
                        .filter(|(p, _)| dirs.contains(p))
                        .map(|(p, _)| *p)
                        .collect();
                    node.names.retain(|(p, _)| !dirs.contains(p));
                    for parent in inside {
                        state.detached.push((at, parent));
                    }
                }
                continue;
            }
            Self::unmark_locked(&mut state, at);
            state.kids.remove(&at);
            taken.push((path.unwrap_or_default(), entry));
        }
        Taken {
            entries: taken,
            gone,
            left,
            by_directory: false,
        }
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
        self.without_records(self.drop_gone_kids_first(dir, present))
    }

    /// [`Self::drop_gone_kids`], but the records of what is taken stay: see
    /// [`Taken`].
    pub fn drop_gone_kids_first(&self, dir: INodeNo, present: &HashSet<INodeNo>) -> Taken {
        let gone: Vec<INodeNo> = self
            .state()
            .kids
            .get(&dir)
            .into_iter()
            .flatten()
            .filter(|kid| !present.contains(kid))
            .copied()
            .collect();
        let mut taken = Taken::default();
        for kid in gone {
            // A file with hard links elsewhere only loses its names here.
            let mut state = self.state();
            if let Some(node) = state.ignored.get_mut(&kid)
                && node.names.iter().any(|(parent, _)| *parent != dir)
            {
                let here: Vec<OsString> = node
                    .names
                    .iter()
                    .filter(|(parent, _)| *parent == dir)
                    .map(|(_, name)| name.clone())
                    .collect();
                let data = match node.entry.kind {
                    PersistKind::File { .. } => Some(node.entry.data.clone()),
                    _ => None,
                };
                node.names.retain(|(parent, _)| *parent != dir);
                if let Some(kids) = state.kids.get_mut(&dir) {
                    kids.remove(&kid);
                }
                for name in here {
                    let path = Self::child_path(&state, dir, &name);
                    taken.left.extend(data.clone().zip(path.clone()));
                    Self::journal_del(&mut state, path);
                    state.detached.push((kid, dir));
                }
                continue;
            }
            drop(state);
            let below = self.take_subtree_first(kid);
            taken.entries.extend(below.entries);
            taken.gone.extend(below.gone);
            taken.left.extend(below.left);
        }
        taken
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
        // Unlinked but open: no record to update; with hard links, one per
        // name.
        let entry = node.entry.clone();
        let names = node.names.clone();
        for (parent, name) in names {
            let path = Self::child_path(&state, parent, &name);
            Self::journal_set(&mut state, path, &entry);
        }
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
            journal.set_ahead_as(&path, entry, false)?;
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

    /// The entries [`Self::set_perm`] would record for `perm`, one per name,
    /// with their paths; none when nothing changes in the index.
    fn perm_entries(state: &State, ino: INodeNo, perm: u16) -> Vec<(String, Persist)> {
        let Some(node) = state.ignored.get(&ino) else {
            return Vec::new();
        };
        let mut entry = node.entry.clone();
        match &mut entry.kind {
            PersistKind::File { executable } => *executable = perm & 0o111 != 0,
            PersistKind::Dir => {}
            PersistKind::Symlink => return Vec::new(),
        }
        if entry.perm == Some(perm) {
            return Vec::new();
        }
        entry.perm = Some(perm);
        node.names
            .iter()
            .filter_map(|(parent, name)| {
                Some((Self::child_path(state, *parent, name)?, entry.clone()))
            })
            .collect()
    }

    /// Writes the line of a chmod of the overlay entry `ino` before the mode
    /// changes; see [`Self::record_new`]. [`Self::set_perm`] then changes
    /// what jjfsd knows, and [`Self::unrecord_perm`] takes the line back.
    pub fn record_perm(&self, ino: INodeNo, perm: u16) -> io::Result<()> {
        let mut state = self.state();
        let entries = Self::perm_entries(&state, ino, perm);
        for (written, (path, entry)) in entries.iter().enumerate() {
            let Some(journal) = &mut state.journal else {
                return Ok(());
            };
            if let Err(error) = journal.set_ahead(path, entry) {
                // Names already written go back to the mode they had.
                drop(state);
                if written > 0 {
                    self.unrecord_perm(ino);
                }
                return Err(error);
            }
            state.index_lines += 1;
        }
        Ok(())
    }

    /// Takes back what [`Self::record_perm`] wrote: the entry as jjfsd still
    /// knows it is written again, at each of its names.
    pub fn unrecord_perm(&self, ino: INodeNo) {
        let mut state = self.state();
        let Some(node) = state.ignored.get(&ino) else {
            return;
        };
        let entry = node.entry.clone();
        let names = node.names.clone();
        for (parent, name) in names {
            let Some(path) = Self::child_path(&state, parent, &name) else {
                continue;
            };
            state.index_lines += 1;
            if let Some(journal) = &mut state.journal
                && let Err(error) = journal.set(&path, &entry)
            {
                tracing::warn!("cannot take back the mode of {path} in the overlay index: {error}");
            }
        }
    }

    /// Like [`Self::displace`], but only finds what is to be set aside: the
    /// lines are written (and the entry registered at its new place) by
    /// [`Self::prepare_move`], with the move's own. `from` is where the
    /// records of `ino` are.
    fn plan_displace(
        state: &State,
        ino: INodeNo,
        path: &str,
        from: Option<&str>,
    ) -> Option<(INodeNo, String)> {
        let &other = state.moving.get(path)?;
        if other == ino {
            return None;
        }
        // A `from` that is set aside itself (a rollback) names a partner only
        // if that one passed this test when the entry was set aside.
        let from = from.filter(|from| {
            is_aside(from) || state.partner_ignored.get(&ino).map(String::as_str) == Some(*from)
        });
        Some((other, aside_path(other.as_u64(), path, from)))
    }

    /// The entry that gives way when `mover` takes the name `name` in `dir`
    /// (see [`Self::displace`]), if a start could put it where `mover` came
    /// from: the caller asks the rules of now whether it is ignored there, and
    /// says so with [`Self::note_partner`].
    pub fn displaced_by(&self, mover: INodeNo, dir: INodeNo, name: &OsString) -> Option<Displaced> {
        let state = self.state();
        let path = Self::child_path(&state, dir, name)?;
        let other = *state.moving.get(&path)?;
        let (from_dir, from_name) = state.moving_from.get(&mover)?;
        let from = Self::child_path(&state, *from_dir, from_name)?;
        if other == mover {
            return None;
        }
        // What moves with no record of its own is a directory.
        let is_dir = state
            .ignored
            .get(&other)
            .is_none_or(|node| node.entry.kind == PersistKind::Dir);
        Some(Displaced {
            from_dir: *from_dir,
            from_name: from_name.clone(),
            from,
            is_dir,
        })
    }

    /// The path `mover`'s records are at, if the entry it displaces is ignored
    /// there, so that a start may put it there (see
    /// `overlay_index::recover_set_aside`).
    pub fn note_partner(&self, mover: INodeNo, ignored: Option<String>) {
        let mut state = self.state();
        match ignored {
            Some(path) => state.partner_ignored.insert(mover, path),
            None => state.partner_ignored.remove(&mover),
        };
    }

    /// How many answers of [`Self::note_partner`] are held.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn partners_noted(&self) -> usize {
        self.state().partner_ignored.len()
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
        let other = Self::plan_displace(state, ino, &new, old.as_deref());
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

    /// Makes room on the disk for the records of changes to the files at
    /// `paths`, two for each. Fails if there is none. Who else writes to the
    /// index uses it up, too.
    pub fn reserve_index_room<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a str>,
    ) -> io::Result<()> {
        let mut state = self.state();
        let Some(journal) = &mut state.journal else {
            return Ok(());
        };
        // An escaped byte takes two, and the rest of a line far less than this.
        let bytes = paths
            .into_iter()
            .map(|path| 2 * (2 * path.len() as u64 + 256));
        journal.reserve(bytes.sum())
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
            .is_some_and(|node| !node.attached() && !state.moving_paths.contains_key(&ino))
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

    /// Makes the rename `entry`, checked by the caller, in one append to the
    /// index before anything here changes. On an error everything is as before.
    /// If only records go, nothing is refused: a full disk has room for that.
    /// Returns the old path and the new one. A restart has to know that jj
    /// tracks what is at the paths `tracked` then (see [`Self::keep_tracked`]).
    ///
    /// The default jjfsd makes a rename in halves instead ([`Self::removed`],
    /// [`Self::record_move`], [`Self::move_ignored`]).
    pub(crate) fn rename_as(
        &self,
        entry: &RenamedEntry,
        tracked: &[String],
    ) -> io::Result<(String, String)> {
        let RenamedEntry {
            ino,
            is_dir,
            from,
            to,
            stays,
            replaced,
        } = entry;
        let mut guard = self.state();
        let state = &mut *guard;
        let no_place = || io::Error::other("a directory has no known place");
        let old = Self::child_path(state, from.0, &from.1).ok_or_else(no_place)?;
        let new = Self::child_path(state, to.0, &to.1).ok_or_else(no_place)?;
        let journal = state.journal.as_mut();
        let journal = journal.ok_or_else(|| io::Error::other("there is no index"))?;
        let is_ignored = state.ignored.contains_key(ino);
        // jj has no directories: one that is no longer ignored needs its record
        // only for what is in it.
        let ends = is_ignored && *is_dir && !*stays && !journal.holds_below(&old);
        if !ends && journal.holds_at_or_below(&old) {
            let mut lines = vec![Change::Mv(old.clone(), new.clone())];
            lines.extend(Self::marks_after(journal, &[(&old, &new)], tracked));
            journal.changes_ahead(&lines)?;
            state.index_lines += lines.len();
        } else {
            let gone = [(ends, &old), (journal.holds(&new), &new)];
            for (_, path) in gone.into_iter().filter(|(goes, _)| *goes) {
                Self::journal_rm(state, Some(path.clone()));
            }
        }

        let mut lost_a_kid = vec![from.0];
        if let Some(target) = replaced {
            if state.ignored.contains_key(target) {
                Self::drop_name(state, *target, to);
                lost_a_kid.push(to.0);
            }
            state.retained.remove_of(*target);
            state.retained_links.remove_of(*target);
        }
        Self::relocate(state, &[(entry, &old, &new)]);
        for dir in lost_a_kid {
            Self::forget_emptied(state, dir);
        }
        Self::settle_discards(state);
        drop(guard);
        if is_ignored && !*stays {
            self.unmark(*ino);
        }
        Ok((old, new))
    }

    /// Makes `one` and `other` change places, as [`Self::rename`] makes a
    /// rename: `other` comes from where `one` goes, and the other way round.
    /// Returns the path that `one` had, and the one that it has now.
    ///
    /// The append has up to three lines, and one for each of `tracked`. One of
    /// the two is set aside in between, under a path that names both places. So
    /// a start that finds only the first line or two puts everything back, or
    /// finishes the exchange.
    pub(crate) fn exchange_as(
        &self,
        one: &RenamedEntry,
        other: &RenamedEntry,
        tracked: &[String],
    ) -> io::Result<(String, String)> {
        let mut guard = self.state();
        let state = &mut *guard;
        let no_place = || io::Error::other("a directory has no known place");
        let old = Self::child_path(state, one.from.0, &one.from.1).ok_or_else(no_place)?;
        let new = Self::child_path(state, one.to.0, &one.to.1).ok_or_else(no_place)?;
        let journal = state.journal.as_mut();
        let journal = journal.ok_or_else(|| io::Error::other("there is no index"))?;
        // As in a rename.
        let ends = [(one, &old, &new), (other, &new, &old)].map(|(entry, from, to)| {
            let ends = state.ignored.contains_key(&entry.ino) && entry.is_dir && !entry.stays;
            (ends && !journal.holds_below(from)).then(|| to.clone())
        });
        let mv = |from: &str, to: &str| Change::Mv(from.to_owned(), to.to_owned());
        let mut lines = match [&old, &new].map(|path| journal.holds_at_or_below(path)) {
            [true, true] => {
                let aside = aside_path(one.ino.as_u64(), &old, Some(&new));
                vec![mv(&old, &aside), mv(&new, &old), mv(&aside, &new)]
            }
            [true, false] => vec![mv(&old, &new)],
            [false, true] => vec![mv(&new, &old)],
            [false, false] => Vec::new(),
        };
        if !lines.is_empty() {
            let moves = [(&*old, &*new), (&*new, &*old)];
            lines.extend(Self::marks_after(journal, &moves, tracked));
            journal.changes_ahead(&lines)?;
            state.index_lines += lines.len();
        }
        for path in ends.into_iter().flatten() {
            Self::journal_rm(state, Some(path));
        }

        let entries = [one, other];
        let leave = entries.map(|entry| state.ignored.contains_key(&entry.ino) && !entry.stays);
        Self::relocate(state, &[(one, &old, &new), (other, &new, &old)]);
        for dir in [one.from.0, one.to.0] {
            Self::forget_emptied(state, dir);
        }
        Self::settle_discards(state);
        drop(guard);
        for (entry, _) in entries.iter().zip(leave).filter(|(_, leaves)| *leaves) {
            self.unmark(entry.ino);
        }
        Ok((old, new))
    }

    /// Gives each entry its new name here, all at once. Its old path and its
    /// new one are with it.
    fn relocate(state: &mut State, moves: &[(&RenamedEntry, &str, &str)]) {
        let is_ignored =
            |state: &State, entry: &RenamedEntry| state.ignored.contains_key(&entry.ino);
        for (entry, ..) in moves {
            if is_ignored(state, entry) {
                Self::drop_name(state, entry.ino, &entry.from);
            }
        }
        let mut asks = false;
        for (entry, ..) in moves {
            let to = &entry.to;
            if let Some(node) = state.ignored.get_mut(&entry.ino) {
                node.names.push(to.clone());
                state.kids.entry(to.0).or_default().insert(entry.ino);
            }
            if entry.is_dir {
                state.dirs.entry(entry.ino).or_default().link = Some(to.clone());
                // Everything below it has a new path.
                state.chains.clear();
                asks |= !is_ignored(state, entry);
            }
        }
        Self::relocate_retained(state, moves);
        if asks {
            // What is in it may be ignored differently there.
            Self::ask(state);
        }
    }

    /// Notes for each changed file and symlink that has moved where it is now.
    fn relocate_retained(state: &mut State, moves: &[(&RenamedEntry, &str, &str)]) {
        // Nothing says which records are below a directory, so all are looked
        // at, but not for a file: there is one for each that has changed.
        let all = moves.iter().any(|(entry, ..)| entry.is_dir);
        // Where the file or symlink `kept`, which was at `path`, is now.
        let moved = |path: &str, kept: INodeNo| {
            moves.iter().find_map(|(entry, old, new)| {
                if !entry.is_dir {
                    return (kept == entry.ino).then(|| (*new).to_owned());
                }
                let rest = path.strip_prefix(old)?.strip_prefix('/')?;
                Some(format!("{new}/{rest}"))
            })
        };
        let own = |keys: &dyn Fn(INodeNo) -> Vec<Arc<str>>| {
            let inodes = moves.iter().map(|(entry, ..)| entry.ino);
            inodes.flat_map(keys).collect::<Vec<_>>()
        };

        let files = &mut state.retained;
        let keys = if all {
            files.iter().map(|(data, _)| data.into()).collect()
        } else {
            own(&|ino| files.keys_of(ino))
        };
        for data in keys {
            if let Some((kept, (path, _))) = files.get(&data)
                && let Some(there) = moved(path, kept)
                && let Some((path, _)) = files.get_mut(&data)
            {
                *path = there;
            }
        }

        let links = &mut state.retained_links;
        let keys = if all {
            links.iter().map(|(path, _)| path.into()).collect()
        } else {
            own(&|ino| links.keys_of(ino))
        };
        // All go first: two may change places.
        let mut arrive = Vec::new();
        for path in keys {
            if let Some((kept, _)) = links.get(&path)
                && let Some(there) = moved(&path, kept)
                && let Some((_, link)) = links.remove(&path)
            {
                arrive.push((there, kept, link));
            }
        }
        for (there, kept, link) in arrive {
            links.insert(&there, kept, link);
        }
    }

    /// Takes the name `(dir, name)` from the overlay entry `ino`.
    fn drop_name(state: &mut State, ino: INodeNo, (dir, name): &(INodeNo, OsString)) {
        let Some(node) = state.ignored.get_mut(&ino) else {
            return;
        };
        if let Some(index) = node.names.iter().position(|(d, n)| d == dir && n == name) {
            node.names.remove(index);
        }
        if !node.has_name_in(*dir)
            && let Some(kids) = state.kids.get_mut(dir)
        {
            kids.remove(&ino);
        }
    }

    /// `dir` has lost an overlay entry. A directory that stopped being one
    /// itself kept its record for those below it; with the last of them gone,
    /// so is the record, or a restart brings the directory back as ignored.
    fn forget_emptied(state: &mut State, dir: INodeNo) {
        let emptied = dir != INodeNo::ROOT
            && !state.ignored.contains_key(&dir)
            && state.kids.get(&dir).is_none_or(|kids| kids.is_empty());
        if emptied
            && let Some(path) = Self::chain_to_root(state, dir)
                .and_then(|chain| chain.last().map(|(path, _)| path.clone()))
            && Self::holds_record(state, &path)
        {
            Self::journal_rm(state, Some(path));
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
        // The rename's first half took the name it had (`removed`); a file
        // with hard links keeps its other names.
        node.names.push((parent, name.clone()));
        let old_path = Self::take_moving(&mut state, ino);
        state.kids.entry(parent).or_default().insert(ino);
        let Some(path) = Self::child_path(&state, parent, &name) else {
            tracing::warn!("an ignored entry has no known path; it will not survive a restart");
            return Vec::new();
        };
        if let Some(prepared) = state.prepared.remove(&ino) {
            // The lines were written before the move.
            if let Some((_, aside)) = &prepared.other {
                Self::move_retained_links(&mut state, &path, aside);
            }
            return prepared
                .other
                .map(|(_, aside)| (path, aside))
                .into_iter()
                .collect();
        }
        let displaced = Self::displace(&mut state, ino, &path, old_path.as_deref());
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
    /// entries follow too. `from` is where the records of `ino` are.
    fn displace(
        state: &mut State,
        ino: INodeNo,
        path: &str,
        from: Option<&str>,
    ) -> Vec<(String, String)> {
        let Some((other, aside)) = Self::plan_displace(state, ino, path, from) else {
            return Vec::new();
        };
        state.index_lines += 1;
        if let Some(journal) = &mut state.journal
            && let Err(error) = journal.mv(path, &aside)
        {
            tracing::warn!("cannot record the move of {path} in the overlay index: {error}");
        }
        Self::move_retained_links(state, path, &aside);
        Self::register_moving(state, other, aside.clone());
        vec![(path.to_owned(), aside)]
    }

    fn unmark_locked(state: &mut State, ino: INodeNo) {
        if let Some(node) = state.ignored.remove(&ino) {
            for (parent, _) in node.names {
                if let Some(kids) = state.kids.get_mut(&parent) {
                    kids.remove(&ino);
                }
            }
        }
    }

    /// Makes `ino` alone a normal entry: what is below it is classified on
    /// its own at the next snapshot. A directory with overlay entries below
    /// it keeps its index record, which restores it; so does a file, until the
    /// checkout retires it; any other entry leaves the index.
    ///
    /// Returns `false` when the entry is [held](Self::hold): it stays an
    /// overlay entry (hidden, bytes on disk) and the change waits for the
    /// last release, which announces it; the next snapshot's re-evaluation
    /// then makes it a normal entry with a generation of its own.
    pub fn unmark(&self, ino: INodeNo) -> bool {
        let mut state = self.state();
        let Some(node) = state.ignored.get(&ino) else {
            return true;
        };
        if state.held.contains(&ino) {
            state.deferred.insert(ino);
            state.promotion_deferred.insert(ino);
            state.reclassify = true;
            return false;
        }
        // A file with hard links never becomes a normal entry whole: its
        // visible names split off first (see `reclassify`), so nothing is
        // promoted while another name is ignored.
        if node.names.len() > 1 {
            state.reclassify = true;
            return true;
        }
        let Some((parent, name)) = node.names.first().cloned() else {
            Self::unmark_locked(&mut state, ino);
            return true;
        };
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
                    let data = record.data.clone();
                    state.retained.insert(&data, ino, (path, record));
                }
                // A symlink's record stays the same way, by its path.
                (Some(path), Some(record)) if record.kind == PersistKind::Symlink => {
                    state.retained_links.insert(&path, ino, (record, None));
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
        true
    }

    /// The kernel may read and write the overlay file `ino` directly from
    /// now until [`Self::release_hold`] (FUSE passthrough): `true` if it may,
    /// `false` for anything else (not an overlay file, or a rule file, whose
    /// writes the classifier must see).
    ///
    /// Those writes bypass jjfsd, so a held file must stay what it is: an
    /// overlay entry, which no snapshot reads, pins or uploads and no
    /// checkout retires. Every transition out of it ([`Self::unmark`]) waits,
    /// and nothing may rename it to a rule file (`is_held`). A write is never
    /// lost; at worst the file is hidden from a snapshot until its handle
    /// closes.
    pub fn hold(&self, ino: INodeNo) -> bool {
        let mut state = self.state();
        let holdable = state.ignored.get(&ino).is_some_and(|node| {
            matches!(node.entry.kind, PersistKind::File { .. })
                && node.names.iter().all(|(_, name)| name != GITIGNORE_NAME)
        });
        if holdable {
            state.held.insert(ino);
        }
        holdable
    }

    /// Whether the kernel may write to `ino` directly (see [`Self::hold`]).
    pub fn is_held(&self, ino: INodeNo) -> bool {
        self.state().held.contains(&ino)
    }

    /// Whether the promotion of the held file `ino` to a normal entry is
    /// waiting for its last release (see [`Self::unmark`]). A waiting split
    /// of one of its other names does not count: `ino` itself stays an
    /// overlay entry then.
    pub fn is_promotion_deferred(&self, ino: INodeNo) -> bool {
        self.state().promotion_deferred.contains(&ino)
    }

    /// The last handle of `ino` is released: nothing writes behind jjfsd's
    /// back any more. Returns whether a class change waited for this, which
    /// the caller announces (a mutation, so a snapshot runs).
    ///
    /// The mutation alone would not last until that snapshot: a walk that does
    /// not re-evaluate, as the count at a stop, finds nothing and retires it.
    /// So the change is also a reason for [`Self::examination_due`], unless
    /// the file has lost its last name and is no change to anything.
    pub fn release_hold(&self, ino: INodeNo) -> bool {
        let mut state = self.state();
        state.held.remove(&ino);
        // `promotion_deferred` stays: the file is an overlay entry until the
        // next snapshot promotes it, and the checkout of the snapshot that
        // held its deletion back must still skip it. `reclassify` drops the
        // names that no handle holds any more.
        let waited = state.deferred.remove(&ino);
        if waited && !state.orphans.contains(&ino) {
            Self::ask(&mut state);
        }
        waited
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
        state.held.remove(&ino);
        state.deferred.remove(&ino);
        state.promotion_deferred.remove(&ino);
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
        self.look_at_rules_above(dir);
        let (base, base_version, known, path) = {
            let state = self.state();
            if state.ignored.contains_key(&dir) {
                return Verdict::Ignored;
            }
            let Some(path) = Self::chain_to_root(&state, dir) else {
                return Verdict::Doubt;
            };
            let dir_path = path.last().map_or("", |(path, _)| path.as_str());
            if state.ignores_reserved
                && dir_path
                    .split('/')
                    .chain([name])
                    .any(|part| RESERVED_NAMES.contains(&part))
            {
                return Verdict::Ignored;
            }
            if let Some(chain) = Self::cached(&state, dir, &path) {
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

    /// [`Self::reclassify`] for a file or symlink with hard links: each name
    /// is evaluated on its own, and a name no longer ignored is split off
    /// (see [`Self::take_splits`]). When none stays ignored, the first stays
    /// on the inode, which is promoted once it is alone. `Some(true)` when a
    /// split was queued, `None` in doubt.
    fn reclassify_links(
        &self,
        ino: INodeNo,
        reader: CleanReader<'_>,
        tracked: &dyn Fn(&str) -> Option<bool>,
    ) -> Option<bool> {
        let names = self
            .state()
            .ignored
            .get(&ino)
            .map(|node| node.names.clone())
            .unwrap_or_default();
        let mut ignored = false;
        let mut doubt = false;
        let mut visible = Vec::new();
        for (parent, name) in names {
            if self.state().ignored.contains_key(&parent) {
                ignored = true;
                continue;
            }
            let Some(text) = name.to_str() else {
                doubt = true;
                continue;
            };
            let path = Self::child_path(&self.state(), parent, &name);
            let verdict = match path.as_deref().map(tracked) {
                Some(Some(true)) => Verdict::NotIgnored,
                Some(Some(false)) => self.verdict(parent, text, false, reader),
                _ => Verdict::Doubt,
            };
            match verdict {
                Verdict::Ignored => ignored = true,
                Verdict::Doubt => doubt = true,
                Verdict::NotIgnored => visible.push((parent, name)),
            }
        }
        let mut state = self.state();
        if !ignored && !doubt && !visible.is_empty() {
            visible.remove(0);
        }
        let mut queued = false;
        for (parent, name) in visible {
            let split = Split { ino, parent, name };
            if !state.splits.contains(&split) {
                state.splits.push(split);
                queued = true;
            }
        }
        if queued {
            // The split runs in the snapshot; until it did, this asks again.
            state.reclassify = true;
        }
        (!doubt).then_some(queued)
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
        let tracked = &|path: &str| {
            if self.is_reserved(path) {
                Some(false)
            } else if self.was_reported_as_file(path) {
                // Not the tree's yet, but jj has it.
                Some(true)
            } else {
                tracked(path)
            }
        };
        let asked = self.state().asked;
        let mut work: Vec<INodeNo> = {
            let mut state = self.state();
            state.reclassify = false;
            // A promotion that waited for a handle that closed since is done
            // (or dropped) by this pass; one still held is added again below.
            let held = std::mem::take(&mut state.held);
            state.promotion_deferred.retain(|ino| held.contains(ino));
            state.held = held;
            let any_marked = state.reported.all_that_came_along().next().is_some();
            // A file or symlink that the index marks as tracked, in a
            // directory that is ignored: a restart brings it back as an entry
            // of the overlay, also if it was a change.
            let is_marked = |node: &IgnoredNode| {
                any_marked
                    && node.entry.kind != PersistKind::Dir
                    && node.names.iter().any(|(parent, name)| {
                        let path = Self::child_path(&state, *parent, name);
                        path.is_some_and(|path| state.reported.came_along(&path))
                    })
            };
            state
                .ignored
                .iter()
                .filter(|(_, node)| {
                    node.names
                        .iter()
                        .any(|(parent, _)| !state.ignored.contains_key(parent))
                        || is_marked(node)
                })
                .map(|(ino, _)| *ino)
                .collect()
        };
        let mut changed = false;
        let mut doubt = false;
        let mut kept_records: Vec<(INodeNo, INodeNo, OsString)> = Vec::new();
        let mut emptied: Vec<INodeNo> = Vec::new();
        while let Some(ino) = work.pop() {
            if self.name_count(ino) > 1 {
                match self.reclassify_links(ino, reader, tracked) {
                    Some(split) => changed |= split,
                    None => doubt = true,
                }
                continue;
            }
            let node = {
                let state = self.state();
                state.ignored.get(&ino).and_then(|node| {
                    let (parent, name) = node.names.first()?;
                    // Records the index holds for further names of this file
                    // that no restart has linked yet: it is not promoted
                    // while they wait, or their bytes would go with it.
                    let waiting = matches!(node.entry.kind, PersistKind::File { .. })
                        && state
                            .journal
                            .as_ref()
                            .is_some_and(|journal| journal.bytes_file_refs(&node.entry.data) > 1);
                    Some((
                        *parent,
                        name.to_str().map(str::to_owned),
                        node.entry.kind == PersistKind::Dir,
                        waiting,
                    ))
                })
            };
            let Some((parent, name, is_dir, waiting)) = node else {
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
                Verdict::NotIgnored if waiting => doubt = true,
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
                    if !self.unmark(ino) {
                        // A passthrough handle is open: it waits, which is no
                        // doubt. `unmark` keeps the re-evaluation pending.
                        continue;
                    }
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
        // A split comes after this pass, and can fail: the pass after it
        // decides. One that waits for a handle is announced at its release.
        let split_due = state
            .splits
            .iter()
            .any(|split| !state.held.contains(&split.ino));
        if !doubt && !split_due {
            state.decided = asked;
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
        let (cas, workspace) = crate::overlay::jj_daemon(context).ok()?;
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
pub fn tracks_new(base_kind: Option<core_vfs::core_vfs::types::FileType>, is_dir: bool) -> bool {
    match base_kind {
        None => false,
        Some(_) if is_dir => true,
        Some(kind) => kind != core_vfs::core_vfs::types::FileType::Directory,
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
    let listing = |at: &str, tree: &crate::cas::TreeId| overlay.tree_listing(context, at, tree);
    tree_tracks(&listing, &overlay.root_tree_id(), "", path, is_dir)
}

/// Every name of a tree at a path, or `None` if it is not known whole.
pub type Listings<'a> =
    &'a dyn Fn(&str, &crate::cas::TreeId) -> Option<Arc<crate::overlay::TreeListing>>;

/// The tree of the directory at `path`, which is `root`, at `root_path`, or
/// below it. The inner `None` if there is no directory there, the outer one in
/// doubt.
fn subtree_at(
    listing: Listings<'_>,
    root: crate::cas::TreeId,
    root_path: &str,
    path: &str,
) -> Option<Option<crate::cas::TreeId>> {
    let mut tree = root;
    let mut at = root_path.to_owned();
    let below = path[root_path.len()..].split('/');
    for part in below.filter(|part| !part.is_empty()) {
        let Some(Some(sub)) = listing(&at, &tree)?.get(part).cloned() else {
            return Some(None);
        };
        tree = sub;
        at = format!("{at}/{part}");
    }
    Some(Some(tree))
}

/// Like [`base_tracks`], for `path` relative to the tree `root`, which sits at
/// `root_path` in the mount, with the trees that `listing` knows.
pub fn tree_tracks(
    listing: Listings<'_>,
    root: &crate::cas::TreeId,
    root_path: &str,
    path: &str,
    is_dir: bool,
) -> Option<bool> {
    let mut tree = root.clone();
    let mut at = root_path.to_owned();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        let names = listing(&at, &tree)?;
        let entry = names.get(part);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Where no snapshot has reported anything.
    impl Classifier {
        fn record_change(&self, path: &str, entry: &Persist, ino: INodeNo) -> io::Result<()> {
            self.record_change_as(path, entry, ino, false)
        }

        fn record_changed_link(&self, path: &str, entry: &Persist, ino: INodeNo) -> io::Result<()> {
            self.record_changed_link_as(path, entry, ino, false)
        }

        fn rename(&self, entry: &RenamedEntry) -> io::Result<(String, String)> {
            self.rename_as(entry, &[])
        }

        fn exchange(
            &self,
            one: &RenamedEntry,
            other: &RenamedEntry,
        ) -> io::Result<(String, String)> {
            self.exchange_as(one, other, &[])
        }
    }

    fn file(data: &str) -> Persist {
        Persist {
            kind: PersistKind::File { executable: false },
            data: data.to_owned(),
            perm: Some(0o644),
        }
    }

    /// A classifier whose journal is at `<dir>/index`, with the directory
    /// `d` (inode 2) at the root.
    fn classifier(dir: &std::path::Path) -> Classifier {
        let classifier = Classifier::new();
        let path = dir.join("index");
        classifier.set_journal(Journal::open(&path, BTreeMap::new()).unwrap());
        classifier.set_index_path(path);
        classifier.link_dir(INodeNo::new(2), INodeNo::ROOT, "d".into());
        classifier
    }

    /// Without a change nothing may be matched again: that costs every create.
    #[test]
    fn a_compaction_marks_only_the_file_that_had_the_mark() {
        for (written, marked) in [("1", true), ("2", false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("index");
            let entries = BTreeMap::from([("a".to_owned(), file("1"))]);
            let tracked = ["a".to_owned()].into();
            crate::overlay_index::rewrite_with(&path, &entries, &tracked).unwrap();
            let classifier = Classifier::new();
            classifier.set_index_path(path.clone());
            classifier.set_compaction_slack(0);
            classifier.set_journal(Journal::open_with(&path, entries, tracked).unwrap());
            classifier.keep_tracked("a").unwrap();
            classifier.keep_tracked("a").unwrap();
            let pending = BTreeMap::from([("a".to_owned(), file(written))]);
            classifier.compact_index(pending, false);
            let text = std::fs::read_to_string(&path).unwrap();
            assert_eq!(text.contains("tracked\ta\t"), marked, "{text}");
            assert!(text.lines().count() == 2, "{text}");
        }
    }

    #[test]
    fn a_lent_rule_file_has_a_new_version_for_each_change_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rules");
        fs::write(&path, "*.a").unwrap();
        let cell = RuleCell::new();
        cell.set(RuleBytes::Lent(path.clone()));
        let read = |cell: &RuleCell| match cell.read(&|_, _| None) {
            RuleSource::Bytes(bytes) => String::from_utf8(bytes).unwrap(),
            _ => panic!("unknown"),
        };
        assert_eq!(read(&cell), "*.a");
        assert!(!cell.take_changed_unseen(), "it was read just now");
        let first = cell.version();
        cell.look();
        assert_eq!(cell.version(), first);
        // There and back, with a use of the rules in between.
        fs::write(&path, "*.b").unwrap();
        assert_eq!(read(&cell), "*.b");
        let second = cell.version();
        assert_ne!(second, first);
        fs::write(&path, "*.a").unwrap();
        cell.look();
        assert!(![first, second].contains(&cell.version()));
        assert!(cell.take_changed_unseen());
        assert!(!cell.take_changed_unseen());
        // jjfsd's own write says so itself.
        fs::write(&path, "*.c").unwrap();
        cell.touch();
        assert!(!cell.take_changed_unseen());
        assert_eq!(read(&cell), "*.c");
        // What was stored before the bytes went elsewhere is a change.
        cell.set(RuleBytes::Gone);
        assert!(cell.take_changed_unseen());
        assert!(!cell.take_changed_unseen());
    }

    #[test]
    fn taking_a_file_with_two_names_in_one_directory_drops_both_records() {
        let dir = tempfile::tempdir().unwrap();
        let classifier = classifier(dir.path());
        let (d, x) = (INodeNo::new(2), INodeNo::new(3));
        classifier.mark_ignored(x, d, "a".into(), file("1"));
        classifier.add_link(x, d, "b".into());
        assert_eq!(classifier.name_count(x), 2);
        // Both names leave the directory behind the classifier's back.
        let taken = classifier.drop_gone_kids(d, &HashSet::new());
        assert_eq!(taken.len(), 1);
        let records = crate::overlay_index::load(&dir.path().join("index")).unwrap();
        assert!(records.is_empty(), "{records:?}");
    }

    #[test]
    fn a_name_taken_by_the_tree_leaves_the_others_and_their_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let classifier = classifier(dir.path());
        let (d, x) = (INodeNo::new(2), INodeNo::new(3));
        classifier.mark_ignored(x, d, "a".into(), file("1"));
        classifier.add_link(x, INodeNo::ROOT, "b".into());
        assert!(classifier.take_name(x, d, OsStr::new("a")).is_empty());
        assert_eq!(classifier.first_name(x), Some((INodeNo::ROOT, "b".into())));
        let records = crate::overlay_index::load(&dir.path().join("index")).unwrap();
        assert_eq!(records.keys().collect::<Vec<_>>(), ["b"]);
        assert_eq!(classifier.bytes_file_refs("1"), 1);
    }

    #[test]
    fn a_file_linked_from_outside_a_taken_directory_stays() {
        let dir = tempfile::tempdir().unwrap();
        let classifier = classifier(dir.path());
        let (d, x) = (INodeNo::new(2), INodeNo::new(3));
        classifier.restore_ignored(
            d,
            INodeNo::ROOT,
            "d".into(),
            Persist {
                kind: PersistKind::Dir,
                data: String::new(),
                perm: None,
            },
        );
        classifier.mark_ignored(x, d, "a".into(), file("1"));
        classifier.add_link(x, INodeNo::ROOT, "b".into());
        let taken = classifier.take_subtree(d);
        assert_eq!(taken.len(), 1, "only the directory: {taken:?}");
        assert!(classifier.is_ignored_node(x));
        assert_eq!(classifier.take_detached(), [(x, d)]);
        let records = crate::overlay_index::load(&dir.path().join("index")).unwrap();
        assert_eq!(records.keys().collect::<Vec<_>>(), ["b"]);
    }

    /// What is known of an inode halfway through a rename goes with it.
    #[test]
    fn an_inode_that_a_failed_rename_left_is_dropped_whole() {
        let classifier = Classifier::new();
        let mut state = classifier.state();
        let (stale, next) = (INodeNo::new(3), INodeNo::new(4));
        for ino in [stale, next] {
            state.moving_from.insert(ino, (INodeNo::ROOT, "a".into()));
            Classifier::register_moving(&mut state, ino, "a".to_owned());
        }
        assert_eq!(state.moving_paths.keys().collect::<Vec<_>>(), [&next]);
        assert_eq!(state.moving_from.keys().collect::<Vec<_>>(), [&next]);
    }

    fn link(target: &str) -> Persist {
        Persist {
            kind: PersistKind::Symlink,
            data: target.to_owned(),
            perm: None,
        }
    }

    /// `from` and `to` are names, `d/` those in the directory `d`.
    fn renamed(ino: INodeNo, is_dir: bool, from: &str, to: &str) -> RenamedEntry {
        let place = |path: &str| match path.strip_prefix("d/") {
            Some(name) => (INodeNo::new(2), name.into()),
            None => (INodeNo::ROOT, path.into()),
        };
        RenamedEntry {
            ino,
            is_dir,
            from: place(from),
            to: place(to),
            stays: false,
            replaced: None,
        }
    }

    /// Where the changed files and symlinks are, by the data of their records.
    fn places(classifier: &Classifier) -> Vec<(String, String)> {
        let state = classifier.state();
        let files = state.retained.iter();
        let files = files.map(|(data, (path, _))| (data.to_owned(), path.clone()));
        let links = state.retained_links.iter();
        let links = links.map(|(path, (entry, _))| (entry.data.clone(), path.to_owned()));
        files.chain(links).collect()
    }

    /// Changed files `d/a` (3, data 1) and `d/b` (4, data 2), and symlinks
    /// `d/l` (5, to x) and `d/m` (6, to y).
    fn changed_entries(classifier: &Classifier) {
        for (ino, path, data) in [(3, "d/a", "1"), (4, "d/b", "2")] {
            let ino = INodeNo::new(ino);
            classifier.record_change(path, &file(data), ino).unwrap();
        }
        for (ino, path, target) in [(5, "d/l", "x"), (6, "d/m", "y")] {
            let ino = INodeNo::new(ino);
            let entry = link(target);
            classifier.record_changed_link(path, &entry, ino).unwrap();
        }
    }

    fn assert_places(classifier: &Classifier, expected: [(&str, &str); 4]) {
        let expected = expected.map(|(data, path)| (data.to_owned(), path.to_owned()));
        assert_eq!(places(classifier), expected);
    }

    #[test]
    fn a_rename_moves_the_records_of_its_own_inode() {
        let dir = tempfile::tempdir().unwrap();
        let classifier = classifier(dir.path());
        changed_entries(&classifier);
        let rename = |ino, is_dir, from: &str, to: &str| {
            let entry = renamed(INodeNo::new(ino), is_dir, from, to);
            classifier.rename(&entry).unwrap();
        };

        rename(3, false, "d/a", "c");
        rename(5, false, "d/l", "k");
        assert_places(
            &classifier,
            [("1", "c"), ("2", "d/b"), ("y", "d/m"), ("x", "k")],
        );
        // With a directory goes what is below it, whatever its inode.
        rename(2, true, "d", "e");
        assert_places(
            &classifier,
            [("1", "c"), ("2", "e/b"), ("y", "e/m"), ("x", "k")],
        );
    }

    #[test]
    fn an_exchange_swaps_the_records_of_both_inodes() {
        let dir = tempfile::tempdir().unwrap();
        let classifier = classifier(dir.path());
        changed_entries(&classifier);
        let exchange = |[(one, from), (other, to)]: [(u64, &str); 2]| {
            let one = renamed(INodeNo::new(one), false, from, to);
            let other = renamed(INodeNo::new(other), false, to, from);
            classifier.exchange(&one, &other).unwrap();
        };
        exchange([(3, "d/a"), (4, "d/b")]);
        exchange([(5, "d/l"), (6, "d/m")]);
        assert_places(
            &classifier,
            [("1", "d/b"), ("2", "d/a"), ("y", "d/l"), ("x", "d/m")],
        );
    }

    #[test]
    fn a_rename_over_a_changed_file_drops_the_records_of_that_one() {
        let dir = tempfile::tempdir().unwrap();
        let classifier = classifier(dir.path());
        changed_entries(&classifier);
        for (ino, from, to, over) in [(3, "d/a", "d/b", 4), (5, "d/l", "d/m", 6)] {
            let mut entry = renamed(INodeNo::new(ino), false, from, to);
            entry.replaced = Some(INodeNo::new(over));
            classifier.rename(&entry).unwrap();
        }
        let expected = [("1", "d/b"), ("x", "d/m")];
        let expected = expected.map(|(data, path)| (data.to_owned(), path.to_owned()));
        assert_eq!(places(&classifier), expected);
    }

    /// A clean file has no record that would take the place of the link's. If
    /// that one is kept, the next compaction writes it into the index again.
    #[test]
    fn a_rename_of_a_clean_file_over_a_changed_link_drops_the_record_of_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let classifier = classifier(dir.path());
        changed_entries(&classifier);
        let mut entry = renamed(INodeNo::new(9), false, "clean", "d/l");
        entry.replaced = Some(INodeNo::new(5));
        classifier.rename(&entry).unwrap();
        let expected = [("1", "d/a"), ("2", "d/b"), ("y", "d/m")];
        let expected = expected.map(|(data, path)| (data.to_owned(), path.to_owned()));
        assert_eq!(places(&classifier), expected);
    }

    /// Nothing may bring back what another entry has taken the name of.
    #[test]
    fn a_replaced_name_ends_the_records_of_its_inode() {
        let dir = tempfile::tempdir().unwrap();
        let classifier = classifier(dir.path());
        changed_entries(&classifier);
        let parent = INodeNo::new(2);
        for (name, old) in [("a", 3), ("l", 5)] {
            classifier.name_replaced(parent, &name.into(), INodeNo::new(old), false, false);
        }
        let expected = [("2", "d/b"), ("y", "d/m")];
        let expected = expected.map(|(data, path)| (data.to_owned(), path.to_owned()));
        assert_eq!(places(&classifier), expected);
        let left = crate::overlay_index::load(&dir.path().join("index")).unwrap();
        assert!(left.keys().eq(["d/b", "d/m"]), "{left:?}");
    }

    /// A removal and a rename look for the records of their inode. With a
    /// search through all records, 100 times as many take about 100 times as
    /// long.
    #[test]
    fn a_change_costs_the_same_with_many_changed_files() {
        const FEW: u64 = 200;
        const MANY: u64 = 100 * FEW;
        // The shortest of some runs: other programs only add to it.
        let time = |count: u64| {
            let dir = tempfile::tempdir().unwrap();
            let classifier = classifier(dir.path());
            for ino in 10..10 + count {
                let (path, data) = (format!("d/{ino}"), ino.to_string());
                classifier.retain_record(&path, &file(&data), INodeNo::new(ino));
                let state = &mut *classifier.state();
                let ino = INodeNo::new(ino + MANY);
                state.retained_links.insert(&path, ino, (link("x"), None));
            }
            let run = || {
                let start = std::time::Instant::now();
                for turn in 0..50 {
                    let ino = INodeNo::new(3);
                    let (from, to) = [("a", "b"), ("b", "a")][turn % 2];
                    classifier.rename(&renamed(ino, false, from, to)).unwrap();
                    classifier.name_replaced(INodeNo::ROOT, &to.into(), ino, false, false);
                }
                start.elapsed()
            };
            (0..10).map(|_| run()).min().unwrap()
        };
        let (few, many) = (time(FEW), time(MANY));
        assert!(many < few * 10, "{few:?} with few, {many:?} with many");
    }
}
