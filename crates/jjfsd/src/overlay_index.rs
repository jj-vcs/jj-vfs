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

//! The persisted index of the ignored-file overlay. Owner: package A6.
//!
//! * One file, `<state dir>/overlay/index`, of tab-separated lines appended as
//!   entries change. [`rewrite`] starts it with `version <n>`; an index without
//!   that line is version 1, and [`load`] refuses an index of a newer version
//!   than [`VERSION`], instead of dropping lines it does not know (version 2
//!   added `link`). `set <path> <kind> <data>` records an overlay entry (`kind`
//!   is `f`, `x` for an executable file, `d` or `l`; `data` is the name of the
//!   bytes file under `overlay/data`, or the target of a symlink; a file's line
//!   may end with its permission bits in octal), `link` records one in the same
//!   fields, for a further name (hard link) of a file another record already
//!   names the bytes file of, `rm <path>` removes the path alone, `mv <old>
//!   <new>` moves it and what is below it, and `del <path>` removes the path
//!   and everything below it. Files whose records name one bytes file are one
//!   inode. Fields escape `\`, tab, newline and carriage return, and lines end
//!   at a newline only. `rm` with the empty path changes nothing, and is what a
//!   rename writes to find out that the disk has room, before it removes
//!   anything. A line is written before the create that it records returns to
//!   the kernel, but is not fsynced, except when an application fsyncs an
//!   ignored file (that syncs the index and the `overlay/data` directory, so
//!   the file keeps its name and its record): a crash of jjfsd loses nothing,
//!   and a power loss can cost the tail, whose bytes files then lack a record
//!   and are moved to a `lost-` directory at the next start, never deleted.
//! * [`load`] replays the lines in order. A line that does not parse is
//!   dropped, so is a last line without its newline (a short write). A `set`
//!   whose bytes file is missing is kept by [`load`], and dropped by the
//!   overlay at start (`load_overlay`): every overlay file has its bytes file
//!   from its create on, so such a line is one whose operation never completed.
//!   [`rewrite`] then stores the live entries alone, through a temporary file
//!   that is synced, and a rename, so the index never holds a half-written
//!   state.
//! * Paths are the mount paths of the entries at the time of the line; a
//!   restart has no renamed tree directories, so they equal tree paths.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;

/// The format version of the index, written as its first line by [`rewrite`].
/// An index without the line is version 1 (the first lines had none); version
/// 2 added the `link` line. A line type added later raises the version, and an
/// older jjfsd refuses an index of a newer one instead of dropping the lines
/// it does not know.
const VERSION: u32 = 2;

/// How much disk the index keeps for itself (see [`fill_reserve`]).
const RESERVE_BYTES: u64 = 64 * 1024;

/// The file that holds the index's reserve.
fn reserve_path(index: &Path) -> std::path::PathBuf {
    index.with_extension("reserve")
}

/// Sets aside a little disk for the lines that free space. On a full disk the
/// line recording that `rm -rf target` removed a file cannot be appended, so
/// its bytes are never deleted, and nothing frees the space the line needs.
/// The reserve is a file of [`RESERVE_BYTES`] allocated now, and removed
/// ([`release_reserve`]) at the moment such a line, or the rewrite that
/// replaces it, finds the disk full. Best effort: where the file cannot be
/// made there is no reserve.
pub fn fill_reserve(index: &Path) {
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd as _;
    let path = reserve_path(index);
    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() >= RESERVE_BYTES) {
        return;
    }
    let made = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .and_then(|file| {
            // SAFETY: `file` is open for the call, and the arguments are in
            // range.
            #[cfg(target_os = "linux")]
            let error = unsafe { libc::posix_fallocate(file.as_raw_fd(), 0, RESERVE_BYTES as _) };
            // No `posix_fallocate` on other targets (libc has none for
            // Apple's): a sparse file holds no room, so it is only as good as
            // the disk.
            #[cfg(not(target_os = "linux"))]
            let error = match file.set_len(RESERVE_BYTES) {
                Ok(()) => 0,
                Err(error) => error.raw_os_error().unwrap_or(libc::EIO),
            };
            if error == 0 {
                Ok(())
            } else {
                Err(io::Error::from_raw_os_error(error))
            }
        });
    if made.is_err() {
        let _ = fs::remove_file(&path);
    }
}

/// Gives the reserve back to the disk; whether there was one.
pub fn release_reserve(index: &Path) -> bool {
    fs::remove_file(reserve_path(index)).is_ok()
}

/// Whether the reserve is held.
pub fn reserve_held(index: &Path) -> bool {
    reserve_path(index).exists()
}

/// What kind of entry an overlay entry is, with what its restart needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersistKind {
    File { executable: bool },
    Dir,
    Symlink,
}

/// One overlay entry as the index records it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Persist {
    pub kind: PersistKind,
    /// The bytes file name for a file, the target for a symlink, else empty.
    pub data: String,
    /// A file's permission bits, when known (older indexes lack them).
    pub perm: Option<u16>,
}

fn escape(field: &str) -> String {
    field
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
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
            None => out.push('\\'),
        }
    }
    out
}

fn kind_code(kind: &PersistKind) -> &'static str {
    match kind {
        PersistKind::File { executable: false } => "f",
        PersistKind::File { executable: true } => "x",
        PersistKind::Dir => "d",
        PersistKind::Symlink => "l",
    }
}

#[cfg(test)]
fn set_line(path: &str, entry: &Persist) -> String {
    record_line("set", path, entry)
}

/// A `set` or `link` line.
fn record_line(verb: &str, path: &str, entry: &Persist) -> String {
    let perm = entry
        .perm
        .map(|perm| format!("\t{perm:o}"))
        .unwrap_or_default();
    format!(
        "{verb}\t{}\t{}\t{}{perm}\n",
        escape(path),
        kind_code(&entry.kind),
        escape(&entry.data)
    )
}

/// The bytes file a record names, for a file; symlinks and directories have
/// none.
fn bytes_file(entry: &Persist) -> Option<&str> {
    matches!(entry.kind, PersistKind::File { .. }).then_some(entry.data.as_str())
}

/// The paths below `path` (not `path` itself) in `entries`.
fn below(entries: &BTreeMap<String, Persist>, path: &str) -> Vec<String> {
    let below = format!("{path}/");
    entries
        .range(below.clone()..)
        .take_while(|(name, _)| name.starts_with(&below))
        .map(|(name, _)| name.clone())
        .collect()
}

/// What a `rm` line does to the entries; returns what it removed.
fn apply_rm(entries: &mut BTreeMap<String, Persist>, path: &str) -> Vec<Persist> {
    entries.remove(path).into_iter().collect()
}

/// What a `del` line does to the entries; returns what it removed.
fn apply_del(entries: &mut BTreeMap<String, Persist>, path: &str) -> Vec<Persist> {
    let mut removed: Vec<Persist> = entries.remove(path).into_iter().collect();
    for name in below(entries, path) {
        removed.extend(entries.remove(&name));
    }
    removed
}

/// What a `mv` line does to the entries; returns what it replaced.
fn apply_mv(entries: &mut BTreeMap<String, Persist>, old: &str, new: &str) -> Vec<Persist> {
    let mut moved: Vec<String> = below(entries, old);
    if entries.contains_key(old) {
        moved.push(old.to_owned());
    }
    if moved.is_empty() {
        return Vec::new();
    }
    let moved: Vec<(String, Persist)> = moved
        .into_iter()
        .filter_map(|name| entries.remove(&name).map(|entry| (name, entry)))
        .collect();
    // A rename over an existing path replaces it.
    let replaced = apply_del(entries, new);
    for (name, entry) in moved {
        entries.insert(format!("{new}{}", &name[old.len()..]), entry);
    }
    replaced
}

/// How many records name each bytes file.
fn count_refs(entries: &BTreeMap<String, Persist>) -> HashMap<String, usize> {
    let mut refs = HashMap::new();
    for entry in entries.values() {
        if let Some(file) = bytes_file(entry) {
            *refs.entry(file.to_owned()).or_insert(0) += 1;
        }
    }
    refs
}

/// Appends lines to the index, and keeps what they amount to in memory.
/// Every change is applied in memory first, and its line queued; lines are
/// written in order, so the file always holds a prefix of them. When an append
/// fails (a full disk), what part of the line reached the file is cut off
/// again and the line stays queued for the next change (or
/// [`Journal::repair`], which every snapshot calls). Only when the file may not
/// hold such a prefix (the cut failed, or a compaction replaced the file under
/// this handle) is it broken: then nothing is appended until it was rewritten
/// whole from memory, through a temporary file and a rename. While a broken
/// journal's rewrite keeps failing (no temporary file can be made), nothing
/// reaches the file, and nothing safely could: the handle may name a file
/// that no longer is the index.
pub struct Journal {
    file: fs::File,
    path: std::path::PathBuf,
    entries: BTreeMap<String, Persist>,
    /// How many of `entries` name each bytes file.
    refs: HashMap<String, usize>,
    /// Lines not written yet, in order.
    queued: std::collections::VecDeque<String>,
    /// The file may not hold a prefix of the lines; see above.
    broken: bool,
    /// The file starts with the `version` line, which every `link` line needs
    /// before it (an older jjfsd drops a line it does not know).
    versioned: bool,
    /// How many appends fail, for tests, and whether each writes half its
    /// line first (a short write).
    #[cfg(feature = "test-hooks")]
    fail_appends: (usize, bool),
    /// How many appends succeed before `fail_appends` takes effect.
    #[cfg(feature = "test-hooks")]
    pass_appends: usize,
    /// How many appends were tried (test hook).
    #[cfg(feature = "test-hooks")]
    appends_made: usize,
    /// How many times the file was synced (test hook).
    #[cfg(feature = "test-hooks")]
    syncs_made: usize,
    /// Every append fails as on a full disk while the reserve is held.
    #[cfg(feature = "test-hooks")]
    full_until_reserve_released: bool,
    /// The last append failed by `fail_appends`.
    #[cfg(feature = "test-hooks")]
    injected: bool,
    /// The next open of a rewritten index fails.
    #[cfg(feature = "test-hooks")]
    fail_reopen: bool,
}

impl Journal {
    /// Appends to the index at `path`, which holds `entries`.
    pub fn open(path: &Path, entries: BTreeMap<String, Persist>) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        fill_reserve(path);
        // Only a header of version 2 or more lets `link` lines follow: a
        // `version\t1` header, which the jjfsd before hard links writes, is
        // read by it as an index that drops them.
        let versioned = fs::read(path).is_ok_and(|bytes| {
            let first = bytes
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();
            String::from_utf8_lossy(first)
                .strip_prefix("version\t")
                .and_then(|version| version.trim().parse::<u32>().ok())
                .is_some_and(|version| version >= 2)
        });
        Ok(Self {
            file,
            versioned,
            path: path.to_owned(),
            refs: count_refs(&entries),
            entries,
            queued: std::collections::VecDeque::new(),
            broken: false,
            #[cfg(feature = "test-hooks")]
            fail_appends: (0, false),
            #[cfg(feature = "test-hooks")]
            pass_appends: 0,
            #[cfg(feature = "test-hooks")]
            appends_made: 0,
            #[cfg(feature = "test-hooks")]
            syncs_made: 0,
            #[cfg(feature = "test-hooks")]
            full_until_reserve_released: false,
            #[cfg(feature = "test-hooks")]
            injected: false,
            #[cfg(feature = "test-hooks")]
            fail_reopen: false,
        })
    }

    /// Makes the next `count` appends fail as a full disk would, writing
    /// nothing, or (`short`) half the line.
    #[cfg(feature = "test-hooks")]
    pub fn fail_appends(&mut self, count: usize, short: bool) {
        self.fail_appends = (count, short);
        self.pass_appends = 0;
    }

    /// Lets the next `pass` appends succeed, then makes the `count` after
    /// them fail as a full disk would.
    #[cfg(feature = "test-hooks")]
    pub fn fail_appends_after(&mut self, pass: usize, count: usize) {
        self.fail_appends = (count, false);
        self.pass_appends = pass;
    }

    /// Makes the next open of a rewritten index fail, as with too many open
    /// files: the index is replaced, but not opened.
    #[cfg(feature = "test-hooks")]
    pub fn fail_next_reopen(&mut self) {
        self.fail_reopen = true;
    }

    /// How many times the file was synced so far.
    #[cfg(feature = "test-hooks")]
    pub fn syncs_made(&self) -> usize {
        self.syncs_made
    }

    /// Writes the lines still queued and syncs the file, so that every line
    /// so far is there after a crash of the machine.
    pub fn sync(&mut self) -> io::Result<()> {
        self.repair()?;
        #[cfg(feature = "test-hooks")]
        {
            self.syncs_made += 1;
        }
        self.file.sync_all()
    }

    /// How many appends were tried so far.
    #[cfg(feature = "test-hooks")]
    pub fn appends_made(&self) -> usize {
        self.appends_made
    }

    /// Makes every append fail as a full disk would, until the reserve is
    /// released.
    #[cfg(feature = "test-hooks")]
    pub fn fill_disk_until_reserve_released(&mut self) {
        self.full_until_reserve_released = true;
    }

    fn append(&mut self, line: &str) -> io::Result<()> {
        if self.broken {
            // The rewrite holds this change too.
            return self.repair();
        }
        self.queued.push_back(line.to_owned());
        self.write_queued()
    }

    /// Writes the queued lines in order, until one fails.
    fn write_queued(&mut self) -> io::Result<()> {
        while let Some(line) = self.queued.pop_front() {
            let length = self.file.metadata().map(|metadata| metadata.len());
            let mut written = self.write_line(&line);
            // A line that frees space may use the reserve.
            if let Err(error) = &written
                && error.raw_os_error() == Some(libc::ENOSPC)
                && (line.starts_with("rm\t") || line.starts_with("del\t"))
                && !self.failure_was_injected()
                && release_reserve(&self.path)
            {
                // Without what part of the line reached the file.
                if length
                    .as_ref()
                    .is_ok_and(|length| self.file.set_len(*length).is_ok())
                {
                    written = self.write_line(&line);
                }
            }
            if let Err(error) = written {
                // Cut off what part of the line reached the file, so it holds
                // the lines before this one, and keep the line for later.
                let cut = length.and_then(|length| self.file.set_len(length));
                self.queued.push_front(line);
                if cut.is_err() {
                    self.broken = true;
                }
                return Err(error);
            }
        }
        Ok(())
    }

    /// Whether the last append failed through [`Self::fail_appends`], which
    /// stands for a failure that no reserve helps.
    fn failure_was_injected(&self) -> bool {
        #[cfg(feature = "test-hooks")]
        return self.injected;
        #[cfg(not(feature = "test-hooks"))]
        false
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        #[cfg(feature = "test-hooks")]
        {
            self.injected = false;
            self.appends_made += 1;
        }
        #[cfg(feature = "test-hooks")]
        if self.full_until_reserve_released && reserve_held(&self.path) {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        #[cfg(feature = "test-hooks")]
        if self.fail_appends.0 > 0 && self.pass_appends > 0 {
            self.pass_appends -= 1;
        } else if self.fail_appends.0 > 0 {
            self.fail_appends.0 -= 1;
            self.injected = true;
            if self.fail_appends.1 {
                self.file.write_all(&line.as_bytes()[..line.len() / 2])?;
            }
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        self.file.write_all(line.as_bytes())
    }

    /// Writes the queued lines, or, if the file is broken, rewrites it from
    /// memory.
    pub fn repair(&mut self) -> io::Result<()> {
        if !self.broken {
            return self.write_queued();
        }
        self.rewrite_from_memory()
    }

    /// Replaces the index with what memory holds, the queued lines included,
    /// and appends to the new file from now on.
    fn rewrite_from_memory(&mut self) -> io::Result<()> {
        rewrite(&self.path, &self.entries)?;
        // The handle names the replaced file now: nothing may be appended to
        // it, should the new one not open.
        self.broken = true;
        self.reopen()?;
        self.queued.clear();
        self.broken = false;
        self.versioned = true;
        Ok(())
    }

    /// Opens the index that [`rewrite`] put in place.
    fn reopen(&mut self) -> io::Result<()> {
        #[cfg(feature = "test-hooks")]
        if std::mem::take(&mut self.fail_reopen) {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        self.file = fs::OpenOptions::new().append(true).open(&self.path)?;
        Ok(())
    }

    /// Before a `link` line is written (`line` holds it): puts the `version`
    /// header at the start of the index, by one rewrite of what the index
    /// holds. An older jjfsd reads a `link` line without it as a line it does
    /// not know, and drops it. Call it before the change the line records is
    /// made, so that the rewrite does not hold it.
    fn ensure_version_for(&mut self, line: &str) -> io::Result<()> {
        if self.versioned || !line.split_inclusive('\n').any(|l| l.starts_with("link\t")) {
            return Ok(());
        }
        // Lines queued earlier are in memory too: the rewrite holds them.
        self.rewrite_from_memory()
    }

    /// Whether some change is not on disk yet: lines queued, or a rewrite
    /// due.
    pub fn has_unwritten(&self) -> bool {
        self.broken || !self.queued.is_empty()
    }

    /// Takes the file as no longer matching memory: the next change rewrites
    /// it first (and opens it again).
    pub fn mark_broken(&mut self) {
        self.broken = true;
    }

    /// Whether the index holds a record at exactly `path`.
    pub fn holds(&self, path: &str) -> bool {
        self.entries.contains_key(path)
    }

    /// Whether the index holds a record at `path` or below it.
    pub fn holds_at_or_below(&self, path: &str) -> bool {
        self.entries.contains_key(path) || !below(&self.entries, path).is_empty()
    }

    /// Writes `line` before the change it records is made (a write-ahead
    /// line): lines queued earlier first, in order. If any of them cannot be
    /// written the error comes back and neither this line nor `apply` is
    /// kept, so the caller refuses its operation and nothing needs undoing.
    /// Never uses the reserve (see [`fill_reserve`]): only removal lines may.
    fn append_ahead(&mut self, line: &str, apply: impl FnOnce(&mut Self)) -> io::Result<()> {
        self.repair()?;
        self.ensure_version_for(line)?;
        let length = self.file.metadata().map(|metadata| metadata.len());
        if let Err(error) = self.write_line(line) {
            // Cut off what part of the line reached the file.
            let cut = length.and_then(|length| self.file.set_len(length));
            if cut.is_err() {
                self.broken = true;
            }
            return Err(error);
        }
        apply(self);
        Ok(())
    }

    /// Whether a line can be written now: the queued ones are written, and
    /// then a line that changes nothing (the removal of the empty path), which
    /// is written ahead like the lines of a move, so it never uses the reserve.
    /// A rename asks this before it removes anything, so that the move's own
    /// line is not what fails after the entry it replaces is gone.
    pub fn check_room(&mut self) -> io::Result<()> {
        self.append_ahead("rm\t\n", |_| {})
    }

    /// Records `entry` at `path` before the entry exists; see
    /// [`Self::append_ahead`].
    pub fn set_ahead(&mut self, path: &str, entry: &Persist) -> io::Result<()> {
        // A name of a file some record names already is written as a `link`.
        let verb = if bytes_file(entry).is_some_and(|file| {
            let own = self
                .entries
                .get(path)
                .is_some_and(|old| bytes_file(old) == Some(file));
            self.bytes_file_refs(file) > usize::from(own)
        }) {
            "link"
        } else {
            "set"
        };
        self.append_ahead(&record_line(verb, path, entry), |journal| {
            journal.insert(path, entry);
        })
    }

    /// Records the move of `old` (and what is below it) to `new` before the
    /// move is made; see [`Self::append_ahead`].
    pub fn mv_ahead(&mut self, old: &str, new: &str) -> io::Result<()> {
        self.append_ahead(
            &format!("mv\t{}\t{}\n", escape(old), escape(new)),
            |journal| {
                let replaced = apply_mv(&mut journal.entries, old, new);
                journal.unref(replaced);
            },
        )
    }

    /// Records `changes` before they are made, as one append: a refusal
    /// leaves none of them. The append is not atomic across a crash: each line
    /// replays on its own, so a crash that cuts the append between two lines
    /// keeps the earlier changes without the later ones (and a line cut in
    /// the middle is dropped). A record left set aside that way is dropped by
    /// the next start: a file's bytes go to `lost-`, a symlink's target is
    /// gone. See [`Self::append_ahead`].
    pub fn changes_ahead(&mut self, changes: &[Change]) -> io::Result<()> {
        let line = self.lines_of(changes);
        self.append_ahead(&line, |journal| {
            for change in changes {
                journal.apply_change(change);
            }
        })
    }

    /// Records `changes` as one line group that is queued when the disk has
    /// no room (like [`Self::mv`]): for a rollback, which is never refused.
    pub fn changes_queued(&mut self, changes: &[Change]) -> io::Result<()> {
        let line = self.lines_of(changes);
        if self.ensure_version_for(&line).is_err() {
            self.broken = true;
        }
        for change in changes {
            self.apply_change(change);
        }
        self.append(&line)
    }

    /// The lines of `changes`; a record of a file some other record names is a
    /// `link` line, as in [`Self::record`].
    fn lines_of(&self, changes: &[Change]) -> String {
        changes
            .iter()
            .map(|change| match change {
                Change::Set(path, entry) => {
                    let linked = bytes_file(entry).is_some_and(|file| {
                        let own = self
                            .entries
                            .get(path)
                            .is_some_and(|old| bytes_file(old) == Some(file));
                        self.bytes_file_refs(file) > usize::from(own)
                    });
                    record_line(if linked { "link" } else { "set" }, path, entry)
                }
                Change::Mv(old, new) => format!("mv\t{}\t{}\n", escape(old), escape(new)),
            })
            .collect()
    }

    fn apply_change(&mut self, change: &Change) {
        match change {
            Change::Set(path, entry) => self.insert(path, entry),
            Change::Mv(old, new) => {
                let replaced = apply_mv(&mut self.entries, old, new);
                self.unref(replaced);
            }
        }
    }

    /// The record at exactly `path`.
    pub fn get(&self, path: &str) -> Option<&Persist> {
        self.entries.get(path)
    }

    /// The record at exactly `path`, if any.
    pub fn record_at(&self, path: &str) -> Option<&Persist> {
        self.entries.get(path)
    }

    /// The path of a record that names the bytes file `name`.
    pub fn path_of_bytes_file(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(_, entry)| bytes_file(entry) == Some(name))
            .map(|(path, _)| path.as_str())
    }

    /// Whether some record names the bytes file `name`.
    pub fn names_bytes_file(&self, name: &str) -> bool {
        self.refs.get(name).is_some_and(|count| *count > 0)
    }

    /// How many records name the bytes file `name`.
    pub fn bytes_file_refs(&self, name: &str) -> usize {
        self.refs.get(name).copied().unwrap_or(0)
    }

    fn unref(&mut self, removed: Vec<Persist>) {
        for entry in removed {
            if let Some(file) = bytes_file(&entry)
                && let Some(count) = self.refs.get_mut(file)
            {
                *count -= 1;
                if *count == 0 {
                    self.refs.remove(file);
                }
            }
        }
    }

    pub fn set(&mut self, path: &str, entry: &Persist) -> io::Result<()> {
        self.insert(path, entry);
        self.append(&record_line("set", path, entry))
    }

    /// Records `entry` at `path`, as [`Self::set`] does, with a `link` line
    /// when another record names its bytes file already (a further name of
    /// one file; see the module documentation).
    pub fn record(&mut self, path: &str, entry: &Persist) -> io::Result<()> {
        let linked = bytes_file(entry).is_some_and(|file| {
            let own = self
                .entries
                .get(path)
                .is_some_and(|old| bytes_file(old) == Some(file));
            self.bytes_file_refs(file) > usize::from(own)
        });
        let verb = if linked { "link" } else { "set" };
        let line = record_line(verb, path, entry);
        if self.ensure_version_for(&line).is_err() {
            // The next change rewrites the index from memory, which holds
            // this one and the header.
            self.broken = true;
        }
        self.insert(path, entry);
        self.append(&line)
    }

    fn insert(&mut self, path: &str, entry: &Persist) {
        let old = self.entries.insert(path.to_owned(), entry.clone());
        self.unref(old.into_iter().collect());
        if let Some(file) = bytes_file(entry) {
            *self.refs.entry(file.to_owned()).or_insert(0) += 1;
        }
    }

    pub fn mv(&mut self, old: &str, new: &str) -> io::Result<()> {
        let replaced = apply_mv(&mut self.entries, old, new);
        self.unref(replaced);
        self.append(&format!("mv\t{}\t{}\n", escape(old), escape(new)))
    }

    /// Removes the path alone, not what is below it.
    pub fn rm(&mut self, path: &str) -> io::Result<()> {
        let removed = apply_rm(&mut self.entries, path);
        self.unref(removed);
        self.append(&format!("rm\t{}\n", escape(path)))
    }

    pub fn del(&mut self, path: &str) -> io::Result<()> {
        let removed = apply_del(&mut self.entries, path);
        self.unref(removed);
        self.append(&format!("del\t{}\n", escape(path)))
    }
}

/// A change of the index that is written with others as one append.
pub enum Change {
    Set(String, Persist),
    Mv(String, String),
}

/// What replaying the index gave.
pub struct Loaded {
    pub entries: BTreeMap<String, Persist>,
    /// How many lines were applied.
    pub lines: usize,
    /// Whether the file holds nothing but whole lines that were applied: no
    /// garbage, and no fragment of a line at its end. Only then may it be
    /// appended to as it is.
    pub intact: bool,
}

/// Replays the index at `path`; a missing index is an empty one.
pub fn load(path: &Path) -> io::Result<BTreeMap<String, Persist>> {
    Ok(load_checked(path)?.entries)
}

/// Cuts a fragment of a line off the end of the index at `path`: what follows
/// its last newline. Needs no room on the disk.
pub fn cut_torn_tail(path: &Path) -> io::Result<()> {
    let bytes = fs::read(path)?;
    let whole = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1);
    if whole < bytes.len() {
        fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(whole as u64)?;
    }
    Ok(())
}

/// Replays the index at `path` like [`load`], and tells how clean it was.
pub fn load_checked(path: &Path) -> io::Result<Loaded> {
    let text = match fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Loaded {
                entries: BTreeMap::new(),
                lines: 0,
                intact: true,
            });
        }
        Err(error) => return Err(error),
    };
    let mut intact = text.is_empty() || text.ends_with('\n');
    let mut lines = 0;
    let mut entries = BTreeMap::new();
    // Only whole lines count: a last line without its newline is what a short
    // write on a full disk leaves, and read as it stands it could name
    // another path (`del d` of `del d/z.o`). Such a fragment is never
    // followed by more lines: a failed append is cut off again, or the file
    // is rewritten before the next line, and a start rewrites a file that is
    // not intact, or cuts the fragment off (see `load_overlay`). Lines end at
    // `\n` only: an older index may hold a `\r` unescaped, at the end of a
    // path.
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    for line in whole.split('\n') {
        if text.is_empty() {
            break;
        }
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["set" | "link", path, kind, data] | ["set" | "link", path, kind, data, _] => {
                let perm = match fields.get(4) {
                    Some(perm) => match u16::from_str_radix(perm, 8) {
                        Ok(perm) if perm <= 0o7777 => Some(perm),
                        _ => {
                            intact = false;
                            continue;
                        }
                    },
                    None => None,
                };
                let kind = match *kind {
                    "f" => PersistKind::File { executable: false },
                    "x" => PersistKind::File { executable: true },
                    "d" => PersistKind::Dir,
                    "l" => PersistKind::Symlink,
                    _ => {
                        intact = false;
                        continue;
                    }
                };
                entries.insert(
                    unescape(path),
                    Persist {
                        kind,
                        data: unescape(data),
                        perm,
                    },
                );
            }
            ["version", version] => match version.parse::<u32>() {
                Ok(version) if version <= VERSION => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "the overlay index is of format version {version:?}, newer than the \
                             {VERSION} this jjfsd reads"
                        ),
                    ));
                }
            },
            ["rm", path] => {
                apply_rm(&mut entries, &unescape(path));
            }
            ["del", path] => {
                apply_del(&mut entries, &unescape(path));
            }
            ["mv", old, new] => {
                apply_mv(&mut entries, &unescape(old), &unescape(new));
            }
            _ => {
                intact = false;
                continue;
            }
        }
        lines += 1;
    }
    Ok(Loaded {
        entries,
        lines,
        intact,
    })
}

/// The error of [`rewrite`]: the index was not replaced, and is still the
/// file it was. Everything that can fail comes before the rename, and a rename
/// is atomic; a failure to sync the directory after it is only logged.
#[derive(Debug)]
pub struct NotReplaced(pub io::Error);

impl std::fmt::Display for NotReplaced {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "the index was not replaced: {}", self.0)
    }
}

impl From<NotReplaced> for io::Error {
    fn from(error: NotReplaced) -> Self {
        error.0
    }
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static FULL_FOR_REWRITES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Makes every [`rewrite`] on this thread fail as on a full disk while `full`
/// is set, so tests can start jjfsd on a disk with no room for a second copy
/// of the index.
#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn fill_disk_for_rewrites(full: bool) {
    FULL_FOR_REWRITES.with(|cell| cell.set(full));
}

/// Replaces the index at `path` with exactly `entries`, through a temporary
/// file that is synced and a rename. On error a leftover temporary file is
/// removed.
pub fn rewrite(path: &Path, entries: &BTreeMap<String, Persist>) -> Result<(), NotReplaced> {
    #[cfg(feature = "test-hooks")]
    if FULL_FOR_REWRITES.with(std::cell::Cell::get) {
        return Err(NotReplaced(io::Error::from_raw_os_error(libc::ENOSPC)));
    }
    let temporary = path.with_extension("tmp");
    let mut text = format!("version\t{VERSION}\n");
    let mut seen = std::collections::HashSet::new();
    for (name, entry) in entries {
        // The first record of a bytes file is a `set`, the further names
        // `link` (see the module documentation).
        let verb = match bytes_file(entry) {
            Some(file) if !seen.insert(file) => "link",
            _ => "set",
        };
        text.push_str(&record_line(verb, name, entry));
    }
    let written = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(text.as_bytes())?;
        // On disk before it replaces the index, and the replacement too.
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if let Err(error) = written {
        // Best effort: whatever stands at the temporary path and is no file
        // stays.
        let _ = fs::remove_file(&temporary);
        return Err(NotReplaced(error));
    }
    // The new index is in place: a failure to sync its directory costs only
    // the rename on a power loss.
    if let Some(directory) = path.parent()
        && let Err(error) = fs::File::open(directory).and_then(|directory| directory.sync_all())
    {
        tracing::warn!(
            "cannot sync {} after replacing the overlay index: {error}",
            directory.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(data: &str) -> Persist {
        Persist {
            kind: PersistKind::File { executable: false },
            data: data.to_owned(),
            perm: None,
        }
    }

    #[test]
    fn a_rewritten_index_starts_with_its_version_and_replays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let entries = BTreeMap::from([("a".to_owned(), file("1"))]);
        rewrite(&path, &entries).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().next(), Some("version\t2"), "{text:?}");
        assert_eq!(load(&path).unwrap(), entries);
    }

    #[test]
    fn an_index_of_a_newer_version_is_refused_not_read_in_part() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        fs::write(&path, "version\t99\nset\ta\tf\t1\nlink\tb\ta\n").unwrap();
        let error = load(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        // The index is untouched.
        assert!(fs::read_to_string(&path).unwrap().contains("link"));
    }

    #[test]
    fn an_index_without_a_version_line_is_version_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        fs::write(&path, "set\ta\tf\t1\n").unwrap();
        assert_eq!(load(&path).unwrap().keys().collect::<Vec<_>>(), ["a"]);
    }

    #[test]
    fn permission_bits_replay_and_older_lines_have_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        fs::write(&path, "set\told\tf\t1\nset\tbad\tf\t2\t99999\n").unwrap();
        let mut journal = Journal::open(&path, load(&path).unwrap()).unwrap();
        let secret = Persist {
            perm: Some(0o600),
            ..file("3")
        };
        journal.set("secret", &secret).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded["old"].perm, None);
        assert!(!loaded.contains_key("bad"));
        assert_eq!(loaded["secret"], secret);
    }

    #[test]
    fn lines_replay_in_order_and_a_del_takes_the_subtree() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
        journal
            .set(
                "target",
                &Persist {
                    kind: PersistKind::Dir,
                    data: String::new(),
                    perm: None,
                },
            )
            .unwrap();
        journal.set("target/a.o", &file("1")).unwrap();
        journal.set("target/b.o", &file("2")).unwrap();
        journal.set("targets", &file("3")).unwrap();
        journal.del("target").unwrap();
        journal.set("moved/a", &file("5")).unwrap();
        journal.mv("moved", "renamed").unwrap();
        journal.set("odd\tname\n", &file("4")).unwrap();
        let entries = load(&path).unwrap();
        assert_eq!(
            entries.keys().collect::<Vec<_>>(),
            ["odd\tname\n", "renamed/a", "targets"]
        );
        rewrite(&path, &entries).unwrap();
        assert_eq!(load(&path).unwrap(), entries);
    }

    #[test]
    fn a_path_ending_in_a_carriage_return_survives_a_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
        journal.set("foo", &file("1")).unwrap();
        journal.set("bar\r", &file("2")).unwrap();
        journal.del("bar\r").unwrap();
        journal.set("foo\r", &file("3")).unwrap();
        journal.rm("foo\r").unwrap();
        assert_eq!(load(&path).unwrap().keys().collect::<Vec<_>>(), ["foo"]);
    }

    /// Every awkward name, alone, at the end of a path or as a directory,
    /// replays as written: through `set`, `mv`, `rm` and `del`, and through a
    /// rewrite.
    #[test]
    fn awkward_names_replay_as_written() {
        let awkward = [
            "\r", "\n", "\t", "\\", "a\\", "\\t", "\\n", "\\\\", "\r\n", "\n\r", "x\ry", " ",
            "a b", "é", "日本", "\u{7f}", "\u{1}", "\u{0}", "%", "\u{feff}",
        ];
        for name in awkward {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("index");
            let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
            let paths = [
                name.to_owned(),
                format!("d/{name}"),
                format!("{name}/x"),
                format!("{name}/{name}"),
            ];
            for (n, p) in paths.iter().enumerate() {
                journal.set(p, &file(&format!("{n}{name}"))).unwrap();
            }
            journal.set("other", &file("o")).unwrap();
            journal.mv(&paths[1], &format!("e/{name}")).unwrap();
            journal.rm(&paths[0]).unwrap();
            journal.del(&format!("{name}/x")).unwrap();
            let mut expected = BTreeMap::new();
            expected.insert(format!("e/{name}"), file(&format!("1{name}")));
            expected.insert(format!("{name}/{name}"), file(&format!("3{name}")));
            expected.insert("other".to_owned(), file("o"));
            let loaded = load(&path).unwrap();
            assert_eq!(
                loaded,
                expected,
                "{name:?}: {:?}",
                fs::read_to_string(&path)
            );
            assert_eq!(journal.entries, expected, "{name:?}: the copy in memory");
            rewrite(&path, &loaded).unwrap();
            assert_eq!(load(&path).unwrap(), expected, "{name:?} after a rewrite");
        }
    }

    /// Escaping is one to one over strings of the awkward characters, and a
    /// random journal over such paths replays to what it holds in memory.
    #[test]
    fn escaping_is_one_to_one_and_a_random_journal_replays() {
        let alphabet = [
            '\\', 't', 'n', 'r', '\t', '\n', '\r', 'a', '/', '\u{0}', 'é', '日',
        ];
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut word = |max: u64, min: usize| -> String {
            let len = min + (next() % max) as usize;
            (0..len)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect()
        };
        for _ in 0..200_000 {
            let s = word(9, 0);
            let escaped = escape(&s);
            assert!(
                !escaped.contains(['\t', '\n', '\r']),
                "{s:?} -> {escaped:?}"
            );
            assert_eq!(unescape(&escaped), s, "{s:?} -> {escaped:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        for _ in 0..3000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let s = word(6, 1);
            match seed % 4 {
                0 | 1 => journal.set(&s, &file(&s)).unwrap(),
                2 => journal.rm(&s).unwrap(),
                _ => {
                    let reversed: String = s.chars().rev().collect();
                    journal.mv(&s, &reversed).unwrap();
                }
            }
        }
        assert_eq!(load(&path).unwrap(), journal.entries);
    }

    /// Under random failed and short appends, the file always holds exactly
    /// the lines written so far, in order, and the queue the rest.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn the_file_holds_an_exact_prefix_of_the_lines_under_failures() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
        let names = ["a", "b", "a/c", "d"];
        let mut lines: Vec<String> = Vec::new();
        let mut seed: u64 = 0x1234_5678_9abc_def1;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..5000 {
            let roll = next();
            if roll % 3 == 0 {
                journal.fail_appends((roll % 3) as usize + 1, roll % 2 == 0);
            }
            let x = names[(next() % 4) as usize];
            let y = names[(next() % 4) as usize];
            let line = match next() % 4 {
                0 => {
                    let _ = journal.set(x, &file(x));
                    set_line(x, &file(x))
                }
                1 => {
                    let _ = journal.rm(x);
                    format!("rm\t{}\n", escape(x))
                }
                2 => {
                    let _ = journal.del(x);
                    format!("del\t{}\n", escape(x))
                }
                _ => {
                    let _ = journal.mv(x, y);
                    format!("mv\t{}\t{}\n", escape(x), escape(y))
                }
            };
            lines.push(line);
            assert!(!journal.broken);
            let written = lines.len() - journal.queued.len();
            let on_disk = fs::read_to_string(&path).unwrap();
            assert_eq!(on_disk, lines[..written].concat(), "step {step}");
            assert_eq!(
                journal.queued.iter().cloned().collect::<Vec<_>>(),
                lines[written..].to_vec(),
                "step {step}"
            );
        }
        journal.fail_appends(0, false);
        journal.repair().unwrap();
        assert!(journal.queued.is_empty());
        assert_eq!(load(&path).unwrap(), journal.entries);
    }

    /// The rewrite that adds the `version` header replaces the file; when the
    /// new one cannot be opened, the handle names the old one, and a line
    /// appended to it would be gone after a restart.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_failed_reopen_for_the_header_never_appends_to_the_replaced_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
        journal.set("a", &file("1")).unwrap();
        journal.fail_appends(1, false);
        journal.set("queued", &file("2")).unwrap_err();
        journal.fail_next_reopen();
        // A further name of `a`: a `link` line, which needs the header.
        let error = journal.set_ahead("b", &file("1")).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EMFILE), "{error}");
        assert!(!journal.holds("b"));
        assert!(journal.has_unwritten(), "the file is to be opened again");
        journal.set("c", &file("3")).unwrap();
        assert!(!journal.has_unwritten());
        assert_eq!(
            load(&path).unwrap().keys().collect::<Vec<_>>(),
            ["a", "c", "queued"]
        );
    }

    #[test]
    fn a_last_line_without_its_newline_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        // A short write of `del\td/z.o\n`: read as it stands, it would remove
        // `d` and everything below it.
        fs::write(&path, "set\td/a.o\tf\t1\nset\td/z.o\tf\t2\ndel\td").unwrap();
        assert_eq!(
            load(&path).unwrap().keys().collect::<Vec<_>>(),
            ["d/a.o", "d/z.o"]
        );
    }

    #[test]
    fn garbage_lines_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        fs::write(&path, "nonsense\nset\tonly\ttwo\nset\ta\tf\t1\n").unwrap();
        assert_eq!(load(&path).unwrap().len(), 1);
    }
}
