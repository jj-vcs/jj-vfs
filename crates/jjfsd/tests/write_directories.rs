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

//! Directory mutations (package A6b): create, mkdir, symlink, unlink, rmdir
//! and rename, as each directory records them for the snapshot walk, plus
//! staging files of unlinked files that are still open.

mod write_support;
mod write_support_dirs;

use core_vfs_reimpl::error::VfsErrorKind;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::locking::lock_all;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::OpenFlags;
use write_support::owner;
use write_support_dirs::Mount;

const FILE: Option<FileType> = Some(FileType::RegularFile);
const DIR: Option<FileType> = Some(FileType::Directory);

fn changes(m: &Mount, path: &str) -> Vec<(String, Option<FileType>)> {
    m.changes(path)
}

fn named(entries: &[(&str, Option<FileType>)]) -> Vec<(String, Option<FileType>)> {
    entries
        .iter()
        .map(|(name, kind)| ((*name).to_owned(), *kind))
        .collect()
}

#[test]
fn reading_and_hydrating_record_nothing() {
    let m = Mount::fixture();
    assert_eq!(m.list("src"), ["deep", "lib.rs", "main.rs"]);
    assert_eq!(m.read("src/lib.rs"), b"lib");
    assert!(changes(&m, "").is_empty());
    assert!(changes(&m, "src").is_empty());
    assert_eq!(m.env.overlay.current_generation(), 0);
}

#[test]
fn creating_a_file_records_a_new_name_and_announces_once() {
    let mut m = Mount::fixture();
    m.write("new.txt", b"hi");
    assert_eq!(m.read("new.txt"), b"hi");
    assert_eq!(changes(&m, ""), named(&[("new.txt", None)]));
    assert!(m.env.overlay.current_generation() >= 2);
    assert_eq!(m.env.drain_signals(), 1);
}

#[test]
fn unlink_records_what_the_base_had() {
    let m = Mount::fixture();
    m.unlink("a.txt");
    assert_eq!(m.list(""), ["link", "src"]);
    assert_eq!(changes(&m, ""), named(&[("a.txt", FILE)]));
}

#[test]
fn the_editor_save_sequence_replaces_the_original() {
    let m = Mount::fixture();
    let (ino, fh) = m.open_write("src/.main.rs.swp");
    m.fs.write(owner(), ino, fh, 0, b"new main").unwrap();
    m.fs.fsync(owner(), ino, fh, false).unwrap();
    m.fs.release(owner(), ino, fh).unwrap();
    m.rename("src/.main.rs.swp", "src/main.rs");

    assert_eq!(m.read("src/main.rs"), b"new main");
    assert_eq!(m.list("src"), ["deep", "lib.rs", "main.rs"]);
    assert_eq!(
        changes(&m, "src"),
        named(&[(".main.rs.swp", None), ("main.rs", FILE)])
    );
}

#[test]
fn rename_over_an_existing_file() {
    let m = Mount::fixture();
    m.rename("src/lib.rs", "src/main.rs");
    assert_eq!(m.read("src/main.rs"), b"lib");
    assert_eq!(m.list("src"), ["deep", "main.rs"]);
    assert_eq!(
        changes(&m, "src"),
        named(&[("lib.rs", FILE), ("main.rs", FILE)])
    );
}

#[test]
fn rename_of_a_directory_records_both_names() {
    let m = Mount::fixture();
    m.rename("src", "lib");
    assert_eq!(m.read("lib/main.rs"), b"main");
    assert_eq!(changes(&m, ""), named(&[("lib", None), ("src", DIR)]));
    assert!(changes(&m, "lib").is_empty(), "the moved tree is unchanged");
}

#[test]
fn a_file_that_becomes_a_directory() {
    let m = Mount::fixture();
    m.unlink("a.txt");
    m.mkdir("a.txt");
    m.write("a.txt/inner", b"in");
    assert_eq!(changes(&m, ""), named(&[("a.txt", FILE)]));
    assert_eq!(changes(&m, "a.txt"), named(&[("inner", None)]));
    assert_eq!(m.read("a.txt/inner"), b"in");
}

#[test]
fn rmdir_removes_only_empty_directories() {
    let m = Mount::fixture();
    let error = m.rmdir("src/deep").unwrap_err();
    assert_eq!(error.errno(), libc::ENOTEMPTY);
    m.unlink("src/deep/x");
    m.rmdir("src/deep").unwrap();
    assert_eq!(m.list("src"), ["lib.rs", "main.rs"]);
    assert_eq!(changes(&m, "src"), named(&[("deep", DIR)]));
}

#[test]
fn local_directories_and_symlinks() {
    let m = Mount::fixture();
    m.mkdir("out");
    m.mkdir("out/obj");
    m.symlink("out/latest", "obj");
    assert_eq!(m.list("out"), ["latest", "obj"]);
    let link = m.ino("out/latest");
    assert_eq!(m.fs.readlink(owner(), link).unwrap(), "obj");
    assert_eq!(changes(&m, ""), named(&[("out", None)]));
    assert_eq!(
        changes(&m, "out"),
        named(&[("latest", None), ("obj", None)])
    );
}

#[test]
fn names_that_are_not_utf8_are_rejected() {
    use std::os::unix::ffi::OsStrExt as _;
    let m = Mount::fixture();
    let name = std::ffi::OsStr::from_bytes(b"bad\xff");
    let error =
        m.fs.mkdir(
            owner(),
            core_vfs_reimpl::types::INodeNo::ROOT,
            name,
            0o40755,
            0o022,
        )
        .unwrap_err();
    assert_eq!(error.errno(), libc::EINVAL);
}

#[test]
fn an_unlinked_open_file_keeps_its_staging_file_until_released() {
    let m = Mount::fixture();
    let (ino, fh) = m.open_write("a.txt");
    m.fs.write(owner(), ino, fh, 0, b"ALPHA").unwrap();
    m.unlink("a.txt");

    // Still readable and writable through the open handle.
    m.fs.write(owner(), ino, fh, 5, b"!").unwrap();
    assert_eq!(m.fs.read(owner(), ino, fh, 0, 64).unwrap(), b"ALPHA!");
    let staging = staging_files(&m);
    assert_eq!(staging.len(), 1);

    m.env
        .overlay
        .clean_orphans(&mut lock_all(m.fs.store()).unwrap());
    assert!(staging[0].exists(), "open: kept");

    m.fs.release(owner(), ino, fh).unwrap();
    m.env
        .overlay
        .clean_orphans(&mut lock_all(m.fs.store()).unwrap());
    assert!(!staging[0].exists(), "closed and unlinked: deleted");
}

#[test]
fn a_renamed_file_is_not_an_orphan() {
    let m = Mount::fixture();
    m.write("a.txt", b"changed");
    m.rename("a.txt", "b.txt");
    m.env
        .overlay
        .clean_orphans(&mut lock_all(m.fs.store()).unwrap());
    assert_eq!(m.read("b.txt"), b"changed");
}

#[test]
fn the_marker_name_is_reserved_at_the_root() {
    let m = Mount::fixture();
    let error =
        m.fs.mkdir(
            owner(),
            core_vfs_reimpl::types::INodeNo::ROOT,
            ".jj".as_ref(),
            0o40755,
            0o022,
        )
        .unwrap_err();
    assert!(
        matches!(
            error.kind(),
            VfsErrorKind::PermissionDenied | VfsErrorKind::AlreadyExists
        ),
        "{error}"
    );
    // Below the root it is an ordinary name.
    m.mkdir("src/.jj");
    let _ = OpenFlags::new(0);
}

fn staging_files(m: &Mount) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(m.env.state_dir.path().join("staging"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect()
}

/// A `CasClient` whose `ReadTree` always answers with the same next-page
/// token, like a server that never advances.
struct RepeatingToken(std::sync::Arc<jjfsd::fake_cas::FakeCas>);

#[async_trait::async_trait]
impl jjfsd::cas::CasClient for RepeatingToken {
    async fn hello(&self) -> core_vfs_reimpl::error::VfsResult<jjfsd::cas::HelloInfo> {
        self.0.hello().await
    }

    async fn list_workspaces(
        &self,
    ) -> core_vfs_reimpl::error::VfsResult<Vec<jjfsd::cas::WorkspaceInfo>> {
        self.0.list_workspaces().await
    }

    async fn read_tree(
        &self,
        workspace: &jjfsd::cas::WorkspaceRef,
        repo_path: &str,
        tree_id: &jjfsd::cas::TreeId,
        page_token: &str,
        _page_size: u32,
    ) -> core_vfs_reimpl::error::VfsResult<jjfsd::cas::TreePage> {
        let mut page = self
            .0
            .read_tree(workspace, repo_path, tree_id, "", 1)
            .await?;
        if !page_token.is_empty() {
            page.entries.clear();
        }
        page.next_page_token = Some("again".to_owned());
        Ok(page)
    }

    async fn stat_file(
        &self,
        workspace: &jjfsd::cas::WorkspaceRef,
        repo_path: &str,
        file_id: &jjfsd::cas::FileId,
    ) -> core_vfs_reimpl::error::VfsResult<u64> {
        self.0.stat_file(workspace, repo_path, file_id).await
    }

    async fn read_file(
        &self,
        workspace: &jjfsd::cas::WorkspaceRef,
        repo_path: &str,
        file_id: &jjfsd::cas::FileId,
        offset: u64,
        length: Option<u64>,
    ) -> core_vfs_reimpl::error::VfsResult<Vec<u8>> {
        self.0
            .read_file(workspace, repo_path, file_id, offset, length)
            .await
    }

    async fn write_file(
        &self,
        workspace: &jjfsd::cas::WorkspaceRef,
        repo_path: &str,
        length: Option<u64>,
        content: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
    ) -> core_vfs_reimpl::error::VfsResult<jjfsd::cas::FileId> {
        self.0
            .write_file(workspace, repo_path, length, content)
            .await
    }

    async fn read_symlink(
        &self,
        workspace: &jjfsd::cas::WorkspaceRef,
        repo_path: &str,
        symlink_id: &jjfsd::cas::SymlinkId,
    ) -> core_vfs_reimpl::error::VfsResult<String> {
        self.0.read_symlink(workspace, repo_path, symlink_id).await
    }

    async fn write_symlink(
        &self,
        workspace: &jjfsd::cas::WorkspaceRef,
        repo_path: &str,
        target: &str,
    ) -> core_vfs_reimpl::error::VfsResult<jjfsd::cas::SymlinkId> {
        self.0.write_symlink(workspace, repo_path, target).await
    }
}

#[test]
fn a_repeated_page_token_fails_hydration_instead_of_looping() {
    use std::sync::Arc;

    use jjfsd::backends::jj_directory::root_directory;

    let (cas, root) = write_support_dirs::fixture();
    let client: Arc<dyn jjfsd::cas::CasClient> = Arc::new(RepeatingToken(cas.clone()));
    let extensions = core_vfs_reimpl::extensions::ExtensionsBuilder::new()
        .with(client)
        .with(write_support::workspace())
        .with(core_vfs_reimpl::inode_store::InodeAllocator::new())
        .build();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let clock = core_vfs_reimpl::clock::RealClock;
    let context = core_vfs_reimpl::fs_context::FsContext {
        user_context: owner(),
        clock: &clock,
        extensions: &extensions,
        rt: rt.handle(),
    };
    let mut directory = root_directory(root.clone());
    let error = directory.ensure_hydrated(&context).err().unwrap();
    assert_eq!(error.errno(), libc::EIO, "{error}");
    // The failure stands for the retry pause (1 s): no ReadTree until then.
    let calls = cas.calls().read_tree;
    directory.ensure_hydrated(&context).err().unwrap();
    directory.ensure_hydrated(&context).err().unwrap();
    assert_eq!(cas.calls().read_tree, calls);

    // The server is fixed: the directory is read again, and whole.
    let client: Arc<dyn jjfsd::cas::CasClient> = cas.clone();
    let extensions = core_vfs_reimpl::extensions::ExtensionsBuilder::new()
        .with(client)
        .with(write_support::workspace())
        .with(core_vfs_reimpl::inode_store::InodeAllocator::new())
        .build();
    let context = core_vfs_reimpl::fs_context::FsContext {
        user_context: owner(),
        clock: &clock,
        extensions: &extensions,
        rt: rt.handle(),
    };
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let names = |directory: &mut jjfsd::backends::jj_directory::JjDirectory| {
        let entries = directory.ensure_hydrated(&context).map(|d| d.entries());
        let names = entries.map(|entries| entries.into_iter().map(|(name, ..)| name));
        names.map(|names| names.collect::<Vec<_>>())
    };
    let whole = names(&mut root_directory(root.clone())).unwrap();
    assert!(whole.len() > 1, "{whole:?}");
    assert_eq!(names(&mut directory).unwrap(), whole);
}

#[test]
fn a_create_over_an_existing_name_leaves_no_staging_file() {
    let m = Mount::fixture();
    m.list("");
    let error =
        m.fs.mknod(
            owner(),
            core_vfs_reimpl::types::INodeNo::ROOT,
            "a.txt".as_ref(),
            0o100644,
            0o022,
            0,
        )
        .unwrap_err();
    assert_eq!(error.errno(), libc::EEXIST);
    assert!(staging_files(&m).is_empty());
}

#[test]
fn staging_files_survive_a_shutdown_and_a_restart_moves_them_aside() {
    let m = Mount::fixture();
    m.write("a.txt", b"unsnapshotted");
    m.write("new.txt", b"also");
    let Mount { env, fs } = m;
    // What main does on a signal, an outside unmount or a lost Control
    // stream: the last VfsCore goes, and every node with it.
    drop(fs);
    let write_support::Env {
        overlay,
        extensions,
        state_dir,
        ..
    } = env;
    drop(extensions);
    drop(overlay);
    let mut contents: Vec<Vec<u8>> = std::fs::read_dir(state_dir.path().join("staging"))
        .unwrap()
        .map(|entry| std::fs::read(entry.unwrap().path()).unwrap())
        .collect();
    contents.sort();
    assert_eq!(contents, [b"also".to_vec(), b"unsnapshotted".to_vec()]);

    // The next jjfsd on the same state directory keeps them.
    let (signal, _receiver) = jjfsd::control::DirtySignal::new();
    let _overlay =
        jjfsd::overlay::Overlay::new(state_dir.path(), jjfsd::cas::TreeId::new(vec![1]), signal)
            .unwrap();
    let lost: Vec<_> = std::fs::read_dir(state_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("lost-")
        })
        .collect();
    assert_eq!(lost.len(), 1);
    assert_eq!(
        std::fs::read_dir(lost[0].join("staging")).unwrap().count(),
        2
    );
}

/// A rename into a directory whose tree the store lost can't tell what the
/// target name holds: it fails with `EIO`, not as if the name were free, and
/// both names keep their bytes.
#[test]
fn a_rename_whose_target_cannot_be_looked_up_changes_nothing() {
    use jjfsd::cas_grpc::status_to_vfs_error;
    use jjfsd::fake_cas::Rpc;
    for from in ["a.txt", "new.txt"] {
        let m = Mount::fixture();
        m.write("new.txt", b"unsaved");
        let bytes = m.read(from);
        let root = core_vfs_reimpl::types::INodeNo::ROOT;
        let src = m.ino("src");
        m.env.cas.inject_error_at(
            Rpc::ReadTree,
            "src",
            status_to_vfs_error(&tonic::Status::not_found("lost")),
        );

        for attempt in 0..2 {
            let error =
                m.fs.rename(
                    owner(),
                    root,
                    from.as_ref(),
                    src,
                    "lib.rs".as_ref(),
                    core_vfs_reimpl::types::RenameFlags::new(0),
                )
                .unwrap_err();
            assert_eq!(error.errno(), libc::EIO, "{from}, {attempt}: {error}");
        }

        assert_eq!(m.read(from), bytes, "{from}");
        assert_eq!(changes(&m, ""), named(&[("new.txt", None)]), "{from}");
        // A restart forgets the failed read: the target is as it was.
        m.env.cas.clear_error(Rpc::ReadTree);
        let served = m.env.overlay.root_tree_id();
        let m = m.restart(served);
        assert_eq!(m.read("src/lib.rs"), b"lib", "{from}");
    }
}
