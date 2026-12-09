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

//! Shared fixtures for the `read_*` tests: a fixture tree in a `FakeCas`
//! and a walker that reads it back through the backends.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::sync::Arc;

use core_vfs::backends::DirectoryBackend;
use core_vfs::backends::FileBackend;
use core_vfs::backends::NewChild;
use core_vfs::backends::SymlinkBackend;
use core_vfs::clock::RealClock;
use core_vfs::extensions::Extensions;
use core_vfs::extensions::ExtensionsBuilder;
use core_vfs::fs_context::FsContext;
use core_vfs::inode_store::InodeAllocator;
use core_vfs::types::BackendAttr;
use core_vfs::types::FileType;
use core_vfs::types::OpenFlags;
use core_vfs::user_context::UserContext;
use jjfsd::backends::jj_directory::JjDirectory;
use jjfsd::backends::jj_directory::JjHydrator;
use jjfsd::backends::jj_directory::JjNotHydrated;
use jjfsd::cas::CasClient;
use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::fake_cas::FakeCas;

/// What the walker found at a path.
#[derive(Debug, PartialEq, Eq)]
pub enum Node {
    Dir,
    File {
        content: Vec<u8>,
        size: u64,
        perm: u16,
    },
    Symlink(String),
}

pub struct Env {
    pub rt: tokio::runtime::Runtime,
    pub cas: Arc<FakeCas>,
    pub workspace: WorkspaceRef,
    pub extensions: Extensions,
    pub clock: RealClock,
}

impl Env {
    pub fn new(cas: Arc<FakeCas>) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let workspace = WorkspaceRef::new("repo", "ws");
        let client: Arc<dyn CasClient> = cas.clone();
        let mut builder = ExtensionsBuilder::new();
        builder
            .insert(client)
            .insert(workspace.clone())
            .insert(InodeAllocator::new());
        Self {
            rt,
            cas,
            workspace,
            extensions: builder.build(),
            clock: RealClock,
        }
    }

    pub fn context(&self) -> FsContext<'_> {
        FsContext {
            user_context: UserContext::new(1000, 1000),
            clock: &self.clock,
            extensions: &self.extensions,
            rt: self.rt.handle(),
        }
    }

    pub fn root(&self, tree_id: TreeId) -> JjDirectory {
        let attr = BackendAttr {
            kind: FileType::Directory,
            perm: 0o755,
            ..BackendAttr::default_for_file()
        };
        JjDirectory::new(
            JjNotHydrated {
                origin_path: String::new(),
                tree_id,
            },
            attr,
            JjHydrator,
        )
    }
}

pub const SCRIPT: &[u8] = b"#!/bin/sh\necho hi\n";

pub fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn file(cas: &FakeCas, name: &str, content: &[u8], executable: bool, size: bool) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: cas.insert_file(content),
            executable,
            size: size.then_some(content.len() as u64),
        },
    }
}

fn symlink(cas: &FakeCas, name: &str, target: &str, inline: bool) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::Symlink {
            symlink_id: cas.insert_symlink(target),
            target: inline.then(|| target.to_owned()),
        },
    }
}

fn tree(cas: &FakeCas, name: &str, entries: Vec<TreeEntry>) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::Tree {
            tree_id: cas.insert_tree(entries),
        },
    }
}

/// The fixture: files with and without a known size, an executable, inline
/// and fetched symlinks, nested directories. Returns the root tree id and
/// the expected walk.
pub fn fixture(cas: &FakeCas) -> (TreeId, BTreeMap<String, Node>) {
    let big = pattern(1000);
    let deep = tree(
        cas,
        "deep",
        vec![
            file(cas, "c.txt", b"deep", false, false),
            symlink(cas, "lnk", "../a.txt", false),
        ],
    );
    let sub = tree(
        cas,
        "sub",
        vec![file(cas, "b.bin", &big, false, true), deep],
    );
    let root = cas.insert_tree(vec![
        file(cas, "a.txt", b"hello", false, true),
        file(cas, "run.sh", SCRIPT, true, false),
        symlink(cas, "link", "a.txt", true),
        sub,
    ]);
    let regular = |content: &[u8], perm| Node::File {
        content: content.to_vec(),
        size: content.len() as u64,
        perm,
    };
    let expected = BTreeMap::from([
        ("a.txt".to_owned(), regular(b"hello", 0o644)),
        ("run.sh".to_owned(), regular(SCRIPT, 0o755)),
        ("link".to_owned(), Node::Symlink("a.txt".to_owned())),
        ("sub".to_owned(), Node::Dir),
        ("sub/b.bin".to_owned(), regular(&big, 0o644)),
        ("sub/deep".to_owned(), Node::Dir),
        ("sub/deep/c.txt".to_owned(), regular(b"deep", 0o644)),
        (
            "sub/deep/lnk".to_owned(),
            Node::Symlink("../a.txt".to_owned()),
        ),
    ]);
    (root, expected)
}

/// Reads `bytes` of `file` in `piece`-sized reads.
pub fn read_all(file: &mut dyn FileBackend, ctx: &FsContext<'_>, piece: usize) -> Vec<u8> {
    let open = file.open(ctx, OpenFlags::new(libc::O_RDONLY)).unwrap();
    let mut out = Vec::new();
    let mut buffer = vec![0; piece];
    loop {
        let n = file
            .read(ctx, Some(open.fd.clone()), out.len() as i64, &mut buffer)
            .unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buffer[..n]);
    }
    out
}

/// Walks `dir` through readdir and lookup, reading every file and symlink.
pub fn walk(
    dir: &mut dyn DirectoryBackend,
    ctx: &FsContext<'_>,
    prefix: &str,
    out: &mut BTreeMap<String, Node>,
) {
    let handle = dir
        .opendir(ctx, OpenFlags::new(libc::O_RDONLY))
        .unwrap()
        .directory_handle;
    let mut names = Vec::new();
    dir.readdir(ctx, handle, 2, &mut |_, _, kind, name: &OsStr| {
        names.push((name.to_str().unwrap().to_owned(), kind));
        false
    })
    .unwrap();
    for (name, kind) in names {
        let path = format!("{prefix}{name}");
        let found = dir.lookup(ctx, OsStr::new(&name)).unwrap();
        match found.new_child.expect("first lookup hands the child over") {
            NewChild::Directory(mut child) => {
                assert_eq!(kind, FileType::Directory);
                assert_eq!(child.getattr(ctx).unwrap().kind, FileType::Directory);
                out.insert(path.clone(), Node::Dir);
                walk(&mut *child, ctx, &format!("{path}/"), out);
            }
            NewChild::File(mut child) => {
                assert_eq!(kind, FileType::RegularFile);
                let attr = child.getattr(ctx).unwrap();
                let content = read_all(&mut *child, ctx, 128 * 1024);
                out.insert(
                    path,
                    Node::File {
                        content,
                        size: attr.size,
                        perm: attr.perm,
                    },
                );
            }
            NewChild::Symlink(mut child) => {
                assert_eq!(kind, FileType::Symlink);
                // The kernel's lookup always runs getattr before readlink.
                assert_eq!(child.getattr(ctx).unwrap().kind, FileType::Symlink);
                let target = SymlinkBackend::readlink(&*child).unwrap();
                out.insert(path, Node::Symlink(target.into_string().unwrap()));
            }
        }
    }
}
