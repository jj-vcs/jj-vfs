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
//! * Written bytes live in staging files under `<state dir>/staging`; a crash
//!   before a snapshot loses them from the workspace (no write-ahead log for
//!   the demo). [`Overlay::new`] never deletes what a previous run left: it
//!   moves it, with the `manifest` and `origins` files that name the staging
//!   files' paths (see `manifest`), to `<state dir>/lost-<unix seconds>/` and
//!   logs the path, so a user can still put the changes back by hand. `<state
//!   dir>/overlay` ([`OVERLAY_DIR_NAME`], reserved for ignored files) is never
//!   moved.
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
//! * Unlinked files that are still open keep their staging file. Their inodes
//!   are queued as orphans and their staging files deleted by the next snapshot
//!   or checkout that finds them closed.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use core_vfs_reimpl::inode::InodeKind;
use core_vfs_reimpl::locking::LockedInodes;
use core_vfs_reimpl::types::INodeNo;

use crate::backends::jj_file::JjFile;
use crate::cas::FileId;
use crate::cas::TreeId;
use crate::control::DirtySignal;
use crate::manifest;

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

/// The dirty state of one served workspace. jjfsd registers it in
/// core_vfs_reimpl's `Extensions` as `Arc<Overlay>`, next to the `CasClient`.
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
    next_file: AtomicU64,
    /// Holds the `flock` on the state directory.
    _lock: fs::File,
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
        if !entry.file_name().as_bytes().starts_with(b"lost-") {
            continue;
        }
        if let Err(error) = sync_dir(&entry.path()) {
            tracing::warn!("cannot sync {}: {error}", entry.path().display());
        }
    }
    Ok(())
}

/// Takes an exclusive, non-blocking `flock` on `<state_dir>/lock`.
fn lock_state_dir(state_dir: &Path) -> io::Result<fs::File> {
    let path = state_dir.join("lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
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

/// Reserved for the ignored-files overlay. Never a leftover: [`Overlay::new`]
/// does not move it on restart.
pub const OVERLAY_DIR_NAME: &str = "overlay";

/// The directories under the state directory that a restart moves aside.
/// [`OVERLAY_DIR_NAME`] is never in this list: it will hold ignored build
/// outputs that no snapshot reads, so they must survive a restart.
const LEFTOVER_DIRS: [&str; 2] = ["staging", "pins"];

/// Whether `path` is a non-empty directory or file.
fn has_content(path: &Path) -> io::Result<bool> {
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
/// `<state_dir>/lost-<unix seconds>/`, keeping its name.
fn move_leftovers_aside(state_dir: &Path, paths: &[&Path]) -> io::Result<()> {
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
    if let Some(lost) = lost {
        tracing::warn!(
            "an earlier jjfsd left writes no snapshot saw; they are in {}, where `{}` and `{}` \
             name the path of each staging file",
            lost.display(),
            manifest::MANIFEST,
            manifest::ORIGINS,
        );
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

impl Overlay {
    /// An overlay on `root_tree_id` with its files under `state_dir`, which is
    /// created if missing. Fails if another overlay (another jjfsd) holds the
    /// state directory. Files left by an earlier run are moved aside to a
    /// `lost-<unix seconds>` directory, never deleted.
    pub fn new(state_dir: &Path, root_tree_id: TreeId, signal: DirtySignal) -> io::Result<Self> {
        create_state_dir(state_dir)?;
        let lock = lock_state_dir(state_dir)?;
        let [staging_name, pins_name] = LEFTOVER_DIRS;
        let staging_dir = state_dir.join(staging_name);
        let pins_dir = state_dir.join(pins_name);
        let manifest_path = state_dir.join(manifest::MANIFEST);
        let origins_path = state_dir.join(manifest::ORIGINS);
        move_leftovers_aside(
            state_dir,
            &[&staging_dir, &pins_dir, &manifest_path, &origins_path],
        )?;
        for dir in [&staging_dir, &pins_dir] {
            fs::create_dir_all(dir)?;
        }
        // Empty ones were not moved aside; they describe nothing.
        for file in [&manifest_path, &origins_path] {
            remove_if_present(file)?;
        }
        // Syncing `staging/` (on fsync) makes its entries durable, not its
        // own entry, made fresh here: sync the state directory too, so that a
        // synced staging file has a name after a crash of the machine. The
        // `lost-*` directories go first: what moved there is then durable in
        // its new place before it is gone from the old one.
        sync_lost_dirs(state_dir)?;
        sync_dir(state_dir)?;
        Ok(Self {
            state: Mutex::new(OverlayState {
                generation: 0,
                dirty_announced: false,
                root_tree_id,
                orphans: BTreeSet::new(),
                uploads: HashMap::new(),
                clean_through: Some(0),
                checkouts_closed: false,
                checkout_phase: CheckoutPhase::Idle,
                checkout_target: None,
            }),
            signal,
            staging_dir,
            pins_dir,
            manifest_path,
            origins_path,
            origins: Mutex::new(None),
            next_file: AtomicU64::new(1),
            _lock: lock,
        })
    }

    fn state(&self) -> MutexGuard<'_, OverlayState> {
        // The state stays consistent at every await-free step, so a panic
        // elsewhere must not take the overlay down with it.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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

    /// Announces the workspace dirty again, after a snapshot that cleared
    /// `dirty_announced` failed: the changes it saw are still there.
    pub fn reannounce(&self) {
        let mut state = self.state();
        state.dirty_announced = true;
        self.signal.raise();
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
        if state.clean_through != Some(state.generation) {
            return None;
        }
        state.dirty_announced = false;
        state.checkout_phase = CheckoutPhase::Idle;
        Some(SnapshotStart {
            snapshot_gen: state.generation,
            base_root_tree_id: state.root_tree_id.clone(),
        })
    }

    /// Whether no mutation happened since everything was retired; `false`
    /// means "maybe dirty", so callers walk to find out.
    pub fn is_known_clean(&self) -> bool {
        let state = self.state();
        state.clean_through == Some(state.generation)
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

    /// A fresh path for a pinned copy of a staging file, made by the
    /// snapshot walk for an upload outside the store lock.
    pub fn new_pin_path(&self) -> PathBuf {
        self.pins_dir.join(self.next_file_name())
    }

    /// Notes in `origins` what the staging file `staging` was made for (see
    /// `manifest`). A failure is only logged: the change itself is made, and
    /// the note only helps a recovery by hand.
    pub fn note_staging_origin(&self, staging: &Path, origin: manifest::Origin<'_>) {
        let mut origins = self
            .origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = (|| {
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
            io::Write::write_all(
                &mut origins.file,
                manifest::origin_line(staging, origin).as_bytes(),
            )
        })();
        if let Err(error) = result {
            tracing::warn!(
                "cannot note the path of {} in {}: {error}",
                staging.display(),
                self.origins_path.display()
            );
        }
    }

    /// Replaces the manifest with `text` (see `manifest`), and makes it and
    /// `origins` durable: synced, with the state directory. Call it without
    /// the store lock, as it waits for the disk. A failure is only logged,
    /// like [`Self::note_staging_origin`].
    pub fn write_manifest(&self, text: &str) {
        let temporary = self.manifest_path.with_extension("new");
        let result = (|| {
            let mut file = fs::File::create(&temporary)?;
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
        self.state().orphans.insert(ino);
    }

    /// Records that a snapshot uploaded the file `ino`, pinned at
    /// `generation`, as `file_id`.
    pub fn note_upload(&self, ino: INodeNo, generation: u64, file_id: FileId) {
        self.state().uploads.insert(ino, (generation, file_id));
    }

    /// Takes every recorded upload, for a checkout.
    pub fn take_uploads(&self) -> HashMap<INodeNo, (u64, FileId)> {
        std::mem::take(&mut self.state().uploads)
    }

    /// Takes every queued orphan; the caller re-queues those still open.
    pub fn take_orphans(&self) -> Vec<INodeNo> {
        std::mem::take(&mut self.state().orphans)
            .into_iter()
            .collect()
    }
}

impl Overlay {
    /// Deletes the staging files of queued orphans that no entry and no
    /// handle reaches any more, and re-queues those still open. Runs under
    /// the snapshot's or checkout's `lock_all`.
    pub fn clean_orphans(&self, locked: &mut LockedInodes<'_>) {
        for ino in self.take_orphans() {
            let Ok(inode) = locked.get_mut(ino) else {
                continue;
            };
            if !inode.parents.is_empty() {
                // Renamed, not removed.
                continue;
            }
            let InodeKind::File {
                backend,
                open_count,
                ..
            } = &mut inode.kind
            else {
                continue;
            };
            if *open_count > 0 {
                self.add_orphan(ino);
                continue;
            }
            if let Some(file) = backend
                .as_any_mut()
                .and_then(|any| any.downcast_mut::<JjFile>())
            {
                file.discard_staging();
            }
        }
    }
}
