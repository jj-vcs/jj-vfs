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

//! The times a clean (tracked, unchanged) file showed, kept across restarts.
//!
//! A clean file, symlink or directory has no timestamps in the tree, so jjfsd
//! shows the clock of its first `getattr`. Without this store a restart forgot
//! them, every file showed the new mount time, and `cargo build` rebuilt every
//! crate. Directories matter too: a build script that asks cargo to watch a
//! directory (`rerun-if-changed`) is rerun when its mtime moves.
//!
//! * One file, `<state dir>/clean-times`, of tab-separated lines appended as
//!   times are first shown: `<path> <id in hex> <f|x> <seconds> <nanos>` (`x`
//!   for an executable file; the id of a symlink or a directory is tagged
//!   `symlink:` or `tree:` before it is hexed). Fields escape `\`, tab, newline
//!   and carriage return. The last line for a path wins.
//! * Invariant: a record on disk for a path is never older than the newest time
//!   shown for that path since it was written. So every place that shows a new
//!   time for a path (a first stat, a checkout that retires or replaces a file,
//!   a file made dirty, created, renamed away or removed) either persists that
//!   time at once or forgets the path. A forgotten path shows the clock at its
//!   next stat, which is later than any time shown before. A file that ends
//!   late (a checkout removed it while a program held it open) drops only a
//!   record that can be its own ([`CleanTimes::forget_own`]): by then another
//!   file can stand at the path, with a time that was shown.
//! * A directory's record carries its tree id, and its time is the last time
//!   its own entry list changed (a name added, removed or replaced, through a
//!   mount or a checkout; not a change deeper down). A change of that list
//!   persists the new time at once (or forgets the path), and a checkout that
//!   gives the directory a new tree id stores the time it keeps under the new
//!   id, so a record never outlives its listing. An overlay (ignored) directory
//!   is not a tree directory and keeps no time here.
//! * A record applies only while the path still has the same content id and
//!   executable bit; otherwise the file's content changed, and the time is the
//!   clock again, so it moves forward (a revert to older content too).
//! * Records are written lazily, one `write` each when a file is first stat'ed
//!   (no fsync, and no buffer outside a checkout, which batches its lines: a
//!   killed jjfsd loses nothing outside a batch, a power loss costs the tail,
//!   which only means those files show a later time; a directory whose time
//!   moved forward may show the older time it had before, as no line is
//!   synced). The store holds no user data: a lost or corrupt line costs a
//!   rebuild, never a write.
//! * New directories and symlinks, which no tree has, are kept here too, for
//!   jjfsd, whose restart brings them back, unlike that of `jjfsd-legacy`.
//!   Their paths are those in the mount. The id says what they are:
//!   `new-directory:<mode in octal>`, followed by `:<number of entries>` if the
//!   time counts, or `new-symlink:<target>`. An id that a jjfsd does not know
//!   matches nothing, so one that has no use for these lines reads past them.
//!   If the file is lost, such a directory shows 0755 after a restart.
//! * Only the mtime is kept. After a restart the atime and the ctime show the
//!   stored mtime too.
//! * Bounded: at load the file is rewritten (temporary file and rename) when it
//!   has many more lines than live paths, and at most [`MAX_RECORDS`] paths are
//!   kept, the oldest times dropped first (their files then show a later time,
//!   the safe direction). A line that does not parse is dropped.
//! * When the file cannot be kept up to date (an append fails, or a torn file
//!   cannot be rewritten) it is removed: a stale file would bring older times
//!   back, a missing one costs only rebuild checks.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::io::Write as _;
use std::ops::Bound;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;
use std::time::SystemTime;

use crate::cas::FileId;
use crate::cas::SymlinkId;
use crate::cas::TreeId;

/// Name of the store under the state directory.
pub const FILE_NAME: &str = "clean-times";

/// Most paths the store keeps.
pub const MAX_RECORDS: usize = 1_000_000;

/// A load rewrites the file when it holds more than this many lines per live
/// record (plus a floor), so repeated first stats of changing files cannot
/// grow it for ever.
const SLACK_FACTOR: usize = 2;
const SLACK_FLOOR: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    /// The raw content id.
    id: Vec<u8>,
    executable: bool,
    time: SystemTime,
}

/// The id a symlink's record carries: tagged, so a file and a symlink that
/// share a blob id never match each other's record.
fn symlink_key(symlink_id: &SymlinkId) -> Vec<u8> {
    let mut key = b"symlink:".to_vec();
    key.extend_from_slice(symlink_id.as_bytes());
    key
}

/// The id a directory's record carries: tagged, so it never matches a file's
/// or a symlink's record.
fn tree_key(tree_id: &TreeId) -> Vec<u8> {
    let mut key = b"tree:".to_vec();
    key.extend_from_slice(tree_id.as_bytes());
    key
}

const NEW_DIRECTORY: &str = "new-directory:";
const NEW_SYMLINK: &str = "new-symlink:";

/// The mode of a new directory that needs no record.
pub const DEFAULT_MODE: u16 = 0o755;

/// What is kept of a directory that no tree has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewDirectory {
    pub mode: u16,
    /// Its time, and how many entries it had. With another number after a
    /// restart (an empty directory in it does not come back) the time is an
    /// old one.
    pub time: Option<(usize, SystemTime)>,
}

impl NewDirectory {
    fn record(self) -> Record {
        let mode = format!("{NEW_DIRECTORY}{:o}", self.mode);
        let (id, time) = match self.time {
            Some((entries, time)) => (format!("{mode}:{entries}"), time),
            None => (mode, SystemTime::UNIX_EPOCH),
        };
        Record {
            id: id.into_bytes(),
            executable: false,
            time,
        }
    }

    fn of(record: &Record) -> Option<Self> {
        let id = std::str::from_utf8(&record.id).ok()?;
        let rest = id.strip_prefix(NEW_DIRECTORY)?;
        let (mode, entries) = match rest.split_once(':') {
            Some((mode, entries)) => (mode, Some(entries.parse().ok()?)),
            None => (rest, None),
        };
        let mode = u16::from_str_radix(mode, 8).ok()?;
        (mode <= 0o7777).then_some(Self {
            mode,
            time: entries.map(|entries| (entries, record.time)),
        })
    }
}

fn new_symlink_key(target: &str) -> Vec<u8> {
    format!("{NEW_SYMLINK}{target}").into_bytes()
}

impl Record {
    /// Whether it is of an entry that no tree has.
    fn is_of_new(&self) -> bool {
        let tags = [NEW_DIRECTORY, NEW_SYMLINK];
        tags.iter().any(|tag| self.id.starts_with(tag.as_bytes()))
    }

    /// Without the record of a new directory its mode is lost, not only a time.
    fn may_go(&self) -> bool {
        !self.id.starts_with(NEW_DIRECTORY.as_bytes())
    }
}

/// The records of new entries at a path and below it, to be put at another.
pub struct NewEntries {
    /// With what follows the path in theirs.
    below: Vec<(String, Record)>,
}

/// Tombstones that removed a held record are fsynced in batches of this many.
const SYNC_BATCH: usize = 1024;

/// A batch writes out its lines early once they reach this size.
const BATCH_BYTES: usize = 1 << 20;

struct Inner {
    /// Sorted, so a subtree is a key range.
    records: BTreeMap<String, Record>,
    path: PathBuf,
    /// Lines in the file, live or not.
    lines: usize,
    /// In a batch (a checkout is applying), lines wait here and are written
    /// at its end, one `write` instead of one per file.
    batching: bool,
    buffer: String,
    /// Tombstones appended since the last fsync that removed a held record.
    unsynced: usize,
    /// The file was replaced, and the sync of its directory failed: a power
    /// loss can bring the old file back. The next sync makes up for it.
    dir_unsynced: bool,
    /// How often the file was replaced.
    rewrites: u64,
    /// A sync of the file failed. The kernel can call the next one a success,
    /// so only a new file makes up for it.
    rewrite_owed: bool,
    /// Tree paths whose entries a rename moved away. A file or symlink still
    /// holding an origin path at or below one is no longer there, so no time
    /// is recorded for it, until a successful checkout gives the nodes it
    /// visits their current paths (see [`CleanTimes::placed_again`]). A failed
    /// or refused checkout, and any that keeps a change (it does not descend
    /// into it), leave the paths.
    ///
    /// A `JjFile` also has its own `moved` flag, and both are needed: the flag
    /// follows one file for as long as it stands away from its origin path (a
    /// file renamed twice around a snapshot is still covered after the
    /// checkout cleared its first path), while only the set covers symlinks
    /// and the nodes below a renamed directory, which have no flag, and a path
    /// at which a new entry now stands.
    moved_away: BTreeSet<String>,
    /// Those of `moved_away` whose times are in `moved`
    /// ([`CleanTimes::keep_moved_tree`]).
    kept_moved: BTreeSet<String>,
    /// The times of what stands elsewhere, under the paths it had. Only here:
    /// after a restart the rename is undone, and something else may have stood
    /// at the path. Those are paths of the tree, so however often something is
    /// renamed, there is at most one entry for each path that the tree has and
    /// somebody looked at, and never more than [`MAX_RECORDS`] and an eighth.
    moved: BTreeMap<String, Record>,
    /// Open for append; `None` when it could not be opened (times then stay
    /// in memory only).
    file: Option<fs::File>,
    /// The file can have a record that `records` lacks: one that was dropped
    /// from memory alone, or one that could not be read.
    file_has_more: bool,
    /// See [`CleanTimes::is_new`].
    is_new: bool,
    /// It was logged that modes cannot be kept.
    warned_of_modes: bool,
    /// Nothing is ever written, not even by a compaction.
    read_only: bool,
}

impl Inner {
    /// The tree paths that a rename moved away, of `path` and those above it.
    fn moves_of<'a>(&self, path: &'a str) -> impl Iterator<Item = &'a str> {
        let above = |path: &&'a str| path.rfind('/').map(|at| &path[..at]);
        let first = (!self.moved_away.is_empty()).then_some(path);
        std::iter::successors(first, above).filter(|path| self.moved_away.contains(*path))
    }

    /// Whether `path` is, or is below, a tree path a rename moved away.
    fn is_moved_away(&self, path: &str) -> bool {
        self.moves_of(path).next().is_some()
    }

    /// Whether `moved` has the time of `path`, or takes it.
    fn keeps_moved(&self, path: &str) -> bool {
        let mut moves = self.moves_of(path).peekable();
        moves.peek().is_some() && moves.all(|path| self.kept_moved.contains(path))
    }

    fn write_out(&mut self, text: &str) {
        if let Some(file) = &mut self.file
            && let Err(error) = file.write_all(text.as_bytes())
        {
            tracing::warn!("cannot record a file time: {error}");
            // Later lines would be dropped and the next start would load
            // the old records, so no file is better than a stale one: losing
            // it costs only rebuild checks.
            self.file = None;
            self.buffer.clear();
            self.unsynced = 0;
            self.rewrite_owed = false;
            discard_file(&self.path);
        }
    }

    fn flush(&mut self) {
        let text = std::mem::take(&mut self.buffer);
        self.write_out(&text);
    }

    fn append(&mut self, text: &str) {
        if self.read_only {
            return;
        }
        if self.batching {
            self.buffer.push_str(text);
            if self.buffer.len() >= BATCH_BYTES {
                self.flush();
            }
        } else {
            self.write_out(text);
        }
        self.lines += 1;
        // Many more lines than live records (churn of untracked files in
        // tracked directories): rewrite, amortised over the appends since.
        if self.lines > self.records.len() * SLACK_FACTOR + SLACK_FLOOR {
            self.compact();
        }
    }

    fn compact(&mut self) {
        match rewrite(&self.path, &self.records) {
            Ok(dir_synced) => {
                self.dir_unsynced = !dir_synced;
                self.rewrites += 1;
                self.rewrite_owed = false;
                // The rewrite holds every record, buffered ones included.
                self.buffer.clear();
                self.file_has_more = false;
                self.lines = self.records.len();
                self.unsynced = 0;
                self.file = reopen(&self.path);
                if self.file.is_none() {
                    // As for a failed append: no file is better than a stale
                    // one.
                    discard_file(&self.path);
                }
            }
            Err(error) => {
                tracing::warn!("cannot compact {}: {error}", self.path.display());
                // Retry after as many appends again, not on every one.
                self.lines = self.records.len();
            }
        }
    }

    /// A handle to fsync outside the lock, if tombstones are waiting for one.
    fn take_sync(&mut self, force: bool) -> Option<fs::File> {
        // In a batch the lines are still in `buffer`, not written: only the
        // `sync` that ends it can make them durable.
        if self.unsynced == 0 || (!force && (self.batching || self.unsynced < SYNC_BATCH)) {
            return None;
        }
        if self.rewrite_owed {
            self.compact();
            if self.rewrite_owed {
                // Tried again with the next batch.
                self.unsynced = 1;
            }
            return None;
        }
        self.unsynced = 0;
        self.file.as_ref()?.try_clone().ok()
    }
}

/// Back down to 7/8 of the cap, oldest times first (their files show a later
/// time next, the safe direction). Runs once per cap/8 inserts, or with each
/// one if most records are of new directories, which stay.
fn evict_oldest(records: &mut BTreeMap<String, Record>) {
    let keep = MAX_RECORDS - MAX_RECORDS / 8;
    let mut times: Vec<SystemTime> = records.values().map(|record| record.time).collect();
    let (_, cut, _) = times.select_nth_unstable(records.len() - keep);
    let cut = *cut;
    records.retain(|_, record| record.time >= cut || !record.may_go());
}

/// The persisted times of clean files. See the module documentation.
pub struct CleanTimes {
    inner: Mutex<Inner>,
}

pub(crate) fn escape(field: &str) -> std::borrow::Cow<'_, str> {
    if !field.contains(['\\', '\t', '\n', '\r']) {
        return std::borrow::Cow::Borrowed(field);
    }
    std::borrow::Cow::Owned(
        field
            .replace('\\', "\\\\")
            .replace('\t', "\\t")
            .replace('\n', "\\n")
            .replace('\r', "\\r"),
    )
}

fn unescape(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 15)] as char);
    }
    out
}

pub(crate) fn unhex(text: &str) -> Option<Vec<u8>> {
    // `is_ascii` first: slicing a multi-byte character by byte offset panics.
    if text.is_empty() || !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

fn forget_line(path: &str) -> String {
    format!("{}\t-\n", escape(path))
}

fn line(path: &str, record: &Record) -> String {
    let since = record
        .time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{}\t{}\t{}\t{}\t{}\n",
        escape(path),
        hex(&record.id),
        if record.executable { 'x' } else { 'f' },
        since.as_secs(),
        since.subsec_nanos()
    )
}

/// What a line says about a path.
enum Line {
    Set(String, Record),
    Forget(String),
    ForgetTree(String),
}

fn parse(line: &str) -> Option<Line> {
    let mut fields = line.split('\t');
    let path = unescape(fields.next()?);
    let id = fields.next()?;
    if id == "-" {
        return match (fields.next(), fields.next()) {
            (None, _) => Some(Line::Forget(path)),
            (Some("/"), None) => Some(Line::ForgetTree(path)),
            _ => None,
        };
    }
    let id = unhex(id)?;
    let executable = match fields.next()? {
        "x" => true,
        "f" => false,
        _ => return None,
    };
    let seconds: u64 = fields.next()?.parse().ok()?;
    let nanos: u32 = fields.next()?.parse().ok()?;
    if fields.next().is_some() || nanos >= 1_000_000_000 {
        return None;
    }
    let time = SystemTime::UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))?;
    Some(Line::Set(
        path,
        Record {
            id,
            executable,
            time,
        },
    ))
}

/// Drops the times of [`CleanTimes::keep_moved_tree`] at its end, however the
/// checkout ends, also with an error or a panic: it can have brought something
/// back at a path that a moved entry still carries. The paths stay moved away.
#[must_use]
pub struct EndsMoved<'a>(&'a CleanTimes);

impl Drop for EndsMoved<'_> {
    fn drop(&mut self) {
        let mut inner = self.0.inner();
        inner.kept_moved.clear();
        inner.moved.clear();
    }
}

/// The records of `path` and all below it.
fn tree_of(records: &BTreeMap<String, Record>, path: &str) -> Vec<(String, Record)> {
    let below = records.range(format!("{path}/")..format!("{path}0"));
    let own = records.get_key_value(path);
    let all = own.into_iter().chain(below);
    all.map(|(path, record)| (path.clone(), record.clone()))
        .collect()
}

/// Whether there is a record of `path` or of something below it.
fn has_tree(records: &BTreeMap<String, Record>, path: &str) -> bool {
    let below = format!("{path}/");
    let from = (Bound::Included(below.as_str()), Bound::Unbounded);
    let next = records.range::<str, _>(from).next();
    next.is_some_and(|(name, _)| name.starts_with(&below)) || records.contains_key(path)
}

/// Removes `path` and everything below it; how many records went.
fn remove_tree(records: &mut BTreeMap<String, Record>, path: &str) -> usize {
    // Keys below `path` are those in `path/` .. `path0` ('0' follows '/').
    let below: Vec<String> = records
        .range(format!("{path}/")..format!("{path}0"))
        .map(|(name, _)| name.clone())
        .chain(records.contains_key(path).then(|| path.to_owned()))
        .collect();
    for name in &below {
        records.remove(name);
    }
    below.len()
}

/// Replays `path`; returns the live records, the number of lines read, and
/// whether the file ends in a torn line. No file is an empty one.
fn load(path: &Path) -> io::Result<(BTreeMap<String, Record>, usize, bool)> {
    let bytes = match crate::overlay_index::read_regular(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        read => read?,
    };
    let torn = bytes.last().is_some_and(|last| *last != b'\n');
    let text = String::from_utf8_lossy(&bytes);
    let mut records = BTreeMap::new();
    let mut lines = 0;
    // A last line without its newline is a short write: drop it.
    let complete = text.rfind('\n').map_or("", |end| &text[..end]);
    for raw in complete.split('\n') {
        lines += 1;
        match parse(raw) {
            Some(Line::Set(path, record)) => {
                records.insert(path, record);
            }
            Some(Line::Forget(path)) => {
                records.remove(&path);
            }
            Some(Line::ForgetTree(path)) => {
                remove_tree(&mut records, &path);
            }
            None => {}
        }
    }
    Ok((records, lines, torn))
}

/// Removes the store's file, for a store that can no longer be kept up to
/// date: a start without it loses only times, a start with a stale one could
/// bring older times back.
fn discard_file(path: &Path) {
    if let Err(error) = fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("cannot remove {}: {error}", path.display());
    }
}

#[cfg(test)]
thread_local! {
    /// Makes the next [`reopen`] on this thread fail.
    static FAIL_REOPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Makes the next [`sync_dir`] on this thread fail.
    static FAIL_DIR_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Makes the next [`sync_lines`] on this thread fail.
    static FAIL_LINE_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Runs in the next [`sync_dir`] on this thread, before it syncs.
    static AT_DIR_SYNC: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Opens the file of a compacted store for append.
fn reopen(path: &Path) -> Option<fs::File> {
    #[cfg(test)]
    if FAIL_REOPEN.with(|fail| fail.replace(false)) {
        return None;
    }
    crate::overlay_index::open_regular(path, fs::OpenOptions::new().append(true))
        .inspect_err(|error| tracing::warn!("cannot reopen after a compaction: {error}"))
        .ok()
}

fn sync_lines(file: &fs::File) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_LINE_SYNC.with(|fail| fail.replace(false)) {
        return Err(io::Error::from_raw_os_error(libc::EIO));
    }
    file.sync_data()
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    if let Some(hook) = AT_DIR_SYNC.with(|hook| hook.borrow_mut().take()) {
        hook();
    }
    #[cfg(test)]
    if FAIL_DIR_SYNC.with(|fail| fail.replace(false)) {
        return Err(io::Error::from_raw_os_error(libc::EMFILE));
    }
    fs::File::open(dir)?.sync_all()
}

/// Replaces the store's file. Returns whether its directory is synced too.
fn rewrite(path: &Path, records: &BTreeMap<String, Record>) -> io::Result<bool> {
    let temporary: PathBuf = path.with_extension("tmp");
    let written = write_and_rename(&temporary, path, records);
    if written.is_err() {
        // Do not keep holding the space of a partial copy.
        let _ = fs::remove_file(&temporary);
    }
    written
}

fn write_and_rename(
    temporary: &Path,
    path: &Path,
    records: &BTreeMap<String, Record>,
) -> io::Result<bool> {
    let mut out = io::BufWriter::new(crate::overlay_index::create_temporary(temporary)?);
    for (name, record) in records {
        out.write_all(line(name, record).as_bytes())?;
    }
    out.flush()?;
    out.into_inner()
        .map_err(io::IntoInnerError::into_error)?
        .sync_all()?;
    fs::rename(temporary, path)?;
    // Make the rename itself durable. The file is replaced whether or not
    // that works, so a failure is no error (it would leave the append handle
    // on the replaced file, and the tombstones written there would be lost):
    // it is logged, and the next sync tries again.
    if let Some(dir) = path.parent()
        && let Err(error) = sync_dir(dir)
    {
        tracing::warn!(
            "cannot sync {} after replacing the file time records: {error}",
            dir.display()
        );
        return Ok(false);
    }
    Ok(true)
}

impl CleanTimes {
    /// The store under `state_dir`, loaded and, if it has grown slack,
    /// compacted. Never fails: what cannot be read or written only means
    /// that times are not remembered.
    pub fn open(state_dir: &Path) -> Self {
        let path = state_dir.join(FILE_NAME);
        let is_new = matches!(path.try_exists(), Ok(false));
        let loaded = load(&path);
        let mut file_has_more = loaded.is_err();
        let (mut records, mut lines, torn) = loaded.unwrap_or_default();
        // A torn last line would swallow the next record appended to it.
        let mut compact = torn || lines > records.len() * SLACK_FACTOR + SLACK_FLOOR;
        if records.len() > MAX_RECORDS {
            let mut times: Vec<SystemTime> = records.values().map(|record| record.time).collect();
            times.sort_unstable();
            let cut = times[records.len() - MAX_RECORDS];
            records.retain(|_, record| record.time >= cut || !record.may_go());
            compact = true;
        }
        let mut dir_unsynced = false;
        if compact {
            match rewrite(&path, &records) {
                Ok(dir_synced) => {
                    dir_unsynced = !dir_synced;
                    file_has_more = false;
                }
                Err(error) => {
                    tracing::warn!("cannot compact {}: {error}", path.display());
                    // The file may still end in a torn line, which would
                    // swallow the next record appended to it, or hold records
                    // the cap dropped.
                    discard_file(&path);
                    file_has_more = true;
                    records.clear();
                    compact = false;
                    lines = 0;
                }
            }
        }
        // A link that leads nowhere is removed, not followed to make a file
        // outside the state directory.
        if crate::overlay_index::is_dangling_link(&path) {
            discard_file(&path);
        }
        let file = crate::overlay_index::open_regular(
            &path,
            fs::OpenOptions::new().create(true).append(true),
        )
        .map_err(|error| {
            tracing::warn!("cannot open the clean times: {error}");
            // No tombstone can be written: as for a failed append, no
            // file is better than a stale one.
            discard_file(&path);
        })
        .ok();
        Self {
            inner: Mutex::new(Inner {
                lines: if compact { records.len() } else { lines },
                records,
                path,
                unsynced: 0,
                dir_unsynced,
                rewrites: 0,
                rewrite_owed: false,
                moved_away: BTreeSet::new(),
                kept_moved: BTreeSet::new(),
                moved: BTreeMap::new(),
                batching: false,
                buffer: String::new(),
                file,
                file_has_more,
                is_new,
                warned_of_modes: false,
                read_only: false,
            }),
        }
    }

    /// The store under `state_dir` for a mount that must not change the state
    /// directory: it shows the recorded times, and keeps the times that it
    /// shows first in memory only.
    ///
    /// So the invariant of the module docs does not hold across it: a path that
    /// had other content for a while, seen by such a mount alone, can show its
    /// older time again under the next jjfsd.
    pub fn open_read_only(state_dir: &Path) -> Self {
        let path = state_dir.join(FILE_NAME);
        let is_new = matches!(path.try_exists(), Ok(false));
        let (records, lines, _) = load(&path).unwrap_or_default();
        Self {
            inner: Mutex::new(Inner {
                records,
                path,
                lines,
                batching: false,
                buffer: String::new(),
                unsynced: 0,
                dir_unsynced: false,
                rewrites: 0,
                rewrite_owed: false,
                moved_away: BTreeSet::new(),
                kept_moved: BTreeSet::new(),
                moved: BTreeMap::new(),
                file: None,
                file_has_more: false,
                is_new,
                warned_of_modes: false,
                read_only: true,
            }),
        }
    }

    /// Whether there was no file when this was opened. Then no jjfsd has served
    /// this state directory for changes before, or the file was removed as it
    /// could not be written.
    pub fn is_new(&self) -> bool {
        self.inner().is_new
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The time shown for `path` last time, if its content id and executable
    /// bit are still the ones recorded.
    pub fn get(&self, path: &str, file_id: &FileId, executable: bool) -> Option<SystemTime> {
        self.get_raw(path, file_id.as_bytes(), executable)
    }

    /// [`Self::get`] for a symlink, valid while it has the same id.
    pub fn get_symlink(&self, path: &str, symlink_id: &SymlinkId) -> Option<SystemTime> {
        self.get_raw(path, &symlink_key(symlink_id), false)
    }

    /// [`Self::get`] for a directory, valid while its tree has the same id.
    pub fn get_directory(&self, path: &str, tree_id: &TreeId) -> Option<SystemTime> {
        self.get_raw(path, &tree_key(tree_id), false)
    }

    fn get_raw(&self, path: &str, id: &[u8], executable: bool) -> Option<SystemTime> {
        let inner = self.inner();
        let record = inner.records.get(path).or_else(|| inner.moved.get(path))?;
        (record.executable == executable && record.id == id).then_some(record.time)
    }

    /// Records `time` as shown for `path` with this content, unless already so.
    pub fn put(&self, path: &str, file_id: &FileId, executable: bool, time: SystemTime) {
        self.put_raw(path, file_id.as_bytes().to_vec(), executable, time);
    }

    /// [`Self::put`] for a symlink.
    pub fn put_symlink(&self, path: &str, symlink_id: &SymlinkId, time: SystemTime) {
        self.put_raw(path, symlink_key(symlink_id), false, time);
    }

    /// [`Self::put`] for a directory.
    pub fn put_directory(&self, path: &str, tree_id: &TreeId, time: SystemTime) {
        self.put_raw(path, tree_key(tree_id), false, time);
    }

    fn put_raw(&self, path: &str, id: Vec<u8>, executable: bool, time: SystemTime) {
        let record = Record {
            id,
            executable,
            time,
        };
        Self::put_locked(self.inner(), path, record);
    }

    fn put_locked(mut inner: MutexGuard<'_, Inner>, path: &str, record: Record) {
        if inner.records.get(path) == Some(&record) {
            return;
        }
        // A checkout (a batch) puts the paths its nodes have now.
        if !inner.batching && inner.is_moved_away(path) {
            if inner.keeps_moved(path) {
                inner.moved.insert(path.to_owned(), record);
                if inner.moved.len() > MAX_RECORDS + MAX_RECORDS / 8 {
                    evict_oldest(&mut inner.moved);
                }
            }
            return;
        }
        Self::insert_locked(inner, path, record);
    }

    fn insert_locked(mut inner: MutexGuard<'_, Inner>, path: &str, record: Record) {
        // Inserted first: an append that compacts rewrites from the map.
        inner.records.insert(path.to_owned(), record.clone());
        inner.append(&line(path, &record));
        if inner.records.len() > MAX_RECORDS + MAX_RECORDS / 8 {
            evict_oldest(&mut inner.records);
            inner.file_has_more = true;
        }
    }

    /// [`Self::put`] for a file that recorded the time `recorded` for `path`
    /// before, if any. It changes only its own record: the file may be gone
    /// from its path while a program holds it open, and another one can stand
    /// there. A record of that one stays. With no record at the path, nothing
    /// tells whether the file still stands there, so none is made.
    pub fn put_again(
        &self,
        path: &str,
        file_id: &FileId,
        executable: bool,
        recorded: Option<SystemTime>,
        time: SystemTime,
    ) {
        let id = file_id.as_bytes().to_vec();
        self.put_raw_again(path, id, executable, recorded, time);
    }

    /// [`Self::put_again`] for a symlink.
    pub fn put_symlink_again(
        &self,
        path: &str,
        symlink_id: &SymlinkId,
        recorded: Option<SystemTime>,
        time: SystemTime,
    ) {
        self.put_raw_again(path, symlink_key(symlink_id), false, recorded, time);
    }

    fn put_raw_again(
        &self,
        path: &str,
        id: Vec<u8>,
        executable: bool,
        recorded: Option<SystemTime>,
        time: SystemTime,
    ) {
        let inner = self.inner();
        let mut record = Record {
            id,
            executable,
            time,
        };
        if let Some(recorded) = recorded {
            record.time = recorded;
            match inner.records.get(path) {
                Some(found) if *found == record => record.time = time,
                Some(_) => return,
                // Eviction trims the map, not the file, which may hold an
                // older time than the file shows now.
                None => return self.forget_locked(inner, path),
            }
        }
        Self::put_locked(inner, path, record);
    }

    /// Whether a time is stored for `path`, whatever it has there.
    pub fn has(&self, path: &str) -> bool {
        let inner = self.inner();
        inner.records.contains_key(path) || inner.moved.contains_key(path)
    }

    /// Drops the record of `path`, for good: its file turned dirty or went
    /// away, so no older time may come back for the path later (after a
    /// revert, or a restart), whatever content it then has.
    ///
    /// Always appends the tombstone (eviction trims the map, not the file).
    /// It is not fsynced here: a batch of them is, outside the lock, and
    /// [`Self::sync`] ends a checkout's.
    pub fn forget(&self, path: &str) {
        self.forget_locked(self.inner(), path);
    }

    fn forget_locked(&self, mut inner: MutexGuard<'_, Inner>, path: &str) {
        inner.moved.remove(path);
        let held = inner.records.remove(path).is_some();
        inner.append(&forget_line(path));
        if held {
            inner.unsynced += 1;
        }
        self.sync_waiting(inner, false);
    }

    /// What is kept of the new directory `path`.
    pub fn new_directory(&self, path: &str) -> Option<NewDirectory> {
        self.inner().records.get(path).and_then(NewDirectory::of)
    }

    /// Keeps `kept` of the new directory `path`, its path in the mount.
    pub fn put_new_directory(&self, path: &str, kept: NewDirectory) {
        if kept.time.is_none() && kept.mode == DEFAULT_MODE {
            return self.forget_new(path);
        }
        self.put_new(path, kept.record());
        let mut inner = self.inner();
        if inner.file.is_none()
            && !inner.read_only
            && kept.mode != DEFAULT_MODE
            && !std::mem::replace(&mut inner.warned_of_modes, true)
        {
            tracing::warn!(
                "the modes of new directories cannot be stored; after a restart they show 0755"
            );
        }
    }

    /// The time of the new symlink `path` to `target`.
    pub fn new_symlink(&self, path: &str, target: &str) -> Option<SystemTime> {
        let inner = self.inner();
        let record = inner.records.get(path)?;
        (record.id == new_symlink_key(target)).then_some(record.time)
    }

    pub fn put_new_symlink(&self, path: &str, target: &str, time: SystemTime) {
        let record = Record {
            id: new_symlink_key(target),
            executable: false,
            time,
        };
        self.put_new(path, record);
    }

    /// Nothing at `path` was moved away from there, whatever was before: these
    /// paths are those in the mount.
    fn put_new(&self, path: &str, record: Record) {
        let inner = self.inner();
        if inner.records.get(path) != Some(&record) {
            Self::insert_locked(inner, path, record);
        }
    }

    /// Forgets the record at `path` if it is of a new entry.
    pub fn forget_new(&self, path: &str) {
        let inner = self.inner();
        if inner.records.get(path).is_some_and(Record::is_of_new) {
            self.forget_locked(inner, path);
        }
    }

    /// What is kept of the new entries at `path` and below it.
    pub fn new_entries_at(&self, path: &str) -> NewEntries {
        let inner = self.inner();
        let below = inner.records.range(format!("{path}/")..format!("{path}0"));
        let own = inner.records.get_key_value(path);
        let new = own.into_iter().chain(below);
        let new = new.filter(|(_, record)| record.is_of_new());
        let of_path = |name: &String| name[path.len()..].to_owned();
        NewEntries {
            below: new
                .map(|(name, record)| (of_path(name), record.clone()))
                .collect(),
        }
    }

    /// Keeps `entries`, which a rename has moved to `path`.
    pub fn put_new_entries(&self, path: &str, entries: &NewEntries) {
        for (below, record) in &entries.below {
            self.put_new(&format!("{path}{below}"), record.clone());
        }
    }

    /// Forgets all at `path` and below it if a new entry is among it.
    pub fn forget_new_tree(&self, path: &str) {
        // Most names are free of records, and so is the whole tree then.
        let has_any = has_tree(&self.inner().records, path);
        if has_any && !self.new_entries_at(path).below.is_empty() {
            self.forget_tree(path);
        }
    }

    /// [`Self::forget`] for a file that ended, unless the record is seen to
    /// be of another file that took `path` meanwhile: it has another content,
    /// executable bit or time than `recorded`, the time this file recorded
    /// last. With no `recorded` the time says nothing, and a record of the same
    /// content goes: a later time costs a build, an older one hides a change.
    pub fn forget_own(
        &self,
        path: &str,
        file_id: &FileId,
        executable: bool,
        recorded: Option<SystemTime>,
    ) {
        let inner = self.inner();
        let is_of_another = inner.records.get(path).is_some_and(|record| {
            record.id != file_id.as_bytes()
                || record.executable != executable
                || recorded.is_some_and(|time| record.time != time)
        });
        if !is_of_another {
            self.forget_locked(inner, path);
        }
    }

    /// [`Self::forget`] for `path` and everything below it, for a directory
    /// that was renamed or removed. What [`Self::keep_moved_tree`] keeps for
    /// something that stands elsewhere now stays.
    pub fn forget_tree(&self, path: &str) {
        self.forget_tree_locked(self.inner(), path);
    }

    /// [`Self::forget_tree`] for a name that most often has no record, such as
    /// a new one. Then the file gets no line, unless it may have a record that
    /// memory lacks.
    pub fn forget_tree_if_any(&self, path: &str) {
        let inner = self.inner();
        if inner.file_has_more || has_tree(&inner.records, path) {
            self.forget_tree_locked(inner, path);
        }
    }

    fn forget_tree_locked(&self, mut inner: MutexGuard<'_, Inner>, path: &str) {
        let removed = remove_tree(&mut inner.records, path);
        inner.append(&format!("{}\t-\t/\n", escape(path)));
        if removed > 0 {
            inner.unsynced += 1;
        }
        self.sync_waiting(inner, false);
    }

    /// [`Self::forget_tree`] for an entry a rename moves away from `path`:
    /// besides the tombstone, no time is recorded for `path` or below it
    /// again until a checkout that succeeds places them, because the nodes that
    /// still carry those origin paths now stand elsewhere, and a new entry may
    /// stand at `path` (its time would then be taken from a moved file's older
    /// touch).
    pub fn forget_moved_tree(&self, path: &str) {
        self.inner().moved_away.insert(path.to_owned());
        self.forget_tree(path);
    }

    /// [`Self::forget_moved_tree`], but the times that were stored, and those
    /// that are put later, stay in memory under the paths that the nodes still
    /// carry, until a checkout ends. So a node can leave memory and be made
    /// again with its time.
    pub fn keep_moved_tree(&self, path: &str) {
        let mut inner = self.inner();
        // Not if something else that was moved can carry the same paths.
        if !inner.is_moved_away(path) || inner.keeps_moved(path) {
            inner.kept_moved.insert(path.to_owned());
        }
        inner.moved_away.insert(path.to_owned());
        for (path, record) in tree_of(&inner.records, path) {
            // New entries have the paths of the mount.
            if !record.is_of_new() && inner.keeps_moved(&path) {
                inner.moved.insert(path, record);
            }
        }
        drop(inner);
        self.forget_tree(path);
    }

    /// The directory that was `from` is `to` in the new tree, with the same
    /// content, and nobody has listed it. Stores the times kept for what is
    /// below it. For a checkout, in its batch.
    pub fn place_moved_tree(&self, from: &str, to: &str) {
        let below = tree_of(&self.inner().moved, from);
        for (path, record) in below {
            let rest = &path[from.len()..];
            let inner = self.inner();
            if !rest.is_empty() && inner.keeps_moved(&path) {
                Self::put_locked(inner, &format!("{to}{rest}"), record);
            }
        }
    }

    /// How many entries there are for what was moved.
    #[cfg(test)]
    pub(crate) fn moved_entries(&self) -> [usize; 3] {
        let inner = self.inner();
        let paths = [&inner.moved_away, &inner.kept_moved].map(BTreeSet::len);
        [inner.moved.len(), paths[0], paths[1]]
    }

    /// Whether a time that is put for `path` is kept, on disk or in memory.
    pub fn takes(&self, path: &str) -> bool {
        let inner = self.inner();
        !inner.is_moved_away(path) || inner.keeps_moved(path)
    }

    /// Whether a rename moved what was at `path` away, and its time is not
    /// kept.
    pub fn lacks_moved(&self, path: &str) -> bool {
        let inner = self.inner();
        inner.is_moved_away(path) && !inner.moved.contains_key(path)
    }

    /// Whether a rename moved what was at `path` away, so that no time is
    /// recorded for it.
    pub fn is_moved_away(&self, path: &str) -> bool {
        self.inner().is_moved_away(path)
    }

    /// Ends the `moved_away` of a checkout that succeeded: the nodes it
    /// visited have their current paths now. While the checkout kept any
    /// change (`kept` is not empty), every path stays. It does not descend
    /// into a kept entry, and a kept entry can be a rename that was made
    /// twice around a snapshot (`link` to `link2`, a snapshot, `link2` to
    /// `link3`): the node at `link3` still carries the origin `link`, and a
    /// symlink or a node below a renamed directory has no `moved` flag of its
    /// own, so only this set keeps `link` unrecorded. Keeping every path
    /// while any change is kept is coarse, and it only costs records: the old
    /// paths stay unrecorded until a later checkout that keeps nothing places
    /// everything, and an unrecorded path never gets an older time. A
    /// checkout that failed or was refused calls nothing, so every path stays.
    pub fn placed_again(&self, kept: &HashSet<String>) {
        if kept.is_empty() {
            self.inner().moved_away.clear();
        }
    }

    /// For a checkout, which holds this while it changes the workspace.
    pub fn ends_moved(&self) -> EndsMoved<'_> {
        EndsMoved(self)
    }

    /// Forgets the records of the entries below `dir` (a tree path, `""` for
    /// the root) whose first name is not in `names`, with everything below
    /// them: the listing `dir` has now lacks them, so no time recorded for an
    /// older listing may come back if they return. Records of the names that
    /// are in `names` stay, changed below or not.
    pub fn retain_children(&self, dir: &str, names: &BTreeSet<String>) {
        self.retain(dir, names, false);
    }

    /// The same, but what is kept of new entries stays: `names` are those of
    /// the tree, which does not have them.
    pub fn retain_children_and_new(&self, dir: &str, names: &BTreeSet<String>) {
        self.retain(dir, names, true);
    }

    /// Forgets what is kept of new entries in `dir`, its path in the mount,
    /// whose name `has` does not know, with all below them. For a listing that
    /// has brought back what an earlier jjfsd left: they did not come back.
    pub fn retain_new(&self, dir: &str, has: impl Fn(&str) -> bool) {
        let prefix = match dir {
            "" => String::new(),
            dir => format!("{dir}/"),
        };
        let mut gone = BTreeSet::new();
        {
            let inner = self.inner();
            let mut from = Bound::Included(prefix.clone());
            // From name to name, not through what is below them.
            while let Some((key, _)) = inner.records.range((from, Bound::Unbounded)).next() {
                let Some(rest) = key.strip_prefix(&prefix) else {
                    break;
                };
                let name = rest.split('/').next().unwrap_or_default();
                let path = format!("{prefix}{name}");
                // The root's own record has no name.
                let next = if name.is_empty() || key.len() == path.len() {
                    Bound::Excluded(key.clone())
                } else {
                    Bound::Included(format!("{path}0"))
                };
                if !name.is_empty() && !has(name) {
                    gone.insert(path);
                }
                from = next;
            }
        }
        for path in gone {
            self.forget_new_tree(&path);
        }
    }

    fn retain(&self, dir: &str, names: &BTreeSet<String>, with_new: bool) {
        let mut inner = self.inner();
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let end = format!("{dir}0");
        let mut stale = BTreeSet::new();
        let mut new = Vec::new();
        for (key, record) in inner.records.range(prefix.clone()..) {
            if !dir.is_empty() && *key >= end {
                break;
            }
            if key.is_empty() {
                // The root's own record.
                continue;
            }
            let child = key[prefix.len()..].split('/').next().unwrap_or_default();
            if names.contains(child) {
                continue;
            }
            if with_new && record.is_of_new() {
                new.push((key.clone(), record.clone()));
            } else {
                stale.insert(format!("{prefix}{child}"));
            }
        }
        if stale.is_empty() {
            return;
        }
        for path in &stale {
            remove_tree(&mut inner.records, path);
            // In one write, so that a kill does not lose the new ones.
            let mut lines = format!("{}\t-\t/\n", escape(path));
            for (name, record) in &new {
                let rest = name.strip_prefix(path.as_str());
                if rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/')) {
                    inner.records.insert(name.clone(), record.clone());
                    lines += &line(name, record);
                }
            }
            inner.append(&lines);
            inner.unsynced += 1;
        }
        self.sync_waiting(inner, false);
    }

    /// Starts a batch: until [`Self::sync`], lines are collected and written
    /// at once. For a checkout, which touches thousands of paths. A crash of
    /// jjfsd inside the batch loses its lines (older records may come back for
    /// those paths, as after a power loss).
    pub fn begin_batch(&self) {
        self.inner().batching = true;
    }

    /// Ends a batch, writing what it collected, and makes the tombstones so
    /// far durable: a power loss after this cannot
    /// bring back an older record. Called at the end of a checkout, the only
    /// place a burst of tombstones is made; none is ever fsynced under the
    /// lock.
    pub fn sync(&self) {
        let mut inner = self.inner();
        inner.batching = false;
        inner.flush();
        self.sync_waiting(inner, true);
    }

    /// Syncs what waits for it, outside the lock (see [`Inner::take_sync`]):
    /// the file, and its directory if the sync after a rewrite failed.
    fn sync_waiting(&self, mut inner: MutexGuard<'_, Inner>, force: bool) {
        let file = inner.take_sync(force);
        let due = force || file.is_some();
        let dir = (due && inner.dir_unsynced)
            .then(|| inner.path.parent().map(Path::to_owned))
            .flatten();
        let rewrites = inner.rewrites;
        drop(inner);
        if let Some(file) = file
            && let Err(error) = sync_lines(&file)
        {
            tracing::warn!("cannot sync the file time records: {error}");
            // The kernel may drop what it could not write, and call the next
            // sync of this file a success. A new file has it all.
            let mut inner = self.inner();
            if inner.rewrites == rewrites && inner.file.is_some() {
                // Tried again with the next batch if this fails, too.
                inner.unsynced = inner.unsynced.max(1);
                inner.rewrite_owed = true;
                inner.compact();
            }
        }
        let Some(dir) = dir else {
            return;
        };
        if let Err(error) = sync_dir(&dir) {
            tracing::warn!("cannot sync {}: {error}", dir.display());
            return;
        }
        // Only now: another sync meanwhile must not leave it out. And it says
        // nothing of a file that a rewrite has put there since.
        let mut inner = self.inner();
        if inner.rewrites == rewrites {
            inner.dir_unsynced = false;
        }
    }

    /// Number of paths held.
    pub fn len(&self) -> usize {
        self.inner().records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for CleanTimes {
    fn drop(&mut self) {
        self.sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(byte: u8) -> FileId {
        FileId::new(vec![byte; 4])
    }

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::new(seconds, 7)
    }

    #[test]
    fn a_record_comes_back_after_a_reopen_only_for_the_same_content() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("a\tb\n.rs", &id(1), false, at(10));
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("a\tb\n.rs", &id(1), false), Some(at(10)));
        assert_eq!(store.get("a\tb\n.rs", &id(2), false), None);
        assert_eq!(store.get("a\tb\n.rs", &id(1), true), None);
        assert_eq!(store.get("other", &id(1), false), None);
    }

    #[test]
    fn a_forgotten_path_stays_forgotten_after_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(1));
        store.forget("p");
        assert_eq!(store.get("p", &id(1), false), None);
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("p", &id(1), false), None);
    }

    #[test]
    fn the_last_record_wins_and_slack_is_compacted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        // A file left with much slack (as an older run, or a crash, may).
        let mut slack = String::new();
        for round in 0..(SLACK_FLOOR as u64 * 2) {
            let record = Record {
                id: id(1).as_bytes().to_vec(),
                executable: false,
                time: at(round),
            };
            slack.push_str(&line("p", &record));
        }
        fs::write(&path, slack).unwrap();
        assert!(fs::read_to_string(&path).unwrap().lines().count() > SLACK_FLOOR);
        let store = CleanTimes::open(dir.path());
        assert_eq!(
            store.get("p", &id(1), false),
            Some(at(SLACK_FLOOR as u64 * 2 - 1))
        );
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
    }

    #[test]
    fn churn_while_running_is_compacted_too() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("keep", &id(1), false, at(1));
        for round in 0..(SLACK_FLOOR * 5) {
            store.forget(&format!("untracked{round}"));
        }
        let path = dir.path().join(FILE_NAME);
        let lines = fs::read_to_string(&path).unwrap().lines().count();
        assert!(lines <= SLACK_FACTOR + SLACK_FLOOR + 1, "{lines} lines");
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("keep", &id(1), false), Some(at(1)));
    }

    #[test]
    fn garbage_and_a_short_last_line_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("good", &id(1), true, at(5));
        drop(store);
        let path = dir.path().join(FILE_NAME);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"not a record\nx\t01\tq\t1\t1\nshort\t0101\tf\t9")
            .unwrap();
        drop(file);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.len(), 1);
        assert_eq!(store.get("good", &id(1), true), Some(at(5)));
        assert_eq!(store.get("short", &id(1), false), None);
    }

    #[test]
    fn an_evicted_record_does_not_come_back_after_its_forget() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        let n = MAX_RECORDS + MAX_RECORDS / 8 + 1;
        let victim_rank = 200_000usize;
        for i in 0..n {
            let name = if i == victim_rank {
                "victim".to_owned()
            } else {
                format!("f{i}")
            };
            store.put(&name, &id(1), false, at(i as u64));
        }
        // The eviction dropped "victim" from memory; it then turns dirty.
        assert_eq!(store.get("victim", &id(1), false), None, "evicted");
        store.forget("victim");
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(
            store.get("victim", &id(1), false),
            None,
            "came back after forget"
        );
    }

    #[test]
    fn a_forgotten_tree_stays_forgotten_after_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("d/a", &id(1), false, at(1));
        store.put("d/e/b", &id(1), false, at(1));
        store.put("dd/c", &id(1), false, at(1));
        store.forget_tree("d");
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("d/a", &id(1), false), None);
        assert_eq!(store.get("d/e/b", &id(1), false), None);
        assert_eq!(store.get("dd/c", &id(1), false), Some(at(1)));
    }

    #[test]
    fn retained_children_keep_their_records_and_the_others_go_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("", &id(9), false, at(1));
        store.put("a", &id(1), false, at(1));
        store.put("d", &id(1), false, at(1));
        store.put("d/a", &id(1), false, at(1));
        store.put("d/e/b", &id(1), false, at(1));
        store.put("d/e-x/c", &id(1), false, at(1));
        store.put("d/f", &id(1), false, at(1));
        store.put("dd/c", &id(1), false, at(1));
        let names = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        store.retain_children("d", &names(&["a", "e-x"]));
        assert_eq!(store.get("d/a", &id(1), false), Some(at(1)));
        assert_eq!(store.get("d/e-x/c", &id(1), false), Some(at(1)));
        assert_eq!(store.get("d/e/b", &id(1), false), None);
        assert_eq!(store.get("d/f", &id(1), false), None);
        assert_eq!(store.get("d", &id(1), false), Some(at(1)));
        assert_eq!(store.get("dd/c", &id(1), false), Some(at(1)));
        // The root: its own record stays.
        store.retain_children("", &names(&["d", "dd"]));
        assert_eq!(store.get("", &id(9), false), Some(at(1)));
        assert_eq!(store.get("a", &id(1), false), None);
        assert_eq!(store.get("d/a", &id(1), false), Some(at(1)));
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("d/f", &id(1), false), None);
        assert_eq!(store.get("a", &id(1), false), None);
        assert_eq!(store.get("d/a", &id(1), false), Some(at(1)));
    }

    #[test]
    fn a_batch_writes_its_lines_at_sync_and_at_drop() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("a", &id(1), false, at(1));
        store.begin_batch();
        store.put("b", &id(1), false, at(2));
        store.forget("a");
        let path = dir.path().join(FILE_NAME);
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
        store.sync();
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 3);
        store.begin_batch();
        store.put("c", &id(1), false, at(3));
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("a", &id(1), false), None);
        assert_eq!(store.get("b", &id(1), false), Some(at(2)));
        assert_eq!(store.get("c", &id(1), false), Some(at(3)));
    }

    #[test]
    fn a_checkout_that_forgets_a_full_sync_batch_still_fsyncs_its_tombstones() {
        // The last `forget` of a batch reaches `SYNC_BATCH`; the tombstones
        // are still buffered then, so counting them as synced would make the
        // `sync` at the end of the checkout skip the fsync.
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        // Enough other records that no compaction runs (it would fsync).
        for i in 0..(SYNC_BATCH * 8) {
            store.put(&format!("keep{i}"), &id(1), false, at(1));
        }
        for i in 0..SYNC_BATCH {
            store.put(&format!("f{i}"), &id(1), false, at(1));
        }
        store.begin_batch();
        for i in 0..SYNC_BATCH {
            store.forget(&format!("f{i}"));
        }
        let inner = store.inner();
        let buffered = inner.buffer.matches("\t-\n").count();
        assert!(
            buffered == 0 || inner.unsynced > 0,
            "{buffered} tombstones still buffered, but unsynced is {}: `sync` will not fsync them",
            inner.unsynced
        );
    }

    #[test]
    fn a_put_that_triggers_a_compaction_keeps_its_own_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(1));
        // Churn that stops one line short of a compaction.
        let churn = SLACK_FLOOR + SLACK_FACTOR - 1;
        for round in 0..churn {
            store.forget(&format!("untracked{round}"));
        }
        // This one compacts.
        store.put("p", &id(1), false, at(2));
        assert_eq!(store.get("p", &id(1), false), Some(at(2)));
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("p", &id(1), false), Some(at(2)));
    }

    #[test]
    fn a_failed_append_removes_the_file_so_no_older_record_is_loaded_later() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(1));
        // A disk that is full: every write fails.
        store.inner().file = Some(
            fs::OpenOptions::new()
                .append(true)
                .open("/dev/full")
                .unwrap(),
        );
        store.forget("p");
        store.forget("q");
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("p", &id(1), false), None);
    }

    /// A record goes with the file that made it, and only with that one. Both
    /// hold after a restart too.
    #[test]
    fn a_file_forgets_its_own_record_only() {
        let own = (id(1), false, Some(at(5)));
        let cases = [
            ("its own", own.clone(), false),
            ("another time", (id(1), false, Some(at(4))), true),
            ("another content", (id(2), false, Some(at(5))), true),
            ("another bit", (id(1), true, Some(at(5))), true),
            ("a time it never recorded", (id(1), false, None), false),
        ];
        for (case, (file_id, executable, recorded), stays) in cases {
            let dir = tempfile::tempdir().unwrap();
            let store = CleanTimes::open(dir.path());
            store.put("p", &own.0, own.1, at(5));
            store.forget_own("p", &file_id, executable, recorded);
            let expected = stays.then_some(at(5));
            assert_eq!(store.get("p", &own.0, own.1), expected, "{case}");
            drop(store);
            let store = CleanTimes::open(dir.path());
            assert_eq!(store.get("p", &own.0, own.1), expected, "{case}, later");
        }
    }

    /// A record that eviction dropped from memory is still in the file, so
    /// the tombstone is written without one in sight.
    #[test]
    fn a_file_forgets_its_evicted_record() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(5));
        store.inner().records.clear();
        store.forget_own("p", &id(1), false, Some(at(5)));
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("p", &id(1), false), None);
    }

    /// Each new name forgets what was there, and most names are new.
    #[test]
    fn a_tree_without_a_record_is_forgotten_without_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let length = || fs::metadata(dir.path().join(FILE_NAME)).unwrap().len();
        for _ in 0..2 {
            let store = CleanTimes::open(dir.path());
            store.put("d/p", &id(1), false, at(5));
            let before = length();
            for free in ["d/new", "d/p/new", "d/", "d0", "c"] {
                store.forget_tree_if_any(free);
            }
            assert_eq!(length(), before);
        }
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("d/p", &id(1), false), Some(at(5)));
        store.forget_tree_if_any("d");
        drop(store);
        assert!(CleanTimes::open(dir.path()).is_empty());
    }

    #[test]
    fn an_evicted_tree_does_not_come_back_after_its_forget() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        // Old enough to be dropped here, and not by the next start.
        store.put("d/p", &id(1), false, at(200_000));
        for n in 1..=MAX_RECORDS + MAX_RECORDS / 8 {
            store.put(&format!("f{n}"), &id(1), false, at(n as u64));
        }
        assert_eq!(store.get("d/p", &id(1), false), None, "evicted");
        store.forget_tree_if_any("d");
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("d/p", &id(1), false), None);
    }

    /// It can be written still, and a later start may be able to read it.
    #[test]
    fn a_file_that_could_not_be_read_forgets_a_tree() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        CleanTimes::open(dir.path()).put("d/p", &id(1), false, at(5));
        let path = dir.path().join(FILE_NAME);
        let set_mode = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode));
        set_mode(0o200).unwrap();
        let store = CleanTimes::open(dir.path());
        assert!(store.is_empty());
        store.forget_tree_if_any("d");
        drop(store);
        set_mode(0o600).unwrap();
        assert!(CleanTimes::open(dir.path()).is_empty());
    }

    #[test]
    fn a_failed_rewrite_of_a_torn_file_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(1));
        drop(store);
        let path = dir.path().join(FILE_NAME);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"torn\t0101\tf\t9").unwrap();
        drop(file);
        // The rewrite cannot create its temporary file.
        fs::create_dir(path.with_extension("tmp")).unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("q", &id(1), false, at(3));
        drop(store);
        fs::remove_dir(path.with_extension("tmp")).unwrap();
        let store = CleanTimes::open(dir.path());
        // The torn file is gone, so `q` was appended to a fresh one.
        assert_eq!(store.get("torn", &id(1), false), None);
        assert_eq!(store.get("q", &id(1), false), Some(at(3)));
    }

    #[test]
    fn a_store_that_cannot_open_its_file_for_append_does_not_keep_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(1));
        drop(store);
        // Readable, but not writable: the records load, the append open fails.
        let path = dir.path().join(FILE_NAME);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        let store = CleanTimes::open(dir.path());
        assert_eq!(store.get("p", &id(1), false), Some(at(1)));
        // `p` turns dirty: its tombstone cannot be written.
        store.forget("p");
        drop(store);
        if path.exists() {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let store = CleanTimes::open(dir.path());
        assert_eq!(
            store.get("p", &id(1), false),
            None,
            "a forgotten record came back"
        );
    }

    /// A FIFO that takes the file's place after a compaction's rename fails
    /// the reopen, instead of blocking it, with the store's lock held, until
    /// something opens the other end.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_fifo_in_place_of_the_compacted_file_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_owned();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let store = CleanTimes::open(&state);
            let path = state.join(FILE_NAME);
            // Between the rename and the reopen: the compaction's is the
            // first directory sync on this thread after `open`.
            AT_DIR_SYNC.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    fs::remove_file(&path).unwrap();
                    let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
                    rustix::fs::mkfifoat(rustix::fs::CWD, &path, mode).unwrap();
                }));
            });
            for round in 0..(SLACK_FLOOR + SLACK_FACTOR) {
                store.forget(&format!("untracked{round}"));
            }
            let _ = sender.send(store.inner().file.is_none());
        });
        let dropped = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the reopen blocked");
        assert!(dropped, "the FIFO is the file appended to");
    }

    #[test]
    fn a_store_that_cannot_reopen_its_file_after_a_compaction_does_not_keep_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(1));
        // The compaction's rewrite succeeds, the reopen after it fails.
        FAIL_REOPEN.with(|fail| fail.set(true));
        for round in 0..(SLACK_FLOOR + SLACK_FACTOR) {
            store.forget(&format!("untracked{round}"));
        }
        assert!(store.inner().file.is_none(), "the reopen did not fail");
        // `p` turns dirty: its tombstone cannot be written.
        store.forget("p");
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(
            store.get("p", &id(1), false),
            None,
            "a forgotten record came back"
        );
    }

    #[test]
    fn a_compaction_that_cannot_sync_the_directory_appends_to_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(1));
        // The compaction's rename succeeds, the directory sync after it fails.
        FAIL_DIR_SYNC.with(|fail| fail.set(true));
        for round in 0..(SLACK_FLOOR + SLACK_FACTOR) {
            store.forget(&format!("untracked{round}"));
        }
        assert!(!FAIL_DIR_SYNC.with(std::cell::Cell::get), "no compaction");
        // `p` turns dirty: its tombstone must reach the file a restart loads.
        store.forget("p");
        drop(store);
        let store = CleanTimes::open(dir.path());
        assert_eq!(
            store.get("p", &id(1), false),
            None,
            "a forgotten record came back"
        );
    }

    /// The sync that failed is made up for by the next one, once.
    #[test]
    fn a_directory_sync_that_failed_is_tried_again() {
        /// Whether `sync` tries to sync the directory; that try fails.
        fn tries(store: &CleanTimes) -> bool {
            FAIL_DIR_SYNC.with(|fail| fail.set(true));
            store.sync();
            !FAIL_DIR_SYNC.with(|fail| fail.replace(false))
        }
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        assert!(!tries(&store), "nothing was rewritten");
        FAIL_DIR_SYNC.with(|fail| fail.set(true));
        for round in 0..=SLACK_FLOOR {
            store.forget(&format!("untracked{round}"));
        }
        assert!(!FAIL_DIR_SYNC.with(std::cell::Cell::get), "no compaction");
        assert!(tries(&store), "after the compaction's");
        assert!(tries(&store), "after a retry that failed too");
        store.sync();
        assert!(!tries(&store), "after one that worked");
        drop(store);

        // The rewrite of a start.
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(FILE_NAME))
            .unwrap();
        file.write_all(b"torn").unwrap();
        FAIL_DIR_SYNC.with(|fail| fail.set(true));
        let store = CleanTimes::open(dir.path());
        assert!(!FAIL_DIR_SYNC.with(std::cell::Cell::get), "no rewrite");
        assert!(tries(&store), "after the start's");
    }

    /// Or the second one would come back while the directory may still get the
    /// old file after a power loss.
    #[test]
    fn a_sync_next_to_one_that_makes_up_for_a_failed_one_syncs_the_directory_too() {
        for fails in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = std::sync::Arc::new(CleanTimes::open(dir.path()));
            store.inner().dir_unsynced = true;
            let (other, (tell, told)) = (store.clone(), std::sync::mpsc::channel());
            AT_DIR_SYNC.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    let next = std::thread::spawn(move || {
                        FAIL_DIR_SYNC.with(|fail| fail.set(true));
                        other.sync();
                        !FAIL_DIR_SYNC.with(|fail| fail.replace(false))
                    });
                    tell.send(next.join().unwrap()).unwrap();
                }));
            });
            FAIL_DIR_SYNC.with(|fail| fail.set(fails));
            store.sync();
            assert!(told.recv().unwrap(), "the next one left it out");
            assert_eq!(store.inner().dir_unsynced, fails);
        }
    }

    /// What a sync did for one file says nothing of the next.
    #[test]
    fn a_rewrite_during_the_sync_of_its_directory_still_counts() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(CleanTimes::open(dir.path()));
        store.inner().dir_unsynced = true;
        let other = store.clone();
        AT_DIR_SYNC.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                FAIL_DIR_SYNC.with(|fail| fail.set(true));
                other.inner().compact();
            }));
        });
        store.sync();
        assert!(store.inner().dir_unsynced);
    }

    /// A mount without checkouts syncs only when enough records were dropped.
    #[test]
    fn a_directory_sync_that_failed_is_tried_again_with_a_batch_of_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        // So many that no compaction comes in between: it syncs, too.
        for n in 0..3 * SYNC_BATCH {
            store.put(&format!("p{n}"), &id(1), false, at(1));
        }
        store.inner().dir_unsynced = true;
        for n in 0..SYNC_BATCH {
            assert!(store.inner().dir_unsynced, "tried after {n}");
            store.forget(&format!("p{n}"));
        }
        assert!(!store.inner().dir_unsynced, "not tried");
    }

    /// The store's file is replaced by a directory while the store keeps its
    /// append handle, so the compaction's rename fails.
    fn store_whose_compaction_fails(dir: &Path) -> CleanTimes {
        let store = CleanTimes::open(dir);
        store.put("keep", &id(1), false, at(1));
        let path = dir.join(FILE_NAME);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        // Enough churn for one compaction, which fails.
        for round in 0..(SLACK_FLOOR + SLACK_FACTOR) {
            store.forget(&format!("untracked{round}"));
        }
        store
    }

    #[test]
    fn a_failed_compaction_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let _store = store_whose_compaction_fails(dir.path());
        let temporary = dir.path().join(FILE_NAME).with_extension("tmp");
        assert!(
            !temporary.exists(),
            "a failed compaction left {}",
            temporary.display()
        );
    }

    #[test]
    fn a_failed_compaction_is_not_retried_on_the_next_append() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_whose_compaction_fails(dir.path());
        let inner = store.inner();
        assert!(
            inner.lines <= inner.records.len() * SLACK_FACTOR + SLACK_FLOOR,
            "after a failed compaction {} lines for {} records: the next append compacts again",
            inner.lines,
            inner.records.len()
        );
    }

    /// The kernel can drop what it failed to write, and call the next sync of
    /// the same file a success. So only a new file has the tombstones for sure.
    #[test]
    fn after_a_sync_of_the_lines_that_failed_the_file_is_written_anew() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(1));
        store.put("q", &id(1), false, at(1));
        store.forget("p");
        FAIL_LINE_SYNC.with(|fail| fail.set(true));
        store.sync();
        assert!(!FAIL_LINE_SYNC.with(std::cell::Cell::get), "no sync");
        assert_eq!(store.inner().rewrites, 1);
        let text = fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        store.put("r", &id(1), false, at(1));
        let again = CleanTimes::open(dir.path());
        assert_eq!(
            ["p", "q", "r"].map(|path| again.get(path, &id(1), false).is_some()),
            [false, true, true]
        );
    }

    /// The same if there is no new file at first, as on a full disk.
    #[test]
    fn a_file_whose_lines_failed_to_sync_is_written_anew_as_soon_as_that_works() {
        let dir = tempfile::tempdir().unwrap();
        let store = CleanTimes::open(dir.path());
        store.put("p", &id(1), false, at(1));
        store.put("q", &id(1), false, at(1));
        store.forget("p");
        // The rewrite cannot make its temporary file.
        let temporary = dir.path().join(FILE_NAME).with_extension("tmp");
        fs::create_dir(&temporary).unwrap();
        FAIL_LINE_SYNC.with(|fail| fail.set(true));
        store.sync();
        assert!(!FAIL_LINE_SYNC.with(std::cell::Cell::get), "no sync");
        // The kernel would call this one a success.
        store.sync();
        assert_eq!(store.inner().rewrites, 0);
        fs::remove_dir(&temporary).unwrap();
        store.sync();
        assert_eq!(store.inner().rewrites, 1);
        let text = fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        store.sync();
        assert_eq!(store.inner().rewrites, 1, "once is enough");
    }

    /// What a jjfsd that has no use for the lines of new entries does to them.
    #[test]
    fn what_is_kept_of_new_entries_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let odd = "a\tb\nc\\d\r";
        let target = "t\n\t".repeat(1300);
        let private = NewDirectory {
            mode: 0o1700,
            time: Some((3, at(7))),
        };
        let unknown = NewDirectory {
            mode: 0o700,
            time: None,
        };
        {
            let times = CleanTimes::open(dir.path());
            times.put_new_directory(odd, private);
            times.put_new_directory("unknown", unknown);
            times.put_new_symlink("link", &target, at(9));
        }
        for _ in 0..2 {
            let times = CleanTimes::open(dir.path());
            assert_eq!(times.new_directory(odd), Some(private));
            assert_eq!(times.new_directory("unknown"), Some(unknown));
            assert_eq!(times.new_symlink("link", &target), Some(at(9)));
            // Of another entry with the name.
            assert_eq!(times.new_symlink("link", "other"), None);
            assert_eq!(times.new_directory("link"), None);
            assert_eq!(times.get_directory("unknown", &TreeId::new(vec![1])), None);
            // The next one reads a file that was written anew.
            times.inner().compact();
        }
        // A mode that is shown anyway needs no line.
        let times = CleanTimes::open(dir.path());
        let usual = NewDirectory {
            mode: DEFAULT_MODE,
            time: None,
        };
        times.put_new_directory("unknown", usual);
        assert_eq!(times.new_directory("unknown"), None);
        assert!(!times.has("unknown"));
    }

    /// A tree does not have them, so a listing of it says nothing about them.
    #[test]
    fn a_listing_of_the_tree_keeps_what_is_kept_of_new_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mode = |mode| NewDirectory { mode, time: None };
        let names = BTreeSet::from(["there".to_owned()]);
        let fill = |times: &CleanTimes| {
            times.put("gone/clean", &id(1), false, at(1));
            times.put_new_directory("gone", mode(0o700));
            times.put_new_directory("gone/new", mode(0o701));
            times.put_new_directory("there/new", mode(0o702));
            times.put_new_symlink("link", "target", at(2));
        };
        let times = CleanTimes::open(dir.path());
        fill(&times);
        times.retain_children_and_new("", &names);
        for times in [times, CleanTimes::open(dir.path())] {
            assert_eq!(times.get("gone/clean", &id(1), false), None);
            assert_eq!(times.new_directory("gone"), Some(mode(0o700)));
            assert_eq!(times.new_directory("gone/new"), Some(mode(0o701)));
            assert_eq!(times.new_directory("there/new"), Some(mode(0o702)));
            assert_eq!(times.new_symlink("link", "target"), Some(at(2)));
        }
        // The default jjfsd drops them, as it puts the new files aside.
        let times = CleanTimes::open(dir.path());
        times.retain_children("", &names);
        assert_eq!(times.new_directory("gone/new"), None);
        assert_eq!(times.new_directory("there/new"), Some(mode(0o702)));
    }

    #[test]
    fn a_rename_takes_what_is_kept_of_new_entries_along() {
        let dir = tempfile::tempdir().unwrap();
        let mode = |mode| NewDirectory { mode, time: None };
        let times = CleanTimes::open(dir.path());
        times.put_new_directory("one", mode(0o700));
        times.put_new_directory("one/deep", mode(0o701));
        times.put_new_directory("one-more", mode(0o702));
        times.put("one/clean", &id(1), false, at(1));
        let kept = times.new_entries_at("one");
        times.forget_new_tree("one");
        times.put_new_entries("two/one", &kept);
        for times in [times, CleanTimes::open(dir.path())] {
            assert_eq!(times.new_directory("one"), None);
            assert_eq!(times.new_directory("one/deep"), None);
            assert_eq!(times.new_directory("one-more"), Some(mode(0o702)));
            assert_eq!(times.new_directory("two/one"), Some(mode(0o700)));
            assert_eq!(times.new_directory("two/one/deep"), Some(mode(0o701)));
            assert!(!times.has("two/one/clean"));
        }
    }

    /// A time that goes costs a build. A mode that goes changes who may look.
    #[test]
    fn neither_an_eviction_nor_a_start_drops_the_mode_of_a_new_directory() {
        let old = NewDirectory {
            mode: 0o700,
            time: Some((1, at(0))),
        };
        let clean = |n: u64| Record {
            id: id(1).as_bytes().to_vec(),
            executable: false,
            time: at(n),
        };
        let full = MAX_RECORDS as u64 + MAX_RECORDS as u64 / 8;
        let mut records: BTreeMap<_, _> = (1..=full).map(|n| (format!("f{n}"), clean(n))).collect();
        records.insert("dir".to_owned(), old.record());

        let dir = tempfile::tempdir().unwrap();
        write_and_rename(
            &dir.path().join("tmp"),
            &dir.path().join(FILE_NAME),
            &records,
        )
        .unwrap();
        let times = CleanTimes::open(dir.path());
        assert!(!times.has("f1"), "nothing had to go");
        assert_eq!(times.new_directory("dir"), Some(old));

        evict_oldest(&mut records);
        assert!(!records.contains_key("f1"), "nothing had to go");
        assert_eq!(NewDirectory::of(&records["dir"]), Some(old));
    }

    /// On a full disk the file goes, and the next start shows 0755.
    #[test]
    fn without_a_file_nothing_is_kept_and_nothing_fails() {
        let dir = tempfile::tempdir().unwrap();
        let mode = NewDirectory {
            mode: 0o700,
            time: None,
        };
        let times = CleanTimes::open(dir.path());
        times.inner().file = Some(fs::File::options().write(true).open("/dev/full").unwrap());
        times.put_new_directory("one", mode);
        times.put_new_directory("two", mode);
        assert!(times.inner().warned_of_modes);
        assert_eq!(times.new_directory("two"), Some(mode));
        assert_eq!(CleanTimes::open(dir.path()).new_directory("one"), None);
    }
}
