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

//! The permission bits of clean (tracked, unchanged) files, kept across
//! restarts. jj records only the executable bit, so without this store a
//! restart showed every tracked file as 644 or 755 again: a `chmod 600` key
//! became readable by everyone.
//!
//! * One record per path: content id, executable bit and mode, only for a mode
//!   other than 644/755. A record applies only to a file at that path with that
//!   content id and executable bit; any other record is inert. The mode keeps
//!   set-id and sticky bits, as the overlay index does for ignored files, and
//!   has an execute bit exactly when the record's executable bit is set.
//! * Writers: a chmod of a clean file (refused if its write fails), and a
//!   checkout, before its apply pass, for the files it retires with a kept mode
//!   and the directories it moves unread. A snapshot writes nothing.
//! * The file is a log: a header, then one line per change, the last line of a
//!   path wins. A chmod appends one line and syncs the file's data before it
//!   answers, so its cost does not grow with the number of records. Appends go
//!   into zeros written ahead at the end of the file (`ROOM`), so their sync
//!   writes no file system metadata. A failed append is cut off again.
//! * Whole rewrites (`modes.tmp`, `sync_all`, rename over `modes`, sync of the
//!   directory) write the records alone: a checkout, a chmod once the log holds
//!   more than twice as many lines as records (plus [`SLACK`]), and a start
//!   that found damage or an older header.
//! * A checkout never fails for the store: a failed write keeps its changes in
//!   memory and sets `behind`, and the next write (a whole rewrite) clears it.
//!   While `behind`, every chmod writes, even to the mode on record.
//! * Start: a missing or empty file is empty. A log is read up to the zeros
//!   after its last line. A line that does not parse is skipped (each line
//!   stands alone, so the records after it still count; a skipped removal
//!   leaves the older record of its path). A last line without a newline (an
//!   append cut off by a crash, never acknowledged) ends it, and so does a
//!   wrong first line, which keeps no record. After any of these, jjfsd logs a
//!   warning, keeps the file under a second name, `lost-modes-<seconds>` in the
//!   state directory (a hard link), and rewrites `modes`. A file that jjfsd
//!   cannot read (no permission, a directory) fails the start, naming the file.
//! * Locking: one mutex, held across a write. It is a leaf lock, taken under
//!   the inode store lock and never the other way round, so a write delays
//!   every other request of the mount. Nothing here waits on another process,
//!   and there is no await: a cancel cannot leave it half-written.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::io::Write as _;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::SystemTime;

use core_vfs_reimpl::error::VfsError;

use crate::cas::FileId;
use crate::clean_times::escape;
use crate::clean_times::hex;
use crate::clean_times::unhex;

/// Name of the store under the state directory.
pub const FILE_NAME: &str = "modes";

/// Name of the new version of the store while a write makes it.
pub const TEMPORARY_NAME: &str = "modes.tmp";

/// First line of the file.
const HEADER: &str = "jjfsd-modes 3";

/// First line of files of an earlier build of this store: the same lines, one
/// per path. Read, then rewritten with [`HEADER`].
const OLD_HEADER: &str = "jjfsd-modes 2";

/// Start of the second name a damaged store is kept under, in the state
/// directory; a `lost-*`, which no jjfsd reads.
pub const KEPT_PREFIX: &str = "lost-modes-";

/// Lines a log may hold beyond twice its records before a chmod rewrites it.
pub const SLACK: usize = 1024;

/// Zeros written ahead at the end of the log when an append needs room. An
/// append into them changes no file size, so its sync writes no file system
/// metadata: on ext4 that took a quarter of the time of a sync that grows
/// the file.
const ROOM: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    id: Vec<u8>,
    executable: bool,
    perm: u16,
}

/// The mode a checkout keeps for the file it retires as `file_id` at `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMode {
    pub path: String,
    pub file_id: FileId,
    pub executable: bool,
    pub perm: u16,
}

/// Failures made on purpose, for tests: each counter fails that many of the
/// next attempts of its step.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ModeFaults {
    /// Writing the temporary file or the appended line (half of it is
    /// written first).
    pub writes: usize,
    /// `sync_all` of the temporary file, or `sync_data` after an append.
    pub syncs: usize,
    pub renames: usize,
    /// Sync of the directory, after the rename.
    pub dir_syncs: usize,
    pub errno: i32,
}

/// What the writes of the store did, for tests.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriteStats {
    pub appends: usize,
    pub rewrites: usize,
    /// Bytes written to `modes` and `modes.tmp`.
    pub bytes: u64,
    /// `sync_data` calls after an append that succeeded.
    pub syncs: usize,
}

/// The open log, ready for appends.
struct Log {
    file: fs::File,
    /// End of the last line: the next append goes here, and a failed one is
    /// cut back to it.
    len: u64,
    /// Length of the file: zeros after `len` are room for appends.
    size: u64,
    /// Lines after the header.
    lines: usize,
}

struct Inner {
    records: BTreeMap<String, Record>,
    /// Memory holds changes the file may not, or the file must not be
    /// appended to: the next write must be a whole rewrite.
    behind: bool,
    log: Option<Log>,
    faults: ModeFaults,
    stats: WriteStats,
}

/// The persisted modes of clean files. See the module documentation.
pub struct ModeStore {
    path: PathBuf,
    inner: Mutex<Inner>,
}

/// The mode a file shows without a record.
pub fn default_mode(executable: bool) -> u16 {
    if executable { 0o755 } else { 0o644 }
}

/// The error a refused chmod gives the kernel: a full disk or quota, or a
/// read-only state directory keep their errno (the user can act on them);
/// anything else is `EIO`.
pub fn vfs_error(error: &io::Error) -> VfsError {
    tracing::warn!("cannot write the file modes ({FILE_NAME} in the state directory): {error}");
    let errno = match error.raw_os_error() {
        Some(errno @ (libc::ENOSPC | libc::EDQUOT | libc::EROFS)) => errno,
        _ => libc::EIO,
    };
    VfsError::from(io::Error::from_raw_os_error(errno))
}

/// Like `clean_times`' unescape, but refuses an unknown or unfinished escape.
fn unescape_strict(field: &str) -> Option<String> {
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        out.push(match chars.next()? {
            't' => '\t',
            'n' => '\n',
            'r' => '\r',
            '\\' => '\\',
            _ => return None,
        });
    }
    Some(out)
}

/// One line of the log: a path with its record, or a path alone, whose record
/// is removed.
fn parse(line: &str) -> Option<(String, Option<Record>)> {
    let mut fields = line.split('\t');
    let path =
        unescape_strict(fields.next()?).filter(|path| !path.is_empty() && !path.contains('\0'))?;
    let Some(id) = fields.next() else {
        return Some((path, None));
    };
    // `unhex` alone would take a sign (`+1`).
    if !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let id = unhex(id)?;
    let executable = match fields.next()? {
        "f" => false,
        "x" => true,
        _ => return None,
    };
    let mode = fields.next()?;
    if mode.is_empty() || mode.len() > 4 || !mode.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    let perm = u16::from_str_radix(mode, 8).ok()?;
    // jjfsd writes only records whose mode agrees with their executable bit.
    if fields.next().is_some() || (perm & 0o111 != 0) != executable {
        return None;
    }
    Some((
        path,
        Some(Record {
            id,
            executable,
            perm,
        }),
    ))
}

/// The line that gives `path` its state in `records`.
fn line(path: &str, record: Option<&Record>) -> String {
    match record {
        Some(record) => format!(
            "{}\t{}\t{}\t{:o}\n",
            escape(path),
            hex(&record.id),
            if record.executable { 'x' } else { 'f' },
            record.perm
        ),
        None => format!("{}\n", escape(path)),
    }
}

/// What a start read.
struct Loaded {
    records: BTreeMap<String, Record>,
    /// End of the last line read.
    len: u64,
    /// Lines after the header.
    lines: usize,
    /// The file must be rewritten before an append: it is empty, has the old
    /// header, or is damaged.
    rewrite: bool,
    /// What was dropped, if the file is damaged.
    damage: Option<String>,
}

/// The records in `path`, as described in the module documentation. Fails
/// only if the file cannot be read.
fn load(path: &Path) -> io::Result<Loaded> {
    let bytes = match crate::overlay_index::read_regular(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Loaded {
                records: BTreeMap::new(),
                len: 0,
                lines: 0,
                rewrite: false,
                damage: None,
            });
        }
        Err(error) => {
            // A file of the wrong kind is refused with its path already said.
            let what = if error.kind() == io::ErrorKind::InvalidInput {
                error.to_string()
            } else {
                format!("{}: {error}", path.display())
            };
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "{what}. jjfsd does not start without the modes of tracked files; to start \
                     anyway, move the file aside: every tracked file then shows 644 or 755"
                ),
            ));
        }
    };
    let mut loaded = Loaded {
        records: BTreeMap::new(),
        len: 0,
        lines: 0,
        rewrite: true,
        damage: None,
    };
    if bytes.is_empty() {
        return Ok(loaded);
    }
    let mut rest = &bytes[..];
    let mut number = 1;
    let mut header = true;
    // The first line skipped, and how many.
    let mut skipped = None;
    let mut skipped_lines = 0;
    let damage = loop {
        // Zeros written ahead for appends. No line starts with a zero, so the
        // whole rest is looked at only once.
        if rest.is_empty() || (!header && rest[0] == 0 && rest.iter().all(|&byte| byte == 0)) {
            break None;
        }
        let Some(end) = rest.iter().position(|&byte| byte == b'\n') else {
            break Some(format!("line {number} has no newline"));
        };
        let text = std::str::from_utf8(&rest[..end]).ok();
        if header {
            match text {
                Some(HEADER) => loaded.rewrite = false,
                Some(OLD_HEADER) => {}
                _ => break Some(format!("the first line is not `{HEADER}`")),
            }
            header = false;
        } else {
            // Each line stands alone: one that does not parse is skipped, and
            // the acknowledged chmods after it still count.
            match text.and_then(parse) {
                Some((name, Some(record))) => {
                    loaded.records.insert(name, record);
                }
                Some((name, None)) => {
                    loaded.records.remove(&name);
                }
                None => {
                    skipped.get_or_insert(number);
                    skipped_lines += 1;
                }
            }
            loaded.lines += 1;
        }
        rest = &rest[end + 1..];
        number += 1;
    };
    loaded.len = (bytes.len() - rest.len()) as u64;
    let mut found = Vec::new();
    if let Some(first) = skipped {
        found.push(format!(
            "skipped {skipped_lines} lines that do not parse, the first is line {first}"
        ));
    }
    if let Some(what) = damage {
        // Zeros written ahead for appends are no data.
        let dropped = rest
            .iter()
            .rposition(|&byte| byte != 0)
            .map_or(0, |at| at + 1);
        found.push(format!("{what}: dropped {dropped} bytes from there on"));
    }
    if !found.is_empty() {
        loaded.rewrite = true;
        loaded.damage = Some(format!(
            "{}; kept {} records",
            found.join("; "),
            loaded.records.len()
        ));
    }
    Ok(loaded)
}

/// Keeps a damaged store under a second name, `lost-modes-<seconds>`, which
/// no jjfsd reads. A hard link takes no space, so a full disk cannot leave a
/// partial copy that takes the room of the rewrite; the rewrite then
/// replaces only `modes`, and its sync of the directory makes the link
/// durable too. Returns the second name.
fn keep_aside(path: &Path) -> io::Result<PathBuf> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let seconds = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let mut target = dir.join(format!("{KEPT_PREFIX}{seconds}"));
    let mut suffix = 1;
    while target.exists() {
        target = dir.join(format!("{KEPT_PREFIX}{seconds}-{suffix}"));
        suffix += 1;
    }
    fs::hard_link(path, &target)?;
    Ok(target)
}

fn fault(count: &mut usize, errno: i32) -> io::Result<()> {
    if *count > 0 {
        *count -= 1;
        return Err(io::Error::from_raw_os_error(errno));
    }
    Ok(())
}

/// Replaces `path` with `records` through `modes.tmp` and a rename, then
/// syncs the directory. Until the rename `path` keeps its old content. An
/// error keeps its `errno` (a full disk is told apart from other failures).
/// Returns the log, open for appends, if it could be opened.
fn rewrite(
    path: &Path,
    records: &BTreeMap<String, Record>,
    faults: &mut ModeFaults,
    stats: &mut WriteStats,
) -> io::Result<Option<Log>> {
    let temporary = path.with_file_name(TEMPORARY_NAME);
    let mut text = format!("{HEADER}\n");
    for (name, record) in records {
        text.push_str(&line(name, Some(record)));
    }
    stats.rewrites += 1;
    stats.bytes += text.len() as u64;
    let renamed = (|| {
        let mut file = crate::overlay_index::create_temporary(&temporary)?;
        if faults.writes > 0 {
            file.write_all(&text.as_bytes()[..text.len() / 2])?;
        }
        fault(&mut faults.writes, faults.errno)?;
        file.write_all(text.as_bytes())?;
        fault(&mut faults.syncs, faults.errno)?;
        file.sync_all()?;
        fault(&mut faults.renames, faults.errno)?;
        fs::rename(&temporary, path)
    })();
    if let Err(error) = renamed {
        // Do not keep holding the space of a partial copy.
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    // Make the rename itself durable. A file system that cannot sync a
    // directory (`EINVAL`) has nothing to sync.
    let dir = path.parent().unwrap_or(Path::new("."));
    let synced =
        fault(&mut faults.dir_syncs, faults.errno).and_then(|()| fs::File::open(dir)?.sync_all());
    match synced {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {}
        synced => synced?,
    }
    // Without a log to append to, the next chmod rewrites again.
    Ok(open_log(path, text.len() as u64, records.len()))
}

fn open_log(path: &Path, len: u64, lines: usize) -> Option<Log> {
    let opened = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| Ok((file.metadata()?.len(), file)));
    match opened {
        Ok((size, file)) => Some(Log {
            file,
            len,
            size,
            lines,
        }),
        Err(error) => {
            tracing::warn!("cannot open {} for appending: {error}", path.display());
            None
        }
    }
}

/// Appends `text` after the last line, into zeros written ahead (see
/// [`ROOM`]), and syncs it. On an error, cuts the file back to the end of the
/// last line; the caller must rewrite before the next append, since the cut
/// may have failed too.
fn append(
    log: &mut Log,
    text: &str,
    faults: &mut ModeFaults,
    stats: &mut WriteStats,
) -> io::Result<()> {
    stats.appends += 1;
    stats.bytes += text.len() as u64;
    let end = log.len + text.len() as u64;
    let appended = (|| {
        if end > log.size {
            let room = vec![0; ROOM.max(text.len())];
            log.file.write_all_at(&room, log.len)?;
            log.file.sync_data()?;
            log.size = log.len + room.len() as u64;
            stats.bytes += room.len() as u64;
        }
        if faults.writes > 0 {
            log.file
                .write_all_at(&text.as_bytes()[..text.len() / 2], log.len)?;
        }
        fault(&mut faults.writes, faults.errno)?;
        log.file.write_all_at(text.as_bytes(), log.len)?;
        fault(&mut faults.syncs, faults.errno)?;
        log.file.sync_data()?;
        stats.syncs += 1;
        Ok(())
    })();
    match appended {
        Ok(()) => {
            log.len = end;
            log.lines += 1;
            Ok(())
        }
        Err(error) => {
            // A start would drop a cut-off line, but not a whole line that
            // the chmod refused.
            if let Err(cut) = log
                .file
                .set_len(log.len)
                .and_then(|()| log.file.sync_data())
            {
                tracing::warn!("cannot cut back a failed append to the file modes: {cut}");
            }
            Err(error)
        }
    }
}

/// Sets the record of `path` to `perm` for this content: a default mode
/// removes the path's record if it is for this content (another content's
/// record stays). Returns whether the map changed.
fn put(
    records: &mut BTreeMap<String, Record>,
    path: &str,
    file_id: &FileId,
    executable: bool,
    perm: u16,
) -> bool {
    let record = Record {
        id: file_id.as_bytes().to_vec(),
        executable,
        perm,
    };
    if perm == default_mode(executable) {
        let same_content = records
            .get(path)
            .is_some_and(|old| old.id == record.id && old.executable == executable);
        return same_content && records.remove(path).is_some();
    }
    records.insert(path.to_owned(), record.clone()) != Some(record)
}

impl Inner {
    /// Writes the whole map; clears `behind` on success.
    fn rewrite(&mut self, path: &Path) -> io::Result<()> {
        self.log = None;
        match rewrite(path, &self.records, &mut self.faults, &mut self.stats) {
            Ok(log) => {
                self.log = log;
                self.behind = false;
                Ok(())
            }
            Err(error) => {
                self.behind = true;
                Err(error)
            }
        }
    }
}

impl ModeStore {
    /// The store under `state_dir`. Fails only if `modes` exists and cannot
    /// be read (see the module documentation).
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let path = state_dir.join(FILE_NAME);
        let loaded = load(&path)?;
        let mut inner = Inner {
            records: loaded.records,
            behind: false,
            log: None,
            faults: ModeFaults::default(),
            stats: WriteStats::default(),
        };
        if let Some(damage) = &loaded.damage {
            let copy = match keep_aside(&path) {
                Ok(copy) => format!("a copy is at {}", copy.display()),
                Err(error) => format!("no copy could be kept ({error})"),
            };
            tracing::warn!(
                "{} is damaged, {damage}; {copy}. Files whose modes were dropped show 644 or 755",
                path.display()
            );
        }
        if loaded.rewrite {
            if let Err(error) = inner.rewrite(&path) {
                tracing::warn!(
                    "cannot rewrite {}; the next chmod tries again: {error}",
                    path.display()
                );
            }
        } else if path.exists() {
            inner.log = open_log(&path, loaded.len, loaded.lines);
        }
        Ok(Self {
            path,
            inner: Mutex::new(inner),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Memory changes only after a write's outcome is known, so a panic
        // elsewhere leaves it consistent.
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The mode recorded for `path` with this content, if any.
    pub fn get(&self, path: &str, file_id: &FileId, executable: bool) -> Option<u16> {
        self.lock()
            .records
            .get(path)
            .filter(|record| record.id == file_id.as_bytes() && record.executable == executable)
            .map(|record| record.perm)
    }

    /// Records the mode a chmod set on a clean file, durably before it
    /// returns. On an error nothing changed in memory and the chmod must be
    /// refused; the file holds its old records, unless only the directory
    /// sync of a rewrite failed (the new version may then come back after a
    /// restart).
    pub fn set(&self, path: &str, file_id: &FileId, executable: bool, perm: u16) -> io::Result<()> {
        let inner = &mut *self.lock();
        let old = inner.records.get(path).cloned();
        let changed = put(&mut inner.records, path, file_id, executable, perm);
        if !changed && !inner.behind {
            return Ok(());
        }
        // A log with more superseded lines than records is rewritten instead,
        // which keeps the bytes written per chmod constant on average.
        let limit = 2 * inner.records.len() + SLACK;
        let log = match inner.log.take() {
            Some(log) if !inner.behind && log.lines <= limit => Some(log),
            _ => None,
        };
        let written = match log {
            Some(mut log) => {
                let text = line(path, inner.records.get(path));
                let appended = append(&mut log, &text, &mut inner.faults, &mut inner.stats);
                if appended.is_ok() {
                    inner.log = Some(log);
                }
                appended
            }
            None => inner.rewrite(&self.path),
        };
        if written.is_err() {
            match old {
                Some(old) => inner.records.insert(path.to_owned(), old),
                None => inner.records.remove(path),
            };
            // The file may now differ from memory (a failed cut or directory
            // sync): the next chmod rewrites in any case.
            inner.behind = true;
        }
        written
    }

    /// Writes what a checkout keeps, before it changes anything: `files`
    /// (each file's mode, the default included) and `moves`, directories
    /// moved before anyone listed them, as `(from, to)`: the records below
    /// `to` become those below `from`, read before this write. Never fails: a
    /// failed write leaves the changes in memory for the next write.
    pub fn checkout(&self, files: &[FileMode], moves: &[(String, String)]) {
        let inner = &mut *self.lock();
        let mut moved = Vec::new();
        for (from, to) in moves {
            let prefix = format!("{from}/");
            for (name, record) in inner.records.range(prefix.clone()..) {
                let Some(rel) = name.strip_prefix(&prefix) else {
                    break;
                };
                moved.push((format!("{to}/{rel}"), record.clone()));
            }
        }
        let mut changed = false;
        for (_, to) in moves {
            let prefix = format!("{to}/");
            let below: Vec<String> = inner
                .records
                .range(prefix.clone()..)
                .take_while(|(name, _)| name.starts_with(&prefix))
                .map(|(name, _)| name.clone())
                .collect();
            for name in below {
                changed |= inner.records.remove(&name).is_some();
            }
        }
        for (name, record) in moved {
            changed |= inner.records.insert(name, record.clone()).as_ref() != Some(&record);
        }
        for file in files {
            changed |= put(
                &mut inner.records,
                &file.path,
                &file.file_id,
                file.executable,
                file.perm,
            );
        }
        if !changed && !inner.behind {
            return;
        }
        if let Err(error) = inner.rewrite(&self.path) {
            tracing::warn!(
                "cannot write the file modes of a checkout; they are kept in memory until the \
                 next write: {error}"
            );
        }
    }

    /// Makes the next writes fail, for tests.
    #[doc(hidden)]
    pub fn inject_faults(&self, faults: ModeFaults) {
        self.lock().faults = faults;
    }

    /// What the writes so far did, for tests.
    #[doc(hidden)]
    pub fn write_stats(&self) -> WriteStats {
        self.lock().stats
    }

    /// Number of records held.
    pub fn len(&self) -> usize {
        self.lock().records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(byte: u8) -> FileId {
        FileId::new(vec![byte; 4])
    }

    fn file(path: &str, byte: u8, perm: u16) -> FileMode {
        FileMode {
            path: path.to_owned(),
            file_id: id(byte),
            executable: false,
            perm,
        }
    }

    fn store() -> (tempfile::TempDir, ModeStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ModeStore::open(dir.path()).unwrap();
        (dir, store)
    }

    fn bytes(dir: &tempfile::TempDir) -> Vec<u8> {
        fs::read(dir.path().join(FILE_NAME)).unwrap_or_default()
    }

    /// The `lost-modes-*` copies in `dir`, with their bytes.
    fn copies(dir: &tempfile::TempDir) -> Vec<Vec<u8>> {
        fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("lost-modes-")
            })
            .map(|path| fs::read(path).unwrap())
            .collect()
    }

    #[test]
    fn records_come_back_after_a_reopen_with_odd_paths() {
        let (dir, store) = store();
        let odd = "a\tb\nc\\d\re";
        store.set(odd, &id(1), false, 0o600).unwrap();
        store.set("x/run", &id(2), true, 0o700).unwrap();
        let store = ModeStore::open(dir.path()).unwrap();
        assert_eq!(store.get(odd, &id(1), false), Some(0o600));
        assert_eq!(store.get("x/run", &id(2), true), Some(0o700));
        // The key is content and executable bit.
        assert_eq!(store.get(odd, &id(2), false), None);
        assert_eq!(store.get(odd, &id(1), true), None);
        assert_eq!(store.len(), 2);
    }

    #[test]
    fn a_default_mode_removes_only_the_record_of_its_own_content() {
        let (dir, store) = store();
        store.set("p", &id(1), false, 0o600).unwrap();
        store.set("p", &id(2), false, 0o644).unwrap();
        assert_eq!(store.get("p", &id(1), false), Some(0o600));
        store.set("p", &id(1), false, 0o644).unwrap();
        assert!(store.is_empty());
        assert!(ModeStore::open(dir.path()).unwrap().is_empty());
        assert!(copies(&dir).is_empty());
    }

    #[test]
    fn a_missing_file_is_empty() {
        let (dir, store) = store();
        assert!(store.is_empty());
        assert!(!dir.path().join(FILE_NAME).exists());
    }

    /// A chmod appends a line: its bytes do not grow with the records, and a
    /// log of superseded lines is rewritten only now and then.
    #[test]
    fn a_chmod_writes_about_one_line_however_many_records_there_are() {
        let (dir, store) = store();
        let count: u64 = 1500;
        for n in 0..count {
            store.set(&format!("d/f{n}"), &id(1), false, 0o600).unwrap();
        }
        let before = store.write_stats();
        store.set("d/last", &id(1), false, 0o600).unwrap();
        let one = store.write_stats();
        assert_eq!(one.rewrites, before.rewrites, "{one:?}");
        // The line is synced before the chmod answers.
        assert_eq!(one.appends - before.appends, 1, "{one:?}");
        assert_eq!(one.syncs - before.syncs, 1, "{one:?}");
        assert!(one.bytes - before.bytes < 64, "{before:?} {one:?}");
        // Lines, and the zeros written ahead for them.
        assert!(before.bytes < 64 * count + ROOM as u64, "{before:?}");

        // Back and forth on one path: the log is rewritten once it holds more
        // than twice the records plus `SLACK`, so the bytes stay linear.
        let flips = 3 * SLACK;
        for n in 0..flips {
            let perm = if n % 2 == 0 { 0o640 } else { 0o600 };
            store.set("d/f0", &id(1), false, perm).unwrap();
        }
        let after = store.write_stats();
        // Exactly one rewrite: the log grows past the limit once.
        assert_eq!(after.rewrites - one.rewrites, 1, "{after:?}");
        let records = count + 1;
        assert!(
            after.bytes - one.bytes < 64 * (flips as u64 + records) + 2 * ROOM as u64,
            "{one:?} {after:?}"
        );
        let store = ModeStore::open(dir.path()).unwrap();
        assert_eq!(store.len(), count as usize + 1);
        assert_eq!(store.get("d/f0", &id(1), false), Some(0o600));
        assert!(copies(&dir).is_empty());
    }

    #[test]
    fn a_failed_append_changes_nothing_and_the_next_write_succeeds() {
        for faults in [
            ModeFaults {
                writes: 1,
                errno: libc::ENOSPC,
                ..Default::default()
            },
            ModeFaults {
                syncs: 1,
                errno: libc::EIO,
                ..Default::default()
            },
        ] {
            let (dir, store) = store();
            store.set("a", &id(1), false, 0o600).unwrap();
            let before = bytes(&dir);
            store.inject_faults(faults);
            let error = store.set("a", &id(1), false, 0o640).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(faults.errno), "{faults:?}");
            // Cut back: not even a partial line is left.
            assert_eq!(bytes(&dir), before, "{faults:?}");
            assert_eq!(store.get("a", &id(1), false), Some(0o600), "{faults:?}");
            // The next write goes through, even to the mode in memory.
            store.set("a", &id(1), false, 0o600).unwrap();
            store.set("a", &id(1), false, 0o640).unwrap();
            let store = ModeStore::open(dir.path()).unwrap();
            assert_eq!(store.get("a", &id(1), false), Some(0o640), "{faults:?}");
            assert!(copies(&dir).is_empty(), "{faults:?}");
        }
    }

    #[test]
    fn a_failed_rewrite_at_each_step_changes_nothing_and_the_next_write_succeeds() {
        for faults in [
            ModeFaults {
                writes: 1,
                errno: libc::ENOSPC,
                ..Default::default()
            },
            ModeFaults {
                syncs: 1,
                errno: libc::EIO,
                ..Default::default()
            },
            ModeFaults {
                renames: 1,
                errno: libc::EIO,
                ..Default::default()
            },
        ] {
            let (dir, store) = store();
            store.set("a", &id(1), false, 0o600).unwrap();
            let before = bytes(&dir);
            // A failed append: the next write is a rewrite.
            store.inject_faults(ModeFaults {
                writes: 1,
                errno: libc::ENOSPC,
                ..Default::default()
            });
            store.set("a", &id(1), false, 0o640).unwrap_err();
            store.inject_faults(faults);
            let error = store.set("a", &id(1), false, 0o640).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(faults.errno), "{faults:?}");
            assert_eq!(bytes(&dir), before, "{faults:?}");
            assert_eq!(store.get("a", &id(1), false), Some(0o600), "{faults:?}");
            assert!(!dir.path().join("modes.tmp").exists(), "{faults:?}");
            store.set("a", &id(1), false, 0o640).unwrap();
            let store = ModeStore::open(dir.path()).unwrap();
            assert_eq!(store.get("a", &id(1), false), Some(0o640), "{faults:?}");
        }
    }

    #[test]
    fn a_temporary_file_that_cannot_be_created_refuses_the_change() {
        let (dir, store) = store();
        fs::create_dir(dir.path().join("modes.tmp")).unwrap();
        store.set("a", &id(1), false, 0o640).unwrap_err();
        assert!(bytes(&dir).is_empty());
        assert_eq!(store.get("a", &id(1), false), None);
        fs::remove_dir(dir.path().join("modes.tmp")).unwrap();
        store.set("a", &id(1), false, 0o640).unwrap();
        assert_eq!(
            ModeStore::open(dir.path()).unwrap().get("a", &id(1), false),
            Some(0o640)
        );
    }

    #[test]
    fn a_failed_directory_sync_is_refused_and_the_next_write_repairs() {
        let (dir, store) = store();
        store.inject_faults(ModeFaults {
            dir_syncs: 1,
            errno: libc::EIO,
            ..Default::default()
        });
        store.set("a", &id(1), false, 0o600).unwrap_err();
        assert_eq!(store.get("a", &id(1), false), None);
        // The new file is in place (limitation): a restart now shows 600.
        assert_eq!(
            ModeStore::open(dir.path()).unwrap().get("a", &id(1), false),
            Some(0o600)
        );
        // A chmod to the mode in memory writes, since the file may differ.
        store.set("a", &id(1), false, 0o644).unwrap();
        assert_eq!(
            ModeStore::open(dir.path()).unwrap().get("a", &id(1), false),
            None
        );
    }

    #[test]
    fn a_checkout_write_that_fails_stays_in_memory_until_the_next_write() {
        let (dir, store) = store();
        store.inject_faults(ModeFaults {
            writes: 1,
            errno: libc::ENOSPC,
            ..Default::default()
        });
        store.checkout(&[file("k", 1, 0o600)], &[]);
        assert_eq!(store.get("k", &id(1), false), Some(0o600));
        assert!(bytes(&dir).is_empty());
        // A chmod to an unchanged record still writes while behind.
        store.set("other", &id(2), false, 0o644).unwrap();
        assert_eq!(
            ModeStore::open(dir.path()).unwrap().get("k", &id(1), false),
            Some(0o600)
        );
    }

    #[test]
    fn a_move_replaces_the_records_below_the_target_with_those_read_before_the_write() {
        let (_dir, store) = store();
        store.checkout(
            &[
                file("a/k", 1, 0o600),
                file("b/k", 2, 0o640),
                file("b/old", 3, 0o600),
                file("ab/k", 4, 0o600),
            ],
            &[],
        );
        // An exchange of `a` and `b`.
        store.checkout(
            &[],
            &[
                ("a".to_owned(), "b".to_owned()),
                ("b".to_owned(), "a".to_owned()),
            ],
        );
        assert_eq!(store.get("b/k", &id(1), false), Some(0o600));
        assert_eq!(store.get("a/k", &id(2), false), Some(0o640));
        assert_eq!(store.get("a/old", &id(3), false), Some(0o600));
        assert_eq!(store.get("b/old", &id(3), false), None);
        // A sibling with a common prefix is not below `a`.
        assert_eq!(store.get("ab/k", &id(4), false), Some(0o600));
    }

    #[test]
    fn an_empty_file_starts_with_no_records() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE_NAME), "").unwrap();
        let store = ModeStore::open(dir.path()).unwrap();
        assert!(store.is_empty());
        assert_eq!(bytes(&dir), format!("{HEADER}\n").into_bytes());
        store.set("a", &id(1), false, 0o600).unwrap();
        assert_eq!(
            ModeStore::open(dir.path()).unwrap().get("a", &id(1), false),
            Some(0o600)
        );
    }

    /// A line that does not parse is skipped; a crash during an append leaves
    /// a last line without a newline, which ends the log. Either way the file
    /// is kept under a second name and rewritten.
    #[test]
    fn a_damaged_file_keeps_every_record_that_parses() {
        let good = format!("{HEADER}\nk\t01010101\tf\t600\nj\t02020202\tf\t640\nk\n");
        let after = "q\t05050505\tf\t600\n";
        for damage in [
            &b"m\t03\tf\t600\textra\n"[..],
            b"m\t0g\tf\t600\n",
            b"m\t+1\tf\t600\n",
            b"m\t03\tz\t600\n",
            b"m\t03\tf\t800\n",
            b"m\t03\tf\t10000\n",
            b"m\t03\tf\t6777\n",
            b"m\t03\tx\t600\n",
            b"m\\q\t03\tf\t600\n",
            b"m\t03\n",
            b"\n",
            b"\x00\x00\n",
            b"m\xff\t03\tf\t600\n",
            // Cut off: no newline, so it ends the log.
            b"m\t03\tf\t60",
            b"m\x00\x00\x00",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(FILE_NAME);
            let cut = !damage.ends_with(b"\n");
            let mut text = good.clone().into_bytes();
            text.extend_from_slice(damage);
            if !cut {
                // A line after a bad one still counts.
                text.extend_from_slice(after.as_bytes());
            }
            fs::write(&path, &text).unwrap();
            let store = ModeStore::open(dir.path()).unwrap();
            assert_eq!(store.len(), if cut { 1 } else { 2 }, "{damage:?}");
            assert_eq!(store.get("k", &id(1), false), None, "{damage:?}");
            assert_eq!(store.get("j", &id(2), false), Some(0o640), "{damage:?}");
            let q = if cut { None } else { Some(0o600) };
            assert_eq!(store.get("q", &id(5), false), q, "{damage:?}");
            assert_eq!(copies(&dir), vec![text.clone()], "{damage:?}");
            // Rewritten: the next start finds no damage.
            let mut clean = format!("{HEADER}\nj\t02020202\tf\t640\n");
            if !cut {
                clean.push_str(after);
            }
            assert_eq!(bytes(&dir), clean.into_bytes(), "{damage:?}");
            drop(ModeStore::open(dir.path()).unwrap());
            assert_eq!(copies(&dir).len(), 1, "{damage:?}");
        }
    }

    /// The case from the review: one bad byte in an early line must not
    /// show a later key at 644.
    #[test]
    fn a_bad_line_in_the_middle_keeps_the_records_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("{HEADER}\na\t01010101\tf\t600\nb\t02\tq\t600\nkey\t03030303\tf\t600\n");
        fs::write(dir.path().join(FILE_NAME), &text).unwrap();
        let store = ModeStore::open(dir.path()).unwrap();
        assert_eq!(store.get("a", &id(1), false), Some(0o600));
        assert_eq!(store.get("key", &id(3), false), Some(0o600));
        assert_eq!(store.len(), 2);
    }

    /// The damaged file is kept under a second name, not copied: a copy can
    /// fail half-way on a full disk and take the room the rewrite needs.
    #[test]
    fn a_damaged_file_is_kept_by_a_hard_link() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::write(&path, format!("{HEADER}\nk\t01\tf\t600\nj\t02\tf\t6")).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        let store = ModeStore::open(dir.path()).unwrap();
        assert_eq!(store.len(), 1);
        let kept: Vec<u64> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("lost-modes-")
            })
            .map(|entry| entry.metadata().unwrap().ino())
            .collect();
        assert_eq!(kept, vec![inode]);
        // The rewrite replaced `modes`, not the kept file.
        assert_ne!(fs::metadata(&path).unwrap().ino(), inode);
    }

    /// Appends go into zeros written ahead; a start reads them as room, and
    /// a line cut off in them as an append that never answered.
    #[test]
    fn zeros_after_the_last_line_are_room_and_a_line_cut_off_in_them_is_dropped() {
        let (dir, store) = store();
        store.set("a", &id(1), false, 0o600).unwrap();
        store.set("b", &id(2), false, 0o640).unwrap();
        let text = bytes(&dir);
        assert!(text.len() >= ROOM, "{}", text.len());
        let end = text.iter().rposition(|&byte| byte == b'\n').unwrap() + 1;
        assert!(text[end..].iter().all(|&byte| byte == 0));
        drop(store);
        let store = ModeStore::open(dir.path()).unwrap();
        assert_eq!(store.len(), 2);
        assert!(copies(&dir).is_empty());
        // The next append goes after the last line, not after the zeros.
        store.set("c", &id(3), false, 0o600).unwrap();
        drop(store);
        let store = ModeStore::open(dir.path()).unwrap();
        assert_eq!(store.get("c", &id(3), false), Some(0o600));
        assert_eq!(bytes(&dir).len(), text.len());
        drop(store);

        // A crash in the middle of an append: part of a line, then zeros.
        let mut torn = bytes(&dir);
        let end = torn.iter().rposition(|&byte| byte == b'\n').unwrap() + 1;
        torn[end..end + 5].copy_from_slice(b"d\t04\t");
        fs::write(dir.path().join(FILE_NAME), &torn).unwrap();
        let store = ModeStore::open(dir.path()).unwrap();
        assert_eq!(store.len(), 3);
        assert_eq!(store.get("b", &id(2), false), Some(0o640));
        assert_eq!(copies(&dir), vec![torn]);
    }

    #[test]
    fn a_file_that_does_not_parse_at_all_starts_with_no_records() {
        for text in [
            &b"version 1\nk\t01\tf\t600\n"[..],
            b"jjfsd-modes 3",
            b"\xff\xfe garbage\n",
            b"\x00\x00\x00\x00\x00\x00\x00\x00",
        ] {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join(FILE_NAME), text).unwrap();
            let store = ModeStore::open(dir.path()).unwrap();
            assert!(store.is_empty(), "{text:?}");
            assert_eq!(copies(&dir), vec![text.to_vec()], "{text:?}");
            assert_eq!(bytes(&dir), format!("{HEADER}\n").into_bytes());
        }
    }

    #[test]
    fn a_file_of_the_earlier_format_is_read_and_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE_NAME), "jjfsd-modes 2\nk\t01\tf\t600\n").unwrap();
        let store = ModeStore::open(dir.path()).unwrap();
        assert_eq!(store.get("k", &FileId::new(vec![1]), false), Some(0o600));
        assert_eq!(
            bytes(&dir),
            format!("{HEADER}\nk\t01\tf\t600\n").into_bytes()
        );
        assert!(copies(&dir).is_empty());
    }

    #[test]
    fn a_modes_file_that_cannot_be_read_fails_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        fs::create_dir(&path).unwrap();
        let error = ModeStore::open(dir.path())
            .err()
            .expect("a directory fails the start");
        assert!(error.to_string().contains(&path.display().to_string()));
        assert!(error.to_string().contains("move the file aside"));
        fs::remove_dir(&path).unwrap();

        fs::write(&path, format!("{HEADER}\nk\t01\tf\t600\n")).unwrap();
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        // Root reads a file of mode 000: nothing to check then.
        if fs::read(&path).is_err() {
            let error = ModeStore::open(dir.path())
                .err()
                .expect("mode 000 fails the start");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().contains(&path.display().to_string()));
        }
    }

    #[test]
    fn a_chmod_to_the_mode_on_record_writes_nothing_once_a_write_succeeded() {
        let (_dir, store) = store();
        store.set("a", &id(1), false, 0o600).unwrap();
        let fail_next_write = ModeFaults {
            writes: 1,
            errno: libc::ENOSPC,
            ..Default::default()
        };
        store.inject_faults(fail_next_write);
        // No write: the armed fault is not reached.
        store.set("a", &id(1), false, 0o600).unwrap();
        store.set("a", &id(1), false, 0o640).unwrap_err();
        // The write that follows a failure clears `behind`: a chmod to the
        // mode on record writes nothing again.
        store.set("a", &id(1), false, 0o640).unwrap();
        store.inject_faults(fail_next_write);
        store.set("a", &id(1), false, 0o640).unwrap();
    }

    #[test]
    fn a_checkout_with_nothing_to_record_writes_what_a_failed_one_kept() {
        let (dir, store) = store();
        store.inject_faults(ModeFaults {
            writes: 1,
            errno: libc::ENOSPC,
            ..Default::default()
        });
        store.checkout(&[file("k", 1, 0o600)], &[]);
        assert!(bytes(&dir).is_empty());
        store.checkout(&[], &[]);
        assert_eq!(
            ModeStore::open(dir.path()).unwrap().get("k", &id(1), false),
            Some(0o600)
        );
    }
}
