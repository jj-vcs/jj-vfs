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

//! The write path through a real FUSE mount over a `FakeCas`: writes by
//! ordinary tools, a scripted snapshot and checkout, and `cat` after a
//! checkout showing the new tree, not the kernel's cached pages.
//!
//! Skipped (with a notice) when FUSE is unavailable, unless
//! `JJ_VFS_REQUIRE_E2E=1`, which makes a missing FUSE a failure.

mod write_support;
mod write_support_control;
mod write_support_dirs;

use std::fs;
use std::process::Command;
use std::sync::Arc;

use core_vfs::clock::RealClock;
use core_vfs::fuser_adapter::AdapterConfig;
use core_vfs::fuser_adapter::FuserAdapter;
use core_vfs::user_context::UserContext;
use core_vfs::vfs_core::VfsCore;
use jjfsd::backends::jj_directory::root_directory;
use jjfsd::backends::jj_directory::root_extensions;
use jjfsd::cas::CasClient;
use jjfsd::checkout::JjControlHandler;
use jjfsd::control::ControlHandler as _;
use jjfsd::control::DirtySignal;
use jjfsd::overlay::Overlay;
use write_support_control::entry;
use write_support_dirs::file;
use write_support_dirs::symlink;
use write_support_dirs::tree;

fn can_mount() -> bool {
    let fuse = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .is_ok();
    let fusermount = ["fusermount3", "fusermount"].iter().any(|name| {
        Command::new(name)
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
    });
    if fuse && fusermount {
        return true;
    }
    assert!(
        std::env::var("JJ_VFS_REQUIRE_E2E").as_deref() != Ok("1"),
        "FUSE is unavailable (/dev/fuse: {fuse}, fusermount: {fusermount}) and \
         JJ_VFS_REQUIRE_E2E=1"
    );
    eprintln!("skipping: FUSE is unavailable");
    false
}

fn cat(path: &std::path::Path) -> Vec<u8> {
    let output = Command::new("cat").arg(path).output().unwrap();
    assert!(output.status.success(), "cat {}", path.display());
    output.stdout
}

/// `O_APPEND` writes at jjfsd's end of file, even when the kernel's idea
/// of the size is older (here: from before a checkout made the file
/// longer, while a handle stayed open).
#[test]
fn an_append_after_a_checkout_lands_at_the_end() {
    use std::io::Write as _;

    if !can_mount() {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (cas, root) = write_support_dirs::fixture();
    let state_dir = tempfile::tempdir().unwrap();
    let (signal, _receiver) = DirtySignal::new();
    let overlay = Arc::new(Overlay::new(state_dir.path(), root.clone(), signal).unwrap());
    let client: Arc<dyn CasClient> = cas.clone();
    let mut extensions = root_extensions(client.clone(), write_support::workspace(), None);
    extensions.insert(overlay.clone());
    // SAFETY: getuid and getgid have no preconditions and cannot fail.
    let owner = UserContext::new(unsafe { libc::getuid() }, unsafe { libc::getgid() });
    let core = Arc::new(VfsCore::new(
        Box::new(root_directory(root)),
        owner,
        extensions,
        Arc::new(RealClock),
        rt.handle().clone(),
    ));
    let handler = JjControlHandler::new(core.clone(), overlay, client, write_support::workspace());
    let mount_dir = tempfile::tempdir().unwrap();
    let mount = mount_dir.path();
    let session = FuserAdapter::new(core, AdapterConfig::default())
        .mount(mount)
        .unwrap();

    let path = mount.join("a.txt");
    assert_eq!(cat(&path), b"alpha");
    let mut appender = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let longer = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"a longer alpha")),
        tree(
            "src",
            cas.insert_tree(vec![
                file("lib.rs", cas.insert_file(b"lib")),
                file("main.rs", cas.insert_file(b"main")),
                tree("deep", deep),
            ]),
        ),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    handler.checkout(&longer, None).unwrap();
    appender.write_all(b"X").unwrap();
    drop(appender);
    assert_eq!(cat(&path), b"a longer alphaX");

    // A new handle too.
    let mut appender = fs::OpenOptions::new().append(true).open(&path).unwrap();
    appender.write_all(b"Y").unwrap();
    drop(appender);
    assert_eq!(cat(&path), b"a longer alphaXY");

    session.unmount().unwrap();
}

/// An append the kernel placed at a stale end of file fills a whole page
/// there in its page cache; jjfsd writes the bytes at its own end and then
/// drops the kernel's pages and size, so a read soon after shows the real
/// file. (Not through a mapping: until the invalidation arrives the kernel's
/// size can be short, and reading a mapping past it raises SIGBUS.)
#[test]
fn a_relocated_append_leaves_no_stale_page() {
    use std::io::Write as _;

    if !can_mount() {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let cas = Arc::new(jjfsd::fake_cas::FakeCas::new());
    let page = 4096;
    let root = cas.insert_tree(vec![file("f", cas.insert_file(&vec![b'a'; page]))]);
    let state_dir = tempfile::tempdir().unwrap();
    let (signal, _receiver) = DirtySignal::new();
    let overlay = Arc::new(Overlay::new(state_dir.path(), root.clone(), signal).unwrap());
    let client: Arc<dyn CasClient> = cas.clone();
    let mut extensions = root_extensions(client.clone(), write_support::workspace(), None);
    extensions.insert(overlay.clone());
    // SAFETY: getuid and getgid have no preconditions and cannot fail.
    let owner = UserContext::new(unsafe { libc::getuid() }, unsafe { libc::getgid() });
    let core = Arc::new(VfsCore::new(
        Box::new(root_directory(root)),
        owner,
        extensions,
        Arc::new(RealClock),
        rt.handle().clone(),
    ));
    let handler = JjControlHandler::new(core.clone(), overlay, client, write_support::workspace());
    let mount_dir = tempfile::tempdir().unwrap();
    let session = FuserAdapter::new(core, AdapterConfig::default())
        .mount(mount_dir.path())
        .unwrap();

    let path = mount_dir.path().join("f");
    assert_eq!(cat(&path).len(), page);
    let mut appender = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let longer = cas.insert_tree(vec![file("f", cas.insert_file(&vec![b'b'; 2 * page]))]);
    handler.checkout(&longer, None).unwrap();
    appender.write_all(&vec![b'X'; page]).unwrap();
    let mut expected = vec![b'b'; 2 * page];
    expected.extend(vec![b'X'; page]);
    let mut seen = Vec::new();
    for _ in 0..50 {
        seen = fs::read(&path).unwrap();
        if seen == expected {
            break;
        }
        // The invalidation is sent after the write's reply.
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        seen == expected,
        "{:?}",
        String::from_utf8_lossy(&seen[..seen.len().min(64)])
    );
    drop(appender);
    session.unmount().unwrap();
}

#[test]
fn writes_snapshot_and_checkout_through_a_mount() {
    if !can_mount() {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (cas, root) = write_support_dirs::fixture();
    let state_dir = tempfile::tempdir().unwrap();
    let (signal, mut receiver) = DirtySignal::new();
    let overlay = Arc::new(Overlay::new(state_dir.path(), root.clone(), signal).unwrap());
    let client: Arc<dyn CasClient> = cas.clone();
    let mut extensions = root_extensions(client.clone(), write_support::workspace(), None);
    extensions.insert(overlay.clone());
    // SAFETY: getuid and getgid have no preconditions and cannot fail.
    let owner = UserContext::new(unsafe { libc::getuid() }, unsafe { libc::getgid() });
    let core = Arc::new(VfsCore::new(
        Box::new(root_directory(root)),
        owner,
        extensions,
        Arc::new(RealClock),
        rt.handle().clone(),
    ));
    let handler = JjControlHandler::new(
        core.clone(),
        overlay.clone(),
        client,
        write_support::workspace(),
    );
    let mount_dir = tempfile::tempdir().unwrap();
    let mount = mount_dir.path();
    let session = FuserAdapter::new(core, AdapterConfig::default())
        .mount(mount)
        .unwrap();

    // Read first, so the kernel caches the old pages.
    assert_eq!(cat(&mount.join("a.txt")), b"alpha");
    assert_eq!(cat(&mount.join("src/main.rs")), b"main");

    // An editor's save, a new directory and a removal, by ordinary tools.
    fs::write(mount.join("src/.main.rs.swp"), b"saved main").unwrap();
    fs::rename(mount.join("src/.main.rs.swp"), mount.join("src/main.rs")).unwrap();
    fs::create_dir(mount.join("out")).unwrap();
    fs::write(mount.join("out/log"), b"log").unwrap();
    let status = Command::new("rm")
        .arg(mount.join("src/lib.rs"))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        receiver.try_recv().is_some(),
        "the mount announced itself dirty"
    );

    let outcome = handler.snapshot().unwrap();
    assert_eq!(
        outcome.entries,
        vec![
            entry::file("out/log", cas.insert_file(b"log")),
            entry::deleted("src/lib.rs"),
            entry::file("src/main.rs", cas.insert_file(b"saved main")),
        ]
    );

    // jj-daemon commits it, and `jj new` later moves to another tree.
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let committed = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        tree(
            "out",
            cas.insert_tree(vec![file("log", cas.insert_file(b"log"))]),
        ),
        tree(
            "src",
            cas.insert_tree(vec![
                file("main.rs", cas.insert_file(b"saved main")),
                tree("deep", deep.clone()),
            ]),
        ),
        symlink("link", cas.insert_symlink("a.txt")),
    ]);
    handler
        .checkout(&committed, Some(outcome.snapshot_gen))
        .unwrap();
    assert!(!handler.has_dirty_entries());
    assert_eq!(cat(&mount.join("src/main.rs")), b"saved main");

    let other = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"ALPHA from elsewhere")),
        tree(
            "src",
            cas.insert_tree(vec![
                file("main.rs", cas.insert_file(b"other main")),
                tree("deep", deep),
            ]),
        ),
    ]);
    handler.checkout(&other, None).unwrap();
    assert_eq!(cat(&mount.join("a.txt")), b"ALPHA from elsewhere");
    assert_eq!(cat(&mount.join("src/main.rs")), b"other main");
    assert!(!mount.join("link").exists());
    assert!(!mount.join("out").exists());

    session.unmount().unwrap();
}
