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

use core_vfs::core_vfs::backends::InMemoryDirectoryBackend;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::types::OpenFlags;

use super::super::DirectoryEntry;
use super::super::TreeDirectory;
use super::super::test_support::*;
use super::*;
use crate::cas::TreeEntry;
use crate::cas::TreeEntryKind;
use crate::cas::TreeId;
use crate::control::DirtySignal;

/// An overlay with a record of the ignored file `left` in the root, and the
/// directory it is in.
pub fn with_a_file_left() -> (tempfile::TempDir, Arc<Overlay>) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("overlay/data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("1-1"), "bytes").unwrap();
    let overlay = start(dir.path());
    let entry = Persist {
        kind: PersistKind::File { executable: false },
        data: "1-1".to_owned(),
        perm: None,
    };
    // The start has put the bytes aside, which had no record.
    std::fs::write(data.join("1-1"), "bytes").unwrap();
    let classifier = overlay.classifier();
    classifier
        .record_new(INodeNo::ROOT, &"left".into(), &entry)
        .unwrap();
    drop(overlay);
    let overlay = start(dir.path());
    assert!(overlay.has_restored_pending());
    (dir, overlay)
}

fn start(state_dir: &std::path::Path) -> Arc<Overlay> {
    let signal = DirtySignal::new().0;
    Arc::new(Overlay::new(state_dir, TreeId::new(vec![1]), signal).unwrap())
}

fn one_file(cas: &crate::fake_cas::FakeCas, name: &str) -> Vec<TreeEntry> {
    vec![TreeEntry {
        name: name.to_owned(),
        kind: TreeEntryKind::File {
            file_id: cas.insert_file(b"committed"),
            executable: false,
            size: Some(9),
        },
    }]
}

fn list(f: &Fixture) -> VfsResult<Vec<String>> {
    let flags = OpenFlags::new(libc::O_RDONLY);
    let opened = f.workspace.opendir(&f.op, InodeId::ROOT, flags).wait()?;
    let fh = opened.directory_handle;
    let listed = f.workspace.readdir(&f.op, InodeId::ROOT, fh, 2, 9);
    let name = |entry: DirectoryEntry| entry.name.into_string().unwrap();
    Ok(listed.wait()?.into_iter().map(name).collect())
}

/// Records are taken once, so a listing that does not show must take none.
#[test]
fn a_listing_of_a_replaced_tree_takes_nothing() {
    let (_dir, overlay) = with_a_file_left();
    let f = changed_fixture(&overlay, |cas| one_file(cas, "old"));
    let Some(Node::Directory(root)) = f.states.node(InodeId::ROOT) else {
        panic!("no root");
    };
    let tree_id = f.daemon.fake.insert_tree(one_file(&f.daemon.fake, "new"));
    let replaced = std::sync::Once::new();
    f.daemon.meanwhile(move || {
        replaced.call_once(|| {
            root.replace(TreeDirectory {
                tree_id: tree_id.clone(),
                origin_path: String::new(),
            });
        });
    });
    assert_eq!(list(&f).unwrap(), ["new", "left"]);
}

/// A listing without the file would say that it is gone.
#[test]
fn a_directory_that_did_not_get_everything_back_fails_until_the_next_start() {
    let (dir, overlay) = with_a_file_left();
    let f = changed_fixture(&overlay, |cas| one_file(cas, "a"));
    // Takes the number that the file would get, after the one of `a`.
    let next = f.states.reserve(InodeId::ROOT).unwrap().ino();
    let taken = InodeId::new(next.as_u64() + 2);
    let clock = std::time::SystemTime::UNIX_EPOCH;
    let backend = InMemoryDirectoryBackend::new(taken, 0o755, clock);
    f.store.store_inode(Inode::new(
        &f.op.user,
        taken,
        Vec::new(),
        InodeKind::Directory {
            backend: Box::new(backend),
        },
        FileType::Directory,
    ));
    list(&f).unwrap_err();
    f.store.remove_inode(taken);
    for _ in 0..2 {
        let error = list(&f).unwrap_err();
        assert_eq!(error.errno(), libc::EIO);
        assert!(error.to_string().contains("next start"), "{error}");
    }
    // Rewrites the index from what is in memory.
    overlay.set_compaction_slack(0);
    overlay.compact_index();
    drop((f, overlay));
    let f = changed_fixture(&start(dir.path()), |cas| one_file(cas, "a"));
    assert_eq!(list(&f).unwrap(), ["a", "left"]);
}
