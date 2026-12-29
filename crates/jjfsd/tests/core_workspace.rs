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

//! What the target dispatcher shows is what the legacy one shows: the same
//! trees and files, read through both. Nothing is mounted.

mod read_support;
mod recorded;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use core_vfs::core_vfs::backends::InMemoryDirectoryBackend;
use core_vfs::core_vfs::clock::Clock;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::extensions::Extensions;
use core_vfs::core_vfs::fs_observer::FsObservers;
use core_vfs::core_vfs::inode::Inode;
use core_vfs::core_vfs::inode::InodeKind;
use core_vfs::core_vfs::inode_id_allocator::SequentialInodeIdAllocator;
use core_vfs::core_vfs::inode_store::InodeStore;
use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileType;
use core_vfs::core_vfs::types::InodeId;
use core_vfs::core_vfs::types::OpenFlags;
use core_vfs::core_vfs::user_context::UserContext;
use core_vfs::core_vfs::vfs_core::LookupResult;
use core_vfs::core_vfs::vfs_core::VfsCore;
use core_vfs_reimpl::backends::DirectoryBackend as _;
use core_vfs_reimpl::backends::FileBackend as _;
use core_vfs_reimpl::backends::SymlinkBackend as _;
use core_vfs_reimpl::filesystem::Filesystem as _;
use jjfsd::backends::jj_directory::root_directory;
use jjfsd::backends::jj_directory::root_extensions;
use jjfsd::backends::jj_file::JjFile;
use jjfsd::backends::jj_symlink::JjSymlink;
use jjfsd::cas::CasClient;
use jjfsd::cas::FileId;
use jjfsd::cas::SymlinkId;
use jjfsd::cas::TreeEntry;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::content::HoldSlots;
use jjfsd::core_backends::InodeStates;
use jjfsd::core_backends::ObjectSource;
use jjfsd::core_backends::Reply;
use jjfsd::core_backends::TreeDirectory;
use jjfsd::core_backends::TreeFile;
use jjfsd::core_backends::TreeSymlink;
use jjfsd::core_backends::Workspace;
use jjfsd::fake_cas::FakeCas;
use jjfsd::marker::MarkerConfig;
use read_support::Env;
use read_support::Node;
use read_support::PagingCas;
use read_support::SCRIPT;
use read_support::pattern;

const WINDOW: usize = 4 << 20;

/// The clock of both dispatchers: it is always noon.
struct Noon;

fn noon() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(43_200)
}

impl Clock for Noon {
    fn now(&self) -> SystemTime {
        noon()
    }
}

/// The legacy dispatcher over the jj-daemon of `env`, with the tree `root`.
fn legacy_core(env: &Env, root: TreeId) -> LegacyCore {
    let client = env.extensions.require::<Arc<dyn CasClient>>().unwrap();
    let marker = env.extensions.get::<MarkerConfig>().cloned();
    LegacyCore::new(
        Box::new(root_directory(root)),
        user(),
        root_extensions(client.clone(), env.workspace.clone(), marker),
        Arc::new(Noon),
        env.rt.handle().clone(),
    )
}

type LegacyCore = core_vfs_reimpl::vfs_core::VfsCore;
type LegacyUser = core_vfs_reimpl::user_context::UserContext;
type LegacyIno = core_vfs_reimpl::types::INodeNo;

fn user() -> LegacyUser {
    LegacyUser::new(1000, 1000)
}

/// The target dispatcher over the jj-daemon of `env`.
struct Target {
    workspace: Arc<Workspace>,
    /// Over the same inodes, for the changes that `Workspace` does not offer.
    core: VfsCore,
    states: Arc<InodeStates>,
    op: OpContext,
}

fn wait<T>(reply: Reply<T>) -> VfsResult<T> {
    match reply {
        Reply::Ready(result) => result,
        Reply::Pending(pending) => pending.run(),
    }
}

impl Target {
    /// With an empty root in memory, for nodes that a test makes itself.
    fn new(env: &Env) -> Self {
        let (target, store) = Self::rootless(env);
        let op = &target.op;
        let root = InMemoryDirectoryBackend::new(InodeId::ROOT, 0o755, SystemTime::UNIX_EPOCH);
        store.store_inode(Inode::new(
            &op.user,
            InodeId::ROOT,
            Vec::new(),
            InodeKind::Directory {
                backend: Box::new(root),
            },
            FileType::Directory,
        ));
        target
    }

    /// With the tree `root` as its root.
    fn with_root(env: &Env, root: TreeId) -> Self {
        let (target, _) = Self::rootless(env);
        let tree = TreeDirectory {
            tree_id: root,
            origin_path: String::new(),
        };
        let marker = env.extensions.get::<MarkerConfig>();
        let published = target.states.publish_root(tree, marker, &target.op.user);
        assert_eq!(published.unwrap(), InodeId::ROOT);
        target
    }

    fn rootless(env: &Env) -> (Self, Arc<InodeStore>) {
        let op = OpContext::new(UserContext::new(1000, 1000));
        let store = Arc::new(InodeStore::new(SequentialInodeIdAllocator::new()));
        let core = || {
            VfsCore::new(
                env.rt.handle().clone(),
                Arc::new(Noon),
                store.clone(),
                Arc::new(Extensions::empty()),
                Arc::new(FsObservers::empty()),
            )
        };
        let states = InodeStates::new(store.clone(), None);
        let client = env.extensions.require::<Arc<dyn CasClient>>().unwrap();
        let source = ObjectSource::new(
            client.clone(),
            env.workspace.clone(),
            HoldSlots::new(16),
            env.rt.handle().clone(),
        );
        let target = Self {
            workspace: Workspace::new(core(), states.clone(), source),
            core: core(),
            states,
            op,
        };
        (target, store)
    }

    /// Everything below the directory `ino`, as `read_support::walk` finds it.
    fn walk(&self, ino: InodeId, prefix: &str, out: &mut BTreeMap<String, Node>) {
        let (ws, op) = (&self.workspace, &self.op);
        let flags = OpenFlags::new(libc::O_RDONLY);
        let fh = wait(ws.opendir(op, ino, flags)).unwrap().directory_handle;
        // After the two dot entries, three at a time.
        let (mut offset, mut entries) = (2, Vec::new());
        loop {
            let some = wait(ws.readdir(op, ino, fh, offset, 3)).unwrap();
            let Some(last) = some.last() else { break };
            offset = last.offset;
            entries.extend(some);
        }
        ws.releasedir(op, ino, fh).unwrap();
        for entry in entries {
            let path = format!("{prefix}{}", entry.name.to_str().unwrap());
            let found = wait(ws.lookup(op, ino, &entry.name)).unwrap();
            let LookupResult::Found(found) = found else {
                panic!("{path} is listed but not there");
            };
            let attr = found.attr;
            assert_eq!((attr.ino, attr.kind), (entry.ino, entry.kind), "{path}");
            let node = match attr.kind {
                FileType::Directory => {
                    self.walk(attr.ino, &format!("{path}/"), out);
                    Node::Dir
                }
                FileType::Symlink => {
                    let target = wait(ws.readlink(op, attr.ino)).unwrap();
                    Node::Symlink(target.into_string().unwrap())
                }
                _ => {
                    let fh = ws.open(op, attr.ino, flags).unwrap().fh;
                    let content = wait(ws.read(op, attr.ino, fh, 0, 1 << 20)).unwrap();
                    ws.release(op, attr.ino, fh).unwrap();
                    Node::File {
                        content,
                        size: attr.size,
                        perm: attr.perm,
                    }
                }
            };
            out.insert(path, node);
        }
    }

    fn file(&self, file: TreeFile) -> InodeId {
        let staged = self.states.stage_file(InodeId::ROOT, file).unwrap();
        staged.publish(&self.op.user)
    }

    fn symlink(&self, symlink: TreeSymlink) -> InodeId {
        let staged = self.states.stage_symlink(InodeId::ROOT, symlink).unwrap();
        staged.publish(&self.op.user)
    }
}

/// Compares both answers with the recording `name`.
#[track_caller]
fn both_as_recorded(name: &str, default: &str, ours: &str) {
    recorded::both_as_recorded("tests/core_workspace/recorded", name, default, ours);
}

/// The bytes of one read through the legacy backend, which stops at the end of
/// a window.
fn legacy_read(env: &Env, file: &mut JjFile, offset: usize, len: usize) -> Vec<u8> {
    let mut buffer = vec![0; len];
    let mut filled = 0;
    while filled < len {
        let at = (offset + filled) as i64;
        let rest = &mut buffer[filled..];
        match file.read(&env.context(), None, at, rest).unwrap() {
            0 => break,
            n => filled += n,
        }
    }
    buffer.truncate(filled);
    buffer
}

#[test]
fn both_dispatchers_read_the_same_bytes() {
    let sizes = [0, 1, 1000, (512 << 10) + 1, WINDOW, WINDOW + 123];
    for descriptor in [false, true] {
        for size in sizes {
            let env = Env::new(Arc::new(FakeCas::new()));
            if descriptor {
                env.cas.serve_content(Box::new(|content| {
                    let copy = tempfile::NamedTempFile::new().unwrap();
                    std::fs::write(copy.path(), content).unwrap();
                    Some(std::fs::File::open(copy.path()).unwrap())
                }));
            }
            let content = pattern(size);
            let file_id = env.cas.insert_file(&content);
            let path = "dir/f".to_owned();
            let mut legacy = JjFile::clean(file_id.clone(), path.clone(), false, None);
            let target = Target::new(&env);
            let ino = target.file(TreeFile {
                file_id,
                origin_path: path,
                executable: false,
                size: None,
            });
            let flags = OpenFlags::new(libc::O_RDONLY);
            let fh = target.workspace.open(&target.op, ino, flags).unwrap().fh;
            let places = [
                0,
                1,
                999,
                WINDOW - 1,
                WINDOW,
                size.saturating_sub(1),
                size,
                size + 1,
            ];
            for offset in places {
                for len in [0, 1, 4096, 128 << 10, 1 << 20] {
                    let what = format!("{len} at {offset} of {size}, descriptor {descriptor}");
                    let end = size.min(offset + len);
                    let expected = content.get(offset..end).unwrap_or_default();
                    let old = legacy_read(&env, &mut legacy, offset, len);
                    let read = (offset as u64, len as u32);
                    let new = target.workspace.read(&target.op, ino, fh, read.0, read.1);
                    assert!(old == expected, "legacy: {what}");
                    assert!(wait(new).unwrap() == expected, "target: {what}");
                }
            }
            target.workspace.release(&target.op, ino, fh).unwrap();
            assert_eq!(env.cas.calls().write_file, 0);
        }
    }
}

#[test]
fn both_dispatchers_show_the_same_attributes_and_targets() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let target = Target::new(&env);
    let file_id = env.cas.insert_file(SCRIPT);
    let mut texts = [String::new(), String::new()];
    for executable in [false, true] {
        for size in [None, Some(SCRIPT.len() as u64)] {
            let path = "run.sh".to_owned();
            let mut legacy = JjFile::clean(file_id.clone(), path.clone(), executable, size);
            let old = legacy.getattr(&env.context()).unwrap();
            let ino = target.file(TreeFile {
                file_id: file_id.clone(),
                origin_path: path,
                executable,
                size,
            });
            let new = wait(target.workspace.getattr(&target.op, ino))
                .unwrap()
                .attr;
            let shown = [
                (old.size, old.perm, old.blksize),
                (new.size, new.perm, new.blksize),
            ];
            for (text, shown) in texts.iter_mut().zip(shown) {
                *text += &format!("file, executable {executable}, size {size:?}: {shown:?}\n");
            }
        }
    }
    let symlink_id = env.cas.insert_symlink("../a/target");
    for inline in [None, Some("../a/target".to_owned())] {
        let path = "link".to_owned();
        let mut legacy = JjSymlink::clean(symlink_id.clone(), path.clone(), inline.clone());
        let old = legacy.getattr(&env.context()).unwrap();
        let ino = target.symlink(TreeSymlink {
            symlink_id: symlink_id.clone(),
            origin_path: path,
            target: inline.clone(),
        });
        let new = wait(target.workspace.getattr(&target.op, ino))
            .unwrap()
            .attr;
        let targets = [
            legacy.readlink().unwrap(),
            wait(target.workspace.readlink(&target.op, ino)).unwrap(),
        ];
        let shown = [
            (old.size, old.perm, old.blksize),
            (new.size, new.perm, new.blksize),
        ];
        for ((text, shown), to) in texts.iter_mut().zip(shown).zip(targets) {
            *text += &format!("symlink, known {inline:?}: {shown:?} to {to:?}\n");
        }
    }
    both_as_recorded("attributes", &texts[0], &texts[1]);
}

/// The kinds of the two dispatchers are one type, so they compare.
#[test]
fn both_dispatchers_fail_alike_for_a_missing_object() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let target = Target::new(&env);
    let file_id = FileId::new(b"gone".to_vec());
    let mut legacy = JjFile::clean(file_id.clone(), "f".to_owned(), false, Some(5));
    let ino = target.file(TreeFile {
        file_id,
        origin_path: "f".to_owned(),
        executable: false,
        size: Some(5),
    });
    let flags = OpenFlags::new(libc::O_RDONLY);
    let fh = target.workspace.open(&target.op, ino, flags).unwrap().fh;
    let old = legacy
        .read(&env.context(), None, 0, &mut [0; 5])
        .unwrap_err();
    let new = wait(target.workspace.read(&target.op, ino, fh, 0, 5)).unwrap_err();
    assert_eq!((new.kind(), new.errno()), (old.kind(), old.errno()));
    assert_eq!(
        (new.kind(), new.errno()),
        (VfsErrorKind::DataLoss, libc::EIO)
    );

    let symlink_id = SymlinkId::new(b"gone".to_vec());
    let mut legacy = JjSymlink::clean(symlink_id.clone(), "l".to_owned(), None);
    let ino = target.symlink(TreeSymlink {
        symlink_id,
        origin_path: "l".to_owned(),
        target: None,
    });
    let old = legacy.getattr(&env.context()).unwrap_err();
    let new = wait(target.workspace.readlink(&target.op, ino)).unwrap_err();
    assert_eq!((new.kind(), new.errno()), (old.kind(), old.errno()));
    assert_eq!(
        (new.kind(), new.errno()),
        (VfsErrorKind::DataLoss, libc::EIO)
    );
}

/// The same nodes, for the same calls to jj-daemon.
#[test]
fn both_dispatchers_show_the_same_tree() {
    let run = |target: bool, page_size: Option<u32>| {
        let cas = Arc::new(FakeCas::new());
        let env = match page_size {
            None => Env::new(cas),
            Some(page_size) => {
                let paging = PagingCas {
                    inner: cas.clone(),
                    page_size,
                    read_tree_delay: Duration::ZERO,
                };
                Env::with_client(cas, Arc::new(paging), None)
            }
        };
        let (root, expected) = read_support::fixture(&env.cas);
        let mut found = BTreeMap::new();
        if target {
            Target::with_root(&env, root).walk(InodeId::ROOT, "", &mut found);
        } else {
            read_support::walk(&mut env.root(root), &env.context(), "", &mut found);
        }
        assert_eq!(found, expected);
        let mut calls: Vec<_> = env.cas.call_log().into_iter().collect();
        calls.sort_by_key(|call| (call.rpc as u8, call.repo_path.clone()));
        let calls = calls.into_iter().map(|call| (call.rpc, call.repo_path));
        calls.collect::<Vec<_>>()
    };
    let text = |target: bool| {
        let sizes = [None, Some(1), Some(2)].map(|size| (size, run(target, size)));
        let calls = sizes.map(|(size, calls)| format!("# pages of {size:?}\n{calls:#?}\n"));
        calls.concat()
    };
    both_as_recorded("calls-for-a-tree", &text(false), &text(true));
}

#[test]
fn both_dispatchers_fail_alike_for_a_missing_tree() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let root = TreeId::new(b"gone".to_vec());
    let context = env.context();
    let mut legacy = env.root(root.clone());
    let old = legacy.lookup(&context, "a".as_ref()).err().unwrap();
    let target = Target::with_root(&env, root);
    let (ws, op) = (&target.workspace, &target.op);
    let new = wait(ws.lookup(op, InodeId::ROOT, "a".as_ref())).unwrap_err();
    assert_eq!((new.kind(), new.errno()), (old.kind(), old.errno()));
    assert_eq!(
        (new.kind(), new.errno()),
        (VfsErrorKind::DataLoss, libc::EIO)
    );
}

/// The root has a `.jj` of its own, which neither shows.
#[test]
fn both_dispatchers_show_the_same_marker() {
    let marker = MarkerConfig {
        daemon_socket: "/run/jj/daemon.sock".into(),
        workspace: WorkspaceRef::new("repo", "ws"),
    };
    let env = Env::with_marker(Arc::new(FakeCas::new()), Some(marker));
    let kind = TreeEntryKind::Tree {
        tree_id: env.cas.insert_tree(vec![]),
    };
    let entry = |name: &str| TreeEntry {
        name: name.to_owned(),
        kind: kind.clone(),
    };
    let root = env.cas.insert_tree(vec![entry(".jj"), entry("a")]);
    let (mut old, mut new) = (BTreeMap::new(), BTreeMap::new());
    read_support::walk(&mut env.root(root.clone()), &env.context(), "", &mut old);
    Target::with_root(&env, root).walk(InodeId::ROOT, "", &mut new);
    let line = |(path, node): (&String, &Node)| match node {
        Node::File { content, perm, .. } => {
            let content = String::from_utf8_lossy(content);
            format!("{path} {perm:o} {content:?}\n")
        }
        other => format!("{path} {other:?}\n"),
    };
    let [default, ours] = [&old, &new].map(|shown| shown.iter().map(line).collect::<String>());
    assert_eq!(new, old);
    both_as_recorded("marker", &default, &ours);
    assert!(new.contains_key(".jj/working_copy/workspace"));
}

/// Every directory has one link, the root too.
#[test]
fn both_dispatchers_count_the_same_links() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root, _) = read_support::fixture(&env.cas);
    let user = user();
    let legacy = legacy_core(&env, root.clone());
    let target = Target::with_root(&env, root);
    let (ws, op) = (&target.workspace, &target.op);
    let old_root = LegacyIno::ROOT;
    let old = legacy.getattr(user, old_root, None).unwrap().nlink;
    let new = wait(ws.getattr(op, InodeId::ROOT)).unwrap().attr.nlink;
    assert_eq!((new, old), (1, 1));
    for name in ["sub", "a.txt"] {
        let old = legacy.lookup(user, old_root, name.as_ref()).unwrap().nlink;
        let found = wait(ws.lookup(op, InodeId::ROOT, name.as_ref())).unwrap();
        let LookupResult::Found(new) = found else {
            panic!("{name} is there");
        };
        assert_eq!((new.attr.nlink, old), (1, 1), "{name}");
    }
}

/// The time that the legacy dispatcher shows for a node, when it has no stored
/// ones: none for the root and the `.jj` in it.
fn legacy_time(path: &str) -> SystemTime {
    if path.is_empty() || path == "/.jj" {
        SystemTime::UNIX_EPOCH
    } else {
        noon()
    }
}

/// All that a `stat` shows, but the inode number, which each dispatcher
/// chooses. Every time field must be `$time`.
macro_rules! shown {
    ($attr:expr, $time:expr) => {{
        let a = $attr;
        (
            (a.kind, a.size, a.blocks, u64::from(a.blksize), a.perm),
            (a.nlink, a.uid, a.gid, a.rdev),
            [a.atime, a.mtime, a.ctime].map(|time| time == $time),
        )
    }};
}

fn errno<T>(result: VfsResult<T>) -> Option<i32> {
    result.err().map(|error| error.errno())
}

/// Two dispatchers with the same tree, and what they answered.
struct Both<'a> {
    old: &'a LegacyCore,
    new: &'a Target,
    texts: RefCell<[String; 2]>,
}

impl Both<'_> {
    /// Notes what both answered to `what`, which has to be equal.
    fn note<T: std::fmt::Debug + PartialEq>(&self, what: &str, old: T, new: T) {
        assert_eq!(new, old, "{what}");
        for (text, answer) in self.texts.borrow_mut().iter_mut().zip([old, new]) {
            *text += &format!("{what}: {answer:?}\n");
        }
    }

    /// Compares the node at `path`, whose numbers are `old` and `new`, and
    /// everything below it. Returns the number of nodes.
    fn compare(&self, path: &str, old: LegacyIno, new: InodeId) -> usize {
        let (fs, ws, op) = (self.old, &self.new.workspace, &self.new.op);
        let attr = wait(ws.getattr(op, new)).unwrap().attr;
        let legacy = fs.getattr(user(), old, None).unwrap();
        self.note(
            &format!("# {path}/"),
            shown!(&legacy, legacy_time(path)),
            shown!(&attr, noon()),
        );
        assert_eq!(attr.ino, new, "{path}");
        if attr.kind != FileType::Directory {
            self.compare_changes(path, old, new);
            let below = fs.lookup(user(), old, "x".as_ref());
            let expected = Some(libc::ENOTDIR);
            assert_eq!(errno(below), expected, "{path}");
            assert_eq!(errno(wait(ws.lookup(op, new, "x".as_ref()))), expected);
            return 1;
        }

        let absent = "no such name";
        let missing = fs.lookup(user(), old, absent.as_ref());
        assert_eq!(errno(missing), Some(libc::ENOENT), "{path}");
        let missing = wait(ws.lookup(op, new, absent.as_ref())).unwrap();
        assert!(matches!(missing, LookupResult::NotFound { .. }), "{path}");

        let mut listed = Vec::new();
        let flags = OpenFlags::new(libc::O_RDONLY);
        let fh = fs.opendir(user(), old, flags).unwrap().fh;
        let mut take = |ino, _offset, kind, name: &OsStr| {
            listed.push((name.to_owned(), kind, ino));
            false
        };
        fs.readdir(user(), old, fh, 0, &mut take).unwrap();
        fs.releasedir(user(), old, fh).unwrap();
        let fh = wait(ws.opendir(op, new, flags)).unwrap().directory_handle;
        let entries = wait(ws.readdir(op, new, fh, 0, usize::MAX)).unwrap();
        ws.releasedir(op, new, fh).unwrap();
        let ours: Vec<_> = entries.iter().map(|e| (&e.name, e.kind)).collect();
        let theirs: Vec<_> = listed.iter().map(|e| (&e.0, e.1)).collect();
        self.note("listed", theirs, ours);
        assert_eq!((listed[0].2, entries[0].ino), (old, new), "{path}");
        // With the tree here: a change of a cold directory needs it first.
        self.compare_changes(path, old, new);
        let mut nodes = 1;
        for (theirs, ours) in listed.iter().zip(&entries).skip(2) {
            let path = format!("{path}/{}", ours.name.display());
            let found = fs.lookup(user(), old, &theirs.0).unwrap();
            let LookupResult::Found(entry) = wait(ws.lookup(op, new, &ours.name)).unwrap() else {
                panic!("{path} is listed but not there");
            };
            assert_eq!(
                shown!(&entry.attr, noon()),
                shown!(&found, legacy_time(&path)),
                "{path}"
            );
            assert_eq!((entry.attr.ino, found.ino), (ours.ino, theirs.2), "{path}");
            if ours.kind == FileType::Directory {
                let up = wait(ws.readdir(op, ours.ino, fh, 0, 2)).unwrap();
                assert_eq!((up[0].ino, up[1].ino), (ours.ino, new), "{path}");
            }
            nodes += self.compare(&path, found.ino, entry.attr.ino);
        }
        nodes
    }

    /// Both refuse a change of the marker alike. The tree can be changed
    /// through the legacy dispatcher alone.
    fn compare_changes(&self, path: &str, old: LegacyIno, new: InodeId) {
        let marker = path.starts_with("/.jj");
        let (fs, core, op) = (self.old, &self.new.core, &self.new.op);
        let is_directory = core.getattr(op, new).unwrap().attr.kind == FileType::Directory;
        let name: &OsStr = "new".as_ref();
        let check = |what: &str, ours: Option<i32>, theirs: &dyn Fn() -> Option<i32>| {
            let expected = if marker { theirs() } else { Some(libc::EROFS) };
            assert!(expected.is_some(), "{what} {path}");
            self.note(what, expected, ours);
        };
        let perm = core_vfs_reimpl::filesystem::SetAttrRequest {
            perm: Some(0o700),
            ..Default::default()
        };
        check(
            "chmod",
            errno(core.setattr(
                op,
                new,
                Some(0o700),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )),
            &|| errno(fs.setattr(user(), old, None, perm)),
        );
        if is_directory {
            check(
                "mknod",
                errno(core.mknod(op, new, name, 0o100_644)),
                &|| errno(fs.mknod(user(), old, name, 0o100_644, 0, 0)),
            );
            check("mkdir", errno(core.mkdir(op, new, name, 0o755)), &|| {
                errno(fs.mkdir(user(), old, name, 0o755, 0))
            });
            let target: &OsStr = "to".as_ref();
            check(
                "symlink",
                errno(core.symlink(op, new, name, target)),
                &|| errno(fs.symlink(user(), old, name, target)),
            );
            if path.is_empty() {
                self.compare_making_the_marker(old, new);
            }
        } else if core.getattr(op, new).unwrap().attr.kind == FileType::RegularFile {
            for flags in [libc::O_WRONLY, libc::O_RDWR, libc::O_RDONLY | libc::O_TRUNC] {
                let flags = OpenFlags::new(flags);
                check("open", errno(core.open(op, new, flags)), &|| {
                    errno(fs.open(user(), old, flags))
                });
            }
        }
    }

    /// Its name is in the root, which can be changed otherwise. For a symlink
    /// the core looks first whether the name is there, and says `EEXIST`, as
    /// the kernel does before it asks either of them.
    fn compare_making_the_marker(&self, old: LegacyIno, new: InodeId) {
        let (fs, core, op) = (self.old, &self.new.core, &self.new.op);
        let name: &OsStr = ".jj".as_ref();
        let pairs = [
            (
                "mknod",
                errno(core.mknod(op, new, name, 0o100_644)),
                errno(fs.mknod(user(), old, name, 0o100_644, 0, 0)),
            ),
            (
                "mkdir",
                errno(core.mkdir(op, new, name, 0o755)),
                errno(fs.mkdir(user(), old, name, 0o755, 0)),
            ),
        ];
        for (what, ours, theirs) in pairs {
            self.note(what, theirs, ours);
        }
    }
}

/// Where nothing has the name yet. Otherwise the core and the kernel look first
/// what is there.
#[test]
fn nothing_gets_the_name_of_the_marker_on_a_read_only_mount() {
    let env = Env::new(Arc::new(FakeCas::new()));
    let (root, _) = read_support::fixture(&env.cas);
    let old = legacy_core(&env, root.clone());
    let new = Target::with_root(&env, root);
    let (ws, op) = (&new.workspace, &new.op);
    let (file, marker): (&OsStr, &OsStr) = ("a.txt".as_ref(), ".jj".as_ref());
    let theirs = old.lookup(user(), LegacyIno::ROOT, file).unwrap().ino;
    let LookupResult::Found(ours) = wait(ws.lookup(op, InodeId::ROOT, file)).unwrap() else {
        panic!("the file is not there");
    };
    let link = (
        errno(wait(ws.link(op, ours.attr.ino, InodeId::ROOT, marker))),
        errno(old.link(user(), theirs, LegacyIno::ROOT, marker)),
    );
    let (flags, old_flags) = (
        core_vfs::core_vfs::types::RenameFlags::empty(),
        core_vfs_reimpl::types::RenameFlags::new(0),
    );
    let rename = (
        errno(wait(ws.rename(
            op,
            InodeId::ROOT,
            file,
            InodeId::ROOT,
            marker,
            flags,
        ))),
        errno(old.rename(
            user(),
            LegacyIno::ROOT,
            file,
            LegacyIno::ROOT,
            marker,
            old_flags,
        )),
    );
    let refused = (Some(libc::EPERM), Some(libc::EPERM));
    assert_eq!([link, rename], [refused, refused]);
}

/// Whole attributes of every node, listings with their dot entries, a name
/// that is absent, and every change that is refused.
#[test]
fn both_dispatchers_agree_on_every_node() {
    let marker = MarkerConfig {
        daemon_socket: "/run/jj/daemon.sock".into(),
        workspace: WorkspaceRef::new("repo", "ws"),
    };
    let env = Env::with_marker(Arc::new(FakeCas::new()), Some(marker));
    let (root, expected) = read_support::fixture(&env.cas);
    let old = legacy_core(&env, root.clone());
    let new = Target::with_root(&env, root);
    let both = Both {
        old: &old,
        new: &new,
        texts: RefCell::default(),
    };
    let nodes = both.compare("", LegacyIno::ROOT, InodeId::ROOT);
    assert!(nodes > expected.len() + 1, "{nodes} nodes, no marker");
    let [default, ours] = both.texts.into_inner();
    both_as_recorded("every-node", &default, &ours);
}
