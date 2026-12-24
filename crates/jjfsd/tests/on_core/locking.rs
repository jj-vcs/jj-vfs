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

//! The inode store of the default dispatcher. A test may read the changed names
//! of a directory from it, and those the workspace has, too. All else in it,
//! and what its lock keeps out, is [`only_in_the_default_one`].

use std::any::Any;
use std::ffi::OsStr;
use std::ops::DerefMut;

use real_jjfsd::local_file::LocalFile;
use real_jjfsd::nodes::Reach;
use real_jjfsd::nodes::Reachable;

use crate::backends::jj_directory::JjDirectory;
use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::vfs_core::VfsCore;
use crate::vfs_core::only_in_the_default_one;

pub struct Store<'a>(pub(crate) &'a VfsCore);

pub struct Locked<'a> {
    fs: &'a VfsCore,
    read: Option<Inode>,
}

pub struct Inode {
    pub kind: InodeKind,
    /// Not known here, and nothing fills it: see [`Locked::get`].
    pub parents: Vec<INodeNo>,
}

pub enum InodeKind {
    Directory {
        backend: Directory,
    },
    #[expect(dead_code, reason = "a test looks for it, and fails before that")]
    File {
        backend: File,
    },
}

pub struct Directory(JjDirectory);

pub struct File;

pub fn lock_all(store: Store<'_>) -> VfsResult<Locked<'_>> {
    Ok(Locked {
        fs: store.0,
        read: None,
    })
}

impl Locked<'_> {
    /// The directory `ino`. No test gets a file but to break it.
    pub fn get_mut(&mut self, ino: INodeNo) -> VfsResult<&mut Inode> {
        let changes = self.fs.workspace().changed_names(ino.into())?;
        let backend = Directory(JjDirectory::with_changes(changes));
        Ok(self.read.insert(Inode {
            kind: InodeKind::Directory { backend },
            parents: Vec::new(),
        }))
    }

    /// Asked for the parents of an inode only, which the store alone has.
    pub fn get(&self, _: INodeNo) -> VfsResult<&Inode> {
        only_in_the_default_one("the parents of an inode")
    }
}

/// It locks nothing, so a test that holds it for that must not pass.
impl Drop for Locked<'_> {
    fn drop(&mut self) {
        if self.read.is_none() && !std::thread::panicking() {
            only_in_the_default_one("the lock of the inode store");
        }
    }
}

impl Reachable for Locked<'_> {
    fn reach_of(&self, _: INodeNo) -> Option<Reach> {
        only_in_the_default_one("a cleanup that is asked for")
    }

    fn detach(&mut self, _: INodeNo, _: INodeNo) {}

    fn unreached_file(&mut self, _: INodeNo) -> Option<impl DerefMut<Target = LocalFile>> {
        None::<&mut LocalFile>
    }
}

impl Directory {
    pub fn remove_child_to_replace(
        &mut self,
        _: &FsContext<'_>,
        _: &OsStr,
        _: INodeNo,
        _: FileType,
    ) -> VfsResult<INodeNo> {
        only_in_the_default_one("a rename whose steps a test makes")
    }

    pub fn add_child(
        &mut self,
        _: &FsContext<'_>,
        _: &OsStr,
        _: INodeNo,
        _: FileType,
    ) -> VfsResult<()> {
        only_in_the_default_one("a rename whose steps a test makes")
    }

    pub fn as_any(&self) -> Option<&dyn Any> {
        Some(&self.0)
    }
}

impl File {
    pub fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        only_in_the_default_one("the backend of a file")
    }
}
