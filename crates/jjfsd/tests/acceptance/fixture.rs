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

//! Trees for the fake jj-daemon to serve, written as paths.
//!
//! A [`Tree`] is a list of paths with what is at each; [`Tree::load`] stores
//! its objects in the fake and returns the root tree id, which a subject
//! mounts or checks out. Ids are made up from the content, so loading the
//! same tree twice gives the same id.
//! A file or a symlink has the id that the fake gives to an upload of the same
//! content, as with the real jj-daemon.

use std::collections::BTreeMap;

use jjfsd_proto::v1alpha::FileEntry;
use jjfsd_proto::v1alpha::SymlinkEntry;
use jjfsd_proto::v1alpha::TreeEntry;
use jjfsd_proto::v1alpha::TreeRef;
use jjfsd_proto::v1alpha::tree_entry::Kind;

use crate::grpc_common::Fake;
use crate::grpc_common::id_of;

/// What a tree holds at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    File {
        bytes: Vec<u8>,
        executable: bool,
    },
    Symlink {
        target: String,
    },
    /// A directory with no entries; a directory with entries needs none.
    EmptyDir,
}

/// A tree, by path. Parent directories are implied.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    entries: BTreeMap<String, Entry>,
}

impl Tree {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn file(mut self, path: &str, bytes: impl Into<Vec<u8>>) -> Self {
        let bytes = bytes.into();
        self.entries.insert(
            path.to_owned(),
            Entry::File {
                bytes,
                executable: false,
            },
        );
        self
    }

    pub fn executable(mut self, path: &str, bytes: impl Into<Vec<u8>>) -> Self {
        let bytes = bytes.into();
        self.entries.insert(
            path.to_owned(),
            Entry::File {
                bytes,
                executable: true,
            },
        );
        self
    }

    pub fn symlink(mut self, path: &str, target: &str) -> Self {
        self.entries.insert(
            path.to_owned(),
            Entry::Symlink {
                target: target.to_owned(),
            },
        );
        self
    }

    pub fn empty_dir(mut self, path: &str) -> Self {
        self.entries.insert(path.to_owned(), Entry::EmptyDir);
        self
    }

    /// The tree without `path` (a file, a symlink, or a directory and
    /// everything below it).
    pub fn without(mut self, path: &str) -> Self {
        let below = format!("{path}/");
        self.entries
            .retain(|name, _| name != path && !name.starts_with(&below));
        self
    }

    /// The entries below `path`, as a tree of their own: loading it gives
    /// the id the fake serves for that directory.
    pub fn subtree(&self, path: &str) -> Tree {
        let below = format!("{path}/");
        Tree {
            entries: self
                .entries
                .iter()
                .filter_map(|(name, entry)| {
                    name.strip_prefix(&below)
                        .map(|rest| (rest.to_owned(), entry.clone()))
                })
                .collect(),
        }
    }

    /// What is at each path.
    pub fn entries(&self) -> &BTreeMap<String, Entry> {
        &self.entries
    }

    /// Stores every object of the tree in `fake`; returns the root tree id.
    pub fn load(&self, fake: &Fake) -> Vec<u8> {
        let mut root = Dir::default();
        for (path, entry) in &self.entries {
            let mut dir = &mut root;
            let mut names = path.split('/').peekable();
            while let Some(name) = names.next() {
                if names.peek().is_none() {
                    match entry {
                        Entry::EmptyDir => {
                            dir.dirs.entry(name.to_owned()).or_default();
                        }
                        other => {
                            dir.leaves.insert(name.to_owned(), other.clone());
                        }
                    }
                } else {
                    dir = dir.dirs.entry(name.to_owned()).or_default();
                }
            }
        }
        store(&root, fake)
    }
}

#[derive(Default)]
struct Dir {
    dirs: BTreeMap<String, Dir>,
    leaves: BTreeMap<String, Entry>,
}

fn store(dir: &Dir, fake: &Fake) -> Vec<u8> {
    let mut entries = Vec::new();
    for (name, child) in &dir.dirs {
        entries.push(TreeEntry {
            name: name.clone(),
            kind: Some(Kind::Tree(TreeRef {
                tree_id: store(child, fake),
            })),
        });
    }
    for (name, leaf) in &dir.leaves {
        let kind = match leaf {
            Entry::File { bytes, executable } => {
                let file_id = id_of(bytes);
                fake.files
                    .lock()
                    .unwrap()
                    .insert(file_id.clone(), bytes.clone());
                Kind::File(FileEntry {
                    file_id,
                    executable: *executable,
                    size: Some(bytes.len() as u64),
                })
            }
            Entry::Symlink { target } => {
                let symlink_id = id_of(target.as_bytes());
                fake.symlinks
                    .lock()
                    .unwrap()
                    .insert(symlink_id.clone(), target.clone());
                Kind::Symlink(SymlinkEntry {
                    symlink_id,
                    target: None,
                })
            }
            Entry::EmptyDir => unreachable!("directories are in `dirs`"),
        };
        entries.push(TreeEntry {
            name: name.clone(),
            kind: Some(kind),
        });
    }
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let encoded: Vec<u8> = format!("{entries:?}").into_bytes();
    let tree_id = tree_id_of(&encoded);
    fake.trees.lock().unwrap().insert(tree_id.clone(), entries);
    tree_id
}

/// A made-up id: FNV-1a of the bytes. Only the fake reads it.
fn tree_id_of(bytes: &[u8]) -> Vec<u8> {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("tree-{hash:016x}-{}", bytes.len()).into_bytes()
}

/// The committed `.gitignore` of [`workspace_tree`].
pub const IGNORE_RULES: &str = "target/\n*.env\n";

/// The tree the workspace operation scenarios start from: a `.gitignore`
/// that ignores `target/` and `*.env`, a tracked file that the rules ignore
/// (`src/local.env`), and ordinary files, a symlink and a nested directory.
pub fn workspace_tree() -> Tree {
    Tree::new()
        .file(".gitignore", IGNORE_RULES)
        .file("a.txt", "alpha")
        .file("src/lib.rs", "lib")
        .file("src/main.rs", "main")
        .file("src/deep/x", "x")
        .file("src/local.env", "SECRET")
        .symlink("link", "a.txt")
}

/// The id the fake serves a file with `bytes` under.
pub fn file_id(bytes: &[u8]) -> Vec<u8> {
    id_of(bytes)
}
