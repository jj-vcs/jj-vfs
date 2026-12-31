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

//! Makes up the next step of a sequence from a seed and from what the
//! baseline's mount shows, so that most steps can succeed. Names come from
//! small sets, so that steps meet: names get reused, files replaced and
//! directories filled. A part of the steps picks its paths blindly, for the
//! errors.

use super::side::View;
use crate::observe::Node;

/// SplitMix64: the same numbers for a seed on every machine.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number below `end`, which is not 0.
    pub fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }

    fn pick<'a, T: ?Sized>(&mut self, from: &[&'a T]) -> &'a T {
        from[self.below(from.len() as u64) as usize]
    }
}

pub const FULL: &[(u32, &str)] = &[
    (5, "create"),
    (4, "open"),
    (3, "read-at"),
    (5, "write-at"),
    (2, "resize"),
    (2, "sync"),
    (2, "stat-open"),
    (3, "close"),
    (8, "write"),
    (4, "append"),
    (2, "read"),
    (3, "truncate"),
    (10, "rename"),
    (6, "link"),
    (5, "unlink"),
    (6, "mkdir"),
    (3, "rmdir"),
    (3, "symlink"),
    (1, "readlink"),
    (4, "chmod"),
    (4, "utimes"),
    (2, "readdir"),
    (2, "stat"),
    (1, "sync-dir"),
    (2, "snapshot"),
    (5, "commit"),
    (4, "checkout"),
    (2, "restart"),
];

/// Whether a step takes long enough that both sides must not act on it before
/// both are looked at (see lockstep.rs): a checkout or a restart takes up to a
/// few hundred milliseconds, other steps a few.
pub fn is_slow(step: &str) -> bool {
    matches!(step.split(' ').next(), Some("checkout" | "restart"))
}

pub const READ_ONLY: &[(u32, &str)] = &[
    (5, "open"),
    (6, "read-at"),
    (2, "stat-open"),
    (3, "close"),
    (6, "read"),
    (2, "readlink"),
    (4, "readdir"),
    (5, "stat"),
    (1, "snapshot"),
    (4, "checkout"),
    (2, "restart"),
];

const SLOTS: [&str; 3] = ["s0", "s1", "s2"];
/// Of these, `target` directories and `.env` files are ignored.
const NAMES: [&str; 8] = ["f0", "f1", "f2", "g.env", "h.env", "d0", "d1", "target"];
const LENGTHS: [&str; 6] = ["0", "1", "100", "4096", "5000", "140000"];
const OFFSETS: [&str; 5] = ["0", "1", "50", "4096", "131072"];
const TIMES: [&str; 4] = [
    "0.0",
    "1000000000.0",
    "1000000000.123456789",
    "1600000000.999999999",
];

/// The next step, of an operation drawn by `weights`. `queued` holds the
/// step to give next instead, if any.
pub fn step(
    rng: &mut Rng,
    queued: &mut Option<String>,
    weights: &[(u32, &str)],
    view: &View,
) -> String {
    if let Some(step) = queued.take() {
        return step;
    }
    let total: u32 = weights.iter().map(|(weight, _)| weight).sum();
    assert!(total > 0, "a profile without operations");
    let mut drawn = rng.below(total.into()) as u32;
    let mut verb = weights
        .iter()
        .find_map(|(weight, verb)| match drawn.checked_sub(*weight) {
            None => Some(*verb),
            Some(rest) => {
                drawn = rest;
                None
            }
        })
        .expect("a number below the sum of the weights");

    // An operation on an open file needs one, and an open a free slot.
    let on_open = [
        "read-at",
        "write-at",
        "resize",
        "sync",
        "stat-open",
        "close",
    ];
    if on_open.contains(&verb) && view.open.is_empty() {
        verb = "open";
    }
    if verb == "open" && view.open.len() == SLOTS.len() {
        verb = "close";
    }
    // A checkout is refused while there are changes: let most come after a
    // commit, and so succeed.
    if verb == "checkout" && view.dirty && rng.below(4) > 0 {
        *queued = Some(format!("checkout {}", rng.pick(&["0", "1", "2"])));
        verb = "commit";
    }

    let mut paths = Paths { rng, view };
    let is_file = |node: &Node| matches!(node, Node::File { .. });
    let is_dir = |node: &Node| matches!(node, Node::Dir { .. });
    let is_link = |node: &Node| matches!(node, Node::Symlink { .. });
    let any = |_: &Node| true;
    let arguments: Vec<String> = match verb {
        "create" => vec![paths.fresh(), paths.of(&["0644", "0600", "0755", "0444"])],
        "open" => {
            let free: Vec<&str> = SLOTS
                .into_iter()
                .filter(|slot| !view.open.contains(slot))
                .collect();
            let reads_only = !weights.iter().any(|(_, verb)| *verb == "write-at");
            let access: &[&str] = if reads_only {
                &["r"]
            } else {
                &["r", "rw", "rw", "a"]
            };
            vec![free[0].to_owned(), paths.one(is_file), paths.of(access)]
        }
        "read-at" => vec![
            paths.of(&view.open),
            paths.of(&OFFSETS),
            paths.of(&["1", "100", "4096", "end"]),
        ],
        "write-at" => vec![
            paths.of(&view.open),
            paths.of(&OFFSETS),
            paths.of(&LENGTHS),
            paths.seed(),
        ],
        "resize" => vec![paths.of(&view.open), paths.of(&LENGTHS)],
        "sync" | "stat-open" | "close" => vec![paths.of(&view.open)],
        "write" => {
            let path = if paths.rng.below(2) == 0 {
                paths.fresh()
            } else {
                paths.one(is_file)
            };
            vec![path, paths.of(&LENGTHS), paths.seed()]
        }
        "append" => vec![paths.one(is_file), paths.of(&LENGTHS), paths.seed()],
        "read" => vec![paths.one(is_file)],
        "truncate" => vec![paths.one(is_file), paths.of(&LENGTHS)],
        "rename" => {
            let how = paths.of(&["plain", "plain", "noreplace", "exchange"]);
            let from = paths.one(any);
            let to = if how == "exchange" || paths.rng.below(3) == 0 {
                paths.one(any)
            } else {
                paths.fresh()
            };
            vec![from, to, how]
        }
        "link" => {
            // Legacy links ignored files and refuses others: try both.
            let from = paths.one(is_file);
            let ignored: Vec<&str> = (view.nodes.iter())
                .filter(|(path, node)| is_file(node) && is_ignored(path))
                .map(|(path, _)| path.as_str())
                .collect();
            if ignored.is_empty() || paths.rng.below(3) == 0 {
                vec![from, paths.fresh()]
            } else {
                let to = (0..20).map(|_| paths.fresh()).find(|to| is_ignored(to));
                vec![paths.of(&ignored), to.unwrap_or(from)]
            }
        }
        "unlink" => vec![paths.one(|node| !is_dir(node))],
        "mkdir" => vec![paths.fresh(), paths.of(&["0755", "0700"])],
        "rmdir" => vec![paths.one(is_dir)],
        "symlink" => vec![paths.of(&["a.txt", "f0", "src", "missing"]), paths.fresh()],
        "readlink" => vec![paths.one(is_link)],
        "chmod" => {
            let path = if paths.rng.below(4) == 0 {
                paths.one(is_dir)
            } else {
                paths.one(is_file)
            };
            // A directory, which a symlink may lead to, has to stay open to
            // whoever looks at the mount.
            let modes: &[&str] = match view.nodes.get(&path) {
                Some(Node::File { .. }) => &["0644", "0600", "0755", "0444"],
                _ => &["0755", "0700"],
            };
            vec![path, paths.of(modes)]
        }
        "utimes" => vec![paths.one(any), paths.of(&TIMES), paths.of(&TIMES)],
        "readdir" | "sync-dir" => vec![paths.one(is_dir)],
        "stat" => vec![paths.one(any)],
        "checkout" => vec![paths.of(&["0", "1", "2"])],
        "snapshot" | "commit" | "restart" => vec![],
        other => panic!("no way to make a step of {other:?}"),
    };
    std::iter::once(verb.to_owned())
        .chain(arguments)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether the rules of the first tree ignore a new file at `path`.
fn is_ignored(path: &str) -> bool {
    path.ends_with(".env") || path.split('/').any(|name| name == "target")
}

struct Paths<'a, 'b> {
    rng: &'a mut Rng,
    view: &'a View<'b>,
}

impl Paths<'_, '_> {
    fn of(&mut self, from: &[&str]) -> String {
        self.rng.pick(from).to_owned()
    }

    fn seed(&mut self) -> String {
        self.rng.below(1000).to_string()
    }

    /// A path that is there and that `wanted` accepts; one time in ten, or
    /// when there is none, any path.
    fn one(&mut self, wanted: impl Fn(&Node) -> bool) -> String {
        let blind = self.rng.below(10) == 0;
        let there: Vec<&str> = (self.view.nodes.iter())
            .filter(|(_, node)| blind || wanted(node))
            .map(|(path, _)| path.as_str())
            .collect();
        if there.is_empty() || (blind && self.rng.below(2) == 0) {
            return self.fresh();
        }
        self.of(&there)
    }

    /// A name, taken or not, in a directory that is there.
    fn fresh(&mut self) -> String {
        const DEEPEST: usize = 3;
        let dirs: Vec<&str> = (self.view.nodes.iter())
            .filter(|(path, node)| {
                matches!(node, Node::Dir { .. }) && path.split('/').count() < DEEPEST
            })
            .map(|(path, _)| path.as_str())
            .chain([""])
            .collect();
        let name = self.rng.pick(&NAMES);
        match self.of(&dirs).as_str() {
            "" => name.to_owned(),
            dir => format!("{dir}/{name}"),
        }
    }
}
