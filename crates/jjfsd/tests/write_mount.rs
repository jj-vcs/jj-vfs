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

use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::fuser_adapter::AdapterConfig;
use core_vfs_reimpl::fuser_adapter::FuserAdapter;
use core_vfs_reimpl::user_context::UserContext;
use core_vfs_reimpl::vfs_core::VfsCore;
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

/// The fixture served through a real FUSE mount with the default kernel
/// cache timeouts, and the handler that snapshots and checks it out.
struct Mounted {
    cas: Arc<jjfsd::fake_cas::FakeCas>,
    core: Arc<VfsCore>,
    handler: JjControlHandler,
    session: Option<core_vfs_reimpl::fuser_adapter::MountSession>,
    mount_dir: tempfile::TempDir,
    _state_dir: tempfile::TempDir,
    _receiver: jjfsd::control::DirtyReceiver,
    _rt: tokio::runtime::Runtime,
}

impl Mounted {
    fn fixture() -> Option<Self> {
        Self::fixture_with(AdapterConfig::default())
    }

    fn fixture_with(config: AdapterConfig) -> Option<Self> {
        let (cas, root) = write_support_dirs::fixture();
        Self::on_tree(config, cas, root)
    }

    fn on_tree(
        config: AdapterConfig,
        cas: Arc<jjfsd::fake_cas::FakeCas>,
        root: jjfsd::cas::TreeId,
    ) -> Option<Self> {
        if !can_mount() {
            return None;
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let (signal, receiver) = DirtySignal::new();
        let overlay = Arc::new(Overlay::new(state_dir.path(), root.clone(), signal).unwrap());
        // As after the first `Settings` (no excludes): jjfsd serves nothing
        // before them, and "not ignored" is a doubt until they arrive.
        overlay.apply_settings(&jjfsd::settings::Settings {
            excludes: vec![],
            jj_lib_version: jjfsd::settings::JJ_LIB_VERSION.to_owned(),
        });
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
        let handler =
            JjControlHandler::new(core.clone(), overlay, client, write_support::workspace());
        let mount_dir = tempfile::tempdir().unwrap();
        let session = FuserAdapter::new(core.clone(), config)
            .mount(mount_dir.path())
            .unwrap();
        Some(Self {
            cas,
            core,
            handler,
            session: Some(session),
            mount_dir,
            _state_dir: state_dir,
            _receiver: receiver,
            _rt: rt,
        })
    }

    fn path(&self, path: &str) -> std::path::PathBuf {
        self.mount_dir.path().join(path)
    }

    fn len(&self, path: &str) -> u64 {
        fs::metadata(self.path(path)).unwrap().len()
    }

    fn mode(&self, path: &str) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(self.path(path)).unwrap().permissions().mode()
    }

    fn link(&self, path: &str) -> std::path::PathBuf {
        fs::read_link(self.path(path)).unwrap()
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            session.unmount().unwrap();
        }
    }
}

fn executable(name: &str, id: jjfsd::cas::FileId) -> jjfsd::cas::TreeEntry {
    jjfsd::cas::TreeEntry {
        name: name.to_owned(),
        kind: jjfsd::cas::TreeEntryKind::File {
            file_id: id,
            executable: true,
            size: None,
        },
    }
}

/// The kernel keeps entries and attributes for the whole timeout of
/// `AdapterConfig`; only checkout's invalidations make it ask again. Every
/// check below runs right after the checkout, well within the timeout.
#[test]
fn a_checkout_leaves_no_stale_kernel_cache() {
    // Negative entries kept as long as positive ones, so a missing
    // invalidation of the added name fails however slow the test runs.
    let config = AdapterConfig {
        negative_ttl: AdapterConfig::default().entry_ttl,
        ..AdapterConfig::default()
    };
    let Some(m) = Mounted::fixture_with(config) else {
        return;
    };
    // Fill every kernel cache: attributes, pages, a symlink target, a
    // positive and a negative entry.
    assert_eq!(m.len("a.txt"), 5);
    assert_eq!(cat(&m.path("a.txt")), b"alpha");
    assert_eq!(m.link("link"), std::path::Path::new("a.txt"));
    assert_eq!(m.mode("src/main.rs") & 0o111, 0);
    assert_eq!(m.len("src/lib.rs"), 3);
    assert_eq!(m.len("src/deep/x"), 1);
    assert!(!m.path("b.txt").exists());

    let cas = &m.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"xyz"))]);
    let other = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"a longer alpha")),
        file("b.txt", cas.insert_file(b"bee")),
        tree(
            "src",
            cas.insert_tree(vec![
                executable("main.rs", cas.insert_file(b"main")),
                tree("deep", deep),
            ]),
        ),
        symlink("link", cas.insert_symlink("src/main.rs")),
    ]);
    m.handler.checkout(&other, None).unwrap();

    // Stat before any read: a read makes the kernel fetch the attributes
    // again for the access time, which would hide a missing invalidation.
    assert_eq!(m.len("src/deep/x"), 3);
    assert_eq!(m.len("a.txt"), 14);
    assert_eq!(cat(&m.path("a.txt")), b"a longer alpha");
    assert_eq!(m.link("link"), std::path::Path::new("src/main.rs"));
    assert_eq!(m.mode("src/main.rs") & 0o111, 0o111);
    assert!(!m.path("src/lib.rs").exists());
    assert_eq!(cat(&m.path("b.txt")), b"bee");
}

/// A checkout whose tree has an entry of another kind at the name of an
/// ignored one replaces it. The kernel must not keep serving the old entry
/// (the directory that is a file now, the file that is a directory, the
/// symlink that is a file), and what is written there afterwards must go to
/// the new entry.
#[test]
fn a_checkout_replacing_an_ignored_entry_with_another_kind_leaves_no_stale_entry() {
    let (cas, root) = write_support_dirs::fixture_with_rules("out\ngen\nln\n");
    let Some(m) = Mounted::on_tree(AdapterConfig::default(), cas, root) else {
        return;
    };
    fs::create_dir(m.path("out")).unwrap();
    fs::write(m.path("out/f"), b"build output").unwrap();
    fs::write(m.path("gen"), b"generated").unwrap();
    std::os::unix::fs::symlink("a.txt", m.path("ln")).unwrap();
    // Fill the kernel's entry and attribute caches.
    assert!(m.path("out").is_dir());
    assert_eq!(cat(&m.path("out/f")), b"build output");
    assert_eq!(cat(&m.path("gen")), b"generated");
    assert_eq!(cat(&m.path("ln")), b"alpha");

    let cas = &m.cas;
    let tracked = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"out\ngen\nln\n")),
        file("a.txt", cas.insert_file(b"alpha")),
        file("out", cas.insert_file(b"tracked file")),
        tree(
            "gen",
            cas.insert_tree(vec![file("a", cas.insert_file(b"in gen"))]),
        ),
        file("ln", cas.insert_file(b"tracked in place of the link")),
    ]);
    m.handler.checkout(&tracked, None).unwrap();

    assert_eq!(cat(&m.path("out")), b"tracked file");
    assert_eq!(cat(&m.path("gen/a")), b"in gen");
    assert!(m.path("gen").is_dir());
    assert_eq!(cat(&m.path("ln")), b"tracked in place of the link");
}

/// `a.o` and `b.o` are linked and ignored. A rule change that ignores only
/// `a.o` shows `b.o`: the snapshot splits it off as a file of its own. The
/// kernel has `b.o` cached as the shared inode, so the split must tell it:
/// what is written to `b.o` afterwards belongs to `b.o` (and the next
/// snapshot), never to the ignored `a.o`, and `a.o` shows one link.
#[test]
fn a_snapshot_that_splits_a_linked_name_off_leaves_no_stale_entry() {
    use std::os::unix::fs::MetadataExt as _;

    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let Some(m) = Mounted::on_tree(AdapterConfig::default(), cas, root) else {
        return;
    };
    fs::write(m.path("a.o"), b"object").unwrap();
    fs::hard_link(m.path("a.o"), m.path("b.o")).unwrap();
    // Fill the kernel's entry and attribute caches.
    assert_eq!(cat(&m.path("a.o")), b"object");
    assert_eq!(cat(&m.path("b.o")), b"object");
    assert_eq!(fs::metadata(m.path("a.o")).unwrap().nlink(), 2);

    fs::write(m.path(".gitignore"), b"a.o\n").unwrap();
    let reported: Vec<String> = m
        .handler
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.repo_path)
        .collect();
    assert!(reported.contains(&"b.o".to_owned()), "{reported:?}");
    assert_eq!(
        fs::metadata(m.path("a.o")).unwrap().nlink(),
        1,
        "the kernel still shows the link count from before the split"
    );

    fs::write(m.path("b.o"), b"edited").unwrap();
    assert_eq!(cat(&m.path("a.o")), b"object", "the edit went into a.o");
    let reported: Vec<String> = m
        .handler
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.repo_path)
        .collect();
    assert!(
        reported.contains(&"b.o".to_owned()),
        "the edit of b.o is not in the next snapshot: {reported:?}"
    );
}

/// `a.o` and `b.o` are linked and ignored; a checkout whose tree tracks
/// `b.o` takes that name from the shared inode. The kernel must look `b.o`
/// up again: it shows the committed bytes, a write to it never reaches the
/// ignored `a.o`, and `a.o` shows one link.
#[test]
fn a_checkout_that_tracks_a_linked_name_leaves_no_stale_entry() {
    use std::os::unix::fs::MetadataExt as _;

    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
    let Some(m) = Mounted::on_tree(AdapterConfig::default(), cas, root) else {
        return;
    };
    fs::write(m.path("a.o"), b"object").unwrap();
    fs::hard_link(m.path("a.o"), m.path("b.o")).unwrap();
    assert_eq!(cat(&m.path("a.o")), b"object");
    assert_eq!(cat(&m.path("b.o")), b"object");
    assert_eq!(fs::metadata(m.path("a.o")).unwrap().nlink(), 2);

    let cas = &m.cas;
    let tracked = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\n")),
        file("a.txt", cas.insert_file(b"alpha")),
        file("b.o", cas.insert_file(b"committed")),
    ]);
    m.handler.checkout(&tracked, None).unwrap();

    assert_eq!(cat(&m.path("b.o")), b"committed");
    assert_eq!(cat(&m.path("a.o")), b"object");
    assert_eq!(fs::metadata(m.path("a.o")).unwrap().nlink(), 1);
    fs::write(m.path("b.o"), b"edited").unwrap();
    assert_eq!(cat(&m.path("a.o")), b"object", "the edit went into a.o");
    let reported: Vec<String> = m
        .handler
        .snapshot()
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.repo_path)
        .collect();
    assert!(
        reported.contains(&"b.o".to_owned()),
        "the edit of b.o is not in the next snapshot: {reported:?}"
    );
}

/// A checkout whose tree has a file `target` where the ignored directory
/// `target/` was takes the directory, with `target/x`, a name of a file
/// linked from `b.o`. jjfsd drops that name (`b.o` keeps the bytes, one
/// link left), and the kernel must be told: the attributes it cached for the
/// inode still say two links otherwise, for the whole attribute timeout.
#[test]
fn a_checkout_over_an_ignored_directory_refreshes_a_linked_name_outside_it() {
    use std::os::unix::fs::MetadataExt as _;

    let (cas, root) = write_support_dirs::fixture_with_rules("*.o\ntarget/\n");
    let Some(m) = Mounted::on_tree(AdapterConfig::default(), cas, root) else {
        return;
    };
    fs::create_dir(m.path("target")).unwrap();
    fs::write(m.path("target/x"), b"object").unwrap();
    fs::hard_link(m.path("target/x"), m.path("b.o")).unwrap();
    assert_eq!(fs::metadata(m.path("b.o")).unwrap().nlink(), 2);
    let generation = m.handler.snapshot().unwrap().snapshot_gen;

    let cas = &m.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let src = cas.insert_tree(vec![
        file("lib.rs", cas.insert_file(b"lib")),
        file("main.rs", cas.insert_file(b"main")),
        tree("deep", deep),
    ]);
    let new_root = cas.insert_tree(vec![
        file(".gitignore", cas.insert_file(b"*.o\ntarget/\n")),
        file("a.txt", cas.insert_file(b"alpha")),
        symlink("link", cas.insert_symlink("a.txt")),
        tree("src", src),
        file("target", cas.insert_file(b"a file now")),
    ]);
    m.handler.checkout(&new_root, Some(generation)).unwrap();
    assert_eq!(
        fs::metadata(m.path("b.o")).unwrap().nlink(),
        1,
        "the kernel still shows the link count from before the checkout"
    );
    assert_eq!(cat(&m.path("b.o")), b"object");
}

/// A snapshot's checkout retires what was written through the mount: files
/// and symlinks committed as they are, and ones the new tree gives other
/// content (`jj new` right after the snapshot).
#[test]
fn retiring_a_snapshot_leaves_no_stale_kernel_cache() {
    let Some(m) = Mounted::fixture() else {
        return;
    };
    fs::write(m.path("a.txt"), b"written").unwrap();
    fs::write(m.path("src/main.rs"), b"local main").unwrap();
    std::os::unix::fs::symlink("a.txt", m.path("kept")).unwrap();
    std::os::unix::fs::symlink("a.txt", m.path("moved")).unwrap();
    assert_eq!(cat(&m.path("src/main.rs")), b"local main");
    // Stat after the read, so the kernel holds these attributes.
    assert_eq!(m.len("a.txt"), 7);
    assert_eq!(m.len("src/main.rs"), 10);
    assert_eq!(m.link("moved"), std::path::Path::new("a.txt"));

    let outcome = m.handler.snapshot().unwrap();
    let cas = &m.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let new_root = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"written")),
        symlink("kept", cas.insert_symlink("a.txt")),
        symlink("link", cas.insert_symlink("a.txt")),
        symlink("moved", cas.insert_symlink("src")),
        tree(
            "src",
            cas.insert_tree(vec![
                file("lib.rs", cas.insert_file(b"lib")),
                file("main.rs", cas.insert_file(b"the tree's main")),
                tree("deep", deep),
            ]),
        ),
    ]);
    m.handler
        .checkout(&new_root, Some(outcome.snapshot_gen))
        .unwrap();

    assert_eq!(m.len("a.txt"), 7);
    assert_eq!(cat(&m.path("a.txt")), b"written");
    assert_eq!(m.link("kept"), std::path::Path::new("a.txt"));
    assert_eq!(m.len("src/main.rs"), 15);
    assert_eq!(cat(&m.path("src/main.rs")), b"the tree's main");
    assert_eq!(m.link("moved"), std::path::Path::new("src"));
    assert!(m.handler.snapshot().unwrap().entries.is_empty());
}

/// A file committed as written keeps its pages in the kernel, even with
/// `FUSE_AUTO_INVAL_DATA`: reading it after its checkout calls no
/// `ReadFile`. It keeps the mode set locally too, as on a disk where jj
/// records only the executable bit.
#[test]
fn a_file_committed_as_written_keeps_its_pages_and_its_mode() {
    use std::os::unix::fs::PermissionsExt as _;

    let Some(m) = Mounted::fixture() else {
        return;
    };
    fs::write(m.path("a.txt"), b"written").unwrap();
    fs::set_permissions(m.path("a.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(cat(&m.path("a.txt")), b"written");
    assert_eq!(m.mode("a.txt") & 0o777, 0o600);

    let outcome = m.handler.snapshot().unwrap();
    let cas = &m.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let committed = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"written")),
        symlink("link", cas.insert_symlink("a.txt")),
        tree(
            "src",
            cas.insert_tree(vec![
                file("lib.rs", cas.insert_file(b"lib")),
                file("main.rs", cas.insert_file(b"main")),
                tree("deep", deep),
            ]),
        ),
    ]);
    m.handler
        .checkout(&committed, Some(outcome.snapshot_gen))
        .unwrap();

    assert_eq!(m.mode("a.txt") & 0o777, 0o600);
    let reads = cas.calls().read_file;
    assert_eq!(cat(&m.path("a.txt")), b"written");
    assert_eq!(
        cas.calls().read_file,
        reads,
        "served from the kernel's pages"
    );
}

/// Like the test above, with nothing between the write and the snapshot:
/// the first read after the checkout is the first `getattr` since the
/// write, and still calls no `ReadFile`. The content fills whole pages: the
/// kernel keeps only pages a write filled completely.
#[test]
fn the_first_read_after_committing_a_write_uses_the_kernels_pages() {
    let Some(m) = Mounted::fixture() else {
        return;
    };
    let content = vec![b'w'; 16 * 4096];
    fs::write(m.path("a.txt"), &content).unwrap();
    let outcome = m.handler.snapshot().unwrap();
    let cas = &m.cas;
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    let committed = cas.insert_tree(vec![
        file("a.txt", cas.insert_file(&content)),
        symlink("link", cas.insert_symlink("a.txt")),
        tree(
            "src",
            cas.insert_tree(vec![
                file("lib.rs", cas.insert_file(b"lib")),
                file("main.rs", cas.insert_file(b"main")),
                tree("deep", deep),
            ]),
        ),
    ]);
    m.handler
        .checkout(&committed, Some(outcome.snapshot_gen))
        .unwrap();
    let reads = cas.calls().read_file;
    assert_eq!(cat(&m.path("a.txt")), content);
    assert_eq!(
        cas.calls().read_file,
        reads,
        "served from the kernel's pages"
    );
}

/// The tree `write_support_dirs::fixture` serves, plus `new.txt` at the root
/// and `src/new.rs`.
fn fixture_plus_new_names(cas: &jjfsd::fake_cas::FakeCas) -> jjfsd::cas::TreeId {
    let deep = cas.insert_tree(vec![file("x", cas.insert_file(b"x"))]);
    cas.insert_tree(vec![
        file("a.txt", cas.insert_file(b"alpha")),
        file("new.txt", cas.insert_file(b"new")),
        tree(
            "src",
            cas.insert_tree(vec![
                file("lib.rs", cas.insert_file(b"lib")),
                file("main.rs", cas.insert_file(b"main")),
                file("new.rs", cas.insert_file(b"new rs")),
                tree("deep", deep),
            ]),
        ),
        symlink("link", cas.insert_symlink("a.txt")),
    ])
}

/// Asserts that `path` does not exist: `ENOENT`, not another error.
fn assert_missing(path: &std::path::Path) {
    let error = fs::symlink_metadata(path).unwrap_err();
    assert_eq!(
        error.raw_os_error(),
        Some(libc::ENOENT),
        "{}: {error}",
        path.display()
    );
}

/// A name the kernel holds a negative entry for is found right after a
/// checkout adds it, at the root and in a subdirectory, for a strict
/// checkout and for one that keeps entries after a snapshot generation (how
/// an idle mount follows another machine). Negative entries are kept as long
/// as positive ones, so only the checkout's `inval_entry` can make the kernel
/// look the name up again.
#[test]
fn a_name_a_checkout_adds_is_found_at_once() {
    for keeping in [false, true] {
        let config = AdapterConfig {
            negative_ttl: AdapterConfig::default().entry_ttl,
            ..AdapterConfig::default()
        };
        let Some(m) = Mounted::fixture_with(config) else {
            return;
        };
        assert_missing(&m.path("new.txt"));
        assert_missing(&m.path("src/new.rs"));
        // The kernel cached both misses: looking again does not reach jjfsd,
        // so only the checkout's invalidation can make the names appear.
        let lookups = m.core.lookup_count();
        assert_missing(&m.path("new.txt"));
        assert_missing(&m.path("src/new.rs"));
        assert_eq!(
            m.core.lookup_count(),
            lookups,
            "a miss was not cached, keeping: {keeping}"
        );
        let added = fixture_plus_new_names(&m.cas);
        let keep = keeping.then(|| m.handler.snapshot().unwrap().snapshot_gen);
        m.handler.checkout(&added, keep).unwrap();
        assert!(m.path("new.txt").exists(), "new.txt, keeping: {keeping}");
        assert!(
            m.path("src/new.rs").exists(),
            "src/new.rs, keeping: {keeping}"
        );
        assert_eq!(cat(&m.path("new.txt")), b"new");
    }
}

/// `> file` (and an editor's in-place save) on a committed file reaches
/// jjfsd as a truncate to 0, which needs none of the old content: it works
/// while jj-daemon is down, once the file's attributes are known.
#[test]
fn overwriting_a_committed_file_needs_no_daemon() {
    let Some(m) = Mounted::fixture() else {
        return;
    };
    assert_eq!(m.len("a.txt"), 5);
    for rpc in [
        jjfsd::fake_cas::Rpc::ReadFile,
        jjfsd::fake_cas::Rpc::StatFile,
    ] {
        m.cas.inject_error(
            rpc,
            core_vfs_reimpl::error::VfsError::unavailable("jj-daemon is down"),
        );
    }
    fs::write(m.path("a.txt"), b"offline").unwrap();
    assert_eq!(cat(&m.path("a.txt")), b"offline");
    assert_eq!(m.cas.calls().read_file, 0);
}

/// A partial truncate of a committed file whose pages the kernel holds: the
/// size and the content read after it are the kept prefix only.
#[test]
fn a_partial_truncate_after_a_read_shows_the_kept_prefix() {
    let Some(m) = Mounted::fixture() else {
        return;
    };
    assert_eq!(cat(&m.path("a.txt")), b"alpha");
    fs::OpenOptions::new()
        .write(true)
        .open(m.path("a.txt"))
        .unwrap()
        .set_len(2)
        .unwrap();
    assert_eq!(m.len("a.txt"), 2);
    assert_eq!(cat(&m.path("a.txt")), b"al");
    // The read's 5 bytes, dropped at its release, then the 2 kept.
    assert_eq!(m.cas.calls().read_file_bytes, 5 + 2);
}

/// cargo's `link_or_copy`: a build script is written once, hard-linked to
/// `build-script-build` in an ignored directory, and run through the link.
/// The link needs no writable handle, so a fork elsewhere can never hold one
/// open across the exec (which `ETXTBSY` would answer).
#[test]
fn a_build_script_hard_linked_in_target_runs() {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;

    if !can_mount() {
        return;
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (cas, root) = write_support_dirs::fixture_with_rules("target/\n");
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

    let dir = mount_dir.path().join("target/debug/build/app-1234");
    fs::create_dir_all(&dir).unwrap();
    let script = dir.join("build_script_build-1234");
    // Written by a child process, as rustc writes it: a writable descriptor
    // held by this (multi-threaded, forking) test process could leak into
    // another test's child and make the exec below fail with `ETXTBSY`,
    // which is the very race the hard link removes from cargo.
    let source = tempfile::tempdir().unwrap();
    let source = source.path().join("script");
    fs::write(&source, b"#!/bin/sh\necho built\n").unwrap();
    let copied = Command::new("cp")
        .arg(&source)
        .arg(&script)
        .status()
        .unwrap();
    assert!(copied.success());
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let link = dir.join("build-script-build");
    fs::hard_link(&script, &link).unwrap();
    let (a, b) = (fs::metadata(&script).unwrap(), fs::metadata(&link).unwrap());
    assert_eq!(a.ino(), b.ino());
    assert_eq!((a.nlink(), b.nlink()), (2, 2));
    for _ in 0..20 {
        let output = Command::new(&link).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"built\n");
    }
    // A tracked path is never linked.
    let refused = fs::hard_link(mount_dir.path().join("a.txt"), dir.join("a.txt")).unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EPERM));
    // One name goes, the other keeps the bytes.
    fs::remove_file(&script).unwrap();
    assert_eq!(fs::metadata(&link).unwrap().nlink(), 1);
    assert_eq!(Command::new(&link).output().unwrap().stdout, b"built\n");
    assert!(handler.snapshot().unwrap().entries.is_empty());
    session.unmount().unwrap();
}

/// An ignored file is offered to the kernel for passthrough. Whether the kernel
/// takes it depends on its privileges (it needs `CAP_SYS_ADMIN`; without it the
/// adapter serves the same opens normally), and either way the file behaves
/// the same: its bytes and size are what was written, also through a second
/// open of the inode, and it is never part of a snapshot.
#[test]
fn an_ignored_file_behaves_the_same_with_or_without_passthrough() {
    use std::io::Read as _;
    use std::io::Seek as _;
    use std::io::Write as _;

    let Some(m) = Mounted::fixture() else {
        return;
    };
    fs::write(m.path(".gitignore"), b"*.o\n").unwrap();
    let outcome = m.handler.snapshot().unwrap();
    assert_eq!(outcome.entries.len(), 1, "{:?}", outcome.entries);

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(m.path("build.o"))
        .unwrap();
    file.write_all(b"first, second").unwrap();
    assert_eq!(file.metadata().unwrap().len(), 13);
    assert_eq!(m.len("build.o"), 13, "a stat of the path sees the write");
    file.set_len(5).unwrap();
    file.seek(std::io::SeekFrom::End(0)).unwrap();
    file.write_all(b" and more").unwrap();
    file.seek(std::io::SeekFrom::Start(0)).unwrap();
    let mut seen = String::new();
    file.read_to_string(&mut seen).unwrap();
    assert_eq!(seen, "first and more");
    assert_eq!(m.len("build.o"), 14);
    assert_eq!(cat(&m.path("build.o")), b"first and more");

    // Another open of the same inode, while the first is still open.
    let mut again = fs::OpenOptions::new()
        .append(true)
        .open(m.path("build.o"))
        .unwrap();
    again.write_all(b"!").unwrap();
    drop(again);
    assert_eq!(cat(&m.path("build.o")), b"first and more!");

    let outcome = m.handler.snapshot().unwrap();
    assert!(
        outcome.entries.iter().all(|e| e.repo_path != "build.o"),
        "an ignored file is never snapshotted: {:?}",
        outcome.entries
    );
    drop(file);
    assert_eq!(cat(&m.path("build.o")), b"first and more!");
    assert_eq!(m.len("build.o"), 15);
}
