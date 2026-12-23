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
//! * Every write rewrites the whole file: `modes.tmp`, `sync_all`, rename over
//!   `modes`, sync of the directory. The file on disk is always a whole old or
//!   whole new version; nothing is appended, cut or repaired.
//! * A checkout never fails for the store: a failed write keeps its changes in
//!   memory and sets `behind`, and the next write (which writes the whole map)
//!   clears it. While `behind`, every chmod writes, even to the mode on record.
//! * Start: a missing file is empty; anything that does not parse in full fails
//!   the start, naming the file (a start that forgot modes would show a key
//!   644).
//! * Locking: one mutex, held across the rewrite. It is a leaf lock, taken
//!   under the inode store lock and never the other way round, so a rewrite
//!   delays every other request of the mount. Nothing here waits on another
//!   process, and there is no await: a cancel cannot leave it half-written.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;

use core_vfs_reimpl::error::VfsError;

use crate::cas::FileId;
use crate::clean_times::escape;
use crate::clean_times::hex;
use crate::clean_times::unhex;

/// Name of the store under the state directory.
pub const FILE_NAME: &str = "modes";

/// Name of the new version of the store while a write makes it.
pub const TEMPORARY_NAME: &str = "modes.tmp";

/// First line of the file. Files from unmerged builds (`version 1`) fail the
/// start like any file jjfsd cannot read.
const HEADER: &str = "jjfsd-modes 2";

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
    /// Writing the temporary file (half of it is written first).
    pub writes: usize,
    /// `sync_all` of the temporary file.
    pub syncs: usize,
    pub renames: usize,
    /// Sync of the directory, after the rename.
    pub dir_syncs: usize,
    pub errno: i32,
}

struct Inner {
    records: BTreeMap<String, Record>,
    /// Memory holds changes the file may not: the next write must happen.
    behind: bool,
    faults: ModeFaults,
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

fn with_path(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{}: {error}", path.display()))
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

fn parse(line: &str) -> Option<(String, Record)> {
    let mut fields = line.split('\t');
    let path = unescape_strict(fields.next()?).filter(|path| !path.is_empty())?;
    let id = fields.next()?;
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
        Record {
            id,
            executable,
            perm,
        },
    ))
}

fn line(path: &str, record: &Record) -> String {
    format!(
        "{}\t{}\t{}\t{:o}\n",
        escape(path),
        hex(&record.id),
        if record.executable { 'x' } else { 'f' },
        record.perm
    )
}

/// The records in `path`: empty if it is missing, an error naming the file
/// and how to start anyway if it is anything but a whole file of this format.
fn load(path: &Path) -> io::Result<BTreeMap<String, Record>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(with_path(path, error)),
    };
    let invalid = |what: String| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: {what}. jjfsd does not start without the modes of tracked files; to start \
                 anyway, move the file aside: every tracked file then shows 644 or 755",
                path.display()
            ),
        )
    };
    let text = String::from_utf8(bytes).map_err(|_| invalid("not UTF-8".to_owned()))?;
    let Some(body) = text.strip_prefix(HEADER).and_then(|t| t.strip_prefix('\n')) else {
        return Err(invalid(format!("the first line is not `{HEADER}`")));
    };
    if !body.is_empty() && !body.ends_with('\n') {
        return Err(invalid("the last line has no newline".to_owned()));
    }
    let mut records = BTreeMap::new();
    for (number, text) in body.lines().enumerate() {
        let number = number + 2;
        let (name, record) =
            parse(text).ok_or_else(|| invalid(format!("line {number} does not parse")))?;
        if records.insert(name, record).is_some() {
            return Err(invalid(format!("line {number} repeats a path")));
        }
    }
    Ok(records)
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
fn write(
    path: &Path,
    records: &BTreeMap<String, Record>,
    faults: &mut ModeFaults,
) -> io::Result<()> {
    let temporary = path.with_file_name(TEMPORARY_NAME);
    let mut text = format!("{HEADER}\n");
    for (name, record) in records {
        text.push_str(&line(name, record));
    }
    let renamed = (|| {
        let mut file = fs::File::create(&temporary)?;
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
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        synced => synced,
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

impl ModeStore {
    /// The store under `state_dir`. Fails on anything but a missing file or
    /// a whole file of this format (see the module documentation).
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        let path = state_dir.join(FILE_NAME);
        let records = load(&path)?;
        Ok(Self {
            path,
            inner: Mutex::new(Inner {
                records,
                behind: false,
                faults: ModeFaults::default(),
            }),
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
    /// refused; the file holds its old version, unless only the directory
    /// sync failed (the new version may then come back after a restart).
    pub fn set(&self, path: &str, file_id: &FileId, executable: bool, perm: u16) -> io::Result<()> {
        let inner = &mut *self.lock();
        let old = inner.records.get(path).cloned();
        let changed = put(&mut inner.records, path, file_id, executable, perm);
        if !changed && !inner.behind {
            return Ok(());
        }
        match write(&self.path, &inner.records, &mut inner.faults) {
            Ok(()) => {
                inner.behind = false;
                Ok(())
            }
            Err(error) => {
                match old {
                    Some(old) => inner.records.insert(path.to_owned(), old),
                    None => inner.records.remove(path),
                };
                // The file may now differ from memory (a failed directory
                // sync after the rename): the next chmod writes in any case.
                inner.behind = true;
                Err(error)
            }
        }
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
        match write(&self.path, &inner.records, &mut inner.faults) {
            Ok(()) => inner.behind = false,
            Err(error) => {
                tracing::warn!(
                    "cannot write the file modes of a checkout; they are kept in memory until the \
                     next write: {error}"
                );
                inner.behind = true;
            }
        }
    }

    /// Makes the next writes fail, for tests.
    #[doc(hidden)]
    pub fn inject_faults(&self, faults: ModeFaults) {
        self.lock().faults = faults;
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
        assert_eq!(bytes(&dir), format!("{HEADER}\n").into_bytes());
    }

    #[test]
    fn a_missing_file_is_empty() {
        let (dir, store) = store();
        assert!(store.is_empty());
        assert!(!dir.path().join(FILE_NAME).exists());
    }

    #[test]
    fn a_failure_at_each_step_changes_nothing_and_the_next_write_succeeds() {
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
            store.inject_faults(faults);
            let error = store.set("a", &id(1), false, 0o640).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(faults.errno), "{faults:?}");
            assert_eq!(bytes(&dir), before, "{faults:?}");
            assert_eq!(store.get("a", &id(1), false), Some(0o600), "{faults:?}");
            assert!(!dir.path().join("modes.tmp").exists(), "{faults:?}");
            // The next write goes through, even to the mode in memory.
            store.set("a", &id(1), false, 0o600).unwrap();
            store.set("a", &id(1), false, 0o640).unwrap();
            let store = ModeStore::open(dir.path()).unwrap();
            assert_eq!(store.get("a", &id(1), false), Some(0o640), "{faults:?}");
        }
    }

    #[test]
    fn a_temporary_file_that_cannot_be_created_refuses_the_change() {
        let (dir, store) = store();
        store.set("a", &id(1), false, 0o600).unwrap();
        let before = bytes(&dir);
        fs::create_dir(dir.path().join("modes.tmp")).unwrap();
        store.set("a", &id(1), false, 0o640).unwrap_err();
        assert_eq!(bytes(&dir), before);
        assert_eq!(store.get("a", &id(1), false), Some(0o600));
        fs::remove_dir(dir.path().join("modes.tmp")).unwrap();
        store.set("a", &id(1), false, 0o640).unwrap();
    }

    #[test]
    fn a_failed_directory_sync_is_refused_and_the_next_write_repairs() {
        let (dir, store) = store();
        store.set("a", &id(1), false, 0o600).unwrap();
        store.inject_faults(ModeFaults {
            dir_syncs: 1,
            errno: libc::EIO,
            ..Default::default()
        });
        store.set("a", &id(1), false, 0o640).unwrap_err();
        assert_eq!(store.get("a", &id(1), false), Some(0o600));
        // The new file is in place (limitation): a restart now shows 640.
        assert_eq!(
            ModeStore::open(dir.path()).unwrap().get("a", &id(1), false),
            Some(0o640)
        );
        // A chmod to the mode in memory writes, since the file may differ.
        store.set("a", &id(1), false, 0o600).unwrap();
        assert_eq!(
            ModeStore::open(dir.path()).unwrap().get("a", &id(1), false),
            Some(0o600)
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
    fn an_unreadable_file_fails_the_start_and_stays() {
        for text in [
            "".to_owned(),
            "version 1\n".to_owned(),
            format!("{HEADER}\nk\t01\tf\t600"),
            format!("{HEADER}\nk\t01\tf\n"),
            format!("{HEADER}\nk\t0g\tf\t600\n"),
            format!("{HEADER}\nk\t+1\tf\t600\n"),
            format!("{HEADER}\nk\t01\tz\t600\n"),
            format!("{HEADER}\nk\t01\tf\t800\n"),
            format!("{HEADER}\nk\t01\tf\t10000\n"),
            format!("{HEADER}\nk\\q\t01\tf\t600\n"),
            format!("{HEADER}\nk\t01\tf\t600\textra\n"),
            format!("{HEADER}\nk\t01\tf\t600\nk\t02\tf\t600\n"),
            format!("{HEADER}\nk\t01\tf\t6777\n"),
            format!("{HEADER}\nk\t01\tx\t600\n"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(FILE_NAME);
            fs::write(&path, &text).unwrap();
            let error = ModeStore::open(dir.path()).err().expect("the start fails");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{text:?}");
            assert!(
                error.to_string().contains(&path.display().to_string()),
                "{text:?}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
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
