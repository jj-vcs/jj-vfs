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

//! What the target dispatcher shows is what the legacy one shows: the same
//! trees and files, read through both. Nothing is mounted.

mod read_support;

use std::sync::Arc;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::InMemoryDirectoryBackend;
use core_vfs::core_vfs::clock::RealClock;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::extensions::Extensions;
use core_vfs::core_vfs::fs_observer::FsObservers;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use core_vfs::core_vfs::inode_store::InodeStore;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs::core_vfs::vfs_core::VfsCore;
use core_vfs_reimpl::backends::FileBackend as _;
use core_vfs_reimpl::backends::SymlinkBackend as _;
use jjfsd::backends::jj_file::JjFile;
use jjfsd::backends::jj_symlink::JjSymlink;
use jjfsd::cas::CasClient;
use jjfsd::cas::FileId;
use jjfsd::cas::SymlinkId;
use jjfsd::content::HoldSlots;
use jjfsd::core_backends::InodeStates;
use jjfsd::core_backends::ObjectSource;
use jjfsd::core_backends::Reply;
use jjfsd::core_backends::TreeFile;
use jjfsd::core_backends::TreeSymlink;
use jjfsd::core_backends::Workspace;
use jjfsd::fake_cas::FakeCas;
use read_support::Env;
use read_support::SCRIPT;
use read_support::pattern;

const WINDOW: usize = 4 << 20;

/// The target dispatcher over the jj-daemon of `env`.
struct Target {
    workspace: Arc<Workspace>,
    states: Arc<InodeStates>,
    op: OpContext,
}

fn wait<T>(reply: Reply<T>) -> VfsResult<T> {
    match reply {
        Reply::Ready(result) => result,
        Reply::Pending(pending) => pending.run(),
    }
}

impl Target {
    fn new(env: &Env) -> Self {
        let op = OpContext::new(UserContext::new(1000, 1000));
        let store = Arc::new(InodeStore::new(SequentialInodeIdAllocator::new()));
        let root = InMemoryDirectoryBackend::new(InodeId::ROOT, 0o755, SystemTime::UNIX_EPOCH);
        store.store_inode(Inode::new(
            &op.user,
            InodeId::ROOT,
            Vec::new(),
            InodeKind::Directory {
                backend: Box::new(root),
            },
            FileType::Directory,
        ));
        let core = VfsCore::new(
            env.rt.handle().clone(),
            Arc::new(RealClock),
            store.clone(),
            Arc::new(Extensions::empty()),
            Arc::new(FsObservers::empty()),
        );
        let states = InodeStates::new(store, None);
        let client = env.extensions.require::<Arc<dyn CasClient>>().unwrap();
        let source = ObjectSource::new(
            client.clone(),
            env.workspace.clone(),
            HoldSlots::new(16),
            env.rt.handle().clone(),
        );
        Self {
            workspace: Workspace::new(core, states.clone(), source),
            states,
            op,
        }
    }

    fn file(&self, file: TreeFile) -> InodeId {
        let staged = self.states.stage_file(InodeId::ROOT, file).unwrap();
        staged.publish(&self.op.user)
    }

    fn symlink(&self, symlink: TreeSymlink) -> InodeId {
        let staged = self.states.stage_symlink(InodeId::ROOT, symlink).unwrap();
        staged.publish(&self.op.user)
    }
}

/// The bytes of one read through the legacy backend, which stops at the end of
/// a window.
fn legacy_read(env: &Env, file: &mut JjFile, offset: usize, len: usize) -> Vec<u8> {
    let mut buffer = vec![0; len];
    let mut filled = 0;
    while filled < len {
        let at = (offset + filled) as i64;
        let rest = &mut buffer[filled..];
        match file.read(&env.context(), None, at, rest).unwrap() {
            0 => break,
            n => filled += n,
        }
    }
    buffer.truncate(filled);
    buffer
}

#[test]
fn both_dispatchers_read_the_same_bytes() {
    let sizes = [0, 1, 1000, (512 << 10) + 1, WINDOW, WINDOW + 123];
    for descriptor in [false, true] {
        for size in sizes {
            let env = Env::new(Arc::new(FakeCas::new()));
            if descriptor {
                env.cas.serve_content(Box::new(|content| {
                    let copy = tempfile::NamedTempFile::new().unwrap();
                    std::fs::write(copy.path(), content).unwrap();
                    Some(std::fs::File::open(copy.path()).unwrap())
                }));
            }
            let content = pattern(size);
            let file_id = env.cas.insert_file(&content);
            let path = "dir/f".to_owned();
            let mut legacy = JjFile::clean(file_id.clone(), path.clone(), false, None);
            let target = Target::new(&env);
            let ino = target.file(TreeFile {
                file_id,
                origin_path: path,
                executable: false,
                size: None,
            });
            let flags = OpenFlags::new(libc::O_RDONLY);
            let fh = target.workspace.open(&target.op, ino, flags).unwrap().fh;
            let places = [
                0,
                1,
                999,
                WINDOW - 1,
                WINDOW,
                size.saturating_sub(1),
                size,
                size + 1,
            ];
            for offset in places {
                for len in [0, 1, 4096, 128 << 10, 1 << 20] {
                    let what = format!("{len} at {offset} of {size}, descriptor {descriptor}");
                    let end = size.min(offset + len);
                    let expected = content.get(offset..end).unwrap_or_default();
                    let old = legacy_read(&env, &mut legacy, offset, len);
                    let read = (offset as u64, len as u32);
                    let new = target.workspace.read(&target.op, ino, fh, read.0, read.1);
                    assert!(old == expected, "legacy: {what}");
                    assert!(wait(new).unwrap() == expected, "target: {what}");
                }
            }
            target.workspace.release(&target.op, ino, fh).unwrap();
            assert_eq!(env.cas.calls().write_file, 0);
        }
    }
}

#[test]
fn both_dispatchers_show_the_same_attributes_and_targets() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let target = Target::new(&env);
    let file_id = env.cas.insert_file(SCRIPT);
    for executable in [false, true] {
        for size in [None, Some(SCRIPT.len() as u64)] {
            let path = "run.sh".to_owned();
            let mut legacy = JjFile::clean(file_id.clone(), path.clone(), executable, size);
            let old = legacy.getattr(&env.context()).unwrap();
            let ino = target.file(TreeFile {
                file_id: file_id.clone(),
                origin_path: path,
                executable,
                size,
            });
            let new = wait(target.workspace.getattr(&target.op, ino))
                .unwrap()
                .attr;
            assert_eq!(
                (new.size, new.perm, new.blksize),
                (old.size, old.perm, old.blksize)
            );
        }
    }
    let symlink_id = env.cas.insert_symlink("../a/target");
    for inline in [None, Some("../a/target".to_owned())] {
        let path = "link".to_owned();
        let mut legacy = JjSymlink::clean(symlink_id.clone(), path.clone(), inline.clone());
        let old = legacy.getattr(&env.context()).unwrap();
        let ino = target.symlink(TreeSymlink {
            symlink_id: symlink_id.clone(),
            origin_path: path,
            target: inline,
        });
        let new = wait(target.workspace.getattr(&target.op, ino))
            .unwrap()
            .attr;
        assert_eq!(
            (new.size, new.perm, new.blksize),
            (old.size, old.perm, old.blksize)
        );
        let shown = wait(target.workspace.readlink(&target.op, ino)).unwrap();
        assert_eq!(shown, legacy.readlink().unwrap());
    }
}

/// The kinds of the two dispatchers are one type, so they compare.
#[test]
fn both_dispatchers_fail_alike_for_a_missing_object() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let target = Target::new(&env);
    let file_id = FileId::new(b"gone".to_vec());
    let mut legacy = JjFile::clean(file_id.clone(), "f".to_owned(), false, Some(5));
    let ino = target.file(TreeFile {
        file_id,
        origin_path: "f".to_owned(),
        executable: false,
        size: Some(5),
    });
    let flags = OpenFlags::new(libc::O_RDONLY);
    let fh = target.workspace.open(&target.op, ino, flags).unwrap().fh;
    let old = legacy
        .read(&env.context(), None, 0, &mut [0; 5])
        .unwrap_err();
    let new = wait(target.workspace.read(&target.op, ino, fh, 0, 5)).unwrap_err();
    assert_eq!((new.kind(), new.errno()), (old.kind(), old.errno()));
    assert_eq!(
        (new.kind(), new.errno()),
        (VfsErrorKind::DataLoss, libc::EIO)
    );

    let symlink_id = SymlinkId::new(b"gone".to_vec());
    let mut legacy = JjSymlink::clean(symlink_id.clone(), "l".to_owned(), None);
    let ino = target.symlink(TreeSymlink {
        symlink_id,
        origin_path: "l".to_owned(),
        target: None,
    });
    let old = legacy.getattr(&env.context()).unwrap_err();
    let new = wait(target.workspace.readlink(&target.op, ino)).unwrap_err();
    assert_eq!((new.kind(), new.errno()), (old.kind(), old.errno()));
}
