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

//! A workspace of a few nodes in memory, for the code that knows its nodes
//! only as [`Nodes`] and [`MergeNodes`]. Nothing here waits: a tree or a
//! content that [`Memory::missing`] names is not known, and is noted in
//! [`Memory::missed`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs::core_vfs::clock::Clock;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use core_vfs::core_vfs::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use jjfsd::backends::jj_directory::JjNotHydrated;
use jjfsd::backends::jj_symlink::JjSymlinkState;
use jjfsd::cas::FileId;
use jjfsd::cas::TreeEntryKind;
use jjfsd::cas::TreeId;
use jjfsd::checkout::TreeEntries;
use jjfsd::checkout::kind_of;
use jjfsd::control::DirtySignal;
use jjfsd::local_file::LocalFile;
use jjfsd::name_rules::ChangeTable;
use jjfsd::name_rules::EntryChange;
use jjfsd::nodes::DirectoryNode;
use jjfsd::nodes::MergeNodes;
use jjfsd::nodes::Nodes;
use jjfsd::nodes::SplitCopy;
use jjfsd::overlay::Overlay;
use jjfsd::overlay::TreeListing;
use jjfsd::overlay_index::Persist;

pub enum Node {
    Unread(JjNotHydrated),
    Failed(JjNotHydrated),
    Directory(Directory),
    File(Box<LocalFile>),
    Symlink(JjSymlinkState),
}

#[derive(Default)]
pub struct Directory {
    pub base: Option<JjNotHydrated>,
    pub entries: BTreeMap<OsString, (INodeNo, FileType)>,
    pub table: ChangeTable,
}

struct Epoch;

impl Clock for Epoch {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

pub struct Memory {
    pub overlay: Arc<Overlay>,
    pub nodes: BTreeMap<INodeNo, Node>,
    /// The committed trees and contents.
    pub trees: BTreeMap<TreeId, TreeListing>,
    pub contents: BTreeMap<FileId, Vec<u8>>,
    /// What is not known, by the bytes of its id.
    pub missing: BTreeSet<Vec<u8>>,
    pub missed: RefCell<Vec<Vec<u8>>>,
    /// Each directory whose entries were asked for, as often as they were.
    pub listed: Vec<INodeNo>,
    next: u64,
    _state_dir: tempfile::TempDir,
}

/// The id of a tree, file or symlink in these tests.
pub fn id(name: &str) -> Vec<u8> {
    name.as_bytes().to_vec()
}

pub fn tree(name: &str) -> TreeId {
    TreeId::new(id(name))
}

/// The tree `name`, read at the path `name` (the root's at the root).
pub fn at(name: &str) -> JjNotHydrated {
    let origin_path = if name == "root" { "" } else { name };
    JjNotHydrated {
        origin_path: origin_path.to_owned(),
        tree_id: tree(name),
    }
}

impl Memory {
    /// A workspace on the tree `root`, whose root directory has been read.
    /// `rules` are ignored everywhere.
    pub fn new(rules: &str) -> Self {
        let state_dir = tempfile::tempdir().unwrap();
        let (signal, _) = DirtySignal::new();
        let overlay = Overlay::new(state_dir.path(), tree("root"), signal).unwrap();
        overlay.classifier().set_base_rules(rules.into());
        overlay.classifier().set_dir_gitignore(INodeNo::ROOT, None);
        let root = Directory {
            base: Some(at("root")),
            ..Directory::default()
        };
        Self {
            overlay: Arc::new(overlay),
            nodes: BTreeMap::from([(INodeNo::ROOT, Node::Directory(root))]),
            trees: BTreeMap::from([(tree("root"), TreeListing::new())]),
            contents: BTreeMap::new(),
            missing: BTreeSet::new(),
            missed: RefCell::default(),
            listed: Vec::new(),
            next: 2,
            _state_dir: state_dir,
        }
    }

    fn new_number(&mut self) -> INodeNo {
        self.next += 1;
        INodeNo::new(self.next - 1)
    }

    pub fn dir_mut(&mut self, ino: INodeNo) -> &mut Directory {
        match self.nodes.get_mut(&ino) {
            Some(Node::Directory(directory)) => directory,
            _ => panic!("{ino} is not a directory that was read"),
        }
    }

    /// What `name` in `dir` names.
    pub fn child(&mut self, dir: INodeNo, name: &str) -> INodeNo {
        self.dir_mut(dir).entries[OsStr::new(name)].0
    }

    /// Puts `node` at `name` in `dir`, without recording a change.
    pub fn put(&mut self, dir: INodeNo, name: &str, node: Node) -> INodeNo {
        let ino = self.new_number();
        let kind = match &node {
            Node::Unread(_) | Node::Failed(_) | Node::Directory(_) => FileType::Directory,
            Node::File(_) => FileType::RegularFile,
            Node::Symlink(_) => FileType::Symlink,
        };
        if kind == FileType::Directory {
            let classifier = self.overlay.classifier();
            classifier.link_dir(ino, dir, name.into());
            classifier.set_dir_gitignore(ino, None);
        }
        let entries = &mut self.dir_mut(dir).entries;
        entries.insert(name.into(), (ino, kind));
        self.nodes.insert(ino, node);
        ino
    }

    /// Records that `name` in `dir` changed, where the base has `base_kind`.
    pub fn changed(&mut self, dir: INodeNo, name: &str, base_kind: Option<FileType>) {
        let generation = self.overlay.record_mutation();
        self.dir_mut(dir).table.record(
            name.into(),
            EntryChange {
                generation,
                base_kind,
            },
        );
    }

    /// A file with bytes of its own.
    pub fn dirty_file(&self, bytes: &str) -> Node {
        let staging = self.overlay.new_staging_path();
        std::fs::write(&staging, bytes).unwrap();
        let generation = self.overlay.record_mutation();
        Node::File(Box::new(LocalFile::dirty(staging, generation, false)))
    }

    /// The committed file `name`, at the path `name`.
    pub fn clean_file(name: &str) -> Node {
        let id = FileId::new(id(name));
        Node::File(Box::new(LocalFile::clean(id, name.to_owned(), false, None)))
    }

    /// Makes the file `ino`, at `name` in `dir`, an ignored one.
    pub fn ignore(&mut self, dir: INodeNo, name: &str, ino: INodeNo) {
        let overlay = Arc::clone(&self.overlay);
        let file = self.file(ino).unwrap().unwrap();
        let entry = file
            .demote_to_overlay(&overlay, overlay.new_ignored_path(), ino)
            .unwrap()
            .unwrap();
        overlay
            .classifier()
            .mark_ignored(ino, dir, name.into(), entry);
    }

    fn known(&self, id: &[u8]) -> bool {
        let known = !self.missing.contains(id);
        if !known {
            self.missed.borrow_mut().push(id.to_vec());
        }
        known
    }
}

/// The content of the clean `file`, whose id is its path.
fn content_of(contents: &BTreeMap<FileId, Vec<u8>>, file: &LocalFile) -> VfsResult<Vec<u8>> {
    let at = file.origin_path().unwrap_or_default();
    let content = contents.get(&FileId::new(id(at)));
    content
        .cloned()
        .ok_or_else(|| VfsError::unavailable("no content"))
}

// Nothing here has a lock, so the tests get plain references.
#[allow(refining_impl_trait)]
impl Nodes for Memory {
    fn directory(&mut self, ino: INodeNo) -> VfsResult<Option<DirectoryNode>> {
        Ok(match self.nodes.get(&ino) {
            Some(Node::Unread(tree)) => Some(DirectoryNode::Unread(tree.clone())),
            Some(Node::Failed(tree)) => Some(DirectoryNode::Failed(tree.clone())),
            Some(Node::Directory(directory)) => Some(DirectoryNode::Read(directory.base.clone())),
            _ => None,
        })
    }

    fn children(&mut self, ino: INodeNo) -> VfsResult<Vec<(OsString, INodeNo, FileType)>> {
        self.listed.push(ino);
        let Some(Node::Directory(directory)) = self.nodes.get(&ino) else {
            return Ok(Vec::new());
        };
        let entries = directory.entries.iter();
        Ok(entries
            .map(|(name, (ino, kind))| (name.clone(), *ino, *kind))
            .collect())
    }

    fn changes(&mut self, ino: INodeNo) -> VfsResult<Option<&mut ChangeTable>> {
        Ok(Some(&mut self.dir_mut(ino).table))
    }

    fn file(&mut self, ino: INodeNo) -> VfsResult<Option<&mut LocalFile>> {
        Ok(match self.nodes.get_mut(&ino) {
            Some(Node::File(file)) => Some(&mut **file),
            _ => None,
        })
    }

    fn symlink(&mut self, ino: INodeNo) -> VfsResult<Option<&mut JjSymlinkState>> {
        Ok(match self.nodes.get_mut(&ino) {
            Some(Node::Symlink(symlink)) => Some(symlink),
            _ => None,
        })
    }

    fn load_target(&mut self, _ino: INodeNo) -> VfsResult<()> {
        Ok(())
    }

    fn is_known(&self, ino: INodeNo) -> bool {
        self.nodes.contains_key(&ino)
    }

    fn register(&mut self, _parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<()> {
        assert!(self.is_known(ino), "{name:?} was never looked up");
        Ok(())
    }

    fn reach(&mut self, _parent: INodeNo, _name: &OsStr, ino: INodeNo) -> VfsResult<bool> {
        Ok(self.is_known(ino))
    }

    fn demote_clean_file(&mut self, ino: INodeNo, target: PathBuf) -> VfsResult<Option<Persist>> {
        let (overlay, contents) = (Arc::clone(&self.overlay), self.contents.clone());
        let file = self.file(ino)?.unwrap();
        file.demote_clean_to_overlay(&Epoch, &overlay, target, ino, &mut |file, _| {
            content_of(&contents, file)
        })
    }

    fn split_off(
        &mut self,
        ino: INodeNo,
        parent: INodeNo,
        name: &OsStr,
        copy: SplitCopy,
        generation: u64,
    ) -> VfsResult<bool> {
        let new = self.new_number();
        let node = match copy {
            SplitCopy::File(file) => Node::File(file),
            SplitCopy::Symlink(symlink) => Node::Symlink(symlink),
        };
        self.nodes.insert(new, node);
        let directory = self.dir_mut(parent);
        let entry = directory.entries.get_mut(name).unwrap();
        assert_eq!(entry.0, ino);
        entry.0 = new;
        let change = EntryChange {
            generation,
            base_kind: None,
        };
        directory.table.record(name.to_owned(), change);
        Ok(false)
    }

    fn listing(&self, _path: &str, tree_id: &TreeId) -> Option<Arc<TreeListing>> {
        self.known(tree_id.as_bytes())
            .then(|| Arc::new(self.trees[tree_id].clone()))
    }

    fn rule_file(&self, file_id: &FileId, _origin_path: &str) -> Option<Vec<u8>> {
        self.known(file_id.as_bytes())
            .then(|| self.contents[file_id].clone())
    }
}

impl MergeNodes for Memory {
    fn reset_to_tree(&mut self, ino: INodeNo, path: &str, tree_id: &TreeId) -> VfsResult<()> {
        let tree = JjNotHydrated {
            origin_path: path.to_owned(),
            tree_id: tree_id.clone(),
        };
        self.nodes.insert(ino, Node::Unread(tree));
        Ok(())
    }

    fn forget_failure(&mut self, ino: INodeNo) -> VfsResult<()> {
        if let Some(Node::Failed(tree)) = self.nodes.get(&ino) {
            let tree = tree.clone();
            self.nodes.insert(ino, Node::Unread(tree));
        }
        Ok(())
    }

    fn misses_entries(&mut self, _ino: INodeNo) -> VfsResult<bool> {
        Ok(false)
    }

    fn capture_base(&mut self, ino: INodeNo) -> VfsResult<()> {
        let (entries, overlay) = (self.children(ino)?, Arc::clone(&self.overlay));
        let table = &mut self.dir_mut(ino).table;
        if table.base_kinds().is_none() {
            table.capture_base(entries, overlay.classifier());
        }
        Ok(())
    }

    fn rebase(
        &mut self,
        ino: INodeNo,
        base: Option<JjNotHydrated>,
        entries: &TreeEntries,
        changes: BTreeMap<OsString, EntryChange>,
    ) -> VfsResult<Vec<(OsString, INodeNo)>> {
        let directory = self.dir_mut(ino);
        directory.base = base;
        let kinds = entries.iter();
        let kinds = kinds.map(|(name, entry)| (name.into(), kind_of(entry)));
        directory.table.rebase(kinds.collect(), changes);
        Ok(Vec::new())
    }

    fn settle_times(
        &mut self,
        _ino: INodeNo,
        _path: &str,
        _new_tree: Option<&TreeId>,
        _listing_changed: bool,
    ) -> VfsResult<()> {
        Ok(())
    }

    fn remove_entry(&mut self, parent: INodeNo, name: &OsStr, ino: INodeNo) -> VfsResult<()> {
        let removed = self.dir_mut(parent).entries.remove(name);
        assert_eq!(removed.map(|(ino, _)| ino), Some(ino));
        Ok(())
    }

    fn insert_entry(
        &mut self,
        parent: INodeNo,
        name: &OsStr,
        path: &str,
        entry: &TreeEntryKind,
    ) -> VfsResult<()> {
        let path = path.to_owned();
        let node = match entry.clone() {
            TreeEntryKind::File {
                file_id,
                executable,
                size,
            } => Node::File(Box::new(LocalFile::clean(file_id, path, executable, size))),
            TreeEntryKind::Symlink { symlink_id, target } => Node::Symlink(JjSymlinkState::Clean {
                symlink_id,
                origin_path: path,
                target,
            }),
            TreeEntryKind::Tree { tree_id } => Node::Unread(JjNotHydrated {
                origin_path: path,
                tree_id,
            }),
        };
        self.put(parent, name.to_str().unwrap(), node);
        Ok(())
    }

    fn copy_for_overlay(&mut self, ino: INodeNo, dest: &Path) -> VfsResult<()> {
        let contents = self.contents.clone();
        self.file(ino)?
            .unwrap()
            .copy_for_overlay(dest, &mut |file, _| content_of(&contents, file))
    }

    fn become_overlay(&mut self, ino: INodeNo, data: PathBuf) -> VfsResult<u16> {
        let overlay = Arc::clone(&self.overlay);
        let file = self.file(ino)?.unwrap();
        Ok(file.become_overlay(&Epoch, &overlay, data, ino))
    }

    fn retire(
        &mut self,
        ino: INodeNo,
        file_id: FileId,
        origin_path: String,
        executable: bool,
        size: Option<u64>,
    ) -> VfsResult<()> {
        let file = self.file(ino)?.unwrap();
        file.retire(file_id, origin_path, executable, size);
        Ok(())
    }

    fn is_open(&self, _ino: INodeNo) -> VfsResult<bool> {
        Ok(false)
    }
}
