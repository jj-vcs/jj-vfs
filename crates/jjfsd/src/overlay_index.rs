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
//!   added `link`, version 3 `tracked`). `set <path> <kind> <data>` records an
//!   overlay entry (`kind` is `f`, `x` for an executable file, `d` or `l`;
//!   `data` is the name of the bytes file under `overlay/data`, or the target
//!   of a symlink; a file's line may end with its permission bits in octal),
//!   `link` records one in the same fields, for a further name (hard link) of a
//!   file another record already names the bytes file of, `rm <path>` removes
//!   the path alone, `mv <old> <new>` moves it and what is below it, and `del
//!   <path>` removes the path and everything below it. `tracked` records a file
//!   or symlink in the same fields, and says that jj tracks it there, whatever
//!   the rules say: its path came with a directory that a snapshot has
//!   reported, and the tree of the commit may not have it yet. Without that a
//!   start would take a change at an ignored path for an ignored file. It is
//!   about this record at this path: any other line that removes, moves or
//!   replaces the record ends it, so no other file at the path can have it.
//!   Files whose records name one bytes file are one inode. Fields escape `\`,
//!   tab, newline and carriage return, and lines end at a newline only. `rm`
//!   with the empty path changes nothing, and is what a rename writes to find
//!   out that the disk has room, before it removes anything. A line is written
//!   before the create that it records returns to the kernel, but is not
//!   fsynced, except when an application fsyncs an ignored file (that syncs the
//!   index and the `overlay/data` directory, so the file keeps its name and its
//!   record): a crash of jjfsd loses nothing, and a power loss can cost the
//!   tail, whose bytes files then lack a record and are moved to a `lost-`
//!   directory at the next start, never deleted. One case does lose bytes: a
//!   rename over an ignored file deletes the replaced bytes file right after
//!   its line, without a sync in between. If the disk keeps the deletion but
//!   not the line, the old record names a file that is gone and is dropped at
//!   the next start.
//! * [`load`] replays the lines in order. A line that does not parse is
//!   dropped, so is a last line without its newline (a short write). A `set`
//!   whose bytes file is missing is kept by [`load`], and dropped by the
//!   overlay at start (`load_overlay`): every overlay file has its bytes file
//!   from its create on, so such a line is one whose operation never completed.
//!   [`rewrite`] then stores the live entries alone, through a temporary file
//!   that is synced, and a rename, so the index never holds a half-written
//!   state.
//! * Paths are the mount paths of the entries at the time of the line; a
//!   restart has no renamed tree directories, so they equal tree paths. The
//!   exception is a record set aside in the middle of an exchange (see
//!   [`aside_path`]), which a start gives a mount path again, or keeps in
//!   `lost-` when no path it is ignored at is free ([`recover_set_aside`]).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use crate::classify::ASIDE_PREFIX;
use crate::classify::is_aside;

/// The format version of the index, written as its first line by [`rewrite`].
/// An index without the line is version 1 (the first lines had none); version
/// 2 added the `link` line, version 3 `tracked`. A line type
/// added later raises the version, and an older jjfsd refuses an index of a
/// newer one instead of dropping the lines it does not know.
const VERSION: u32 = 3;

/// The version of an index that marks no path as tracked, so that a jjfsd from
/// before version 3 can still read it.
const VERSION_WITHOUT_TRACKED: u32 = 2;

/// Which version the jjfsd that reads the lines of `text` must know.
fn version_for(text: &str) -> u32 {
    let has = |verb: &str| {
        text.split_inclusive('\n')
            .any(|line| line.starts_with(verb))
    };
    if has("tracked\t") {
        VERSION
    } else if has("link\t") {
        VERSION_WITHOUT_TRACKED
    } else {
        1
    }
}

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
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = reserve_path(index);
    if fs::metadata(&path).is_ok_and(|metadata| metadata.len() >= RESERVE_BYTES)
        || is_dangling_link(&path)
    {
        return;
    }
    // O_NONBLOCK: a FIFO there fails the open instead of blocking the start.
    let made = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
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
    escaped(field).into_owned()
}

/// The same, without a copy of a field that needs no escapes, as most do not.
fn escaped(field: &str) -> Cow<'_, str> {
    if !field.contains(['\\', '\t', '\n', '\r']) {
        return Cow::Borrowed(field);
    }
    let escaped = field
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    Cow::Owned(escaped)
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
    let (path, data) = (escaped(path), escaped(&entry.data));
    let mut line = String::with_capacity(verb.len() + path.len() + data.len() + 10);
    for part in [verb, "\t", &path, "\t", kind_code(&entry.kind), "\t", &data] {
        line.push_str(part);
    }
    if let Some(perm) = entry.perm {
        // Writing to a string cannot fail.
        let _ = write!(line, "\t{perm:o}");
    }
    line.push('\n');
    line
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

/// What a `rm` line does to the entries, and to those of them that are
/// `tracked`; returns what it removed.
fn apply_rm(
    entries: &mut BTreeMap<String, Persist>,
    tracked: &mut BTreeSet<String>,
    path: &str,
) -> Vec<Persist> {
    tracked.remove(path);
    entries.remove(path).into_iter().collect()
}

/// What a `del` line does to them; returns what it removed.
fn apply_del(
    entries: &mut BTreeMap<String, Persist>,
    tracked: &mut BTreeSet<String>,
    path: &str,
) -> Vec<Persist> {
    let is_below = |name: &str| {
        name.strip_prefix(path)
            .is_some_and(|it| it.starts_with('/'))
    };
    tracked.retain(|name| name != path && !is_below(name));
    let mut removed: Vec<Persist> = entries.remove(path).into_iter().collect();
    for name in below(entries, path) {
        removed.extend(entries.remove(&name));
    }
    removed
}

/// What a `mv` line does to them; returns what it replaced. Nothing that moves
/// is tracked at its new path.
fn apply_mv(
    entries: &mut BTreeMap<String, Persist>,
    tracked: &mut BTreeSet<String>,
    old: &str,
    new: &str,
) -> Vec<Persist> {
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
    apply_del(entries, tracked, old);
    // A rename over an existing path replaces it.
    let replaced = apply_del(entries, tracked, new);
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
    /// How long the file is without what a failed append left at its end.
    length: u64,
    path: std::path::PathBuf,
    entries: BTreeMap<String, Persist>,
    /// How many of `entries` name each bytes file.
    refs: HashMap<String, usize>,
    /// Lines not written yet, in order.
    queued: std::collections::VecDeque<String>,
    /// The file may not hold a prefix of the lines; see above.
    broken: bool,
    /// Those of `entries` that a `tracked` line records (see the module
    /// documentation).
    tracked: BTreeSet<String>,
    /// The version in the `version` line that the file starts with, 1 without
    /// one. Every line needs that of its kind before it (an older jjfsd drops a
    /// line it does not know).
    version: u32,
    /// How many lines the file got, and up to which of them a sync has made
    /// them durable. What an earlier jjfsd left counts as one line.
    written: u64,
    synced: u64,
    /// The last rewrite could not sync the directory: a crash of the machine
    /// can bring the index before it back, whatever is synced since.
    name_unsynced: bool,
    /// Which file `file` is; see [`next_file`]. The lines count on when a
    /// rewrite replaces it.
    which: u64,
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
    /// The file system sets no room aside (see [`Self::reserve`]).
    #[cfg(feature = "test-hooks")]
    sets_no_room_aside: bool,
    /// The last append failed by `fail_appends`.
    #[cfg(feature = "test-hooks")]
    injected: bool,
    /// The next open of a rewritten index fails.
    #[cfg(feature = "test-hooks")]
    fail_reopen: bool,
    /// Runs once that many more appends have reached the file (test hook).
    #[cfg(feature = "test-hooks")]
    after_appends: Option<(usize, Box<dyn FnOnce() + Send>)>,
    #[cfg(feature = "test-hooks")]
    before_sync: Option<Box<dyn FnOnce() -> io::Result<()> + Send>>,
}

/// A number for a file that becomes an index, which no other one has: a
/// compaction makes a new [`Journal`], and a sync of the file before must not
/// pass for one of the new file.
fn next_file() -> u64 {
    static FILES: AtomicU64 = AtomicU64::new(0);
    FILES.fetch_add(1, Ordering::Relaxed)
}

/// The index with lines that may not be on the disk yet.
pub struct Unsynced {
    file: fs::File,
    /// The last line that the file has, and which file it is; see
    /// [`Journal::sync_ended`].
    line: u64,
    which: u64,
    /// The directory of the index, if it has to be synced for the file to keep
    /// its name; see [`Journal::name_unsynced`].
    directory: Option<std::path::PathBuf>,
    #[cfg(feature = "test-hooks")]
    before: Option<Box<dyn FnOnce() -> io::Result<()> + Send>>,
}

impl Unsynced {
    /// Syncs the directory of the index if a rewrite could not. Not needed by
    /// who syncs it in any case.
    pub fn sync_name(&self) -> io::Result<()> {
        self.directory.as_deref().map_or(Ok(()), sync_directory)
    }

    /// Waits for the disk. The journal has to hear of the result, see
    /// [`Journal::sync_ended`].
    pub fn sync(&mut self) -> io::Result<()> {
        #[cfg(feature = "test-hooks")]
        if let Some(then) = self.before.take() {
            then()?;
        }
        self.file.sync_all()
    }
}

impl Journal {
    /// Appends to the index at `path`, which holds `entries`, none of them
    /// tracked.
    pub fn open(path: &Path, entries: BTreeMap<String, Persist>) -> io::Result<Self> {
        Self::open_with(path, entries, BTreeSet::new())
    }

    /// The same for an index in which those at the paths `tracked` are. A path
    /// without a record is not.
    pub fn open_with(
        path: &Path,
        entries: BTreeMap<String, Persist>,
        mut tracked: BTreeSet<String>,
    ) -> io::Result<Self> {
        use std::os::unix::fs::FileExt as _;

        tracked.retain(|path| entries.contains_key(path));
        let file = open_regular(
            path,
            fs::OpenOptions::new().create(true).read(true).append(true),
        )?;
        fill_reserve(path);
        // Only a header of version 2 or more lets `link` lines follow: a
        // `version\t1` header, which the jjfsd before hard links writes, is
        // read by it as an index that drops them. Read from the file opened
        // above, whose kind is checked; the header is far shorter than 64
        // bytes.
        let mut head = [0; 64];
        let version = file.read_at(&mut head, 0).ok().and_then(|read| {
            let first = head[..read]
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();
            String::from_utf8_lossy(first)
                .strip_prefix("version\t")
                .and_then(|version| version.trim().parse::<u32>().ok())
        });
        Ok(Self {
            length: file.metadata()?.len(),
            file,
            tracked,
            version: version.unwrap_or(1),
            path: path.to_owned(),
            refs: count_refs(&entries),
            entries,
            queued: std::collections::VecDeque::new(),
            broken: false,
            written: 1,
            synced: 0,
            name_unsynced: false,
            which: next_file(),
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
            sets_no_room_aside: false,
            #[cfg(feature = "test-hooks")]
            injected: false,
            #[cfg(feature = "test-hooks")]
            fail_reopen: false,
            #[cfg(feature = "test-hooks")]
            after_appends: None,
            #[cfg(feature = "test-hooks")]
            before_sync: None,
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

    /// Makes [`Self::reserve`] find a file system that sets no room aside.
    #[cfg(feature = "test-hooks")]
    pub fn set_no_room_aside(&mut self) {
        self.sets_no_room_aside = true;
    }

    /// Runs `then` as soon as `count` more appends have reached the file, so
    /// a test can stop the process between two appends of one operation.
    #[cfg(feature = "test-hooks")]
    pub fn after_appends(&mut self, count: usize, then: Box<dyn FnOnce() + Send>) {
        self.after_appends = Some((count, then));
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

    /// Whether a line may not be on the disk yet.
    pub fn has_unsynced(&self) -> bool {
        self.has_unwritten() || self.synced < self.written
    }

    /// Takes over whether the [`rewrite`] that this file comes from has synced
    /// the directory, too: a new journal does not know.
    pub fn set_name_synced(&mut self, synced: bool) {
        self.name_unsynced = !synced;
    }

    /// Notes how the [`Unsynced::sync`] of `unsynced` ended, before which the
    /// directory of the index was synced if it had to be. If it `failed`,
    /// the next use rewrites the index: the kernel reports a failed write-back
    /// once and takes the pages for clean, so another sync of this file would
    /// succeed without them.
    pub fn sync_ended(&mut self, unsynced: &Unsynced, failed: bool) {
        #[cfg(feature = "test-hooks")]
        {
            self.syncs_made += 1;
        }
        if unsynced.which != self.which {
            // That says nothing of the file that is the index now.
            return;
        }
        self.name_unsynced = false;
        if failed {
            self.broken = true;
        } else {
            self.synced = self.synced.max(unsynced.line);
        }
    }

    /// Writes the lines still queued. Once the result is synced, every line so
    /// far is there after a crash of the machine. The caller waits for that,
    /// and does not need the journal meanwhile: a rewrite that replaces the
    /// file syncs the new one itself.
    pub fn sync_later(&mut self) -> io::Result<Unsynced> {
        self.repair()?;
        Ok(Unsynced {
            file: self.file.try_clone()?,
            line: self.written,
            which: self.which,
            directory: match self.name_unsynced {
                true => self.path.parent().map(Path::to_owned),
                false => None,
            },
            #[cfg(feature = "test-hooks")]
            before: self.before_sync.take(),
        })
    }

    /// Runs `then` where the next [`Unsynced`] would wait for the disk. Its
    /// error is that of the sync.
    #[cfg(feature = "test-hooks")]
    pub fn before_sync(&mut self, then: Box<dyn FnOnce() -> io::Result<()> + Send>) {
        self.before_sync = Some(then);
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
            let mut written = self.write_line(&line);
            // A line that frees space may use the reserve.
            if let Err(error) = &written
                && error.raw_os_error() == Some(libc::ENOSPC)
                && (line.starts_with("rm\t") || line.starts_with("del\t"))
                && !self.failure_was_injected()
                && release_reserve(&self.path)
            {
                // Without what part of the line reached the file.
                if self.file.set_len(self.length).is_ok() {
                    written = self.write_line(&line);
                }
            }
            if let Err(error) = written {
                // Cut off what part of the line reached the file, so it holds
                // the lines before this one, and keep the line for later.
                let cut = self.file.set_len(self.length);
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
        self.file.write_all(line.as_bytes())?;
        self.length += line.len() as u64;
        self.written += 1;
        #[cfg(feature = "test-hooks")]
        if let Some((left, then)) = self.after_appends.take() {
            if left > 1 {
                self.after_appends = Some((left - 1, then));
            } else {
                then();
            }
        }
        Ok(())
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
        self.rewrite_as(VERSION_WITHOUT_TRACKED)
    }

    /// The same, with a header of `version` at least.
    fn rewrite_as(&mut self, version: u32) -> io::Result<()> {
        let written = write_index(&self.path, &self.entries, &self.tracked, version)?;
        self.set_name_synced(written.name_synced);
        self.which = next_file();
        // The handle names the replaced file now: nothing may be appended to
        // it, should the new one not open.
        self.broken = true;
        self.reopen()?;
        self.queued.clear();
        self.broken = false;
        self.version = written.version;
        // Its bytes are on the disk, but its name may not be.
        self.written += 1;
        Ok(())
    }

    /// Opens the index that [`rewrite`] put in place.
    fn reopen(&mut self) -> io::Result<()> {
        #[cfg(feature = "test-hooks")]
        if std::mem::take(&mut self.fail_reopen) {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        let file = open_regular(&self.path, fs::OpenOptions::new().append(true))?;
        self.length = file.metadata()?.len();
        self.file = file;
        Ok(())
    }

    /// Before a line is written that needs a `version` header (`line` holds
    /// it): puts that at the start of the index, by one rewrite of what the
    /// index holds. An older jjfsd reads such a line without it as a line it
    /// does not know, and drops it. Call it before the change the line records
    /// is made, so that the rewrite does not hold it.
    fn ensure_version_for(&mut self, line: &str) -> io::Result<()> {
        let version = version_for(line);
        if self.version >= version {
            return Ok(());
        }
        // Lines queued earlier are in memory too: the rewrite holds them.
        self.rewrite_as(version)
    }

    /// Whether a rewrite would make the index one that a jjfsd from before
    /// version 3 can read again.
    pub fn is_newer_than_needed(&self) -> bool {
        self.version > VERSION_WITHOUT_TRACKED && self.tracked.is_empty()
    }

    /// The paths of the records that jj tracks whatever the rules say.
    pub fn tracked(&self) -> &BTreeSet<String> {
        &self.tracked
    }

    /// The record at `path` stays, but nothing says any more that jj tracks it.
    pub fn untrack(&mut self, path: &str) -> io::Result<()> {
        if !self.tracked.remove(path) {
            return Ok(());
        }
        let Some(entry) = self.entries.get(path).cloned() else {
            return Ok(());
        };
        let line = record_line(self.verb_for(path, &entry), path, &entry);
        self.append(&line)
    }

    /// How a record of `entry` at `path` begins that is not tracked: a name of
    /// a file that some other record names already is written as a `link`.
    fn verb_for(&self, path: &str, entry: &Persist) -> &'static str {
        let linked = bytes_file(entry).is_some_and(|file| {
            let own = self
                .entries
                .get(path)
                .is_some_and(|old| bytes_file(old) == Some(file));
            self.bytes_file_refs(file) > usize::from(own)
        });
        if linked { "link" } else { "set" }
    }

    /// Whether a new record of `entry` at `path` is still of the file that is
    /// tracked there, with another mode, say.
    fn stays_tracked(&self, path: &str, entry: &Persist) -> bool {
        let old = self.entries.get(path);
        self.tracked.contains(path)
            && bytes_file(entry).is_some()
            && old.and_then(bytes_file) == bytes_file(entry)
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

    /// Whether the index holds no record.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Every record, by its path.
    pub fn entries(&self) -> &BTreeMap<String, Persist> {
        &self.entries
    }

    /// Whether the index holds a record at `path` or below it.
    pub fn holds_at_or_below(&self, path: &str) -> bool {
        self.holds(path) || self.holds_below(path)
    }

    /// Whether the index holds a record below `path`.
    pub fn holds_below(&self, path: &str) -> bool {
        !below(&self.entries, path).is_empty()
    }

    /// Writes `line` before the change it records is made (a write-ahead
    /// line): lines queued earlier first, in order. If any of them cannot be
    /// written the error comes back and neither this line nor `apply` is
    /// kept, so the caller refuses its operation and nothing needs undoing.
    /// Never uses the reserve (see [`fill_reserve`]): only removal lines may.
    fn append_ahead(&mut self, line: &str, apply: impl FnOnce(&mut Self)) -> io::Result<()> {
        self.repair()?;
        self.ensure_version_for(line)?;
        if let Err(error) = self.write_line(line) {
            // Cut off what part of the line reached the file.
            if self.file.set_len(self.length).is_err() {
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

    /// Has the file system set `bytes` aside for the next lines, so that a full
    /// disk does not refuse them. The file stays as long as it is, so whoever
    /// reads it sees no difference.
    ///
    /// Not every file system can. Then this only makes sure that there is room
    /// now, and fails if not: something else can still use it up before the
    /// lines come.
    pub fn reserve(&mut self, bytes: u64) -> io::Result<()> {
        self.repair()?;
        let end = self.file.metadata()?.len();
        if self.allocate(end, bytes)? {
            return Ok(());
        }
        let filled = self.fill(bytes);
        if let Err(error) = self.file.set_len(end) {
            self.broken = true;
            return Err(error);
        }
        filled
    }

    /// Whether the file system has set `bytes` aside from `end` on; `false` if
    /// it never does.
    #[cfg(target_os = "linux")]
    fn allocate(&self, end: u64, bytes: u64) -> io::Result<bool> {
        #[cfg(feature = "test-hooks")]
        if self.sets_no_room_aside {
            return Ok(false);
        }
        let keep_size = rustix::fs::FallocateFlags::KEEP_SIZE;
        match rustix::fs::fallocate(&self.file, keep_size, end, bytes) {
            Err(rustix::io::Errno::OPNOTSUPP | rustix::io::Errno::NOSYS) => Ok(false),
            reserved => Ok(reserved.map(|()| true)?),
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn allocate(&self, _end: u64, _bytes: u64) -> io::Result<bool> {
        Ok(false)
    }

    /// Writes at least `bytes` of lines that change nothing (see
    /// [`Self::check_room`]), so a kill leaves an index that reads the same.
    /// The sync is for file systems that find out only then that there is no
    /// room.
    fn fill(&mut self, bytes: u64) -> io::Result<()> {
        const NOTHING: &str = "rm\t\n";
        #[cfg(feature = "test-hooks")]
        if self.fail_appends.0 > 0 && self.pass_appends == 0 {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        let lines = usize::try_from(bytes).map_err(io::Error::other)? / NOTHING.len() + 1;
        self.file.write_all(NOTHING.repeat(lines).as_bytes())?;
        self.file.sync_data()
    }

    /// Records `entry` at `path` before the entry exists; see
    /// [`Self::append_ahead`]. It is tracked if it is of the file that was
    /// tracked there.
    pub fn set_ahead(&mut self, path: &str, entry: &Persist) -> io::Result<()> {
        self.set_ahead_as(path, entry, self.stays_tracked(path, entry))
    }

    /// The same, for a record that is `tracked`, or not, whatever was there.
    pub fn set_ahead_as(&mut self, path: &str, entry: &Persist, tracked: bool) -> io::Result<()> {
        let verb = match tracked {
            true => "tracked",
            false => self.verb_for(path, entry),
        };
        self.append_ahead(&record_line(verb, path, entry), |journal| {
            journal.insert(path, entry, tracked);
        })
    }

    /// Records the move of `old` (and what is below it) to `new` before the
    /// move is made; see [`Self::append_ahead`].
    pub fn mv_ahead(&mut self, old: &str, new: &str) -> io::Result<()> {
        self.changes_ahead(&[Change::Mv(old.to_owned(), new.to_owned())])
    }

    /// Records `changes` before they are made, as one append: a refusal
    /// leaves none of them. The append is not atomic across a crash: each line
    /// replays on its own, so a crash that cuts the append between two lines
    /// keeps the earlier changes without the later ones (and a line cut in
    /// the middle is dropped). An entry such a cut leaves set aside gets a
    /// path again at the next start ([`recover_set_aside`]). See
    /// [`Self::append_ahead`].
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
    /// Later changes write what is queued first, once there is room, and a stop
    /// tries once more. If the rollback is still queued when the process ends,
    /// because the disk is still full or it is killed, the next start shows the
    /// refused operation as done. No bytes are lost.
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
                Change::Set(path, entry) => record_line(self.verb_for(path, entry), path, entry),
                Change::Track(path, entry) => record_line("tracked", path, entry),
                Change::Mv(old, new) => format!("mv\t{}\t{}\n", escape(old), escape(new)),
            })
            .collect()
    }

    fn apply_change(&mut self, change: &Change) {
        match change {
            Change::Set(path, entry) => self.insert(path, entry, false),
            Change::Track(path, entry) => self.insert(path, entry, true),
            Change::Mv(old, new) => {
                let replaced = apply_mv(&mut self.entries, &mut self.tracked, old, new);
                self.unref(replaced);
            }
        }
    }

    /// The records that are set aside: between renames, those no start could
    /// put anywhere, which a rewrite of the index must keep.
    pub fn set_aside(&self) -> impl Iterator<Item = (&String, &Persist)> {
        self.entries.iter().filter(|(path, _)| is_aside(path))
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
        let tracked = self.stays_tracked(path, entry);
        self.insert(path, entry, tracked);
        let verb = if tracked { "tracked" } else { "set" };
        self.append(&record_line(verb, path, entry))
    }

    /// Records `entry` at `path`, as [`Self::set`] does, with a `link` line
    /// when another record names its bytes file already (a further name of
    /// one file; see the module documentation).
    pub fn record(&mut self, path: &str, entry: &Persist) -> io::Result<()> {
        let tracked = self.stays_tracked(path, entry);
        let verb = match tracked {
            true => "tracked",
            false => self.verb_for(path, entry),
        };
        let line = record_line(verb, path, entry);
        if self.ensure_version_for(&line).is_err() {
            // The next change rewrites the index from memory, which holds
            // this one and the header.
            self.broken = true;
        }
        self.insert(path, entry, tracked);
        self.append(&line)
    }

    fn insert(&mut self, path: &str, entry: &Persist, tracked: bool) {
        if tracked {
            self.tracked.insert(path.to_owned());
        } else {
            self.tracked.remove(path);
        }
        let old = self.entries.insert(path.to_owned(), entry.clone());
        self.unref(old.into_iter().collect());
        if let Some(file) = bytes_file(entry) {
            *self.refs.entry(file.to_owned()).or_insert(0) += 1;
        }
    }

    pub fn mv(&mut self, old: &str, new: &str) -> io::Result<()> {
        let replaced = apply_mv(&mut self.entries, &mut self.tracked, old, new);
        self.unref(replaced);
        self.append(&format!("mv\t{}\t{}\n", escape(old), escape(new)))
    }

    /// The records that [`Self::del`] would remove.
    pub fn records_below(&self, path: &str) -> Vec<(String, Persist)> {
        std::iter::once(path.to_owned())
            .chain(below(&self.entries, path))
            .filter_map(|path| self.entries.get(&path).cloned().map(|entry| (path, entry)))
            .collect()
    }

    /// Removes the path alone, not what is below it.
    pub fn rm(&mut self, path: &str) -> io::Result<()> {
        let removed = apply_rm(&mut self.entries, &mut self.tracked, path);
        self.unref(removed);
        self.append(&format!("rm\t{}\n", escape(path)))
    }

    pub fn del(&mut self, path: &str) -> io::Result<()> {
        let removed = apply_del(&mut self.entries, &mut self.tracked, path);
        self.unref(removed);
        self.append(&format!("del\t{}\n", escape(path)))
    }
}

/// A change of the index that is written with others as one append.
pub enum Change {
    Set(String, Persist),
    /// The same for a record that is tracked.
    Track(String, Persist),
    Mv(String, String),
}

/// A set-aside path of the index, or one below it, taken apart.
struct Aside<'a> {
    /// What the paths of one set-aside entry, and of what is below it, start
    /// with.
    top: &'a str,
    /// Where the entry was; empty when not known.
    from: &'a str,
    /// Where the entry that took its place came from; empty when not known.
    partner: &'a str,
}

/// The index path under which the entry of inode `inode`, at `from`, is set
/// aside while the entry at `partner` takes its place. It holds both paths,
/// with `\0`, which no name has, around them, so that a start can put the entry
/// back even after a rewrite dropped the lines that led here. `partner` is
/// `None` unless the entry is known to be ignored there, as a start may put it
/// there. To an older jjfsd it is a set-aside path like any other. An entry
/// that has given `from` away for good has it as its `partner`, too, and no
/// start gives it a path.
pub fn aside_path(inode: u64, from: &str, partner: Option<&str>) -> String {
    // A partner that is set aside itself (a rename's rollback) stands for the
    // place its own partner left.
    let partner = match partner {
        Some(path) if is_aside(path) => split_aside(path).partner,
        Some(path) => path,
        None => "",
    };
    format!("{ASIDE_PREFIX}{inode}\0{from}\0{partner}\0")
}

/// Takes apart a set-aside path. A path of the form an older jjfsd wrote
/// (`/aside-<inode>`) has neither of the two paths.
fn split_aside(path: &str) -> Aside<'_> {
    let mut fields = path.splitn(4, '\0');
    match (fields.next(), fields.next(), fields.next(), fields.next()) {
        (Some(_), Some(from), Some(partner), Some(below)) => Aside {
            top: &path[..path.len() - below.len()],
            from,
            partner,
        },
        _ => {
            // Up to the `/` after the prefix's own, if there is one.
            let top = path
                .match_indices('/')
                .nth(1)
                .map_or(path, |(end, _)| &path[..end]);
            Aside {
                top,
                from: "",
                partner: "",
            }
        }
    }
}

/// Whether a record can be put at `path`: none is there or below it, and no
/// file or symlink is above it.
fn is_free(entries: &BTreeMap<String, Persist>, path: &str) -> bool {
    !entries.contains_key(path)
        && below(entries, path).is_empty()
        && path.match_indices('/').all(|(end, _)| {
            entries
                .get(&path[..end])
                .is_none_or(|above| above.kind == PersistKind::Dir)
        })
}

/// What [`recover_set_aside`] did.
#[derive(Debug, Default)]
pub struct SetAside {
    /// Some entry was set aside.
    pub any: bool,
    /// The records that no mount path can take.
    pub homeless: Vec<Homeless>,
    /// The paths that those of `homeless` are recorded at that had their own
    /// path only, and none that they were exchanged with.
    pub without_partner: std::collections::BTreeSet<String>,
    /// The entries found homeless now: the set-aside path each was recorded
    /// at, and the one it has from here on (see [`append_marks`]).
    pub marks: Vec<(String, String)>,
}

/// A set-aside record that no mount path can take.
#[derive(Debug, PartialEq, Eq)]
pub struct Homeless {
    /// The path it is recorded at.
    pub key: String,
    /// The mount path it was at, or empty when nothing says.
    pub origin: String,
}

/// Gives set-aside entries their mount paths again, for a start: a rename that
/// jjfsd did not finish left them. An entry goes back where it was, when that
/// is free; else to where the entry that took its place came from, which
/// completes the exchange. The index names that second path only when the
/// entry is known to be ignored there too (see [`aside_path`]), so no entry
/// gets a path where the next snapshot would see it.
///
/// An entry that neither path can take gets none: its records stay set aside,
/// under a key that names no path, and are returned, for the caller to keep
/// outside the mount. Once the caller has stored that key, no later start
/// gives the entry a path either.
pub fn recover_set_aside(entries: &mut BTreeMap<String, Persist>) -> SetAside {
    // One that is set aside has moved, so it is not tracked.
    let mut tracked = BTreeSet::new();
    let tops: std::collections::BTreeSet<String> = entries
        .keys()
        .filter(|path| is_aside(path))
        .map(|path| split_aside(path).top.to_owned())
        .collect();
    let mut result = SetAside {
        any: !tops.is_empty(),
        homeless: Vec::new(),
        without_partner: std::collections::BTreeSet::new(),
        marks: Vec::new(),
    };
    for top in &tops {
        let aside = split_aside(top);
        let gave_way = aside.from == aside.partner;
        let known = [aside.from, aside.partner]
            .into_iter()
            .find(|path| !gave_way && !path.is_empty() && is_free(entries, path));
        if let Some(target) = known {
            tracing::warn!(
                "an unfinished rename, or a move to lost-* that failed, left an ignored entry \
                 without a path: it is at {target}"
            );
            apply_mv(entries, &mut tracked, top, target);
            continue;
        }
        let mut keys = below(entries, top);
        if entries.contains_key(top) {
            keys.insert(0, top.clone());
        }
        // Once homeless, never a path again: a later start would find one
        // free that holds newer content, or is no longer ignored. A record
        // that names no path says so, also after a rewrite of the index. It
        // takes a key no record has: the same entry's numbers and paths come
        // back in a later run.
        let marked = if aside.from.is_empty() && aside.partner.is_empty() {
            None
        } else {
            (0..)
                .map(|number| aside_path(number, "", None))
                .find(|key| is_free(entries, key))
        };
        if let Some(marked) = &marked {
            apply_mv(entries, &mut tracked, top, marked);
            result.marks.push((top.clone(), marked.clone()));
        }
        result.homeless.extend(keys.into_iter().map(|key| {
            let rest = &key[top.len()..];
            let origin = match aside.from {
                "" => String::new(),
                from => format!("{from}{rest}"),
            };
            let key = match &marked {
                Some(marked) => format!("{marked}{rest}"),
                None => key,
            };
            if aside.partner.is_empty() && !origin.is_empty() {
                result.without_partner.insert(key.clone());
            }
            Homeless { key, origin }
        }));
    }
    result
}

/// What replaying the index gave.
pub struct Loaded {
    pub entries: BTreeMap<String, Persist>,
    /// The paths of those that jj tracks whatever the rules say.
    pub tracked: BTreeSet<String>,
    /// How many lines were applied.
    pub lines: usize,
    /// Whether the file holds nothing but whole lines that were applied: no
    /// garbage, and no fragment of a line at its end. Only then may it be
    /// appended to as it is.
    pub intact: bool,
}

/// Replays the index at `path`; a missing index is an empty one, and anything
/// but a regular file there is `InvalidInput` (see [`load_checked`]).
pub fn load(path: &Path) -> io::Result<BTreeMap<String, Persist>> {
    Ok(load_checked(path)?.entries)
}

/// Cuts a fragment of a line off the end of the index at `path`: what follows
/// its last newline. Needs no room on the disk.
pub fn cut_torn_tail(path: &Path) -> io::Result<()> {
    use std::io::Read as _;

    let mut file = open_regular(path, fs::OpenOptions::new().read(true).write(true))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let whole = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1);
    if whole < bytes.len() {
        file.set_len(whole as u64)?;
    }
    Ok(())
}

/// Appends to the index at `path` a line for each mark that
/// [`recover_set_aside`] made, for a start that cannot rewrite the index, so
/// that no later start gives those entries a path either. Takes the reserve
/// (see [`fill_reserve`]) if the disk is full. The index must end with a whole
/// line. On error it holds what it held, perhaps followed by a fragment, which
/// no replay applies.
pub fn append_marks(path: &Path, marks: &[(String, String)]) -> io::Result<()> {
    if marks.is_empty() {
        return Ok(());
    }
    let lines: String = marks
        .iter()
        .map(|(from, to)| format!("mv\t{}\t{}\n", escape(from), escape(to)))
        .collect();
    let mut file = open_regular(path, fs::OpenOptions::new().append(true))?;
    let length = file.metadata()?.len();
    let append = |file: &mut fs::File| {
        #[cfg(feature = "test-hooks")]
        if let Some(reserve_helps) = FULL_FOR_MARKS.with(std::cell::Cell::get)
            && !(reserve_helps && !reserve_held(path))
        {
            file.write_all(&lines.as_bytes()[..lines.len() / 2])?;
            return Err(io::Error::from_raw_os_error(libc::ENOSPC));
        }
        file.write_all(lines.as_bytes())?;
        // A full disk can show only here.
        file.sync_data()
    };
    let mut written = append(&mut file);
    if let Err(error) = &written {
        let full = error.raw_os_error() == Some(libc::ENOSPC);
        // Without what part of the lines reached the file.
        file.set_len(length)?;
        if full && release_reserve(path) {
            written = append(&mut file);
            if written.is_err() {
                file.set_len(length)?;
            }
        }
    }
    written
}

#[cfg(test)]
pub(crate) type OpenHook = Box<dyn FnMut(&Path) -> bool>;

#[cfg(test)]
thread_local! {
    /// Runs in [`open_regular`] on this thread between its check and its
    /// open, with the path; taken once it returns true.
    pub(crate) static BETWEEN_CHECK_AND_OPEN: std::cell::RefCell<Option<OpenHook>> =
        const { std::cell::RefCell::new(None) };
}

/// Opens the regular file at `path` with `options`; a missing one is created
/// if they say so. Anything else fails with `InvalidInput`: checked before the
/// open, so that a socket fails as one and a device found by that check is not
/// opened, and again on the open file, which is opened with `O_NONBLOCK` in
/// case a FIFO took the file's place in between. A link to nothing fails too,
/// rather than counting as a missing file: an index would then read as empty
/// and the start set every file of the overlay aside, and a create would make
/// a file outside the state directory. For that reason the open follows a link
/// only if the check saw one, and a file that the check saw and the open did
/// not find is `InvalidInput` too. Nor does it create the file through a link:
/// a caller that would create it gets that `InvalidInput` if the file the link
/// led to went after the check. Every other error names `path` and keeps the
/// [`io::ErrorKind`] of the call that failed. Changes `options`: its custom
/// flags, and no create through a link.
pub(crate) fn open_regular(path: &Path, options: &mut fs::OpenOptions) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let not_regular = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} is not a regular file, the only kind jjfsd makes there",
                path.display()
            ),
        )
    };
    let with_path = |error| with_path(path, error);
    // Whether the check saw a file, and whether through a link.
    let (seen, link) = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => (true, true),
            // A link to nothing too.
            Ok(_) => return Err(not_regular()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(not_regular()),
            Err(error) => return Err(with_path(error)),
        },
        Ok(metadata) if metadata.is_file() => (true, false),
        Ok(_) => return Err(not_regular()),
        // The open fails the same way, or creates the file.
        Err(error) if error.kind() == io::ErrorKind::NotFound => (false, false),
        Err(error) => return Err(with_path(error)),
    };
    #[cfg(test)]
    BETWEEN_CHECK_AND_OPEN.with(|hook| {
        let mut hook = hook.borrow_mut();
        if hook.as_mut().is_some_and(|hook| hook(path)) {
            *hook = None;
        }
    });
    if link {
        options.create(false);
    }
    let flags = libc::O_NONBLOCK | if link { 0 } else { libc::O_NOFOLLOW };
    let file = options
        .custom_flags(flags)
        .open(path)
        .map_err(|error| match error.kind() {
            io::ErrorKind::NotFound if seen => io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} went while jjfsd opened it: {error}", path.display()),
            ),
            _ => with_path(error),
        })?;
    if !file.metadata().map_err(with_path)?.is_file() {
        return Err(not_regular());
    }
    Ok(file)
}

/// The bytes of the regular file at `path`; anything else fails as
/// [`open_regular`] says.
pub(crate) fn read_regular(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read as _;

    let mut bytes = Vec::new();
    open_regular(path, fs::OpenOptions::new().read(true))?
        .read_to_end(&mut bytes)
        .map_err(|error| with_path(path, error))?;
    Ok(bytes)
}

/// `error`, with `path` named in it and its kind kept.
fn with_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
}

/// Whether `path` is a link that leads nowhere: creating the file there would
/// make it outside the state directory.
pub(crate) fn is_dangling_link(path: &Path) -> bool {
    path.is_symlink() && matches!(path.try_exists(), Ok(false))
}

/// Creates the temporary file `path` anew, to write and then rename into
/// place. Whatever is at that name is removed first, so that a FIFO or a link
/// left there is replaced instead of opened, which would block the start or
/// write through the link.
pub(crate) fn create_temporary(path: &Path) -> io::Result<fs::File> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

/// Replays the index at `path` like [`load`], and tells how clean it was.
/// Anything but a regular file there (a FIFO, a directory, a link to nothing)
/// fails with `InvalidInput`, without waiting for a writer.
pub fn load_checked(path: &Path) -> io::Result<Loaded> {
    let text = match read_regular(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Loaded {
                entries: BTreeMap::new(),
                tracked: BTreeSet::new(),
                lines: 0,
                intact: true,
            });
        }
        Err(error) => return Err(error),
    };
    let mut intact = text.is_empty() || text.ends_with('\n');
    let mut lines = 0;
    let mut entries = BTreeMap::new();
    let mut tracked = BTreeSet::new();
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
            [verb @ ("set" | "link" | "tracked"), path, kind, data]
            | [verb @ ("set" | "link" | "tracked"), path, kind, data, _] => {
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
                let path = unescape(path);
                if *verb == "tracked" {
                    tracked.insert(path.clone());
                } else {
                    tracked.remove(&path);
                }
                entries.insert(
                    path,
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
                apply_rm(&mut entries, &mut tracked, &unescape(path));
            }
            ["del", path] => {
                apply_del(&mut entries, &mut tracked, &unescape(path));
            }
            ["mv", old, new] => {
                apply_mv(&mut entries, &mut tracked, &unescape(old), &unescape(new));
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
        tracked,
        lines,
        intact,
    })
}

/// The error of [`rewrite`]: the index was not replaced, and is still the
/// file it was. Everything that can fail comes before the rename, and a rename
/// is atomic; a failure to sync the directory after it is no error.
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

#[cfg(feature = "test-hooks")]
thread_local! {
    static FULL_FOR_MARKS: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Makes [`append_marks`] fail on this thread as on a full disk, writing half
/// of what it was to write: with `Some(true)` only while the reserve is held,
/// with `Some(false)` for good.
#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn fill_disk_for_marks(reserve_helps: Option<bool>) {
    FULL_FOR_MARKS.with(|cell| cell.set(reserve_helps));
}

#[cfg(feature = "test-hooks")]
type AtDirectorySync = Box<dyn FnMut() -> io::Result<()>>;

#[cfg(feature = "test-hooks")]
thread_local! {
    static AT_DIRECTORY_SYNC: std::cell::RefCell<Option<AtDirectorySync>> =
        const { std::cell::RefCell::new(None) };
}

/// Has `then` say how each [`sync_directory`] on this thread ends.
#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn at_directory_sync(then: Option<AtDirectorySync>) {
    AT_DIRECTORY_SYNC.with(|cell| *cell.borrow_mut() = then);
}

/// Syncs the directory of the index, so that the index has its name after a
/// crash of the machine.
pub(crate) fn sync_directory(directory: &Path) -> io::Result<()> {
    #[cfg(feature = "test-hooks")]
    AT_DIRECTORY_SYNC.with(|cell| cell.borrow_mut().as_mut().map_or(Ok(()), |then| then()))?;
    fs::File::open(directory)?.sync_all()
}

/// Replaces the index at `path` with exactly `entries`, through a temporary
/// file that is synced and a rename. On error a leftover temporary file is
/// removed. Returns whether the directory is synced, too. If not, a crash of
/// the machine can bring the old index back; see [`Journal::set_name_synced`].
pub fn rewrite(path: &Path, entries: &BTreeMap<String, Persist>) -> Result<bool, NotReplaced> {
    rewrite_with(path, entries, &BTreeSet::new())
}

/// The same for an index in which the entries at the paths `tracked` are that.
pub fn rewrite_with(
    path: &Path,
    entries: &BTreeMap<String, Persist>,
    tracked: &BTreeSet<String>,
) -> Result<bool, NotReplaced> {
    write_index(path, entries, tracked, VERSION_WITHOUT_TRACKED).map(|written| written.name_synced)
}

/// What [`write_index`] has put in place.
struct Written {
    /// The version in its header.
    version: u32,
    /// See [`rewrite`].
    name_synced: bool,
}

/// The same, with a header of `version` at least.
fn write_index(
    path: &Path,
    entries: &BTreeMap<String, Persist>,
    tracked: &BTreeSet<String>,
    version: u32,
) -> Result<Written, NotReplaced> {
    #[cfg(feature = "test-hooks")]
    if FULL_FOR_REWRITES.with(std::cell::Cell::get) {
        return Err(NotReplaced(io::Error::from_raw_os_error(libc::ENOSPC)));
    }
    let temporary = path.with_extension("tmp");
    let has_tracked = tracked.iter().any(|name| entries.contains_key(name));
    let version = if has_tracked { VERSION } else { version };
    let mut text = format!("version\t{version}\n");
    let mut seen = std::collections::HashSet::new();
    for (name, entry) in entries {
        // The first record of a bytes file is a `set`, the further names
        // `link` (see the module documentation).
        let verb = match bytes_file(entry) {
            Some(file) if !seen.insert(file) => "link",
            _ => "set",
        };
        let verb = if tracked.contains(name) {
            "tracked"
        } else {
            verb
        };
        text.push_str(&record_line(verb, name, entry));
    }
    let written = (|| {
        let mut file = create_temporary(&temporary)?;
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
    // the rename on a power loss. The next `fsync` of an ignored file syncs the
    // directory again (`Overlay::sync_overlay_files`), and so does the job that
    // deletes the bytes of removed files, before it does.
    if let Some(directory) = path.parent()
        && let Err(error) = sync_directory(directory)
    {
        tracing::warn!(
            "cannot sync {} after replacing the overlay index: {error}",
            directory.display()
        );
        return Ok(Written {
            version,
            name_synced: false,
        });
    }
    Ok(Written {
        version,
        name_synced: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A FIFO at the index, a directory, a socket, or a link to a FIFO, a
    /// socket, a device or nothing fails the load instead of blocking the
    /// start until something writes to it, or reading as an empty index.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_index_that_is_not_a_regular_file_fails_without_blocking() {
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            &fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .unwrap();
        let directory = dir.path().join("directory");
        fs::create_dir(&directory).unwrap();
        let socket = dir.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let fifo_link = dir.path().join("fifo-link");
        std::os::unix::fs::symlink(&fifo, &fifo_link).unwrap();
        let socket_link = dir.path().join("socket-link");
        std::os::unix::fs::symlink(&socket, &socket_link).unwrap();
        let device_link = dir.path().join("device-link");
        std::os::unix::fs::symlink("/dev/null", &device_link).unwrap();
        let dangling_link = dir.path().join("dangling-link");
        std::os::unix::fs::symlink(dir.path().join("missing"), &dangling_link).unwrap();
        for path in [
            fifo,
            directory,
            socket,
            fifo_link,
            socket_link,
            device_link,
            dangling_link,
        ] {
            let (sender, receiver) = std::sync::mpsc::channel();
            let loading = path.clone();
            std::thread::spawn(move || {
                let _ = sender.send(load_checked(&loading).map(drop));
            });
            // A load stuck opening the FIFO leaves its thread blocked; the
            // test process ends it when it exits.
            let loaded = receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("loading {} blocked", path.display()));
            let error = loaded.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
            assert!(
                error.to_string().contains(&*path.to_string_lossy()),
                "{error}"
            );
        }
        // A link to a regular index is followed, as before.
        let index = dir.path().join("index");
        fs::write(&index, "").unwrap();
        let index_link = dir.path().join("index-link");
        std::os::unix::fs::symlink(&index, &index_link).unwrap();
        assert!(load_checked(&index_link).unwrap().intact);
    }

    fn file(data: &str) -> Persist {
        Persist {
            kind: PersistKind::File { executable: false },
            data: data.to_owned(),
            perm: None,
        }
    }

    /// Whoever reads the index must not see what is set aside, and lines still
    /// go to its end.
    #[test]
    fn a_reserve_takes_room_and_leaves_the_index_as_it_is() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
        journal.set_ahead("a", &file("1")).unwrap();
        let before = fs::read(&path).unwrap();
        journal.reserve(1 << 20).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        // In units of 512 bytes. Some file systems can't, and have none.
        let blocks = fs::metadata(&path).unwrap().blocks();
        assert!(blocks <= 16 || blocks >= 2 << 10, "{blocks}");
        journal.set_ahead("b", &file("2")).unwrap();
        let entries = BTreeMap::from([("a".to_owned(), file("1")), ("b".to_owned(), file("2"))]);
        assert_eq!(load(&path).unwrap(), entries);
    }

    /// Not every file system sets room aside. Then the room has to be there
    /// now.
    #[test]
    fn a_reserve_that_cannot_be_set_aside_is_refused_on_a_full_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
        journal.set_ahead("a", &file("1")).unwrap();
        let before = fs::read(&path).unwrap();
        journal.set_no_room_aside();
        journal.reserve(100_000).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
        journal.fail_appends(1, false);
        let error = journal.reserve(100_000).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(fs::read(&path).unwrap(), before);
        journal.fail_appends(0, false);
        journal.set_ahead("b", &file("2")).unwrap();
        let entries = BTreeMap::from([("a".to_owned(), file("1")), ("b".to_owned(), file("2"))]);
        assert_eq!(load(&path).unwrap(), entries);
    }

    /// What a kill leaves if it comes before the end is cut off again.
    #[test]
    fn what_fills_the_index_changes_nothing_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
        journal.set_ahead("a", &file("1")).unwrap();
        let before = fs::metadata(&path).unwrap().len();
        journal.fill(1000).unwrap();
        let filled = fs::metadata(&path).unwrap().len();
        assert!(filled >= before + 1000, "{before} {filled}");
        drop(journal);
        let mut entries = BTreeMap::from([("a".to_owned(), file("1"))]);
        assert_eq!(load(&path).unwrap(), entries);
        let mut journal = Journal::open(&path, entries.clone()).unwrap();
        journal.set_ahead("b", &file("2")).unwrap();
        entries.insert("b".to_owned(), file("2"));
        assert_eq!(load(&path).unwrap(), entries);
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

    /// A rewrite can replace the file while a sync of it waits for the disk.
    #[test]
    fn a_sync_of_a_replaced_index_says_nothing_about_the_new_one() {
        for failed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let mut journal = Journal::open(&dir.path().join("index"), BTreeMap::new()).unwrap();
            for name in ["a", "b", "c"] {
                journal.set(name, &file(name)).unwrap();
            }
            let mut old = journal.sync_later().unwrap();
            journal.mark_broken();
            journal.repair().unwrap();
            // Its lines are on the disk, but maybe not its name.
            assert!(journal.has_unsynced());
            old.sync().unwrap();
            journal.sync_ended(&old, failed);
            assert!(journal.has_unsynced(), "failed: {failed}");
            assert!(!journal.has_unwritten(), "failed: {failed}");
            let mut new = journal.sync_later().unwrap();
            new.sync().unwrap();
            journal.sync_ended(&new, false);
            assert!(!journal.has_unsynced(), "failed: {failed}");
        }
    }

    /// The entries after a start on `index`, and what no path could take.
    fn recovery(index: &str) -> (Vec<(String, String)>, SetAside) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        fs::write(&path, index).unwrap();
        let mut entries = load(&path).unwrap();
        let set_aside = recover_set_aside(&mut entries);
        let entries = entries
            .into_iter()
            .map(|(path, entry)| (path, entry.data))
            .collect();
        (entries, set_aside)
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(path, data)| ((*path).to_owned(), (*data).to_owned()))
            .collect()
    }

    /// An older jjfsd wrote `/aside-<inode>` alone, which does not say where
    /// the entry was: it gets no path, however the lines around it look.
    #[test]
    fn an_older_index_set_aside_in_an_exchange_gets_no_guessed_path() {
        let start = "set\ta\tl\tone\nset\tb\tl\ttwo\n";
        let aside = format!("{start}mv\ta\t/aside-6\n");
        let moved = format!("{aside}mv\tb\ta\n");
        for (index, left) in [(aside, ("b", "two")), (moved, ("a", "two"))] {
            let (entries, set_aside) = recovery(&index);
            assert_eq!(entries, pairs(&[("/aside-6", "one"), left]));
            assert_eq!(
                set_aside.homeless,
                [Homeless {
                    key: "/aside-6".to_owned(),
                    origin: String::new(),
                }]
            );
        }
    }

    /// The same inode set aside twice: the second time says nothing of the
    /// first.
    #[test]
    fn a_second_older_exchange_of_one_inode_keeps_every_record() {
        let index = [
            "set\ta\tl\tone\nset\tb\tl\ttwo\nset\tc\tl\tthree\n",
            "mv\ta\t/aside-6\nmv\tb\ta\nmv\t/aside-6\tb\n",
        ]
        .concat();
        // `one` is at b now. a is removed, then b and c are exchanged.
        let second = format!("{index}del\ta\nmv\tb\t/aside-6\n");
        assert_eq!(
            recovery(&second).0,
            pairs(&[("/aside-6", "one"), ("c", "three")])
        );
        let moved = format!("{second}mv\tc\tb\n");
        assert_eq!(
            recovery(&moved).0,
            pairs(&[("/aside-6", "one"), ("b", "three")])
        );
    }

    /// Records no start can place keep apart, also when the numbers in their
    /// set-aside paths agree.
    #[test]
    fn records_no_start_can_place_never_share_a_key() {
        let index = [
            "set\ta\tl\tA\nset\tb\tl\tB\nset\tc\tl\tC\nset\td\tl\tD\n".to_owned(),
            format!("set\t{}\tl\tone\n", escape(&aside_path(6, "a", Some("b")))),
            format!("set\t{}\tl\ttwo\n", escape(&aside_path(6, "c", Some("d")))),
        ]
        .concat();
        let (entries, set_aside) = recovery(&index);
        assert_eq!(set_aside.homeless.len(), 2);
        let kept: Vec<&str> = entries
            .iter()
            .filter(|(path, _)| is_aside(path))
            .map(|(_, data)| data.as_str())
            .collect();
        assert_eq!(kept.len(), 2, "{entries:?}");
    }

    /// With the lines that set an entry aside gone (a rewrite), the path
    /// itself says where it can go, and nothing is written over: with no
    /// such path, the record is left for the caller.
    #[test]
    fn a_set_aside_record_never_replaces_another() {
        let aside = aside_path(6, "a", Some("b"));
        let index = [
            &format!("set\t{}\tl\tone\n", escape(&aside)),
            "set\ta\tl\ttwo\n",
            "set\tb\tl\tthree\n",
            "set\t/aside-9\tl\tfour\n",
        ]
        .concat();
        let (entries, set_aside) = recovery(&index);
        // Its key names no path from here on.
        let marked = aside_path(0, "", None);
        assert_eq!(
            entries,
            pairs(&[
                (&marked, "one"),
                ("/aside-9", "four"),
                ("a", "two"),
                ("b", "three")
            ])
        );
        let homeless = |key: &str, origin: &str| Homeless {
            key: key.to_owned(),
            origin: origin.to_owned(),
        };
        assert_eq!(
            set_aside.homeless,
            [homeless(&marked, "a"), homeless("/aside-9", "")]
        );
    }

    /// Both paths are free if what took them was removed since. The entry goes
    /// back where it was: the other path is only for a rename that is finished
    /// by it.
    #[test]
    fn a_set_aside_record_goes_back_where_it_was_if_both_paths_are_free() {
        let aside = aside_path(6, "a", Some("b"));
        let (entries, set_aside) = recovery(&format!("set\t{}\tl\tone\n", escape(&aside)));
        assert_eq!(entries, pairs(&[("a", "one")]));
        assert_eq!(set_aside.homeless, []);
    }

    /// No entry is put below a file.
    #[test]
    fn a_set_aside_record_never_goes_below_a_file() {
        let aside = escape(&aside_path(6, "d/a", None));
        let index = format!("set\t{aside}\tl\tone\nset\td\tl\ttwo\n");
        let (_, set_aside) = recovery(&index);
        assert_eq!(set_aside.homeless.len(), 1);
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

    /// An index from before version 3 marks nothing, and stays one that an
    /// older jjfsd can read until something is to be marked.
    #[test]
    fn the_first_mark_raises_the_version_and_the_last_one_lowers_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        for before in ["", "version\t1\n", "version\t2\n"] {
            let text = format!("{before}set\ta\tf\t1\n");
            fs::write(&path, &text).unwrap();
            let loaded = load_checked(&path).unwrap();
            assert!(loaded.intact && loaded.tracked.is_empty(), "{text:?}");
            let mut journal = Journal::open_with(&path, loaded.entries, loaded.tracked).unwrap();
            journal.set("b\tb", &file("2")).unwrap();
            assert!(fs::read_to_string(&path).unwrap().starts_with(&text));

            journal.set_ahead_as("b\tb", &file("2"), true).unwrap();
            let marked = fs::read_to_string(&path).unwrap();
            assert!(marked.starts_with("version\t3\n"), "{marked:?}");
            let loaded = load_checked(&path).unwrap();
            assert!(loaded.intact);
            assert_eq!(loaded.entries, journal.entries);
            let expected = BTreeSet::from(["b\tb".to_owned()]);
            assert_eq!(loaded.tracked, expected);
            // A rewrite keeps it.
            rewrite_with(&path, &loaded.entries, &loaded.tracked).unwrap();
            let rewritten = load_checked(&path).unwrap();
            assert_eq!(rewritten.tracked, expected);
            assert_eq!(rewritten.entries, journal.entries);

            let mut journal =
                Journal::open_with(&path, rewritten.entries, rewritten.tracked).unwrap();
            assert!(!journal.is_newer_than_needed());
            // Only a record can be tracked.
            let lone = BTreeSet::from(["none".to_owned()]);
            let without = Journal::open_with(&path, journal.entries.clone(), lone).unwrap();
            assert!(without.tracked().is_empty());
            journal.untrack("b\tb").unwrap();
            assert!(journal.is_newer_than_needed());
            assert!(load_checked(&path).unwrap().tracked.is_empty());
            journal.mark_broken();
            journal.repair().unwrap();
            let last = fs::read_to_string(&path).unwrap();
            assert!(last.starts_with("version\t2\n"), "{last:?}");
            assert!(!last.contains("tracked"), "{last:?}");
        }
    }

    /// Without the header, an older jjfsd would drop the mark and hide the
    /// change.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn a_mark_that_cannot_be_written_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
        journal.set("a", &file("1")).unwrap();
        fill_disk_for_rewrites(true);
        let error = journal.set_ahead_as("a", &file("1"), true).unwrap_err();
        fill_disk_for_rewrites(false);
        assert_eq!(error.raw_os_error(), Some(libc::ENOSPC), "{error}");
        assert!(journal.tracked().is_empty());
        assert!(!fs::read_to_string(&path).unwrap().contains("tracked"));
        journal.set_ahead_as("a", &file("1"), true).unwrap();
        assert_eq!(load_checked(&path).unwrap().tracked.len(), 1);
    }

    /// Whatever takes the record from its path, or gives the path to another
    /// file, ends the mark, in memory as in a replay. Only a line about the
    /// same file, for its mode, keeps it.
    #[test]
    fn a_mark_ends_with_its_record() {
        type Step = fn(&mut Journal) -> io::Result<()>;
        let with_mode = || Persist {
            perm: Some(0o600),
            ..file("1")
        };
        let mode: [Step; 3] = [
            |journal| journal.set_ahead("d/a", &file("1")),
            |journal| journal.set("d/a", &file("1")),
            |journal| journal.record("d/a", &file("1")),
        ];
        let moved = |from: &str, to: &str| Change::Mv(from.to_owned(), to.to_owned());
        let over = [moved("s", "d/a")];
        let other: [Step; 14] = [
            |journal| journal.rm("d/a"),
            |journal| journal.del("d/a"),
            |journal| journal.del("d"),
            |journal| journal.mv("s", "d/a"),
            |journal| journal.mv("d/a", "x"),
            |journal| journal.mv("d", "x"),
            |journal| journal.mv("t", "d"),
            |journal| {
                journal
                    .mv("d/a", "d/b")
                    .and_then(|()| journal.mv("d/b", "d/a"))
            },
            |journal| journal.mv("d", "e").and_then(|()| journal.mv("e", "d")),
            |journal| journal.set_ahead("d/a", &file("2")),
            |journal| journal.set("d/a", &file("2")),
            |journal| journal.record("d/a", &file("2")),
            |journal| journal.set_ahead_as("d/a", &file("1"), false),
            |journal| journal.untrack("d/a"),
        ];
        let start = || {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("index");
            let mut journal = Journal::open(&path, BTreeMap::new()).unwrap();
            for (name, data) in [("s", "2"), ("t/a", "3"), ("d/ab", "4")] {
                journal.set(name, &file(data)).unwrap();
            }
            journal.set_ahead_as("d/a", &with_mode(), true).unwrap();
            assert_eq!(journal.tracked().len(), 1);
            (dir, path, journal)
        };
        let check = |path: &Path, journal: &Journal, stays: bool, what: String| {
            let loaded = load_checked(path).unwrap();
            assert!(loaded.intact, "{what}");
            assert_eq!(loaded.entries, journal.entries, "{what}");
            assert_eq!(&loaded.tracked, journal.tracked(), "{what}");
            assert_eq!(loaded.tracked.contains("d/a"), stays, "{what}");
        };
        for (number, step) in mode.into_iter().enumerate() {
            let (_dir, path, mut journal) = start();
            step(&mut journal).unwrap();
            check(&path, &journal, true, format!("mode {number}"));
        }
        for (number, step) in other.into_iter().enumerate() {
            let (_dir, path, mut journal) = start();
            step(&mut journal).unwrap();
            check(&path, &journal, false, format!("other {number}"));
        }
        for queued in [false, true] {
            let (_dir, path, mut journal) = start();
            match queued {
                true => journal.changes_queued(&over).unwrap(),
                false => journal.changes_ahead(&over).unwrap(),
            }
            check(&path, &journal, false, format!("queued {queued}"));
        }
    }
}
