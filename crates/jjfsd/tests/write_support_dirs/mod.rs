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

//! A whole jjfsd filesystem without a kernel mount, for the `write_*` tests
//! from the directory mutations on.

#![allow(dead_code)]

use std::sync::Arc;

use core_vfs_reimpl::clock::RealClock;
use jjfsd::cas::TreeId;
use jjfsd::fake_cas::FakeCas;

use crate::write_support::Env;
use crate::write_support::extensions;
use crate::write_support::owner;

/// A whole jjfsd filesystem without a kernel mount: vfs_core over a
/// `JjDirectory` root, driven through the `Filesystem` trait as the FUSE
/// adapter would drive it.
pub struct Mount {
    pub env: Env,
    pub fs: Arc<core_vfs_reimpl::vfs_core::VfsCore>,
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

pub fn dir_attr() -> core_vfs_reimpl::types::BackendAttr {
    core_vfs_reimpl::types::BackendAttr {
        perm: 0o755,
        kind: core_vfs_reimpl::types::FileType::Directory,
        ..core_vfs_reimpl::types::BackendAttr::default_for_file()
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

/// [`fixture`] plus a committed root `.gitignore` of `rules`.
pub fn fixture_with_rules(rules: &str) -> (Arc<FakeCas>, TreeId) {
    let cas = Arc::new(FakeCas::new());
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let root = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(rules.as_bytes())),
        file("a.txt", cas.insert_file(b"alpha")),
        tree("src", src),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    (cas, root)
}

impl Mount {
    pub fn new(cas: Arc<FakeCas>, root_tree_id: TreeId) -> Self {
        let env = Env::new(cas.clone(), root_tree_id.clone());
        Self::with_env(env, cas, root_tree_id)
    }

    /// A mount on which no `Settings` have been applied yet.
    pub fn new_unset(cas: Arc<FakeCas>, root_tree_id: TreeId) -> Self {
        let env = Env::new_unset_in(
            cas.clone(),
            root_tree_id.clone(),
            tempfile::tempdir().unwrap(),
        );
        Self::with_env(env, cas, root_tree_id)
    }

    /// A mount over an existing state directory, as a start of jjfsd there.
    pub fn over(cas: Arc<FakeCas>, root_tree_id: TreeId, state_dir: tempfile::TempDir) -> Self {
        let env = Env::new_in(cas.clone(), root_tree_id.clone(), state_dir);
        Self::with_env(env, cas, root_tree_id)
    }

    /// Stops the mount and starts a new one on `root_tree_id` over the same
    /// state directory, as a restart of jjfsd does.
    pub fn restart(self, root_tree_id: TreeId) -> Self {
        let Self { env, fs } = self;
        drop(fs);
        let Env {
            cas,
            overlay,
            state_dir,
            extensions,
            ..
        } = env;
        drop((overlay, extensions));
        let env = Env::new_in(cas.clone(), root_tree_id.clone(), state_dir);
        Self::with_env(env, cas, root_tree_id)
    }

    /// A crash and a new start: a new jjfsd on `root_tree_id` over a copy of
    /// the state directory as it is now, without the shutdown that writes
    /// queued index lines.
    pub fn crash(self, root_tree_id: TreeId) -> Self {
        fn copy(from: &std::path::Path, to: &std::path::Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy(&entry.path(), &target);
                } else {
                    std::fs::copy(entry.path(), &target).unwrap();
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        copy(self.env.state_dir.path(), dir.path());
        let cas = self.env.cas.clone();
        std::mem::forget(self);
        let env = Env::new_in(cas.clone(), root_tree_id.clone(), dir);
        Self::with_env(env, cas, root_tree_id)
    }

    fn with_env(env: Env, cas: Arc<FakeCas>, root_tree_id: TreeId) -> Self {
        use jjfsd::backends::jj_directory::JjDirectory;
        use jjfsd::backends::jj_directory::JjHydrator;
        use jjfsd::backends::jj_directory::JjNotHydrated;

        let root = JjDirectory::new(
            JjNotHydrated {
                origin_path: String::new(),
                tree_id: root_tree_id,
            },
            dir_attr(),
            JjHydrator,
        );
        let fs = Arc::new(core_vfs_reimpl::vfs_core::VfsCore::new(
            Box::new(root),
            owner(),
            extensions(&cas, &env.overlay),
            Arc::new(RealClock),
            env.rt.handle().clone(),
        ));
        // As jjfsd's start does, before anything is served.
        jjfsd::snapshot::restore_hard_links(&fs).unwrap();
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
    pub fn ino(&self, path: &str) -> core_vfs_reimpl::types::INodeNo {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let mut ino = core_vfs_reimpl::types::INodeNo::ROOT;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            ino = self.fs.lookup(owner(), ino, name.as_ref()).unwrap().ino;
        }
        ino
    }

    pub fn try_ino(
        &self,
        path: &str,
    ) -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::types::INodeNo> {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        Ok(self.fs.lookup(owner(), parent, name.as_ref())?.ino)
    }

    pub fn read(&self, path: &str) -> Vec<u8> {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let ino = self.ino(path);
        let opened = self
            .fs
            .open(
                owner(),
                ino,
                core_vfs_reimpl::types::OpenFlags::new(libc::O_RDONLY),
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
    ) -> (
        core_vfs_reimpl::types::INodeNo,
        core_vfs_reimpl::types::FileHandle,
    ) {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let flags = core_vfs_reimpl::types::OpenFlags::new(libc::O_RDWR);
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
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let (ino, fh) = self.open_write(path);
        let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
            size: Some(0),
            ..Default::default()
        };
        self.fs.setattr(owner(), ino, Some(fh), changes).unwrap();
        self.fs.write(owner(), ino, fh, 0, content).unwrap();
        self.fs.release(owner(), ino, fh).unwrap();
    }

    pub fn mkdir(&self, path: &str) {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        self.fs
            .mkdir(owner(), parent, name.as_ref(), 0o40755, 0o022)
            .unwrap();
    }

    pub fn symlink(&self, path: &str, target: &str) {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        self.fs
            .symlink(owner(), parent, name.as_ref(), target.as_ref())
            .unwrap();
    }

    pub fn unlink(&self, path: &str) {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        self.fs.unlink(owner(), parent, name.as_ref()).unwrap();
    }

    pub fn rmdir(&self, path: &str) -> core_vfs_reimpl::error::VfsResult<()> {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let (parent, name) = Self::split(path);
        let parent = self.ino(parent);
        self.fs.rmdir(owner(), parent, name.as_ref())
    }

    pub fn rename(&self, from: &str, to: &str) {
        use core_vfs_reimpl::filesystem::Filesystem as _;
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
                core_vfs_reimpl::types::RenameFlags::new(0),
            )
            .unwrap();
    }

    /// `link(from, to)`: a hard link.
    pub fn link(
        &self,
        from: &str,
        to: &str,
    ) -> core_vfs_reimpl::error::VfsResult<core_vfs_reimpl::filesystem::FileAttr> {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let ino = self.ino(from);
        let (to_parent, to_name) = Self::split(to);
        let to_parent = self.ino(to_parent);
        self.fs.link(owner(), ino, to_parent, to_name.as_ref())
    }

    /// The attributes of `path`.
    pub fn attr(&self, path: &str) -> core_vfs_reimpl::filesystem::FileAttr {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        self.fs.getattr(owner(), self.ino(path), None).unwrap()
    }

    /// Sorted names of the directory at `path`.
    pub fn list(&self, path: &str) -> Vec<String> {
        use core_vfs_reimpl::filesystem::Filesystem as _;
        let ino = self.ino(path);
        let opened = self
            .fs
            .opendir(
                owner(),
                ino,
                core_vfs_reimpl::types::OpenFlags::new(libc::O_RDONLY),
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
    pub fn changes(&self, path: &str) -> Vec<(String, Option<core_vfs_reimpl::types::FileType>)> {
        use jjfsd::backends::jj_directory::JjDirectory;
        let ino = self.ino(path);
        let mut locked = core_vfs_reimpl::locking::lock_all(self.fs.store()).unwrap();
        let inode = locked.get_mut(ino).unwrap();
        let core_vfs_reimpl::inode::InodeKind::Directory { backend } = &mut inode.kind else {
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
