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

//! The full read path through a real FUSE mount over a `FakeCas`, mounted
//! through `VfsCore` and `FuserAdapter` without gRPC.
//!
//! Skipped (with a notice) when FUSE is unavailable, unless
//! `JJ_VFS_REQUIRE_E2E=1`, which makes a missing FUSE a failure.

mod jjfsd_guard;
mod read_support;

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;

use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::fuser_adapter::AdapterConfig;
use core_vfs_reimpl::fuser_adapter::FuserAdapter;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::vfs_core::VfsCore;
use jjfsd::backends::jj_directory::root_directory;
use jjfsd::backends::jj_directory::root_extensions;
use jjfsd::cas::CasClient;
use jjfsd::cas::WorkspaceRef;
use jjfsd::fake_cas::FakeCas;
use jjfsd::marker::MarkerConfig;
use jjfsd_guard::can_mount;
use read_support::Node;
use read_support::fixture;

fn walk_mount(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Node>) {
    let mut entries: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = format!("{prefix}{}", entry.file_name().to_str().unwrap());
        let metadata = fs::symlink_metadata(entry.path()).unwrap();
        // Every node belongs to the mount owner.
        // SAFETY: getuid and getgid have no preconditions and cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        assert_eq!((metadata.uid(), metadata.gid()), (uid, gid), "{path}");
        let node = if metadata.is_dir() {
            walk_mount(&entry.path(), &format!("{path}/"), out);
            Node::Dir
        } else if metadata.is_symlink() {
            let target = fs::read_link(entry.path()).unwrap();
            Node::Symlink(target.to_str().unwrap().to_owned())
        } else {
            let content = fs::read(entry.path()).unwrap();
            Node::File {
                size: metadata.len(),
                perm: (metadata.permissions().mode() & 0o777) as u16,
                content,
            }
        };
        out.insert(path, node);
    }
}

#[test]
fn the_full_read_path_matches_the_fixture_through_a_mount() {
    if !can_mount() {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let cas = Arc::new(FakeCas::new());
    let (root_id, expected) = fixture(&cas);
    let workspace = WorkspaceRef::new("repo", "ws");
    let marker = MarkerConfig {
        daemon_socket: PathBuf::from("/run/jj-daemon/daemon.sock"),
        workspace: workspace.clone(),
    };
    let client: Arc<dyn CasClient> = cas.clone();
    let extensions = root_extensions(client, workspace, Some(marker));
    // SAFETY: getuid and getgid have no preconditions and cannot fail.
    let owner = UserContext::new(unsafe { libc::getuid() }, unsafe { libc::getgid() });
    let core = VfsCore::new(
        Box::new(root_directory(root_id)),
        owner,
        extensions,
        Arc::new(RealClock),
        rt.handle().clone(),
    );
    let mount_dir = tempfile::tempdir().unwrap();
    let session = FuserAdapter::new(Arc::new(core), AdapterConfig::default())
        .mount(mount_dir.path())
        .unwrap();

    let mut found = BTreeMap::new();
    walk_mount(mount_dir.path(), "", &mut found);
    let marker_entries: Vec<_> = found
        .keys()
        .filter(|path| *path == ".jj" || path.starts_with(".jj/"))
        .cloned()
        .collect();
    for path in &marker_entries {
        found.remove(path);
    }
    assert_eq!(found, expected);

    // The marker is there and read-only.
    assert_eq!(
        fs::read_to_string(mount_dir.path().join(".jj/working_copy/type")).unwrap(),
        "jj_daemon"
    );
    assert_eq!(
        fs::read_link(mount_dir.path().join(".jj/daemon.sock")).unwrap(),
        PathBuf::from("/run/jj-daemon/daemon.sock")
    );
    let error = fs::write(mount_dir.path().join(".jj/working_copy/type"), "x").unwrap_err();
    assert!(matches!(
        error.raw_os_error(),
        Some(libc::EPERM | libc::EACCES)
    ));
    let error = fs::create_dir(mount_dir.path().join(".jj/new")).unwrap_err();
    assert!(matches!(
        error.raw_os_error(),
        Some(libc::EPERM | libc::EACCES)
    ));

    // The same tree through the tools a user runs.
    let ls = Command::new("ls")
        .arg("-lR")
        .arg(mount_dir.path())
        .output()
        .unwrap();
    assert!(ls.status.success());
    let listing = String::from_utf8(ls.stdout).unwrap();
    assert!(listing.contains("link -> a.txt"), "{listing}");
    assert!(listing.contains("lnk -> ../a.txt"), "{listing}");
    let cat = Command::new("cat")
        .arg(mount_dir.path().join("sub/deep/c.txt"))
        .output()
        .unwrap();
    assert_eq!(cat.stdout, b"deep");
    let readlink = Command::new("readlink")
        .arg(mount_dir.path().join("link"))
        .output()
        .unwrap();
    assert_eq!(readlink.stdout, b"a.txt\n");

    session.unmount().unwrap();
    // Cleaned up: nothing is mounted any more and the directory is empty.
    assert_eq!(fs::read_dir(mount_dir.path()).unwrap().count(), 0);
}
