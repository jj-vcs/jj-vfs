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

//! Several threads at once on each mount, while snapshots are taken. The
//! order in which their calls meet differs in every run, so only what holds
//! in every order is checked on each mount:
//!
//! * a thread alone in its directory sees the results it would see alone;
//! * of the threads that create one name exclusively, one succeeds;
//! * every append to a shared file is there once, whole;
//! * a file that all replace by renames is one of theirs, whole;
//! * every snapshot applies to its base, and the last one holds the files the
//!   mount shows, but the ignored ones.
//!
//! Between the mounts, the threads' own results and the final tree are
//! compared. Which thread won a race is not, nor the order of the appends;
//! nor times, which have no steps to be told by here.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::mpsc;
use std::time::Duration;

use super::lockstep::Pair;
use super::side::Hands;
use super::side::digest;
use crate::binary::Binary;
use crate::fixture::Tree;
use crate::fixture::workspace_tree;
use crate::harness::check;
use crate::harness::check_eq;
use crate::harness::red;
use crate::observe;
use crate::observe::Node;
use crate::subject::StartOptions;
use crate::subject::Subject;

const THREADS: usize = 4;
const ROUNDS: usize = 16;
const APPENDS: usize = 40;
const RACES: usize = 10;
const SNAPSHOTS: usize = 5;
/// How long all threads may take together before they count as hung.
const PATIENCE: Duration = Duration::from_secs(120);
/// Large enough for more than one write request.
const PAYLOAD: usize = 200_000;

/// What a thread did: its results in its own directory, and the races it won.
struct Done {
    results: Vec<String>,
    won: Vec<usize>,
}

pub fn compare(pair: &Pair) {
    let baseline = one_side(pair.baseline, pair.fuse_threads);
    let candidate = one_side(pair.candidate, pair.fuse_threads);
    assert!(!baseline.is_empty(), "the stress profile saw nothing");
    for key in baseline.keys().chain(candidate.keys()) {
        check_eq!(
            candidate.get(key),
            baseline.get(key),
            "the binaries differ in {key} (seen: the candidate, expected: the baseline)"
        );
    }
}

/// Runs the threads on a mount of `binary` and returns what has to be the same
/// on another.
fn one_side(binary: &Binary, fuse_threads: u16) -> BTreeMap<String, String> {
    let options = StartOptions {
        fuse_threads,
        ..StartOptions::default()
    };
    let mut subject = Subject::start_binary(binary, &workspace_tree(), &options);
    fs::create_dir(subject.join("target")).expect("mkdir target");
    fs::create_dir(subject.join("race")).expect("mkdir race");
    fs::write(subject.join("log"), "").expect("create log");

    let begin = Arc::new(Barrier::new(THREADS + 1));
    let (sender, receiver) = mpsc::channel();
    for thread in 0..THREADS {
        let (root, begin, sender) = (subject.path().to_owned(), begin.clone(), sender.clone());
        std::thread::spawn(move || {
            begin.wait();
            // A panic here drops the sender without a message.
            let done = work(root, thread);
            let _ = sender.send((thread, done));
        });
    }
    drop(sender);
    begin.wait();
    for _ in 0..SNAPSHOTS {
        let snapshot = subject
            .snapshot_full()
            .unwrap_or_else(|refused| red(format_args!("a snapshot was refused: {refused:?}")));
        subject.applied(&snapshot);
    }
    let mut done = BTreeMap::new();
    while done.len() < THREADS {
        match receiver.recv_timeout(PATIENCE) {
            Ok((thread, one)) => done.insert(thread, one),
            Err(error) => red(format_args!("the threads did not finish: {error}")),
        };
    }

    for race in 0..RACES {
        let winners = done.values().filter(|one| one.won.contains(&race)).count();
        check_eq!(winners, 1, "threads that created race/{race} exclusively");
    }
    let log = fs::read_to_string(subject.join("log")).expect("read log");
    let mut lines: Vec<&str> = log.lines().collect();
    lines.sort_unstable();
    let mut appended: Vec<String> = (0..THREADS)
        .flat_map(|thread| (0..APPENDS).map(move |n| record(thread, n)))
        .collect();
    appended.sort_unstable();
    check!(
        lines == appended,
        "the appends are not each there once: {log}"
    );
    let contested = fs::read(subject.join("contested")).expect("read contested");
    check!(
        (0..THREADS).any(|thread| contested == payload(thread)),
        "a file replaced by renames is none of the replacements: {}",
        digest(&contested)
    );

    let nodes = observe::walk(subject.path()).expect("walk the mount");
    let snapshot = subject.snapshot_full().expect("the last snapshot");
    let saved = subject.applied(&snapshot);
    check!(
        saved == visible(&nodes),
        "the last snapshot is not what the mount shows\n  entries: {:?}",
        snapshot.changes.keys()
    );

    subject
        .leaves_unretired_changes("the changes of the last snapshot, which no checkout accepted");

    let mut facts = BTreeMap::new();
    for (thread, one) in done {
        facts.insert(
            format!("results of thread {thread}"),
            one.results.join("\n"),
        );
    }
    for (path, node) in nodes {
        let node = match node {
            // Which thread's bytes these are is up to the race.
            Node::File { perm, .. } if path == "log" || path == "contested" => {
                format!("file {perm:04o}")
            }
            Node::File { perm, bytes } => format!("file {perm:04o} {}", digest(&bytes)),
            other => format!("{other:?}"),
        };
        facts.insert(path, node);
    }
    facts
}

fn record(thread: usize, n: usize) -> String {
    format!("thread {thread} record {n:03}")
}

fn payload(thread: usize) -> Vec<u8> {
    vec![b'A' + thread as u8; PAYLOAD]
}

fn work(root: PathBuf, thread: usize) -> Done {
    let mut won = Vec::new();
    let mut results = Vec::new();
    let mut log = fs::OpenOptions::new()
        .append(true)
        .open(root.join("log"))
        .expect("open log");
    for race in 0..RACES {
        if fs::File::create_new(root.join(format!("race/{race}"))).is_ok() {
            won.push(race);
        }
    }
    // Every other thread works in an ignored directory.
    let own = ["", "target/"][thread % 2].to_owned() + &format!("own{thread}");
    let mut hands = Hands::new(root.clone());
    let mut act = |step: String| {
        let words: Vec<&str> = step.split(' ').collect();
        let done = hands
            .act(&words, None)
            .unwrap_or_else(|| panic!("unknown step {step:?}"))
            .unwrap_or_else(|error| panic!("{step}: {error}"));
        results.push(format!("{step}: {done:?}"));
    };
    act(format!("mkdir {own} 0755"));
    for n in 0..ROUNDS {
        let (file, moved) = (n % 4, n % 3);
        act(format!("write {own}/f{file} {} {n}", 1000 * n));
        act(format!("append {own}/f{file} 5000 {n}"));
        act(format!("rename {own}/f{file} {own}/r{moved} plain"));
        act(format!("link {own}/r{moved} {own}/l{n}"));
        act(format!("chmod {own}/l{n} {}", ["0644", "0755"][n % 2]));
        act(format!("stat {own}/r{moved}"));
        act(format!("read {own}/l{n}"));
        if n % 2 == 1 {
            act(format!("unlink {own}/l{}", n - 1));
            act(format!("mkdir {own}/d{n} 0755"));
            act(format!("rename {own}/l{n} {own}/d{n}/inside plain"));
        }
        act(format!("readdir {own}"));

        let mine = root.join(format!("mine{thread}"));
        fs::write(&mine, payload(thread)).expect("write a replacement");
        fs::rename(&mine, root.join("contested")).expect("rename over a contested file");
    }
    for n in 0..APPENDS {
        log.write_all(format!("{}\n", record(thread, n)).as_bytes())
            .expect("append to log");
    }
    Done { results, won }
}

/// What a snapshot has to hold of `nodes`: all but the empty directories and
/// what the rules of [`workspace_tree`] ignore and it does not track.
fn visible(nodes: &BTreeMap<String, Node>) -> Tree {
    nodes.iter().fold(Tree::new(), |tree, (path, node)| {
        let ignored = path.starts_with("target/") || path.ends_with(".env");
        match node {
            _ if ignored && path != "src/local.env" => tree,
            Node::Dir { .. } => tree,
            Node::Symlink { target } => tree.symlink(path, target),
            Node::File { perm, bytes } if perm & 0o100 != 0 => tree.executable(path, bytes.clone()),
            Node::File { bytes, .. } => tree.file(path, bytes.clone()),
        }
    })
}
