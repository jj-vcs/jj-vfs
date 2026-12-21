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
use std::fs;
use std::ops::Deref;
use std::ops::DerefMut;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::extensions::Extensions;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::inode_store::InodeAllocator;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::user_context::UserContext;
use jjfsd::backends::jj_directory::JjDirectory;
use jjfsd::backends::jj_directory::root_directory;
use jjfsd::backends::jj_directory::root_extensions;
use jjfsd::cas::CasClient;
use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::fake_cas::FakeCas;
use jjfsd::marker::MarkerConfig;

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

/// A `CasClient` that forces a small page size on `read_tree`, so hydration
/// pages through every tree (the hydrator itself asks for the server's
/// default).
pub struct PagingCas {
    pub inner: Arc<FakeCas>,
    pub page_size: u32,
    /// How long each `read_tree` takes before it answers (or fails).
    pub read_tree_delay: std::time::Duration,
}

#[async_trait::async_trait]
impl CasClient for PagingCas {
    async fn hello(&self) -> VfsResult<jjfsd::cas::HelloInfo> {
        self.inner.hello().await
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<jjfsd::cas::WorkspaceInfo>> {
        self.inner.list_workspaces().await
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        tree_id: &TreeId,
        page_token: &str,
        _page_size: u32,
    ) -> VfsResult<jjfsd::cas::TreePage> {
        tokio::time::sleep(self.read_tree_delay).await;
        self.inner
            .read_tree(workspace, repo_path, tree_id, page_token, self.page_size)
            .await
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &jjfsd::cas::FileId,
    ) -> VfsResult<u64> {
        self.inner.stat_file(workspace, repo_path, file_id).await
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &jjfsd::cas::FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        self.inner
            .read_file(workspace, repo_path, file_id, offset, length)
            .await
    }

    async fn write_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        length: Option<u64>,
        content: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
    ) -> VfsResult<jjfsd::cas::FileId> {
        self.inner
            .write_file(workspace, repo_path, length, content)
            .await
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        symlink_id: &jjfsd::cas::SymlinkId,
    ) -> VfsResult<String> {
        self.inner
            .read_symlink(workspace, repo_path, symlink_id)
            .await
    }

    async fn write_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        target: &str,
    ) -> VfsResult<jjfsd::cas::SymlinkId> {
        self.inner.write_symlink(workspace, repo_path, target).await
    }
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
        Self::with_marker(cas, None)
    }

    pub fn with_marker(cas: Arc<FakeCas>, marker: Option<MarkerConfig>) -> Self {
        let client: Arc<dyn CasClient> = cas.clone();
        Self::with_client(cas, client, marker)
    }

    /// `cas` is where tests look at the call log; `client` is what the
    /// backends call (a wrapper around `cas`, or `cas` itself).
    pub fn with_client(
        cas: Arc<FakeCas>,
        client: Arc<dyn CasClient>,
        marker: Option<MarkerConfig>,
    ) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let workspace = WorkspaceRef::new("repo", "ws");
        let mut builder = root_extensions(client, workspace.clone(), marker);
        builder.insert(InodeAllocator::new());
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
        root_directory(tree_id)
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

/// Whether the test may mount; panics instead of skipping when e2e is required.
pub fn can_mount() -> bool {
    let fuse = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .is_ok();
    let fusermount = ["fusermount3", "fusermount"].iter().any(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    });
    if fuse && fusermount {
        return true;
    }
    assert!(
        std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"),
        "FUSE is unavailable (/dev/fuse: {fuse}, fusermount: {fusermount}) and \
         JJ_VFS_REQUIRE_E2E=1"
    );
    eprintln!("skipping: FUSE is unavailable");
    false
}

/// A spawned `jjfsd` that is stopped, and its mount removed, however the test
/// ends: a failed assertion must not leave the process and its FUSE mount
/// behind. Derefs to the `Child`, so the test drives it as before.
pub struct Jjfsd {
    child: Child,
    mount: PathBuf,
}

impl Jjfsd {
    /// Spawns `command`, a jjfsd that mounts on `mount`.
    pub fn spawn(command: &mut Command, mount: &Path) -> Jjfsd {
        Jjfsd {
            child: command.spawn().unwrap(),
            mount: mount.to_owned(),
        }
    }
}

impl Deref for Jjfsd {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.child
    }
}

impl DerefMut for Jjfsd {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

impl Drop for Jjfsd {
    fn drop(&mut self) {
        // `try_wait` keeps the status of a reaped child, so a jjfsd the test
        // already waited for is never signalled again (its pid may be reused).
        if let Ok(None) = self.child.try_wait() {
            // SAFETY: kill has no memory-safety preconditions.
            unsafe {
                libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // A killed or crashed jjfsd leaves its mount behind; a clean exit
        // removed it already, and this fails quietly. `fusermount` runs only
        // when `fusermount3` is missing: `status()` is `Ok` whatever the exit
        // code.
        for fusermount in ["fusermount3", "fusermount"] {
            let status = Command::new(fusermount)
                .arg("-uz")
                .arg(&self.mount)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if status.is_ok() {
                break;
            }
        }
    }
}
