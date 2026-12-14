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
//!   entries change: `set <path> <kind> <data>` records an overlay entry
//!   (`kind` is `f`, `x` for an executable file, `d` or `l`; `data` is the name
//!   of the bytes file under `overlay/data`, or the target of a symlink; a
//!   file's line may end with its permission bits in octal), `del <path>`
//!   removes the path and everything below it. Fields escape `\`, tab, newline
//!   and carriage return, and lines end at a newline only. A line is written
//!   before the create that it records returns to the kernel, but is not
//!   fsynced: a crash of jjfsd loses nothing, and a power loss can cost the
//!   tail, whose bytes files then lack a record and are moved to a `lost-`
//!   directory at the next start, never deleted.
//! * [`load`] replays the lines in order. A line that does not parse is
//!   dropped, so is a last line without its newline (a short write), and a
//!   `set` whose bytes file is missing is kept (a file created and never
//!   written has none, and restores empty); [`rewrite`] then stores the live
//!   entries alone, through a temporary file that is synced, and a rename, so
//!   the index never holds a half-written state.
//! * Paths are the mount paths of the entries at the time of the line; a
//!   restart has no renamed tree directories, so they equal tree paths.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;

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

fn set_line(path: &str, entry: &Persist) -> String {
    let perm = entry
        .perm
        .map(|perm| format!("\t{perm:o}"))
        .unwrap_or_default();
    format!(
        "set\t{}\t{}\t{}{perm}\n",
        escape(path),
        kind_code(&entry.kind),
        escape(&entry.data)
    )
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

/// What a `rm` line does to the entries.
fn apply_rm(entries: &mut BTreeMap<String, Persist>, path: &str) {
    entries.remove(path);
}

/// What a `del` line does to the entries.
fn apply_del(entries: &mut BTreeMap<String, Persist>, path: &str) {
    entries.remove(path);
    for name in below(entries, path) {
        entries.remove(&name);
    }
}

/// What a `mv` line does to the entries.
fn apply_mv(entries: &mut BTreeMap<String, Persist>, old: &str, new: &str) {
    let mut moved: Vec<String> = below(entries, old);
    if entries.contains_key(old) {
        moved.push(old.to_owned());
    }
    if moved.is_empty() {
        return;
    }
    let moved: Vec<(String, Persist)> = moved
        .into_iter()
        .filter_map(|name| entries.remove(&name).map(|entry| (name, entry)))
        .collect();
    // A rename over an existing path replaces it.
    apply_del(entries, new);
    for (name, entry) in moved {
        entries.insert(format!("{new}{}", &name[old.len()..]), entry);
    }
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
    /// Lines not written yet, in order.
    queued: std::collections::VecDeque<String>,
    /// The file may not hold a prefix of the lines; see above.
    broken: bool,
    /// How many appends fail, for tests, and whether each writes half its
    /// line first (a short write).
    #[cfg(feature = "test-hooks")]
    fail_appends: (usize, bool),
}

impl Journal {
    /// Appends to the index at `path`, which holds `entries`.
    pub fn open(path: &Path, entries: BTreeMap<String, Persist>) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            file,
            path: path.to_owned(),
            entries,
            queued: std::collections::VecDeque::new(),
            broken: false,
            #[cfg(feature = "test-hooks")]
            fail_appends: (0, false),
        })
    }

    /// Makes the next `count` appends fail as a full disk would, writing
    /// nothing, or (`short`) half the line.
    #[cfg(feature = "test-hooks")]
    pub fn fail_appends(&mut self, count: usize, short: bool) {
        self.fail_appends = (count, short);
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
            if let Err(error) = self.write_line(&line) {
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

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        #[cfg(feature = "test-hooks")]
        if self.fail_appends.0 > 0 {
            self.fail_appends.0 -= 1;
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
        rewrite(&self.path, &self.entries)?;
        self.file = fs::OpenOptions::new().append(true).open(&self.path)?;
        self.queued.clear();
        self.broken = false;
        Ok(())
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

    pub fn set(&mut self, path: &str, entry: &Persist) -> io::Result<()> {
        self.entries.insert(path.to_owned(), entry.clone());
        self.append(&set_line(path, entry))
    }

    pub fn mv(&mut self, old: &str, new: &str) -> io::Result<()> {
        apply_mv(&mut self.entries, old, new);
        self.append(&format!("mv\t{}\t{}\n", escape(old), escape(new)))
    }

    /// Removes the path alone, not what is below it.
    pub fn rm(&mut self, path: &str) -> io::Result<()> {
        apply_rm(&mut self.entries, path);
        self.append(&format!("rm\t{}\n", escape(path)))
    }

    pub fn del(&mut self, path: &str) -> io::Result<()> {
        apply_del(&mut self.entries, path);
        self.append(&format!("del\t{}\n", escape(path)))
    }
}

/// Replays the index at `path`; a missing index is an empty one.
pub fn load(path: &Path) -> io::Result<BTreeMap<String, Persist>> {
    let text = match fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error),
    };
    let mut entries = BTreeMap::new();
    // Only whole lines count: a last line without its newline is what a short
    // write on a full disk leaves, and read as it stands it could name
    // another path (`del d` of `del d/z.o`). Such a fragment is never
    // followed by more lines: a failed append is cut off again, or the file
    // is rewritten before the next line, and every start rewrites it, or the
    // start fails. Lines end at `\n` only: an older index may hold a `\r`
    // unescaped, at the end of a path.
    let whole = text.rfind('\n').map_or("", |end| &text[..end]);
    for line in whole.split('\n') {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["set", path, kind, data] | ["set", path, kind, data, _] => {
                let perm = match fields.get(4) {
                    Some(perm) => match u16::from_str_radix(perm, 8) {
                        Ok(perm) if perm <= 0o7777 => Some(perm),
                        _ => continue,
                    },
                    None => None,
                };
                let kind = match *kind {
                    "f" => PersistKind::File { executable: false },
                    "x" => PersistKind::File { executable: true },
                    "d" => PersistKind::Dir,
                    "l" => PersistKind::Symlink,
                    _ => continue,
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
            ["rm", path] => apply_rm(&mut entries, &unescape(path)),
            ["del", path] => apply_del(&mut entries, &unescape(path)),
            ["mv", old, new] => apply_mv(&mut entries, &unescape(old), &unescape(new)),
            _ => {}
        }
    }
    Ok(entries)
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

/// Replaces the index at `path` with exactly `entries`, through a temporary
/// file that is synced and a rename. On error a leftover temporary file is
/// removed.
pub fn rewrite(path: &Path, entries: &BTreeMap<String, Persist>) -> Result<(), NotReplaced> {
    let temporary = path.with_extension("tmp");
    let mut text = String::new();
    for (name, entry) in entries {
        text.push_str(&set_line(name, entry));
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
