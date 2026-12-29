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

//! State directories that the default jjfsd has left, recorded. Whoever
//! upgrades has one, so it must still be served when no program makes such
//! directories any more.
//!
//! * Each file in `state_directories` holds one. `== state` is the directory
//!   itself, `== shown` what the default jjfsd shows on it, and `== set aside`
//!   the files that are in `lost-*` once it has started.
//! * **Text, not a copy of the directory:** a repository keeps no times, no
//!   empty directories and hardly any modes. An entry is its kind (`d`, `f` or
//!   `l`), its mode, its number of links, its time in seconds or `-` if that is
//!   another one each time, and its path. The lines of a file follow: `|` for
//!   one that ends with a newline, `+` for one that does not, and `*<byte in
//!   hex> <count>` for many times the same byte.
//! * **Nothing of the machine is in them.** The state directory has no user, no
//!   inode number and no absolute path. What depends on the moment is replaced:
//!   the numbers of the runs in the names of files, the seconds of `lost-*`,
//!   and the times in `clean-times`, in their order.
//! * **How they are made:** [`CASES`] says it. While there is a default jjfsd,
//!   [`the_default_jjfsd_still_leaves_these`] makes them again and compares.
//!   With `JJFSD_RECORD_STATE_DIRECTORIES=1` it writes them.
//! * **Three are not pure recordings:** they are changed by hand after the
//!   default jjfsd has ended. `lent` gets the marker, `index-version-1` an
//!   index in the older format, and `index-cut-off` loses the end of its index.
//! * The tree has made-up ids that are written down here, as `clean-times`
//!   holds them.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::fs::File;
use std::os::unix::fs::FileExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use jjfsd_proto::v1alpha::FileEntry;
use jjfsd_proto::v1alpha::SymlinkEntry;
use jjfsd_proto::v1alpha::TreeEntry;
use jjfsd_proto::v1alpha::TreeRef;
use jjfsd_proto::v1alpha::tree_entry::Kind;

use crate::fixture::Tree;
use crate::jjfsd_guard::Jjfsd;
use crate::snapshots::attached;
use crate::snapshots::excluding;
use crate::snapshots::snapshot;
use crate::state_directory::expect_refused;
use crate::subject::Place;
use crate::subject::Server;
use crate::subject::Which;
use crate::subject::can_mount;
use crate::subject::contents;
use crate::subject::end_default;
use crate::subject::stop;
use crate::writable;
use crate::writing::kill;

/// Files get times from here on, in the order in which they are made.
const FILES_FROM: u64 = 1_600_000_000;
/// Stands for the time of the recording.
const RECORDED_AT: u64 = 1_700_000_000;

struct Case {
    name: &'static str,
    /// What happened, for the head of the file.
    how: &'static str,
    make: fn(&mut Work),
    /// What a read-only mount says when it refuses the directory. `None` if it
    /// has to start.
    refused: Option<&'static str>,
}

const CASES: &[Case] = &[
    Case {
        name: "ignored",
        how: "Ignored files of every kind, with odd names and modes, some renamed and removed. \
              Then a clean stop.",
        make: |work| {
            ignored_files(&work.at(""));
            work.stop();
        },
        refused: Some("ignored files, links and directories"),
    },
    Case {
        name: "killed",
        how: "Changes before and after a snapshot, and an ignored file. Then a kill, with no \
              checkout.",
        make: |work| {
            unsaved_changes(work);
            work.kill();
        },
        refused: Some("unsaved changes"),
    },
    Case {
        name: "lost",
        how: "As `killed`, and then started and stopped once more, which moved the changes to \
              lost-*. The ignored file was removed.",
        make: |work| {
            unsaved_changes(work);
            work.kill();
            work.start();
            fs::remove_dir_all(work.at("target")).unwrap();
            work.stop();
        },
        refused: None,
    },
    Case {
        name: "clean-times",
        how: "Nothing was changed. A program has looked at every file. Then a clean stop.",
        make: |work| {
            // The times are numbered in the order in which it looks.
            for name in [".gitignore", "a.txt", "run.sh", "link"] {
                fs::symlink_metadata(work.at(name)).unwrap();
            }
            shown(&work.place);
            work.stop();
        },
        refused: None,
    },
    Case {
        name: "lent",
        how: "An ignored file and its second name, which the kernel wrote to by itself \
              (passthrough). That takes privileges, so the marker is put there by hand, as the \
              default jjfsd does before it offers the first file. Then a kill.",
        make: |work| {
            fs::create_dir(work.at("target")).unwrap();
            make(&work.at("target/out"), "built", 0o644, 1);
            fs::hard_link(work.at("target/out"), work.at("target/again")).unwrap();
            work.kill();
            File::create(work.place.state().join("lent")).unwrap();
        },
        refused: Some("ignored files, links and directories"),
    },
    Case {
        name: "index-version-1",
        how: "Ignored files without hard links. Then a clean stop. The first line of the index \
              and its records without a mode are made by hand: so the jjfsd before hard links \
              wrote them, and the default one still reads them.",
        make: |work| {
            fs::create_dir(work.at("target")).unwrap();
            make(&work.at("target/out"), "built", 0o644, 1);
            make(&work.at("target/tool"), "tool", 0o755, 2);
            symlink("out", work.at("target/latest")).unwrap();
            work.stop();
            work.edit_index(|index| {
                let index = index.strip_prefix("version\t2\n").unwrap_or(index);
                assert!(!index.contains("link\t"), "{index}");
                let lines = index.lines().map(|line| {
                    let line = line.strip_suffix("\t644").unwrap_or(line);
                    line.strip_suffix("\t755").unwrap_or(line).to_owned() + "\n"
                });
                format!("version\t1\n{}", lines.collect::<String>())
            });
        },
        refused: Some("ignored files, links and directories"),
    },
    Case {
        name: "index-cut-off",
        how: "Ignored files, then a kill. The end of the last line of the index is cut off by \
              hand, as a power loss does it. A kill alone leaves whole lines.",
        make: |work| {
            fs::create_dir(work.at("target")).unwrap();
            make(&work.at("target/out"), "built", 0o644, 1);
            make(&work.at("target/last"), "its record is cut", 0o644, 2);
            work.kill();
            work.edit_index(|index| {
                let cut = index.rfind('-').unwrap();
                index[..cut].to_owned()
            });
        },
        refused: Some("a damaged index"),
    },
    Case {
        name: "built",
        how: "A small build directory, with a large file. Then a clean stop.",
        make: |work| {
            fs::create_dir_all(work.at("target/deep")).unwrap();
            make(&work.at("target/out"), "built", 0o644, 1);
            make(&work.at("target/deep/secret"), "mine", 0o600, 2);
            fs::hard_link(work.at("target/out"), work.at("target/deep/again")).unwrap();
            symlink("out", work.at("target/latest")).unwrap();
            fs::write(work.at("target/large"), vec![7; 3 << 20]).unwrap();
            work.stop();
        },
        refused: Some("ignored files, links and directories"),
    },
    Case {
        name: "one-file",
        how: "One ignored file in a directory. Then a clean stop.",
        make: |work| {
            fs::create_dir(work.at("target")).unwrap();
            fs::write(work.at("target/out"), "built").unwrap();
            work.stop();
        },
        refused: Some("ignored files, links and directories"),
    },
    Case {
        name: "excluded",
        how: "A file and a symlink that only the excludes of the user ignore. Then a clean stop.",
        make: |work| {
            fs::write(work.at("my.secret"), "key").unwrap();
            symlink("nowhere", work.at("my.link")).unwrap();
            work.stop();
        },
        refused: Some("ignored files, links and directories"),
    },
    Case {
        name: "linked",
        how: "An ignored file with two names, in two directories of the tree. Then a clean stop.",
        make: |work| {
            fs::write(work.at("src/one.env"), "bytes").unwrap();
            fs::hard_link(work.at("src/one.env"), work.at("src/deep/two.env")).unwrap();
            work.stop();
        },
        refused: Some("ignored files, links and directories"),
    },
    Case {
        name: "two-changes",
        how: "A new and an edited file. Then a kill, before any snapshot.",
        make: |work| {
            fs::write(work.at("new"), "new bytes").unwrap();
            fs::write(work.at("a.txt"), "changed").unwrap();
            work.kill();
        },
        refused: Some("unsaved changes"),
    },
];

/// Cases with a directory of the tree that holds a further name of an ignored
/// file, a hard link.
const WITH_A_FURTHER_NAME: &[(&str, &str)] = &[("ignored", "src"), ("linked", "src/deep")];

/// The default jjfsd at work on a new state directory.
struct Work {
    place: Place,
    server: Server,
    jjfsd: Option<Jjfsd>,
}

impl Work {
    fn at(&self, name: &str) -> PathBuf {
        self.place.mount().join(name)
    }

    fn start(&mut self) {
        self.jjfsd = Some(self.place.start(Which::Legacy, &self.server));
    }

    fn stop(&mut self) {
        end_default(self.jjfsd.take().unwrap());
    }

    fn kill(&mut self) {
        kill(self.jjfsd.take().unwrap());
    }

    fn edit_index(&self, edit: impl FnOnce(&str) -> String) {
        let path = self.place.state().join("overlay/index");
        let index = fs::read_to_string(&path).unwrap();
        fs::write(&path, edit(&index)).unwrap();
    }
}

/// The time goes with the bytes, so it is set last.
fn make(path: &Path, bytes: &str, mode: u32, number: u64) {
    fs::write(path, bytes).unwrap();
    let file = File::options().write(true).open(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let time = UNIX_EPOCH + Duration::from_secs(FILES_FROM + number);
    file.set_modified(time).unwrap();
}

fn ignored_files(mount: &Path) {
    let at = |name: &str| mount.join(name);
    fs::create_dir_all(at("target/deep/er")).unwrap();
    fs::create_dir(at("target/hollow")).unwrap();
    for (number, (name, bytes, mode)) in [
        ("target/out", "built", 0o644),
        ("target/empty", "", 0o644),
        ("target/private", "secret", 0o600),
        ("target/tool", "#!/bin/sh\n", 0o755),
        ("target/fixed", "no more changes", 0o444),
        ("target/deep/er/lines", "one\n\ttwo\\\nthree", 0o640),
        ("target/a space", "space", 0o644),
        ("target/tab\tand\nnewline", "odd", 0o644),
        ("target/back\\slash", "odd", 0o644),
        ("target/ünïcode-日本", "odd", 0o644),
        ("target/before", "renamed", 0o644),
        ("target/gone", "removed", 0o644),
        ("src/beside.o", "in a directory of the tree", 0o644),
    ]
    .into_iter()
    .enumerate()
    {
        make(&at(name), bytes, mode, number as u64);
    }
    fs::write(at("target/binary"), [0, 159, 146, 150, 255, b'\n', 0]).unwrap();
    let binary = File::options().write(true).open(at("target/binary"));
    let time = UNIX_EPOCH + Duration::from_secs(FILES_FROM + 100);
    binary.unwrap().set_modified(time).unwrap();
    // One file with three names, in three directories.
    fs::hard_link(at("target/out"), at("target/deep/again")).unwrap();
    fs::hard_link(at("target/out"), at("src/linked.o")).unwrap();
    symlink("deep/again", at("target/latest")).unwrap();
    symlink("no where\tat all", at("target/dangling")).unwrap();
    fs::rename(at("target/before"), at("target/after")).unwrap();
    fs::rename(at("target/deep/er"), at("target/deep/moved")).unwrap();
    fs::remove_file(at("target/gone")).unwrap();
}

fn unsaved_changes(work: &mut Work) {
    let at = |name: &str| work.place.mount().join(name);
    fs::create_dir(at("target")).unwrap();
    make(&at("target/out"), "built", 0o644, 1);
    let edited = File::options().write(true).open(at("a.txt")).unwrap();
    edited.write_all_at(b"AL", 0).unwrap();
    drop(edited);
    fs::write(at("new.txt"), "seen by a snapshot").unwrap();
    symlink("a.txt", at("soft")).unwrap();
    fs::remove_file(at("src/old.rs")).unwrap();
    let mut session = attached(&mut work.server);
    snapshot(&work.server, &mut session).unwrap();

    fs::write(at("new.txt"), "written after it").unwrap();
    fs::create_dir(at("made")).unwrap();
    fs::write(at("made/later.txt"), "later").unwrap();
    File::create(at("made/empty")).unwrap();
    fs::rename(at("made/later.txt"), at("made/renamed.txt")).unwrap();
    symlink("nowhere", at("made/soft")).unwrap();
    fs::set_permissions(at("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
}

/// A place with the state directory of the case `name`. Any tree does that
/// ignores the same: a time counts only for the content that it was shown for.
pub fn left(name: &str) -> Place {
    Recorded::read(name).unpack()
}

/// A jj-daemon with the tree of all cases.
fn server() -> Server {
    let server = Server::new(&Tree::new());
    let fake = &server.daemon.fake;
    *fake.settings_default.lock().unwrap() = Some(excluding("my.*\n"));
    let (mut root, mut src, mut deep) = (Vec::new(), Vec::new(), Vec::new());
    for (name, bytes, executable) in [
        (".gitignore", "target/\n*.o\n*.env\n", false),
        ("a.txt", "alpha", false),
        ("run.sh", "#!/bin/sh\n", true),
        ("src/lib.rs", "lib", false),
        ("src/old.rs", "old", false),
        ("src/deep/mod.rs", "deep", false),
    ] {
        let id = format!("file {name}").into_bytes();
        let mut files = fake.files.lock().unwrap();
        files.insert(id.clone(), bytes.as_bytes().to_vec());
        let kind = Kind::File(FileEntry {
            file_id: id,
            executable,
            size: Some(bytes.len() as u64),
        });
        let (dir, name) = match name.rsplit_once('/') {
            Some(("src", name)) => (&mut src, name),
            Some((_, name)) => (&mut deep, name),
            None => (&mut root, name),
        };
        dir.push(entry(name, kind));
    }
    let (link, tree) = (b"symlink".to_vec(), b"tree src".to_vec());
    let target = "a.txt".to_owned();
    fake.symlinks.lock().unwrap().insert(link.clone(), target);
    let link = SymlinkEntry {
        symlink_id: link,
        target: None,
    };
    root.push(entry("link", Kind::Symlink(link)));
    let tree_id = b"tree src/deep".to_vec();
    src.insert(0, entry("deep", Kind::Tree(TreeRef { tree_id })));
    let tree_id = tree.clone();
    root.push(entry("src", Kind::Tree(TreeRef { tree_id })));
    let mut trees = fake.trees.lock().unwrap();
    trees.insert(b"tree src/deep".to_vec(), deep);
    trees.insert(tree, src);
    trees.insert(b"tree root".to_vec(), root);
    drop(trees);
    fake.workspaces.lock().unwrap()[0].root_tree_id = b"tree root".to_vec();
    server
}

fn entry(name: &str, kind: Kind) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: Some(kind),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    kind: char,
    mode: u32,
    links: u64,
    /// `None` if it says nothing.
    time: Option<u64>,
    /// Of a file, or the target of a symlink.
    bytes: Vec<u8>,
}

/// By path, below the directory that they are of.
type Entries = BTreeMap<String, Entry>;

/// What is below `dir`. Only a time in whole seconds is taken: that is one
/// that was set.
fn entries(dir: &Path) -> Entries {
    let found = contents(dir).into_iter();
    found
        .map(|(path, (bytes, time))| {
            let stat = fs::symlink_metadata(&path).unwrap();
            let kind = match stat.file_type() {
                kind if kind.is_dir() => 'd',
                kind if kind.is_symlink() => 'l',
                _ => 'f',
            };
            let time = time.duration_since(UNIX_EPOCH).unwrap();
            let entry = Entry {
                kind,
                mode: stat.mode() & 0o7777,
                links: if kind == 'd' { 1 } else { stat.nlink() },
                time: (time.subsec_nanos() == 0).then_some(time.as_secs()),
                bytes,
            };
            let path = path.strip_prefix(dir).unwrap().to_str().unwrap();
            (path.to_owned(), entry)
        })
        .collect()
}

/// What is on the mount, without `.jj`, which names the socket of jj-daemon.
fn shown(place: &Place) -> Entries {
    let mut shown = entries(&place.mount());
    shown.retain(|path, _| path != ".jj" && !path.starts_with(".jj/"));
    shown
}

/// What is in all `lost-*`, by its path in there, which must not be in two.
fn set_aside(place: &Place) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    for (path, bytes) in all_set_aside(place) {
        let (_, path) = path.split_once('/').unwrap();
        let other = found.insert(path.to_owned(), bytes);
        assert!(other.is_none(), "{path} is in two lost-*");
    }
    found
}

/// The same, by the path from the state directory.
fn all_set_aside(place: &Place) -> BTreeMap<String, Vec<u8>> {
    let all = entries(&place.state()).into_iter();
    all.filter(|(path, entry)| entry.kind != 'd' && path.starts_with("lost-"))
        .map(|(path, entry)| (path, entry.bytes))
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct Recorded {
    state: Entries,
    shown: Entries,
    set_aside: BTreeMap<String, Vec<u8>>,
}

fn escape(bytes: &[u8]) -> String {
    let chunks = bytes.utf8_chunks();
    chunks
        .map(|chunk| {
            let valid = chunk.valid().chars().map(|c| match c {
                '\\' | '\t' | '\n' | '\r' => c.escape_default().to_string(),
                c if c.is_control() => format!("\\x{:02x}", u32::from(c)),
                c => c.to_string(),
            });
            let invalid = chunk.invalid().iter().map(|byte| format!("\\x{byte:02x}"));
            valid.chain(invalid).collect::<String>()
        })
        .collect()
}

fn unescape(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut rest = text;
    while let Some((plain, escaped)) = rest.split_once('\\') {
        bytes.extend(plain.as_bytes());
        let (byte, length) = match escaped.as_bytes()[0] {
            b't' => (b'\t', 1),
            b'n' => (b'\n', 1),
            b'r' => (b'\r', 1),
            b'x' => (u8::from_str_radix(&escaped[1..3], 16).unwrap(), 3),
            other => (other, 1),
        };
        bytes.push(byte);
        rest = &escaped[length..];
    }
    bytes.extend(rest.as_bytes());
    bytes
}

fn render_bytes(text: &mut String, bytes: &[u8]) {
    if bytes.len() > 1000 && bytes.iter().all(|byte| *byte == bytes[0]) {
        writeln!(text, "*{:02x} {}", bytes[0], bytes.len()).unwrap();
        return;
    }
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        match line.strip_suffix(b"\n") {
            Some(line) => writeln!(text, "|{}", escape(line)).unwrap(),
            None => writeln!(text, "+{}", escape(line)).unwrap(),
        }
    }
}

impl Recorded {
    fn render(&self, how: &str) -> String {
        let mut text = format!("# {how}\n# Made by tests/mount/left_behind.rs.\n");
        for (title, entries) in [("state", &self.state), ("shown", &self.shown)] {
            writeln!(text, "== {title}").unwrap();
            for (path, entry) in entries {
                let time = entry.time.map_or("-".to_owned(), |time| time.to_string());
                let Entry {
                    kind, mode, links, ..
                } = entry;
                let path = escape(path.as_bytes());
                writeln!(text, "{kind} {mode:o} {links} {time} {path}").unwrap();
                render_bytes(&mut text, &entry.bytes);
            }
        }
        writeln!(text, "== set aside").unwrap();
        for (path, bytes) in &self.set_aside {
            writeln!(text, "f - - - {}", escape(path.as_bytes())).unwrap();
            render_bytes(&mut text, bytes);
        }
        text
    }

    fn parse(text: &str) -> Self {
        let sections = text.split("== ").skip(1).map(|section| {
            let (title, lines) = section.split_once('\n').unwrap();
            let mut entries: Vec<(String, Entry)> = Vec::new();
            for line in lines.lines() {
                let (first, rest) = line.split_at(1);
                if !["|", "+", "*"].contains(&first) {
                    let fields: Vec<_> = line.splitn(5, ' ').collect();
                    let entry = Entry {
                        kind: first.chars().next().unwrap(),
                        mode: u32::from_str_radix(fields[1], 8).unwrap_or_default(),
                        links: fields[2].parse().unwrap_or_default(),
                        time: fields[3].parse().ok(),
                        bytes: Vec::new(),
                    };
                    let path = String::from_utf8(unescape(fields[4])).unwrap();
                    entries.push((path, entry));
                    continue;
                }
                let bytes = &mut entries.last_mut().unwrap().1.bytes;
                match first {
                    "*" => {
                        let (byte, count) = rest.split_once(' ').unwrap();
                        let byte = u8::from_str_radix(byte, 16).unwrap();
                        let length = bytes.len() + count.parse::<usize>().unwrap();
                        bytes.resize(length, byte);
                    }
                    _ => bytes.extend(unescape(rest)),
                }
                if first == "|" {
                    bytes.push(b'\n');
                }
            }
            (title, entries)
        });
        let mut sections: BTreeMap<_, _> = sections.collect();
        let mut section = |title| sections.remove(title).unwrap().into_iter();
        Self {
            state: section("state").collect(),
            shown: section("shown").collect(),
            set_aside: section("set aside")
                .map(|(path, entry)| (path, entry.bytes))
                .collect(),
        }
    }

    fn read(name: &str) -> Self {
        Self::parse(&fs::read_to_string(file_of(name)).unwrap())
    }

    /// The seconds that `clean-times` has for `path`. The last line counts.
    fn last_time_of(&self, path: &str) -> u64 {
        let times = str::from_utf8(&self.state["clean-times"].bytes).unwrap();
        let mut lines = times.lines().map(|line| line.split('\t'));
        let last = lines.rfind(|fields| fields.clone().next() == Some(path));
        last.unwrap().nth(3).unwrap().parse().unwrap()
    }

    /// A place with the state directory.
    fn unpack(&self) -> Place {
        let place = Place::new();
        write_out(&self.state, &place.state());
        place
    }
}

fn write_out(entries: &Entries, dir: &Path) {
    fs::create_dir(dir).unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    for (path, entry) in entries {
        let path = dir.join(path);
        if entry.kind == 'd' {
            fs::create_dir(&path).unwrap();
        } else {
            assert_eq!(entry.kind, 'f', "{path:?}");
            fs::write(&path, &entry.bytes).unwrap();
        }
    }
    // Afterwards, as some cannot be written to with it.
    for (path, entry) in entries {
        let path = dir.join(path);
        if let Some(time) = entry.time {
            let time = UNIX_EPOCH + Duration::from_secs(time);
            File::open(&path).unwrap().set_modified(time).unwrap();
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(entry.mode)).unwrap();
    }
}

fn file_of(name: &str) -> PathBuf {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mount");
    tests.join(format!("state_directories/{name}.txt"))
}

/// Replaces what depends on the moment of the recording.
fn without_the_moment(state: Entries) -> Entries {
    // A run is a time in nanoseconds. A file that is gone is still named in
    // the index.
    let index = state.get("overlay/index").map(|index| &index.bytes[..]);
    let index = String::from_utf8_lossy(index.unwrap_or_default());
    let runs: BTreeSet<_> = state
        .keys()
        .map(String::as_str)
        .chain([&*index])
        .flat_map(|text| text.split(|c: char| !c.is_ascii_digit()))
        .filter(|digits| digits.len() == 19)
        .map(str::to_owned)
        .collect();
    let runs = runs.into_iter().zip(1..).collect::<Vec<(String, u64)>>();
    let rename = |text: &str| {
        let mut text = text.to_owned();
        for (run, number) in &runs {
            text = text.replace(run, &format!("{RECORDED_AT}{number:09}"));
        }
        text
    };
    let state = state.into_iter().map(|(path, mut entry)| {
        let mut path = rename(&path);
        if let Some(rest) = path.strip_prefix("lost-") {
            let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            path = format!("lost-{RECORDED_AT}{rest}");
        }
        if let Ok(text) = str::from_utf8(&entry.bytes) {
            entry.bytes = match path == "clean-times" {
                true => with_other_times(text),
                false => rename(text),
            }
            .into_bytes();
        }
        (path, entry)
    });
    state.collect()
}

/// Its times, which are the last two fields, in the same order.
fn with_other_times(clean_times: &str) -> String {
    let split = |line: &str| -> (String, Option<(u64, u32)>) {
        let mut fields = line.rsplitn(3, '\t');
        let nanos = fields.next().and_then(|field| field.parse().ok());
        let seconds = fields.next().and_then(|field| field.parse().ok());
        let rest = fields.next().unwrap_or_default().to_owned();
        (rest, seconds.zip(nanos))
    };
    let times: BTreeSet<_> = clean_times.lines().filter_map(|it| split(it).1).collect();
    let mut text = String::new();
    for line in clean_times.lines() {
        match split(line) {
            (rest, Some(time)) => {
                let number = times.iter().position(|it| *it == time).unwrap() as u64;
                writeln!(text, "{rest}\t{}\t0", RECORDED_AT + number).unwrap();
            }
            (_, None) => writeln!(text, "{line}").unwrap(),
        }
    }
    text
}

fn record(case: &Case) -> Recorded {
    let server = server();
    let place = Place::new();
    let mut work = Work {
        place,
        server,
        jjfsd: None,
    };
    work.start();
    (case.make)(&mut work);
    assert!(work.jjfsd.is_none(), "{} still runs", case.name);
    let mut recorded = Recorded {
        state: without_the_moment(entries(&work.place.state())),
        shown: BTreeMap::new(),
        set_aside: BTreeMap::new(),
    };
    // What the default one makes of the recording, not of the original.
    let place = recorded.unpack();
    let legacy = place.start(Which::Legacy, &work.server);
    recorded.shown = shown(&place);
    recorded.set_aside = set_aside(&place);
    kill(legacy);
    recorded
}

/// The recordings are what they say. This goes with the default jjfsd.
#[test]
fn the_default_jjfsd_still_leaves_these() {
    if !can_mount() {
        return;
    }
    let write = std::env::var_os("JJFSD_RECORD_STATE_DIRECTORIES").is_some_and(|it| it == "1");
    for case in CASES {
        let text = record(case).render(case.how);
        if write {
            fs::write(file_of(case.name), text).unwrap();
            continue;
        }
        let kept = fs::read_to_string(file_of(case.name)).unwrap();
        assert!(text == kept, "{}\nnow: {text}\nkept: {kept}", case.name);
    }
}

/// The paths at which `shown` and `expected` differ, a line for each.
fn differences(name: &str, shown: &Entries, expected: &Entries) -> String {
    let paths: BTreeSet<_> = shown.keys().chain(expected.keys()).collect();
    let paths = paths.into_iter();
    paths
        .filter(|path| shown.get(*path) != expected.get(*path))
        .map(|path| {
            let (shown, expected) = (shown.get(path), expected.get(path));
            format!("{name}: {path:?}\n  shown    {shown:?}\n  expected {expected:?}\n")
        })
        .collect()
}

/// Starts ours, writable, on each recording: it shows what the default jjfsd
/// did, and has put aside the same files. After a kill it does so again. The
/// time of a directory can be another one, see
/// [`a_directory_with_a_further_name_of_a_file_keeps_its_time_with_ours`].
#[test]
fn ours_shows_all_that_was_left() {
    if !can_mount() {
        return;
    }
    let server = server();
    let mut different = String::new();
    for case in CASES {
        let mut recorded = Recorded::read(case.name);
        for (_, dir) in WITH_A_FURTHER_NAME.iter().filter(|it| it.0 == case.name) {
            let time = recorded.last_time_of(dir);
            recorded.shown.get_mut(*dir).unwrap().time = Some(time);
        }
        let place = recorded.unpack();
        for start in ["first", "second"] {
            let name = format!("{}, {start} start", case.name);
            let jjfsd = writable::start(&place, &server);
            different += &differences(&name, &shown(&place), &recorded.shown);
            assert_eq!(set_aside(&place), recorded.set_aside, "{name}");
            kill(jjfsd);
        }
    }
    assert!(different.is_empty(), "{different}");
}

/// Files of the same names were set aside before.
#[test]
fn ours_sets_aside_beside_what_was_set_aside_before() {
    if !can_mount() {
        return;
    }
    let server = server();
    let place = left("lost");
    let before = all_set_aside(&place);
    fs::write(place.state().join("staging/2"), "a later change").unwrap();
    let jjfsd = writable::start(&place, &server);
    let mut after = all_set_aside(&place);
    for (path, bytes) in &before {
        assert_eq!(after.remove(path).as_ref(), Some(bytes), "{path}");
    }
    let added = |(path, _): &(&String, _)| path.ends_with("/staging/2");
    let added: Vec<_> = after.iter().filter(added).collect();
    let [(_, bytes)] = added[..] else {
        panic!("{after:?}");
    };
    assert_eq!(bytes, b"a later change");
    kill(jjfsd);
}

/// The directories of all [`CASES`] have the usual mode.
#[test]
fn ours_shows_the_mode_of_a_directory_that_was_left() {
    if !can_mount() {
        return;
    }
    let (server, place) = (server(), Place::new());
    let legacy = place.start(Which::Legacy, &server);
    let dir = place.mount().join("target");
    fs::create_dir_all(dir.join("open")).unwrap();
    for (path, mode) in [(dir.join("open"), 0o775), (dir, 0o700)] {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    end_default(legacy);
    for start in ["first", "second"] {
        let jjfsd = writable::start(&place, &server);
        let shown = shown(&place);
        let modes = ["target", "target/open"].map(|path| shown[path].mode);
        assert_eq!(modes, [0o700, 0o775], "{start} start");
        kill(jjfsd);
    }
}

/// Each of [`WITH_A_FURTHER_NAME`] has the names that it had at the time in
/// `clean-times`, so ours shows that one. The default jjfsd adds the further
/// name after the start as if it were new, which gives the directory the time
/// of that moment.
#[test]
fn a_directory_with_a_further_name_of_a_file_keeps_its_time_with_ours() {
    if !can_mount() {
        return;
    }
    let server = server();
    for (name, dir) in WITH_A_FURTHER_NAME {
        let recorded = Recorded::read(name);
        let last = UNIX_EPOCH + Duration::from_secs(recorded.last_time_of(dir));
        for which in [Which::CoreVfs, Which::Legacy] {
            let place = recorded.unpack();
            let before = SystemTime::now();
            let jjfsd = crate::checkouts::start_which(which, &place, &server);
            // The default one adds it when the directory is read.
            shown(&place);
            let dir = fs::metadata(place.mount().join(dir)).unwrap();
            let time = dir.modified().unwrap();
            match which {
                Which::CoreVfs => assert_eq!(time, last, "{name}"),
                Which::Legacy => assert!(time >= before, "{name}: {time:?} {before:?}"),
            }
            kill(jjfsd);
        }
    }
}

/// A read-only mount cannot show ignored files or unsaved changes, so it does
/// not start on them. On all else it shows the same as the default jjfsd.
#[test]
fn a_read_only_mount_starts_only_if_it_hides_nothing() {
    if !can_mount() {
        return;
    }
    let server = server();
    for case in CASES {
        let recorded = Recorded::read(case.name);
        let place = recorded.unpack();
        if let Some(why) = case.refused {
            expect_refused(&place, &server, why);
            continue;
        }
        let jjfsd = place.start(Which::CoreVfs, &server);
        let different = differences(case.name, &shown(&place), &recorded.shown);
        assert!(different.is_empty(), "{different}");
        assert_eq!(set_aside(&place), recorded.set_aside, "{}", case.name);
        stop(jjfsd);
    }
}

/// Whatever is in a file comes out again.
#[test]
fn a_recording_is_read_as_it_was_written() {
    for case in CASES {
        let text = fs::read_to_string(file_of(case.name)).unwrap();
        assert_eq!(Recorded::parse(&text).render(case.how), text);
    }
    let odd = b"\\x41\t\r\x00\xff\xc3\n\n| + 0 5\n\xe2\x82\xac";
    assert_eq!(unescape(&escape(odd)), odd);
}
