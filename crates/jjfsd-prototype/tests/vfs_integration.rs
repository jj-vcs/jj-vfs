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

use std::path::Path;
use std::sync::Arc;

use jj_lib::object_id::ObjectId as _;
use jjfsd_prototype::path_mapper_all_commits::AllCommitsPathMapper;
// TODO: For simplicity in this PoC, we compile test_helpers directly using a
// path attribute. A cleaner, long-term solution would be to define a
// `test-helpers` Cargo feature in the library crate, make `tempfile` and
// `pollster` optional dependencies, and import `jjfsd` with the `test-helpers`
// feature enabled in `[dev-dependencies]`.
#[path = "../src/test_helpers.rs"]
mod test_helpers;
use jjfsd_prototype::vfs::PathMappedVfs;
use jjfsd_prototype::vfs::VirtualFilesystem;
use jjfsd_prototype::virtual_file::FileType;

#[tokio::test]
async fn test_vfs_read_real_repo_files() {
    // 1. Set up a real test jj repository with commits and files
    let (_temp_dir, repo, commit_id) = test_helpers::setup_test_repo().await;

    // 2. Initialize the mapper and JjVfsState
    let mapper = AllCommitsPathMapper::new(repo);
    let fs = PathMappedVfs::new(mapper);

    // 3. Look up the commit directory (the commit hex is the first level of
    //    components in the path mapper)
    let commit_dir = format!("commits/{}", commit_id.hex());

    // In JjVfsState, looking up a child of root (parent = 1) is done by name:
    let commit_dir_attr = fs
        .get_attributes(Path::new(&commit_dir))
        .await
        .expect("Failed to lookup commit directory");

    // Verify it is indeed a directory (kind = Directory)
    assert!(matches!(commit_dir_attr.file_type, FileType::Directory));

    // 4. Look up "file1.txt" inside the commit directory
    let file1_attr = fs
        .get_attributes(Path::new(&format!("{}/file1.txt", commit_dir)))
        .await
        .expect("Failed to lookup file1.txt");
    assert!(matches!(file1_attr.file_type, FileType::File));
    assert_eq!(file1_attr.size, 15); // "hello content 1" is 15 bytes

    // 5. Read the content of "file1.txt"
    let content = fs
        .read(Path::new(&format!("{}/file1.txt", commit_dir)), 0, 15)
        .await
        .expect("Failed to read file1.txt");
    assert_eq!(&*content, b"hello content 1");

    // 6. Look up "dir" inside the commit directory
    let dir_attr = fs
        .get_attributes(Path::new(&format!("{}/dir", commit_dir)))
        .await
        .expect("Failed to lookup dir");
    assert!(matches!(dir_attr.file_type, FileType::Directory));

    // 7. Look up "file2.txt" inside "dir"
    let file2_attr = fs
        .get_attributes(Path::new(&format!("{}/dir/file2.txt", commit_dir)))
        .await
        .expect("Failed to lookup file2.txt");
    assert!(matches!(file2_attr.file_type, FileType::File));
    assert_eq!(file2_attr.size, 15); // "hello content 2" is 15 bytes

    // 8. Read the content of "file2.txt"
    let content2 = fs
        .read(Path::new(&format!("{}/dir/file2.txt", commit_dir)), 0, 15)
        .await
        .expect("Failed to read file2.txt");
    assert_eq!(&*content2, b"hello content 2");

    // 9. Look up "symlink" inside the commit directory
    let symlink_attr = fs
        .get_attributes(Path::new(&format!("{}/symlink", commit_dir)))
        .await
        .expect("Failed to lookup symlink");
    assert!(matches!(symlink_attr.file_type, FileType::Symlink));
    assert_eq!(symlink_attr.size, 9); // "file1.txt" is 9 bytes

    // 10. Read the target of the symlink
    let target = fs
        .read_link(Path::new(&format!("{}/symlink", commit_dir)))
        .await
        .expect("Failed to read symlink");
    assert_eq!(target, Path::new("file1.txt").to_path_buf());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_vfs_mount() {
    // 1. Set up a real test jj repository with commits and files
    let (_temp_dir, repo, commit_id) = test_helpers::setup_test_repo().await;

    // 2. Initialize the mapper and JjVfsState
    let mapper = AllCommitsPathMapper::new(repo);
    let fs = PathMappedVfs::new(mapper);

    // 3. Create a temporary mountpoint directory
    let mount_dir = tempfile::tempdir().expect("Failed to create tempdir");
    let mountpoint = mount_dir.path().to_path_buf();

    // 4. Mount the filesystem
    let mut config = fuser::Config::default();
    config.mount_options = vec![
        fuser::MountOption::RO,
        fuser::MountOption::FSName("jjfs_test".to_string()),
    ];

    let session = fuser::spawn_mount(
        jjfsd_prototype::fuse::JjFuse::new(Arc::new(fs), tokio::runtime::Handle::current()),
        &mountpoint,
        &config,
    )
    .expect("Failed to mount filesystem");

    // 5. Verify the files are visible and readable via standard fs
    let commit_hex = commit_id.hex();
    let commit_dir = mountpoint.join("commits").join(&commit_hex);

    // Wait a bit or retry to make sure FUSE has finished mounting and is ready.
    let mut success = false;
    for _ in 0..20 {
        if commit_dir.exists() {
            success = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(success, "Mount point did not become ready in time");

    // Check file1.txt
    let file1_path = commit_dir.join("file1.txt");
    assert!(file1_path.exists());
    let file1_content = std::fs::read_to_string(&file1_path).expect("Failed to read file1.txt");
    assert_eq!(file1_content, "hello content 1");

    // Check partial read (ensures we don't return more data than requested,
    // which fails in FUSE)
    use std::io::Read as _;
    let mut file1 = std::fs::File::open(&file1_path).expect("Failed to open file1.txt");
    let mut partial_content = vec![0; 5];
    file1
        .read_exact(&mut partial_content)
        .expect("Failed to read 5 bytes");
    assert_eq!(partial_content, b"hello");

    // Check dir/file2.txt
    let file2_path = commit_dir.join("dir").join("file2.txt");
    assert!(file2_path.exists());
    let file2_content = std::fs::read_to_string(&file2_path).expect("Failed to read file2.txt");
    assert_eq!(file2_content, "hello content 2");

    // Check symlink
    let symlink_path = commit_dir.join("symlink");
    assert!(symlink_path.exists());
    let symlink_metadata =
        std::fs::symlink_metadata(&symlink_path).expect("Failed to get symlink metadata");
    assert!(symlink_metadata.file_type().is_symlink());
    let symlink_target = std::fs::read_link(&symlink_path).expect("Failed to read symlink");
    assert_eq!(symlink_target, Path::new("file1.txt").to_path_buf());

    // Explicitly unmount/drop session
    drop(session);
}

/// When two operations start from the same base operation, the repo has two
/// operation heads. Loading it through the workspace merges them into a new
/// "reconcile" operation, which should record the workspace it was made in,
/// like every other operation the workspace makes.
#[tokio::test]
async fn test_reconcile_operation_records_workspace_name() {
    use jj_lib::default_backend_factories::default_backend_factories;
    use jj_lib::default_backend_factories::default_working_copy_factories;
    use jj_lib::ref_name::WorkspaceName;
    use jj_lib::workspace::DefaultWorkspaceLoaderFactory;
    use jj_lib::workspace::WorkspaceLoaderFactory as _;

    let (temp_dir, repo, _commit_id) = test_helpers::setup_test_repo().await;

    // Commit two transactions that both start from `repo`'s operation.
    repo.start_transaction().commit("first").await.unwrap();
    repo.start_transaction().commit("second").await.unwrap();

    let workspace = DefaultWorkspaceLoaderFactory
        .create(temp_dir.path())
        .unwrap()
        .load(
            &test_helpers::user_settings(),
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
    let merged_repo = workspace.load_at_head().await.unwrap();
    let operation = merged_repo.operation();

    assert_eq!(
        operation.parent_ids().len(),
        2,
        "expected the head operation to reconcile the two divergent operations"
    );
    assert_eq!(
        operation.metadata().workspace_name.as_deref(),
        Some(WorkspaceName::DEFAULT)
    );
}
