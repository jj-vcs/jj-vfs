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

//! [`ReadOperations`] called by something that is not FUSE: no mount, no
//! session, no request. It needs neither `/dev/fuse` nor `fusermount3`.

#[path = "common/tree.rs"]
mod tree;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;
use std::thread;

use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs_fuse::Answer;
use core_vfs_fuse::ReadOperations;

use crate::tree::HeldFs;
use crate::tree::Tree;

const ROOT: InodeId = InodeId::ROOT;

/// Copies everything below `directory` out of the file system, a few bytes at a
/// time, as an archiver or a server of another protocol would.
fn export(
    fs: &impl ReadOperations,
    op: &OpContext,
    directory: InodeId,
    at: &Path,
    into: &mut BTreeMap<PathBuf, Vec<u8>>,
) -> VfsResult<()> {
    let flags = OpenFlags::new(libc::O_RDONLY);
    let listing = fs.opendir(op, directory, flags).wait()?;
    let mut offset = 0;
    loop {
        let entries = fs.readdir(op, directory, listing, offset).wait()?;
        let Some(last) = entries.last() else { break };
        offset = last.next_offset;
        for entry in entries {
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let path = at.join(&entry.name);
            let found = fs.lookup(op, directory, &entry.name).wait()?;
            let LookupResult::Found(found) = found else {
                panic!("{path:?} is listed but not there");
            };
            assert_eq!(found.attr.ino, entry.ino);
            match entry.kind {
                FileType::Directory => export(fs, op, entry.ino, &path, into)?,
                FileType::Symlink => {
                    let target = fs.readlink(op, entry.ino).wait()?;
                    into.insert(path, target.into_encoded_bytes());
                }
                _ => {
                    let fh = fs.open(op, entry.ino, flags)?;
                    let mut content = Vec::new();
                    loop {
                        let offset = content.len() as u64;
                        let part = fs.read(op, entry.ino, fh, offset, 3).wait()?;
                        if part.is_empty() {
                            break;
                        }
                        content.extend(part);
                    }
                    fs.release(op, entry.ino, fh)?;
                    let size = fs.getattr(op, entry.ino).wait()?.attr.size;
                    assert_eq!(size, content.len() as u64);
                    into.insert(path, content);
                }
            }
        }
    }
    fs.releasedir(op, directory, listing)
}

fn tree() -> (Tree, BTreeMap<PathBuf, Vec<u8>>) {
    let tree = Tree::new((1000, 1000));
    let sub = tree.directory(ROOT, "sub");
    let mut expected = BTreeMap::new();
    // More than the core lists at a time.
    for n in 0..300 {
        let name = format!("file-{n}");
        tree.file(sub, &name, name.as_bytes());
        expected.insert(Path::new("sub").join(&name), name.into_bytes());
    }
    tree.symlink(ROOT, "link", "sub/file-1");
    expected.insert("link".into(), b"sub/file-1".into());
    (tree, expected)
}

#[test]
fn a_caller_that_is_not_fuse_reads_a_bare_core() {
    let (tree, expected) = tree();
    let mut exported = BTreeMap::new();
    export(&tree.core, &tree.op, ROOT, Path::new(""), &mut exported).unwrap();
    assert_eq!(exported, expected);
}

/// It chooses itself where to wait.
#[test]
fn a_caller_that_is_not_fuse_waits_for_answers() {
    let (tree, expected) = tree();
    let op = tree.op;
    let fs = HeldFs::new(tree);
    let name = OsStr::new("link");
    fs.update(|state| {
        state.held_names.insert(name.to_owned());
    });
    let exporter = fs.clone();
    let export = thread::spawn(move || {
        let mut exported = BTreeMap::new();
        export(&exporter, &op, ROOT, Path::new(""), &mut exported).map(|()| exported)
    });
    fs.wait("the lookup", |state| state.started == 1);
    // An answer that is not wanted any more is dropped.
    let Answer::Pending(unwanted) = fs.lookup(&op, ROOT, name) else {
        panic!("the answer does not wait");
    };
    drop(unwanted);
    assert_eq!(fs.state().given_up, 1);
    fs.release_all();
    assert_eq!(export.join().unwrap().unwrap(), expected);
}
