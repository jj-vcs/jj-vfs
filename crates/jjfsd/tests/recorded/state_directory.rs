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

//! A state directory as a text file. A repository keeps no times, no empty
//! directories and hardly any modes, so a copy of the directory would not do.
//!
//! * `== state` is the directory itself, `== shown` what a mount of it shows,
//!   and `== set aside` the files that are in `lost-*` once it has started.
//! * An entry is its kind (`d`, `f` or `l`), its mode, its number of links, its
//!   time in seconds or `-` if that is another one each time, and its path. The
//!   lines of a file follow: `|` for one that ends with a newline, `+` for one
//!   that does not, and `*<byte in hex> <count>` for many times the same byte.
//! * What depends on the moment is replaced, see [`without_the_moment`].

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::fs::File;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// Stands for the time of the recording.
const RECORDED_AT: u64 = 1_700_000_000;

/// Every path below `dir`, with its bytes and its modification time.
pub fn contents(dir: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
    let mut found = BTreeMap::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(next) = todo.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let bytes = if metadata.is_dir() {
                todo.push(path.clone());
                Vec::new()
            } else if metadata.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                target.into_os_string().into_encoded_bytes()
            } else {
                fs::read(&path).unwrap()
            };
            found.insert(path, (bytes, metadata.modified().unwrap()));
        }
    }
    found
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: char,
    pub mode: u32,
    pub links: u64,
    /// `None` if it says nothing.
    pub time: Option<u64>,
    /// Of a file, or the target of a symlink.
    pub bytes: Vec<u8>,
}

/// By path, below the directory that they are of.
pub type Entries = BTreeMap<String, Entry>;

/// What is below `dir`. Only a time in whole seconds is taken: that is one
/// that was set.
pub fn entries(dir: &Path) -> Entries {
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

#[derive(Debug, PartialEq, Eq)]
pub struct Recorded {
    pub state: Entries,
    pub shown: Entries,
    pub set_aside: BTreeMap<String, Vec<u8>>,
}

pub fn escape(bytes: &[u8]) -> String {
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

pub fn unescape(text: &str) -> Vec<u8> {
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

pub fn render_bytes(text: &mut String, bytes: &[u8]) {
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
    pub fn render(&self, how: &str, by: &str) -> String {
        let mut text = format!("# {how}\n# Made by {by}.\n");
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

    pub fn parse(text: &str) -> Self {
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

    /// The seconds that `clean-times` has for `path`. The last line counts.
    pub fn last_time_of(&self, path: &str) -> u64 {
        let times = str::from_utf8(&self.state["clean-times"].bytes).unwrap();
        let mut lines = times.lines().map(|line| line.split('\t'));
        let last = lines.rfind(|fields| fields.clone().next() == Some(path));
        last.unwrap().nth(3).unwrap().parse().unwrap()
    }
}

pub fn write_out(entries: &Entries, dir: &Path) {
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

/// Replaces what depends on the moment of the recording.
pub fn without_the_moment(state: Entries) -> Entries {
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
pub fn with_other_times(clean_times: &str) -> String {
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
