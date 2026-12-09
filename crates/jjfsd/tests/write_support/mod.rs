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

//! Shared set-up for the `write_*` tests: a `FakeCas`, an overlay in a
//! temporary state directory, and a context carrying both.

#![allow(dead_code)]

use std::sync::Arc;

use core_vfs::clock::RealClock;
use core_vfs::extensions::Extensions;
use core_vfs::extensions::ExtensionsBuilder;
use core_vfs::fs_context::FsContext;
use core_vfs::user_context::UserContext;
use jjfsd::cas::CasClient;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::control::DirtyReceiver;
use jjfsd::control::DirtySignal;
use jjfsd::fake_cas::FakeCas;
use jjfsd::overlay::Overlay;

pub fn workspace() -> WorkspaceRef {
    WorkspaceRef::new("repo", "default")
}

pub fn owner() -> UserContext {
    UserContext::new(1000, 1000)
}

/// The extensions jjfsd registers: the client, the workspace and the
/// overlay.
pub fn extensions(cas: &Arc<FakeCas>, overlay: &Arc<Overlay>) -> ExtensionsBuilder {
    let client: Arc<dyn CasClient> = cas.clone();
    ExtensionsBuilder::new()
        .with(client)
        .with(workspace())
        .with(overlay.clone())
}

pub struct Env {
    pub cas: Arc<FakeCas>,
    pub overlay: Arc<Overlay>,
    pub receiver: DirtyReceiver,
    pub rt: tokio::runtime::Runtime,
    pub extensions: Extensions,
    pub clock: RealClock,
    pub state_dir: tempfile::TempDir,
}

impl Env {
    /// An environment whose overlay sits on `root_tree_id`.
    pub fn new(cas: Arc<FakeCas>, root_tree_id: TreeId) -> Self {
        let state_dir = tempfile::tempdir().unwrap();
        let (signal, receiver) = DirtySignal::new();
        let overlay = Arc::new(Overlay::new(state_dir.path(), root_tree_id, signal).unwrap());
        let extensions = extensions(&cas, &overlay).build();
        Self {
            cas,
            overlay,
            receiver,
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
            extensions,
            clock: RealClock,
            state_dir,
        }
    }

    pub fn context(&self) -> FsContext<'_> {
        FsContext {
            user_context: owner(),
            clock: &self.clock,
            extensions: &self.extensions,
            rt: self.rt.handle(),
        }
    }

    /// Number of `WorkspaceDirty` signals raised and not yet consumed.
    pub fn drain_signals(&mut self) -> usize {
        let mut count = 0;
        while self.receiver.try_recv().is_some() {
            count += 1;
        }
        count
    }
}

/// A whole jjfsd filesystem without a kernel mount: vfs_core over a
/// `JjDirectory` root, driven through the `Filesystem` trait as the FUSE
/// adapter would drive it.
pub struct Mount {
    pub env: Env,
    pub fs: Arc<core_vfs::vfs_core::VfsCore>,
}

pub fn file(name: &str, id: jjfsd::cas::FileId) -> jjfsd::cas::TreeEntry {
    jjfsd::cas::TreeEntry {
        name: name.to_owned(),
        kind: jjfsd::cas::TreeEntryKind::File {
            file_id: id,
            executable: false,
            size: None,
        },
    }
}

pub fn tree(name: &str, id: TreeId) -> jjfsd::cas::TreeEntry {
    jjfsd::cas::TreeEntry {
        name: name.to_owned(),
        kind: jjfsd::cas::TreeEntryKind::Tree { tree_id: id },
    }
}

pub fn symlink(name: &str, id: jjfsd::cas::SymlinkId) -> jjfsd::cas::TreeEntry {
    jjfsd::cas::TreeEntry {
        name: name.to_owned(),
        kind: jjfsd::cas::TreeEntryKind::Symlink {
            symlink_id: id,
            target: None,
        },
    }
}

pub fn dir_attr() -> core_vfs::types::BackendAttr {
    core_vfs::types::BackendAttr {
        perm: 0o755,
        kind: core_vfs::types::FileType::Directory,
        ..core_vfs::types::BackendAttr::default_for_file()
    }
}

/// The fixture most tests start from:
///
/// ```text
/// a.txt        "alpha"
/// src/lib.rs   "lib"
/// src/main.rs  "main"
/// src/deep/x   "x"
/// link ->      "a.txt"
/// ```
pub fn fixture() -> (Arc<FakeCas>, TreeId) {
    let cas = Arc::new(FakeCas::new());
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let root = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    (cas, root)
}

impl Mount {
    pub fn new(cas: Arc<FakeCas>, root_tree_id: TreeId) -> Self {
        use jjfsd::backends::jj_directory::JjDirectory;
        use jjfsd::backends::jj_directory::JjHydrator;
        use jjfsd::backends::jj_directory::JjNotHydrated;

        let env = Env::new(cas.clone(), root_tree_id.clone());
        let root = JjDirectory::new(
            JjNotHydrated {
                origin_path: String::new(),
                tree_id: root_tree_id,
            },
            dir_attr(),
            JjHydrator,
        );
        let fs = Arc::new(core_vfs::vfs_core::VfsCore::new(
            Box::new(root),
            owner(),
            extensions(&cas, &env.overlay),
            Arc::new(RealClock),
            env.rt.handle().clone(),
        ));
        Self { env, fs }
    }

    pub fn fixture() -> Self {
        let (cas, root) = fixture();
        Self::new(cas, root)
    }

    fn split(path: &str) -> (&str, &str) {
        match path.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", path),
        }
    }

    /// The inode at `path` ("" is the root).
    pub fn ino(&self, path: &str) -> core_vfs::types::INodeNo {
        use core_vfs::filesystem::Filesystem as _;
        let mut ino = core_vfs::types::INodeNo::ROOT;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            ino = self.fs.lookup(owner(), ino, name.as_ref()).unwrap().ino;
        }
        ino
    }

    pub fn try_ino(&self, path: &str) -> core_vfs::error::VfsResult<core_vfs::types::INodeNo> {
        use core_vfs::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        Ok(self.fs.lookup(owner(), parent, name.as_ref())?.ino)
    }

    pub fn read(&self, path: &str) -> Vec<u8> {
        use core_vfs::filesystem::Filesystem as _;
        let ino = self.ino(path);
        let opened = self
            .fs
            .open(
                owner(),
                ino,
                core_vfs::types::OpenFlags::new(libc::O_RDONLY),
            )
            .unwrap();
        let data = self.fs.read(owner(), ino, opened.fh, 0, 1 << 20).unwrap();
        self.fs.release(owner(), ino, opened.fh).unwrap();
        data
    }

    /// Opens `path` for writing, creating it if missing; returns the inode
    /// and the open handle.
    pub fn open_write(
        &self,
        path: &str,
    ) -> (core_vfs::types::INodeNo, core_vfs::types::FileHandle) {
        use core_vfs::filesystem::Filesystem as _;
        let flags = core_vfs::types::OpenFlags::new(libc::O_RDWR);
        match self.try_ino(path) {
            Ok(ino) => (ino, self.fs.open(owner(), ino, flags).unwrap().fh),
            Err(_) => {
                let (parent, name) = Self::split(path);
                let parent = self.ino(parent);
                let (attr, opened) = self
                    .fs
                    .create(owner(), parent, name.as_ref(), 0o100644, 0o022, flags)
                    .unwrap();
                (attr.ino, opened.fh)
            }
        }
    }

    /// Replaces the content of `path` (creating it), like `echo > path`.
    pub fn write(&self, path: &str, content: &[u8]) {
        use core_vfs::filesystem::Filesystem as _;
        let (ino, fh) = self.open_write(path);
        let changes = core_vfs::filesystem::SetAttrRequest {
            size: Some(0),
            ..Default::default()
        };
        self.fs.setattr(owner(), ino, Some(fh), changes).unwrap();
        self.fs.write(owner(), ino, fh, 0, content).unwrap();
        self.fs.release(owner(), ino, fh).unwrap();
    }

    pub fn mkdir(&self, path: &str) {
        use core_vfs::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        self.fs
            .mkdir(owner(), parent, name.as_ref(), 0o40755, 0o022)
            .unwrap();
    }

    pub fn symlink(&self, path: &str, target: &str) {
        use core_vfs::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        self.fs
            .symlink(owner(), parent, name.as_ref(), target.as_ref())
            .unwrap();
    }

    pub fn unlink(&self, path: &str) {
        use core_vfs::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        self.fs.unlink(owner(), parent, name.as_ref()).unwrap();
    }

    pub fn rmdir(&self, path: &str) -> core_vfs::error::VfsResult<()> {
        use core_vfs::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        self.fs.rmdir(owner(), parent, name.as_ref())
    }

    pub fn rename(&self, from: &str, to: &str) {
        use core_vfs::filesystem::Filesystem as _;
        let (from_parent, from_name) = Self::split(from);
        let (to_parent, to_name) = Self::split(to);
        let from_parent = self.ino(from_parent);
        let to_parent = self.ino(to_parent);
        self.fs
            .rename(
                owner(),
                from_parent,
                from_name.as_ref(),
                to_parent,
                to_name.as_ref(),
                core_vfs::types::RenameFlags::new(0),
            )
            .unwrap();
    }

    /// Sorted names of the directory at `path`.
    pub fn list(&self, path: &str) -> Vec<String> {
        use core_vfs::filesystem::Filesystem as _;
        let ino = self.ino(path);
        let opened = self
            .fs
            .opendir(
                owner(),
                ino,
                core_vfs::types::OpenFlags::new(libc::O_RDONLY),
            )
            .unwrap();
        let mut names = Vec::new();
        self.fs
            .readdir(owner(), ino, opened.fh, 0, &mut |_, _, _, name| {
                let name = name.to_string_lossy().into_owned();
                if name != "." && name != ".." {
                    names.push(name);
                }
                false
            })
            .unwrap();
        self.fs.releasedir(owner(), ino, opened.fh).unwrap();
        names.sort();
        names
    }

    /// The changed names the directory at `path` records, with what its
    /// base tree had there.
    pub fn changes(&self, path: &str) -> Vec<(String, Option<core_vfs::types::FileType>)> {
        use jjfsd::backends::jj_directory::JjDirectory;
        let ino = self.ino(path);
        let mut locked = core_vfs::locking::lock_all(self.fs.store()).unwrap();
        let inode = locked.get_mut(ino).unwrap();
        let core_vfs::inode::InodeKind::Directory { backend } = &mut inode.kind else {
            panic!("{path} is not a directory");
        };
        let directory = backend
            .as_any()
            .and_then(|any| any.downcast_ref::<JjDirectory>())
            .expect("a JjDirectory");
        directory
            .changes()
            .iter()
            .map(|(name, change)| (name.to_string_lossy().into_owned(), change.base_kind))
            .collect()
    }
}
