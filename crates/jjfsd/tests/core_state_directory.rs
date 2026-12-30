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

#[path = "core_state_directory/exchange.rs"]
mod exchange;
#[path = "core_state_directory/left.rs"]
mod left;
#[path = "core_state_directory/lent.rs"]
mod lent;
#[path = "core_state_directory/link.rs"]
mod link;
#[path = "core_state_directory/owner.rs"]
mod owner;
mod recorded;
#[path = "core_state_directory/rename.rs"]
mod rename;
#[path = "core_state_directory/rules.rs"]
mod rules;
#[path = "core_state_directory/set_aside.rs"]
mod set_aside;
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
use std::time::Instant;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::types::TimeOrNow;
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
use jjfsd::settings::Settings;
use rename::Side;
use rename::as_recorded;
use rename::both_as_recorded;
use rename::shown_and_lost;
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

    /// What a mount does once jj-daemon has sent its settings.
    fn looks_for_changes(&self) -> Option<u64> {
        let limit = Duration::from_secs(10);
        self.overlay.apply_settings(&Settings::default());
        self.workspace.announce_what_was_left(limit)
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
            } else if let Err(error) = fs::copy(entry.path(), &target) {
                // The bytes of a removed file may go at any time.
                assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{entry:?}");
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

/// The files that were set aside, with their paths, in which `lost-N` stands
/// for the `lost-*` directory, as that has a time in its name.
fn lost_named(state: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(dir: &Path, name: &str, found: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = format!("{name}/{}", entry.file_name().to_str().unwrap());
            if entry.path().is_dir() {
                walk(&entry.path(), &name, found);
            } else {
                found.push((name, fs::read(entry.path()).unwrap()));
            }
        }
    }
    let mut dirs: Vec<_> = fs::read_dir(state)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("lost-"))
        .collect();
    dirs.sort();
    let mut found = Vec::new();
    for (number, dir) in dirs.iter().enumerate() {
        walk(&state.join(dir), &format!("lost-{number}"), &mut found);
    }
    found.sort();
    found
}

/// The store, the tree that was shown, and the state directory.
type Left = (Arc<FakeCas>, TreeId, TempDir);
type Leave = fn() -> Left;

/// What a jjfsd leaves that made ignored files of every kind, with the tree
/// that it showed: first the default one, now and in a recording, then ours.
fn left() -> impl Iterator<Item = Left> {
    let by: [(&str, Leave); 3] = [
        ("the default jjfsd", left_by_legacy),
        ("the default jjfsd, recorded", left::as_recorded),
        ("ours", left_by_ours),
    ];
    by.into_iter().map(|(who, leave)| {
        eprintln!("left by {who}");
        leave()
    })
}

const LEFT_RULES: &str = "target/\n*.env\n";

fn left_by_legacy() -> Left {
    let (cas, root) = fixture_with_rules(LEFT_RULES);
    let legacy = Mount::new(cas.clone(), root.clone());
    make_ignored_files(&legacy);
    let state = copy(legacy.env.state_dir.path());
    (cas, root, state)
}

fn left_by_ours() -> Left {
    let (cas, root) = fixture_with_rules(LEFT_RULES);
    let state = tempfile::tempdir().unwrap();
    let ours = Target::start(&cas, &root, state.path());
    make_ignored_files(&ours);
    let state = copy(state.path());
    (cas, root, state)
}

fn make_ignored_files(side: &dyn Side) {
    for dir in ["target", "target/debug", "target/debug/deep", "target/none"] {
        side.make_dir(dir);
    }
    side.make("target/debug/app.o", b"object code");
    side.make("target/debug/deep/x.o", b"deep");
    side.make("target/top.o", b"top");
    side.make("target/empty", b"");
    side.make("target/tab\there\nand\\there", b"odd name");
    side.make("target/secret", b"for me");
    side.make("target/run", b"#!/bin/sh");
    side.set_mode("target/secret", 0o600);
    side.set_mode("target/run", 0o755);
    side.set_mode("target/none", 0o700);
    side.make_link("target/latest", "debug");
    side.make_link("target/dangling", "no/such");
    side.make("src/local.env", b"SECRET=1");
    // One file with a name in each of three directories.
    assert_eq!(side.ln("target/top.o", "target/debug/top-again.o"), 0);
    assert_eq!(side.ln("target/top.o", "src/deep/top.env"), 0);
}

/// Shows the same as the default jjfsd on a copy of the state directory, and
/// leaves it so that the default one still does. What is set aside has to be
/// in the [`set_aside::recording`] of the test, if there is one.
fn same_in_both(cas: &Arc<FakeCas>, root: &TreeId, state: &Path) -> Shown {
    same_in_both_but(cas, root, state, |_| ())
}

/// As [`same_in_both`], but the default jjfsd shows what `differ` makes of what
/// ours shows.
fn same_in_both_but(
    cas: &Arc<FakeCas>,
    root: &TreeId,
    state: &Path,
    differ: impl Fn(&mut Shown),
) -> Shown {
    // One copy for both: a workspace that still runs on `state` deletes the
    // bytes of removed files at any time.
    let dir = copy(state);
    let untouched = copy(dir.path());
    let (shown, set_aside) = shown_by_ours(cas, root, dir.path());
    let named = lost_named(dir.path());

    let legacy = Mount::over(cas.clone(), root.clone(), untouched);
    let mut expected = shown.clone();
    differ(&mut expected);
    assert_eq!(expected, show_legacy(&legacy));
    assert_eq!(set_aside, lost(legacy.env.state_dir.path()));
    set_aside::note(&named, &lost_named(legacy.env.state_dir.path()));
    let after = Mount::over(cas.clone(), root.clone(), dir);
    assert_eq!(show_legacy(&after), expected);
    shown
}

/// What ours shows and has set aside, at one start as at the next. It needs no
/// default jjfsd.
fn shown_by_ours(cas: &Arc<FakeCas>, root: &TreeId, state: &Path) -> (Shown, Vec<Vec<u8>>) {
    let [first, second] = [(); 2].map(|()| {
        let shown = Target::start(cas, root, state).show();
        (shown, lost(state))
    });
    assert_eq!(second, first);
    first
}

#[test]
fn what_the_default_jjfsd_left_is_served() {
    for (cas, root, state) in left() {
        let shown = same_in_both(&cas, &root, state.path());
        as_recorded("left", &shown_and_lost(&shown, &[]));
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
}

/// The tree has some of the names now, and lacks directories that it had.
#[test]
fn what_was_left_on_another_tree_is_served_or_set_aside_as_before() {
    let _recording =
        set_aside::recording("what_was_left_on_another_tree_is_served_or_set_aside_as_before");
    for (cas, _, state) in left() {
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

        let ours = copy(state.path());
        drop(Target::start(&cas, &root, ours.path()).show());
        let set_aside = lost(ours.path());
        assert!(set_aside.contains(&b"#!/bin/sh".to_vec()), "{set_aside:?}");
        let legacy = Mount::over(cas.clone(), root.clone(), copy(state.path()));
        show_legacy(&legacy);
        // Of a symlink the origins are kept, which name the run.
        let [default, ours] = [lost(legacy.env.state_dir.path()), set_aside].map(|found| {
            let bytes: Vec<_> = found
                .into_iter()
                .filter(|bytes| !bytes.contains(&b'\t'))
                .collect();
            shown_and_lost(&shown, &bytes)
        });
        both_as_recorded("left-on-another-tree", &[default, ours]);
    }
}

#[test]
fn what_was_left_is_announced_and_an_edit_takes_a_generation() {
    for (cas, root, state) in left() {
        let mut target = Target::start(&cas, &root, state.path());
        // Only the look announces something, and the rules ignore all of this.
        assert_eq!(target.signals(), 0);
        assert!(target.looks_for_changes().is_some());
        assert_eq!(target.signals(), 0);
        target.show();
        assert_eq!(target.overlay.current_generation(), 0);
        assert_eq!(target.signals(), 0);
        drop(target);

        let edited = cas.insert_tree(vec![file("secret", cas.insert_file(b"old"))]);
        let root = cas.insert_tree(vec![tree("target", edited)]);
        let mut target = Target::start(&cas, &root, state.path());
        assert_eq!(target.read("target/secret").unwrap(), b"for me");
        assert_eq!(target.overlay.current_generation(), 1);
        // The tree has this file, with other bytes.
        assert!(target.looks_for_changes().is_none());
        assert_eq!(target.signals(), 1);

        let empty = tempfile::tempdir().unwrap();
        let mut target = Target::start(&cas, &root, empty.path());
        target.show();
        assert_eq!(target.signals(), 0);
    }
}

/// What the index does not say any more goes to `lost-*`, in both.
#[test]
fn a_cut_index_shows_the_same_in_both() {
    let _recording = set_aside::recording("a_cut_index_shows_the_same_in_both");
    for (cas, root, state) in left() {
        let index = state.path().join("overlay/index");
        let whole = fs::read(&index).unwrap();
        let (mut shown, mut text) = (Vec::new(), String::new());
        // Whole lines for the recording, as their length depends on the run.
        let lines: Vec<_> = whole.split_inclusive(|byte| *byte == b'\n').collect();
        for tenths in 1..10 {
            fs::write(&index, &whole[..whole.len() * tenths / 10]).unwrap();
            shown.push(same_in_both(&cas, &root, state.path()).len());
            let kept = lines.len() * tenths / 10;
            fs::write(&index, lines[..kept].concat()).unwrap();
            let found = same_in_both(&cas, &root, state.path());
            text += &format!("# {kept} of {} lines\n", lines.len());
            text += &shown_and_lost(&found, &[]);
        }
        as_recorded("left-with-a-cut-index", &text);
        assert!(shown.is_sorted() && shown[0] < shown[8], "{shown:?}");
    }
}

/// The index is rewritten from memory now and then, and it alone knows whose
/// the bytes are.
#[test]
fn an_edit_that_was_left_stays_in_the_index() {
    for leave in [left::edited_by_legacy, left::edited_as_recorded] {
        let (cas, _, state) = leave();
        let root = cas.insert_tree(vec![file("a.env", cas.insert_file(b"committed"))]);
        for _ in 0..2 {
            let target = Target::start(&cas, &root, state.path());
            assert_eq!(target.read("a.env").unwrap(), b"edited");
            target.overlay.set_compaction_slack(0);
            target.overlay.compact_index();
        }
    }
}

/// The ignored file that [`left_by_legacy`] gives several names.
const NAMES: [&str; 3] = [
    "target/top.o",
    "target/debug/top-again.o",
    "src/deep/top.env",
];

/// A new size and a new mode in one request, and the index has no room for the
/// mode. The bytes are the only ones there are, so they must not go first.
#[test]
fn a_cut_whose_mode_cannot_be_recorded_changes_no_name_of_the_file() {
    for leave in [left_by_legacy, left::as_recorded] {
        for size in [0, 2, 20] {
            // Which of the lines, one for each name, has no room.
            for room in 0..NAMES.len() {
                let (cas, root, state) = leave();
                let target = Target::start(&cas, &root, state.path());
                let before = target.show();
                let changes = AttrChanges {
                    size: Some(size),
                    perm: Some(0o600),
                    ..Default::default()
                };
                let ino = target.ino(NAMES[1]);
                let set = || wait(target.workspace.setattr(&target.op, ino, None, changes));
                target.overlay.fail_index_appends_after(room, 1);
                let refused = set().map(drop).unwrap_err();
                assert_eq!(refused.errno(), libc::ENOSPC, "{size} {room}");
                assert_eq!(target.show(), before, "{size} {room}");
                assert_eq!(same_in_both(&cas, &root, state.path()), before);

                set().unwrap();
                let after = target.show();
                for name in NAMES {
                    let shown = &after[name];
                    assert_eq!((shown.3.len() as u64, shown.1), (size, 0o600), "{name}");
                }
                assert_eq!(same_in_both(&cas, &root, state.path()), after);
            }
        }
    }
}

/// The other way round: the mode is recorded, and the size is too large for any
/// file.
#[test]
fn a_mode_whose_size_is_refused_changes_no_name_of_the_file() {
    for leave in [left_by_legacy, left::as_recorded] {
        let (cas, root, state) = leave();
        let target = Target::start(&cas, &root, state.path());
        let before = target.show();
        let changes = AttrChanges {
            size: Some(u64::MAX),
            perm: Some(0o700),
            ..Default::default()
        };
        let ino = target.ino(NAMES[0]);
        let set = target.workspace.setattr(&target.op, ino, None, changes);
        wait(set).map(drop).unwrap_err();
        assert_eq!(target.show(), before);
        assert_eq!(same_in_both(&cas, &root, state.path()), before);
    }
}

/// Each start is cut off somewhere, by a kill or by an error.
#[test]
fn a_start_that_ends_early_loses_nothing() {
    for (cas, root, state) in left() {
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
}

/// Without the other directory a file shows fewer names, but the same bytes.
#[test]
fn a_directory_that_cannot_be_read_keeps_what_was_left_for_later() {
    for (cas, root, state) in left() {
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
}

#[test]
fn bytes_that_cannot_be_read_are_an_error_and_never_an_empty_file() {
    for (cas, root, state) in left() {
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

/// Ours serves such a file, but ignores it: see `on_core`,
/// `edits::a_new_file_is_ignored_again_when_the_rules_are_back_after_a_restart`.
#[test]
fn the_default_jjfsd_sets_a_new_file_aside_when_the_rules_are_back() {
    for is_renamed in [false, true] {
        let (cas, root) = write_support_dirs::fixture_with_rules("*.o\n");
        let m = Mount::new(cas, root.clone());
        if is_renamed {
            m.rename(".gitignore", "rules");
        } else {
            m.unlink(".gitignore");
        }
        m.write("y.o", b"new");
        let m = m.crash(root);
        assert_eq!(m.read(".gitignore"), b"*.o\n");
        assert!(m.try_ino("y.o").is_err(), "renamed: {is_renamed}");
        let set_aside = lost(m.env.state_dir.path());
        assert!(set_aside.contains(&b"new".to_vec()), "{set_aside:?}");
    }
}

/// Killed at each step of the first change of a file, which has not been
/// answered yet: the file has all its old bytes, or all that the change keeps.
#[test]
fn a_crash_in_the_middle_of_a_first_change_leaves_a_whole_file() {
    let _recording =
        set_aside::recording("a_crash_in_the_middle_of_a_first_change_leaves_a_whole_file");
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
    let _recording = set_aside::recording("a_panic_in_a_change_loses_nothing_after_a_restart");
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

const NEW: i32 = libc::O_RDWR | libc::O_CREAT;

impl Target {
    fn split<'a>(&self, path: &'a str) -> (InodeId, &'a OsStr) {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        (self.ino(dir), name.as_ref())
    }

    fn create_with(&self, path: &str, mode: u32, flags: i32) -> VfsResult<InodeId> {
        let (dir, name) = self.split(path);
        let flags = OpenFlags::new(flags);
        let created = self.workspace.create(&self.op, dir, name, mode, flags);
        let (entry, fh) = wait(created)?;
        self.workspace.release(&self.op, entry.attr.ino, fh)?;
        Ok(entry.attr.ino)
    }

    fn create(&self, path: &str, data: &[u8]) {
        self.create_with(path, 0o644, NEW).unwrap();
        if !data.is_empty() {
            self.write(path, 0, data);
        }
    }

    fn unlink(&self, path: &str) -> VfsResult<()> {
        let (dir, name) = self.split(path);
        wait(self.workspace.unlink(&self.op, dir, name))
    }

    fn mkdir(&self, path: &str, mode: u32) -> VfsResult<InodeId> {
        let (dir, name) = self.split(path);
        let made = wait(self.workspace.mkdir(&self.op, dir, name, mode))?;
        Ok(made.attr.ino)
    }

    fn rmdir(&self, path: &str) -> VfsResult<()> {
        let (dir, name) = self.split(path);
        wait(self.workspace.rmdir(&self.op, dir, name))
    }

    fn symlink(&self, path: &str, target: impl AsRef<OsStr>) -> VfsResult<InodeId> {
        let (dir, name) = self.split(path);
        let made = self.workspace.symlink(&self.op, dir, name, target.as_ref());
        Ok(wait(made)?.attr.ino)
    }

    fn is_ignored(&self, path: &str) -> bool {
        let ino = self.ino(path).into();
        self.overlay.classifier().is_ignored_node(ino)
    }

    fn generation(&self) -> u64 {
        self.overlay.current_generation()
    }
}

/// How many bytes files a state directory has.
fn bytes_files(state: &Path) -> usize {
    fs::read_dir(state.join("overlay/data")).unwrap().count()
}

fn errno<T>(result: VfsResult<T>) -> i32 {
    result.err().expect("an error").errno()
}

#[test]
fn a_new_file_is_there_after_a_crash_in_both() {
    for (cas, root, state) in left() {
        let target = Target::start(&cas, &root, state.path());
        target.create("target/debug/new.o", b"ignored");
        target.create("src/deep/too.env", b"");
        target.create("new.txt", b"visible");
        target.create("src/empty", b"");
        target.create_with("src/run", 0o4755, NEW).unwrap();
        target.create_with("target/run2", 0o1700, NEW).unwrap();
        for (path, ignored) in [
            ("target/debug/new.o", true),
            ("src/deep/too.env", true),
            ("target/run2", true),
            ("new.txt", false),
            ("src/empty", false),
        ] {
            assert_eq!(target.is_ignored(path), ignored, "{path}");
        }
        let killed = copy(state.path());
        let shown = same_in_both(&cas, &root, killed.path());
        assert_eq!(shown, target.show());
        let of = |path: &str| (shown[path].1, &shown[path].3[..]);
        assert_eq!(of("target/debug/new.o"), (0o644, &b"ignored"[..]));
        assert_eq!(of("new.txt"), (0o644, &b"visible"[..]));
        assert_eq!(of("src/empty"), (0o644, &b""[..]));
        assert_eq!(of("src/run").0, 0o4755);
        assert_eq!(of("target/run2").0, 0o1700);
        assert!(lost(killed.path()).is_empty());
    }
}

/// No record says that a tracked name went: it is back as in the tree, never
/// with an edit that went with it. Everything else stays gone.
#[test]
fn a_deleted_file_stays_gone_after_a_crash_unless_the_tree_has_it() {
    let _recording =
        set_aside::recording("a_deleted_file_stays_gone_after_a_crash_unless_the_tree_has_it");
    for (cas, root, state) in left() {
        let target = Target::start(&cas, &root, state.path());
        target.create("new.txt", b"new");
        target.create("target/new.o", b"new");
        target.write("a.txt", 0, b"EDIT");
        let gone = [
            "new.txt",
            "target/new.o",
            "target/secret",
            "target/latest",
            // One of three names.
            "target/top.o",
        ];
        for path in gone.iter().chain(&["a.txt", "link", "src/lib.rs"]) {
            target.unlink(path).unwrap();
            assert_eq!(errno(target.unlink(path)), libc::ENOENT, "{path}");
        }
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
}

/// Its path may be another file's by now, whose record it must not replace.
#[test]
fn a_file_without_a_name_changes_no_record() {
    let _recording = set_aside::recording("a_file_without_a_name_changes_no_record");
    let (cas, root) = fixture_with_rules("*.o\n");
    for path in ["a.txt", "new.txt", "new.o"] {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        let (ws, op) = (&target.workspace, &target.op);
        if path != "a.txt" {
            target.create(path, b"alpha");
        }
        let flags = OpenFlags::new(libc::O_RDWR);
        let old = target.ino(path);
        let fh = ws.open(op, old, flags).unwrap().fh;
        target.unlink(path).unwrap();
        target.create(path, b"other");
        assert_ne!(target.ino(path), old);

        wait(ws.write(op, old, fh, 0, b"AL", flags)).unwrap();
        let mode = AttrChanges {
            perm: Some(0o700),
            ..Default::default()
        };
        wait(ws.setattr(op, old, Some(fh), mode)).unwrap();
        assert_eq!(wait(ws.read(op, old, fh, 0, 10)).unwrap(), b"ALpha");
        assert_eq!(target.read(path).unwrap(), b"other");
        ws.release(op, old, fh).unwrap();
        let shown = same_in_both(&cas, &root, copy(state.path()).path());
        let (_, mode, _, bytes) = &shown[path];
        assert_eq!((*mode, &bytes[..]), (0o644, &b"other"[..]), "{path}");
    }
}

#[test]
fn a_name_is_refused_as_by_the_default_jjfsd() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let excl = NEW | libc::O_EXCL;
    for path in ["a.txt", "src", "link"] {
        assert_eq!(errno(target.create_with(path, 0o644, excl)), libc::EEXIST);
    }
    // Without `O_EXCL` it opens what is there.
    let there = target.create_with("a.txt", 0o600, NEW | libc::O_TRUNC);
    assert_eq!(there.unwrap(), target.ino("a.txt"));
    assert_eq!(target.read("a.txt").unwrap(), b"");
    for flags in [NEW, excl] {
        assert_eq!(errno(target.create_with(".jj", 0o644, flags)), libc::EPERM);
    }
    target.create(&"n".repeat(255), b"");
    let longer = target.create_with(&"n".repeat(256), 0o644, NEW);
    assert_eq!(errno(longer), libc::ENAMETOOLONG);
    target.create("src/.jj", b"only the root has one");
    assert_eq!(errno(target.unlink("src")), libc::EISDIR);
    // Those of `libc` are `u16` on macOS.
    const FIFO: u32 = 0o010_000;
    const REGULAR: u32 = 0o100_000;
    let mknod = |mode| {
        let made = target
            .workspace
            .mknod(&target.op, InodeId::ROOT, "n".as_ref(), mode);
        wait(made)
    };
    assert_eq!(errno(mknod(FIFO | 0o644)), libc::ENOTSUP);
    let made = mknod(REGULAR | 0o600).unwrap();
    assert_eq!((made.attr.ino, made.attr.perm), (target.ino("n"), 0o600));
}

/// Whether anything can have such a name or not, and also with the default.
#[test]
fn a_name_that_is_too_long_is_not_just_absent() {
    let (cas, root) = fixture_with_rules("target/\n");
    let legacy = Mount::new(cas.clone(), root.clone());
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    legacy.mkdir("target");
    target.mkdir("target", 0o755).unwrap();
    let longest = "n".repeat(255);
    let longer = "n".repeat(256);
    for dir in ["", "src", "target"] {
        let theirs = legacy.ino(dir);
        let refused = legacy.fs.lookup(owner(), theirs, longer.as_ref());
        assert_eq!(errno(refused), libc::ENAMETOOLONG, "the default, {dir:?}");

        let ino = target.ino(dir);
        let look = |name: &str| wait(target.workspace.lookup(&target.op, ino, name.as_ref()));
        assert_eq!(errno(look(&longer)), libc::ENAMETOOLONG, "{dir:?}");
        let absent = look(&longest).unwrap();
        assert!(matches!(absent, LookupResult::NotFound { .. }), "{dir:?}");
        target.create(&join(dir, &longest), b"fits");
        assert!(matches!(look(&longest), Ok(LookupResult::Found(_))));
        assert_eq!(errno(look(&longer)), libc::ENAMETOOLONG, "{dir:?}");
    }
}

#[test]
fn rules_apply_from_the_moment_they_change() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    // The rules of the tree are read for the first new name.
    target.create("src/deep/x.o", b"");
    assert!(target.is_ignored("src/deep/x.o"));
    target.create("src/.gitignore", b"*.tmp\n!keep.o\n");
    target.create("src/deep/a.tmp", b"");
    target.create("src/deep/keep.o", b"");
    target.create("b.tmp", b"");
    assert!(target.is_ignored("src/deep/a.tmp"));
    assert!(!target.is_ignored("src/deep/keep.o"));
    assert!(!target.is_ignored("b.tmp"));
    target.unlink("src/.gitignore").unwrap();
    target.create("src/deep/b.tmp", b"");
    assert!(!target.is_ignored("src/deep/b.tmp"));
    target.write(".gitignore", 0, b"*.q");
    target.create("src/c.o", b"");
    target.create("src/c.q", b"");
    assert!(!target.is_ignored("src/c.o"));
    assert!(target.is_ignored("src/c.q"));
    // What the tree has is a change whatever the rules say.
    target.write(".gitignore", 0, b"*  ");
    target.unlink("src/main.rs").unwrap();
    target.create("src/main.rs", b"");
    assert!(!target.is_ignored("src/main.rs"));

    // The next one applies the rules it finds.
    let left = copy(state.path());
    let next = Target::start(&cas, &root, left.path());
    next.create("src/later", b"");
    assert!(next.is_ignored("src/later"));
}

#[test]
fn a_name_that_cannot_be_recorded_does_not_change() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    target.create("there.o", b"");
    let before = (target.show(), bytes_files(state.path()));
    let generation = target.generation();
    for path in ["new.txt", "src/new.o"] {
        target.overlay.short_index_appends(1);
        assert_eq!(errno(target.create_with(path, 0o644, NEW)), libc::ENOSPC);
        target.overlay.short_index_appends(0);
        assert_eq!((target.show(), bytes_files(state.path())), before);
        assert_eq!(target.generation(), generation);
        let left = copy(state.path());
        assert_eq!(same_in_both(&cas, &root, left.path()), before.0, "{path}");
    }
    target.create("new.txt", b"now");
    assert_eq!(target.read("new.txt").unwrap(), b"now");
}

/// At each step of a change, as a kill leaves it and as a panic does. What is
/// listed can be looked up, and the other way round, and is as before the
/// change or as after it.
#[test]
fn a_change_of_a_name_that_ends_early_happens_or_not() {
    let _recording = set_aside::recording("a_change_of_a_name_that_ends_early_happens_or_not");
    // With the step from which on the name has changed here, and after a
    // restart.
    const CREATE: [&str; 4] = [
        "create:kept",
        "create:recorded",
        "create:published",
        "create:listed",
    ];
    const MKDIR: [&str; 3] = ["mkdir:recorded", "create:published", "create:listed"];
    const SYMLINK: [&str; 3] = ["symlink:recorded", "create:published", "create:listed"];
    const REMOVE: [&str; 3] = ["remove:begin", "remove:listed", "remove:recorded"];
    let (cas, root) = fixture_with_rules("*.o\n");
    let create = |target: &Target, path: &str| target.create_with(path, 0o644, NEW).map(drop);
    for path in [
        "src/new.txt",
        "src/new.o",
        "src/old.txt",
        "src/old.o",
        "src/new-dir",
        "src/new-dir.o",
        "src/old-dir.o",
        "src/new-link",
        "src/new-link.o",
        "src/old-link",
        "src/old-link.o",
    ] {
        let is_new = path.contains("new");
        let is_dir = path.contains("dir");
        let is_link = path.contains("link");
        let (steps, here_from, kept_from) = match (is_new, is_dir) {
            (true, false) if is_link => (&SYMLINK[..], 2, 0),
            (true, false) => (&CREATE[..], 3, 1),
            // Without a record it lives as long as this jjfsd.
            (true, true) if path == "src/new-dir" => (&MKDIR[..], 2, usize::MAX),
            (true, true) => (&MKDIR[..], 2, 0),
            (false, _) => (&REMOVE[..], 1, 2),
        };
        for (at, step) in steps.iter().enumerate() {
            let state = tempfile::tempdir().unwrap();
            let target = Target::start(&cas, &root, state.path());
            target.create("src/old.txt", b"old");
            target.create("src/old.o", b"old");
            target.mkdir("src/old-dir.o", 0o755).unwrap();
            target.symlink("src/old-link", "old").unwrap();
            target.symlink("src/old-link.o", "old").unwrap();
            target.write("src/lib.rs", 0, b"L");
            let before = target.show();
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
            let failed = match (is_new, is_dir) {
                (true, false) if is_link => target.symlink(path, "new").map(drop),
                (true, false) => create(&target, path),
                (true, true) => target.mkdir(path, 0o755).map(drop),
                (false, false) => target.unlink(path),
                (false, true) => target.rmdir(path),
            };
            assert_eq!(errno(failed), libc::EIO, "{path} {step}");
            target.overlay.set_test_hook(None);

            // `show` looks up each name that is listed.
            let mut shown = target.show();
            let listed = shown.remove(path).is_some();
            assert_eq!(listed, is_new == (at >= here_from), "{path} {step}");
            let (dir, name) = target.split(path);
            let found = wait(target.workspace.lookup(&target.op, dir, name)).unwrap();
            assert_eq!(matches!(found, LookupResult::Found(_)), listed);
            let mut others = before.clone();
            others.remove(path);
            assert_eq!(shown, others, "{path} {step}");
            assert_eq!(
                target.list("src").unwrap().len(),
                8 + usize::from(is_new && listed) - usize::from(!is_new && !listed)
            );
            // No further change, there or elsewhere.
            assert_eq!(errno(create(&target, "src/more")), libc::EROFS);
            assert_eq!(errno(create(&target, "more")), libc::EROFS);
            assert_eq!(errno(target.mkdir("more", 0o755)), libc::EROFS);
            assert_eq!(errno(target.symlink("more", "x")), libc::EROFS);
            assert_eq!(errno(target.rmdir("src/old-dir.o")), libc::EROFS);
            assert_eq!(errno(target.unlink("src/lib.rs")), libc::EROFS);
            drop(target);

            let killed = killed.lock().unwrap().take().unwrap();
            for left in [killed.path(), state.path()] {
                let mut shown = same_in_both(&cas, &root, left);
                let kept = shown.remove(path).is_some();
                assert_eq!(kept, is_new == (at >= kept_from), "{path} {step}");
                assert_eq!(shown, others, "{path} {step}");
            }
        }
    }
}

/// `make` compares times: a file that comes back must look new.
#[test]
fn a_deleted_file_that_comes_back_does_not_show_its_old_time() {
    let (cas, root) = fixture_with_rules("*.o\n");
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
        let (dir, name) = target.split("src/lib.rs");
        let found = wait(target.workspace.lookup(&target.op, dir, name)).unwrap();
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

/// So that a snapshot or a stop finds what the kernel has not forgotten yet.
#[test]
fn what_was_deleted_is_left_for_a_snapshot_to_clean_up() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    for path in ["new.o", "new.txt", "a.txt"] {
        target.create(path, b"");
        let ino = target.ino(path).into();
        target.unlink(path).unwrap();
        assert_eq!(target.overlay.take_orphans(), [ino], "{path}");
    }
}

#[test]
fn what_jj_has_to_know_is_announced() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let mut target = Target::start(&cas, &root, state.path());
    target.create("new.o", b"");
    target.unlink("new.o").unwrap();
    target.symlink("new.o", "x").unwrap();
    assert_eq!((target.generation(), target.signals()), (0, 0));
    let changes: [fn(&Target); 7] = [
        |target| assert!(target.symlink("soft", "x").is_ok()),
        |target| target.unlink("soft").unwrap(),
        |target| assert!(target.mkdir("dir", 0o755).is_ok()),
        |target| target.rmdir("dir").unwrap(),
        |target| target.create("new.txt", b""),
        |target| target.unlink("new.txt").unwrap(),
        |target| target.unlink("src/lib.rs").unwrap(),
    ];
    for change in changes {
        let before = target.generation();
        change(&target);
        assert_eq!(target.generation(), before + 1);
    }
    // Once, until a snapshot asks.
    assert_eq!(target.signals(), 1);
}

/// A change that jj can commit is better than a file that it never sees.
#[test]
fn a_new_name_is_not_ignored_while_nobody_can_tell() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let error = VfsError::new(VfsErrorKind::Unavailable, "away");
    cas.inject_error(Rpc::ReadFile, error);
    target.create("a.o", b"");
    assert!(!target.is_ignored("a.o"));
    cas.clear_error(Rpc::ReadFile);
    target.create("b.o", b"");
    assert!(target.is_ignored("b.o"));
}

#[test]
fn a_create_that_waits_for_rules_holds_up_nobody() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let gate = cas.hold_read_file(".gitignore");
    std::thread::scope(|scope| {
        let create = scope.spawn(|| target.create_with("a.o", 0o644, NEW));
        assert!(gate.wait_held(1));
        assert_eq!(target.list("").unwrap().len(), 4);
        target.unlink("a.txt").unwrap();
        gate.open();
        create.join().unwrap().unwrap();
    });
    assert!(target.is_ignored("a.o"));
}

/// `rm -r` removes what it has read and goes on from there.
#[test]
fn a_listing_goes_on_while_names_come_and_go() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let names: Vec<_> = (0..20).map(|i| format!("src/deep/f{i:02}")).collect();
    for name in &names {
        target.create(name, b"");
    }
    let (ws, op, dir) = (&target.workspace, &target.op, target.ino("src/deep"));
    let fh = wait(ws.opendir(op, dir, READ)).unwrap().directory_handle;
    let (mut seen, mut offset) = (Vec::new(), 0);
    loop {
        let page = wait(ws.readdir(op, dir, fh, offset, 3)).unwrap();
        let Some(last) = page.last() else { break };
        offset = last.offset;
        for entry in &page {
            let name = entry.name.to_str().unwrap().to_owned();
            if !name.starts_with('.') {
                target.unlink(&join("src/deep", &name)).unwrap();
                seen.push(name);
            }
        }
    }
    let mut expected: Vec<_> = names.iter().map(|name| name[9..].to_owned()).collect();
    expected.insert(0, "x".to_owned());
    seen.sort();
    expected.sort();
    assert_eq!(seen, expected);
    assert!(target.list("src/deep").unwrap().is_empty());
}

#[test]
fn the_times_of_a_directory_tell_of_its_names() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let times = || {
        let attr = wait(target.workspace.getattr(&target.op, target.ino("src"))).unwrap();
        (attr.attr.mtime, attr.attr.ctime)
    };
    let mut last = times();
    let changes: [&dyn Fn(); 3] = [
        &|| target.create("src/new", b""),
        &|| target.unlink("src/new").unwrap(),
        &|| target.unlink("src/lib.rs").unwrap(),
    ];
    for change in changes {
        std::thread::sleep(Duration::from_millis(5));
        change();
        let now = times();
        assert!(now.0 > last.0 && now.1 > last.1);
        last = now;
    }
}

/// The line that ends the record of a deleted file is written later if the disk
/// refuses it. By then the path may be another file's.
#[test]
fn a_deletion_that_was_not_recorded_does_not_take_a_later_file() {
    let _recording =
        set_aside::recording("a_deletion_that_was_not_recorded_does_not_take_a_later_file");
    let (cas, root) = fixture_with_rules("*.o\n");
    for path in ["new.o", "new.txt", "a.txt"] {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        if path != "a.txt" {
            target.create(path, b"");
        }
        target.write(path, 0, b"old");
        target.overlay.short_index_appends(1);
        target.unlink(path).unwrap();
        target.overlay.short_index_appends(0);
        // A crash now can bring it back, but never as something else.
        let left = copy(state.path());
        let shown = same_in_both(&cas, &root, left.path());
        let back = shown.get(path).map(|(.., bytes)| &bytes[..]);
        let whole: &[u8] = if path == "a.txt" { b"oldha" } else { b"old" };
        assert!(
            [None, Some(whole), Some(b"alpha")].contains(&back),
            "{path}"
        );

        target.create(path, b"later");
        target.create("other.o", b"");
        target.overlay.repair_index_at_shutdown();
        for left in [copy(state.path()), copy(state.path())] {
            let shown = same_in_both(&cas, &root, left.path());
            assert_eq!(shown[path].3, b"later", "{path}");
        }
    }
}

#[test]
fn a_new_directory_is_there_after_a_crash_with_what_is_in_it() {
    for (cas, root, state) in left() {
        let target = Target::start(&cas, &root, state.path());
        let generation = target.generation();
        target.mkdir("target/new", 0o700).unwrap();
        target.mkdir("target/new/below", 0o1755).unwrap();
        target.create("target/new/below/x", b"ignored");
        assert_eq!(target.generation(), generation);
        target.mkdir("src/new", 0o755).unwrap();
        assert_eq!(target.generation(), generation + 1);
        target.mkdir("src/new/below", 0o755).unwrap();
        target.create("src/new/below/x", b"visible");
        // Its own rules count, from the first on.
        target.create("src/new/.gitignore", b"*.tmp\n");
        target.create("src/new/below/a.tmp", b"ignored");
        for (path, ignored) in [
            ("target/new", true),
            ("target/new/below", true),
            ("target/new/below/x", true),
            ("src/new", false),
            ("src/new/below/x", false),
            ("src/new/below/a.tmp", true),
        ] {
            assert_eq!(target.is_ignored(path), ignored, "{path}");
        }
        target.mkdir("src/empty", 0o755).unwrap();
        let mut expected = target.show();
        assert_eq!(expected["target/new"].1, 0o700);
        assert_eq!(expected["target/new/below"].1, 0o1755);
        // jj has no empty directories.
        assert!(expected.remove("src/empty").is_some());
        let killed = copy(state.path());
        assert_eq!(same_in_both(&cas, &root, killed.path()), expected);
        assert!(lost(killed.path()).is_empty());
    }
}

#[test]
fn only_an_empty_directory_can_be_removed() {
    for (cas, root, state) in left() {
        let target = Target::start(&cas, &root, state.path());
        // Nothing has listed them yet: one has a tracked file, one ignored
        // ones.
        for path in ["src/deep", "target/debug"] {
            assert_eq!(errno(target.rmdir(path)), libc::ENOTEMPTY, "{path}");
        }
        assert_eq!(errno(target.rmdir("a.txt")), libc::ENOTDIR);
        assert_eq!(errno(target.rmdir("link")), libc::ENOTDIR);
        assert_eq!(errno(target.rmdir("none")), libc::ENOENT);
        target.unlink("src/deep/x").unwrap();
        assert_eq!(errno(target.rmdir("src/deep")), libc::ENOTEMPTY);
        target.unlink("src/deep/top.env").unwrap();

        let generation = target.generation();
        target.overlay.take_orphans();
        let ino = target.ino("target/none").into();
        target.rmdir("target/none").unwrap();
        assert_eq!(target.generation(), generation);
        assert_eq!(target.overlay.take_orphans(), [ino]);
        target.rmdir("src/deep").unwrap();
        assert_eq!(target.generation(), generation + 1);
        target.mkdir("src/new", 0o755).unwrap();
        target.rmdir("src/new").unwrap();
        let now = target.show();
        for path in ["target/none", "src/deep", "src/new"] {
            assert!(!now.contains_key(path), "{path}");
            assert_eq!(errno(target.rmdir(path)), libc::ENOENT, "{path}");
        }
        let killed = copy(state.path());
        let mut shown = same_in_both(&cas, &root, killed.path());
        // No record says that a tracked name went.
        assert!(shown.remove("src/deep").is_some());
        assert_eq!(shown.remove("src/deep/x").unwrap().3, b"x");
        assert_eq!(shown, now);
    }
}

#[test]
fn a_directory_that_cannot_be_read_is_not_removed() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    target.list("src").unwrap();
    let error = VfsError::new(VfsErrorKind::Unavailable, "away");
    cas.inject_error(Rpc::ReadTree, error);
    assert_eq!(errno(target.rmdir("src/deep")), libc::EIO);
    cas.clear_error(Rpc::ReadTree);
    assert!(target.list("src").unwrap().contains(&"deep".to_owned()));
}

/// Some program may still be in it.
#[test]
fn nothing_can_be_made_in_a_removed_directory() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    target.unlink("src/deep/x").unwrap();
    target.mkdir("dir.o", 0o755).unwrap();
    target.mkdir("dir", 0o755).unwrap();
    for path in ["src/deep", "dir.o", "dir"] {
        let ino = target.ino(path);
        target.rmdir(path).unwrap();
        let before = target.show();
        let (ws, op) = (&target.workspace, &target.op);
        let flags = OpenFlags::new(NEW);
        let file = wait(ws.create(op, ino, "x".as_ref(), 0o644, flags));
        assert_eq!(errno(file), libc::ENOENT, "{path}");
        let below = wait(ws.mkdir(op, ino, "y".as_ref(), 0o755));
        assert_eq!(errno(below), libc::ENOENT, "{path}");
        assert_eq!(target.show(), before);
        // The next one of the name has nothing of it.
        target.mkdir(path, 0o755).unwrap();
        target.create(&format!("{path}/x"), b"another");
        assert_ne!(target.ino(path), ino);
    }
    let shown = same_in_both(&cas, &root, copy(state.path()).path());
    assert_eq!(shown, target.show());
    assert_eq!(shown["src/deep/x"].3, b"another");
}

#[test]
fn a_new_directory_is_refused_as_by_the_default_jjfsd() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    for path in ["a.txt", "src", "link"] {
        assert_eq!(errno(target.mkdir(path, 0o755)), libc::EEXIST, "{path}");
    }
    assert_eq!(errno(target.mkdir(".jj", 0o755)), libc::EPERM);
    let longer = target.mkdir(&"n".repeat(256), 0o755);
    assert_eq!(errno(longer), libc::ENAMETOOLONG);

    let before = (target.show(), target.generation());
    target.overlay.short_index_appends(1);
    assert_eq!(errno(target.mkdir("dir.o", 0o755)), libc::ENOSPC);
    target.overlay.short_index_appends(0);
    assert_eq!((target.show(), target.generation()), before);
    let left = copy(state.path());
    assert_eq!(same_in_both(&cas, &root, left.path()), before.0);
}

/// `make` compares times. A program that still has the directory open may ask
/// for them after it went.
#[test]
fn a_removed_directory_that_comes_back_does_not_show_its_old_time() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let deep = cas.insert_tree(Vec::new());
    let root = {
        let mut entries = vec![tree("empty", deep), tree("sub", root)];
        entries.push(file("a", cas.insert_file(b"a")));
        cas.insert_tree(entries)
    };
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let ino = target.ino("empty");
    let time = |target: &Target, ino| {
        let attr = wait(target.workspace.getattr(&target.op, ino)).unwrap();
        attr.attr.mtime
    };
    let shown = time(&target, ino);
    target.rmdir("empty").unwrap();
    let old = AttrChanges {
        mtime: Some(TimeOrNow::SpecificTime(std::time::UNIX_EPOCH)),
        ..Default::default()
    };
    wait(target.workspace.setattr(&target.op, ino, None, old)).unwrap();
    assert_eq!(time(&target, ino), std::time::UNIX_EPOCH);
    std::thread::sleep(Duration::from_millis(5));
    let left = copy(state.path());
    let next = Target::start(&cas, &root, left.path());
    assert!(time(&next, next.ino("empty")) > shown);
}

#[test]
fn the_mode_of_a_directory_changes_and_an_ignored_one_keeps_it() {
    for (cas, root, state) in left() {
        let target = Target::start(&cas, &root, state.path());
        let attr = |target: &Target, path: &str| {
            let attr = wait(target.workspace.getattr(&target.op, target.ino(path)));
            attr.unwrap().attr
        };
        target.mkdir("src/new", 0o755).unwrap();
        target.create("src/new/x", b"");
        let generation = target.generation();
        // All bits, also those that the core drops.
        let modes = [
            ("", 0o700),
            ("src", 0o2775),
            ("src/new", 0o1777),
            ("target", 0o2700),
            ("target/debug", 0o1777),
        ];
        for (path, mode) in modes {
            let before = attr(&target, path);
            std::thread::sleep(Duration::from_millis(5));
            target.chmod(path, mode);
            let now = attr(&target, path);
            assert_eq!(now.perm, mode, "{path}");
            assert_eq!(now.mtime, before.mtime, "{path}");
            assert!(now.ctime > before.ctime, "{path}");
        }
        // jj records no mode of a directory.
        assert_eq!(target.generation(), generation);

        let killed = copy(state.path());
        // The default jjfsd does not know the mode that ours keeps of a new
        // one.
        let without_mode = |shown: &mut Shown| {
            assert_eq!(shown["src/new"].1, 0o1777);
            shown.get_mut("src/new").unwrap().1 = 0o755;
        };
        let shown = same_in_both_but(&cas, &root, killed.path(), without_mode);
        assert_eq!(shown["target"].1, 0o2700);
        assert_eq!(shown["target/debug"].1, 0o1777);
        assert_eq!((shown["src"].1, shown["src/new"].1), (0o755, 0o1777));

        let changes = AttrChanges {
            perm: Some(0o711),
            ..Default::default()
        };
        let chmod = |path: &str| {
            let ino = target.ino(path);
            wait(target.workspace.setattr(&target.op, ino, None, changes))
        };
        target.overlay.short_index_appends(1);
        assert_eq!(errno(chmod("target")), libc::ENOSPC);
        target.overlay.short_index_appends(0);
        assert_eq!(attr(&target, "target").perm, 0o2700);
        target.overlay.set_test_hook(Some(Arc::new(|point| {
            assert!(point != "chmod:recorded", "on purpose");
        })));
        assert_eq!(errno(chmod("target")), libc::EIO);
        target.overlay.set_test_hook(None);
        assert_eq!(attr(&target, "target").perm, 0o2700);
        assert_eq!(errno(chmod("target/debug")), libc::EROFS);
        let shown = same_in_both_but(&cas, &root, state.path(), without_mode);
        assert_eq!(shown["target"].1, 0o711);
    }
}

#[test]
fn a_new_symlink_is_there_after_a_crash_in_both() {
    for (cas, root, state) in left() {
        let target = Target::start(&cas, &root, state.path());
        let odd = "no/such\ttarget\nof \\ a \u{fc}ser";
        for (path, to, ignored) in [
            ("target/debug/new", "../top.o", true),
            ("src/deep/link.env", odd, true),
            ("soft", "a.txt", false),
            ("src/deep/odd\tname", odd, false),
        ] {
            target.symlink(path, to).unwrap();
            assert_eq!(target.is_ignored(path), ignored, "{path}");
        }
        let now = target.show();
        assert_eq!(now["soft"], ("Symlink".into(), 0o777, 1, b"a.txt".to_vec()));
        assert_eq!(now["src/deep/odd\tname"].3, odd.as_bytes());
        let killed = copy(state.path());
        assert_eq!(same_in_both(&cas, &root, killed.path()), now);
        assert!(lost(killed.path()).is_empty());

        // Gone for good, and what has the name next is there.
        target.unlink("soft").unwrap();
        target.unlink("src/deep/link.env").unwrap();
        target.symlink("src/deep/link.env", "second").unwrap();
        target.unlink("src/deep/odd\tname").unwrap();
        target.create("src/deep/odd\tname", b"a file");
        let now = target.show();
        let killed = copy(state.path());
        assert_eq!(same_in_both(&cas, &root, killed.path()), now);
    }
}

/// After a crash the tree has the name, and only the target is kept.
#[test]
fn a_symlink_in_place_of_a_tracked_name_is_set_aside_after_a_crash() {
    let _recording =
        set_aside::recording("a_symlink_in_place_of_a_tracked_name_is_set_aside_after_a_crash");
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    for path in ["a.txt", "link"] {
        target.unlink(path).unwrap();
        target.symlink(path, format!("instead of {path}")).unwrap();
    }
    assert_eq!(target.show()["a.txt"].3, b"instead of a.txt");
    let killed = copy(state.path());
    let shown = same_in_both(&cas, &root, killed.path());
    assert_eq!(shown["a.txt"].3, b"alpha");
    assert_eq!(shown["link"].3, b"a.txt");
    drop(Target::start(&cas, &root, killed.path()).show());
    let lost = lost(killed.path());
    for path in ["a.txt", "link"] {
        let kept = format!("instead of {path}").into_bytes();
        let found = lost
            .iter()
            .any(|bytes| bytes.windows(kept.len()).any(|part| part == kept));
        assert!(found, "{path}");
    }
}

#[test]
fn a_symlink_that_cannot_be_kept_is_refused() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let before = (target.show(), target.generation());
    for path in ["a.txt", "src", "link"] {
        assert_eq!(errno(target.symlink(path, "x")), libc::EEXIST, "{path}");
    }
    assert_eq!(errno(target.symlink(".jj", "x")), libc::EPERM);
    let longer = target.symlink(&"n".repeat(256), "x");
    assert_eq!(errno(longer), libc::ENAMETOOLONG);
    let odd = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"caf\xe9");
    assert_eq!(errno(target.symlink("odd", odd)), libc::EINVAL);
    for path in ["soft", "soft.o"] {
        target.overlay.short_index_appends(1);
        assert_eq!(errno(target.symlink(path, "x")), libc::ENOSPC, "{path}");
        target.overlay.short_index_appends(0);
    }
    assert_eq!((target.show(), target.generation()), before);
    let left = copy(state.path());
    assert_eq!(same_in_both(&cas, &root, left.path()), before.0);
}

/// `cp -a` and `tar` set them.
#[test]
fn the_times_of_a_symlink_change_and_one_of_the_tree_keeps_its_own() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let attr = |target: &Target, path: &str| {
        let attr = wait(target.workspace.getattr(&target.op, target.ino(path)));
        attr.unwrap().attr
    };
    target.symlink("soft", "a.txt").unwrap();
    let generation = target.generation();
    let old = std::time::UNIX_EPOCH + Duration::from_secs(1);
    let older = std::time::UNIX_EPOCH;
    let changes = AttrChanges {
        atime: Some(TimeOrNow::SpecificTime(older)),
        mtime: Some(TimeOrNow::SpecificTime(old)),
        ..Default::default()
    };
    for path in ["soft", "link"] {
        let before = attr(&target, path);
        std::thread::sleep(Duration::from_millis(5));
        target.set(path, changes);
        let now = attr(&target, path);
        assert_eq!((now.atime, now.mtime), (older, old), "{path}");
        assert!(now.ctime > before.ctime, "{path}");
        assert_eq!(now.perm, 0o777);
    }
    assert_eq!(target.generation(), generation);
    let leads_to = |target: &Target, path: &str| {
        wait(target.workspace.readlink(&target.op, target.ino(path))).unwrap()
    };
    for path in ["soft", "link"] {
        assert_eq!(leads_to(&target, path), "a.txt", "{path}");
    }
    let left = copy(state.path());
    let next = Target::start(&cas, &root, left.path());
    assert_eq!(attr(&next, "link").mtime, old);
    for path in ["soft", "link"] {
        assert_eq!(leads_to(&next, path), "a.txt", "{path}");
    }
}

/// As with git, which follows none there.
#[test]
fn a_symlink_has_no_rules() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    target.create("rules", b"*.tmp\n");
    target.symlink("src/.gitignore", "../rules").unwrap();
    target.create("src/a.tmp", b"");
    target.create("src/a.o", b"");
    assert!(!target.is_ignored("src/a.tmp"));
    assert!(target.is_ignored("src/a.o"));
    // Nor does it leave those of the file before it.
    target.unlink("src/.gitignore").unwrap();
    target.create("src/.gitignore", b"*.tmp\n");
    target.create("src/b.tmp", b"");
    assert!(target.is_ignored("src/b.tmp"));
    target.unlink("src/.gitignore").unwrap();
    target.symlink("src/.gitignore", "../rules").unwrap();
    target.create("src/c.tmp", b"");
    assert!(!target.is_ignored("src/c.tmp"));
}

/// As for a file: the line that ends its record may come later than the next
/// entry of the name.
#[test]
fn a_deletion_that_was_not_recorded_does_not_take_a_later_symlink() {
    let (cas, root) = fixture_with_rules("*.o\n");
    for path in ["new", "new.o"] {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        target.symlink(path, "old").unwrap();
        target.overlay.short_index_appends(1);
        target.unlink(path).unwrap();
        target.overlay.short_index_appends(0);
        target.symlink(path, "later").unwrap();
        target.create("other.o", b"");
        target.overlay.repair_index_at_shutdown();
        let shown = same_in_both(&cas, &root, state.path());
        assert_eq!(shown[path].3, b"later", "{path}");
    }
}

impl Target {
    /// What the kernel does once nothing uses the inode any more.
    fn forget(&self, ino: InodeId) {
        self.workspace.forgotten(ino, u64::MAX);
    }

    fn is_there(&self, ino: InodeId) -> bool {
        wait(self.workspace.getattr(&self.op, ino)).is_ok()
    }

    /// Changes `path`, or makes it, and removes it. Its inode has no reference
    /// then.
    fn make_and_remove(&self, path: &str, data: &[u8]) -> InodeId {
        if path == "a.txt" {
            self.truncate(path, 0);
            self.write(path, 0, data);
        } else {
            self.create(path, data);
        }
        let ino = self.ino(path);
        self.unlink(path).unwrap();
        self.forget(ino);
        ino
    }
}

/// Waits until the state directory has `count` bytes files.
fn until_bytes_files(state: &Path, count: usize) {
    let start = Instant::now();
    while bytes_files(state) != count {
        let left = bytes_files(state);
        assert!(start.elapsed() < SOON, "{left} bytes files, not {count}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Long enough for what must not happen.
fn a_while() {
    std::thread::sleep(Duration::from_millis(100));
}

const SOON: Duration = Duration::from_secs(10);

/// Ignored, new for jj, and in the tree.
const REMOVED: [&str; 3] = ["new.o", "new.txt", "a.txt"];

#[test]
fn a_removed_file_goes_with_its_bytes_once_nobody_can_get_to_it() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let flags = OpenFlags::new(libc::O_RDWR);
    for path in REMOVED {
        for closed_last in [false, true] {
            let state = tempfile::tempdir().unwrap();
            let target = Target::start(&cas, &root, state.path());
            let (ws, op) = (&target.workspace, &target.op);
            if path != "a.txt" {
                target.create(path, b"");
            }
            target.write(path, 0, b"12345");
            let ino = target.ino(path);
            let fh = ws.open(op, ino, flags).unwrap().fh;
            target.unlink(path).unwrap();
            if closed_last {
                target.forget(ino);
            }
            a_while();
            assert_eq!(bytes_files(state.path()), 1);
            // The program that has it open goes on with it.
            wait(ws.write(op, ino, fh, 5, b"67890", flags)).unwrap();
            assert_eq!(wait(ws.read(op, ino, fh, 0, 100)).unwrap(), b"1234567890");
            assert_eq!(wait(ws.getattr(op, ino)).unwrap().attr.nlink, 0);
            ws.release(op, ino, fh).unwrap();
            if !closed_last {
                // Whoever looked it up before may still open it.
                a_while();
                let fh = ws.open(op, ino, flags).unwrap().fh;
                assert_eq!(wait(ws.read(op, ino, fh, 0, 100)).unwrap(), b"1234567890");
                ws.release(op, ino, fh).unwrap();
                target.forget(ino);
            }
            until_bytes_files(state.path(), 0);
            assert!(!target.is_there(ino), "{path}");
            assert!(target.overlay.take_orphans().is_empty());
            drop(target);
            let shown = same_in_both(&cas, &root, state.path());
            let back = shown.get(path).map(|(.., bytes)| &bytes[..]);
            assert_eq!(back, (path == "a.txt").then_some(&b"alpha"[..]), "{path}");
            assert!(lost(state.path()).is_empty());
        }
    }
}

/// Nothing but its number leads to it, so there are no bytes to delete.
#[test]
fn a_removed_directory_or_symlink_leaves_memory() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    for name in ["new", "new.o"] {
        target.mkdir(name, 0o755).unwrap();
        let dir = target.ino(name);
        target.rmdir(name).unwrap();
        target.symlink(name, "x").unwrap();
        let link = target.ino(name);
        target.unlink(name).unwrap();
        assert!(target.is_there(dir) && target.is_there(link));
        for ino in [dir, link] {
            target.forget(ino);
            let start = Instant::now();
            while target.is_there(ino) {
                assert!(start.elapsed() < SOON, "{name} stays");
                std::thread::yield_now();
            }
        }
    }
    assert!(target.overlay.take_orphans().is_empty());
}

#[test]
fn the_bytes_stay_until_the_last_of_several_names_has_gone() {
    for (cas, root, state) in left() {
        let target = Target::start(&cas, &root, state.path());
        let before = bytes_files(state.path());
        let names = [
            "target/top.o",
            "target/debug/top-again.o",
            "src/deep/top.env",
        ];
        let ino = target.ino(names[0]);
        for (at, name) in names.iter().enumerate() {
            target.unlink(name).unwrap();
            target.forget(ino);
            if let Some(next) = names.get(at + 1) {
                a_while();
                assert_eq!(bytes_files(state.path()), before);
                assert_eq!(target.read(next).unwrap(), b"top");
                let shown = same_in_both(&cas, &root, copy(state.path()).path());
                assert_eq!(shown[*next].3, b"top");
            }
        }
        until_bytes_files(state.path(), before - 1);
    }
}

#[test]
fn a_later_file_of_the_same_name_keeps_its_bytes() {
    let (cas, root) = fixture_with_rules("*.o\n");
    for path in REMOVED {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        target.create(path, b"");
        target.write(path, 0, b"old");
        let old = target.ino(path);
        target.unlink(path).unwrap();
        target.create(path, b"later");
        target.forget(old);
        until_bytes_files(state.path(), 1);
        assert_eq!(target.read(path).unwrap(), b"later");
        let shown = same_in_both(&cas, &root, copy(state.path()).path());
        assert_eq!(shown[path].3, b"later", "{path}");
    }
}

/// A restart could still find the record, and then needs the bytes.
#[test]
fn the_bytes_stay_as_long_as_the_removal_cannot_be_recorded() {
    let (cas, root) = fixture_with_rules("*.o\n");
    for path in REMOVED {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        target.overlay.fail_index_appends_after(1, usize::MAX);
        let tried = target.overlay.classifier().index_syncs_made();
        target.make_and_remove(path, b"bytes");
        a_while();
        assert_eq!(bytes_files(state.path()), 1, "{path}");

        let left = copy(state.path());
        let shown = same_in_both(&cas, &root, left.path());
        let back = shown.get(path).map(|(.., bytes)| &bytes[..]);
        let mut found = lost(left.path());
        found.extend(back.map(<[u8]>::to_vec));
        assert!(found.contains(&b"bytes".to_vec()), "{path}: {found:?}");

        // Once the disk takes it, the next file that goes takes this one along.
        target.overlay.fail_index_appends(0);
        assert_eq!(target.overlay.classifier().index_syncs_made(), tried);
        target.make_and_remove("other.o", b"other");
        until_bytes_files(state.path(), 0);
        let shown = same_in_both(&cas, &root, state.path());
        assert_eq!(
            shown.get(path).map(|(.., bytes)| &bytes[..]),
            match path {
                "a.txt" => Some(&b"alpha"[..]),
                _ => None,
            }
        );
    }
}

#[test]
fn a_kill_while_bytes_are_deleted_loses_nothing() {
    let _recording = set_aside::recording("a_kill_while_bytes_are_deleted_loses_nothing");
    let (cas, root) = fixture_with_rules("*.o\n");
    for path in REMOVED {
        for step in ["bytes:left", "bytes:recorded"] {
            let state = tempfile::tempdir().unwrap();
            let target = Target::start(&cas, &root, state.path());
            target.create("kept.o", b"kept");
            target.create("kept.txt", b"kept");
            let killed = Arc::new(Mutex::new(None));
            target.overlay.set_test_hook(Some(Arc::new({
                let (killed, state) = (killed.clone(), state.path().to_owned());
                move |point| {
                    if point == step {
                        *killed.lock().unwrap() = Some(copy(&state));
                    }
                }
            })));
            target.make_and_remove(path, b"bytes");
            until_bytes_files(state.path(), 2);
            target.overlay.set_test_hook(None);
            let now = target.show();
            let killed = killed.lock().unwrap().take().expect(step);
            assert_eq!(bytes_files(killed.path()), 3, "{step}");
            let mut shown = same_in_both(&cas, &root, killed.path());
            if path == "a.txt" {
                // As in the tree, see above.
                assert_eq!(shown.remove(path).unwrap().3, b"alpha");
            }
            assert_eq!(shown, now, "{path} {step}");
            // The next start finds them without a name.
            let again = Target::start(&cas, &root, killed.path());
            drop(again);
            assert_eq!(lost(killed.path()), [b"bytes"], "{path} {step}");
        }
    }
}

#[test]
fn requests_go_on_while_bytes_are_deleted() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let (arrived, arrives) = std::sync::mpsc::channel();
    let (go_on, goes_on) = std::sync::mpsc::channel::<()>();
    let goes_on = Mutex::new(goes_on);
    target.overlay.set_test_hook(Some(Arc::new(move |point| {
        if point == "bytes:recorded" {
            arrived.send(()).unwrap();
            let _ = goes_on.lock().unwrap().recv_timeout(SOON);
        }
    })));
    target.make_and_remove("new.o", b"bytes");
    arrives.recv_timeout(SOON).expect("nothing is deleted");
    // Those with the shared guard, and those that wait for the exclusive one.
    target.create("other.o", b"other");
    target.unlink("a.txt").unwrap();
    assert_eq!(target.read("other.o").unwrap(), b"other");
    assert_eq!(bytes_files(state.path()), 2);
    go_on.send(()).unwrap();
    until_bytes_files(state.path(), 1);
}

/// The lines are in the file, but a crash of the machine could drop them.
#[test]
fn the_bytes_stay_when_the_index_cannot_be_synced() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let classifier = target.overlay.classifier();
    let (failed, fails) = std::sync::mpsc::channel();
    classifier.before_index_sync(Box::new(move || {
        failed.send(()).unwrap();
        Err(std::io::Error::from_raw_os_error(libc::EIO))
    }));
    target.make_and_remove("new.o", b"bytes");
    fails.recv_timeout(SOON).expect("nothing is synced");
    a_while();
    assert_eq!(bytes_files(state.path()), 1);
    target.make_and_remove("other.o", b"other");
    until_bytes_files(state.path(), 0);
}

/// Else each deletion of a program waits for the disk.
#[test]
fn requests_go_on_while_a_deletion_waits_for_the_disk() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let (arrived, arrives) = std::sync::mpsc::channel();
    let (go_on, goes_on) = std::sync::mpsc::channel::<()>();
    target
        .overlay
        .classifier()
        .before_index_sync(Box::new(move || {
            arrived.send(()).unwrap();
            let _ = goes_on.recv_timeout(SOON);
            Ok(())
        }));
    target.make_and_remove("new.o", b"bytes");
    arrives.recv_timeout(SOON).expect("nothing is synced");
    std::thread::scope(|scope| {
        let others = scope.spawn(|| {
            target.create("other.o", b"other");
            target.write("src/lib.rs", 0, b"LIB");
            target.unlink("a.txt").unwrap();
            target.unlink("other.o").unwrap();
        });
        let start = Instant::now();
        while !others.is_finished() && start.elapsed() < SOON / 5 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let went_on = others.is_finished();
        go_on.send(()).unwrap();
        assert!(went_on, "they wait for the disk");
    });
}

/// Each change of a name needs what is known of the ignored files. The file
/// system that holds the bytes can take longer to delete them than such a
/// change takes, so a program that removes many files would wait for each.
#[test]
fn requests_go_on_while_the_disk_deletes_the_bytes() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let (arrived, arrives) = std::sync::mpsc::channel();
    let (go_on, goes_on) = std::sync::mpsc::channel::<()>();
    let classifier = target.overlay.classifier();
    classifier.before_delete(Box::new(move || {
        arrived.send(()).unwrap();
        let _ = goes_on.recv_timeout(SOON);
    }));
    target.make_and_remove("new.o", b"bytes");
    arrives.recv_timeout(SOON).expect("nothing is deleted");
    std::thread::scope(|scope| {
        let others = scope.spawn(|| {
            target.write("src/lib.rs", 0, b"LIB");
            target.unlink("a.txt").unwrap();
            target.make_and_remove("other.o", b"other");
        });
        let start = Instant::now();
        while !others.is_finished() && start.elapsed() < SOON / 5 {
            std::thread::sleep(Duration::from_millis(5));
        }
        let went_on = others.is_finished();
        go_on.send(()).unwrap();
        assert!(went_on, "they wait for the deletion");
    });
    // The changed `src/lib.rs` keeps its own.
    until_bytes_files(state.path(), 1);
}

/// A program that removes many files can wait for the disk with each sync. In
/// each round the first file goes alone, and the others while it is synced.
#[test]
fn removals_in_a_row_share_a_sync() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let classifier = target.overlay.classifier();
    let before = classifier.index_syncs_made();
    for round in 0..5 {
        let (arrived, arrives) = std::sync::mpsc::channel();
        let (go_on, goes_on) = std::sync::mpsc::channel::<()>();
        classifier.before_index_sync(Box::new(move || {
            arrived.send(()).unwrap();
            let _ = goes_on.recv_timeout(SOON);
            Ok(())
        }));
        target.make_and_remove(&format!("first{round}.o"), b"bytes");
        arrives.recv_timeout(SOON).expect("nothing is synced");
        for n in 0..20 {
            target.make_and_remove(&format!("f{n}.o"), b"bytes");
        }
        let start = Instant::now();
        go_on.send(()).unwrap();
        until_bytes_files(state.path(), 0);
        // Another turn that starts at once needs far less.
        let waited = start.elapsed();
        assert!(waited >= Duration::from_millis(10), "only {waited:?}");
        // The next round is no longer in this row.
        a_while();
    }
    assert_eq!(classifier.index_syncs_made(), before + 10);
}

/// The bytes never had a name: jjfsd saw it go before the first of them.
#[test]
fn bytes_written_after_the_name_went_go_with_the_file() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let (ws, op, flags) = (&target.workspace, &target.op, OpenFlags::new(libc::O_RDWR));
    let ino = target.ino("a.txt");
    let fh = ws.open(op, ino, flags).unwrap().fh;
    target.unlink("a.txt").unwrap();
    wait(ws.write(op, ino, fh, 0, b"AL", flags)).unwrap();
    assert_eq!(wait(ws.read(op, ino, fh, 0, 10)).unwrap(), b"ALpha");
    let killed = copy(state.path());
    ws.release(op, ino, fh).unwrap();
    a_while();
    assert_eq!(bytes_files(state.path()), 1);
    target.forget(ino);
    until_bytes_files(state.path(), 0);
    assert!(!target.is_there(ino));

    // Killed while it was open: the next start cannot know what they were.
    drop(Target::start(&cas, &root, killed.path()));
    assert_eq!(lost(killed.path()), [b"ALpha"]);
}

/// Only what this jjfsd saw go is deleted.
#[test]
fn bytes_that_nobody_knows_are_set_aside() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    for dir in ["overlay/data", "staging"] {
        fs::create_dir_all(state.path().join(dir)).unwrap();
        fs::write(state.path().join(dir).join("987654"), dir).unwrap();
    }
    target.make_and_remove("new.o", b"bytes");
    until_bytes_files(state.path(), 1);
    target.workspace.mount_gone();
    drop(target);
    drop(Target::start(&cas, &root, state.path()));
    assert_eq!(lost(state.path()), [&b"overlay/data"[..], b"staging"]);
}

/// What the kernel sends late, as for a file that was mapped.
#[test]
fn a_change_after_the_last_close_brings_no_name_back() {
    let _recording = set_aside::recording("a_change_after_the_last_close_brings_no_name_back");
    let (cas, root) = fixture_with_rules("*.o\n");
    for path in REMOVED {
        let state = tempfile::tempdir().unwrap();
        let target = Target::start(&cas, &root, state.path());
        target.create(path, b"");
        target.write(path, 0, b"bytes");
        let (ws, op, ino) = (&target.workspace, &target.op, target.ino(path));
        target.unlink(path).unwrap();
        let changes = [
            AttrChanges {
                size: Some(9),
                ..Default::default()
            },
            AttrChanges {
                mtime: Some(TimeOrNow::Now),
                ..Default::default()
            },
            AttrChanges {
                perm: Some(0o600),
                ..Default::default()
            },
        ];
        for change in changes {
            wait(ws.setattr(op, ino, None, change)).unwrap();
        }
        assert_eq!(wait(ws.getattr(op, ino)).unwrap().attr.size, 9);
        let left = copy(state.path());
        target.forget(ino);
        until_bytes_files(state.path(), 0);
        for left in [left.path(), state.path()] {
            let shown = same_in_both(&cas, &root, left);
            let back = shown.get(path).map(|(.., bytes)| &bytes[..]);
            assert_eq!(back, (path == "a.txt").then_some(&b"alpha"[..]), "{path}");
        }
    }
}

/// Stopped at each step: a request that comes then finds the file whole or
/// not at all.
#[test]
fn a_request_during_the_deletion_gets_the_content_or_hears_that_it_is_gone() {
    let (cas, root) = fixture_with_rules("*.o\n");
    for path in REMOVED {
        for step in ["bytes:decided", "bytes:left", "bytes:recorded"] {
            let state = tempfile::tempdir().unwrap();
            let target = Target::start(&cas, &root, state.path());
            let (arrived, arrives) = std::sync::mpsc::channel();
            let (go_on, goes_on) = std::sync::mpsc::channel::<()>();
            let goes_on = Mutex::new(goes_on);
            target.overlay.set_test_hook(Some(Arc::new(move |point| {
                if point == step {
                    arrived.send(()).unwrap();
                    let _ = goes_on.lock().unwrap().recv_timeout(SOON);
                }
            })));
            let ino = target.make_and_remove(path, b"bytes");
            arrives.recv_timeout(SOON).expect("nothing is deleted");
            std::thread::scope(|scope| {
                let open = scope.spawn(|| {
                    let (ws, op) = (&target.workspace, &target.op);
                    let fh = ws.open(op, ino, READ)?.fh;
                    let read = wait(ws.read(op, ino, fh, 0, 100));
                    ws.release(op, ino, fh).unwrap();
                    read
                });
                let look = scope.spawn(|| {
                    let name = path.as_ref();
                    let found = target.workspace.lookup(&target.op, InodeId::ROOT, name);
                    matches!(wait(found).unwrap(), LookupResult::Found(_))
                });
                // The decision holds everything up, and what follows nothing.
                std::thread::sleep(Duration::from_millis(50));
                assert!(step == "bytes:decided" || (open.is_finished() && look.is_finished()));
                go_on.send(()).unwrap();
                match open.join().unwrap() {
                    Ok(bytes) => assert_eq!(bytes, b"bytes", "{path} {step}"),
                    Err(error) => assert_eq!(error.errno(), libc::ENOENT, "{path} {step}"),
                }
                assert!(!look.join().unwrap(), "{path} {step}");
            });
            until_bytes_files(state.path(), 0);
        }
    }
}

/// The process ends right after that, so it may leave nothing to the job that
/// is deleting a file, wherever that one is.
#[test]
fn the_end_waits_for_a_deletion_that_has_begun() {
    let (cas, root) = fixture_with_rules("*.o\n");
    for path in REMOVED {
        for step in [
            "bytes:decided",
            "bytes:unlisted",
            "bytes:left",
            "bytes:recorded",
        ] {
            let state = tempfile::tempdir().unwrap();
            let target = Target::start(&cas, &root, state.path());
            let (arrived, arrives) = std::sync::mpsc::channel();
            let (go_on, goes_on) = std::sync::mpsc::channel::<()>();
            let goes_on = Mutex::new(goes_on);
            target.overlay.set_test_hook(Some(Arc::new(move |point| {
                if point == step {
                    arrived.send(()).unwrap();
                    let _ = goes_on.lock().unwrap().recv_timeout(SOON);
                }
            })));
            target.make_and_remove(path, b"bytes");
            arrives.recv_timeout(SOON).expect("nothing is deleted");
            let left = std::thread::scope(|scope| {
                let end = scope.spawn(|| {
                    target.workspace.mount_gone();
                    bytes_files(state.path())
                });
                std::thread::sleep(Duration::from_millis(50));
                let waits = !end.is_finished();
                go_on.send(()).unwrap();
                (waits, end.join().unwrap())
            });
            assert_eq!(left, (true, 0), "{path} {step}");
        }
    }
}

/// The end goes on until no turn of the job holds a removed file, also when
/// there are more of them than one turn takes.
#[test]
fn the_end_waits_for_the_last_turn_of_the_job() {
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering::SeqCst;
    const FILES: usize = 300; // more than one turn, which takes 256
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let (ws, op) = (&target.workspace, &target.op);
    let mut open = None;
    for n in 0..FILES {
        let path = format!("f{n}.o");
        target.create(&path, b"bytes");
        // Looked up, so each one stays after the unlink.
        let ino = target.ino(&path);
        if n == 0 {
            open = Some((
                ino,
                ws.open(op, ino, OpenFlags::new(libc::O_RDWR)).unwrap().fh,
            ));
        }
        target.unlink(&path).unwrap();
    }
    let (ino, fh) = open.unwrap();
    a_while();
    let (end_waits, end_arrives) = std::sync::mpsc::channel();
    let (end_go, end_goes) = std::sync::mpsc::channel::<()>();
    let (job_waits, job_arrives) = std::sync::mpsc::channel();
    let (job_go, job_goes) = std::sync::mpsc::channel::<()>();
    let (end_goes, job_goes) = (Mutex::new(end_goes), Mutex::new(job_goes));
    let end_once = AtomicBool::new(false);
    let unlisted = AtomicUsize::new(0);
    target.overlay.set_test_hook(Some(Arc::new(move |point| {
        let is_end = std::thread::current().name() == Some("end");
        if is_end && point == "bytes:left" && !end_once.swap(true, SeqCst) {
            end_waits.send(()).unwrap();
            let _ = end_goes.lock().unwrap().recv_timeout(SOON);
        } else if point == "bytes:unlisted"
            // The last removed file, which empties the queue.
            && unlisted.fetch_add(1, SeqCst) + 1 == FILES
            && !is_end
        {
            job_waits.send(()).unwrap();
            let _ = job_goes.lock().unwrap().recv_timeout(SOON);
        }
    })));
    std::thread::scope(|scope| {
        let end = std::thread::Builder::new()
            .name("end".into())
            .spawn_scoped(scope, || ws.mount_gone())
            .unwrap();
        end_arrives
            .recv_timeout(SOON)
            .expect("the end deletes nothing");
        ws.release(op, ino, fh).unwrap();
        job_arrives
            .recv_timeout(SOON)
            .expect("the job takes nothing");
        end_go.send(()).unwrap();
        // Its own deletion takes a while: give it time to return, if it does.
        let start = Instant::now();
        while !end.is_finished() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let returned = end.is_finished();
        let left = bytes_files(state.path());
        job_go.send(()).unwrap();
        end.join().unwrap();
        assert!(!returned, "the end returned with {left} bytes files left");
    });
}

/// What was half done when it came may be anything.
#[test]
fn no_bytes_are_deleted_after_a_panic_in_a_change() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    target.create("new.o", b"bytes");
    let ino = target.ino("new.o");
    target.unlink("new.o").unwrap();
    target.overlay.set_test_hook(Some(Arc::new(|point| {
        assert!(point != "create:recorded", "on purpose");
    })));
    assert!(target.create_with("other.o", 0o644, NEW).is_err());
    target.overlay.set_test_hook(None);
    let before = bytes_files(state.path());
    target.forget(ino);
    a_while();
    target.workspace.mount_gone();
    assert_eq!(bytes_files(state.path()), before);
}

/// No kernel is left then that could give its references back.
#[test]
fn removed_files_go_at_the_end_and_those_with_a_name_stay() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    for path in REMOVED {
        let kept = format!("kept-{path}");
        target.create(&kept, b"kept");
        target.create(path, b"");
        target.write(path, 0, b"bytes");
        target.unlink(path).unwrap();
    }
    target.write("src/lib.rs", 0, b"LIB");
    let shown = target.show();
    // Without the word that the mount is gone, nothing is deleted.
    let cut_short = copy(state.path());
    assert_eq!(bytes_files(cut_short.path()), 7);
    drop(Target::start(&cas, &root, cut_short.path()));
    assert_eq!(lost(cut_short.path()).len(), 3);

    target.workspace.mount_gone();
    assert_eq!(bytes_files(state.path()), 4);
    drop(target);
    let mut after = same_in_both(&cas, &root, state.path());
    assert_eq!(after.remove("a.txt").unwrap().3, b"alpha");
    assert_eq!(after, shown);
    assert!(lost(state.path()).is_empty());
}

#[test]
fn a_removed_file_that_is_open_at_the_end_keeps_its_bytes() {
    let (cas, root) = fixture_with_rules("*.o\n");
    let state = tempfile::tempdir().unwrap();
    let target = Target::start(&cas, &root, state.path());
    let opened = |path: &str| {
        target.create(path, b"bytes");
        let ino = target.ino(path);
        let fh = target.workspace.open(&target.op, ino, READ).unwrap().fh;
        target.unlink(path).unwrap();
        (ino, fh)
    };
    opened("open.o");
    let (ino, fh) = opened("closed.o");
    target.workspace.release(&target.op, ino, fh).unwrap();
    target.workspace.mount_gone();
    assert_eq!(bytes_files(state.path()), 1);
}
