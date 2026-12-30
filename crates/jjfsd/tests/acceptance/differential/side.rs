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

//! One of the two mounts: carries out steps and says what is seen, as
//! [`Facts`] that can be compared with the other side's as they are.
//!
//! What two correct runs may give different values for is replaced here by
//! what has to agree, and nothing else is:
//!
//! * **Inode numbers** become names: a path shows the first path (and step) its
//!   inode was seen at, for as long as the inode stays in sight. So two paths
//!   are one file on both sides or on neither, and a rename keeps the inode on
//!   both or on neither. The numbers `readdir` gives for `.` and `..` become
//!   names too: POSIX has them name the directory and its parent. After a
//!   restart the names start again: whether numbers survive one is not
//!   compared.
//! * **Times** that a step set to a given value are compared to the nanosecond.
//!   A time from the clock becomes the step it falls into ([`Marks`]); the
//!   order of two times within one step is not compared.
//! * **Generations** become whether a snapshot's is newer than the last.
//! * **Dirty notices** become whether one came since the last snapshot. How
//!   many came is not compared: jjfsd may send more than one.
//! * **File contents** become their length, a 64-bit hash and their start.
//! * **The order** of a directory's entries, and of a snapshot's entries, is
//!   not compared. A snapshot's order is checked against the protocol on each
//!   side.
//! * **Messages** of refused requests are not compared, their codes are.
//! * **The device number, `st_blocks`, `st_blksize`** and the `.jj` marker,
//!   which names this mount's socket, are not looked at.
//! * **No step** uses extended attributes, `statfs`, file locks or `mmap`.
//! * **Reads** go through the page cache, so a fault in what jjfsd stored can
//!   show only after a restart.
//! * **A fault that both sides have** is no difference. Each side alone is
//!   checked by the scenarios that it runs.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read as _;
use std::io::Write as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use rustix::fs::AtFlags;
use rustix::fs::CWD;
use rustix::fs::Mode;
use rustix::fs::OFlags;
use rustix::fs::RenameFlags;
use rustix::fs::ResolveFlags;
use rustix::fs::Timespec;
use rustix::fs::Timestamps;

use crate::binary::Binary;
use crate::fixture::Entry;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::observe;
use crate::observe::Node;
use crate::subject::Change;
use crate::subject::DIRTY;
use crate::subject::Snapshot;
use crate::subject::StartOptions;
use crate::subject::Subject;

/// How long a notice may take that has to come.
const NOTICE: Duration = Duration::from_secs(10);

/// The result of a step on a slot whose `open` failed.
pub const OPEN_FAILED: &str = "the open of this slot failed";

/// What a fact is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Aspect {
    /// jjfsd broke a rule that holds whatever the other side does, or died.
    Failure,
    /// What the step returned.
    Result,
    Kind,
    Mode,
    Owner,
    Size,
    Content,
    LinkCount,
    Identity,
    Times,
    SnapshotBase,
    SnapshotChange,
    /// The tree the snapshot makes of its base.
    SnapshotTree,
    /// Whether the generation moved, and whether a notice announced it.
    Dirty,
}

/// By aspect and path.
pub type Facts = BTreeMap<(Aspect, String), String>;

/// Why a step has no facts.
#[derive(Debug)]
pub enum CouldNotAct {
    /// It names a slot that no `open` was for.
    EmptySlot,
    Failed(String),
}

impl std::fmt::Display for CouldNotAct {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptySlot => f.write_str("no file is open in the slot"),
            Self::Failed(message) => f.write_str(message),
        }
    }
}

impl From<io::Error> for CouldNotAct {
    fn from(error: io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

/// When each step began. A time is told by the step it falls into: both
/// sides carry out a step between the same two marks.
pub struct Marks(Vec<SystemTime>);

impl Marks {
    /// Longer than the kernel's coarse clock lags behind (a tick, at most
    /// 10 ms), which stamps some of the times.
    const GAP: Duration = Duration::from_millis(20);

    pub fn start() -> Self {
        let marks = Self(vec![SystemTime::now()]);
        std::thread::sleep(Self::GAP);
        marks
    }

    /// Begins the next step: no time of an earlier one is after the mark, and
    /// no time of this one before it.
    pub fn next(&mut self) {
        let now = SystemTime::now();
        assert!(
            self.0.last().is_some_and(|last| *last < now),
            "the system clock was set back during the run"
        );
        self.0.push(now);
        std::thread::sleep(Self::GAP);
    }

    fn name(&self, seconds: i64, nanos: i64) -> String {
        let given = format!("{seconds}.{nanos:09}");
        let (Ok(whole), Ok(rest)) = (u64::try_from(seconds), u32::try_from(nanos)) else {
            return given;
        };
        let time = UNIX_EPOCH + Duration::new(whole, rest);
        match self.0.partition_point(|mark| *mark <= time) {
            0 => given,
            _ if time > SystemTime::now() => given,
            1 => "before the first step".to_owned(),
            // The start is a step of its own, without a number.
            step => format!("during step {}", step - 2),
        }
    }
}

/// What the generator chooses the next step from.
pub struct View<'a> {
    /// What the mount showed when it was last looked at.
    pub nodes: &'a BTreeMap<String, Node>,
    /// The slots with an open file.
    pub open: Vec<&'a str>,
    /// Whether the last snapshot reported changes.
    pub dirty: bool,
}

/// The files a sequence holds open, and the calls it makes below a
/// directory.
pub struct Hands {
    root: PathBuf,
    open: BTreeMap<String, File>,
    /// The slots whose last `open` failed.
    failed: BTreeSet<String>,
}

impl Hands {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            open: BTreeMap::new(),
            failed: BTreeSet::new(),
        }
    }

    /// Makes the calls of a step that acts on files; `None` if it is not one.
    /// The result of the calls is the step's result, an error too.
    pub fn act(
        &mut self,
        words: &[&str],
        marks: Option<&Marks>,
    ) -> Option<Result<io::Result<String>, CouldNotAct>> {
        // Steps that act on an open file.
        if let [
            verb @ ("read-at" | "write-at" | "resize" | "sync" | "stat-open" | "close"),
            slot,
            rest @ ..,
        ] = words
        {
            let Some(file) = self.open.get(*slot) else {
                // What the failed `open` leads to is a result like any other.
                return Some(if self.failed.contains(*slot) {
                    Ok(Err(io::Error::other(OPEN_FAILED)))
                } else {
                    Err(CouldNotAct::EmptySlot)
                });
            };
            let done = act_on_open(file, verb, rest, marks);
            if *verb == "close" {
                self.open.remove(*slot);
            }
            return Some(Ok(done));
        }
        for (path, follow) in paths(words) {
            if let Err(why) = check_named(path) {
                return Some(Err(CouldNotAct::Failed(why)));
            }
            if leads_out(&self.root, path, follow) {
                return Some(Err(CouldNotAct::Failed(format!(
                    "a symlink leads {path:?} out of the mount"
                ))));
            }
        }
        let at = |path: &str| self.root.join(path);
        let ok = |()| String::new();
        Some(Ok(match *words {
            ["open", slot, path, access] => {
                let mut options = OpenOptions::new();
                match access {
                    "r" => options.read(true),
                    "rw" => options.read(true).write(true),
                    "a" => options.append(true),
                    other => panic!("unknown access {other:?}"),
                };
                // A file still open in the slot is closed after this open, as
                // `dup2` would.
                let opened = options.open(at(path));
                self.failed.remove(slot);
                self.open.remove(slot);
                match opened {
                    Ok(file) => {
                        self.open.insert(slot.to_owned(), file);
                        Ok(String::new())
                    }
                    Err(error) => {
                        self.failed.insert(slot.to_owned());
                        Err(error)
                    }
                }
            }
            ["create", path, mode] => OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(octal(mode))
                .open(at(path))
                .map(|_| String::new()),
            ["write", path, length, seed] => fs::write(at(path), content(length, seed)).map(ok),
            ["append", path, length, seed] => OpenOptions::new()
                .append(true)
                .open(at(path))
                .and_then(|mut file| file.write_all(&content(length, seed)))
                .map(ok),
            ["read", path] => fs::read(at(path)).map(|bytes| digest(&bytes)),
            ["truncate", path, length] => OpenOptions::new()
                .write(true)
                .open(at(path))
                .and_then(|file| file.set_len(decimal(length)))
                .map(ok),
            ["rename", from, to, how] => {
                let flags = match how {
                    "plain" => RenameFlags::empty(),
                    "noreplace" => RenameFlags::NOREPLACE,
                    "exchange" => RenameFlags::EXCHANGE,
                    other => panic!("unknown rename {other:?}"),
                };
                rustix::fs::renameat_with(CWD, at(from), CWD, at(to), flags)
                    .map(ok)
                    .map_err(io::Error::from)
            }
            ["link", from, to] => fs::hard_link(at(from), at(to)).map(ok),
            ["unlink", path] => fs::remove_file(at(path)).map(ok),
            ["mkdir", path, mode] => fs::DirBuilder::new()
                .mode(octal(mode))
                .create(at(path))
                .map(ok),
            ["rmdir", path] => fs::remove_dir(at(path)).map(ok),
            ["symlink", target, path] => std::os::unix::fs::symlink(target, at(path)).map(ok),
            ["readlink", path] => {
                fs::read_link(at(path)).map(|target| observe::exact_text(target.as_os_str()))
            }
            ["chmod", path, mode] => {
                fs::set_permissions(at(path), fs::Permissions::from_mode(octal(mode))).map(ok)
            }
            ["utimes", path, accessed, modified] => {
                let times = Timestamps {
                    last_access: timespec(accessed),
                    last_modification: timespec(modified),
                };
                rustix::fs::utimensat(CWD, at(path), &times, AtFlags::SYMLINK_NOFOLLOW)
                    .map(ok)
                    .map_err(io::Error::from)
            }
            ["readdir", path] => list(&at(path)),
            ["stat", path] => {
                fs::symlink_metadata(at(path)).map(|metadata| describe(&metadata, marks))
            }
            ["sync-dir", path] => File::open(at(path)).and_then(|dir| dir.sync_all()).map(ok),
            _ => return None,
        }))
    }
}

/// The paths a step acts on, and for each whether the call follows a symlink
/// that is its last part. A symlink's target is not one of them.
fn paths<'a>(words: &[&'a str]) -> Vec<(&'a str, bool)> {
    match *words {
        ["open", _, path, _]
        | ["write" | "append", path, _, _]
        | ["truncate" | "chmod", path, _]
        | ["read" | "readdir" | "sync-dir", path] => vec![(path, true)],
        ["create" | "mkdir", path, _]
        | ["unlink" | "rmdir" | "readlink" | "stat", path]
        | ["utimes", path, _, _]
        | ["symlink", _, path] => vec![(path, false)],
        ["rename", from, to, _] | ["link", from, to] => vec![(from, false), (to, false)],
        _ => Vec::new(),
    }
}

/// A path a step may name: relative, and without `..`.
fn check_named(path: &str) -> Result<(), String> {
    let below = std::path::Path::new(path)
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    below
        .then_some(())
        .ok_or_else(|| format!("{path:?} is not a path below the mount"))
}

/// [`check_named`] for every path of the step `words`.
pub fn check_step(words: &[&str]) -> Result<(), String> {
    paths(words)
        .into_iter()
        .try_for_each(|(path, _)| check_named(path))
}

/// Whether a symlink takes `path` out of `root`, as the kernel resolves it
/// (`openat2` with `RESOLVE_BENEATH`). Any other failure is left to the call
/// of the step, which fails on the same part of the path.
fn leads_out(root: &std::path::Path, path: &str, follow: bool) -> bool {
    let Ok(root) = open_path(CWD, root, OFlags::empty(), ResolveFlags::empty()) else {
        return false;
    };
    let mut flags = OFlags::empty();
    flags.set(OFlags::NOFOLLOW, !follow);
    let found = open_path(&root, path, flags, ResolveFlags::BENEATH);
    matches!(found, Err(rustix::io::Errno::XDEV))
}

/// Opens `path` only to look it up. Closed on `exec`: other scenarios start
/// their jjfsd meanwhile, and one that inherits a descriptor of this mount
/// keeps the file system in use, so that our jjfsd waits for it when it stops.
fn open_path(
    dir: impl std::os::fd::AsFd,
    path: impl rustix::path::Arg,
    flags: OFlags,
    resolve: ResolveFlags,
) -> rustix::io::Result<std::os::fd::OwnedFd> {
    let flags = flags | OFlags::PATH | OFlags::CLOEXEC;
    rustix::fs::openat2(dir, path, flags, Mode::empty(), resolve)
}

fn act_on_open(
    mut file: &File,
    verb: &str,
    rest: &[&str],
    marks: Option<&Marks>,
) -> io::Result<String> {
    match (verb, rest) {
        // The rest of the file from the offset on is read with `end`.
        ("read-at", [offset, "end"]) => {
            use std::io::Seek as _;
            file.seek(io::SeekFrom::Start(decimal(offset)))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(digest(&bytes))
        }
        // One call: how many bytes it gives is part of the result.
        ("read-at", [offset, length]) => {
            let mut bytes = vec![0; decimal(length) as usize];
            let n = file.read_at(&mut bytes, decimal(offset))?;
            Ok(digest(&bytes[..n]))
        }
        ("write-at", [offset, length, seed]) => {
            let n = file.write_at(&content(length, seed), decimal(offset))?;
            Ok(format!("{n} bytes"))
        }
        ("resize", [length]) => file.set_len(decimal(length)).map(|()| String::new()),
        ("sync", []) => file.sync_all().map(|()| String::new()),
        ("stat-open", []) => Ok(describe(&file.metadata()?, marks)),
        ("close", []) => Ok(String::new()),
        _ => panic!("unknown step {verb} with {rest:?}"),
    }
}

/// The names in `dir`, sorted, with the kind `readdir` gives each.
fn list(dir: &std::path::Path) -> io::Result<String> {
    let mut names = fs::read_dir(dir)?
        .map(|entry| {
            let entry = entry?;
            Ok(format!("{:?} {:?}", entry.file_name(), entry.file_type()?))
        })
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names.join(", "))
}

fn describe(metadata: &fs::Metadata, marks: Option<&Marks>) -> String {
    format!(
        "{:?} {:04o} {} bytes, {} links{}",
        metadata.file_type(),
        metadata.mode() & 0o7777,
        metadata.size(),
        metadata.nlink(),
        marks.map_or_else(String::new, |marks| format!(", {}", times(metadata, marks)))
    )
}

fn times(metadata: &fs::Metadata, marks: &Marks) -> String {
    format!(
        "modified {}, changed {}, accessed {}",
        marks.name(metadata.mtime(), metadata.mtime_nsec()),
        marks.name(metadata.ctime(), metadata.ctime_nsec()),
        marks.name(metadata.atime(), metadata.atime_nsec())
    )
}

fn decimal(text: &str) -> u64 {
    text.parse()
        .unwrap_or_else(|_| panic!("not a number: {text:?}"))
}

fn octal(text: &str) -> u32 {
    u32::from_str_radix(text, 8).unwrap_or_else(|_| panic!("not a mode: {text:?}"))
}

/// `<seconds>.<nanoseconds>`.
fn timespec(text: &str) -> Timespec {
    text.split_once('.')
        .and_then(|(seconds, nanos)| {
            Some(Timespec {
                tv_sec: seconds.parse().ok()?,
                tv_nsec: nanos.parse().ok()?,
            })
        })
        .unwrap_or_else(|| panic!("not a time: {text:?}"))
}

/// `length` letters that depend on `seed` and on their place.
fn content(length: &str, seed: &str) -> Vec<u8> {
    let mut letters = super::Rng::new(decimal(seed));
    (0..decimal(length))
        .map(|_| b'a' + letters.below(26) as u8)
        .collect()
}

/// `bytes` by length, FNV-1a hash and start.
pub fn digest(bytes: &[u8]) -> String {
    let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    let start = &bytes[..bytes.len().min(24)];
    format!("{} bytes {hash:016x} {}", bytes.len(), start.escape_ascii())
}

/// A file of a tree or a snapshot.
fn file(bytes: &[u8], executable: bool) -> String {
    format!("file, executable: {executable}, {}", digest(bytes))
}

/// The trees a `checkout` step can name. Among them: a directory that is a
/// file in another, a changed symlink, a file made executable, and a tracked
/// file at an ignored path.
fn checkout_tree(number: &str) -> Tree {
    let base = workspace_tree();
    match number {
        "0" => base,
        "1" => base
            .without("src/deep")
            .file("a.txt", "alpha two")
            .file("lib/new.rs", "new")
            .executable("src/main.rs", "main"),
        "2" => base
            .without("src/deep")
            .file("src/deep", "a file now")
            .symlink("link", "src")
            .file("target/tracked.o", "object"),
        other => panic!("no tree {other:?}"),
    }
}

/// Whether `path`, one in `lost-*` relative to the state directory, is the
/// file `name` that describes the others, at the top of its `lost-*`. Further
/// down, a file with that name is content like any other.
fn describes(path: &Path, name: &str) -> bool {
    path.components().count() == 2 && path.file_name().is_some_and(|it| it == name)
}

/// Those of `changes` that are not among `files`, the files in `lost-*`, apart
/// from those that were there `before`. An `origins` file at the top of one has
/// to name the path of each, and for a file the one that has its bytes.
fn not_set_aside(
    files: &BTreeMap<PathBuf, Vec<u8>>,
    before: &BTreeSet<PathBuf>,
    changes: &BTreeMap<String, Change>,
) -> Vec<String> {
    let new = |path: &Path| files.get(path).filter(|_| !before.contains(path));
    let lines: Vec<(&Path, String)> = files
        .keys()
        .filter(|path| describes(path, "origins"))
        .filter_map(|path| Some((path.parent()?, new(path)?)))
        .flat_map(|(dir, text)| {
            let text = String::from_utf8_lossy(text).into_owned();
            let lines: Vec<String> = text.lines().map(str::to_owned).collect();
            lines.into_iter().map(move |line| (dir, line))
        })
        .collect();
    let is_kept = |path: &str, change: &Change| {
        lines.iter().any(|(dir, line)| {
            let words: Vec<&str> = line.split('\t').collect();
            match (change, &words[..]) {
                (Change::File { bytes, .. }, [data, "at", at]) => {
                    *at == path && new(&dir.join(data)) == Some(bytes)
                }
                (Change::Symlink { target }, ["symlink", at, to, _]) => {
                    *at == path && *to == target.as_str()
                }
                _ => false,
            }
        })
    };
    changes
        .iter()
        .filter(|(_, change)| matches!(change, Change::File { .. } | Change::Symlink { .. }))
        .filter(|(path, change)| !is_kept(path, change))
        .map(|(path, _)| path.clone())
        .collect()
}

/// The paths whose content is new among `files`, the files in `lost-*`, since
/// those `before`, as an `origins` file there names them. A file that belongs
/// to none, or a second one for a path, is there with its own path, so that it
/// is never taken for one that was expected. So two copies of one path within a
/// restart show as that path and a stray `lost-N/...` entry.
fn newly_set_aside(
    files: &BTreeMap<PathBuf, Vec<u8>>,
    before: &BTreeSet<PathBuf>,
) -> BTreeSet<String> {
    let new = files.iter().filter(|(path, _)| !before.contains(*path));
    let mut found = BTreeSet::new();
    let mut paths_of = BTreeMap::<PathBuf, Vec<String>>::new();
    // Each symlink has a line, and a file with its target.
    let mut targets = Vec::new();
    for (path, text) in new.clone().filter(|(path, _)| describes(path, "origins")) {
        for line in String::from_utf8_lossy(text).lines() {
            match line.split('\t').collect::<Vec<_>>()[..] {
                ["symlink", at, target, _] => {
                    found.insert(at.to_owned());
                    targets.push(target.as_bytes().to_owned());
                }
                [data, "at", at] => {
                    let file = path.with_file_name(data);
                    paths_of.entry(file).or_default().push(at.to_owned());
                }
                _ => {
                    found.insert(format!("{}: {line}", path.display()));
                }
            }
        }
    }
    for (path, bytes) in new {
        // These only describe the others.
        if describes(path, "origins") || describes(path, "manifest") {
            continue;
        }
        if let Some(paths) = paths_of.get(path)
            && !paths.iter().any(|at| found.contains(at))
        {
            found.extend(paths.iter().cloned());
        } else if let Some(nth) = targets.iter().position(|target| target == bytes) {
            targets.swap_remove(nth);
        } else {
            found.insert(path.display().to_string());
        }
    }
    found
}

/// What [`Side::there`] finds.
pub type There = (Snapshot, Tree, BTreeMap<String, Node>);

/// `None` if there is nothing at the path. Any other error is one.
fn present(node: io::Result<Node>) -> Result<Option<Node>, CouldNotAct> {
    match node {
        Ok(node) => Ok(Some(node)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

pub struct Side {
    // Dropped first: an open file would keep the mount busy.
    hands: Hands,
    subject: Subject,
    /// The tree jj-daemon serves.
    served: Tree,
    /// The generation of the last snapshot of this jjfsd.
    generation: u64,
    dirty: bool,
    /// The inodes in sight, by number, with their names.
    identities: HashMap<u64, String>,
    nodes: BTreeMap<String, Node>,
    /// What was in `lost-*` before the last restart.
    lost_before: BTreeSet<PathBuf>,
    /// The step `edit-again` makes them.
    pub edits_to_make_again: BTreeMap<String, Change>,
}

impl Side {
    pub fn start(binary: &Binary, fuse_threads: u16) -> Side {
        let served = workspace_tree();
        let options = StartOptions {
            fuse_threads,
            ..StartOptions::default()
        };
        let subject = Subject::start_binary(binary, &served, &options);
        Side {
            hands: Hands::new(subject.path().to_owned()),
            subject,
            served,
            generation: 0,
            dirty: false,
            identities: HashMap::new(),
            nodes: BTreeMap::new(),
            lost_before: BTreeSet::new(),
            edits_to_make_again: BTreeMap::new(),
        }
    }

    /// The changes that a snapshot reports now, by path. The next step sees
    /// nothing of this.
    pub fn edits(&mut self) -> Result<BTreeMap<String, Change>, CouldNotAct> {
        self.edits_and_tree().map(|(edits, _)| edits)
    }

    /// As [`Self::edits`], with the committed tree after them.
    pub fn edits_and_tree(&mut self) -> Result<(BTreeMap<String, Change>, Tree), CouldNotAct> {
        let snapshot = self
            .subject
            .snapshot_full()
            .map_err(|refused| CouldNotAct::Failed(format!("snapshot: {refused:?}")))?;
        let tree = self.subject.applied(&snapshot);
        Ok((snapshot.changes, tree))
    }

    /// The files and symlinks below each name of a file or symlink of the
    /// committed tree at which a directory is now, by the changes `left`. It
    /// looks at no other name: a look at a file fixes the times it shows.
    pub fn below_replaced_names(
        &self,
        left: &BTreeMap<String, Change>,
    ) -> Result<BTreeMap<String, Change>, CouldNotAct> {
        let is_replaced = |name: &str| {
            let below = format!("{name}/");
            matches!(left.get(name), Some(Change::Deleted | Change::Tree { .. }))
                || left.keys().any(|path| path.starts_with(&below))
        };
        let mut below = BTreeMap::new();
        for name in self.served.entries().keys() {
            if !is_replaced(name) {
                continue;
            }
            let at = self.subject.join(name);
            let Some(Node::Dir { .. }) = present(observe::node(&at))? else {
                continue;
            };
            for (path, node) in observe::walk(&at)? {
                let change = match node {
                    Node::File { perm, bytes } => Change::File {
                        bytes,
                        executable: perm & 0o111 != 0,
                    },
                    Node::Symlink { target } => Change::Symlink { target },
                    Node::Dir { .. } => continue,
                };
                below.insert(format!("{name}/{path}"), change);
            }
        }
        Ok(below)
    }

    /// The tree that was committed or checked out last.
    pub fn committed(&self) -> &Tree {
        &self.served
    }

    pub fn view(&self) -> View<'_> {
        View {
            nodes: &self.nodes,
            open: self.hands.open.keys().map(String::as_str).collect(),
            dirty: self.dirty,
        }
    }

    /// Carries out `step` and returns its result, and with `look` everything
    /// the workspace shows after it.
    pub fn step(&mut self, step: &str, look: bool, marks: &Marks) -> Result<Facts, CouldNotAct> {
        let words: Vec<&str> = step.split(' ').collect();
        let mut facts = Facts::new();
        let result = match words[..] {
            ["start" | "observe"] => "ok".to_owned(),
            ["stop"] => {
                self.hands.open.clear();
                let exit = self.subject.stop();
                facts.insert((Aspect::Result, String::new()), format!("{exit:?}"));
                return Ok(facts);
            }
            ["restart"] => {
                self.hands.open.clear();
                self.lost_before = self.subject.lost_files().into_keys().collect();
                let exit = self.subject.restart(&self.served);
                self.generation = 0;
                self.identities.clear();
                format!("ok {exit:?}")
            }
            // Not a step of a sequence: see `Meant::EditsKept`.
            ["edit-again"] => {
                for (path, change) in std::mem::take(&mut self.edits_to_make_again) {
                    let (bytes, executable) = match change {
                        Change::File { bytes, executable } => (bytes, executable),
                        Change::Symlink { target } => {
                            self.make_alike(&path)?;
                            std::os::unix::fs::symlink(target, self.subject.join(&path))?;
                            continue;
                        }
                        _ => return Err(CouldNotAct::Failed(format!("{path} is no edit"))),
                    };
                    let committed = self.served.entries().get(&path);
                    if !matches!(committed, Some(Entry::File { .. })) {
                        self.make_alike(&path)?;
                    } else {
                        let at = self.subject.join(&path);
                        fs::set_permissions(at, fs::Permissions::from_mode(0o644))?;
                    }
                    let path = self.subject.join(&path);
                    fs::write(&path, bytes)?;
                    // One side may have the mode from before. jj has only
                    // these.
                    let mode = if executable { 0o755 } else { 0o644 };
                    fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
                }
                // One side has the directories from before the restart.
                self.identities.clear();
                "ok".to_owned()
            }
            ["snapshot"] => {
                self.snapshot("taken: ", &mut facts)?;
                "ok".to_owned()
            }
            // What jj-daemon does after a snapshot: its tree is the new root.
            ["commit"] => {
                let (snapshot, tree) = self.snapshot("taken: ", &mut facts)?;
                self.subject
                    .accept(&snapshot, &tree)
                    .map_err(|refused| CouldNotAct::Failed(format!("commit: {refused:?}")))?;
                self.served = tree;
                self.dirty = false;
                "ok".to_owned()
            }
            // As `jj new` does: refused while there are changes.
            ["checkout", number] => {
                let tree = checkout_tree(number);
                match self.subject.checkout_strict(&tree) {
                    Ok(()) => {
                        self.served = tree;
                        "ok".to_owned()
                    }
                    Err(refused) if refused.code == DIRTY => "refused as dirty".to_owned(),
                    Err(refused) => {
                        return Err(CouldNotAct::Failed(format!("checkout: {refused:?}")));
                    }
                }
            }
            _ => match self.hands.act(&words, Some(marks)) {
                None => panic!("unknown step {step:?}"),
                Some(done) => match done? {
                    Ok(value) => format!("ok {value}"),
                    Err(error) => error.to_string(),
                },
            },
        };
        facts.insert((Aspect::Result, String::new()), result);
        if look {
            self.snapshot("", &mut facts)?;
            self.look(step, marks, &mut facts)?;
        }
        Ok(facts)
    }

    /// Makes the directories above `path` alike on both sides, of which one may
    /// have to make them, and `path` free.
    fn make_alike(&mut self, path: &str) -> io::Result<()> {
        match fs::remove_file(self.subject.join(path)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            done => done?,
        }
        let mut dirs = Vec::new();
        for (end, _) in path.match_indices('/') {
            let dir = self.subject.join(&path[..end]);
            match fs::create_dir(&dir) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                done => done?,
            }
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755))?;
            dirs.push(dir);
        }
        // Also the time of the last access.
        let now = Timespec {
            tv_sec: 0,
            tv_nsec: rustix::fs::UTIME_NOW,
        };
        let times = Timestamps {
            last_access: now,
            last_modification: now,
        };
        for dir in dirs {
            rustix::fs::utimensat(CWD, dir, &times, AtFlags::empty())?;
        }
        Ok(())
    }

    /// Whether what `change` made is at `path`.
    pub fn shows(&self, path: &str, change: &Change) -> bool {
        let node = observe::node(&self.subject.join(path));
        match (node, change) {
            (
                Ok(Node::File { perm, bytes }),
                Change::File {
                    bytes: made,
                    executable,
                },
            ) => bytes == *made && (perm & 0o111 != 0) == *executable,
            (Ok(Node::Symlink { target }), Change::Symlink { target: made }) => target == *made,
            _ => false,
        }
    }

    /// Those of `changes` that the last restart has not put in `lost-*`, see
    /// [`not_set_aside`].
    pub fn lost(&self, changes: &BTreeMap<String, Change>) -> Vec<String> {
        not_set_aside(&self.subject.lost_files(), &self.lost_before, changes)
    }

    /// All that the last restart has put in `lost-*`, see [`newly_set_aside`].
    pub fn set_aside(&self) -> BTreeSet<String> {
        newly_set_aside(&self.subject.lost_files(), &self.lost_before)
    }

    /// The tree with what a snapshot reports now, the snapshot, and what is at
    /// `paths` and below. `None` if there is nothing at one of them.
    pub fn there(&mut self, paths: [&str; 2]) -> Result<Option<There>, CouldNotAct> {
        let snapshot = self
            .subject
            .snapshot_full()
            .map_err(|refused| CouldNotAct::Failed(format!("snapshot: {refused:?}")))?;
        let then = self.subject.applied(&snapshot);
        let mut there = BTreeMap::new();
        for path in paths {
            let at = self.subject.join(path);
            let Some(node) = present(observe::node(&at))? else {
                return Ok(None);
            };
            if matches!(node, Node::Dir { .. }) {
                let below = observe::walk(&at)?;
                there.extend(
                    below
                        .into_iter()
                        .map(|(name, node)| (format!("{path}/{name}"), node)),
                );
            }
            there.insert(path.to_owned(), node);
        }
        Ok(Some((snapshot, then, there)))
    }

    /// Takes a snapshot; `prefix` tells its facts from another's of the same
    /// step.
    fn snapshot(
        &mut self,
        prefix: &str,
        facts: &mut Facts,
    ) -> Result<(Snapshot, Tree), CouldNotAct> {
        let snapshot = self
            .subject
            .snapshot_full()
            .map_err(|refused| CouldNotAct::Failed(format!("snapshot: {refused:?}")))?;
        let tree = self.subject.applied(&snapshot);
        let mut fact = |aspect, path: &str, value| {
            facts.insert((aspect, format!("{prefix}{path}")), value);
        };
        fact(
            Aspect::SnapshotBase,
            "",
            snapshot.base_root.escape_ascii().to_string(),
        );
        for (path, change) in &snapshot.changes {
            let change = match change {
                Change::File { bytes, executable } => file(bytes, *executable),
                other => format!("{other:?}"),
            };
            fact(Aspect::SnapshotChange, path, change);
        }
        for (path, entry) in tree.entries() {
            let entry = match entry {
                Entry::File { bytes, executable } => file(bytes, *executable),
                other => format!("{other:?}"),
            };
            fact(Aspect::SnapshotTree, path, entry);
        }

        // A change announces itself before the call that made it returns, but
        // the notice and the snapshot's answer can come in either order.
        let moved = snapshot.generation > self.generation;
        let noticed = self.subject.take_dirty_notices() > 0;
        let announced = noticed || (moved && self.subject.wait_dirty(NOTICE));
        fact(
            Aspect::Dirty,
            "",
            format!("changed: {moved}, announced: {announced}"),
        );
        self.generation = snapshot.generation;
        self.dirty = !snapshot.changes.is_empty();
        Ok((snapshot, tree))
    }

    fn look(&mut self, step: &str, marks: &Marks, facts: &mut Facts) -> Result<(), CouldNotAct> {
        let root = self.subject.path().to_owned();
        self.nodes = observe::walk(&root)?;
        let mut identities = HashMap::new();
        // The root shows its own attributes, under the empty path.
        for path in std::iter::once("").chain(self.nodes.keys().map(String::as_str)) {
            let metadata = fs::symlink_metadata(root.join(path))?;
            let mut fact = |aspect, value| facts.insert((aspect, path.to_owned()), value);
            fact(Aspect::Kind, format!("{:?}", metadata.file_type()));
            fact(Aspect::Mode, format!("{:04o}", metadata.mode() & 0o7777));
            fact(
                Aspect::Owner,
                format!("{}:{}", metadata.uid(), metadata.gid()),
            );
            fact(Aspect::Size, metadata.size().to_string());
            fact(Aspect::LinkCount, metadata.nlink().to_string());
            fact(Aspect::Times, times(&metadata, marks));
            match self.nodes.get(path) {
                Some(Node::File { bytes, .. }) => {
                    fact(Aspect::Content, digest(bytes));
                }
                Some(Node::Symlink { target }) => {
                    fact(Aspect::Content, target.clone());
                }
                Some(Node::Dir { .. }) | None => {}
            }
            let name = identities.entry(metadata.ino()).or_insert_with(|| {
                self.identities
                    .get(&metadata.ino())
                    .cloned()
                    .unwrap_or_else(|| format!("first seen at {path:?} after {step:?}"))
            });
            fact(Aspect::Identity, name.clone());
        }
        let dirs = (self.nodes.iter())
            .filter(|(_, node)| matches!(node, Node::Dir { .. }))
            .map(|(path, _)| path.as_str());
        for path in std::iter::once("").chain(dirs) {
            for (dot, number) in observe::dots(&root.join(path))? {
                let name = identities
                    .get(&number)
                    .map_or("nothing in sight", |name| name);
                facts.insert((Aspect::Identity, format!("{path}/{dot}")), name.to_owned());
            }
        }
        self.identities = identities;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_nothing_at_a_path_is_no_error() {
        let of = |kind: io::ErrorKind| present(Err(kind.into()));
        assert!(matches!(of(io::ErrorKind::NotFound), Ok(None)));
        assert!(matches!(of(io::ErrorKind::NotADirectory), Ok(None)));
        assert!(of(io::ErrorKind::PermissionDenied).is_err());
        assert!(present(Err(io::Error::from_raw_os_error(libc::EIO))).is_err());
    }

    #[test]
    fn only_what_this_restart_set_aside_under_its_path_counts() {
        let origins = "overlay/1\tat\ta/f\nsymlink\tb/l\ttarget\t0\n";
        let files = |lost: &str| {
            BTreeMap::from([
                (Path::new(lost).join("origins"), origins.into()),
                (Path::new(lost).join("overlay/1"), b"bytes".to_vec()),
                (Path::new(lost).join("overlay/2"), b"other".to_vec()),
            ])
        };
        let new = files("lost-2");
        let missing = |changes: [(&str, Change); 1], before: &BTreeSet<PathBuf>| {
            let changes = changes.map(|(path, change)| (path.to_owned(), change));
            !not_set_aside(&new, before, &BTreeMap::from(changes)).is_empty()
        };
        let none = BTreeSet::new();
        assert!(!missing([("a/f", Change::file("bytes"))], &none));
        assert!(!missing([("b/l", Change::symlink("target"))], &none));
        // The bytes of another file, or under another path.
        assert!(missing([("a/f", Change::file("other"))], &none));
        assert!(missing([("c", Change::file("bytes"))], &none));
        assert!(missing([("b/l", Change::symlink("overlay/1"))], &none));
        assert!(missing([("c", Change::symlink("target"))], &none));
        // From an earlier restart.
        let old: BTreeSet<_> = new.keys().cloned().collect();
        assert!(missing([("a/f", Change::file("bytes"))], &old));
        assert!(missing([("b/l", Change::symlink("target"))], &old));
        // Only the `origins` at the top of a `lost-*` names paths.
        let nested = BTreeMap::from([
            (PathBuf::from("lost-2/overlay/origins"), origins.into()),
            (PathBuf::from("lost-2/overlay/overlay/1"), b"bytes".to_vec()),
        ]);
        let changes = BTreeMap::from([("a/f".to_owned(), Change::file("bytes"))]);
        assert_eq!(not_set_aside(&nested, &none, &changes), ["a/f"]);
    }

    #[test]
    fn all_that_this_restart_set_aside_is_named() {
        let origins = "overlay/1\tat\ta/f\nsymlink\tb/l\ttarget\t0\noverlay/3\tat\ta/f\n";
        let file = |path: &str, bytes: &str| (PathBuf::from(path), Vec::from(bytes));
        let files = BTreeMap::from([
            file("lost-1/origins", "overlay/1\tat\told\n"),
            file("lost-1/overlay/1", "bytes"),
            file("lost-2/manifest", "root-tree\t1\n"),
            file("lost-2/origins", origins),
            file("lost-2/overlay/1", "bytes"),
            file("lost-2/overlay/2", "no origin"),
            file("lost-2/overlay/3", "a second one"),
            file("lost-2/overlay/4", "target"),
            file("lost-2/overlay/5", "target"),
            // Below the top, these names are those of content like any other.
            file("lost-2/overlay/manifest", "payload"),
            file("lost-2/overlay/origins", "overlay/1\tat\telsewhere\n"),
        ]);
        let before = files.keys().filter(|path| path.starts_with("lost-1"));
        let found = newly_set_aside(&files, &before.cloned().collect());
        let expected = [
            "a/f",
            "b/l",
            "lost-2/overlay/2",
            "lost-2/overlay/3",
            "lost-2/overlay/5",
            "lost-2/overlay/manifest",
            "lost-2/overlay/origins",
        ];
        assert_eq!(found, expected.map(str::to_owned).into());
    }

    /// A replayed trace may make any symlink and go through it later. No step
    /// reaches what is outside the mount that way; steps on the symlink
    /// itself, and through one that stays inside, still run.
    #[test]
    fn a_looked_up_path_is_not_inherited() {
        let opened = open_path(CWD, "/", OFlags::empty(), ResolveFlags::empty()).unwrap();
        let flags = rustix::io::fcntl_getfd(&opened).unwrap();
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC), "{flags:?}");
    }

    #[test]
    fn a_symlink_does_not_lead_a_step_out() {
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("mnt"), dir.path().join("outside"));
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("f"), "keep").unwrap();
        let mut hands = Hands::new(root.clone());
        let mut run = |step: &str| {
            let words: Vec<&str> = step.split(' ').collect();
            hands.act(&words, None).expect("a step on files")
        };
        let absolute = format!("symlink {} absolute", outside.display());
        for step in [
            absolute.as_str(),
            "symlink ../outside relative",
            "symlink ../outside/f direct",
            "symlink ../outside/new dangling",
            "mkdir sub 0755",
            "symlink sub inside",
            "write inside/x 3 1",
            "stat direct",
            "readlink relative",
        ] {
            let done = run(step);
            assert!(matches!(done, Ok(Ok(_))), "{step}: {done:?}");
        }
        for step in [
            "write absolute/f 3 1",
            "write relative/new 3 1",
            "truncate direct 0",
            "write dangling 3 1",
            "append direct 3 1",
            "read direct",
            "chmod direct 0600",
            "open s0 direct rw",
            "create relative/new 0644",
            "unlink relative/f",
            "rename sub/x relative/x plain",
            "link direct/ other",
            "readdir relative",
        ] {
            let done = run(step);
            assert!(
                matches!(&done, Err(CouldNotAct::Failed(why)) if why.contains("out of the mount")),
                "{step}: {done:?}"
            );
        }
        assert_eq!(fs::read(outside.join("f")).unwrap(), b"keep");
        assert_eq!(observe::listing(&outside).unwrap(), ["f"]);
        // The symlink itself is inside.
        let done = run("unlink direct");
        assert!(matches!(done, Ok(Ok(_))), "{done:?}");
    }

    #[test]
    fn times_are_named_by_the_step_they_fall_into() {
        let at = |seconds| UNIX_EPOCH + Duration::from_secs(seconds);
        let marks = Marks(vec![at(100), at(200), at(300), at(400)]);
        assert_eq!(marks.name(99, 5), "99.000000005");
        assert_eq!(marks.name(-1, 0), "-1.000000000");
        assert_eq!(marks.name(100, 0), "before the first step");
        assert_eq!(marks.name(299, 0), "during step 0");
        assert_eq!(marks.name(300, 0), "during step 1");
        assert_eq!(marks.name(5000, 0), "during step 2");
        assert_eq!(marks.name(1 << 40, 0), format!("{}.000000000", 1_u64 << 40));
    }
}
