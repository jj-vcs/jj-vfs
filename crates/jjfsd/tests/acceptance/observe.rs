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

//! What a scenario reads from a mount: only values a user of the mount can
//! see, so that two implementations can be compared on them.
//!
//! [`walk`] and [`Node`] give values that are the same in every run (kind,
//! permission bits, bytes, symlink targets, names). [`Identity`] is the inode
//! number, which differs between runs: compare identities only with each
//! other, within one run.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

/// What is at a path, as `lstat`, `read` and `readlink` see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    /// A directory and its permission bits.
    Dir { perm: u32 },
    /// A regular file, its permission bits and bytes.
    File { perm: u32, bytes: Vec<u8> },
    /// A symlink and its target.
    Symlink { target: String },
}

impl Node {
    pub fn dir(perm: u32) -> Self {
        Self::Dir { perm }
    }

    pub fn file(perm: u32, bytes: impl Into<Vec<u8>>) -> Self {
        Self::File {
            perm,
            bytes: bytes.into(),
        }
    }

    pub fn symlink(target: &str) -> Self {
        Self::Symlink {
            target: target.to_owned(),
        }
    }
}

/// The repository's `.jj` marker at the mount's root. [`walk`] leaves it
/// out: its contents name the mount, which differs between runs.
pub const MARKER: &str = ".jj";

/// Every path below `root` (relative, `/`-separated) with what is there,
/// but the marker. A directory's entries come from `readdir`, so a name
/// `readdir` misses is missing here too.
pub fn walk(root: &Path) -> io::Result<BTreeMap<String, Node>> {
    let mut found = BTreeMap::new();
    walk_into(root, "", &mut found)?;
    Ok(found)
}

fn walk_into(dir: &Path, prefix: &str, found: &mut BTreeMap<String, Node>) -> io::Result<()> {
    for name in listing(dir)? {
        if prefix.is_empty() && name == MARKER {
            continue;
        }
        let relative = format!("{prefix}{name}");
        let path = dir.join(&name);
        let node = node(&path)?;
        let is_dir = matches!(node, Node::Dir { .. });
        found.insert(relative.clone(), node);
        if is_dir {
            walk_into(&path, &format!("{relative}/"), found)?;
        }
    }
    Ok(())
}

/// What is at `path`, without following a symlink there.
pub fn node(path: &Path) -> io::Result<Node> {
    let metadata = fs::symlink_metadata(path)?;
    let perm = metadata.mode() & 0o7777;
    let kind = metadata.file_type();
    if kind.is_dir() {
        Ok(Node::Dir { perm })
    } else if kind.is_symlink() {
        let target = fs::read_link(path)?;
        Ok(Node::Symlink {
            target: target.to_string_lossy().into_owned(),
        })
    } else if kind.is_file() {
        Ok(Node::File {
            perm,
            bytes: fs::read(path)?,
        })
    } else {
        Err(io::Error::other(format!(
            "{path:?}: unexpected kind {kind:?}"
        )))
    }
}

/// The names in `dir`, sorted, without `.` and `..`.
pub fn listing(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}

/// The errno of a failed call, or `None` if it succeeded. An error without
/// an errno is a harness error.
pub fn errno<T>(result: io::Result<T>) -> Option<i32> {
    match result {
        Ok(_) => None,
        Err(error) => Some(
            error
                .raw_os_error()
                .unwrap_or_else(|| panic!("an error without an errno: {error}")),
        ),
    }
}

/// The inode a path names, by `lstat`. Valid only within one run.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
}

#[allow(dead_code)]
pub fn identity(path: &Path) -> io::Result<Identity> {
    let metadata = fs::symlink_metadata(path)?;
    Ok(Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}
