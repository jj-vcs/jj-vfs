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

//! What the tests of a jjfsd that dies in the middle of a rename share.
//! Compiled into each of them, which does not use every item.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::sync::RwLockReadGuard;

use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;

use crate::write_support::owner;
use crate::write_support_dirs::Mount;

/// Held shared by a test while it locks state directories, and alone while
/// one spawns a process: a child holds its parent's descriptors, so the locks
/// with them, until it execs.
pub static SPAWNING: RwLock<()> = RwLock::new(());

pub fn no_spawn() -> RwLockReadGuard<'static, ()> {
    SPAWNING.read().unwrap_or_else(PoisonError::into_inner)
}

/// What is at a path.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Node {
    Missing,
    File {
        content: Vec<u8>,
        perm: u16,
        /// Whether it is the inode of `h.o`, and how many names it has.
        linked_to_h: bool,
        nlink: u32,
    },
    Link(std::ffi::OsString),
    Dir {
        perm: u16,
        entries: BTreeMap<String, Node>,
    },
}

pub fn node(m: &Mount, path: &str) -> Node {
    // Name by name, as a directory above the entry may be missing too.
    let found = path.split('/').try_fold(INodeNo::ROOT, |dir, name| {
        m.fs.lookup(owner(), dir, name.as_ref())
            .map(|attr| attr.ino)
    });
    let Ok(ino) = found else {
        return Node::Missing;
    };
    let attr = m.fs.getattr(owner(), ino, None).unwrap();
    match attr.kind {
        FileType::Directory => Node::Dir {
            perm: attr.perm,
            entries: m
                .list(path)
                .into_iter()
                .filter(|name| name != "." && name != "..")
                .map(|name| {
                    let child = node(m, &format!("{path}/{name}"));
                    (name, child)
                })
                .collect(),
        },
        FileType::Symlink => Node::Link(m.fs.readlink(owner(), ino).unwrap()),
        _ => Node::File {
            content: m.read(path),
            perm: attr.perm,
            linked_to_h: m.try_ino("h.o").is_ok_and(|h| h == ino),
            nlink: attr.nlink,
        },
    }
}

pub fn lost(state_dir: &Path) -> Vec<String> {
    std::fs::read_dir(state_dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            name.starts_with("lost-").then_some(name)
        })
        .collect()
}

pub fn chmod(m: &Mount, path: &str, perm: u16) {
    let changes = SetAttrRequest {
        perm: Some(perm),
        ..Default::default()
    };
    m.fs.setattr(owner(), m.ino(path), None, changes).unwrap();
}

pub fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_symlink() {
            let to = std::fs::read_link(entry.path()).unwrap();
            std::os::unix::fs::symlink(to, &target).unwrap();
        } else if kind.is_dir() {
            copy(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}
