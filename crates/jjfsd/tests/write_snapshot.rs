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

//! The snapshot walk (package A6c): which entries a snapshot reports, in
//! which order, with which ids, and how a write during a snapshot lands in
//! the next generation.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::filesystem::Filesystem as _;
use jjfsd::cas::CasClient;
use jjfsd::cas::FileId;
use jjfsd::cas::HelloInfo;
use jjfsd::cas::SymlinkId;
use jjfsd::cas::TreeId;
use jjfsd::cas::TreePage;
use jjfsd::cas::WorkspaceInfo;
use jjfsd::cas::WorkspaceRef;
use jjfsd::control::ControlFailure;
use jjfsd::control::ControlHandler as _;
use jjfsd::fake_cas::FakeCas;
use jjfsd::fake_cas::Rpc;
use tokio::io::AsyncRead;
use write_support::owner;
use write_support_control::entry;
use write_support_dirs::Mount;

fn src_tree(m: &Mount) -> TreeId {
    let cas = &m.env.cas;
    let deep = cas.insert_tree(vec![write_support_dirs::file("x", cas.insert_file(b"x"))]);
    cas.insert_tree(vec![
        write_support_dirs::file("lib.rs", cas.insert_file(b"lib")),
        write_support_dirs::file("main.rs", cas.insert_file(b"main")),
        write_support_dirs::tree("deep", deep),
    ])
}

#[test]
fn a_clean_mount_snapshots_to_nothing() {
    let m = Mount::fixture();
    let root = m.env.overlay.root_tree_id();
    let outcome = m.handler().snapshot().unwrap();
    assert!(outcome.entries.is_empty());
    assert_eq!(outcome.snapshot_gen, 0);
    assert_eq!(outcome.base_root_tree_id, root);
    assert!(!m.handler().has_dirty_entries());
}

#[test]
fn bytes_written_appear_with_their_file_ids() {
    let m = Mount::fixture();
    m.write("a.txt", b"new alpha");
    m.write("src/new.rs", b"fn new() {}");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![
            entry::file("a.txt", m.env.cas.insert_file(b"new alpha")),
            entry::file("src/new.rs", m.env.cas.insert_file(b"fn new() {}")),
        ]
    );
    assert_eq!(outcome.snapshot_gen, m.env.overlay.current_generation());
    assert!(m.handler().has_dirty_entries());
    // Uploads name the path at the time of the snapshot.
    let paths = m
        .env
        .cas
        .call_log()
        .into_iter()
        .filter(|call| call.rpc == Rpc::WriteFile)
        .filter_map(|call| call.repo_path)
        .collect::<std::collections::BTreeSet<_>>();
    // Uploads run side by side, so in no particular order.
    assert_eq!(paths, ["a.txt".to_owned(), "src/new.rs".to_owned()].into());
}

#[test]
fn snapshotting_clears_nothing() {
    let m = Mount::fixture();
    m.write("a.txt", b"v2");
    let first = m.handler().snapshot().unwrap();
    let second = m.handler().snapshot().unwrap();
    assert_eq!(first, second);
    assert_eq!(m.read("a.txt"), b"v2");
}

#[test]
fn the_executable_bit_is_reported() {
    let m = Mount::fixture();
    let ino = m.ino("a.txt");
    let changes = core_vfs_reimpl::filesystem::SetAttrRequest {
        perm: Some(0o755),
        ..Default::default()
    };
    m.fs.setattr(owner(), ino, None, changes).unwrap();
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![jjfsd::control::ChangedEntry {
            repo_path: "a.txt".to_owned(),
            kind: jjfsd::control::ChangedEntryKind::File {
                file_id: m.env.cas.insert_file(b"alpha"),
                executable: true,
            },
        }]
    );
}

#[test]
fn deletions_symlinks_and_new_directories() {
    let m = Mount::fixture();
    m.unlink("a.txt");
    m.unlink("src/deep/x");
    m.symlink("l2", "src");
    m.mkdir("out");
    m.write("out/o", b"o");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![
            entry::deleted("a.txt"),
            entry::symlink("l2", "src"),
            entry::file("out/o", m.env.cas.insert_file(b"o")),
            entry::deleted("src/deep/x"),
        ]
    );
}

#[test]
fn empty_directories_are_not_reported() {
    let m = Mount::fixture();
    m.mkdir("empty");
    m.mkdir("empty/nested");
    let outcome = m.handler().snapshot().unwrap();
    assert!(outcome.entries.is_empty());
    assert!(!m.handler().has_dirty_entries());
}

#[test]
fn the_editor_save_sequence_reports_only_the_original() {
    let m = Mount::fixture();
    m.write("src/.main.rs.swp", b"saved");
    m.rename("src/.main.rs.swp", "src/main.rs");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![entry::file("src/main.rs", m.env.cas.insert_file(b"saved"))]
    );
}

#[test]
fn rename_over_an_existing_file_moves_the_clean_id() {
    let m = Mount::fixture();
    m.rename("src/lib.rs", "src/main.rs");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![
            entry::deleted("src/lib.rs"),
            entry::file("src/main.rs", m.env.cas.insert_file(b"lib")),
        ]
    );
    assert_eq!(
        m.env.cas.calls().write_file,
        0,
        "a clean file uploads nothing"
    );
}

#[test]
fn an_unhydrated_directory_rename_is_one_tree_entry() {
    let m = Mount::fixture();
    let src = src_tree(&m);
    m.rename("src", "lib");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![entry::tree("lib", src), entry::deleted("src")]
    );
}

/// A read that failed is no reason to lose the directory.
#[test]
fn a_rename_of_a_directory_whose_read_failed_is_one_tree_entry() {
    let m = Mount::fixture();
    let src = src_tree(&m);
    let ino = m.ino("src");
    let error = core_vfs_reimpl::error::VfsError::internal("corrupt tree");
    m.env.cas.inject_error(Rpc::ReadTree, error);
    let flags = core_vfs_reimpl::types::OpenFlags::new(libc::O_RDONLY);
    assert!(m.fs.opendir(owner(), ino, flags).is_err());
    m.env.cas.clear_error(Rpc::ReadTree);

    m.rename("src", "lib");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![entry::tree("lib", src), entry::deleted("src")]
    );
}

#[test]
fn a_hydrated_directory_rename_is_its_tree_plus_its_changes() {
    let m = Mount::fixture();
    let src = src_tree(&m);
    m.write("src/main.rs", b"edited");
    m.rename("src", "lib");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![
            entry::tree("lib", src),
            entry::file("lib/main.rs", m.env.cas.insert_file(b"edited")),
            entry::deleted("src"),
        ]
    );
}

#[test]
fn a_file_that_became_a_directory_is_deleted_first() {
    let m = Mount::fixture();
    m.unlink("a.txt");
    m.mkdir("a.txt");
    m.write("a.txt/inner", b"in");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![
            entry::deleted("a.txt"),
            entry::file("a.txt/inner", m.env.cas.insert_file(b"in")),
        ]
    );
}

#[test]
fn a_directory_that_became_a_file() {
    let m = Mount::fixture();
    m.unlink("src/deep/x");
    m.rmdir("src/deep").unwrap();
    m.write("src/deep", b"now a file");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![entry::file(
            "src/deep",
            m.env.cas.insert_file(b"now a file")
        )]
    );
}

#[test]
fn a_failed_upload_fails_the_snapshot_and_keeps_the_writes() {
    let m = Mount::fixture();
    m.write("a.txt", b"v2");
    m.env.cas.inject_error(
        Rpc::WriteFile,
        core_vfs_reimpl::error::VfsError::unavailable("daemon gone"),
    );
    let failure = m.handler().snapshot().unwrap_err();
    assert!(
        matches!(failure, ControlFailure::Internal(_)),
        "{failure:?}"
    );
    m.env.cas.clear_error(Rpc::WriteFile);
    assert_eq!(m.handler().snapshot().unwrap().entries.len(), 1);
    assert_eq!(m.read("a.txt"), b"v2");
    let pins = std::fs::read_dir(m.env.state_dir.path().join("pins")).unwrap();
    assert_eq!(pins.count(), 0, "pins are deleted after the uploads");
}

/// A `CasClient` that runs a callback when `write_file` is first called:
/// the moment the snapshot uploads, after it released the store lock.
struct UploadHook {
    inner: Arc<FakeCas>,
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

#[async_trait]
impl CasClient for UploadHook {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        self.inner.hello().await
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        self.inner.list_workspaces().await
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage> {
        self.inner
            .read_tree(workspace, repo_path, tree_id, page_token, page_size)
            .await
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64> {
        self.inner.stat_file(workspace, repo_path, file_id).await
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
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
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        let hook = self.hook.lock().unwrap().take();
        if let Some(hook) = hook {
            // FUSE writes come from other threads; this one is the snapshot's.
            std::thread::spawn(hook).join().unwrap();
        }
        self.inner
            .write_file(workspace, repo_path, length, content)
            .await
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        symlink_id: &SymlinkId,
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
    ) -> VfsResult<SymlinkId> {
        self.inner.write_symlink(workspace, repo_path, target).await
    }
}

#[test]
fn a_write_during_a_snapshot_lands_in_the_next_generation() {
    let mut m = Mount::fixture();
    m.write("a.txt", b"before");
    m.env.drain_signals();

    let fs = m.fs.clone();
    let ino = m.ino("a.txt");
    let client = Arc::new(UploadHook {
        inner: m.env.cas.clone(),
        hook: Mutex::new(Some(Box::new(move || {
            let flags = core_vfs_reimpl::types::OpenFlags::new(libc::O_RDWR);
            let opened = fs.open(owner(), ino, flags).unwrap();
            fs.write(owner(), ino, opened.fh, 0, b"AFTER!").unwrap();
            fs.release(owner(), ino, opened.fh).unwrap();
        }))),
    });
    let outcome = m.handler_with(client).snapshot().unwrap();

    // The snapshot carries what the walk saw.
    assert_eq!(
        outcome.entries,
        vec![entry::file("a.txt", m.env.cas.insert_file(b"before"))]
    );
    // The write took a later generation and announced itself again.
    assert!(m.env.overlay.current_generation() > outcome.snapshot_gen);
    assert_eq!(m.env.drain_signals(), 1);
    assert_eq!(m.read("a.txt"), b"AFTER!");

    // Retiring what the snapshot saw keeps the write.
    let new_root = m.env.cas.insert_tree(vec![
        write_support_dirs::file("a.txt", m.env.cas.insert_file(b"before")),
        write_support_dirs::tree("src", src_tree(&m)),
        write_support_dirs::symlink("link", m.env.cas.insert_symlink("a.txt")),
    ]);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert_eq!(m.read("a.txt"), b"AFTER!");
    let next = m.handler().snapshot().unwrap();
    assert_eq!(next.base_root_tree_id, new_root);
    assert_eq!(
        next.entries,
        vec![entry::file("a.txt", m.env.cas.insert_file(b"AFTER!"))]
    );
}

#[test]
fn a_failed_walk_deletes_its_pins_and_announces_again() {
    let mut m = Mount::fixture();
    m.write("a.txt", b"first");
    m.write("src/new.rs", b"second");
    // Make the second pin fail: its staging file is gone.
    let ino = m.ino("src/new.rs");
    {
        let mut locked = core_vfs_reimpl::locking::lock_all(m.fs.store()).unwrap();
        let core_vfs_reimpl::inode::InodeKind::File { backend, .. } =
            &mut locked.get_mut(ino).unwrap().kind
        else {
            panic!("not a file");
        };
        let file = backend
            .as_any_mut()
            .and_then(|any| any.downcast_mut::<jjfsd::backends::jj_file::JjFile>())
            .unwrap();
        let jjfsd::backends::jj_file::JjFileState::Dirty { staging, .. } = file.state() else {
            panic!("not dirty");
        };
        std::fs::remove_file(staging).unwrap();
    }
    m.env.drain_signals();

    let failure = m.handler().snapshot().unwrap_err();
    assert!(
        matches!(failure, ControlFailure::Internal(_)),
        "{failure:?}"
    );
    let pins = std::fs::read_dir(m.env.state_dir.path().join("pins")).unwrap();
    assert_eq!(pins.count(), 0, "the first pin is deleted");
    assert_eq!(m.env.drain_signals(), 1, "the workspace is announced again");
    assert_eq!(m.env.cas.calls().write_file, 0);
}

#[test]
fn a_failed_upload_announces_again() {
    let mut m = Mount::fixture();
    m.write("a.txt", b"v2");
    m.env.drain_signals();
    m.env.cas.inject_error(
        Rpc::WriteFile,
        core_vfs_reimpl::error::VfsError::unavailable("daemon gone"),
    );
    assert!(m.handler().snapshot().is_err());
    assert_eq!(m.env.drain_signals(), 1);
}

#[test]
fn a_rename_there_and_back_reports_the_original() {
    let m = Mount::fixture();
    m.rename("a.txt", "b.txt");
    m.rename("b.txt", "a.txt");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![entry::file("a.txt", m.env.cas.insert_file(b"alpha"))]
    );
    assert_eq!(m.read("a.txt"), b"alpha");
}

#[test]
fn a_directory_deleted_and_made_again() {
    let m = Mount::fixture();
    m.unlink("src/deep/x");
    m.rmdir("src/deep").unwrap();
    m.mkdir("src/deep");
    m.write("src/deep/y", b"y");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![
            entry::deleted("src/deep"),
            entry::file("src/deep/y", m.env.cas.insert_file(b"y")),
        ]
    );
}

#[test]
fn an_entry_moved_out_of_a_renamed_directory() {
    let m = Mount::fixture();
    let src = src_tree(&m);
    m.rename("src", "lib");
    m.rename("lib/main.rs", "main.rs");
    let outcome = m.handler().snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![
            entry::tree("lib", src),
            entry::deleted("lib/main.rs"),
            entry::file("main.rs", m.env.cas.insert_file(b"main")),
            entry::deleted("src"),
        ]
    );
}

/// Runs a snapshot on another thread while this one holds the store lock,
/// and returns its outcome if it finished without the lock: a snapshot
/// that walks the inodes has to wait for it.
fn snapshot_without_the_store_lock(m: &Mount) -> Option<jjfsd::control::SnapshotOutcome> {
    snapshot_holding_the_store_lock_for(m, std::time::Duration::from_secs(2))
}

/// Whether a snapshot waits for the store lock (it does not finish within a
/// short while without it), as a snapshot that walks must.
fn snapshot_waits_for_the_store_lock(m: &Mount) -> bool {
    snapshot_holding_the_store_lock_for(m, std::time::Duration::from_millis(300)).is_none()
}

fn snapshot_holding_the_store_lock_for(
    m: &Mount,
    wait: std::time::Duration,
) -> Option<jjfsd::control::SnapshotOutcome> {
    let handler = m.handler();
    let locked = core_vfs_reimpl::locking::lock_all(m.fs.store()).unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || sender.send(handler.snapshot()).unwrap());
    let outcome = receiver.recv_timeout(wait).ok();
    drop(locked);
    thread.join().unwrap();
    outcome.map(|outcome| outcome.unwrap())
}

#[test]
fn a_clean_workspace_is_snapshotted_without_a_walk() {
    let m = Mount::fixture();
    // Load some inodes, as tools in the mount would.
    assert_eq!(m.read("src/deep/x"), b"x");
    let outcome = snapshot_without_the_store_lock(&m).expect("a fresh mount needs no walk");
    assert!(outcome.entries.is_empty());
    assert_eq!(outcome.snapshot_gen, 0);
    assert_eq!(outcome.base_root_tree_id, m.env.overlay.root_tree_id());

    // Written: the walk runs again.
    m.write("a.txt", b"v2");
    assert!(snapshot_waits_for_the_store_lock(&m));
    let outcome = m.handler().snapshot().unwrap();
    let new_root = m.env.cas.insert_tree(vec![
        write_support_dirs::file("a.txt", m.env.cas.insert_file(b"v2")),
        write_support_dirs::tree("src", src_tree(&m)),
        write_support_dirs::symlink("link", m.env.cas.insert_symlink("a.txt")),
    ]);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();

    // Everything retired, nothing written since: clean again.
    let clean = snapshot_without_the_store_lock(&m).expect("a retired workspace needs no walk");
    assert!(clean.entries.is_empty());
    assert_eq!(clean.snapshot_gen, outcome.snapshot_gen);
    assert_eq!(clean.base_root_tree_id, new_root);
    assert!(!m.handler().has_dirty_entries());
}

#[test]
fn a_change_kept_by_a_checkout_is_still_snapshotted() {
    let m = Mount::fixture();
    m.write("a.txt", b"v2");
    let outcome = m.handler().snapshot().unwrap();
    m.write("src/new.rs", b"later");
    let new_root = m.env.cas.insert_tree(vec![
        write_support_dirs::file("a.txt", m.env.cas.insert_file(b"v2")),
        write_support_dirs::tree("src", src_tree(&m)),
        write_support_dirs::symlink("link", m.env.cas.insert_symlink("a.txt")),
    ]);
    m.handler()
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();
    assert!(m.handler().has_dirty_entries());
    assert_eq!(
        m.handler().snapshot().unwrap().entries,
        vec![entry::file("src/new.rs", m.env.cas.insert_file(b"later"))]
    );
}

/// A `CasClient` whose uploads take a while, and which records how many
/// run at once.
struct SlowUploads {
    inner: Arc<FakeCas>,
    in_flight: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl CasClient for SlowUploads {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        self.inner.hello().await
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        self.inner.list_workspaces().await
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage> {
        self.inner
            .read_tree(workspace, repo_path, tree_id, page_token, page_size)
            .await
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64> {
        self.inner.stat_file(workspace, repo_path, file_id).await
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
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
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        use std::sync::atomic::Ordering;
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let result = self
            .inner
            .write_file(workspace, repo_path, length, content)
            .await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        symlink_id: &SymlinkId,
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
    ) -> VfsResult<SymlinkId> {
        self.inner.write_symlink(workspace, repo_path, target).await
    }
}

#[test]
fn up_to_eight_files_are_uploaded_at_once() {
    let m = Mount::fixture();
    m.mkdir("out");
    let names: Vec<String> = (0..20).map(|i| format!("out/f{i:02}")).collect();
    for name in &names {
        m.write(name, name.as_bytes());
    }
    let client = Arc::new(SlowUploads {
        inner: m.env.cas.clone(),
        in_flight: Default::default(),
        most: Default::default(),
    });
    let outcome = m.handler_with(client.clone()).snapshot().unwrap();
    let most = client.most.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(most, 8, "uploads at once");
    // Each entry carries its own file's id, in walk order.
    let expected: Vec<_> = names
        .iter()
        .map(|name| entry::file(name, m.env.cas.insert_file(name.as_bytes())))
        .collect();
    assert_eq!(outcome.entries, expected);
    let pins = std::fs::read_dir(m.env.state_dir.path().join("pins")).unwrap();
    assert_eq!(pins.count(), 0, "pins are deleted after the uploads");
}

/// A walk that finds nothing marks the workspace clean too, not only a
/// checkout: an editor's swap file, created and deleted again, costs one
/// walk, not one per command.
#[test]
fn a_walk_that_finds_nothing_marks_the_workspace_clean() {
    let m = Mount::fixture();
    m.write(".a.txt.swp", b"swap");
    m.unlink(".a.txt.swp");
    assert!(snapshot_waits_for_the_store_lock(&m), "changed");
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
    let clean = snapshot_without_the_store_lock(&m).expect("marked clean by the walk");
    assert!(clean.entries.is_empty());
    assert_eq!(clean.snapshot_gen, m.env.overlay.current_generation());
}

/// Every kind of change takes a generation, so none of them is hidden by
/// the clean mark.
#[test]
fn every_change_needs_a_walk_again() {
    use core_vfs_reimpl::filesystem::SetAttrRequest;

    type Change = fn(&Mount);
    let changes: [(&str, Change); 7] = [
        ("chmod +x", |m| {
            let set = SetAttrRequest {
                perm: Some(0o755),
                ..Default::default()
            };
            m.fs.setattr(owner(), m.ino("a.txt"), None, set).unwrap();
        }),
        ("truncate", |m| {
            let set = SetAttrRequest {
                size: Some(1),
                ..Default::default()
            };
            m.fs.setattr(owner(), m.ino("a.txt"), None, set).unwrap();
        }),
        ("rename", |m| m.rename("a.txt", "b.txt")),
        ("unlink", |m| m.unlink("a.txt")),
        ("rmdir", |m| m.rmdir("empty").unwrap()),
        ("mkdir", |m| m.mkdir("new")),
        ("symlink", |m| m.symlink("new_link", "a.txt")),
    ];
    for (name, change) in changes {
        let m = Mount::fixture();
        // A local empty directory for rmdir; the walk finds nothing in it.
        m.mkdir("empty");
        assert!(m.handler().snapshot().unwrap().entries.is_empty());
        assert!(
            snapshot_without_the_store_lock(&m).is_some(),
            "{name}: clean before"
        );
        change(&m);
        assert!(
            snapshot_waits_for_the_store_lock(&m),
            "{name}: needs a walk"
        );
    }
}

/// A checkout that fails before it changes anything keeps the clean mark;
/// one that starts applying clears it until it succeeds.
#[test]
fn a_failed_checkout_never_claims_clean() {
    let m = Mount::fixture();
    // A hydrated root, so the checkout reads the new tree.
    m.list("");
    let missing = TreeId::new(b"no such tree".to_vec());
    assert!(m.handler().checkout(&missing, None).is_err());
    assert!(snapshot_without_the_store_lock(&m).is_some());

    // The apply phase cannot be made to fail from outside; the overlay's
    // contract is what a failure there relies on.
    m.env.overlay.begin_checkout();
    assert!(!m.env.overlay.is_known_clean());
    assert!(m.env.overlay.begin_clean_snapshot().is_none());
    assert!(m.handler().snapshot().unwrap().entries.is_empty());
}

/// A `CasClient` that records how many bytes its uploads hold at once. It
/// keeps nothing: each id is the content's length.
struct ByteCounter {
    inner: Arc<FakeCas>,
    in_flight: Mutex<(u64, u64)>,
    most_bytes: Mutex<u64>,
    alone: Mutex<Vec<bool>>,
}

#[async_trait]
impl CasClient for ByteCounter {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        self.inner.hello().await
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        self.inner.list_workspaces().await
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage> {
        self.inner
            .read_tree(workspace, repo_path, tree_id, page_token, page_size)
            .await
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64> {
        self.inner.stat_file(workspace, repo_path, file_id).await
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        self.inner
            .read_file(workspace, repo_path, file_id, offset, length)
            .await
    }

    async fn write_file(
        &self,
        _workspace: &WorkspaceRef,
        _repo_path: &str,
        length: Option<u64>,
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        use tokio::io::AsyncReadExt as _;
        let mut bytes = Vec::new();
        content.read_to_end(&mut bytes).await?;
        let len = bytes.len() as u64;
        // The snapshot announces each upload's length.
        assert_eq!(length, Some(len));
        {
            let mut in_flight = self.in_flight.lock().unwrap();
            in_flight.0 += 1;
            in_flight.1 += len;
            let mut most = self.most_bytes.lock().unwrap();
            *most = (*most).max(in_flight.1);
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        {
            let mut in_flight = self.in_flight.lock().unwrap();
            if len > jjfsd::snapshot::PARALLEL_UPLOAD_BYTES {
                self.alone.lock().unwrap().push(in_flight.0 == 1);
            }
            in_flight.0 -= 1;
            in_flight.1 -= len;
        }
        Ok(FileId::new(len.to_string().into_bytes()))
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        symlink_id: &SymlinkId,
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
    ) -> VfsResult<SymlinkId> {
        self.inner.write_symlink(workspace, repo_path, target).await
    }
}

/// Parallel uploads share jj-daemon's store rate, while each one's answer
/// deadline assumes the rate for itself: large files go up with little or
/// nothing beside them.
#[test]
fn large_files_are_not_uploaded_side_by_side() {
    let budget = jjfsd::snapshot::PARALLEL_UPLOAD_BYTES as usize;
    let m = Mount::fixture();
    m.mkdir("out");
    let sizes = [budget * 5 / 8, budget * 5 / 8, budget + 1, 1000, 1000, 1000];
    for (i, size) in sizes.iter().enumerate() {
        m.write(&format!("out/f{i}"), &vec![b'x'; *size]);
    }
    let client = Arc::new(ByteCounter {
        inner: m.env.cas.clone(),
        in_flight: Mutex::new((0, 0)),
        most_bytes: Mutex::new(0),
        alone: Mutex::new(Vec::new()),
    });
    let outcome = m.handler_with(client.clone()).snapshot().unwrap();
    let most = *client.most_bytes.lock().unwrap();
    assert!(most <= budget as u64 + 1, "{most} bytes at once");
    assert_eq!(
        *client.alone.lock().unwrap(),
        [true],
        "the large file alone"
    );
    let ids: Vec<_> = outcome
        .entries
        .iter()
        .map(|entry| match &entry.kind {
            jjfsd::control::ChangedEntryKind::File { file_id, .. } => {
                String::from_utf8(file_id.as_bytes().to_vec()).unwrap()
            }
            other => panic!("{other:?}"),
        })
        .collect();
    let expected: Vec<_> = sizes.iter().map(|size| size.to_string()).collect();
    assert_eq!(ids, expected);
}
