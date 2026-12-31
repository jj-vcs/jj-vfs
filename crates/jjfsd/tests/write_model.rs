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

//! A seeded model test of the ignored-file overlay. Random short sequences of
//! creates, writes, renames (files, tracked and untracked directories, across
//! the ignored boundary), unlinks, `.gitignore` edits (in place and by
//! temp-and-rename), snapshots, commits, checkouts and restarts run against a
//! small model of what the mount must show. After every step:
//!
//! * every file the model has is visible with its bytes, or its bytes are in a
//!   `lost-` directory (never silently gone), and nothing else is listed;
//! * a snapshot reports every non-ignored file of the model with its bytes,
//!   reports no ignored one, and reports no committed file as deleted unless
//!   the model removed it.
//!
//! A second family of runs also changes the excludes that jj-daemon's
//! `Settings` carry (the lowest-precedence rules), at random and at every
//! restart, from a random generator of its own, so the sequences of the first
//! family, and the seeds fixed below, stay what they were.
//!
//! With links on (a test of its own, so the fixed seeds keep their sequences),
//! steps also hard-link files: between ignored names only, every name of a
//! linked file shows the same inode, `nlink` and bytes, a linked name (alone
//! or in a directory) moves by rename only where it stays ignored (`EXDEV`
//! elsewhere), and a name
//! that the rules or the tree make visible leaves the link with its bytes.
//!
//! A failure prints its seed and the steps that led to it.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeId;
use jjfsd::control::ChangedEntryKind;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use write_support_dirs::Mount;

/// Excludes files the model switches between (no negations, so a path is
/// ignored when any of the rules of the excludes or a `.gitignore` match).
const EXCLUDES: [&str; 5] = ["", "*.o\n", "t/\n", "*.env\n", "*.o\n*.env\n"];
/// Hard links the link steps made, so a run shows it tested some.
static LINKS_MADE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Whether this is the run on core_vfs, as a module of `on_core`. After a
/// restart it still knows which edits at ignored paths jj tracks. The other
/// jjfsd serves such an edit, where it does, as an ignored file.
const KEEPS_TRACKED: bool = matches!(env!("CARGO_CRATE_NAME").as_bytes(), b"on_core");

const RULES: [&str; 4] = ["", "*.o\n", "t/\n", "*.env\n*.o\n"];
const DIRS: [&str; 4] = ["src", "src2", "t", "u"];
const NAMES: [&str; 3] = ["lib.rs", "y.o", "z.txt"];
const ROOT_FILES: [&str; 3] = ["a.txt", "x.o", "e.env"];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

/// What the model knows about where a file's bytes are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Class {
    /// Unchanged from the base tree.
    Clean,
    /// A changed or new file the snapshot must report, unless it moves into
    /// the overlay first (untracked, unreported and ignored by then).
    Dirty,
    /// A clean file renamed: reported at its new path, unless the new path
    /// is untracked, unreported and ignored by the next snapshot, which moves
    /// the file into the overlay with its current bytes (the old path is
    /// reported as deleted either way).
    Kept,
    /// An ignored file: kept out of snapshots.
    Overlay,
    /// Either of the last two, because the rules were in doubt.
    Either,
}

struct Model {
    seed: u64,
    rng: Rng,
    m: Option<Mount>,
    cas: Arc<FakeCas>,
    /// The committed tree, flat.
    base: BTreeMap<String, Vec<u8>>,
    base_id: TreeId,
    files: BTreeMap<String, (Vec<u8>, Class)>,
    /// Directories that were made ignored (`true`) or maybe so, in doubt
    /// (`false`), and still exist.
    odirs: BTreeMap<String, bool>,
    /// The rules of a `.gitignore` that arrived by rename are unknown until
    /// the next snapshot.
    doubt: bool,
    trees: BTreeMap<String, BTreeMap<String, Vec<u8>>>,
    /// Paths a snapshot reported since the last checkout, which stay tracked:
    /// `None` for a file, the files of the tree for a whole subtree.
    reported: BTreeMap<String, Option<Vec<String>>>,
    /// Paths of edits that a restart must know as tracked: the file came there
    /// with a directory that a snapshot reported, and the rules ignore the
    /// path. Always empty without [`KEEPS_TRACKED`].
    tracked: BTreeSet<String>,
    /// The files that the last snapshot has, since the last checkout or
    /// restart: jj tracks their names, also those whose file has left since.
    /// Always empty without [`KEEPS_TRACKED`].
    in_snapshot: BTreeSet<String>,
    version: u32,
    log: Vec<String>,
    /// The excludes in force, and the generator that changes them; none in
    /// the runs that leave them alone.
    excludes: String,
    excludes_rng: Option<Rng>,
    /// Whether steps hard-link files.
    links: bool,
    /// The names of each linked file (two or more), by group number.
    groups: BTreeMap<u64, BTreeSet<String>>,
    next_group: u64,
}

impl Drop for Model {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("seed {}, steps:\n  {}", self.seed, self.log.join("\n  "));
        }
    }
}

fn matches_rules(rules: &str, path: &str, is_dir: bool) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        let last = index + 1 == parts.len();
        let dir_like = !last || is_dir;
        for rule in rules.lines() {
            let hit = match rule {
                "*.o" => part.ends_with(".o"),
                "*.env" => part.ends_with(".env"),
                "t/" => dir_like && *part == "t",
                _ => false,
            };
            if hit {
                return true;
            }
        }
    }
    false
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

impl Model {
    fn mount(&self) -> &Mount {
        self.m.as_ref().unwrap()
    }

    /// The group `path` is linked in, if any.
    fn group_of(&self, path: &str) -> Option<u64> {
        self.groups
            .iter()
            .find(|(_, names)| names.contains(path))
            .map(|(group, _)| *group)
    }

    /// `path` is no longer a name of a linked file (unlinked, replaced, or
    /// split off with its bytes).
    fn unlink_name(&mut self, path: &str) {
        if let Some(group) = self.group_of(path) {
            let names = self.groups.get_mut(&group).unwrap();
            names.remove(path);
            if names.len() < 2 {
                self.groups.remove(&group);
            }
        }
    }

    /// Every other name linked with `path`.
    fn linked_with(&self, path: &str) -> Vec<String> {
        self.group_of(path)
            .map(|group| {
                self.groups[&group]
                    .iter()
                    .filter(|name| name.as_str() != path)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether `path` is surely ignored where it is now, for a new name
    /// (below a directory made ignored, the model is not sure).
    fn surely_ignored(&self, path: &str) -> bool {
        self.ignored(path, false) == Some(true)
    }

    fn link_file(&mut self) {
        // Mostly from an ignored file, which is what can be linked.
        let hidden: Vec<String> = self
            .files
            .iter()
            .filter(|(_, (_, class))| *class == Class::Overlay)
            .map(|(path, _)| path.clone())
            .collect();
        let from = if !hidden.is_empty() && self.rng.below(4) != 0 {
            hidden[self.rng.below(hidden.len())].clone()
        } else {
            let Some(from) = self.some_file() else { return };
            from
        };
        // Anywhere, or next to the source under a name `*.o` rules ignore.
        let to = if self.rng.below(2) == 0 {
            self.random_path()
        } else {
            let name = self.rng.pick(&["y.o", "w.o", "v.o"]).to_string();
            match parent_of(&from) {
                "" => name,
                dir => format!("{dir}/{name}"),
            }
        };
        if to == from || self.files.contains_key(&to) {
            return;
        }
        self.ensure_dir(parent_of(&to).to_owned().as_str());
        if self.exists(&to) {
            return;
        }
        let (bytes, class) = self.files[&from].clone();
        let surely =
            class == Class::Overlay && self.surely_ignored(&to) && !self.reported_as_file(&to);
        let never = matches!(class, Class::Clean | Class::Dirty | Class::Kept)
            || self.ignored(&to, false) == Some(false)
            || self.reported_as_file(&to);
        self.log.push(format!("link {from} {to}"));
        match self.mount().link(&from, &to) {
            Ok(attr) => {
                if never {
                    self.fail(&format!("link {from} {to} succeeded ({class:?})"));
                }
                let group = match self.group_of(&from) {
                    Some(group) => group,
                    None => {
                        self.next_group += 1;
                        let group = self.next_group;
                        self.groups.insert(group, BTreeSet::from([from.clone()]));
                        group
                    }
                };
                self.groups.get_mut(&group).unwrap().insert(to.clone());
                if attr.nlink as usize != self.groups[&group].len() {
                    self.fail(&format!("link {from} {to}: nlink {}", attr.nlink));
                }
                self.files.insert(to, (bytes, Class::Overlay));
                LINKS_MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Err(error) => {
                if surely {
                    self.fail(&format!("link {from} {to} refused: {error}"));
                }
                if ![libc::EPERM, libc::EEXIST].contains(&error.errno()) {
                    self.fail(&format!("link {from} {to}: unexpected {error}"));
                }
            }
        }
    }

    /// Whether `path` exists in the mount (the helper's `try_ino` panics when
    /// a parent is missing).
    fn exists(&self, path: &str) -> bool {
        let mut at = String::new();
        for part in path.split('/') {
            if !at.is_empty() {
                at.push('/');
            }
            at.push_str(part);
            if self.mount().try_ino(&at).is_err() {
                return false;
            }
        }
        true
    }

    /// Whether bytes that left the mount are still somewhere: empty, in
    /// `lost-`, or committed in the base tree (a moved clean file).
    fn preserved(&self, bytes: &[u8], lost: &[Vec<u8>]) -> bool {
        bytes.is_empty()
            || lost.iter().any(|b| b == bytes)
            || self.base.values().any(|b| b == bytes)
    }

    /// Every name of each linked file is one inode with as many links.
    fn check_links(&self) {
        for names in self.groups.values() {
            let attrs: Vec<(String, core_vfs_reimpl::filesystem::FileAttr)> = names
                .iter()
                .filter(|name| self.exists(name))
                .map(|name| (name.clone(), self.mount().attr(name)))
                .collect();
            if attrs.len() != names.len() {
                self.fail(&format!("linked {names:?}: only {} are there", attrs.len()));
            }
            for (name, attr) in &attrs {
                if attr.ino != attrs[0].1.ino || attr.nlink as usize != names.len() {
                    self.fail(&format!(
                        "linked {names:?}: {name} is inode {} with {} links",
                        attr.ino, attr.nlink
                    ));
                }
            }
        }
    }

    fn fail(&self, what: &str) -> ! {
        panic!("seed {}: {what}", self.seed);
    }

    /// The rules in force: the `.gitignore` text and the excludes.
    fn rules(&self) -> String {
        let gitignore = self
            .files
            .get(".gitignore")
            .map(|(bytes, _)| String::from_utf8_lossy(bytes).into_owned())
            .unwrap_or_default();
        format!("{gitignore}\n{}", self.excludes)
    }

    fn settings(&self) -> jjfsd::settings::Settings {
        jjfsd::settings::Settings {
            excludes: vec![jjfsd::settings::IgnoreFile {
                origin: "excludes".to_owned(),
                content: self.excludes.clone().into_bytes(),
            }],
            jj_lib_version: jjfsd::settings::JJ_LIB_VERSION.to_owned(),
        }
    }

    /// jj-daemon sends other excludes: the entries are re-evaluated at the
    /// next snapshot, new creates follow them at once.
    fn change_excludes(&mut self) {
        let rng = self.excludes_rng.as_mut().unwrap();
        self.excludes = rng.pick(&EXCLUDES).to_string();
        self.log.push(format!("excludes {:?}", self.excludes));
        let settings = self.settings();
        self.mount().handler().apply_settings(&settings).unwrap();
    }

    fn fresh(&mut self, what: &str) -> Vec<u8> {
        self.version += 1;
        format!("{what}-{}", self.version).into_bytes()
    }

    fn build_tree(&mut self, flat: &BTreeMap<String, Vec<u8>>) -> TreeId {
        let mut entries: Vec<TreeEntry> = Vec::new();
        let mut dirs: BTreeMap<String, BTreeMap<String, Vec<u8>>> = BTreeMap::new();
        for (path, bytes) in flat {
            match path.split_once('/') {
                None => entries.push(write_support_dirs::file(path, self.cas.insert_file(bytes))),
                Some((dir, rest)) => {
                    dirs.entry(dir.to_owned())
                        .or_default()
                        .insert(rest.to_owned(), bytes.clone());
                }
            }
        }
        for (dir, sub) in dirs {
            let id = self.build_tree(&sub);
            entries.push(write_support_dirs::tree(&dir, id));
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        let id = self.cas.insert_tree(entries);
        self.trees.insert(format!("{id:?}"), flat.clone());
        id
    }

    /// Whether the new entry `path` would be ignored, `None` in doubt.
    fn ignored(&self, path: &str, is_dir: bool) -> Option<bool> {
        if !is_dir && self.in_snapshot.contains(path) {
            return Some(false);
        }
        self.ignored_by_rules(path, is_dir)
    }

    /// The same for a start, which knows of no snapshot.
    fn ignored_by_rules(&self, path: &str, is_dir: bool) -> Option<bool> {
        if self.base.contains_key(path) {
            return Some(false);
        }
        // Below an ignored directory everything stays ignored until the next
        // snapshot re-evaluates the directory against the rules.
        if self.doubt || self.under_odir(path) {
            return None;
        }
        Some(matches_rules(&self.rules(), path, is_dir))
    }

    fn under_odir(&self, path: &str) -> bool {
        let mut dir = parent_of(path);
        while !dir.is_empty() {
            if self.odirs.contains_key(dir) {
                return true;
            }
            dir = parent_of(dir);
        }
        false
    }

    /// Whether a snapshot reported a file at exactly `path` since the last
    /// checkout: stock jj holds it as tracked until its next snapshot, so a
    /// file made there is never ignored.
    fn reported_as_file(&self, path: &str) -> bool {
        self.reported.get(path) == Some(&None)
    }

    fn class_for_new(&self, path: &str) -> Class {
        if self.reported_as_file(path) {
            return Class::Dirty;
        }
        match self.ignored(path, false) {
            Some(true) => Class::Overlay,
            Some(false) => Class::Dirty,
            None => Class::Either,
        }
    }

    fn ensure_dir(&mut self, dir: &str) {
        if dir.is_empty() || self.exists(dir) {
            return;
        }
        self.ensure_dir(parent_of(dir).to_owned().as_str());
        self.log.push(format!("mkdir {dir}"));
        self.mount().mkdir(dir);
        match self.ignored(dir, true) {
            Some(true) => {
                self.odirs.insert(dir.to_owned(), true);
            }
            None => {
                self.odirs.insert(dir.to_owned(), false);
            }
            Some(false) => {}
        }
    }

    fn random_path(&mut self) -> String {
        if self.rng.below(4) == 0 {
            return self.rng.pick(&ROOT_FILES).to_string();
        }
        format!("{}/{}", self.rng.pick(&DIRS), self.rng.pick(&NAMES))
    }

    fn some_file(&mut self) -> Option<String> {
        let names: Vec<&String> = self.files.keys().filter(|p| *p != ".gitignore").collect();
        if names.is_empty() {
            return None;
        }
        Some(names[self.rng.below(names.len())].clone())
    }

    fn step(&mut self) {
        if let Some(rng) = self.excludes_rng.as_mut()
            && rng.below(100) < 8
        {
            self.change_excludes();
            return;
        }
        let roll = if self.links {
            self.rng.below(120)
        } else {
            self.rng.below(100)
        };
        if roll >= 100 {
            return self.link_file();
        }
        match roll {
            0..=24 => {
                let path = self.random_path();
                if self.files.contains_key(&path) {
                    return;
                }
                self.create_file(path);
            }
            25..=34 => {
                let Some(path) = self.some_file() else { return };
                let bytes = self.fresh("edit");
                self.log
                    .push(format!("write {path} {}", String::from_utf8_lossy(&bytes)));
                self.mount().write(&path, &bytes);
                let class = match self.files[&path].1 {
                    Class::Clean | Class::Kept => {
                        self.note_tracked_edit(&path);
                        Class::Dirty
                    }
                    other => other,
                };
                for other in self.linked_with(&path) {
                    if let Some(file) = self.files.get_mut(&other) {
                        file.0.clone_from(&bytes);
                    }
                }
                self.files.insert(path, (bytes, class));
            }
            35..=41 => {
                let Some(path) = self.some_file() else { return };
                self.log.push(format!("unlink {path}"));
                self.mount().unlink(&path);
                self.files.remove(&path);
                self.unlink_name(&path);
            }
            42..=54 => self.rename_file(),
            55..=62 => self.rename_dir(),
            63..=66 => {
                let dir = self.rng.pick(&DIRS).to_string();
                self.ensure_dir(&dir);
            }
            67..=72 => self.edit_rules(false),
            73..=76 => self.edit_rules(true),
            77..=84 => {
                self.snapshot_and_check();
            }
            85..=90 => self.commit(true),
            91..=94 => self.commit(false),
            _ => self.restart(),
        }
    }

    fn create_file(&mut self, path: String) {
        let bytes = self.fresh("new");
        self.ensure_dir(parent_of(&path).to_owned().as_str());
        self.log
            .push(format!("create {path} {}", String::from_utf8_lossy(&bytes)));
        self.mount().write(&path, &bytes);
        let class = self.class_for_new(&path);
        self.files.insert(path, (bytes, class));
    }

    fn rename_file(&mut self) {
        let Some(from) = self.some_file() else { return };
        let to = self.random_path();
        if to == from {
            return;
        }
        self.rename_file_to(from, to);
    }

    fn rename_file_to(&mut self, from: String, to: String) {
        // Two names of one file: POSIX says the rename does nothing.
        if self.linked_with(&from).contains(&to) {
            return;
        }
        let (bytes, class) = self.files[&from].clone();
        self.ensure_dir(parent_of(&to).to_owned().as_str());
        self.log.push(format!("rename {from} {to}"));
        if self.group_of(&from).is_some() {
            // A name of a linked file moves only to another ignored name;
            // elsewhere the rename fails as across filesystems, changing
            // nothing.
            use core_vfs_reimpl::filesystem::Filesystem as _;
            let m = self.mount();
            let result = m.fs.rename(
                write_support::owner(),
                m.ino(parent_of(&from)),
                from.rsplit('/').next().unwrap().as_ref(),
                m.ino(parent_of(&to)),
                to.rsplit('/').next().unwrap().as_ref(),
                core_vfs_reimpl::types::RenameFlags::new(0),
            );
            match (result, self.ignored(&to, false)) {
                (Ok(()), Some(false)) => self.fail(&format!("linked {from} moved to visible {to}")),
                (Ok(()), _) => {}
                (Err(error), ignored) => {
                    if error.errno() != libc::EXDEV || ignored == Some(true) {
                        self.fail(&format!("rename {from} {to}: {error}"));
                    }
                    self.log.push("  (refused: EXDEV)".to_owned());
                    return;
                }
            }
        } else {
            self.mount().rename(&from, &to);
        }
        self.files.remove(&from);
        // The name it replaces is gone; its own name moves.
        self.unlink_name(&to);
        let linked = self.group_of(&from);
        if let Some(group) = linked {
            let names = self.groups.get_mut(&group).unwrap();
            names.remove(&from);
            names.insert(to.clone());
        }
        let class = match class {
            // A name of a linked file only moves where it is ignored.
            _ if linked.is_some() => Class::Overlay,
            Class::Overlay if self.reported_as_file(&to) => Class::Dirty,
            Class::Overlay => match self.ignored(&to, false) {
                Some(true) => Class::Overlay,
                Some(false) => Class::Dirty,
                None => Class::Either,
            },
            Class::Either if !self.base.contains_key(&to) => Class::Either,
            Class::Clean | Class::Kept => Class::Kept,
            _ => Class::Dirty,
        };
        self.files.insert(to, (bytes, class));
    }

    /// Whether a subtree a snapshot reported above `path` holds a file there:
    /// tracked content that moved with its directory, which stays tracked.
    fn came_with_reported_tree(&self, path: &str) -> bool {
        let mut dir = parent_of(path);
        while !dir.is_empty() {
            if let Some(Some(names)) = self.reported.get(dir)
                && names.iter().any(|name| *name == path[dir.len() + 1..])
            {
                return true;
            }
            dir = parent_of(dir);
        }
        false
    }

    /// The file at `path` is a change. A restart must know that jj tracks it,
    /// if the rules alone would say that it is ignored.
    fn note_tracked_edit(&mut self, path: &str) {
        if KEEPS_TRACKED
            && self.came_with_reported_tree(path)
            && self.ignored_by_rules(path, false) != Some(false)
        {
            self.tracked.insert(path.to_owned());
        }
    }

    fn rename_dir(&mut self) {
        let from = self.rng.pick(&DIRS).to_string();
        let to = self.rng.pick(&DIRS).to_string();
        if from == to || !self.exists(&from) || self.exists(&to) {
            return;
        }
        self.rename_dir_to(from, to);
    }

    fn rename_dir_to(&mut self, from: String, to: String) {
        self.log.push(format!("rename-dir {from} {to}"));
        let prefix = format!("{from}/");
        let holds_links = self
            .groups
            .values()
            .flatten()
            .any(|name| name.starts_with(&prefix));
        if holds_links {
            // A directory holding linked names moves only where each stays
            // ignored; elsewhere the rename fails as across filesystems,
            // changing nothing.
            use core_vfs_reimpl::filesystem::Filesystem as _;
            let m = self.mount();
            let result = m.fs.rename(
                write_support::owner(),
                m.ino(""),
                from.as_ref(),
                m.ino(""),
                to.as_ref(),
                core_vfs_reimpl::types::RenameFlags::new(0),
            );
            if let Err(error) = result {
                if error.errno() != libc::EXDEV {
                    self.fail(&format!("rename-dir {from} {to}: {error}"));
                }
                self.log.push("  (refused: EXDEV)".to_owned());
                return;
            }
        } else {
            self.mount().rename(&from, &to);
        }
        let moved: Vec<String> = self
            .files
            .keys()
            .filter(|p| p.starts_with(&format!("{from}/")))
            .cloned()
            .collect();
        for path in moved {
            let (bytes, class) = self.files.remove(&path).unwrap();
            let new = format!("{to}/{}", &path[from.len() + 1..]);
            if let Some(group) = self.group_of(&path) {
                let names = self.groups.get_mut(&group).unwrap();
                names.remove(&path);
                names.insert(new.clone());
            }
            let class = if class == Class::Overlay && self.base.contains_key(&new) {
                // Hidden until the next snapshot re-evaluates it, then a
                // change.
                Class::Either
            } else {
                class
            };
            self.files.insert(new, (bytes, class));
        }
        if let Some(certain) = self.odirs.remove(&from) {
            self.odirs.insert(to, certain);
        }
    }

    fn edit_rules(&mut self, by_rename: bool) {
        let text = self.rng.pick(&RULES).to_string();
        self.log.push(format!(
            "rules {:?} {}",
            text,
            if by_rename { "by rename" } else { "in place" }
        ));
        if by_rename {
            self.mount().write(".gitignore.tmp", text.as_bytes());
            self.mount().rename(".gitignore.tmp", ".gitignore");
            self.doubt = true;
        } else {
            self.mount().write(".gitignore", text.as_bytes());
        }
        self.files
            .insert(".gitignore".to_owned(), (text.into_bytes(), Class::Dirty));
    }

    /// Takes a snapshot, checks it against the model and returns the tree it
    /// makes when applied to the base, with the snapshot's generation.
    fn snapshot_and_check(&mut self) -> (BTreeMap<String, Vec<u8>>, u64) {
        self.log.push("snapshot".to_owned());
        // The snapshot binds a renamed-in `.gitignore` and re-evaluates the
        // overlay entries against the rules.
        self.doubt = false;
        let rules = self.rules();
        let mut split = Vec::new();
        for (path, (_, class)) in self.files.iter_mut() {
            let tracked = self.base.contains_key(path.as_str());
            let unignored = matches!(class, Class::Overlay | Class::Either)
                && !matches_rules(&rules, path, false);
            if (*class == Class::Either && tracked) || unignored {
                *class = Class::Dirty;
                split.push(path.clone());
            }
        }
        // A visible name of a linked file leaves the link with its bytes.
        for path in split {
            self.unlink_name(&path);
        }
        // A dirty file, or a renamed clean one, that is untracked, never
        // reported and ignored where it is now moves into the overlay, as
        // stock jj leaves it untracked.
        let demoted: Vec<String> = self
            .files
            .iter()
            .filter(|(path, (_, class))| {
                matches!(class, Class::Dirty | Class::Either | Class::Kept)
                    && path.as_str() != ".gitignore"
                    && !self.base.contains_key(path.as_str())
                    && !self.reported_as_file(path)
                    && !(if KEEPS_TRACKED {
                        self.in_snapshot.contains(path.as_str())
                    } else {
                        self.came_with_reported_tree(path)
                    })
                    && matches_rules(&rules, path, false)
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in demoted {
            if let Some((_, class)) = self.files.get_mut(&path) {
                *class = Class::Overlay;
            }
        }
        // The walk also sees the edits that a later rule ignores.
        let edited: Vec<String> = self
            .files
            .iter()
            .filter(|(path, (_, class))| {
                *class == Class::Dirty && matches_rules(&rules, path, false)
            })
            .map(|(path, _)| path.clone())
            .collect();
        for path in edited {
            self.note_tracked_edit(&path);
        }
        // A directory that no rule ignores any more keeps its record while
        // ignored files are below it.
        let files = &self.files;
        self.odirs.retain(|dir, _| {
            matches_rules(&rules, dir, true)
                || files.iter().any(|(p, (_, c))| {
                    matches!(c, Class::Overlay | Class::Either) && p.starts_with(&format!("{dir}/"))
                })
        });
        let outcome = self.mount().handler().snapshot().unwrap();
        let mut flat = self.base.clone();
        for entry in &outcome.entries {
            let path = &entry.repo_path;
            let below = format!("{path}/");
            self.reported
                .retain(|reported, _| reported != path && !reported.starts_with(&below));
            match &entry.kind {
                ChangedEntryKind::File { .. } => {
                    self.reported.insert(path.clone(), None);
                }
                ChangedEntryKind::Tree { tree_id } => {
                    let names = self.trees[&format!("{tree_id:?}")]
                        .keys()
                        .cloned()
                        .collect();
                    self.reported.insert(path.clone(), Some(names));
                }
                _ => {}
            }
            match &entry.kind {
                ChangedEntryKind::File { file_id, .. } => {
                    let Some((bytes, _)) = self.files.get(path) else {
                        self.fail(&format!("snapshot reports {path}, which the model lacks"));
                    };
                    if *file_id != self.cas.insert_file(bytes) {
                        self.fail(&format!("snapshot uploads other bytes for {path}"));
                    }
                    flat.insert(path.clone(), bytes.clone());
                }
                ChangedEntryKind::Deleted => {
                    let below = format!("{path}/");
                    flat.retain(|name, _| name != path && !name.starts_with(&below));
                }
                ChangedEntryKind::Tree { tree_id } => {
                    let below = format!("{path}/");
                    flat.retain(|name, _| name != path && !name.starts_with(&below));
                    let sub = self.trees[&format!("{tree_id:?}")].clone();
                    for (name, bytes) in sub {
                        flat.insert(format!("{path}/{name}"), bytes);
                    }
                }
                ChangedEntryKind::Symlink { .. } => self.fail("unexpected symlink entry"),
            }
        }
        let files = &self.files;
        self.tracked
            .retain(|path| matches!(files.get(path), Some((_, Class::Dirty))));
        for (path, (bytes, class)) in &self.files {
            let got = flat.get(path);
            match class {
                Class::Clean | Class::Dirty | Class::Kept if got != Some(bytes) => {
                    self.fail(&format!(
                        "{path} ({class:?}) is not in the snapshot: {got:?}"
                    ));
                }
                Class::Overlay if got.is_some() => {
                    self.fail(&format!("ignored {path} is in the snapshot"));
                }
                _ => {}
            }
        }
        for path in flat.keys() {
            if !self.files.contains_key(path) {
                self.fail(&format!(
                    "the snapshot keeps {path}, which the model removed"
                ));
            }
        }
        if KEEPS_TRACKED {
            self.in_snapshot = flat.keys().cloned().collect();
        }
        (flat, outcome.snapshot_gen)
    }

    /// A snapshot, then what jj-daemon does with it: a commit of the
    /// snapshot (`same_tree`) or a switch to another tree.
    fn commit(&mut self, same_tree: bool) {
        let (flat, generation) = self.snapshot_and_check();
        let committed = flat.clone();
        let next = if same_tree {
            flat
        } else {
            let mut next = BTreeMap::new();
            let text = self.rng.pick(&RULES).to_string();
            next.insert(".gitignore".to_owned(), text.into_bytes());
            for _ in 0..self.rng.below(5) {
                let path = self.random_path();
                let bytes = self.fresh("tree");
                next.insert(path, bytes);
            }
            next
        };
        self.log
            .push(format!("checkout {:?}", next.keys().collect::<Vec<_>>()));
        let id = self.build_tree(&next);
        self.mount()
            .handler()
            .checkout(&id, Some(generation))
            .unwrap();
        // What was committed or replaced is now the tree's; ignored files stay,
        // and one whose path the tree has shows its own bytes as a change.
        let mut files = BTreeMap::new();
        for (path, bytes) in &next {
            files.insert(path.clone(), (bytes.clone(), Class::Clean));
        }
        // Linked files every hidden name of which the tree tracks now: one
        // name keeps the bytes as a change, or they are in lost-.
        let all_tracked: Vec<(Vec<String>, Vec<u8>)> = self
            .groups
            .values()
            .filter(|names| names.iter().all(|name| next.contains_key(name)))
            .filter_map(|names| {
                let first = names.iter().next()?;
                Some((
                    names.iter().cloned().collect(),
                    self.files.get(first)?.0.clone(),
                ))
            })
            .collect();
        let mut gone = Vec::new();
        for (path, (bytes, class)) in &self.files {
            let hidden = matches!(class, Class::Overlay)
                || (*class == Class::Either && !committed.contains_key(path));
            if !hidden {
                gone.push(path.clone());
                continue;
            }
            if !next.contains_key(path) {
                files.insert(path.clone(), (bytes.clone(), Class::Overlay));
            } else if self.group_of(path).is_some() {
                // A name of a linked file: the tree wins there, and the
                // other names keep the bytes, unless every name is tracked
                // now, when the last one keeps them as a change (or they go
                // to lost-). Which one is last is the checkout's order: read.
                gone.push(path.clone());
                if self.mount().read(path) == *bytes {
                    files.insert(path.clone(), (bytes.clone(), Class::Dirty));
                }
            } else {
                files.insert(path.clone(), (bytes.clone(), Class::Dirty));
            }
        }
        let lost = lost_bytes(self.mount());
        for (names, bytes) in all_tracked {
            let kept = names.iter().any(|name| {
                files
                    .get(name)
                    .is_some_and(|(b, c)| *c == Class::Dirty && *b == bytes)
            });
            if !kept && !self.preserved(&bytes, &lost) {
                self.fail(&format!(
                    "the bytes of linked {names:?} are gone after a checkout"
                ));
            }
        }
        // A name the tree took leaves its link; so does a name no longer
        // hidden (committed, it is the tree's now).
        for path in gone {
            self.unlink_name(&path);
        }
        // A group left with names that are all visible, or one, is no link.
        let groups: Vec<u64> = self.groups.keys().copied().collect();
        for group in groups {
            let names: Vec<String> = self.groups[&group].iter().cloned().collect();
            let keep: BTreeSet<String> = names
                .into_iter()
                .filter(|name| files.get(name).is_some_and(|(_, c)| *c == Class::Overlay))
                .collect();
            if keep.len() < 2 {
                self.groups.remove(&group);
            } else {
                self.groups.insert(group, keep);
            }
        }
        self.files = files;
        self.base = next;
        self.base_id = id;
        self.doubt = true;
        self.reported.clear();
        self.in_snapshot.clear();
        self.tracked.clear();
    }

    fn restart(&mut self) {
        self.log.push("restart".to_owned());
        let id = self.base_id.clone();
        let m = self.m.take().unwrap().restart(id);
        m.env.overlay.set_compaction_slack(2);
        self.m = Some(m);
        // The new attach brings its settings before anything is served, and
        // they may differ from the last run's.
        if let Some(rng) = self.excludes_rng.as_mut()
            && rng.below(2) == 0
        {
            self.excludes = rng.pick(&EXCLUDES).to_string();
            self.log
                .push(format!("excludes at restart {:?}", self.excludes));
        }
        if self.excludes_rng.is_some() {
            let settings = self.settings();
            self.mount().handler().apply_settings(&settings).unwrap();
        }
        let mut files = BTreeMap::new();
        for (path, bytes) in &self.base {
            files.insert(path.clone(), (bytes.clone(), Class::Clean));
        }
        // Looking up every path hydrates the directories above it, which is
        // when entries the tree cannot show are set aside.
        let old = std::mem::take(&mut self.files);
        let seen: BTreeSet<String> = old.keys().filter(|p| self.exists(p)).cloned().collect();
        let lost = lost_bytes(self.mount());
        let linked: BTreeMap<String, Vec<String>> = old
            .keys()
            .map(|path| (path.clone(), self.linked_with(path)))
            .filter(|(_, others)| !others.is_empty())
            .collect();
        for (path, (bytes, class)) in old {
            if class == Class::Clean {
                continue;
            }
            let hidden_class = matches!(class, Class::Overlay | Class::Either);
            let tracked = self.base.contains_key(&path);
            let persistence = if hidden_class && !tracked {
                self.parents_persist(&path)
            } else {
                Some(false)
            };
            let visible = seen.contains(&path);
            let others = linked.get(&path).cloned().unwrap_or_default();
            if visible
                && hidden_class
                && tracked
                && !others.is_empty()
                && self.mount().read(&path) != bytes
            {
                // A name of a linked file whose path the tree tracks now: the
                // tree wins there; the bytes are another name's (hidden, or a
                // change where every name is tracked), or in lost-.
                if !self.preserved(&bytes, &lost)
                    && !others
                        .iter()
                        .any(|other| seen.contains(other) && self.mount().read(other) == bytes)
                {
                    self.fail(&format!("linked {path} lost its bytes at a restart"));
                }
                self.unlink_name(&path);
            } else if visible && hidden_class && tracked && self.mount().read(&path) == bytes {
                // The tree tracks the path now: the ignored bytes show as a
                // change to the tracked file.
                files.insert(path, (bytes, Class::Dirty));
            } else if visible && hidden_class && !tracked && persistence.is_some() {
                files.insert(path, (bytes, Class::Overlay));
            } else if visible && class == Class::Dirty && self.mount().read(&path) == bytes {
                // A file a snapshot reported after a rule edit keeps its index
                // record until a checkout retires it, so a restart before
                // that brings it back in place: as an overlay entry, or as a
                // change to the file the tree tracks now.
                // Or, if it only counts as a change because jj tracks the path,
                // as that change.
                let class = if tracked || self.tracked.contains(&path) {
                    Class::Dirty
                } else {
                    Class::Overlay
                };
                files.insert(path, (bytes, class));
            } else if !others.is_empty() && persistence.is_some() && class == Class::Overlay {
                self.fail(&format!("linked {path} was not restored"));
            } else if persistence == Some(true) && class == Class::Overlay {
                self.fail(&format!("ignored {path} was not restored"));
            } else if class == Class::Dirty
                && let Some(at) = self.find_in_mount(&bytes, &files)
            {
                // A file that stopped being an overlay entry (a snapshot
                // promoted it, or a checkout tracked its path) keeps its index
                // record, at the path it had at that moment, until a checkout
                // retires it. Later renames do not move the record and later
                // writes go to the same bytes, so a restart brings the file
                // back at the record's path with its latest bytes, as an
                // overlay entry or as a change to the tracked file there.
                let tracked_there = self.base.contains_key(&at);
                let class = if tracked_there {
                    Class::Dirty
                } else {
                    Class::Overlay
                };
                files.insert(at, (bytes, class));
            } else if !self.preserved(&bytes, &lost) {
                self.fail(&format!(
                    "{path} ({class:?}) is gone after a restart, not in lost-"
                ));
            }
        }
        self.files = files;
        // A link keeps the names that came back hidden.
        let groups: Vec<u64> = self.groups.keys().copied().collect();
        for group in groups {
            let keep: BTreeSet<String> = self.groups[&group]
                .iter()
                .filter(|name| {
                    self.files
                        .get(name.as_str())
                        .is_some_and(|(_, c)| *c == Class::Overlay)
                })
                .cloned()
                .collect();
            if keep.len() < 2 {
                self.groups.remove(&group);
            } else {
                self.groups.insert(group, keep);
            }
        }
        self.reported.clear();
        self.in_snapshot.clear();
        let files = &self.files;
        self.tracked
            .retain(|path| matches!(files.get(path), Some((_, Class::Dirty))));
        for path in &self.tracked {
            self.reported.insert(path.clone(), None);
        }
        let odirs = std::mem::take(&mut self.odirs);
        self.odirs = odirs.into_iter().filter(|(d, _)| self.exists(d)).collect();
        self.doubt = false;
    }

    /// The path of a file of the mount that holds `bytes` and is neither
    /// clean nor already accounted for in `known`.
    fn find_in_mount(
        &self,
        bytes: &[u8],
        known: &BTreeMap<String, (Vec<u8>, Class)>,
    ) -> Option<String> {
        for dir in std::iter::once("").chain(DIRS) {
            if !dir.is_empty() && !self.exists(dir) {
                continue;
            }
            for name in self.mount().list(dir) {
                let path = if dir.is_empty() {
                    name
                } else {
                    format!("{dir}/{name}")
                };
                if DIRS.contains(&path.as_str()) {
                    continue;
                }
                let clean_there = self.base.get(&path).is_some_and(|b| b == bytes);
                let taken = known.get(&path).is_some_and(|(_, c)| *c != Class::Clean);
                if !clean_there && !taken && self.mount().read(&path) == bytes {
                    return Some(path);
                }
            }
        }
        None
    }

    /// Whether the index brings back a file in `path`: unless the tree has a
    /// file where one of its directories would be (then it is set aside).
    fn parents_persist(&self, path: &str) -> Option<bool> {
        let mut dir = parent_of(path);
        while !dir.is_empty() {
            if self.base.contains_key(dir) {
                return None;
            }
            dir = parent_of(dir);
        }
        Some(true)
    }

    fn check_visible(&mut self) {
        let lost = lost_bytes(self.mount());
        let mut gone = Vec::new();
        for (path, (bytes, class)) in &self.files {
            let visible = self.exists(path);
            if visible {
                let got = self.mount().read(path);
                if got != *bytes {
                    self.fail(&format!(
                        "{path} reads {:?}, not {:?}",
                        String::from_utf8_lossy(&got),
                        String::from_utf8_lossy(bytes)
                    ));
                }
            } else if *class == Class::Clean || !self.preserved(bytes, &lost) {
                self.fail(&format!(
                    "{path} ({class:?}) vanished and its bytes are not in lost-"
                ));
            } else {
                gone.push(path.clone());
            }
        }
        for path in gone {
            self.files.remove(&path);
            self.unlink_name(&path);
        }
        self.check_links();
        for dir in std::iter::once("").chain(DIRS) {
            if !dir.is_empty() && !self.exists(dir) {
                continue;
            }
            for name in self.mount().list(dir) {
                let path = if dir.is_empty() {
                    name.clone()
                } else {
                    format!("{dir}/{name}")
                };
                if !self.files.contains_key(&path) && !DIRS.contains(&path.as_str()) {
                    self.fail(&format!("the mount lists {path}, which the model lacks"));
                }
            }
        }
    }
}

fn lost_bytes(m: &Mount) -> Vec<Vec<u8>> {
    fn walk(dir: &std::path::Path, out: &mut Vec<Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(m.env.state_dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("lost-")
        {
            walk(&path, &mut out);
        }
    }
    out
}

fn run(seed: u64, steps: usize) {
    run_with(seed, steps, false, false);
}

fn run_with(seed: u64, steps: usize, change_excludes: bool, links: bool) {
    let mut model = start(seed, None, change_excludes, links);
    for _ in 0..steps {
        model.step();
        model.check_visible();
    }
    model.snapshot_and_check();
    model.check_visible();
}

/// A mounted model. Its root `.gitignore` has `rules`, or what the seed picks.
fn start(seed: u64, rules: Option<&str>, change_excludes: bool, links: bool) -> Model {
    let cas = Arc::new(FakeCas::new());
    let mut model = Model {
        seed,
        rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
        m: None,
        cas: cas.clone(),
        base: BTreeMap::new(),
        base_id: TreeId::new(vec![]),
        files: BTreeMap::new(),
        odirs: BTreeMap::new(),
        doubt: false,
        trees: BTreeMap::new(),
        reported: BTreeMap::new(),
        tracked: BTreeSet::new(),
        in_snapshot: BTreeSet::new(),
        version: 0,
        log: Vec::new(),
        excludes: String::new(),
        excludes_rng: change_excludes
            .then(|| Rng(seed.wrapping_mul(0xD6E8_FEB8_6659_FD93) ^ 0x5851_F42D_4C95_7F2D | 1)),
        links,
        groups: BTreeMap::new(),
        next_group: 0,
    };
    let picked = RULES[model.rng.below(RULES.len())];
    let rules = rules.unwrap_or(picked);
    let mut base = BTreeMap::new();
    base.insert(".gitignore".to_owned(), rules.as_bytes().to_vec());
    base.insert("a.txt".to_owned(), b"alpha".to_vec());
    base.insert("src/lib.rs".to_owned(), b"lib".to_vec());
    let id = model.build_tree(&base);
    let mount = Mount::new(cas, id.clone());
    // Compact often, so the sequences exercise it.
    mount.env.overlay.set_compaction_slack(2);
    if let Some(rng) = model.excludes_rng.as_mut() {
        model.excludes = rng.pick(&EXCLUDES).to_string();
        mount.handler().apply_settings(&model.settings()).unwrap();
    }
    model.m = Some(mount);
    model.base_id = id;
    for (path, bytes) in &base {
        model
            .files
            .insert(path.clone(), (bytes.clone(), Class::Clean));
    }
    model.base = base;
    model
}

/// An editor saves a file in a directory that a snapshot has reported at an
/// ignored name: it moves the old one to a backup and creates a new one. With
/// no snapshot in between the new file is a change on core_vfs, as the model
/// says by [`Model::in_snapshot`]; a snapshot in between frees the name.
fn backup_save(snapshot_between: bool) {
    let mut model = start(1, Some("t/\n"), false, false);
    model.rename_dir_to("src".to_owned(), "t".to_owned());
    model.snapshot_and_check();
    model.rename_file_to("t/lib.rs".to_owned(), "t/z.txt".to_owned());
    if snapshot_between {
        model.snapshot_and_check();
    }
    model.create_file("t/lib.rs".to_owned());
    let expected = if KEEPS_TRACKED && !snapshot_between {
        Class::Dirty
    } else {
        Class::Overlay
    };
    assert_eq!(model.files["t/lib.rs"].1, expected);
    model.check_visible();
    model.snapshot_and_check();
    model.restart();
    model.check_visible();
    model.snapshot_and_check();
}

#[test]
fn a_backup_save_in_a_moved_ignored_directory() {
    backup_save(false);
}

#[test]
fn a_backup_save_with_a_snapshot_in_between() {
    backup_save(true);
}

#[test]
fn random_sequences_never_lose_hide_or_upload_wrongly() {
    let first: u64 = std::env::var("MODEL_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let count: u64 = std::env::var("MODEL_COUNT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    // Every seed runs, so one run reports all the failing ones.
    let mut failed = Vec::new();
    for seed in first..first + count {
        if std::panic::catch_unwind(|| run(seed, 25)).is_err() {
            failed.push(seed);
        }
    }
    assert!(failed.is_empty(), "failing seeds: {failed:?}");
}

#[test]
fn random_sequences_with_changing_excludes_never_lose_hide_or_upload_wrongly() {
    let first: u64 = std::env::var("MODEL_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let count: u64 = std::env::var("MODEL_COUNT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let mut failed = Vec::new();
    for seed in first..first + count {
        if std::panic::catch_unwind(|| run_with(seed, 25, true, false)).is_err() {
            failed.push(seed);
        }
    }
    assert!(failed.is_empty(), "failing seeds: {failed:?}");
}

#[test]
fn random_sequences_with_hard_links_never_lose_hide_or_upload_wrongly() {
    let first: u64 = std::env::var("MODEL_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let count: u64 = std::env::var("MODEL_COUNT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
    let mut failed = Vec::new();
    for seed in first..first + count {
        if std::panic::catch_unwind(|| run_with(seed, 25, false, true)).is_err() {
            failed.push(seed);
        }
    }
    assert!(failed.is_empty(), "failing seeds: {failed:?}");
    let made = LINKS_MADE.load(std::sync::atomic::Ordering::Relaxed);
    eprintln!("{made} hard links made");
    assert!(count < 50 || made > 0, "no link step ever made a link");
}

/// Seeds that once failed, kept as fixed regressions. The restore ones lost
/// ignored files under a directory a checkout kept; the upload ones made a
/// directory over a tracked one upload its ignored files; the unlinked ones
/// kept the record of an ignored file unlinked at a name its renamed tracked
/// directory's tree has, so it came back after a restart (seed 160897 also
/// makes such a file again before the next snapshot, which on core_vfs is a
/// change of the tracked one); the restored one
/// took a restored file that had become visible for a tree entry; the moved
/// ones kept a dirty file that a rename or rule made ignored in the snapshot;
macro_rules! fixed_seeds {
    ($($name:ident: $seed:expr,)*) => {
        $(
            #[test]
            fn $name() {
                run($seed, 25);
            }
        )*
    };
}

fixed_seeds! {
    seed_21307_restore: 21307,
    seed_47124_restore: 47124,
    seed_58709_restore: 58709,
    seed_1015059_restore: 1015059,
    seed_29343_upload: 29343,
    seed_1012842_upload: 1012842,
    seed_101914_deleted_by_ignored: 101914,
    seed_103388_deleted_by_ignored: 103388,
    seed_108019_deleted_by_ignored: 108019,
    seed_113167_deleted_by_ignored: 113167,
    seed_115127_deleted_by_ignored: 115127,
    seed_116010_deleted_by_ignored: 116010,
    seed_116668_deleted_by_ignored: 116668,
    seed_160897_deleted_by_ignored: 160897,
    seed_1017230_unlinked_at_a_tracked_name: 1017230,
    seed_3003454_unlinked_at_a_tracked_name: 3003454,
    seed_9023788_restored_is_not_a_tree_entry: 9023788,
    seed_6_moved_into_the_overlay: 6,
    seed_11_moved_into_the_overlay: 11,
}

/// Seed 1981 once expected a file in the commit that was made at a name whose
/// deletion was reported, and that a rule then ignored. On core_vfs only, whose
/// model has the files of the last snapshot ([`Model::in_snapshot`]).
#[test]
fn seed_1981_made_at_a_freed_name() {
    if KEEPS_TRACKED {
        run(1981, 25);
    }
}

/// Seeds of the run with hard links that once failed: a refused rename (or
/// exchange, or a directory rename) of a linked name lost the target, or
/// carried a linked name onto a visible path. The last one makes no link: after
/// a restart, an edit in a moved directory that the rules ignore was no change.
macro_rules! fixed_link_seeds {
    ($($name:ident: $seed:expr,)*) => {
        $(
            #[test]
            fn $name() {
                run_with($seed, 25, false, true);
            }
        )*
    };
}

fixed_link_seeds! {
    seed_17020552_refused_rename_kept_the_target: 17020552,
    seed_17025443_refused_rename_kept_the_target: 17025443,
    seed_17036586_refused_rename_kept_the_target: 17036586,
    seed_17038837_refused_rename_kept_the_target: 17038837,
    seed_4066_edit_in_a_moved_directory_is_still_a_change: 4066,
}
