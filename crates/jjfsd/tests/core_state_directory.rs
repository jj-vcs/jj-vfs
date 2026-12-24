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

//! A state directory shows the same through both dispatchers, whichever of them
//! used it last. Nothing is mounted.

mod write_support;
mod write_support_dirs;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs_reimpl::filesystem::Filesystem as _;
use core_vfs_reimpl::filesystem::SetAttrRequest;
use jjfsd::cas::TreeId;
use jjfsd::control::DirtyReceiver;
use jjfsd::control::DirtySignal;
use jjfsd::core_backends::AttrChanges;
use jjfsd::core_backends::CommittedTree;
use jjfsd::core_backends::Reply;
use jjfsd::core_backends::Workspace;
use jjfsd::fake_cas::FakeCas;
use jjfsd::fake_cas::Rpc;
use jjfsd::overlay::Overlay;
use tempfile::TempDir;
use write_support::owner;
use write_support::workspace;
use write_support_dirs::Mount;
use write_support_dirs::file;
use write_support_dirs::fixture_with_rules;
use write_support_dirs::tree;

const READ: OpenFlags = OpenFlags::new(libc::O_RDONLY);

/// What a path shows: its kind, mode, link count, and bytes or target.
type Shown = BTreeMap<String, (String, u16, u32, Vec<u8>)>;

fn join(dir: &str, name: &str) -> String {
    [dir, name].join("/").trim_start_matches('/').to_owned()
}

fn wait<T>(reply: Reply<T>) -> VfsResult<T> {
    match reply {
        Reply::Ready(result) => result,
        Reply::Pending(pending) => pending.run(),
    }
}

/// A workspace on the target dispatcher, with a state directory.
struct Target {
    workspace: Arc<Workspace>,
    overlay: Arc<Overlay>,
    receiver: DirtyReceiver,
    op: OpContext,
    _runtime: tokio::runtime::Runtime,
}

impl Target {
    fn start(cas: &Arc<FakeCas>, root: &TreeId, state: &Path) -> Self {
        let target = Self::start_without_links(cas, root, state);
        target.workspace.restore_links();
        target
    }

    fn start_without_links(cas: &Arc<FakeCas>, root: &TreeId, state: &Path) -> Self {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (signal, receiver) = DirtySignal::new();
        let overlay = Arc::new(Overlay::new(state, root.clone(), signal).unwrap());
        let owner = UserContext::new(1000, 1000);
        let tree = CommittedTree {
            cas: cas.clone(),
            workspace: workspace(),
            root: root.clone(),
            marker: None,
            times: None,
            owner,
        };
        let workspace = tree.open_with_changes(overlay.clone(), runtime.handle());
        Self {
            workspace: workspace.unwrap(),
            overlay,
            receiver,
            op: OpContext::new(owner),
            _runtime: runtime,
        }
    }

    fn ino(&self, path: &str) -> InodeId {
        let mut ino = InodeId::ROOT;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            let found = wait(self.workspace.lookup(&self.op, ino, name.as_ref()));
            let LookupResult::Found(found) = found.unwrap() else {
                panic!("no {name} of {path}");
            };
            ino = found.attr.ino;
        }
        ino
    }

    fn read(&self, path: &str) -> VfsResult<Vec<u8>> {
        let ino = self.ino(path);
        let fh = self.workspace.open(&self.op, ino, READ).unwrap().fh;
        let read = wait(self.workspace.read(&self.op, ino, fh, 0, 1 << 20));
        self.workspace.release(&self.op, ino, fh).unwrap();
        read
    }

    fn write(&self, path: &str, offset: u64, data: &[u8]) {
        let (ws, op, ino) = (&self.workspace, &self.op, self.ino(path));
        let fh = ws.open(op, ino, OpenFlags::new(libc::O_WRONLY)).unwrap().fh;
        let flags = OpenFlags::new(libc::O_RDWR);
        let written = wait(ws.write(op, ino, fh, offset, data, flags)).unwrap();
        assert_eq!(written as usize, data.len());
        ws.release(op, ino, fh).unwrap();
    }

    fn set(&self, path: &str, changes: AttrChanges) {
        let ino = self.ino(path);
        wait(self.workspace.setattr(&self.op, ino, None, changes)).unwrap();
    }

    fn chmod(&self, path: &str, mode: u16) {
        let perm = Some(mode);
        self.set(
            path,
            AttrChanges {
                perm,
                ..Default::default()
            },
        );
    }

    fn truncate(&self, path: &str, size: u64) {
        let size = Some(size);
        self.set(
            path,
            AttrChanges {
                size,
                ..Default::default()
            },
        );
    }

    fn list(&self, path: &str) -> VfsResult<Vec<String>> {
        let ino = self.ino(path);
        let (ws, op) = (&self.workspace, &self.op);
        let fh = wait(ws.opendir(op, ino, READ))?.directory_handle;
        let entries = wait(ws.readdir(op, ino, fh, 0, 1000))?;
        let names = entries.into_iter().map(|entry| entry.name);
        let names = names.filter(|name| name != "." && name != "..");
        Ok(names.map(|name| name.into_string().unwrap()).collect())
    }

    fn show(&self) -> Shown {
        let mut shown = Shown::new();
        let mut todo = vec![String::new()];
        while let Some(dir) = todo.pop() {
            for name in self.list(&dir).unwrap() {
                let path = join(&dir, &name);
                let ino = self.ino(&path);
                let attr = wait(self.workspace.getattr(&self.op, ino)).unwrap().attr;
                let kind = format!("{:?}", attr.kind);
                let bytes = match kind.as_str() {
                    "Directory" => {
                        todo.push(path.clone());
                        Vec::new()
                    }
                    "Symlink" => wait(self.workspace.readlink(&self.op, ino))
                        .unwrap()
                        .into_encoded_bytes(),
                    _ => self.read(&path).unwrap(),
                };
                if kind != "Directory" {
                    assert_eq!(attr.size, bytes.len() as u64, "{path}");
                }
                shown.insert(path, (kind, attr.perm, attr.nlink, bytes));
            }
        }
        shown
    }

    fn signals(&mut self) -> usize {
        std::iter::from_fn(|| self.receiver.try_recv()).count()
    }
}

fn show_legacy(m: &Mount) -> Shown {
    let mut shown = Shown::new();
    let mut todo = vec![String::new()];
    while let Some(dir) = todo.pop() {
        for name in m.list(&dir) {
            let path = join(&dir, &name);
            let attr = m.attr(&path);
            let kind = format!("{:?}", attr.kind);
            let bytes = match kind.as_str() {
                "Directory" => {
                    todo.push(path.clone());
                    Vec::new()
                }
                "Symlink" => {
                    let target = m.fs.readlink(owner(), attr.ino).unwrap();
                    target.into_encoded_bytes()
                }
                _ => m.read(&path),
            };
            shown.insert(path, (kind, attr.perm, attr.nlink, bytes));
        }
    }
    shown
}

fn copy(from: &Path) -> TempDir {
    fn walk(from: &Path, to: &Path) {
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                fs::create_dir(&target).unwrap();
                walk(&entry.path(), &target);
            } else {
                fs::copy(entry.path(), &target).unwrap();
            }
        }
    }
    let to = tempfile::tempdir().unwrap();
    walk(from, to.path());
    to
}

/// All bytes of files that were set aside.
fn lost(state: &Path) -> Vec<Vec<u8>> {
    fn walk(dir: &Path, found: &mut Vec<Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, found);
            } else {
                found.push(fs::read(&path).unwrap());
            }
        }
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(state).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().and_then(OsStr::to_str).unwrap();
        if name.starts_with("lost-") {
            walk(&path, &mut found);
        }
    }
    found.sort();
    found
}

/// The state directory of a default jjfsd that made ignored files of every
/// kind, on the tree that is returned.
fn left_by_legacy() -> (Arc<FakeCas>, TreeId, TempDir) {
    let (cas, root) = fixture_with_rules("target/\n*.env\n");
    let m = Mount::new(cas.clone(), root.clone());
    m.mkdir("target");
    m.mkdir("target/debug");
    m.mkdir("target/debug/deep");
    m.mkdir("target/none");
    m.write("target/debug/app.o", b"object code");
    m.write("target/debug/deep/x.o", b"deep");
    m.write("target/top.o", b"top");
    m.write("target/empty", b"");
    m.write("target/tab\there\nand\\there", b"odd name");
    m.write("target/secret", b"for me");
    m.write("target/run", b"#!/bin/sh");
    for (path, mode) in [
        ("target/secret", 0o600),
        ("target/run", 0o755),
        ("target/none", 0o700),
    ] {
        let mode = SetAttrRequest {
            perm: Some(mode),
            ..Default::default()
        };
        m.fs.setattr(owner(), m.ino(path), None, mode).unwrap();
    }
    m.symlink("target/latest", "debug");
    m.symlink("target/dangling", "no/such");
    m.write("src/local.env", b"SECRET=1");
    // One file with a name in each of three directories.
    m.link("target/top.o", "target/debug/top-again.o").unwrap();
    m.link("target/top.o", "src/deep/top.env").unwrap();
    let state = copy(m.env.state_dir.path());
    (cas, root, state)
}

/// Shows the same as the default jjfsd on a copy of the state directory, and
/// leaves it so that the default one still does.
fn same_in_both(cas: &Arc<FakeCas>, root: &TreeId, state: &Path) -> Shown {
    let legacy = Mount::over(cas.clone(), root.clone(), copy(state));
    let expected = show_legacy(&legacy);
    let set_aside = lost(legacy.env.state_dir.path());
    drop(legacy);

    let dir = copy(state);
    for _ in 0..2 {
        let target = Target::start(cas, root, dir.path());
        assert_eq!(target.show(), expected);
    }
    assert_eq!(lost(dir.path()), set_aside);
    let after = Mount::over(cas.clone(), root.clone(), dir);
    assert_eq!(show_legacy(&after), expected);
    expected
}

#[test]
fn what_the_default_jjfsd_left_is_served() {
    let (cas, root, state) = left_by_legacy();
    let shown = same_in_both(&cas, &root, state.path());
    assert_eq!(shown["target/debug/app.o"].3, b"object code");
    assert_eq!(shown["target/secret"].1, 0o600);
    assert_eq!(shown["target/none"].1, 0o700);
    for name in [
        "target/top.o",
        "target/debug/top-again.o",
        "src/deep/top.env",
    ] {
        assert_eq!(
            (shown[name].2, &shown[name].3[..]),
            (3, &b"top"[..]),
            "{name}"
        );
    }
}

/// The tree has some of the names now, and lacks directories that it had.
#[test]
fn what_was_left_on_another_tree_is_served_or_set_aside_as_before() {
    let (cas, _, state) = left_by_legacy();
    let bytes = |content: &[u8]| cas.insert_file(content);
    let debug = cas.insert_tree(vec![file("app.o", bytes(b"committed"))]);
    let target = cas.insert_tree(vec![
        // A changed file, a file for a directory, one for a symlink, one of
        // several names, and a directory for a file.
        file("secret", bytes(b"no secret")),
        file("none", bytes(b"was a directory")),
        file("latest", bytes(b"was a link")),
        file("top.o", bytes(b"was one of three")),
        tree("run", cas.insert_tree(vec![file("in", bytes(b"in"))])),
        tree("debug", debug),
    ]);
    // Without `src`, which holds ignored files.
    let root = cas.insert_tree(vec![tree("target", target)]);
    let shown = same_in_both(&cas, &root, state.path());
    assert_eq!(shown["target/secret"].3, b"for me");
    assert_eq!(shown["target/debug/app.o"].3, b"object code");
    assert_eq!(shown["src/local.env"].3, b"SECRET=1");
    assert_eq!(shown["target/top.o"].3, b"was one of three");
    assert_eq!(shown["target/debug/top-again.o"].2, 2);

    let state = copy(state.path());
    drop(Target::start(&cas, &root, state.path()).show());
    let set_aside = lost(state.path());
    assert!(set_aside.contains(&b"#!/bin/sh".to_vec()), "{set_aside:?}");
}

#[test]
fn what_was_left_is_announced_and_an_edit_takes_a_generation() {
    let (cas, root, state) = left_by_legacy();
    let mut target = Target::start(&cas, &root, state.path());
    // It may be a change: only a snapshot asks the rules.
    assert_eq!(target.signals(), 1);
    target.show();
    assert_eq!(target.overlay.current_generation(), 0);
    assert_eq!(target.signals(), 0);
    drop(target);

    let edited = cas.insert_tree(vec![file("secret", cas.insert_file(b"old"))]);
    let root = cas.insert_tree(vec![tree("target", edited)]);
    let target = Target::start(&cas, &root, state.path());
    assert_eq!(target.read("target/secret").unwrap(), b"for me");
    assert_eq!(target.overlay.current_generation(), 1);

    let empty = tempfile::tempdir().unwrap();
    let mut target = Target::start(&cas, &root, empty.path());
    target.show();
    assert_eq!(target.signals(), 0);
}

/// What the index does not say any more goes to `lost-*`, in both.
#[test]
fn a_cut_index_shows_the_same_in_both() {
    let (cas, root, state) = left_by_legacy();
    let index = state.path().join("overlay/index");
    let whole = fs::read(&index).unwrap();
    let mut shown = Vec::new();
    for tenths in 1..10 {
        fs::write(&index, &whole[..whole.len() * tenths / 10]).unwrap();
        shown.push(same_in_both(&cas, &root, state.path()).len());
    }
    assert!(shown.is_sorted() && shown[0] < shown[8], "{shown:?}");
}

/// The index is rewritten from memory now and then, and it alone knows whose
/// the bytes are.
#[test]
fn an_edit_that_was_left_stays_in_the_index() {
    let (cas, root) = fixture_with_rules("*.env\n");
    let m = Mount::new(cas.clone(), root);
    m.write("a.env", b"edited");
    let state = copy(m.env.state_dir.path());
    let root = cas.insert_tree(vec![file("a.env", cas.insert_file(b"committed"))]);
    for _ in 0..2 {
        let target = Target::start(&cas, &root, state.path());
        assert_eq!(target.read("a.env").unwrap(), b"edited");
        target.overlay.set_compaction_slack(0);
        target.overlay.compact_index();
    }
}

/// Each start is cut off somewhere, by a kill or by an error.
#[test]
fn a_start_that_ends_early_loses_nothing() {
    let (cas, root, state) = left_by_legacy();
    let expected = same_in_both(&cas, &root, state.path());
    let mut dir = copy(state.path());
    let steps: [&dyn Fn(&Target); 5] = [
        &|_| {},
        &|target| target.workspace.restore_links(),
        &|target| drop(target.list("").unwrap()),
        &|target| drop(target.list("target").unwrap()),
        &|target| drop(target.list("target/debug").unwrap()),
    ];
    for step in steps {
        let target = Target::start_without_links(&cas, &root, dir.path());
        step(&target);
        // As it is on the disk now, while that one still runs.
        let next = copy(dir.path());
        drop(target);
        dir = next;
        assert!(lost(dir.path()).is_empty());
    }
    let target = Target::start(&cas, &root, dir.path());
    assert_eq!(target.show(), expected);
}

/// Without the other directory a file shows fewer names, but the same bytes.
#[test]
fn a_directory_that_cannot_be_read_keeps_what_was_left_for_later() {
    let (cas, root, state) = left_by_legacy();
    let expected = same_in_both(&cas, &root, state.path());
    let target = Target::start_without_links(&cas, &root, state.path());
    cas.inject_error(Rpc::ReadTree, VfsError::unavailable("jj-daemon is down"));
    target.workspace.restore_links();
    target.list("").unwrap_err();
    cas.clear_error(Rpc::ReadTree);
    // The failure stands for a second.
    std::thread::sleep(Duration::from_millis(1100));
    let _ = target.show();
    assert_eq!(target.show(), expected);
}

#[test]
fn bytes_that_cannot_be_read_are_an_error_and_never_an_empty_file() {
    let (cas, root, state) = left_by_legacy();
    let target = Target::start(&cas, &root, state.path());
    target.list("target").unwrap();
    let data = state.path().join("overlay/data");
    let bytes = fs::read_dir(&data)
        .unwrap()
        .map(|entry| entry.unwrap().path());
    let bytes = bytes
        .into_iter()
        .find(|path| fs::read(path).unwrap() == b"for me");
    let bytes = bytes.unwrap();
    let mode = |mode| fs::set_permissions(&bytes, fs::Permissions::from_mode(mode)).unwrap();
    mode(0);
    if fs::File::open(&bytes).is_err() {
        let error = target.read("target/secret").unwrap_err();
        assert_eq!(error.errno(), libc::EACCES);
    }
    mode(0o600);
    assert_eq!(target.read("target/secret").unwrap(), b"for me");
    let away = state.path().join("away");
    let ino = target.ino("target");
    let secret = target.ino("target/secret");
    let fh = target.workspace.open(&target.op, secret, READ).unwrap().fh;
    fs::rename(&bytes, &away).unwrap();
    let read = wait(target.workspace.read(&target.op, secret, fh, 0, 10));
    assert_eq!(read.unwrap_err().errno(), libc::EIO);
    let looked = wait(target.workspace.lookup(&target.op, ino, "secret".as_ref()));
    assert_eq!(looked.err().unwrap().errno(), libc::EIO);
    fs::rename(&away, &bytes).unwrap();
    assert_eq!(target.read("target/secret").unwrap(), b"for me");
}

/// The bytes are in no snapshot yet: the record is all that says whose they
/// are.
#[test]
fn an_edit_is_there_after_a_crash_in_both() {
    let (cas, root) = write_support_dirs::fixture();
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    target.write("a.txt", 2, b"PH");
    target.write("a.txt", 5, b"!");
    target.chmod("src/lib.rs", 0o4755);
    target.truncate("src/main.rs", 2);
    target.write("src/deep/x", 0, b"y");
    target.chmod("src/deep/x", 0o600);
    // As a kill leaves it: nothing here runs before the end.
    let killed = copy(state.path());
    let shown = same_in_both(&cas, &root, killed.path());
    assert_eq!(shown, target.show());
    let of = |path: &str| (shown[path].1, &shown[path].3[..]);
    assert_eq!(of("a.txt"), (0o644, &b"alPHa!"[..]));
    assert_eq!(of("src/lib.rs"), (0o4755, &b"lib"[..]));
    assert_eq!(of("src/main.rs"), (0o644, &b"ma"[..]));
    assert_eq!(of("src/deep/x"), (0o600, &b"y"[..]));
    assert!(lost(killed.path()).is_empty());

    // And changed further by the next one.
    let next = Target::start(&cas, &root, killed.path());
    next.write("a.txt", 0, b"AL");
    next.chmod("a.txt", 0o755);
    next.truncate("src/lib.rs", 0);
    let shown = same_in_both(&cas, &root, copy(killed.path()).path());
    let of = |path: &str| (shown[path].1, &shown[path].3[..]);
    assert_eq!(of("a.txt"), (0o755, &b"ALPHa!"[..]));
    assert_eq!(of("src/lib.rs"), (0o4755, &b""[..]));
    // The index is rewritten from memory now and then.
    next.overlay.set_compaction_slack(0);
    next.overlay.compact_index();
    let compacted = copy(killed.path());
    assert_eq!(same_in_both(&cas, &root, compacted.path()), shown);
}

/// Killed at each step of the first change of a file, which has not been
/// answered yet: the file has all its old bytes, or all that the change keeps.
#[test]
fn a_crash_in_the_middle_of_a_first_change_leaves_a_whole_file() {
    type Change = fn(&Target);
    let changes: [(Change, &[u8]); 4] = [
        (|target| target.write("a.txt", 0, b"X"), b"alpha"),
        (|target| target.chmod("a.txt", 0o755), b"alpha"),
        (|target| target.truncate("a.txt", 2), b"al"),
        (|target| target.truncate("a.txt", 0), b""),
    ];
    let (cas, root) = write_support_dirs::fixture();
    for (change, kept) in changes {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        let steps = Arc::new(Mutex::new(Vec::new()));
        target.overlay.set_test_hook(Some(Arc::new({
            let (steps, state) = (steps.clone(), state.path().to_owned());
            move |step| {
                if step.starts_with("change:") {
                    let left = copy(&state);
                    steps.lock().unwrap().push((step.to_owned(), left));
                }
            }
        })));
        change(&target);
        target.overlay.set_test_hook(None);
        let steps = std::mem::take(&mut *steps.lock().unwrap());
        let names: Vec<_> = steps.iter().map(|(step, _)| &step[..]).collect();
        assert_eq!(names, ["change:kept", "change:recorded"]);
        for (step, left) in &steps {
            let shown = same_in_both(&cas, &root, left.path());
            let expected = if step == "change:kept" {
                b"alpha"
            } else {
                kept
            };
            assert_eq!(shown["a.txt"].3, expected, "{step}");
        }
    }
}

/// Wherever a change panics, the next jjfsd finds what was answered, and the
/// file of the panic whole.
#[test]
fn a_panic_in_a_change_loses_nothing_after_a_restart() {
    type Change = fn(&Target);
    let changes: [(Change, &[u8]); 3] = [
        (|target| target.write("a.txt", 0, b"X"), b"alpha"),
        (|target| target.chmod("a.txt", 0o755), b"alpha"),
        (|target| target.truncate("a.txt", 2), b"al"),
    ];
    let (cas, root) = write_support_dirs::fixture();
    for (change, kept) in changes {
        for step in ["change:kept", "change:recorded"] {
            let state = tempfile::tempdir().unwrap();
            let target = Target::start(&cas, &root, state.path());
            let other = "src/lib.rs";
            let mut expected = target.read(other).unwrap();
            target.write(other, 0, b"!");
            expected[0] = b'!';
            target.overlay.set_test_hook(Some(Arc::new(move |point| {
                assert!(point != step, "on purpose");
            })));
            let call = std::panic::AssertUnwindSafe(|| change(&target));
            assert!(std::panic::catch_unwind(call).is_err(), "{step}");
            target.overlay.set_test_hook(None);
            assert_eq!(target.read(other).unwrap(), expected, "{step}");
            drop(target);
            let shown = same_in_both(&cas, &root, state.path());
            assert_eq!(shown[other].3, expected, "{step}");
            let kept = if step == "change:kept" {
                b"alpha"
            } else {
                kept
            };
            assert_eq!(shown["a.txt"].3, kept, "{step}");
        }
    }
}

impl Target {
    fn unlink(&self, path: &str) -> VfsResult<()> {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        wait(
            self.workspace
                .unlink(&self.op, self.ino(dir), name.as_ref()),
        )
    }

    fn generation(&self) -> u64 {
        self.overlay.current_generation()
    }
}

fn errno<T>(result: VfsResult<T>) -> i32 {
    result.err().expect("an error").errno()
}

/// No record says that a tracked name went: it is back as in the tree, never
/// with an edit that went with it. Everything else stays gone.
#[test]
fn a_deleted_file_stays_gone_after_a_crash_unless_the_tree_has_it() {
    let (cas, root, state) = left_by_legacy();
    let target = Target::start(&cas, &root, state.path());
    target.write("a.txt", 0, b"EDIT");
    // The last one has three names.
    let gone = ["target/secret", "target/latest", "target/top.o"];
    for path in gone.iter().chain(&["a.txt", "link", "src/lib.rs"]) {
        target.unlink(path).unwrap();
        assert_eq!(errno(target.unlink(path)), libc::ENOENT, "{path}");
    }
    assert_eq!(errno(target.unlink("src")), libc::EISDIR);
    let now = target.show();
    assert!(!now.contains_key("a.txt") && !now.contains_key("target/top.o"));
    assert_eq!(now["target/debug/top-again.o"].2, 2);

    let killed = copy(state.path());
    let mut shown = same_in_both(&cas, &root, killed.path());
    assert_eq!(shown.remove("a.txt").unwrap().3, b"alpha");
    assert_eq!(shown.remove("src/lib.rs").unwrap().3, b"lib");
    assert!(shown.remove("link").is_some());
    assert_eq!(shown, now);
}

/// Its path may be another file's by then.
#[test]
fn a_file_without_a_name_changes_no_record() {
    let (cas, root) = write_support_dirs::fixture();
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let (ws, op) = (&target.workspace, &target.op);
    let flags = OpenFlags::new(libc::O_RDWR);
    let ino = target.ino("a.txt");
    let fh = ws.open(op, ino, flags).unwrap().fh;
    target.unlink("a.txt").unwrap();
    wait(ws.write(op, ino, fh, 0, b"AL", flags)).unwrap();
    let mode = AttrChanges {
        perm: Some(0o700),
        ..Default::default()
    };
    wait(ws.setattr(op, ino, Some(fh), mode)).unwrap();
    assert_eq!(wait(ws.read(op, ino, fh, 0, 10)).unwrap(), b"ALpha");
    let shown = same_in_both(&cas, &root, copy(state.path()).path());
    let (_, mode, _, bytes) = &shown["a.txt"];
    assert_eq!((*mode, &bytes[..]), (0o644, &b"alpha"[..]));
}

/// At each step, as a kill leaves it and as a panic does. What is listed can be
/// looked up, and the other way round.
#[test]
fn an_unlink_that_ends_early_happens_or_not() {
    // With the step from which on it is gone for the next jjfsd.
    const STEPS: [&str; 3] = ["remove:begin", "remove:listed", "remove:recorded"];
    for path in ["target/secret", "a.txt"] {
        for (at, step) in STEPS.iter().enumerate() {
            let (cas, root, state) = left_by_legacy();
            let target = Target::start(&cas, &root, state.path());
            target.write("a.txt", 0, b"EDIT");
            target.write("src/lib.rs", 0, b"L");
            let mut others = target.show();
            let was = others.remove(path).unwrap();
            let killed = Arc::new(Mutex::new(None));
            target.overlay.set_test_hook(Some(Arc::new({
                let (killed, state) = (killed.clone(), state.path().to_owned());
                move |point| {
                    if point == *step {
                        *killed.lock().unwrap() = Some(copy(&state));
                        panic!("on purpose");
                    }
                }
            })));
            assert_eq!(errno(target.unlink(path)), libc::EIO, "{path} {step}");
            target.overlay.set_test_hook(None);

            // `show` looks up each name that is listed.
            let mut shown = target.show();
            assert_eq!(shown.remove(path).is_some(), at == 0, "{path} {step}");
            assert_eq!(shown, others, "{path} {step}");
            assert_eq!(errno(target.unlink("src/lib.rs")), libc::EROFS);
            drop(target);

            let killed = killed.lock().unwrap().take().unwrap();
            for left in [killed.path(), state.path()] {
                let mut shown = same_in_both(&cas, &root, left);
                let kept = shown.remove(path);
                if at < 2 {
                    assert_eq!(kept.as_ref(), Some(&was), "{path} {step}");
                } else {
                    let tree = (path == "a.txt").then_some(&b"alpha"[..]);
                    assert_eq!(kept.as_ref().map(|kept| &kept.3[..]), tree);
                }
                assert_eq!(shown, others, "{path} {step}");
            }
        }
    }
}

#[test]
fn what_jj_has_to_know_is_announced() {
    let (cas, root, state) = left_by_legacy();
    let target = Target::start(&cas, &root, state.path());
    let ino = target.ino("target/secret").into();
    target.unlink("target/secret").unwrap();
    assert_eq!(target.generation(), 0);
    // For a snapshot to clean up after.
    assert_eq!(target.overlay.take_orphans(), [ino]);
    target.unlink("src/lib.rs").unwrap();
    assert_eq!(target.generation(), 1);
}

/// `rm -r` removes what it has read and goes on from there.
#[test]
fn a_listing_goes_on_while_names_go() {
    let (cas, root, state) = left_by_legacy();
    let target = Target::start(&cas, &root, state.path());
    let mut names = target.list("target").unwrap();
    names.retain(|name| !["debug", "none"].contains(&&name[..]));
    assert!(names.len() > 6);
    let (ws, op, dir) = (&target.workspace, &target.op, target.ino("target"));
    let fh = wait(ws.opendir(op, dir, READ)).unwrap().directory_handle;
    let mut offset = 0;
    while let Some(entry) = wait(ws.readdir(op, dir, fh, offset, 1)).unwrap().pop() {
        offset = entry.offset;
        let name = entry.name.to_str().unwrap();
        if names.iter().any(|other| other == name) {
            target.unlink(&join("target", name)).unwrap();
        }
    }
    let mut left = target.list("target").unwrap();
    left.sort();
    assert_eq!(left, ["debug", "none"]);
}

/// `make` compares times: a file that comes back must look new.
#[test]
fn a_deleted_file_that_comes_back_does_not_show_its_old_time() {
    let (cas, root) = write_support_dirs::fixture();
    let times = |target: &Target| {
        ["src", "src/lib.rs"].map(|path| {
            let attr = wait(target.workspace.getattr(&target.op, target.ino(path)));
            attr.unwrap().attr.mtime
        })
    };
    // Also if it goes while the time is being stored.
    for meanwhile in [false, true] {
        let state = tempfile::tempdir().unwrap();
        let target = Arc::new(Target::start(&cas, &root, state.path()));
        if meanwhile {
            let same = target.clone();
            let first = Mutex::new(true);
            target.overlay.set_test_hook(Some(Arc::new(move |point| {
                if point == "time:shown" && std::mem::take(&mut *first.lock().unwrap()) {
                    same.unlink("src/lib.rs").unwrap();
                }
            })));
        }
        // The lookup shows it, too.
        let src = target.ino("src");
        let found = wait(target.workspace.lookup(&target.op, src, "lib.rs".as_ref())).unwrap();
        let LookupResult::Found(found) = found else {
            panic!("it is not there");
        };
        let shown = found.attr.mtime;
        target.overlay.set_test_hook(None);
        if !meanwhile {
            target.unlink("src/lib.rs").unwrap();
        }
        assert_eq!(target.list("src").unwrap().len(), 2);
        let src = wait(target.workspace.getattr(&target.op, target.ino("src")));
        let src = src.unwrap().attr.mtime;
        std::thread::sleep(Duration::from_millis(5));
        let left = copy(state.path());
        let next = times(&Target::start(&cas, &root, left.path()));
        assert!(next[0] > src && next[1] > shown, "{meanwhile}");
    }
}
