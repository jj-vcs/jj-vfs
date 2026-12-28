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

//! A caller of the library that has no FUSE mount: it opens a committed tree
//! and reads all of it. It names neither `fuser`, a FUSE crate nor the legacy
//! dispatcher, so it is what another transport starts from.

use std::collections::BTreeMap;
use std::sync::Arc;

use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs::core_vfs::vfs_core::LookupResult;
use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::WorkspaceRef;
use jjfsd::core_backends::CommittedTree;
use jjfsd::core_backends::Reply;
use jjfsd::core_backends::Workspace;
use jjfsd::fake_cas::FakeCas;

fn wait<T>(reply: Reply<T>) -> VfsResult<T> {
    match reply {
        Reply::Ready(result) => result,
        Reply::Pending(pending) => pending.run(),
    }
}

struct Reader {
    workspace: Arc<Workspace>,
    op: OpContext,
    _runtime: tokio::runtime::Runtime,
}

impl Reader {
    fn open(cas: Arc<FakeCas>, root: Vec<TreeEntry>) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let owner = UserContext::new(1000, 100);
        let tree = CommittedTree {
            root: cas.insert_tree(root),
            cas,
            workspace: WorkspaceRef::new("repo", "ws"),
            marker: None,
            times: None,
            owner,
        };
        Self {
            workspace: tree.open(runtime.handle()).unwrap(),
            op: OpContext::new(owner),
            _runtime: runtime,
        }
    }

    /// Everything below `directory`, described by path.
    fn read_all(&self, directory: InodeId, prefix: &str, out: &mut BTreeMap<String, String>) {
        let (ws, op) = (&self.workspace, &self.op);
        let flags = OpenFlags::new(libc::O_RDONLY);
        let fh = wait(ws.opendir(op, directory, flags))
            .unwrap()
            .directory_handle;
        let mut offset = 0;
        loop {
            let entries = wait(ws.readdir(op, directory, fh, offset, 2)).unwrap();
            let Some(last) = entries.last() else { break };
            offset = last.offset;
            for entry in &entries {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                let LookupResult::Found(found) =
                    wait(ws.lookup(op, directory, &entry.name)).unwrap()
                else {
                    panic!("{:?} is listed but not there", entry.name);
                };
                let attr = found.attr;
                assert_eq!((attr.uid, attr.gid), (1000, 100));
                let path = format!("{prefix}{}", entry.name.to_str().unwrap());
                let what = match attr.kind {
                    FileType::Directory => {
                        self.read_all(attr.ino, &format!("{path}/"), out);
                        "directory".to_owned()
                    }
                    FileType::Symlink => {
                        format!("-> {}", wait(ws.readlink(op, attr.ino)).unwrap().display())
                    }
                    _ => {
                        let fh = ws.open(op, attr.ino, flags).unwrap().fh;
                        let bytes = wait(ws.read(op, attr.ino, fh, 0, 100)).unwrap();
                        ws.release(op, attr.ino, fh).unwrap();
                        assert_eq!(attr.size, bytes.len() as u64);
                        let text = String::from_utf8(bytes).unwrap();
                        format!("{:o} {text}", attr.perm & 0o777)
                    }
                };
                out.insert(path, what);
            }
        }
        ws.releasedir(op, directory, fh).unwrap();
    }
}

fn entry(name: &str, kind: TreeEntryKind) -> TreeEntry {
    TreeEntry {
        name: name.to_owned(),
        kind,
    }
}

#[test]
fn a_caller_without_a_mount_reads_a_committed_tree() {
    let cas = Arc::new(FakeCas::new());
    let file = |bytes: &[u8], executable| TreeEntryKind::File {
        file_id: cas.insert_file(bytes),
        executable,
        size: None,
    };
    let sub = cas.insert_tree(vec![
        entry("empty", file(b"", false)),
        entry("tool", file(b"#!", true)),
    ]);
    let link = TreeEntryKind::Symlink {
        symlink_id: cas.insert_symlink("sub/tool"),
        target: None,
    };
    let root = vec![
        entry("a", file(b"alpha", false)),
        entry("link", link),
        entry("sub", TreeEntryKind::Tree { tree_id: sub }),
    ];
    let reader = Reader::open(cas.clone(), root);

    let mut found = BTreeMap::new();
    reader.read_all(InodeId::ROOT, "", &mut found);
    let expected = [
        ("a", "644 alpha"),
        ("link", "-> sub/tool"),
        ("sub", "directory"),
        ("sub/empty", "644 "),
        ("sub/tool", "755 #!"),
    ]
    .map(|(path, what)| (path.to_owned(), what.to_owned()));
    assert_eq!(found, BTreeMap::from(expected));
}

#[test]
fn a_caller_that_has_ended_gets_no_late_answers() {
    let cas = Arc::new(FakeCas::new());
    let sub = cas.insert_tree(Vec::new());
    let root = vec![entry("sub", TreeEntryKind::Tree { tree_id: sub })];
    let reader = Reader::open(cas.clone(), root);
    let lookup = |name: &str| {
        reader
            .workspace
            .lookup(&reader.op, InodeId::ROOT, name.as_ref())
    };

    // Started before the end, run after it.
    let Reply::Pending(pending) = lookup("sub") else {
        panic!("the root was read without jj-daemon");
    };
    reader.workspace.cancel_pending();
    assert_eq!(pending.run().unwrap_err().kind(), VfsErrorKind::Cancelled);
    // Started after it.
    let error = wait(lookup("sub")).unwrap_err();
    assert_eq!(error.kind(), VfsErrorKind::Cancelled);
    assert!(cas.call_log().is_empty(), "{:?}", cas.call_log());
}

/// As on legacy. Otherwise each start would make the root look changed.
#[test]
fn the_root_shows_1970_until_a_time_is_stored() {
    let reader = Reader::open(Arc::new(FakeCas::new()), Vec::new());
    for _ in 0..2 {
        let root = reader.workspace.getattr(&reader.op, InodeId::ROOT);
        let shown = wait(root).unwrap().attr.mtime;
        assert_eq!(shown, std::time::SystemTime::UNIX_EPOCH);
    }
}
