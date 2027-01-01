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

//! The per-workspace dirty state. Owner: package A6.
//!
//! * Every mutation takes the next value of the workspace's `gen` counter
//!   ([`Overlay::record_mutation`]). The counter starts at 0, so the first
//!   mutation gets 1, and it never goes back. A later write-ahead log can reuse
//!   it unchanged as its record sequence number.
//! * Entry changes are recorded in the nodes that own them, not in the overlay:
//!   each `JjDirectory` keeps, per changed name, the generation of its last
//!   change and what its base tree had there; dirty files and local symlinks
//!   carry their own generation (`JjFileState::Dirty`,
//!   `JjSymlinkState::Local`). Core's backend methods never learn their own
//!   inode number, so a side table keyed by inode could not be written from
//!   them.
//! * This part is about jjfsd-legacy. The default jjfsd keeps written bytes in
//!   `<state dir>/overlay/data`, with a record in the overlay index, and shows
//!   them again after a crash.
//! * Written bytes live in staging files under `<state dir>/staging`; a crash
//!   before a snapshot loses them from the workspace. [`Overlay::new`] never
//!   deletes what a previous run left: it moves it, with the `manifest` and
//!   `origins` files that name the staging files' paths (see `manifest`), to
//!   `<state dir>/lost-<unix seconds>/` and logs the path, so a user can still
//!   put the changes back by hand. `<state dir>/overlay` ([`OVERLAY_DIR_NAME`],
//!   reserved for ignored files) is never moved.
//! * One jjfsd per state directory: [`Overlay::new`] takes an exclusive `flock`
//!   on `<state dir>/lock`, held as long as the overlay lives, and a second
//!   instance fails instead of moving the live one's files away.
//! * `dirty_announced`: on a mutation, if the flag is false, raise the
//!   [`DirtySignal`] and set it. The snapshot walk clears it at its start
//!   ([`Overlay::begin_snapshot`]), under the same mutex that assigns `gen`, so
//!   no wake-up is lost.
//! * Lock order: the inode store lock, then this overlay's mutex. Every
//!   mutation runs inside a backend call that vfs_core makes with the store
//!   locked, and the snapshot walk holds `lock_all`, so no mutation runs while
//!   the walk reads the counter.
//! * `clean_through`: the generation through which a checkout retired every
//!   change, so a counter still at that value means nothing changed since and a
//!   snapshot can skip its walk. It starts at 0 (a new overlay has no change),
//!   a checkout clears it before it changes anything and sets it once it
//!   succeeded, so a failed checkout leaves it unknown. A walk that finds
//!   nothing sets it too.
//! * Ignored entries (build outputs) are not dirty state:
//!   [`Overlay::classifier`] decides at create time (see `classify`). Their
//!   bytes live in `<state dir>/overlay/data` and every entry is recorded in
//!   `<state dir>/overlay/index` before its create returns (see
//!   `overlay_index`). [`Overlay::new`] replays the index; each directory
//!   hydration adds the entries below it back, their parent marks them as
//!   overlay entries, and the next snapshot re-evaluates them against the rules
//!   of the tree it restarted on. Bytes that cannot come back (the tree has an
//!   entry there, the directory is gone, no record names the file) are moved to
//!   `lost-`, never deleted; a record with no bytes file names nothing and is
//!   dropped.
//! * Hard links come back as one inode: records that name one bytes file are
//!   the names of one file. A hydration makes the inode at the first such name
//!   it meets and defers the others, which `backends::snapshot::restore_links`
//!   links under the store lock: at the start, before anything is served (it
//!   hydrates their directories), and at later snapshots for those whose
//!   directory could not be read yet. No bytes file a record names is ever
//!   deleted or set aside.
//! * Unlinked files that are still open keep their staging file. Their inodes
//!   are queued as orphans and their staging files deleted by the next snapshot
//!   or checkout that finds them closed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::types::INodeNo;

use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::PageTokens;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::classify::Arrival;
use crate::classify::ClaimedBytes;
use crate::classify::Classifier;
use crate::classify::Listings;
use crate::classify::RenamedEntry;
use crate::classify::Taken;
use crate::classify::Verdict;
use crate::content::HoldSlots;
use crate::control::DirtySignal;
use crate::manifest;
use crate::nodes::Reachable;
use crate::overlay_index;
use crate::overlay_index::Journal;
use crate::overlay_index::Persist;
use crate::overlay_index::PersistKind;
use crate::settling::NextStart;

/// What the snapshot walk reads at its start, atomically.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SnapshotStart {
    /// The `gen` counter: every mutation so far has a generation at most
    /// this value, every later one a higher value.
    pub snapshot_gen: u64,
    /// The root tree the dirty entries sit on.
    pub base_root_tree_id: TreeId,
}

struct OverlayState {
    generation: u64,
    dirty_announced: bool,
    /// How many snapshots have begun.
    snapshots_begun: u64,
    root_tree_id: TreeId,
    orphans: BTreeSet<INodeNo>,
    /// Per file, the generation it had when a snapshot pinned it and the id
    /// the upload returned. Checkout uses it to tell a file committed as it is
    /// from one that a checkout gives other content.
    uploads: HashMap<INodeNo, (u64, FileId)>,
    /// See the module documentation; `None` while unknown.
    clean_through: Option<u64>,
    /// Set by a shutdown that stops waiting for jj-daemon: no checkout may
    /// start retiring entries from then on.
    checkouts_closed: bool,
    /// The last mutation that a stop's message on what is left covers (see
    /// [`Overlay::note_told`]).
    told_through: Option<u64>,
    /// Where the latest checkout stands.
    checkout_phase: CheckoutPhase,
    /// The root tree the latest checkout switches to.
    checkout_target: Option<TreeId>,
}

/// Where the latest checkout stands, for a shutdown deciding what to wait for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckoutPhase {
    /// None runs, or the last one's answer is no longer pending: a snapshot
    /// has started since.
    Idle,
    /// Reading the new trees; nothing retired yet.
    Reading,
    /// Retiring entries, under the store lock.
    Retiring,
    /// Retired its entries; its answer, which jj-daemon publishes on, may
    /// not have left yet.
    Retired,
}

/// Which walk over the locked store runs, for [`Overlay::may_fetch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreWalk {
    /// The count of what a stop leaves behind: it never asks jj-daemon.
    Count,
    /// A snapshot, or a look at what one would report: it asks until the stop
    /// has given up ([`Overlay::close_fetching`]).
    Snapshot,
}

/// The walk that holds the store lock, and whether it was refused a read.
#[derive(Debug, Default)]
struct WalkReads {
    running: Option<StoreWalk>,
    refused: bool,
    /// See [`Overlay::close_fetching`].
    closed: bool,
    /// When the walk began.
    began: Option<Instant>,
    /// See [`Overlay::limit_snapshot_reads`].
    limit: Option<Duration>,
    /// See [`Overlay::checkout_has_store`].
    checkout_has_store: bool,
}

/// See [`Overlay::hold_store_for_checkout`].
#[must_use]
pub struct CheckoutHold<'a>(&'a Overlay);

impl Drop for CheckoutHold<'_> {
    fn drop(&mut self) {
        self.0.walk_reads().checkout_has_store = false;
    }
}

/// See [`Overlay::begin_walk`].
#[must_use]
pub struct WalkGuard<'a>(&'a Overlay);

impl WalkGuard<'_> {
    /// Fails if the walk was refused a read: what it found is then a guess.
    pub fn check(&self) -> VfsResult<()> {
        if self.refused() {
            return Err(VfsError::unavailable(
                "jjfsd is stopping and asks jj-daemon for nothing more, but a snapshot needs a \
                 rule file, a tree or a content it has not read",
            ));
        }
        Ok(())
    }

    /// Whether the walk was refused a read.
    pub fn refused(&self) -> bool {
        self.0.walk_reads().refused
    }
}

impl Drop for WalkGuard<'_> {
    fn drop(&mut self) {
        self.0.walk_reads().running = None;
    }
}

/// jj-daemon's client and the served workspace, for a backend or the
/// classifier to read something not in memory. Every read that a walk over the
/// store can reach takes them from here, so that [`Overlay::may_fetch`] refuses
/// it in one place.
pub(crate) fn jj_daemon<'a>(
    context: &'a FsContext<'_>,
) -> VfsResult<(&'a Arc<dyn CasClient>, &'a WorkspaceRef)> {
    if !may_fetch(context) {
        return Err(VfsError::unavailable(
            "jjfsd is stopping and asks jj-daemon for nothing more",
        ));
    }
    Ok((
        context.extensions.require::<Arc<dyn CasClient>>()?,
        context.extensions.require::<WorkspaceRef>()?,
    ))
}

/// [`Overlay::may_fetch`] of the context's overlay; `true` without one.
pub(crate) fn may_fetch(context: &FsContext<'_>) -> bool {
    context
        .extensions
        .get::<Arc<Overlay>>()
        .is_none_or(|overlay| overlay.may_fetch())
}

/// The dirty state of one served workspace. jjfsd registers it in
/// core_vfs's `Extensions` as `Arc<Overlay>`, next to the `CasClient`.
pub struct Overlay {
    state: Mutex<OverlayState>,
    signal: DirtySignal,
    staging_dir: PathBuf,
    pins_dir: PathBuf,
    manifest_path: PathBuf,
    origins_path: PathBuf,
    /// `None` until the first staging file after a start or a
    /// [`Overlay::forget_paths`].
    origins: Mutex<Option<Origins>>,
    /// Failures the tests make the `origins` file give.
    #[cfg(feature = "test-hooks")]
    origin_faults: Mutex<OriginFaults>,
    /// Start time of this run in nanoseconds, in the names of its ignored
    /// files.
    run_id: u128,
    /// See [`Self::tell_that_files_are_back`].
    has_told_of_files: AtomicBool,
    classifier: Arc<Classifier>,
    walk_reads: Mutex<WalkReads>,
    data_dir: PathBuf,
    /// How many times the data directory was synced (test hook).
    #[cfg(feature = "test-hooks")]
    data_dir_syncs: AtomicU64,
    /// How many times `origins` was synced (test hook).
    #[cfg(feature = "test-hooks")]
    origin_syncs: AtomicU64,
    state_dir: PathBuf,
    /// Overlay entries the index holds that no hydration has made yet, by
    /// the path of their parent directory.
    restored: Mutex<HashMap<String, Vec<(String, Persist)>>>,
    /// Files that could not be moved to `lost-`, and where the tree has a
    /// directory now: their records stay at their paths for the next start, or
    /// until a rename (see [`Overlay::clear_paths`]).
    unplaced: Mutex<Vec<(String, Persist)>>,
    /// The paths that a file with hard links had where the tree has something
    /// else now, by its bytes file, while another name of it is left.
    gone_names: Mutex<HashMap<String, Vec<String>>>,
    /// Held from the look at who else has the bytes of a file until the record
    /// of a name of it is gone. Of two names that go at the same time, each
    /// would else leave the bytes to the other, and nothing keeps them. Taken
    /// before `lost`, `gone_names` and all locks of the classifier.
    giving_up: Mutex<()>,
    /// The `lost-` directory of this run, once something needed it. Shared
    /// with the files that set their data file aside (`LostDir`).
    lost: Arc<Mutex<Option<PathBuf>>>,
    /// Whether the state directory ever lent a data file to the kernel (the
    /// marker file existed at the start): a mapping made then may still
    /// write to a restored file.
    lent_before_start: bool,
    /// The marker's state this run.
    lent_marker: Mutex<LentMarker>,
    /// Data files held open for passthrough, and content descriptors of
    /// clean files (`backends/jj_file.rs`), now, and how many may be.
    hold_slots: Arc<HoldSlots>,
    /// Called at the points a test names with [`Overlay::test_point`].
    #[cfg(feature = "test-hooks")]
    test_hook: Mutex<Option<TestHook>>,
    /// Index-changing operations in flight; a compaction waits for none.
    busy: AtomicU64,
    /// Listings of trees read to decide whether a path is tracked, by tree id
    /// (an id names its content for good, so an entry never goes stale).
    listings: Mutex<HashMap<TreeId, Arc<TreeListing>>>,
    /// Inodes a checkout took out of a directory behind the store's back, with
    /// that directory: the next snapshot unlinks them in the store.
    detached: Mutex<Vec<(INodeNo, INodeNo)>>,
    /// What the kernel must be told once the store lock is released, from
    /// work that runs under it outside a checkout's own merge (a snapshot's
    /// split of a hard link; the settling of detached names): sent by the
    /// control handler.
    invalidations: Mutex<crate::checkout::Invalidations>,
    next_file: AtomicU64,
    /// The times clean files showed, kept across restarts.
    clean_times: crate::clean_times::CleanTimes,
    /// The modes of clean files, which a restart must not forget.
    modes: crate::mode_store::ModeStore,
    /// Hard links after a restart: the directories that hold records of a
    /// bytes file other records name too, not hydrated yet for them; see
    /// `backends::snapshot::restore_links`.
    link_dirs: Mutex<Vec<String>>,
    /// Further names of a linked file whose directory's hydration found the
    /// inode of their bytes made already, as `(directory path, name,
    /// record)`: they need that inode, which only a pass under the store lock
    /// can reach (`backends::snapshot::restore_links`).
    deferred_links: Mutex<Vec<(String, String, Persist)>>,
    /// The inode made this run for each bytes file that several records
    /// name, so further names find it.
    link_inodes: Mutex<HashMap<String, INodeNo>>,
    /// Holds the `flock` on the state directory.
    _lock: fs::File,
}

/// Where the `origins` line of a symlink is, for [`Overlay::unnote_symlink`].
#[derive(Debug, Clone, Copy)]
pub struct NotedSymlink {
    start: u64,
    end: u64,
}

/// Failures of the `origins` file made on purpose, for tests.
#[cfg(feature = "test-hooks")]
#[derive(Default)]
struct OriginFaults {
    /// Appends that still fail, with the errno each gives.
    appends: usize,
    append_errno: i32,
    /// Whether a failing append writes half its line first.
    short: bool,
    /// Syncs of a symlink line that still fail, with the errno each gives.
    syncs: usize,
    sync_errno: i32,
}

/// The open `origins` file (see `manifest`).
struct Origins {
    /// Opened for appending.
    file: fs::File,
    /// Whether it has lines, or a directory entry, not synced yet.
    unsynced: bool,
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// Creates `dir` and its missing parents with mode 0700, and syncs the
/// directory each new one is in, so that they are there after a crash of the
/// machine. A failed sync is only logged: creating a directory needs no read
/// permission on its parent, but syncing the parent does.
pub fn create_state_dir(dir: &Path) -> io::Result<()> {
    // Absolute, as the parent of a relative `dir` can be the empty path.
    let dir = std::path::absolute(dir)?;
    let new_dirs: Vec<&Path> = dir.ancestors().take_while(|dir| !dir.exists()).collect();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    for parent in new_dirs.iter().filter_map(|dir| dir.parent()) {
        if let Err(error) = sync_dir(parent) {
            tracing::warn!(
                "cannot sync {}, so a crash of the machine may lose the new state directory {}: \
                 {error}",
                parent.display(),
                dir.display()
            );
        }
    }
    Ok(())
}

/// Syncs every `lost-*` directory in `state_dir`, not only a new one: an
/// earlier start may have stopped between moving files there and syncing it.
/// A failure is only logged, as the user may have changed an old one.
fn sync_lost_dirs(state_dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(state_dir)? {
        let entry = entry?;
        // Only directories (a FIFO there would block the open).
        if !entry.file_name().as_bytes().starts_with(b"lost-")
            || !fs::metadata(entry.path()).is_ok_and(|metadata| metadata.is_dir())
        {
            continue;
        }
        if let Err(error) = sync_dir(&entry.path()) {
            tracing::warn!("cannot sync {}: {error}", entry.path().display());
        }
    }
    Ok(())
}

/// Fails if `path` is there and is no file that can be locked. Opening a link
/// that leads nowhere would make a file outside the state directory, and
/// opening a pipe would wait.
fn check_lock_file(path: &Path) -> io::Result<()> {
    let is = match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => return Ok(()),
        Ok(_) => "is no file",
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        Err(_) if path.is_symlink() => "is a link that leads nowhere",
        Err(_) => return Ok(()),
    };
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{} {is}, so it cannot be locked; delete it, no jjfsd keeps anything in it",
            path.display()
        ),
    ))
}

/// Takes an exclusive, non-blocking `flock` on `<state_dir>/lock`. Anything
/// but a regular file there is refused (see [`check_lock_file`]); a FIFO put
/// there after that check fails the open (`O_NONBLOCK`) instead of blocking
/// the start.
pub(crate) fn lock_state_dir(state_dir: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let path = state_dir.join("lock");
    check_lock_file(&path)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)?;
    // SAFETY: flock takes a valid open file descriptor and an int; it has no
    // other preconditions.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!(
                    "another jjfsd uses the state directory {}; stop it or pass another \
                     --state-dir",
                    state_dir.display()
                ),
            ));
        }
        return Err(error);
    }
    Ok(file)
}

/// Name, under the state directory, of the file that says which workspace it is
/// of, as `<repository id>/<workspace name>`.
pub(crate) const OWNER: &str = "workspace";

/// The same while it is written.
pub(crate) const OWNER_IN_PROGRESS: &str = "workspace.new";

fn owner_line(workspace: &WorkspaceRef) -> String {
    format!("{workspace}\n")
}

/// Fails if `state_dir` says that it is of another workspace than `workspace`:
/// the changes in there would show in this one, and end in its commits. Returns
/// whether it says of whom it is.
fn check_owner(state_dir: &Path, workspace: &WorkspaceRef) -> io::Result<bool> {
    let path = state_dir.join(OWNER);
    let owner = match overlay_index::read_regular(&path) {
        Ok(owner) => owner,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if owner == owner_line(workspace).as_bytes() {
        return Ok(true);
    }
    let owner = String::from_utf8_lossy(&owner);
    let owner = owner.trim_end_matches('\n');
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "it keeps the changes of the workspace {owner:?}, not of {workspace}, and this start \
             left them as they are. To go on with them, start jjfsd with that --workspace. For \
             {workspace}, pass another --state-dir. Only if this is the same workspace under a \
             new name, delete {}.",
            path.display()
        ),
    ))
}

/// Notes in `state_dir` that it is of `workspace`.
fn note_owner(state_dir: &Path, workspace: &WorkspaceRef) -> io::Result<()> {
    let new = state_dir.join(OWNER_IN_PROGRESS);
    let mut file = overlay_index::create_temporary(&new)?;
    file.write_all(owner_line(workspace).as_bytes())?;
    file.sync_all()?;
    fs::rename(&new, state_dir.join(OWNER))?;
    sync_dir(state_dir)
}

/// Name, under the state directory, of the directory that holds ignored files
/// (build outputs). Never a leftover: [`Overlay::new`] does not move it on
/// restart.
pub const OVERLAY_DIR_NAME: &str = "overlay";

/// The directories under the state directory that a restart moves aside.
/// [`OVERLAY_DIR_NAME`] is never in this list: it holds ignored build
/// outputs that no snapshot reads, so they must survive a restart.
pub(crate) const LEFTOVER_DIRS: [&str; 2] = ["staging", "pins"];

/// Whether `path` is a non-empty directory or file.
pub(crate) fn has_content(path: &Path) -> io::Result<bool> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if metadata.is_dir() {
        Ok(fs::read_dir(path)?.next().is_some())
    } else {
        Ok(metadata.len() > 0)
    }
}

/// Moves every non-empty directory or file of `paths` into a new
/// `<state_dir>/lost-<unix seconds>/`, keeping its name. Returns that, if
/// anything went there.
fn move_leftovers_aside(state_dir: &Path, paths: &[&Path]) -> io::Result<Option<PathBuf>> {
    let mut lost: Option<PathBuf> = None;
    for dir in paths {
        if !has_content(dir)? {
            continue;
        }
        let target = match &lost {
            Some(target) => target.clone(),
            None => {
                let seconds = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_secs());
                let mut target = state_dir.join(format!("lost-{seconds}"));
                let mut suffix = 1;
                while target.exists() {
                    target = state_dir.join(format!("lost-{seconds}-{suffix}"));
                    suffix += 1;
                }
                fs::create_dir(&target)?;
                lost = Some(target.clone());
                target
            }
        };
        let name = dir.file_name().unwrap_or_default();
        fs::rename(dir, target.join(name))?;
    }
    Ok(lost)
}

fn tell_that_files_are_back() {
    tracing::info!(
        "new and edited files that an earlier jjfsd left, and that no commit has, are at their \
         places again. Renames and deletions of files that jj has may be undone"
    );
}

/// Says what became of what an earlier jjfsd left, some of which is in `lost`.
/// Returns whether it said that files are back.
fn tell_of_leftovers(lost: &Path, next_start: NextStart) -> io::Result<bool> {
    if next_start == NextStart::ShowsThem && !has_content(&lost.join(LEFTOVER_DIRS[0]))? {
        // `lost` has a list of the changes, and at most a copy of an upload.
        tell_that_files_are_back();
        return Ok(true);
    }
    tracing::warn!(
        "an earlier jjfsd left writes no snapshot saw; they are in {}, where `{}` and `{}` name \
         the path of each staging file",
        lost.display(),
        manifest::MANIFEST,
        manifest::ORIGINS,
    );
    Ok(false)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The names of a tree, each with the id of its subtree if it is one.
pub type TreeListing = std::collections::BTreeMap<String, Option<TreeId>>;

/// See [`Overlay::index_busy`].
pub(crate) struct BusyGuard<'a>(&'a AtomicU64);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A waiting name that gave way to a new entry (see
/// [`Overlay::claim_waiting`]), kept to be given back if the operation fails.
pub struct ClaimedWaiting {
    dir: String,
    name: String,
    path: String,
    entry: Persist,
    /// `None` if the record of another name of the file still had its bytes.
    aside: Option<GaveUp>,
    /// That other name may go before the operation ends.
    _bytes: ClaimedBytes,
}

/// What became of the bytes of a waiting name, the last one of its file, that
/// gave its place away.
enum GaveUp {
    /// Where they were set aside to, and where they were.
    Moved(PathBuf, PathBuf),
    /// They stay, as their path cannot be noted elsewhere or another claimed
    /// name may need them, with their record at this index path.
    Recorded(String),
}

/// A test's callback for [`Overlay::test_point`].
#[cfg(feature = "test-hooks")]
pub type TestHook = Arc<dyn Fn(&str) + Send + Sync>;

/// A new unique `lost-<unix seconds>` directory under `state_dir`.
fn new_lost_dir(state_dir: &Path) -> io::Result<PathBuf> {
    #[cfg(feature = "test-hooks")]
    if FAIL_LOST_DIRS.with(std::cell::Cell::get) {
        return Err(io::Error::from_raw_os_error(libc::ENOSPC));
    }
    let seconds = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let mut target = state_dir.join(format!("lost-{seconds}"));
    let mut suffix = 1;
    while target.exists() {
        target = state_dir.join(format!("lost-{seconds}-{suffix}"));
        suffix += 1;
    }
    fs::create_dir(&target)?;
    Ok(target)
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static FAIL_LOST_DIRS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Makes every new `lost-` directory fail, on this thread, as on a full disk.
#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn fail_lost_dirs(fail: bool) {
    FAIL_LOST_DIRS.with(|cell| cell.set(fail));
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static FAIL_LOST_COPIES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Makes every copy into a `lost-` directory fail half-way, on this thread, as
/// on a disk that fills up.
#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn fail_lost_copies(fail: bool) {
    FAIL_LOST_COPIES.with(|cell| cell.set(fail));
}

/// Every page of the tree `tree_id` at `path`, or an error: a listing cut
/// short would make a tracked name look untracked.
fn read_listing(context: &FsContext<'_>, path: &str, tree_id: &TreeId) -> VfsResult<TreeListing> {
    let (cas, workspace) = jj_daemon(context)?;
    let mut listing = TreeListing::new();
    let mut tokens = PageTokens::default();
    loop {
        let page =
            context.block_on(cas.read_tree(workspace, path, tree_id, tokens.current(), 0))?;
        let more = tokens
            .advance(&page)
            .map_err(|bad| VfsError::eio(format!("ReadTree of {path} {bad}")))?;
        for entry in page.entries {
            let sub = match entry.kind {
                crate::cas::TreeEntryKind::Tree { tree_id } => Some(tree_id),
                _ => None,
            };
            listing.insert(entry.name, sub);
        }
        if !more {
            return Ok(listing);
        }
    }
}

/// How many tree listings [`Overlay::tree_listing`] keeps before it starts
/// over.
const MAX_CACHED_LISTINGS: usize = 4096;

/// Moves `file` into the run's `lost-` directory, creating it on first use.
/// Never deletes; a failure is logged and the file stays where it is.
fn move_to_lost(
    state_dir: &Path,
    lost: &mut Option<PathBuf>,
    file: &Path,
    why: &str,
) -> Option<PathBuf> {
    match move_aside(state_dir, lost, file) {
        Ok(target) => {
            tracing::warn!("{why}: its bytes are kept in {}", target.display());
            Some(target)
        }
        Err(error) => {
            tracing::error!("cannot move {} aside ({why}): {error}", file.display());
            None
        }
    }
}

/// [`move_to_lost`] without a word in the log.
fn move_aside(state_dir: &Path, lost: &mut Option<PathBuf>, file: &Path) -> io::Result<PathBuf> {
    let kept = overlay_in_lost(state_dir, lost)?;
    let target = kept.join(file.file_name().unwrap_or_default());
    fs::rename(file, &target)?;
    Ok(target)
}

/// The directory for overlay data files in the run's `lost-` directory. Makes
/// both on first use.
fn overlay_in_lost(state_dir: &Path, lost: &mut Option<PathBuf>) -> io::Result<PathBuf> {
    let dir = match lost {
        Some(dir) => dir,
        None => lost.insert(new_lost_dir(state_dir)?),
    };
    let kept = dir.join("overlay");
    fs::create_dir_all(&kept)?;
    Ok(kept)
}

/// Adds `lines` to `origins` in the run's `lost-` directory: all of them, or
/// none. They are on disk then, so that the records can leave the index.
fn note_in_lost(state_dir: &Path, lost: &mut Option<PathBuf>, lines: &str) -> io::Result<()> {
    let kept = overlay_in_lost(state_dir, lost)?;
    let dir = kept.parent().unwrap_or(state_dir);
    let mut origins = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join(manifest::ORIGINS))?;
    let before = origins.metadata()?.len();
    let written = origins
        .write_all(lines.as_bytes())
        .and_then(|()| origins.sync_data())
        .and_then(|()| sync_dir(dir))
        .and_then(|()| sync_dir(state_dir));
    if written.is_err() {
        // Half a line would spoil the next one.
        origins.set_len(before)?;
    }
    written
}

/// What [`Overlay::set_aside`] moves.
#[derive(Default)]
struct Aside<'a> {
    /// The data files, each with all the paths that it had.
    files: Vec<(&'a str, Vec<String>)>,
    /// The symlinks: path and target.
    symlinks: Vec<(&'a str, &'a str)>,
    /// For `origins`.
    lines: String,
}

/// Keeps the set-aside record `homeless`, which no mount path can take, in
/// the run's `lost-` directory, where no snapshot sees it: a file's bytes, a
/// symlink as a symlink, a directory as an empty one, each with its mode. The
/// record then leaves `entries`; when it cannot be kept, it stays, for a later
/// start. `origins` gets the path of a file, and of a symlink for
/// `note_symlink`.
fn keep_in_lost(
    state_dir: &Path,
    data_dir: &Path,
    lost: &mut Option<PathBuf>,
    entries: &mut std::collections::BTreeMap<String, Persist>,
    homeless: &overlay_index::Homeless,
    note_symlink: bool,
) {
    let Some(entry) = entries.get(&homeless.key) else {
        return;
    };
    let origin = if homeless.origin.is_empty() {
        "an unknown path"
    } else {
        &homeless.origin
    };
    let result = (|| -> io::Result<PathBuf> {
        // Another name of a linked file keeps the bytes where they are.
        let shared = matches!(entry.kind, PersistKind::File { .. })
            && entries.iter().any(|(path, other)| {
                path != &homeless.key
                    && matches!(other.kind, PersistKind::File { .. })
                    && other.data == entry.data
            });
        let data = data_dir.join(&entry.data);
        // A file's bytes move once. A copy of them, a symlink or a directory
        // is made while the record stays, which it does as long as the index
        // cannot be rewritten: its name tells the next start that it is kept
        // already.
        let name = match entry.kind {
            PersistKind::File { .. } => entry.data.clone(),
            PersistKind::Dir => format!("dir-{:016x}", name_of(&homeless.key)),
            PersistKind::Symlink => format!("symlink-{:016x}", name_of(&homeless.key)),
        };
        if let Some(made) = already_kept(state_dir, &name, entry, shared.then_some(&data))? {
            return Ok(made);
        }
        let dir = match lost {
            Some(dir) => dir.clone(),
            None => lost.insert(new_lost_dir(state_dir)?).clone(),
        };
        let kept = dir.join("overlay");
        fs::create_dir_all(&kept)?;
        let target = std::iter::once(kept.join(&name))
            .chain((1..).map(|n| kept.join(format!("{name}-{n}"))))
            .find(|target| target.symlink_metadata().is_err())
            .expect("fewer files than numbers");
        if matches!(entry.kind, PersistKind::File { .. })
            && !homeless.origin.is_empty()
            && let Some(name) = target.file_name().and_then(OsStr::to_str)
        {
            // The record goes, and nothing else has the path.
            let line = manifest::aside_line(name, &homeless.origin);
            note_in_lost(state_dir, lost, &line)?;
        }
        if entry.kind == PersistKind::Symlink && note_symlink {
            let line = manifest::symlink_line(&homeless.origin, true, &entry.data, 0);
            note_in_lost(state_dir, lost, &line)?;
        }
        let mut linked = false;
        match entry.kind {
            PersistKind::File { .. } if shared => {
                if let Err(error) = copy_to_lost(&data, &target) {
                    // No room for a second copy, most likely. A link needs
                    // none; it is the live file itself, so its mode stays.
                    tracing::warn!(
                        "cannot copy {} to {}, so it is a hard link to it: {error}",
                        data.display(),
                        target.display()
                    );
                    fs::hard_link(&data, &target)?;
                    linked = true;
                }
            }
            PersistKind::File { .. } => fs::rename(&data, &target)?,
            PersistKind::Dir => fs::create_dir(&target)?,
            PersistKind::Symlink => std::os::unix::fs::symlink(&entry.data, &target)?,
        }
        if let Some(perm) = entry.perm
            && entry.kind != PersistKind::Symlink
            && !linked
            && let Err(error) =
                fs::set_permissions(&target, fs::Permissions::from_mode(u32::from(perm)))
        {
            tracing::warn!("cannot set the mode of {}: {error}", target.display());
        }
        // Before the index forgets the record.
        for synced in [&kept, &dir, &state_dir.to_path_buf()] {
            if let Err(error) = sync_dir(synced) {
                tracing::warn!("cannot sync {}: {error}", synced.display());
            }
        }
        Ok(target)
    })();
    match result {
        Ok(target) => {
            tracing::warn!(
                "an unfinished rename left the ignored entry that was at {origin} with no path it \
                 would stay ignored at: it is kept in {}",
                target.display()
            );
            entries.remove(&homeless.key);
        }
        Err(error) => tracing::error!(
            "cannot keep the ignored entry that was at {origin} in a lost- directory, so it stays \
             recorded for the next start: {error}"
        ),
    }
}

/// Copies the bytes file `data` to `target`, which is there only once it is
/// whole and on disk.
fn copy_to_lost(data: &Path, target: &Path) -> io::Result<()> {
    let mut partial = target.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    let copied = (|| {
        fs::copy(data, &partial)?;
        #[cfg(feature = "test-hooks")]
        if FAIL_LOST_COPIES.with(std::cell::Cell::get) {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        fs::File::open(&partial)?.sync_all()?;
        fs::rename(&partial, target)
    })();
    if copied.is_err()
        && let Err(error) = remove_if_present(&partial)
    {
        tracing::warn!("cannot remove {}: {error}", partial.display());
    }
    copied
}

/// Whether the files `a` and `b` hold the same bytes.
fn same_bytes(a: &Path, b: &Path) -> io::Result<bool> {
    use std::io::BufRead as _;
    let (a, b) = (fs::File::open(a)?, fs::File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (io::BufReader::new(a), io::BufReader::new(b));
    loop {
        let (left, right) = (a.fill_buf()?, b.fill_buf()?);
        let len = left.len().min(right.len());
        if len == 0 {
            return Ok(left.len() == right.len());
        }
        if left[..len] != right[..len] {
            return Ok(false);
        }
        a.consume(len);
        b.consume(len);
    }
}

/// A number for the record at `key`, the same at every start (FNV-1a).
fn name_of(key: &str) -> u64 {
    key.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The symlink, the directory or the copy of the bytes file `shared` that an
/// earlier start made under `name` for `entry`, in some `lost-` directory. A
/// file whose bytes move there (`shared` is `None`) is never kept already.
fn already_kept(
    state_dir: &Path,
    name: &str,
    entry: &Persist,
    shared: Option<&PathBuf>,
) -> io::Result<Option<PathBuf>> {
    for dir in fs::read_dir(state_dir)? {
        let dir = dir?;
        if !dir.file_name().as_bytes().starts_with(b"lost-") {
            continue;
        }
        let overlay = dir.path().join("overlay");
        // As `keep_in_lost` names them: `name`, then `name-1` and so on.
        let taken = std::iter::once(overlay.join(name))
            .chain((1..).map(|n| overlay.join(format!("{name}-{n}"))))
            .take_while(|kept| kept.symlink_metadata().is_ok());
        for kept in taken {
            let same = match entry.kind {
                PersistKind::File { .. } => match shared {
                    // One that cannot be read (its mode) may be another file.
                    Some(data) => same_bytes(data, &kept).unwrap_or(false),
                    None => false,
                },
                PersistKind::Dir => kept.symlink_metadata().is_ok_and(|meta| meta.is_dir()),
                // By bytes: as paths, `file` and `file/` are equal.
                PersistKind::Symlink => fs::read_link(&kept)
                    .is_ok_and(|target| target.as_os_str().as_bytes() == entry.data.as_bytes()),
            };
            if same {
                return Ok(Some(kept));
            }
        }
    }
    Ok(None)
}

/// The `lost-` directory of one run of jjfsd, where overlay data files the
/// kernel may still write to are set aside instead of deleted. One directory
/// for the whole run, so that setting aside thousands of files (a build
/// directory that stops being ignored) makes one directory, not thousands.
#[derive(Clone, Debug)]
pub struct LostDir {
    state_dir: PathBuf,
    lost: Arc<Mutex<Option<PathBuf>>>,
}

impl LostDir {
    /// Moves the overlay data file `file` to the `lost-` directory instead of
    /// deleting it: a file the kernel may still write to (it was lent to it,
    /// and a mapping can outlive every handle) must stay reachable, so a
    /// store that lands later is not lost. A rename: the inode, and any
    /// mapping of it, moves along. Never deletes.
    pub fn set_aside_data_file(&self, file: &Path, why: &str) {
        if may_be_there(file) {
            let mut lost = self
                .lost
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            move_to_lost(&self.state_dir, &mut lost, file, why);
        }
    }
}

/// How many data files may be held open for passthrough at once: a quarter
/// of the process's soft limit on open files, which every other open (tracked
/// files, uploads, sockets) shares.
pub(crate) fn default_max_held_files() -> usize {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit to write to.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } == 0;
    let soft = if known && limit.rlim_cur != libc::RLIM_INFINITY {
        usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX)
    } else {
        usize::MAX
    };
    (soft / 4).max(16)
}

/// Raises the soft limit on open files to the hard limit: each file lent to
/// the kernel holds a descriptor, and the usual soft limit of 1024 would be
/// reached by a thousand build outputs. A failure is only logged.
pub fn raise_open_file_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit to write to.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return;
    }
    if limit.rlim_cur >= limit.rlim_max {
        return;
    }
    limit.rlim_cur = limit.rlim_max;
    // SAFETY: `limit` is a valid rlimit to read from.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        tracing::warn!(
            "cannot raise the limit on open files: {}",
            io::Error::last_os_error()
        );
    }
}

/// The file in the state directory that says a data file was lent to the
/// kernel by some run of jjfsd.
const LENT_MARKER: &str = "lent";

/// What this run knows of the marker (see [`Overlay::note_offer`]).
#[derive(Debug, Default)]
struct LentMarker {
    /// The marker file is there.
    present: bool,
    /// This run created it (an earlier run's marker is never removed).
    created_here: bool,
    /// Offers made and offers reported unused this run.
    offered: u64,
    declined: u64,
}

/// Reads the overlay index, drops what cannot come back (a bytes file that is
/// gone), gives what an unfinished rename left set aside a path again (see
/// `overlay_index::recover_set_aside`) or keeps it in `lost-`, and moves bytes
/// files that no record names to `lost-`. The live
/// entries are stored as the new index only when that is needed: something
/// was dropped, the file holds garbage or a fragment of a line, or it holds
/// far more lines than entries. A start never needs free space otherwise, and
/// when the rewrite fails (a full disk) the index stays as it is, with a
/// warning: whatever was dropped is dropped again by the next start, what was
/// recovered is recovered again, and a
/// fragment of a line is cut off, which needs no room, so no line is ever
/// appended to it.
fn load_overlay(
    state_dir: &Path,
    data_dir: &Path,
    index_path: &Path,
    lost: &mut Option<PathBuf>,
) -> io::Result<Restored> {
    let loaded = overlay_index::load_checked(index_path)?;
    let (lines, intact) = (loaded.lines, loaded.intact);
    let mut entries = loaded.entries;
    let tracked = loaded.tracked.into_iter();
    let tracked = tracked.filter_map(|path| Some((entries.get(&path)?.clone(), path)));
    let tracked: Vec<(Persist, String)> = tracked.collect();
    let (dropped, set_aside) = settle(&mut entries, data_dir)?;
    let recovered = set_aside.any;
    for homeless in &set_aside.homeless {
        let note_symlink = set_aside.without_partner.contains(&homeless.key);
        keep_in_lost(
            state_dir,
            data_dir,
            lost,
            &mut entries,
            homeless,
            note_symlink,
        );
    }
    for stray in strays(&entries, data_dir)? {
        // Left where it is if it cannot move: nothing deletes it.
        move_to_lost(state_dir, lost, &stray, "no record of this ignored file");
    }
    let needed = dropped > 0 || recovered || !intact || lines > 2 * entries.len() + REWRITE_SLACK;
    // Recovered entries are not where the lines of the file put them: no
    // line may be appended to it until it is rewritten from memory.
    let mut stale = false;
    let mut name_synced = true;
    // Not at a path that has another record by now, or none.
    let tracked = tracked.into_iter();
    let tracked = tracked.filter(|(entry, path)| entries.get(path) == Some(entry));
    let tracked: BTreeSet<String> = tracked.map(|(_, path)| path).collect();
    let rewritten = needed.then(|| overlay_index::rewrite_with(index_path, &entries, &tracked));
    if let Some(Ok(synced)) = rewritten {
        name_synced = synced;
    } else if let Some(Err(error)) = rewritten {
        stale = recovered;
        tracing::warn!(
            "cannot rewrite the overlay index, which stays as it is: {error}; free some disk space"
        );
        if !intact && let Err(error) = overlay_index::cut_torn_tail(index_path) {
            // Appending to it as it is could join a line to the fragment: the
            // start fails rather than risk a record that names another path.
            return Err(error);
        }
        // A later start must not give a homeless entry a path, which may by
        // then be a tracked one. Where even that cannot be stored the start
        // fails: nothing is served, and the next one finds the same.
        overlay_index::append_marks(index_path, &set_aside.marks).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot record in the overlay index that an ignored entry has no path: \
                     {error}; free some disk space"
                ),
            )
        })?;
    }
    Ok(Restored {
        entries,
        tracked,
        stale,
        name_synced,
    })
}

/// Makes the records of a replayed index what a start shows. Returns how many
/// it dropped, and what became of those that were set aside. Fails if it cannot
/// tell whether the bytes of a record are there.
fn settle(
    entries: &mut std::collections::BTreeMap<String, Persist>,
    data_dir: &Path,
) -> io::Result<(usize, overlay_index::SetAside)> {
    let before = entries.len();
    // A record whose bytes file is missing names nothing: every overlay file
    // has its bytes file from its create on (empty until written), and the
    // line of an operation is written before the operation, so a line with
    // no bytes is one whose operation never completed (or failed, and its
    // undo line did not fit). It is dropped.
    let mut unknown = Ok(());
    entries.retain(|path, entry| {
        if !matches!(entry.kind, PersistKind::File { .. }) {
            return true;
        }
        let file = data_dir.join(&entry.data);
        file.try_exists().unwrap_or_else(|error| {
            let (kind, file) = (error.kind(), file.display());
            let text = format!("cannot look at {file}, the bytes of {path:?}: {error}");
            unknown = Err(io::Error::new(kind, text));
            true
        })
    });
    unknown?;
    let dropped = before - entries.len();
    // What a rename that a crash cut short had set aside gets a path again,
    // once the records that name nothing are out of the way.
    Ok((dropped, overlay_index::recover_set_aside(entries)))
}

/// Whether there is something at `path`, or nobody can tell: then the move that
/// follows fails and says why.
fn may_be_there(path: &Path) -> bool {
    path.try_exists().unwrap_or(true)
}

/// The files in `data_dir` that no record of `entries` names.
fn strays(
    entries: &std::collections::BTreeMap<String, Persist>,
    data_dir: &Path,
) -> io::Result<Vec<PathBuf>> {
    let named: std::collections::HashSet<&str> = entries
        .values()
        .filter(|entry| matches!(entry.kind, PersistKind::File { .. }))
        .map(|entry| entry.data.as_str())
        .collect();
    let mut strays = Vec::new();
    for file in fs::read_dir(data_dir)? {
        let file = file?.path();
        let known = file
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| named.contains(name));
        if !known {
            strays.push(file);
        }
    }
    Ok(strays)
}

/// What the next start will do with the ignored files of a state directory.
pub(crate) struct Forecast {
    /// The entries that it shows.
    pub shown: usize,
    /// The files and entries without a path, which it moves to `lost-*`.
    pub moved: usize,
    /// The records without their bytes, which it drops.
    pub dropped: usize,
    /// Whether the index can be read to its end.
    pub intact: bool,
}

/// Says what [`load_overlay`] would do, and changes nothing. An index of a
/// newer jjfsd is [`io::ErrorKind::InvalidData`], and one that is not a
/// regular file [`io::ErrorKind::InvalidInput`], as they are there.
pub(crate) fn forecast_overlay(data_dir: &Path, index_path: &Path) -> io::Result<Forecast> {
    let loaded = overlay_index::load_checked(index_path)?;
    let mut entries = loaded.entries;
    let (dropped, set_aside) = settle(&mut entries, data_dir)?;
    let strays = match strays(&entries, data_dir) {
        Ok(strays) => strays.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    let homeless = set_aside.homeless.len();
    Ok(Forecast {
        shown: entries.len() - homeless,
        moved: homeless + strays,
        dropped,
        intact: loaded.intact,
    })
}

/// What [`load_overlay`] found.
struct Restored {
    entries: std::collections::BTreeMap<String, Persist>,
    /// The paths of those that jj tracks whatever the rules say.
    tracked: BTreeSet<String>,
    /// The index on disk does not hold `entries`, and could not be rewritten.
    stale: bool,
    /// See [`Journal::set_name_synced`].
    name_synced: bool,
}

/// How many lines more than twice its entries the index may hold at a start
/// before it is rewritten.
const REWRITE_SLACK: usize = 64;

impl Overlay {
    /// The entries, children of the directory `dir_path` (`""` for the root),
    /// that the index holds and no hydration has made yet. A hydration takes
    /// them once.
    pub fn take_restored_children(&self, dir_path: &str) -> Vec<(String, Persist)> {
        self.restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(dir_path)
            .unwrap_or_default()
    }

    /// Installs a callback that runs at the interleaving points of the
    /// restore and rename paths, where a test makes another operation run, so
    /// races are tested without threads or timing.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn set_test_hook(&self, hook: Option<TestHook>) {
        *self
            .test_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    /// An interleaving point named `point`; see [`Self::set_test_hook`].
    #[cfg(feature = "test-hooks")]
    pub(crate) fn test_point(&self, point: &str) {
        let hook = self
            .test_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook(point);
        }
    }

    /// Without the `test-hooks` feature an interleaving point is nothing.
    #[cfg(not(feature = "test-hooks"))]
    #[inline]
    pub(crate) fn test_point(&self, _point: &str) {}

    /// The directories that hold entries of the index no hydration has made
    /// yet, parents first.
    pub fn restored_dirs(&self) -> Vec<String> {
        let mut dirs: Vec<String> = self
            .restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        dirs.sort();
        dirs
    }

    /// Makes the disk "full" for the overlay index until its reserve is
    /// released: appends and rewrites fail with `ENOSPC` while it is held.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn fill_disk_until_reserve_released(&self) {
        self.classifier.fill_disk_until_reserve_released();
    }

    /// Makes the next `count` appends to the overlay index fail as on a full
    /// disk, for tests of what follows.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn fail_index_appends(&self, count: usize) {
        self.classifier.fail_index_appends(count, false);
    }

    /// Runs `then` once `count` more appends have reached the overlay index.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn after_index_appends(&self, count: usize, then: Box<dyn FnOnce() + Send>) {
        self.classifier.after_index_appends(count, then);
    }

    /// Makes the index's next open after a rewrite of its own fail, as with
    /// too many open files.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn fail_next_index_reopen(&self) {
        self.classifier.fail_next_index_reopen();
    }

    /// Lets the next `pass` appends to the overlay index succeed, then makes
    /// the `count` after them fail as on a full disk.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn fail_index_appends_after(&self, pass: usize, count: usize) {
        self.classifier.fail_index_appends_after(pass, count);
    }

    /// Makes the next `count` appends to `origins` fail with `errno` (such as
    /// `ENOSPC` for a full disk), after writing half their line if `short`.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn fail_origin_appends(&self, count: usize, errno: i32, short: bool) {
        let mut faults = self.origin_faults.lock().unwrap();
        faults.appends = count;
        faults.append_errno = errno;
        faults.short = short;
    }

    /// Makes the next `count` syncs that make a symlink line durable fail
    /// with `errno`.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn fail_origin_syncs(&self, count: usize, errno: i32) {
        let mut faults = self.origin_faults.lock().unwrap();
        faults.syncs = count;
        faults.sync_errno = errno;
    }

    /// How many appends to the overlay index were tried so far.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn index_appends_made(&self) -> usize {
        self.classifier.index_appends_made()
    }

    /// The same as [`Self::fail_index_appends`], with each failing append
    /// writing half its line first (a short write).
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn short_index_appends(&self, count: usize) {
        self.classifier.fail_index_appends(count, true);
    }

    /// Whether any entry of the index waits for its directory's hydration.
    pub fn has_restored_pending(&self) -> bool {
        !self
            .restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    /// Whether the index holds entries in the directory `dir_path` or below it
    /// that no hydration has added yet.
    pub fn has_restored_at_or_below(&self, dir_path: &str) -> bool {
        let below = if dir_path.is_empty() {
            String::new()
        } else {
            format!("{dir_path}/")
        };
        self.restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .any(|key| key == dir_path || key.starts_with(&below))
    }

    /// A tree directory moved from `old`: overlay entries below it move with
    /// it in the index and, if no hydration made them yet, in the pending set.
    pub fn note_dir_moved(&self, old: &str, ino: INodeNo) {
        let moved = self.has_restored_pending()
            || self.classifier.has_ignored()
            || self.classifier.has_retained_links();
        if !moved {
            self.classifier.forget_prepared(ino);
            return;
        }
        let _busy = self.index_busy();
        let displaced = self.classifier.dir_moved(old, ino);
        // Below its new path the entries may be ignored differently (or, over a
        // tracked path, not at all): the next snapshot re-evaluates them.
        self.classifier.mark_rules_changed();
        self.test_point("rename:moved");
        for (path, aside) in displaced {
            self.rekey_restored(&path, &aside);
        }
        if let Some(new) = self.classifier.dir_path(ino) {
            self.rekey_restored(old, &new);
        }
    }

    /// Makes the rename `entry` in the index and the classifier (see
    /// [`crate::classify::Classifier::rename_as`]), and for what comes back
    /// only when its directory is listed.
    pub(crate) fn note_renamed(&self, entry: &RenamedEntry) -> std::io::Result<()> {
        let _busy = self.index_busy();
        self.clear_paths();
        let tracked = self.tracked_after(&[entry]);
        let (old, new) = self.classifier.rename_as(entry, &tracked)?;
        if entry.is_dir {
            self.rekey_restored(&old, &new);
        }
        Ok(())
    }

    /// The same for an exchange (see
    /// [`crate::classify::Classifier::exchange_as`]).
    pub(crate) fn note_exchanged(
        &self,
        one: &RenamedEntry,
        other: &RenamedEntry,
    ) -> std::io::Result<()> {
        /// No path in the mount.
        const ASIDE: &str = "\0";
        let _busy = self.index_busy();
        let tracked = self.tracked_after(&[one, other]);
        let (old, new) = self.classifier.exchange_as(one, other, &tracked)?;
        if one.is_dir || other.is_dir {
            self.rekey_restored(&old, ASIDE);
            self.rekey_restored(&new, &old);
            self.rekey_restored(ASIDE, &new);
        }
        Ok(())
    }

    /// An overlay entry got the name `name` in `parent` (the second half of a
    /// rename); see `Classifier::move_ignored`.
    pub fn note_ignored_moved(
        &self,
        ino: INodeNo,
        parent: INodeNo,
        name: std::ffi::OsString,
        leaving: bool,
    ) {
        let _busy = self.index_busy();
        for (path, aside) in self.classifier.move_ignored(ino, parent, name, leaving) {
            self.rekey_restored(&path, &aside);
        }
    }

    /// `ino` was dropped from the directory `parent` without the store
    /// knowing; see `detached`.
    pub fn queue_detach(&self, ino: INodeNo, parent: INodeNo) {
        self.detached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((ino, parent));
    }

    /// Takes the queued detachments, the classifier's too.
    pub fn take_detached(&self) -> Vec<(INodeNo, INodeNo)> {
        let mut detached = std::mem::take(
            &mut *self
                .detached
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        detached.extend(self.classifier.take_detached());
        detached
    }

    /// Notes that the kernel must forget the name `name` in `parent` (it
    /// names another inode now) and the attributes of `ino` (the inode it
    /// named, whose link count changed).
    pub fn queue_name_change(&self, parent: INodeNo, name: OsString, ino: INodeNo) {
        let mut queued = self
            .invalidations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queued.entries.push((parent, name));
        queued.attributes.insert(ino);
    }

    /// The attributes of `ino` changed (its link count) with no name
    /// changing: queued like [`Self::queue_name_change`].
    pub fn queue_attribute_change(&self, ino: INodeNo) {
        self.invalidations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attributes
            .insert(ino);
    }

    /// The inodes whose attributes the kernel is to be told to drop, as
    /// queued so far (not taken).
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn queued_attribute_invalidations(&self) -> Vec<INodeNo> {
        self.invalidations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .attributes
            .iter()
            .copied()
            .collect()
    }

    /// Takes what [`Self::queue_name_change`] noted, to send once no store
    /// lock is held.
    pub(crate) fn take_invalidations(&self) -> crate::checkout::Invalidations {
        std::mem::take(
            &mut *self
                .invalidations
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Takes the directories to hydrate for hard links (see `link_dirs`).
    pub fn take_link_dirs(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .link_dirs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Whether hard links wait to be restored.
    pub fn has_link_work(&self) -> bool {
        !self
            .link_dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
            || !self
                .deferred_links
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
    }

    /// A further name `name` in the directory `dir_path` of a linked file
    /// whose inode exists already; see `deferred_links`.
    pub fn defer_link(&self, dir_path: &str, name: String, entry: Persist) {
        self.deferred_links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((dir_path.to_owned(), name, entry));
    }

    /// The name `name` in the directory `dir_path` is taken by a new entry
    /// (made, linked or renamed there): a further name of a linked file that
    /// waits for it gives way, and only its own record leaves the index; its
    /// bytes stay with the file's other names.
    pub fn claim_waiting(&self, dir_path: &str, name: &str) -> Vec<ClaimedWaiting> {
        let claimed: Vec<(String, String, Persist)> = {
            let mut deferred = self
                .deferred_links
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (claimed, kept) = std::mem::take(&mut *deferred)
                .into_iter()
                .partition(|(dir, waiting, _)| dir == dir_path && waiting == name);
            *deferred = kept;
            claimed
        };
        claimed
            .into_iter()
            .map(|(dir, name, entry)| {
                let path = if dir.is_empty() {
                    name.clone()
                } else {
                    format!("{dir}/{name}")
                };
                tracing::warn!(
                    "{path} was made anew while it waited to be linked again; the new entry stays"
                );
                // First, so that they do not go between a look and the claim.
                let bytes = ClaimedBytes::new(self.classifier_handle(), &entry.data);
                let aside = self.give_up_waiting(&path, &entry, 1);
                ClaimedWaiting {
                    dir,
                    name,
                    path,
                    entry,
                    aside,
                    _bytes: bytes,
                }
            })
            .collect()
    }

    /// The operation that claimed the names (see [`Self::claim_waiting`])
    /// failed: they wait again, with their records, and the bytes set aside
    /// for them come back.
    pub fn restore_waiting(&self, claimed: Vec<ClaimedWaiting>) {
        for waiting in claimed {
            let kept = self.classifier.hold_deletions();
            if let Some(GaveUp::Moved(aside, file)) = &waiting.aside {
                // Until the record is back, any change would delete it.
                self.classifier.cancel_discard(file);
                if let Err(error) = fs::rename(aside, file) {
                    tracing::error!(
                        "cannot put {} back from {}: {error}",
                        file.display(),
                        aside.display()
                    );
                }
            }
            self.test_point("waiting:bytes-back");
            self.classifier
                .restore_record(&waiting.path, &waiting.entry);
            if let Some(GaveUp::Recorded(aside)) = &waiting.aside {
                self.classifier.forget_record(aside, &waiting.entry);
            }
            if let Some(paths) = self.gone_names().get_mut(&waiting.entry.data) {
                paths.retain(|path| *path != waiting.path);
            }
            // The record keeps the bytes now.
            drop(kept);
            self.deferred_links
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((waiting.dir, waiting.name, waiting.entry));
        }
    }

    /// Drops the waiting name at `path` (its record `entry` only). When it
    /// was the last name of its file, its bytes are set aside in `lost-`
    /// first, before the record goes: a bytes file is deleted only once no
    /// record names it, so it must leave the data directory while one does.
    /// If `lost-` cannot take the path of the bytes, as on a full disk, they
    /// stay, and so does the record, but not at `path`. The same if another
    /// operation has claimed a name of the file: that one may fail. The caller
    /// has `own_claims` of them.
    fn give_up_waiting(&self, path: &str, entry: &Persist, own_claims: usize) -> Option<GaveUp> {
        let _alone = self.giving_up();
        let mut aside = None;
        if matches!(entry.kind, PersistKind::File { .. }) {
            let file = self.data_dir.join(&entry.data);
            let mut paths = {
                let mut gone_names = self.gone_names();
                let paths = gone_names.entry(entry.data.clone()).or_default();
                paths.push(path.to_owned());
                paths.clone()
            };
            // The claims first: one that ends in between has given its record
            // back, and then this one is not the last.
            let (_, claims) = self.classifier.users_of_bytes_file(&entry.data);
            if self.classifier.is_last_record(path, entry) && may_be_there(&file) {
                if claims > own_claims {
                    let recorded = self.classifier.set_record_aside(path, entry);
                    return recorded.map(GaveUp::Recorded);
                }
                paths.sort();
                paths.dedup();
                let mut lost = self
                    .lost
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let why = format!("{path} waited to be linked again and its place was taken");
                let lines = paths
                    .iter()
                    .map(|path| manifest::aside_line(&entry.data, path));
                let lines: String = lines.collect();
                if let Err(error) = note_in_lost(&self.state_dir, &mut lost, &lines) {
                    tracing::error!(
                        "cannot note in lost-* that a file was at {path}, so its bytes stay in \
                         {}: {error}",
                        file.display()
                    );
                    let recorded = self.classifier.set_record_aside(path, entry);
                    return recorded.map(GaveUp::Recorded);
                }
                match move_to_lost(&self.state_dir, &mut lost, &file, &why) {
                    Some(target) => aside = Some(GaveUp::Moved(target, file)),
                    // Kept where it is: nothing may delete it.
                    None => self.classifier.keep_bytes(file),
                }
            }
        }
        self.classifier.forget_record(path, entry);
        aside
    }

    /// A waiting name of a linked file cannot come back: its own record
    /// leaves the index, and its bytes go to `lost-` unless another record
    /// names them.
    pub fn lose_waiting(&self, path: &str, entry: &Persist) {
        let _ = self.give_up_waiting(path, entry, 0);
    }

    /// Takes the deferred names.
    pub fn take_deferred_links(&self) -> Vec<(String, String, Persist)> {
        std::mem::take(
            &mut *self
                .deferred_links
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// Whether the index holds another record of the bytes file of `entry`
    /// than the one at `path`: a hard link, so its bytes are not this
    /// name's alone.
    pub fn bytes_shared(&self, entry: &Persist) -> bool {
        matches!(entry.kind, PersistKind::File { .. })
            && self.classifier.bytes_file_refs(&entry.data) > 1
    }

    /// The live overlay file made this run for the bytes file of `entry`.
    pub fn link_inode(&self, entry: &Persist) -> Option<INodeNo> {
        let ino = *self
            .link_inodes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&entry.data)?;
        (self.classifier.name_count(ino) > 0).then_some(ino)
    }

    /// Notes the inode made for the bytes file of `entry`.
    pub fn set_link_inode(&self, entry: &Persist, ino: INodeNo) {
        if matches!(entry.kind, PersistKind::File { .. }) {
            self.link_inodes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(entry.data.clone(), ino);
        }
    }

    /// The path of the bytes file of a restored overlay file.
    pub fn restored_data_path(&self, entry: &Persist) -> PathBuf {
        self.data_dir.join(&entry.data)
    }

    /// An entry the index holds cannot be restored (the tree has an entry
    /// there now): its bytes are moved to `lost-` and then its record is
    /// removed, with everything below a directory. If that fails, as on a full
    /// disk, the record stays for the next start (see [`Self::forget_but`]).
    pub fn lose_restored(&self, path: &str, entry: &Persist) {
        let mut entries = Vec::new();
        self.take_restored_below(path.to_owned(), entry.clone(), &mut entries);
        let _alone = self.giving_up();
        let unplaced = self.set_aside(&entries);
        self.forget_but(&entries, unplaced, &[]);
    }

    /// Adds the entry at `path` to `taken`, and all that waits below it.
    fn take_restored_below(
        &self,
        path: String,
        entry: Persist,
        taken: &mut Vec<(String, Persist)>,
    ) {
        if entry.kind == PersistKind::Dir {
            for (name, child) in self.take_restored_children(&path) {
                self.take_restored_below(format!("{path}/{name}"), child, taken);
            }
        }
        taken.push((path, entry));
    }

    /// Moves what a checkout has taken out of the overlay to `lost-`, and then
    /// removes the records. If that fails, as on a full disk, they stay for the
    /// next start (see [`Self::forget_but`]).
    pub fn lose_taken(&self, taken: Taken) {
        let _alone = self.giving_up();
        for (data, path) in taken.left {
            self.gone_names().entry(data).or_default().push(path);
        }
        let records = self.classifier.records_below(&taken.gone);
        let is_file = |entry: &Persist| matches!(entry.kind, PersistKind::File { .. });
        let files = taken.entries.iter().filter(|(_, entry)| is_file(entry));
        let files: BTreeSet<&str> = files.map(|(_, entry)| entry.data.as_str()).collect();
        // Each file with all its names. Another record can be the one of a file
        // that is still there.
        let named = records.iter();
        let named = named.filter(|(_, entry)| is_file(entry) && files.contains(&*entry.data));
        let mut entries: Vec<(String, Persist)> = named
            .map(|(path, entry)| (path.clone(), entry.clone()))
            .collect();
        let named: BTreeSet<String> = entries.iter().map(|(_, e)| e.data.clone()).collect();
        let others = taken.entries.iter();
        let others = others.filter(|(_, entry)| !is_file(entry) || !named.contains(&entry.data));
        entries.extend(others.cloned());
        let unplaced = self.set_aside(&entries);
        if unplaced.is_empty() {
            for path in &taken.gone {
                self.classifier.forget_path(path);
            }
            self.test_point("lose:forgotten");
        } else {
            let records: Vec<_> = records.into_iter().collect();
            let stay: &[String] = match taken.by_directory {
                true => &taken.gone,
                false => &[],
            };
            self.forget_but(&records, unplaced, stay);
        }
    }

    /// Removes the records `entries` from the index, but not the `unplaced`,
    /// which stay for the next start. Until then those have a path outside the
    /// mount: something else is at theirs now, or above it, and a rename of
    /// that would take them along. Only a file at one of the paths `stay_at`
    /// keeps its path, until [`Self::clear_paths`].
    fn forget_but(
        &self,
        entries: &[(String, Persist)],
        mut unplaced: Vec<(String, Persist)>,
        stay_at: &[String],
    ) {
        let stay: BTreeSet<&str> = unplaced.iter().map(|(path, _)| path.as_str()).collect();
        for (path, entry) in entries {
            if !stay.contains(path.as_str()) {
                self.classifier.forget_record(path, entry);
            }
        }
        // A directory takes what is below it along, so it goes first.
        unplaced.sort_unstable_by(|(one, _), (other, _)| one.cmp(other));
        unplaced.retain(|(path, entry)| {
            let stays = matches!(entry.kind, PersistKind::File { .. }) && stay_at.contains(path);
            if !stays {
                self.classifier.put_record_aside(path, entry);
            }
            stays
        });
        self.unplaced
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .append(&mut unplaced);
        self.test_point("lose:forgotten");
    }

    /// Moves what `entries` hold to `lost-`, where `origins` gets their paths.
    /// The caller removes the records from the index afterwards, but not those
    /// of what this returns, which could not be moved. So whenever jjfsd is
    /// killed, one of the two places has it.
    fn set_aside(&self, entries: &[(String, Persist)]) -> Vec<(String, Persist)> {
        let Aside {
            files,
            symlinks,
            lines,
        } = self.plan_aside(entries);
        let mut kept = BTreeSet::new();
        if !lines.is_empty() {
            let mut lost = self
                .lost
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.test_point("lose:planned");
            let noted = note_in_lost(&self.state_dir, &mut lost, &lines);
            if let Err(error) = &noted {
                tracing::error!("cannot write to lost-*, so nothing is moved there: {error}");
            }
            self.test_point("lose:noted");
            for (data, paths) in files {
                let file = self.data_dir.join(data);
                let paths = paths.join(", ");
                let moved = match &noted {
                    Ok(()) => move_aside(&self.state_dir, &mut lost, &file),
                    Err(error) => Err(io::Error::from(error.kind())),
                };
                match moved {
                    Ok(target) => tracing::error!(
                        "the tree has an entry at {paths} now, or above it, so what was there is \
                         set aside: its bytes are kept in {}",
                        target.display()
                    ),
                    Err(error) => {
                        tracing::error!(
                            "the tree has an entry at {paths} now, or above it, but what was \
                             there cannot be moved to lost-*. It stays in {}: {error}",
                            file.display()
                        );
                        kept.insert(data);
                    }
                }
            }
            for (path, target) in symlinks {
                // A symlink has no bytes file: its target is kept in a file
                // of its own, so it is not only in the log.
                let file = self.data_dir.join(format!(
                    "{}-symlink-{}",
                    self.run_id,
                    self.next_file_name()
                ));
                let written = match &noted {
                    Err(error) => Err(io::Error::from(error.kind())),
                    Ok(()) => fs::write(&file, target.as_bytes()).inspect_err(|_| {
                        // At most a part of it, and the record has it all.
                        let _ = fs::remove_file(&file);
                    }),
                };
                if written.is_err() {
                    kept.insert(path);
                }
                // Left in the data directory if it cannot move: the next start
                // sets it aside as bytes without a record.
                let moved = written.and_then(|()| move_aside(&self.state_dir, &mut lost, &file));
                match moved {
                    Ok(file) => tracing::error!(
                        "the tree has an entry at {path} now, or above it, so the symlink that \
                         was there is set aside: its target is the text of {}",
                        file.display()
                    ),
                    Err(error) => {
                        tracing::error!(
                            "the tree has an entry at {path} now, or above it, but the symlink to \
                             {target} that was there cannot be kept in lost-*: {error}"
                        );
                    }
                }
            }
            if let Some(dir) = &*lost
                && let Err(error) = sync_dir(&dir.join("overlay"))
            {
                tracing::warn!("cannot sync {}: {error}", dir.display());
            }
            self.test_point("lose:moved");
        }
        for data in &kept {
            let file = self.data_dir.join(data);
            if may_be_there(&file) {
                // Its node may still be cleaned up later: the bytes must stay
                // where they are, not be deleted with it.
                self.classifier.keep_bytes(file);
            }
        }
        let stays = |entry: &&(String, Persist)| match entry.1.kind {
            PersistKind::File { .. } => kept.contains(entry.1.data.as_str()),
            PersistKind::Symlink => kept.contains(entry.0.as_str()),
            PersistKind::Dir => !kept.is_empty(),
        };
        entries.iter().filter(stays).cloned().collect()
    }

    fn giving_up(&self) -> MutexGuard<'_, ()> {
        self.giving_up
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn gone_names(&self) -> MutexGuard<'_, HashMap<String, Vec<String>>> {
        self.gone_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What of `entries` has to move.
    fn plan_aside<'a>(&self, entries: &'a [(String, Persist)]) -> Aside<'a> {
        let mut aside = Aside::default();
        let mut names: BTreeMap<&str, Vec<(&str, &Persist)>> = BTreeMap::new();
        for (path, entry) in entries {
            match entry.kind {
                PersistKind::File { .. } => {
                    let names = names.entry(&entry.data).or_default();
                    names.push((path, entry));
                }
                PersistKind::Dir => tracing::warn!(
                    "the tree has an entry at {path} now, or above it, so the ignored directory \
                     that was there is gone"
                ),
                PersistKind::Symlink => {
                    // It is from before the first generation of this run.
                    let line = manifest::symlink_line(path, true, &entry.data, 0);
                    aside.lines.push_str(&line);
                    aside.symlinks.push((path, &entry.data));
                }
            }
        }
        let mut gone_names = self.gone_names();
        for (data, given_up) in names {
            let paths: Vec<&str> = given_up.iter().map(|(path, _)| *path).collect();
            let (records, claims) = self.classifier.users_of_bytes_file(data);
            // The operation that has claimed another name of the file may fail,
            // and then needs the bytes. The records say until the next start
            // that these names have lost them.
            if claims > 0 && records <= paths.len() {
                tracing::warn!(
                    "the tree has an entry at {} now, or above it; the bytes of what was there go \
                     to lost-* at the next start, as another name of the file may need them",
                    paths.join(", ")
                );
                let mut recorded = false;
                for (path, entry) in given_up {
                    recorded |= self.classifier.set_record_aside(path, entry).is_some();
                }
                if !recorded {
                    self.classifier.keep_bytes(self.data_dir.join(data));
                }
                continue;
            }
            let known = gone_names.entry(data.to_owned()).or_default();
            known.extend(paths.iter().map(|path| (*path).to_owned()));
            // Another record names the bytes file (a hard link): the bytes are
            // that name's too, and stay.
            if records > paths.len() {
                tracing::warn!(
                    "the tree has an entry at {} now, or above it; the bytes of what was there \
                     stay with another name of the file",
                    paths.join(", ")
                );
                continue;
            }
            let mut paths = gone_names.remove(data).unwrap_or_default();
            paths.sort();
            paths.dedup();
            if may_be_there(&self.data_dir.join(data)) {
                for path in &paths {
                    aside.lines.push_str(&manifest::aside_line(data, path));
                }
                aside.files.push((data, paths));
            }
        }
        aside
    }

    /// The names of the directories below `dir_path` that the index holds
    /// entries in and no hydration has made yet (the first component of each
    /// pending path below it).
    pub fn pending_subdirs(&self, dir_path: &str) -> Vec<String> {
        let below = if dir_path.is_empty() {
            String::new()
        } else {
            format!("{dir_path}/")
        };
        let restored = self
            .restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<String> = restored
            .keys()
            .filter_map(|key| {
                let rest = key.strip_prefix(&below)?;
                (!rest.is_empty()).then(|| rest.split('/').next().unwrap_or(rest).to_owned())
            })
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Sets aside every entry the index holds in `path` and below it (the tree
    /// has a file where their directory would be).
    pub fn lose_below(&self, path: &str) {
        let below = format!("{path}/");
        let keys: Vec<String> = self
            .restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .filter(|key| key.as_str() == path || key.starts_with(&below))
            .cloned()
            .collect();
        let mut taken = Vec::new();
        for key in keys {
            for (name, entry) in self.take_restored_children(&key) {
                self.take_restored_below(format!("{key}/{name}"), entry, &mut taken);
            }
        }
        let _alone = self.giving_up();
        let unplaced = self.set_aside(&taken);
        self.forget_but(&taken, unplaced, &[]);
    }

    /// Before a rename: puts the records aside that [`Self::forget_but`] has
    /// left at their paths. A rename of the directory there, or of one above
    /// it, would take them along, and show the old bytes under the new name. An
    /// exchange that would do that is refused.
    pub fn clear_paths(&self) {
        let unplaced = std::mem::take(
            &mut *self
                .unplaced
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (path, entry) in unplaced {
            self.classifier.put_record_aside(&path, &entry);
        }
    }

    /// The directory at `old` moved: entries the index holds below it, that no
    /// hydration has made yet, move with it, and so do the hard links that
    /// wait to be linked again (their records moved in the index).
    pub fn rekey_restored(&self, old: &str, new: &str) {
        let below = format!("{old}/");
        for (dir, name, _) in self
            .deferred_links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter_mut()
        {
            let path = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            if path == old || path.starts_with(&below) {
                let moved = format!("{new}{}", &path[old.len()..]);
                let (moved_dir, moved_name) = moved.rsplit_once('/').unwrap_or(("", &moved));
                *dir = moved_dir.to_owned();
                *name = moved_name.to_owned();
            }
        }
        for dir in self
            .link_dirs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter_mut()
        {
            if dir == old || dir.starts_with(&below) {
                *dir = format!("{new}{}", &dir[old.len()..]);
            }
        }
        let mut restored = self
            .restored
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let moved: Vec<String> = restored
            .keys()
            .filter(|key| key.as_str() == old || key.starts_with(&below))
            .cloned()
            .collect();
        for key in moved {
            if let Some(entries) = restored.remove(&key) {
                restored.insert(format!("{new}{}", &key[old.len()..]), entries);
            }
        }
    }

    /// The listing of the tree `tree_id` at `path`, read once. `None` when it
    /// cannot be read whole: the caller is in doubt then, and must not take a
    /// name for untracked. Such a failure is logged and not kept, so the next
    /// question reads the tree again.
    pub fn tree_listing(
        &self,
        context: &FsContext<'_>,
        path: &str,
        tree_id: &TreeId,
    ) -> Option<Arc<TreeListing>> {
        if let Some(listing) = self.kept_listing(tree_id) {
            return Some(listing);
        }
        match read_listing(context, path, tree_id) {
            Ok(listing) => Some(self.keep_listing(tree_id, listing)),
            Err(error) => {
                // Not worth a line per directory when the stop refused the
                // read.
                if may_fetch(context) {
                    tracing::warn!("cannot tell what the commit tracks in {path:?}: {error}");
                }
                None
            }
        }
    }

    /// The listing of the tree `tree_id`, if it was read before.
    pub fn kept_listing(&self, tree_id: &TreeId) -> Option<Arc<TreeListing>> {
        let listings = self.listings.lock();
        let listings = listings.unwrap_or_else(std::sync::PoisonError::into_inner);
        listings.get(tree_id).cloned()
    }

    /// Records the change of the tracked file at `path`, the entry `name` of
    /// `dir`; see [`Classifier::record_change_as`]. Waits for nothing.
    pub(crate) fn record_change(
        &self,
        (path, dir, name): (&str, INodeNo, &str),
        entry: &Persist,
        ino: INodeNo,
    ) -> io::Result<()> {
        let tracked = self.is_marked_with(path, Some((dir, name)));
        self.classifier.record_change_as(path, entry, ino, tracked)
    }

    /// The same for a symlink.
    pub(crate) fn record_changed_link(
        &self,
        (path, dir, name): (&str, INodeNo, &str),
        entry: &Persist,
        ino: INodeNo,
    ) -> io::Result<()> {
        let tracked = self.is_marked_with(path, Some((dir, name)));
        self.classifier
            .record_changed_link_as(path, entry, ino, tracked)
    }

    /// Whether the record of a change at `path` must say that jj tracks it (see
    /// [`Classifier::keep_tracked`]), by the trees that `listing` knows; `None`
    /// if that is not enough to tell. Only a path that the rules at `place`,
    /// its directory and name, ignore or may ignore needs that: the walk after
    /// a change of the rules sees to the others.
    pub(crate) fn needs_mark(
        &self,
        path: &str,
        place: Option<(INodeNo, &str)>,
        listing: Listings<'_>,
    ) -> Option<bool> {
        let is_free = |(dir, name): (INodeNo, &str)| {
            let verdict = self.classifier.verdict(dir, name, false, &|_, _| None);
            verdict == Verdict::NotIgnored
        };
        if !self.classifier.may_have_come_along(path) || place.is_some_and(is_free) {
            return Some(false);
        }
        self.classifier.came_with_a_reported_tree(path, listing)
    }

    /// The same, by what is here. In doubt there is no mark: it would outlive
    /// the doubt, and could turn an ignored file into a change. The next walk
    /// knows. A kill before that leaves the file in place, but it counts as
    /// ignored.
    fn is_marked_with(&self, path: &str, place: Option<(INodeNo, &str)>) -> bool {
        let listing = |_: &str, tree_id: &TreeId| self.kept_listing(tree_id);
        self.needs_mark(path, place, &listing) == Some(true)
    }

    /// The paths of changes that need such a mark once `moves` are made. The
    /// marks there are now end with them.
    fn tracked_after(&self, moves: &[&RenamedEntry]) -> Vec<String> {
        let arrivals = self.classifier.arrivals(moves).into_iter();
        let needs_mark = |arrival: &Arrival| {
            let place = arrival.place.as_ref();
            let place = place.and_then(|(dir, name)| Some((*dir, name.to_str()?)));
            self.is_marked_with(&arrival.path, place)
        };
        let arrivals = arrivals.filter(needs_mark);
        arrivals.map(|arrival| arrival.path).collect()
    }

    /// Keeps the whole `listing` of the tree `tree_id`.
    pub fn keep_listing(&self, tree_id: &TreeId, listing: TreeListing) -> Arc<TreeListing> {
        let listing = Arc::new(listing);
        let mut listings = self
            .listings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Bounded: a listing is only a cache, read again when needed.
        if listings.len() >= MAX_CACHED_LISTINGS {
            listings.clear();
        }
        listings.insert(tree_id.clone(), Arc::clone(&listing));
        listing
    }

    /// Sets how many dead index lines beyond twice the live ones a compaction
    /// tolerates; see `Classifier::set_compaction_slack`.
    pub fn set_compaction_slack(&self, slack: usize) {
        self.classifier.set_compaction_slack(slack);
    }

    /// Marks an operation that moves entries between the pending set, the
    /// classifier and the index; no compaction runs until the guard drops, so
    /// none can see an entry that is in neither place.
    pub(crate) fn index_busy(&self) -> BusyGuard<'_> {
        self.busy.fetch_add(1, Ordering::SeqCst);
        BusyGuard(&self.busy)
    }

    /// Whether [`Self::compact_index`] would rewrite the index because most of
    /// its lines are dead.
    pub fn mostly_dead_index(&self) -> bool {
        let pending = {
            let restored = self
                .restored
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            restored.values().map(Vec::len).sum::<usize>()
        };
        self.classifier.mostly_dead_index(pending)
    }

    /// Rewrites the index when most of its lines are dead, or when bytes wait
    /// for a removal that it has no room for.
    pub fn compact_index(&self) {
        self.compact_index_for(false);
    }

    /// The same. `bytes_wait`: not only the classifier has such bytes, but
    /// the caller, too.
    pub fn compact_index_for(&self, bytes_wait: bool) {
        if self.busy.load(Ordering::SeqCst) > 0 {
            return;
        }
        let pending = {
            let restored = self
                .restored
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            restored
                .iter()
                .flat_map(|(dir, entries)| {
                    entries.iter().map(move |(name, entry)| {
                        let path = if dir.is_empty() {
                            name.clone()
                        } else {
                            format!("{dir}/{name}")
                        };
                        (path, entry.clone())
                    })
                })
                .collect::<std::collections::BTreeMap<String, Persist>>()
        };
        let mut pending = pending;
        for (dir, name, entry) in self
            .deferred_links
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            let path = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            pending.insert(path, entry.clone());
        }
        for (path, entry) in self
            .unplaced
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            // Something may have been made there since.
            if self.classifier.has_record(path, entry) {
                pending.insert(path.clone(), entry.clone());
            }
        }
        self.classifier.compact_index(pending, bytes_wait);
    }

    /// An overlay on `root_tree_id` with its files under `state_dir`, which is
    /// created if missing. Fails if another overlay (another jjfsd) holds the
    /// state directory. Files left by an earlier run are moved aside to a
    /// `lost-<unix seconds>` directory, never deleted.
    pub fn new(state_dir: &Path, root_tree_id: TreeId, signal: DirtySignal) -> io::Result<Self> {
        Self::open(state_dir, root_tree_id, signal, NextStart::MovesThem)
    }

    /// [`Self::new`] for a mount that does `next_start` with the changes that
    /// an earlier jjfsd left. Only what it says about them depends on that.
    pub fn open(
        state_dir: &Path,
        root_tree_id: TreeId,
        signal: DirtySignal,
        next_start: NextStart,
    ) -> io::Result<Self> {
        create_state_dir(state_dir)?;
        let lock = lock_state_dir(state_dir)?;
        Self::open_locked(state_dir, root_tree_id, signal, next_start, lock)
    }

    /// [`Self::open`] for `workspace` alone: fails, and changes nothing, if the
    /// state directory is of another one. One that does not say whose it is, as
    /// jjfsd did not note that before, is taken for this workspace, with all
    /// that is in it. It says so from now on, unless `next_start` moves the
    /// changes away, as they show in no workspace then.
    pub fn open_of(
        workspace: &WorkspaceRef,
        state_dir: &Path,
        root_tree_id: TreeId,
        signal: DirtySignal,
        next_start: NextStart,
    ) -> io::Result<Self> {
        create_state_dir(state_dir)?;
        let lock = lock_state_dir(state_dir)?;
        let has_owner = check_owner(state_dir, workspace)?;
        let shows_them = matches!(next_start, NextStart::ShowsThem);
        let overlay = Self::open_locked(state_dir, root_tree_id, signal, next_start, lock)?;
        // Before anything can be changed, but not in a directory that this
        // start cannot use.
        if shows_them && !has_owner {
            note_owner(state_dir, workspace)?;
        }
        Ok(overlay)
    }

    fn open_locked(
        state_dir: &Path,
        root_tree_id: TreeId,
        signal: DirtySignal,
        next_start: NextStart,
        lock: fs::File,
    ) -> io::Result<Self> {
        // A start that forgot modes would show a private key as 644: an
        // unreadable store fails it, before anything is changed. A damaged
        // one keeps the records before the damage (see `mode_store`).
        let modes = crate::mode_store::ModeStore::open(state_dir)?;
        let [staging_name, pins_name] = LEFTOVER_DIRS;
        let staging_dir = state_dir.join(staging_name);
        let pins_dir = state_dir.join(pins_name);
        let manifest_path = state_dir.join(manifest::MANIFEST);
        let origins_path = state_dir.join(manifest::ORIGINS);
        let lost_dir = move_leftovers_aside(
            state_dir,
            &[&staging_dir, &pins_dir, &manifest_path, &origins_path],
        )?;
        let has_told_of_files = match lost_dir {
            Some(lost_dir) => tell_of_leftovers(&lost_dir, next_start)?,
            None => false,
        };
        let ignored_dir = state_dir.join(OVERLAY_DIR_NAME);
        let data_dir = ignored_dir.join("data");
        for dir in [&staging_dir, &pins_dir, &data_dir] {
            fs::create_dir_all(dir)?;
        }
        // Empty ones were not moved aside; they describe nothing.
        for file in [&manifest_path, &origins_path] {
            remove_if_present(file)?;
        }
        let mut lost = None;
        let index_path = ignored_dir.join("index");
        let Restored {
            entries,
            tracked,
            stale,
            name_synced,
        } = load_overlay(state_dir, &data_dir, &index_path, &mut lost)?;
        let classifier = Arc::new(Classifier::new());
        let mut journal = Journal::open_with(&index_path, entries.clone(), tracked)?;
        journal.set_name_synced(name_synced);
        if stale {
            journal.mark_broken();
        }
        classifier.set_journal(journal);
        classifier.set_index_path(index_path.clone());
        if !entries.is_empty() {
            // The rules may differ from the ones that ignored these entries.
            classifier.mark_rules_changed();
        }
        // A bytes file several records name is one inode with several names
        // (hard links): their directories are hydrated at the start, so the
        // names are linked again before anyone looks (`restore_links`).
        let mut counts: HashMap<&str, usize> = HashMap::new();
        // A record still set aside (see `keep_in_lost`) has no path in the
        // mount: it is no name, of a linked file or of anything.
        let named = || {
            entries
                .iter()
                .filter(|(path, _)| !crate::classify::is_aside(path))
        };
        for (_, entry) in named() {
            if matches!(entry.kind, PersistKind::File { .. }) {
                *counts.entry(entry.data.as_str()).or_insert(0) += 1;
            }
        }
        let mut link_dirs: Vec<String> = named()
            .filter(|(_, entry)| {
                matches!(entry.kind, PersistKind::File { .. })
                    && counts.get(entry.data.as_str()).is_some_and(|n| *n > 1)
            })
            .map(|(path, _)| path.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned())
            .collect();
        link_dirs.sort();
        link_dirs.dedup();
        let mut restored: HashMap<String, Vec<(String, Persist)>> = HashMap::new();
        let set_aside = |(path, _): &(String, Persist)| crate::classify::is_aside(path);
        for (path, entry) in entries.into_iter().filter(|entry| !set_aside(entry)) {
            let (parent, name) = match path.rsplit_once('/') {
                Some((parent, name)) => (parent.to_owned(), name.to_owned()),
                None => (String::new(), path),
            };
            restored.entry(parent).or_default().push((name, entry));
        }
        // Syncing `staging/` (on fsync) makes its entries durable, not its
        // own entry, made fresh here: sync the state directory too, so that a
        // synced staging file has a name after a crash of the machine. The
        // `lost-*` directories hold what was moved out of it: sync them too.
        sync_lost_dirs(state_dir)?;
        sync_dir(state_dir)?;
        Ok(Self {
            state: Mutex::new(OverlayState {
                generation: 0,
                dirty_announced: false,
                snapshots_begun: 0,
                root_tree_id,
                orphans: BTreeSet::new(),
                uploads: HashMap::new(),
                clean_through: Some(0),
                checkouts_closed: false,
                told_through: None,
                checkout_phase: CheckoutPhase::Idle,
                checkout_target: None,
            }),
            signal,
            staging_dir,
            pins_dir,
            manifest_path,
            origins_path,
            origins: Mutex::new(None),
            #[cfg(feature = "test-hooks")]
            origin_faults: Mutex::new(OriginFaults::default()),
            run_id: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos()),
            has_told_of_files: AtomicBool::new(has_told_of_files),
            classifier,
            walk_reads: Mutex::default(),
            data_dir,
            #[cfg(feature = "test-hooks")]
            data_dir_syncs: AtomicU64::new(0),
            #[cfg(feature = "test-hooks")]
            origin_syncs: AtomicU64::new(0),
            state_dir: state_dir.to_owned(),
            restored: Mutex::new(restored),
            unplaced: Mutex::default(),
            gone_names: Mutex::default(),
            giving_up: Mutex::default(),
            lost: Arc::new(Mutex::new(lost)),
            lent_before_start: state_dir.join(LENT_MARKER).exists(),
            lent_marker: Mutex::new(LentMarker::default()),
            hold_slots: HoldSlots::new(default_max_held_files()),
            detached: Mutex::new(Vec::new()),
            invalidations: Mutex::new(crate::checkout::Invalidations::default()),
            #[cfg(feature = "test-hooks")]
            test_hook: Mutex::new(None),
            busy: AtomicU64::new(0),
            listings: Mutex::new(HashMap::new()),
            next_file: AtomicU64::new(1),
            link_dirs: Mutex::new(link_dirs),
            deferred_links: Mutex::new(Vec::new()),
            link_inodes: Mutex::new(HashMap::new()),
            clean_times: crate::clean_times::CleanTimes::open(state_dir),
            modes,
            _lock: lock,
        })
    }

    /// The times clean files showed, which a restart must not forget.
    pub fn clean_times(&self) -> &crate::clean_times::CleanTimes {
        &self.clean_times
    }

    /// The modes clean files show, which a restart must not forget.
    pub fn modes(&self) -> &crate::mode_store::ModeStore {
        &self.modes
    }

    fn state(&self) -> MutexGuard<'_, OverlayState> {
        // The state stays consistent at every await-free step, so a panic
        // elsewhere must not take the overlay down with it.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The generation the next [`Self::record_mutation`] will assign. It is
    /// the same while the inode store stays locked, which is how a symlink's
    /// `origins` line can name the generation the symlink gets before it is
    /// made.
    pub fn next_generation(&self) -> u64 {
        self.state().generation + 1
    }

    /// Assigns the next generation to a mutation and announces the workspace
    /// dirty if no announcement is pending. Call it once per mutation, with
    /// the inode store locked.
    pub fn record_mutation(&self) -> u64 {
        let mut state = self.state();
        state.generation += 1;
        if !state.dirty_announced {
            state.dirty_announced = true;
            self.signal.raise();
        }
        state.generation
    }

    /// Assigns the next generation without announcing anything: for a change
    /// that is already announced (it only re-dates it).
    pub fn take_generation(&self) -> u64 {
        let mut state = self.state();
        state.generation += 1;
        state.generation
    }

    /// At shutdown: rewrites the overlay index if an append to it failed,
    /// best effort and without waiting (the classifier's drop does it too,
    /// but a snapshot thread that outlives shutdown can keep it alive).
    /// Logs what it could not do.
    pub fn repair_index_at_shutdown(&self) {
        match self.classifier.try_repair_index() {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                "another thread still holds the classifier, so the overlay index is not checked \
                 at shutdown"
            ),
            Err(error) => tracing::error!(
                "cannot rewrite the overlay index after a failed write: {error}; ignored files \
                 whose record is missing are moved to a lost- directory at the next start"
            ),
        }
    }

    /// The classifier that tells ignored new entries from dirty ones.
    pub fn classifier(&self) -> &Classifier {
        &self.classifier
    }

    /// A shared handle to the classifier, for nodes that outlive a call.
    pub fn classifier_handle(&self) -> Arc<Classifier> {
        Arc::clone(&self.classifier)
    }

    /// Sets the rules that apply before every `.gitignore` (the excludes);
    /// none by default.
    pub fn set_base_ignore_rules(&self, rules: Vec<u8>) {
        self.classifier.set_base_rules(rules);
    }

    /// Whether `path` is the bytes file of an ignored entry, which a restart
    /// puts back in place, and not a staging file.
    pub fn is_ignored_path(&self, path: &Path) -> bool {
        path.starts_with(&self.data_dir)
    }

    /// Applies the excludes of `settings`.
    pub fn apply_settings(&self, settings: &crate::settings::Settings) -> bool {
        self.classifier.apply_excludes(&settings.excludes)
    }

    /// A fresh path for the bytes of an ignored entry. Nothing is created.
    pub fn new_ignored_path(&self) -> PathBuf {
        self.data_dir
            .join(format!("{}-{}", self.run_id, self.next_file_name()))
    }

    /// Announces the workspace dirty again, after a snapshot that cleared
    /// `dirty_announced` failed: the changes it saw are still there.
    pub fn reannounce(&self) {
        let mut state = self.state();
        state.dirty_announced = true;
        self.signal.raise();
    }

    /// Announces that something changed, unless that is announced already and
    /// no snapshot has come since.
    pub fn announce(&self) {
        let mut state = self.state();
        if !state.dirty_announced {
            state.dirty_announced = true;
            self.signal.raise();
        }
    }

    /// [`Self::announce`], unless a snapshot has begun after
    /// [`Self::snapshots_begun`] returned `before`.
    pub fn announce_unless_snapshot_since(&self, before: u64) {
        let mut state = self.state();
        if state.snapshots_begun == before && !state.dirty_announced {
            state.dirty_announced = true;
            self.signal.raise();
        }
    }

    /// How many snapshots have begun.
    pub fn snapshots_begun(&self) -> u64 {
        self.state().snapshots_begun
    }

    /// Has the next change announced again. For a new stream: a jj-daemon that
    /// went may have been the only one to hear of the last announcement.
    pub fn forget_announcement(&self) {
        self.state().dirty_announced = false;
    }

    /// Says in the log that changes of an earlier jjfsd are back, once. The
    /// start says so by itself if that one has left a list of them, which it
    /// has not if it was killed.
    pub fn tell_that_files_are_back(&self) {
        if !self.has_told_of_files.swap(true, Ordering::SeqCst) {
            tell_that_files_are_back();
        }
    }

    pub fn has_told_of_files(&self) -> bool {
        self.has_told_of_files.load(Ordering::SeqCst)
    }

    /// Whether this run made the file that the index describes with `entry`.
    pub fn is_file_of_this_run(&self, entry: &Persist) -> bool {
        let run = entry.data.split_once('-').map(|(run, _)| run);
        matches!(entry.kind, PersistKind::File { .. })
            && run.is_some_and(|run| run == self.run_id.to_string())
    }

    /// The bytes of the file that the index describes with `entry`.
    pub fn read_recorded(&self, entry: &Persist) -> io::Result<Vec<u8>> {
        fs::read(self.data_dir.join(&entry.data))
    }

    /// The generation of the last mutation, 0 before any.
    pub fn current_generation(&self) -> u64 {
        self.state().generation
    }

    /// Starts a snapshot walk: clears `dirty_announced` and returns the
    /// counter and the root tree, all under one lock.
    pub fn begin_snapshot(&self) -> SnapshotStart {
        let mut state = self.state();
        state.dirty_announced = false;
        state.snapshots_begun += 1;
        // jj-daemon sends one request at a time: the last checkout's answer
        // has gone.
        state.checkout_phase = CheckoutPhase::Idle;
        SnapshotStart {
            snapshot_gen: state.generation,
            base_root_tree_id: state.root_tree_id.clone(),
        }
    }

    /// Starts a snapshot that needs no walk, if no mutation happened since a
    /// checkout retired everything (or since the start): clears
    /// `dirty_announced` like [`Self::begin_snapshot`] and returns the
    /// counter and the root tree. `None` when the walk must run.
    pub fn begin_clean_snapshot(&self) -> Option<SnapshotStart> {
        let mut state = self.state();
        // An index line still to write is written by the snapshot's walk.
        if state.clean_through != Some(state.generation)
            || self.classifier.reclassify_pending()
            || self.classifier.orphans_pending()
            || self.classifier.index_unwritten()
            || self.has_link_work()
        {
            return None;
        }
        state.dirty_announced = false;
        state.snapshots_begun += 1;
        state.checkout_phase = CheckoutPhase::Idle;
        Some(SnapshotStart {
            snapshot_gen: state.generation,
            base_root_tree_id: state.root_tree_id.clone(),
        })
    }

    /// Whether no mutation happened since everything was retired; `false`
    /// means "maybe dirty", so callers walk to find out.
    pub fn is_known_clean(&self) -> bool {
        self.writes_retired()
            && !self.classifier.reclassify_pending()
            && !self.classifier.orphans_pending()
    }

    /// Whether every mutation has been retired, by a checkout or by a walk
    /// that found nothing to report. An ignored entry can still be a change
    /// that no mutation stands for: see [`Self::nothing_to_snapshot`].
    pub fn writes_retired(&self) -> bool {
        let state = self.state();
        state.clean_through == Some(state.generation)
    }

    /// Whether a snapshot would certainly report nothing: every mutation is
    /// retired, and no ignored entry waits for a look at whether a checkout
    /// made it a change ([`Classifier::examination_due`]). Unlike
    /// [`Self::is_known_clean`], which such a checkout always leaves `false`,
    /// it does not count work a snapshot does for the overlay's own sake.
    pub fn nothing_to_snapshot(&self) -> bool {
        self.writes_retired() && !self.classifier.examination_due()
    }

    /// Notes that a walk of this kind runs, until the guard goes. To call with
    /// the whole store locked ([`lock_all`]): no user operation runs then, so
    /// what [`Self::may_fetch`] refuses the walk is never refused to one.
    ///
    /// [`lock_all`]: core_vfs_reimpl::locking::lock_all
    pub fn begin_walk(&self, walk: StoreWalk) -> WalkGuard<'_> {
        let mut reads = self.walk_reads();
        reads.running = Some(walk);
        reads.began = Some(Instant::now());
        reads.refused = false;
        drop(reads);
        WalkGuard(self)
    }

    /// Called by a checkout once it has the store lock; it drops what this
    /// returns before the lock. Meanwhile [`Self::checkout_has_store`] is true.
    pub fn hold_store_for_checkout(&self) -> CheckoutHold<'_> {
        self.walk_reads().checkout_has_store = true;
        CheckoutHold(self)
    }

    /// Whether a checkout has the store lock
    /// ([`Self::hold_store_for_checkout`]): one that reads trees under it asks
    /// jj-daemon meanwhile.
    pub fn checkout_has_store(&self) -> bool {
        self.walk_reads().checkout_has_store
    }

    /// A stop said what it leaves behind: every change up to `generation`.
    pub fn note_told(&self, generation: u64) {
        self.state().told_through = Some(generation);
    }

    /// Whether something was written after what a stop said
    /// ([`Self::note_told`]): its message and the manifest lack that.
    pub fn changed_since_told(&self) -> bool {
        let state = self.state();
        state
            .told_through
            .is_some_and(|told| state.generation > told)
    }

    /// From here on a snapshot is refused every read from jj-daemon, and so
    /// fails if it needs one: the stop has given up on jj-daemon, and the end
    /// of the mount waits for the store lock, which a snapshot holds for one
    /// call's deadline per read if jj-daemon does not answer. User operations
    /// read as before.
    pub fn close_fetching(&self) {
        self.walk_reads().closed = true;
    }

    /// While `limit` is set, a snapshot that has held the store lock for that
    /// long is refused further reads, as after [`Self::close_fetching`]: a
    /// jj-daemon that hangs in one read would hang in the next. For the time
    /// between a wait that settled everything and the end of the mount.
    pub fn limit_snapshot_reads(&self, limit: Option<Duration>) {
        self.walk_reads().limit = limit;
    }

    /// Whether the operation that holds the store lock may ask jj-daemon.
    /// Refused only to a walk (see [`StoreWalk`]), which is noted for
    /// [`WalkGuard::refused`].
    pub(crate) fn may_fetch(&self) -> bool {
        let mut reads = self.walk_reads();
        let refused = match reads.running {
            None => false,
            Some(StoreWalk::Count) => true,
            Some(StoreWalk::Snapshot) => {
                let over = |(began, limit): (Instant, Duration)| began.elapsed() >= limit;
                reads.closed || reads.began.zip(reads.limit).is_some_and(over)
            }
        };
        reads.refused |= refused;
        !refused
    }

    fn walk_reads(&self) -> MutexGuard<'_, WalkReads> {
        self.walk_reads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// After a snapshot failed because the stop refused it a read: its changes
    /// are still there and count as announced, but jjfsd sends no new notice,
    /// which would bring the next snapshot at once. jj-daemon tries again by
    /// itself, every second while the session lasts; that succeeds only once
    /// user operations have read what was refused.
    pub fn keep_announced(&self) {
        self.state().dirty_announced = true;
    }

    /// Called under the store lock by a walk that found nothing to report
    /// at `generation`.
    pub fn mark_clean(&self, generation: u64) {
        let mut state = self.state();
        if state.generation == generation {
            state.clean_through = Some(generation);
            self.forget_paths();
        }
    }

    /// Called by a checkout before it changes anything, under the store lock.
    /// `false` once [`Self::close_checkouts`] ran: the checkout must then
    /// change nothing, so the entries it would retire keep their staging
    /// files.
    pub fn begin_checkout(&self) -> bool {
        let mut state = self.state();
        if state.checkouts_closed {
            return false;
        }
        state.clean_through = None;
        state.checkout_phase = CheckoutPhase::Retiring;
        true
    }

    /// Called by a checkout of `target` when it starts, before it reads any
    /// tree.
    pub fn start_checkout(&self, target: &TreeId) {
        let mut state = self.state();
        state.checkout_phase = CheckoutPhase::Reading;
        state.checkout_target = Some(target.clone());
    }

    /// The root tree the latest checkout switches to, for messages.
    pub fn checkout_target(&self) -> Option<TreeId> {
        self.state().checkout_target.clone()
    }

    /// Called by a checkout that succeeded, under the store lock: it retired
    /// every change with a generation up to `keep`.
    pub fn end_checkout(&self, keep: u64) {
        let mut state = self.state();
        state.clean_through = Some(keep.min(state.generation));
        state.checkout_phase = CheckoutPhase::Retired;
        if keep >= state.generation {
            self.forget_paths();
        }
    }

    /// Called by a checkout that ends without [`Self::end_checkout`]: it
    /// failed, or panicked, after it started.
    pub fn fail_checkout(&self) {
        let mut state = self.state();
        if matches!(
            state.checkout_phase,
            CheckoutPhase::Reading | CheckoutPhase::Retiring
        ) {
            state.checkout_phase = CheckoutPhase::Idle;
        }
    }

    /// Stops later checkouts from retiring anything, for a shutdown that no
    /// longer waits for jj-daemon: a checkout that ran on after the process
    /// stopped serving would delete staging files whose answer, and so the
    /// operation that records them, never reaches jj-daemon. Returns where
    /// the latest checkout stands; one retiring entries runs to its end.
    pub fn close_checkouts(&self) -> CheckoutPhase {
        let mut state = self.state();
        state.checkouts_closed = true;
        state.checkout_phase
    }

    /// Whether [`Self::close_checkouts`] ran.
    pub fn checkouts_closed(&self) -> bool {
        self.state().checkouts_closed
    }

    /// Where the latest checkout stands.
    pub fn checkout_phase(&self) -> CheckoutPhase {
        self.state().checkout_phase
    }

    /// Whether a checkout is retiring entries right now.
    pub fn is_checkout_applying(&self) -> bool {
        self.checkout_phase() == CheckoutPhase::Retiring
    }

    /// The state directory: where `lost-` directories go.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// The slots for data files held open for passthrough and for the content
    /// descriptors of clean files (`backends/jj_file.rs`).
    pub fn hold_slots(&self) -> &Arc<HoldSlots> {
        &self.hold_slots
    }

    /// Takes one of [`Self::hold_slots`]: `false` when they are all taken.
    pub fn take_hold_slot(&self) -> bool {
        self.hold_slots.take_raw()
    }

    /// Gives a slot back (see [`Self::take_hold_slot`]).
    pub fn give_back_hold_slot(&self) {
        self.hold_slots.give_back();
    }

    /// Sets how many data files may be held open for passthrough at once.
    pub fn set_max_held_files(&self, max: usize) {
        self.hold_slots.set_max(max);
    }

    /// Where this run sets aside data files the kernel may write to.
    pub fn lost_dir(&self) -> LostDir {
        LostDir {
            state_dir: self.state_dir.clone(),
            lost: self.lost.clone(),
        }
    }

    /// Whether an earlier run lent a data file to the kernel, so that a
    /// restored file may be mapped by a process that outlived it. Only then
    /// is a restored file a lent one: a state directory that never lent
    /// anything (no privilege, or never an offer) has no such mapping, and
    /// treating its files as lent would copy them for every pin and move
    /// every retired one to `lost-`.
    pub fn lent_before_start(&self) -> bool {
        self.lent_before_start
    }

    /// A data file is about to be offered to the kernel: records, durably and
    /// before the offer is made, that this state directory lends files. An
    /// error means no offer may be made (a lent file with no marker would be
    /// treated as never lent after a restart).
    pub fn note_offer(&self) -> io::Result<()> {
        let mut marker = self
            .lent_marker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !marker.present {
            let path = self.state_dir.join(LENT_MARKER);
            let existed = path.exists();
            if !existed {
                fs::File::create(&path)?.sync_all()?;
                sync_dir(&self.state_dir)?;
            }
            marker.present = true;
            marker.created_here = !existed;
        }
        marker.offered += 1;
        Ok(())
    }

    /// An offer was not used: the kernel refused the registration. When
    /// every offer of this run was refused and this run made the marker, the
    /// kernel never had a file, so the marker goes again (a mount without the
    /// privilege leaves no trace).
    pub fn note_offer_declined(&self) {
        let mut marker = self
            .lent_marker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        marker.declined += 1;
        if marker.present
            && marker.created_here
            && marker.declined >= marker.offered
            && fs::remove_file(self.state_dir.join(LENT_MARKER)).is_ok()
        {
            marker.present = false;
            marker.created_here = false;
        }
    }

    /// The root tree currently served.
    pub fn root_tree_id(&self) -> TreeId {
        self.state().root_tree_id.clone()
    }

    /// Records the root tree a checkout switched to.
    pub fn set_root_tree_id(&self, root_tree_id: TreeId) {
        self.state().root_tree_id = root_tree_id;
    }

    /// A fresh path for a staging file. Nothing is created.
    pub fn new_staging_path(&self) -> PathBuf {
        self.staging_dir.join(self.next_file_name())
    }

    /// Syncs the staging directory, so that the staging files created or
    /// renamed in it so far are there after a crash of the machine.
    pub fn sync_staging_dir(&self) -> io::Result<()> {
        sync_dir(&self.staging_dir)
    }

    /// Makes the names and records of the overlay's files durable: the data
    /// directory (the bytes files' entries), the overlay directory (the
    /// index's), and the index, with its queued lines written first. Called
    /// by the `fsync` of an ignored file, whose bytes are in `overlay/data`
    /// and whose record is in the index, not in `staging/`.
    pub fn sync_overlay_files(&self) -> io::Result<()> {
        self.classifier.sync_index_with(|| self.sync_overlay_dirs())
    }

    /// The same for the `fsync` of a directory, which has no bytes of its own:
    /// it only waits for the disk if the index has a new line.
    pub fn sync_overlay_names(&self) -> io::Result<()> {
        self.classifier
            .sync_new_index_lines(|| self.sync_overlay_dirs())
    }

    fn sync_overlay_dirs(&self) -> io::Result<()> {
        sync_dir(&self.data_dir)?;
        #[cfg(feature = "test-hooks")]
        self.data_dir_syncs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(overlay_dir) = self.data_dir.parent() {
            overlay_index::sync_directory(overlay_dir)?;
        }
        Ok(())
    }

    /// How many times `sync_overlay_files` synced the data directory and the
    /// index so far.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn overlay_syncs(&self) -> (usize, usize) {
        let data = self
            .data_dir_syncs
            .load(std::sync::atomic::Ordering::Relaxed);
        (
            usize::try_from(data).unwrap_or(usize::MAX),
            self.classifier.index_syncs_made(),
        )
    }

    /// How many times `origins` was synced so far.
    #[doc(hidden)]
    #[cfg(feature = "test-hooks")]
    pub fn origin_syncs_made(&self) -> u64 {
        self.origin_syncs.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A fresh path for a pinned copy of a staging file, made by the
    /// snapshot walk for an upload outside the store lock.
    pub fn new_pin_path(&self) -> PathBuf {
        self.pins_dir.join(self.next_file_name())
    }

    /// Notes in `origins` what the staging file `staging` was made for (see
    /// `manifest`). A failure is only logged: the change itself is made, and
    /// the note only helps a recovery by hand.
    pub fn note_staging_origin(&self, staging: &Path, origin: manifest::Origin<'_>) {
        if let Err(error) = self.append_origin(&manifest::origin_line(staging, origin), true) {
            tracing::warn!(
                "cannot note the path of {} in {}: {error}",
                staging.display(),
                self.origins_path.display()
            );
        }
    }

    /// Notes in `origins` the symlink `path` about to be made with `target`
    /// at `generation` (see [`Self::next_generation`]), before the FUSE call
    /// that makes it is answered: a symlink has no staging file, and until a
    /// walk sees it only this line outlives a crash. `path` is the name alone
    /// if `path_known` is false.
    ///
    /// The line is written, not synced (see [`Self::sync_origins`]): a killed
    /// jjfsd keeps it, and the `fsyncdir` of the symlink's directory, an
    /// `fsync` of a changed file or the next walk makes it durable, as for a
    /// file's line. Syncing here would hold the inode store, and so every call
    /// on the mount, for a disk wait per symlink.
    ///
    /// Call it before the symlink is made, like the index line of an ignored
    /// entry: an error means the line is not there (a half one is cut) and the
    /// symlink must be refused. If making it fails after all, give the result
    /// to [`Self::unnote_symlink`].
    pub fn note_symlink(
        &self,
        path: &str,
        path_known: bool,
        target: &str,
        generation: u64,
    ) -> io::Result<NotedSymlink> {
        let line = manifest::symlink_line(path, path_known, target, generation);
        let start = self.append_origin(&line, true)?;
        Ok(NotedSymlink {
            start,
            end: start + line.len() as u64,
        })
    }

    /// Syncs the lines of `origins` not synced yet, with the state directory,
    /// for an `fsyncdir`: does nothing if all are synced. Unlike
    /// [`Self::sync_new_origins`] it returns a failure, and the lines stay
    /// unsynced, so the next call tries again.
    pub fn sync_origins(&self) -> io::Result<()> {
        let mut origins = self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !origins.as_ref().is_some_and(|origins| origins.unsynced) {
            return Ok(());
        }
        #[cfg(feature = "test-hooks")]
        {
            let mut faults = self.origin_faults.lock().unwrap();
            if faults.syncs > 0 {
                faults.syncs -= 1;
                return Err(io::Error::from_raw_os_error(faults.sync_errno));
            }
        }
        self.sync_paths_locked(origins.as_mut())
    }

    /// The symlink [`Self::note_symlink`] noted could not be made: its line
    /// is taken back, or stays as a stale record (which `manifest` allows)
    /// if that fails or another line came after it.
    pub fn unnote_symlink(&self, noted: NotedSymlink) {
        self.cut_origin(noted.start, noted.end);
    }

    /// Cuts `origins` back to `start`, if it ends at `end`.
    fn cut_origin(&self, start: u64, end: u64) {
        let origins = self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(origins) = origins.as_ref() else {
            return;
        };
        let result = origins.file.metadata().and_then(|meta| {
            (meta.len() == end)
                .then(|| origins.file.set_len(start))
                .transpose()
        });
        if let Err(error) = result {
            tracing::warn!("cannot cut {}: {error}", self.origins_path.display());
        }
    }

    /// Appends `line` to `origins`; returns where it starts. If the write
    /// fails and `cut` is set, the bytes it left are cut off, so that the next
    /// line does not join a half one.
    fn append_origin(&self, line: &str, cut: bool) -> io::Result<u64> {
        let mut origins = self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if origins.is_none() {
            *origins = Some(Origins {
                file: fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.origins_path)?,
                unsynced: true,
            });
        }
        let origins = origins.as_mut().expect("opened above");
        origins.unsynced = true;
        let start = origins.file.metadata()?.len();
        let written = {
            #[cfg(feature = "test-hooks")]
            let fault = {
                let mut faults = self.origin_faults.lock().unwrap();
                (faults.appends > 0).then(|| {
                    faults.appends -= 1;
                    (faults.append_errno, faults.short)
                })
            };
            #[cfg(feature = "test-hooks")]
            if let Some((errno, short)) = fault {
                let half = if short { line.len() / 2 } else { 0 };
                io::Write::write_all(&mut origins.file, &line.as_bytes()[..half])
                    .and_then(|()| Err(io::Error::from_raw_os_error(errno)))
            } else {
                io::Write::write_all(&mut origins.file, line.as_bytes())
            }
            #[cfg(not(feature = "test-hooks"))]
            io::Write::write_all(&mut origins.file, line.as_bytes())
        };
        if let Err(error) = written {
            if cut && let Err(cut_error) = origins.file.set_len(start) {
                tracing::warn!("cannot cut {}: {cut_error}", self.origins_path.display());
            }
            return Err(error);
        }
        Ok(start)
    }

    /// Replaces the manifest with `text` (see `manifest`), and makes it and
    /// `origins` durable: synced, with the state directory. Call it without
    /// the store lock, as it waits for the disk. A failure is only logged,
    /// like [`Self::note_staging_origin`].
    pub fn write_manifest(&self, text: &str) {
        let temporary = self.manifest_path.with_extension("new");
        let result = (|| {
            let mut file = overlay_index::create_temporary(&temporary)?;
            io::Write::write_all(&mut file, text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, &self.manifest_path)?;
            self.sync_paths()
        })();
        if let Err(error) = result {
            tracing::warn!("cannot write {}: {error}", self.manifest_path.display());
        }
    }

    /// Syncs `origins` and the state directory, so that the lines written so
    /// far, and a manifest renamed into place, survive a crash of the
    /// machine. Lines are not synced one by one: that would add a disk wait
    /// to the first write of every file.
    pub fn sync_paths(&self) -> io::Result<()> {
        let mut origins = self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.sync_paths_locked(origins.as_mut())
    }

    /// Like [`Self::sync_paths`], for an application's `fsync`: does nothing
    /// if every line of `origins` is synced already, and only logs a failure,
    /// like [`Self::note_staging_origin`].
    pub fn sync_new_origins(&self) {
        let mut origins = self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !origins.as_ref().is_some_and(|origins| origins.unsynced) {
            return;
        }
        if let Err(error) = self.sync_paths_locked(origins.as_mut()) {
            tracing::warn!("cannot sync {}: {error}", self.origins_path.display());
        }
    }

    /// The caller holds the `origins` mutex until the state directory is
    /// synced too, so `unsynced` is never false too early.
    fn sync_paths_locked(&self, mut origins: Option<&mut Origins>) -> io::Result<()> {
        if let Some(origins) = &origins {
            origins.file.sync_data()?;
            #[cfg(feature = "test-hooks")]
            self.origin_syncs
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let state_dir = self
            .manifest_path
            .parent()
            .ok_or_else(|| io::Error::other("the manifest has no directory"))?;
        sync_dir(state_dir)?;
        if let Some(origins) = &mut origins {
            origins.unsynced = false;
        }
        Ok(())
    }

    /// Deletes the manifest and `origins` once nothing is dirty: they
    /// describe staging files that are gone.
    fn forget_paths(&self) {
        let mut origins = self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *origins = None;
        for file in [&self.manifest_path, &self.origins_path] {
            if let Err(error) = remove_if_present(file) {
                tracing::warn!("cannot delete {}: {error}", file.display());
            }
        }
    }

    fn next_file_name(&self) -> String {
        self.next_file.fetch_add(1, Ordering::Relaxed).to_string()
    }

    /// Queues an inode that lost a directory entry, so its staging file can be
    /// deleted once it is unlinked and closed.
    pub fn add_orphan(&self, ino: INodeNo) {
        self.classifier.note_orphan(ino);
        self.state().orphans.insert(ino);
    }

    /// Records that a snapshot uploaded the file `ino`, pinned at
    /// `generation`, as `file_id`.
    pub fn note_upload(&self, ino: INodeNo, generation: u64, file_id: FileId) {
        self.state().uploads.insert(ino, (generation, file_id));
    }

    /// What the last snapshot uploaded of the file `ino`: the generation it
    /// had, and the id of its content.
    pub fn uploaded(&self, ino: INodeNo) -> Option<(u64, FileId)> {
        self.state().uploads.get(&ino).cloned()
    }

    /// Takes every recorded upload, for a checkout.
    pub fn take_uploads(&self) -> HashMap<INodeNo, (u64, FileId)> {
        std::mem::take(&mut self.state().uploads)
    }

    /// Every queued orphan.
    pub fn orphans(&self) -> Vec<INodeNo> {
        self.state().orphans.iter().copied().collect()
    }

    /// Takes `ino` out of the queue: the caller cleans up after it.
    pub fn drop_orphan(&self, ino: INodeNo) {
        self.state().orphans.remove(&ino);
    }

    /// Takes every queued orphan; the caller re-queues those still open.
    pub fn take_orphans(&self) -> Vec<INodeNo> {
        std::mem::take(&mut self.state().orphans)
            .into_iter()
            .collect()
    }
}

impl Overlay {
    /// Removes in the store the parent links of the queued detachments (see
    /// [`Self::take_detached`]). Runs under the snapshot's or checkout's
    /// `lock_all`.
    pub fn settle_detached(&self, nodes: &mut impl Reachable) {
        for (ino, parent) in self.take_detached() {
            nodes.detach(ino, parent);
            if let Some(reach) = nodes.reach_of(ino) {
                // A name of it is gone: its link count changed, which the
                // kernel may still show from before.
                self.invalidations
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .attributes
                    .insert(ino);
                // Its last name went this way: the cleanup of closed,
                // unlinked inodes takes it (and its bytes, once no record
                // names them).
                if !reach.named {
                    self.add_orphan(ino);
                }
            }
        }
    }

    /// Deletes the staging files of queued orphans that no entry and no
    /// handle reaches any more, and re-queues those still open. Runs under
    /// the snapshot's or checkout's `lock_all`.
    pub fn clean_orphans(&self, nodes: &mut impl Reachable) {
        for ino in self.take_orphans() {
            let Some(reach) = nodes.reach_of(ino) else {
                self.classifier.forget(ino);
                continue;
            };
            if reach.named {
                // Renamed, not removed.
                continue;
            }
            if reach.open {
                self.add_orphan(ino);
                continue;
            }
            self.classifier.forget(ino);
            if let Some(mut file) = nodes.unreached_file(ino) {
                file.discard_unreachable_staging();
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod fifo_tests {
    use std::time::Duration;

    use super::*;

    type Step = fn(&Path) -> String;
    type Make = fn(&Path);

    fn mkfifo(path: &Path) {
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            path,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
    }

    fn run_with_fifo_at(name: &str, step: Step) -> Option<String> {
        run_with_at(name, mkfifo, step)
    }

    /// Runs `step` on a new state directory in which `make` made `name`.
    fn run_with_at(name: &str, make: Make, step: Step) -> Option<String> {
        let name = name.to_owned();
        run_in_state(move |state| {
            make(&state.join(name));
            step(state)
        })
    }

    /// Runs `step` on a new state directory; `None` if it has not returned
    /// after 5 s. A step stuck on a FIFO leaves its thread blocked, and the
    /// directory leaked for it; the test process ends both when it exits.
    fn run_in_state<T: Send + 'static>(
        step: impl FnOnce(&Path) -> T + Send + 'static,
    ) -> Option<T> {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_owned();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(step(&state));
        });
        let result = receiver.recv_timeout(Duration::from_secs(5)).ok();
        if result.is_none() {
            std::mem::forget(dir);
        }
        result
    }

    /// Makes the `nth` open of `path` by `open_regular` on this thread find
    /// what `make` put in its place after the check.
    fn swap_at_open(path: &Path, nth: usize, make: Make) {
        let path = path.to_owned();
        let mut seen = 0;
        overlay_index::BETWEEN_CHECK_AND_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |opened| {
                seen += usize::from(opened == path);
                if seen < nth {
                    return false;
                }
                let _ = fs::remove_file(&path);
                make(&path);
                true
            }));
        });
    }

    /// A state file that turns into something else between `open_regular`'s
    /// check and its open fails with an error of the kind the open gave, or
    /// `InvalidInput`, that names it. A file that goes is no missing file:
    /// the index would read as empty, and its files be set aside. It does not
    /// block, and a link there makes no file where it points.
    #[test]
    fn a_state_file_swapped_after_its_check_fails_without_blocking() {
        type Swapped = fn(&Path) -> io::Result<()>;
        let kind = |errno| io::Error::from_raw_os_error(errno).kind();
        let rows: Vec<(&str, Option<io::ErrorKind>, Swapped)> = vec![
            (
                "an index read that goes after the check",
                Some(io::ErrorKind::InvalidInput),
                |state| {
                    let index = state.join("index");
                    fs::write(&index, "")?;
                    swap_at_open(&index, 1, |_| {});
                    overlay_index::load_checked(&index).map(drop)
                },
            ),
            (
                "a FIFO at an index read",
                Some(io::ErrorKind::InvalidInput),
                |state| {
                    let index = state.join("index");
                    fs::write(&index, "")?;
                    // Opened for reading, the FIFO opens: only the check of
                    // the open file refuses it.
                    swap_at_open(&index, 1, mkfifo);
                    overlay_index::load_checked(&index).map(drop)
                },
            ),
            (
                "the file a linked index leads to goes after the check",
                Some(io::ErrorKind::InvalidInput),
                |state| {
                    let (index, target) = (state.join("index"), state.join("target"));
                    fs::write(&target, "")?;
                    std::os::unix::fs::symlink(&target, &index)?;
                    let gone = target.clone();
                    overlay_index::BETWEEN_CHECK_AND_OPEN.with(|hook| {
                        *hook.borrow_mut() = Some(Box::new(move |_| {
                            let _ = fs::remove_file(&gone);
                            true
                        }));
                    });
                    let opened =
                        overlay_index::Journal::open_with(&index, BTreeMap::new(), BTreeSet::new());
                    if target.exists() {
                        return Err(io::Error::other("made the file the link leads to again"));
                    }
                    opened.map(drop)
                },
            ),
            (
                "a link at an index created",
                Some(kind(libc::ELOOP)),
                |state| {
                    let index = state.join("index");
                    swap_at_open(&index, 1, |path| {
                        std::os::unix::fs::symlink(path.with_extension("made"), path).unwrap();
                    });
                    let opened =
                        overlay_index::Journal::open_with(&index, BTreeMap::new(), BTreeSet::new());
                    if index.with_extension("made").exists() {
                        return Err(io::Error::other("made the file the link points to"));
                    }
                    opened.map(drop)
                },
            ),
            (
                "a link in place of an index opened to append",
                Some(kind(libc::ELOOP)),
                |state| {
                    let index = state.join("index");
                    fs::write(&index, "")?;
                    swap_at_open(&index, 1, |path| {
                        std::os::unix::fs::symlink(path.with_extension("made"), path).unwrap();
                    });
                    let opened =
                        overlay_index::Journal::open_with(&index, BTreeMap::new(), BTreeSet::new());
                    if index.with_extension("made").exists() {
                        return Err(io::Error::other("made the file the link points to"));
                    }
                    opened.map(drop)
                },
            ),
            (
                "a directory at an index appended to",
                Some(io::ErrorKind::IsADirectory),
                |state| {
                    let index = state.join("index");
                    fs::write(&index, "")?;
                    swap_at_open(&index, 1, |path| fs::create_dir(path).unwrap());
                    overlay_index::Journal::open_with(&index, BTreeMap::new(), BTreeSet::new())
                        .map(drop)
                },
            ),
            (
                "a FIFO at an index reopened after a rewrite",
                Some(kind(libc::ENXIO)),
                |state| {
                    let index = state.join("index");
                    let mut journal = overlay_index::Journal::open(&index, BTreeMap::new())?;
                    journal.mark_broken();
                    swap_at_open(&index, 1, mkfifo);
                    journal.repair()
                },
            ),
            (
                "a FIFO at the modes opened after a rewrite",
                None,
                |state| {
                    let modes = state.join(crate::mode_store::FILE_NAME);
                    // No header: the start rewrites it, then opens it to
                    // append.
                    fs::write(&modes, "x\n")?;
                    // The first open is the load's read.
                    swap_at_open(&modes, 2, mkfifo);
                    let log = tempfile::NamedTempFile::new()?;
                    let subscriber = tracing_subscriber::fmt()
                        .with_ansi(false)
                        .with_writer(log.reopen()?)
                        .finish();
                    let store = crate::telemetry::with_test_subscriber(subscriber, || {
                        crate::mode_store::ModeStore::open(state)
                    })?;
                    if store.appends() {
                        return Err(io::Error::other("appends to what took the log's place"));
                    }
                    let said = fs::read_to_string(log.path())?;
                    let warning = said.lines().find(|line| line.contains("for appending"));
                    if !warning.is_some_and(|line| line.contains(&*modes.to_string_lossy())) {
                        return Err(io::Error::other(format!(
                            "no warning names the file: {said}"
                        )));
                    }
                    Ok(())
                },
            ),
        ];
        let mut wrong = Vec::new();
        for (case, expected, step) in rows {
            let ran = run_in_state(move |state| {
                let result = step(state);
                let swapped =
                    overlay_index::BETWEEN_CHECK_AND_OPEN.with(|hook| hook.borrow().is_none());
                (result, swapped, state.to_owned())
            });
            let Some((result, swapped, state)) = ran else {
                wrong.push(format!("{case}: blocked"));
                continue;
            };
            if !swapped {
                wrong.push(format!(
                    "{case}: no open of the path through `open_regular` to swap at (did the \
                     caller stop using it?)"
                ));
            }
            match (result, expected) {
                (Ok(()), None) => {}
                (Err(error), Some(kind)) => {
                    if error.kind() != kind {
                        wrong.push(format!("{case}: {:?}, not {kind:?}: {error}", error.kind()));
                    }
                    // Every row that fails is of the index.
                    let index = state.join("index");
                    if !error.to_string().contains(&*index.to_string_lossy()) {
                        wrong.push(format!("{case}: does not name the index: {error}"));
                    }
                }
                (result, _) => wrong.push(format!("{case}: {result:?}")),
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// A FIFO in place of any file the start reads or opens there, the index
    /// aside, fails or is skipped instead of blocking the start until
    /// something opens its other end. `lost-*` stands for what
    /// `sync_lost_dirs`, which every writable start runs, skips.
    #[test]
    fn a_fifo_among_the_state_files_does_not_block_the_start() {
        // The owner, modes and clean-times files are in
        // `a_state_file_of_another_kind_fails_without_blocking`.
        let steps: [(&str, Step); 3] = [
            ("lock", |state| {
                format!("{:?}", lock_state_dir(state).map(drop))
            }),
            ("index.reserve", |state| {
                let index = state.join("index");
                format!(
                    "{:?}",
                    overlay_index::Journal::open(&index, BTreeMap::new()).map(drop)
                )
            }),
            ("lost-1", |state| format!("{:?}", sync_lost_dirs(state))),
        ];
        for (name, step) in steps {
            let result =
                run_with_fifo_at(name, step).unwrap_or_else(|| panic!("a FIFO at {name} blocked"));
            // A lock the start must take is refused, not taken as missing.
            if name == "lock" {
                assert!(result.contains("InvalidInput"), "{name}: {result}");
            }
        }
    }

    /// A FIFO, a socket or a directory in place of a state file that the
    /// start reads, or that it appends to, fails the start with an error that
    /// names it, or (the clean times, the bytes of a rules file) is taken as
    /// unreadable, instead of blocking until something opens a FIFO's other
    /// end.
    #[test]
    fn a_state_file_of_another_kind_fails_without_blocking() {
        let kinds: [(&str, Make); 3] = [
            ("FIFO", mkfifo),
            ("socket", |path| {
                drop(std::os::unix::net::UnixListener::bind(path).unwrap());
            }),
            ("directory", |path| fs::create_dir(path).unwrap()),
        ];
        // The name, whether the start must fail on it, and the step.
        let steps: [(&str, bool, Step); 7] = [
            (OWNER, true, |state| {
                format!("{:?}", check_owner(state, &WorkspaceRef::new("r", "w")))
            }),
            (crate::mode_store::FILE_NAME, true, |state| {
                format!("{:?}", crate::mode_store::ModeStore::open(state).map(drop))
            }),
            ("index", true, |state| {
                format!(
                    "{:?}",
                    overlay_index::Journal::open_with(
                        &state.join("index"),
                        BTreeMap::new(),
                        BTreeSet::new()
                    )
                    .map(drop)
                )
            }),
            ("index", true, |state| {
                format!("{:?}", overlay_index::cut_torn_tail(&state.join("index")))
            }),
            ("index", true, |state| {
                let marks = [("a".to_owned(), "b".to_owned())];
                format!(
                    "{:?}",
                    overlay_index::append_marks(&state.join("index"), &marks)
                )
            }),
            (crate::clean_times::FILE_NAME, false, |state| {
                drop(crate::clean_times::CleanTimes::open(state));
                String::new()
            }),
            // Unreadable: the rules are unknown, not empty.
            ("rules", false, |state| {
                match crate::classify::read_rules(&state.join("rules")) {
                    None => String::new(),
                    Some(bytes) => format!("read {bytes:?}"),
                }
            }),
        ];
        let mut wrong = Vec::new();
        for (kind, make) in kinds {
            for (index, (name, must_fail, step)) in steps.into_iter().enumerate() {
                let Some(result) = run_with_at(name, make, step) else {
                    wrong.push(format!("{kind} at {name} (step {index}) blocked"));
                    continue;
                };
                let right = if must_fail {
                    result.contains("InvalidInput") && result.contains(name)
                } else {
                    result.is_empty()
                };
                if !right {
                    wrong.push(format!("{kind} at {name} (step {index}): {result}"));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The same for the temporary names that a start writes and renames
    /// into place.
    #[test]
    fn a_fifo_at_a_temporary_name_does_not_block_the_start() {
        let steps: [(&str, Step); 3] = [
            (OWNER_IN_PROGRESS, |state| {
                format!("{:?}", note_owner(state, &WorkspaceRef::new("r", "w")))
            }),
            (crate::mode_store::TEMPORARY_NAME, |state| {
                // No header: the start rewrites it.
                fs::write(state.join(crate::mode_store::FILE_NAME), "x\n").unwrap();
                format!("{:?}", crate::mode_store::ModeStore::open(state).map(drop))
            }),
            ("clean-times.tmp", |state| {
                // A torn last line: the start compacts it.
                fs::write(state.join(crate::clean_times::FILE_NAME), "torn").unwrap();
                drop(crate::clean_times::CleanTimes::open(state));
                String::new()
            }),
        ];
        let blocked: Vec<_> = steps
            .into_iter()
            .filter(|&(name, step)| run_with_fifo_at(name, step).is_none())
            .map(|(name, _)| name)
            .collect();
        assert!(
            blocked.is_empty(),
            "a FIFO blocked the start at {blocked:?}"
        );
    }

    /// A writable start refuses a lock that is not a regular file the way a
    /// read-only start does: naming the path, and without making a file
    /// where a link that leads nowhere points.
    #[test]
    fn a_writable_start_refuses_a_lock_that_is_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("lock");
        mkfifo(&lock);
        let error = lock_state_dir(dir.path()).map(drop).unwrap_err();
        let fifo_message = error.to_string();

        let dir2 = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("made-by-jjfsd");
        std::os::unix::fs::symlink(&target, dir2.path().join("lock")).unwrap();
        let dangling = lock_state_dir(dir2.path()).map(drop);
        assert!(
            dangling.is_err() && !target.exists(),
            "dangling lock link: {dangling:?}, target made: {}",
            target.exists()
        );
        assert!(
            fifo_message.contains(&*lock.to_string_lossy()),
            "FIFO lock error names no path: {fifo_message:?}"
        );
    }

    /// The modes store's error names its path once.
    #[test]
    fn the_modes_error_names_the_path_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::mode_store::FILE_NAME);
        fs::create_dir(&path).unwrap();
        let message = crate::mode_store::ModeStore::open(dir.path())
            .map(drop)
            .unwrap_err()
            .to_string();
        assert_eq!(
            message.matches(&*path.to_string_lossy()).count(),
            1,
            "{message}"
        );
    }

    /// A link that leads nowhere at a state file the start opens for writing
    /// makes no file outside the state directory.
    #[test]
    fn a_dangling_link_makes_no_file_outside_the_state_dir() {
        let outside = tempfile::tempdir().unwrap();
        let mut made = Vec::new();
        for name in ["lock", crate::clean_times::FILE_NAME, "index.reserve"] {
            let dir = tempfile::tempdir().unwrap();
            let target = outside.path().join(name);
            std::os::unix::fs::symlink(&target, dir.path().join(name)).unwrap();
            match name {
                "lock" => drop(lock_state_dir(dir.path())),
                "index.reserve" => overlay_index::fill_reserve(&dir.path().join("index")),
                _ => drop(crate::clean_times::CleanTimes::open(dir.path())),
            }
            if target.exists() {
                made.push(name);
            }
        }
        assert!(
            made.is_empty(),
            "files made outside the state dir through {made:?}"
        );
    }
}
