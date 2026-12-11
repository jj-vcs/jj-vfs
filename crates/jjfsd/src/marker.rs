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

//! The read-only `.jj` directory at the mount root (C-D). Owner: package A5.
//!
//! It makes jj treat the mount as a jj-daemon workspace:
//!
//! * `.jj/working_copy/type` contains `jj_daemon`;
//! * `.jj/working_copy/workspace` is TOML with `repository_id` and
//!   `workspace_name`;
//! * `.jj/daemon.sock` is a symlink to jj-daemon's absolute socket path;
//! * `.jj/repo/store/type` contains `jj_daemon`.
//!
//! Every write under `.jj` fails with `EACCES` or `EPERM`: the files are 0444
//! and the directories 0555, so with `default_permissions` the kernel usually
//! answers `EACCES` first, and the backends answer `EPERM` for what reaches
//! them. `.jj` never appears in a
//! snapshot.
//!
//! Implementation:
//!
//! * [`MarkerConfig`] is registered in the mount's extensions. When it is
//!   present, the hydrator of the root directory (`origin_path` empty) adds the
//!   entry `.jj`; a committed tree entry of that name is ignored, because the
//!   name is reserved.
//! * The marker's directories are [`MarkerDirectory`]s: a hydrating directory
//!   whose hydrated form, [`ReadOnlyDirectory`], wraps core's
//!   `VirtualDirectory` (which accepts mutations) and refuses every change with
//!   `EPERM`. Their children are numbered on first use, from the allocator in
//!   the context's extensions, because the mount's allocator does not exist
//!   when the root is built.
//! * Known gap: the `.jj` entry itself lives in the root's `VirtualDirectory`,
//!   so a `rename` of `.jj` away from the root is not refused (only its
//!   contents are protected). Snapshots must skip the root entry named `.jj`
//!   (package A6).

use std::any::Any;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::FileBackend;
use core_vfs_reimpl::backends::FileDescriptor;
use core_vfs_reimpl::backends::LookupResult;
use core_vfs_reimpl::backends::NewChild;
use core_vfs_reimpl::backends::OpenResult;
use core_vfs_reimpl::backends::OpendirResult;
use core_vfs_reimpl::backends::ReaddirCallback;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::hydrating_directory_backend::HydrateFuture;
use core_vfs_reimpl::hydrating_directory_backend::HydratingDirectoryBackend;
use core_vfs_reimpl::hydrating_directory_backend::Hydrator;
use core_vfs_reimpl::inode_store::InodeAllocator;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenAccessMode;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::virtual_dir::ChildFactory;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

use crate::cas::WorkspaceRef;

/// The reserved name of the marker directory at the mount root.
pub const MARKER_NAME: &str = ".jj";

/// What the marker says: jj-daemon's socket (absolute) and the workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkerConfig {
    pub daemon_socket: PathBuf,
    pub workspace: WorkspaceRef,
}

/// A node of the marker tree, before it has inodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkerNode {
    Directory(Vec<(String, MarkerNode)>),
    File(Vec<u8>),
    Symlink(String),
}

/// The contents of `.jj/working_copy/workspace`.
pub fn workspace_toml(workspace: &WorkspaceRef) -> String {
    format!(
        "repository_id = {}\nworkspace_name = {}\n",
        toml_string(&workspace.repository_id),
        toml_string(&workspace.workspace_name)
    )
}

/// A TOML basic string.
fn toml_string(value: &str) -> String {
    let mut out = String::from('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The marker tree for `config`.
pub fn marker_tree(config: &MarkerConfig) -> Vec<(String, MarkerNode)> {
    let file = |content: &str| MarkerNode::File(content.as_bytes().to_vec());
    vec![
        (
            "working_copy".to_owned(),
            MarkerNode::Directory(vec![
                ("type".to_owned(), file("jj_daemon")),
                (
                    "workspace".to_owned(),
                    file(&workspace_toml(&config.workspace)),
                ),
            ]),
        ),
        (
            "daemon.sock".to_owned(),
            MarkerNode::Symlink(config.daemon_socket.to_string_lossy().into_owned()),
        ),
        (
            "repo".to_owned(),
            MarkerNode::Directory(vec![(
                "store".to_owned(),
                MarkerNode::Directory(vec![("type".to_owned(), file("jj_daemon"))]),
            )]),
        ),
    ]
}

/// The `.jj` directory.
pub fn marker_directory(config: &MarkerConfig) -> MarkerDirectory {
    MarkerDirectory::new(
        marker_tree(config),
        directory_attr(SystemTime::UNIX_EPOCH),
        MarkerHydrator,
    )
}

/// A read-only directory of the marker, hydrated on first use.
pub type MarkerDirectory =
    HydratingDirectoryBackend<Vec<(String, MarkerNode)>, ReadOnlyDirectory, MarkerHydrator>;

fn directory_attr(time: SystemTime) -> BackendAttr {
    BackendAttr {
        atime: time,
        mtime: time,
        ctime: time,
        perm: 0o555,
        kind: FileType::Directory,
        ..BackendAttr::default_for_file()
    }
}

/// The error of every write under `.jj`.
pub fn read_only() -> VfsError {
    VfsError::permission_denied(".jj is read-only").with_errno(libc::EPERM)
}

/// Builds a [`ReadOnlyDirectory`] from the marker tree, numbering the
/// children with the allocator from the context's extensions.
#[derive(Clone, Copy, Debug, Default)]
pub struct MarkerHydrator;

impl Hydrator<Vec<(String, MarkerNode)>, ReadOnlyDirectory> for MarkerHydrator {
    fn hydrate<'a>(
        self,
        context: &'a FsContext<'a>,
        state: Vec<(String, MarkerNode)>,
    ) -> HydrateFuture<'a, ReadOnlyDirectory> {
        Box::pin(async move {
            let allocator = context.extensions.require::<InodeAllocator>()?;
            let time = context.clock.now();
            let mut directory =
                VirtualDirectory::new(directory_attr(time), Arc::new(ReadOnlyFactory));
            for (name, node) in state {
                let (kind, child) = match node {
                    MarkerNode::Directory(entries) => (
                        FileType::Directory,
                        NewChild::Directory(Box::new(MarkerDirectory::new(
                            entries,
                            directory_attr(time),
                            MarkerHydrator,
                        ))),
                    ),
                    MarkerNode::File(content) => (
                        FileType::RegularFile,
                        NewChild::File(Box::new(MarkerFile { content, time })),
                    ),
                    MarkerNode::Symlink(target) => (
                        FileType::Symlink,
                        NewChild::Symlink(Box::new(MarkerSymlink { target, time })),
                    ),
                };
                directory.insert_new_child(
                    OsString::from(name),
                    allocator.next_for_workspace(None),
                    kind,
                    child,
                )?;
            }
            Ok(ReadOnlyDirectory(directory))
        })
    }
}

struct ReadOnlyFactory;

impl ChildFactory for ReadOnlyFactory {
    fn new_file(
        &self,
        _context: &FsContext<'_>,
        _ino: INodeNo,
        _name: &OsStr,
        _kind: FileType,
        _perm: u16,
        _rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        Err(read_only())
    }

    fn new_directory(
        &self,
        _context: &FsContext<'_>,
        _ino: INodeNo,
        _name: &OsStr,
        _perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        Err(read_only())
    }

    fn new_symlink(
        &self,
        _context: &FsContext<'_>,
        _ino: INodeNo,
        _name: &OsStr,
        _target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        Err(read_only())
    }
}

/// A `VirtualDirectory` that refuses every change with `EPERM`.
pub struct ReadOnlyDirectory(VirtualDirectory);

impl DirectoryBackend for ReadOnlyDirectory {
    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool> {
        self.0.is_empty(context)
    }

    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        self.0.lookup(context, name)
    }

    fn find_name_by_inode(&mut self, context: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString> {
        self.0.find_name_by_inode(context, ino)
    }

    fn get_children_count(&mut self, context: &FsContext<'_>) -> VfsResult<u64> {
        self.0.get_children_count(context)
    }

    fn add_child(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
        _ino: INodeNo,
        _kind: FileType,
    ) -> VfsResult<()> {
        Err(read_only())
    }

    fn remove_child(&mut self, _context: &FsContext<'_>, _name: &OsStr) -> VfsResult<INodeNo> {
        Err(read_only())
    }

    fn opendir(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        self.0.opendir(context, flags)
    }

    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        self.0.readdir(context, directory_handle, offset, callback)
    }

    fn mknod(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
        _ino: INodeNo,
        _kind: FileType,
        _perm: u16,
        _rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        Err(read_only())
    }

    fn mkdir(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
        _ino: INodeNo,
        _perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        Err(read_only())
    }

    fn symlink(
        &mut self,
        _context: &FsContext<'_>,
        _name: &OsStr,
        _ino: INodeNo,
        _target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        Err(read_only())
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        self.0.getattr(context)
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(read_only())
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

/// A read-only file with fixed content.
pub struct MarkerFile {
    content: Vec<u8>,
    time: SystemTime,
}

impl FileBackend for MarkerFile {
    fn read(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        offset: i64,
        buffer: &mut [u8],
    ) -> VfsResult<usize> {
        let offset = usize::try_from(offset)
            .map_err(|_| VfsError::invalid_argument("negative read offset"))?;
        let Some(rest) = self.content.get(offset..) else {
            return Ok(0);
        };
        let n = rest.len().min(buffer.len());
        buffer[..n].copy_from_slice(&rest[..n]);
        Ok(n)
    }

    fn write(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _offset: i64,
        _data: &[u8],
    ) -> VfsResult<u32> {
        Err(read_only())
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(BackendAttr {
            size: self.content.len() as u64,
            atime: self.time,
            mtime: self.time,
            ctime: self.time,
            perm: 0o444,
            ..BackendAttr::default_for_file()
        })
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _fh: Option<FileDescriptor>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(read_only())
    }

    fn open(&mut self, _context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpenResult> {
        if flags.access_mode() != OpenAccessMode::ReadOnly || flags.bits() & libc::O_TRUNC != 0 {
            return Err(read_only());
        }
        Ok(OpenResult {
            fd: FileDescriptor::Stateless,
            can_cache: true,
        })
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

/// A read-only symlink.
pub struct MarkerSymlink {
    target: String,
    time: SystemTime,
}

impl SymlinkBackend for MarkerSymlink {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok(OsString::from(&self.target))
    }

    fn getattr(&mut self, _context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(BackendAttr {
            size: self.target.len() as u64,
            atime: self.time,
            mtime: self.time,
            ctime: self.time,
            perm: 0o777,
            kind: FileType::Symlink,
            ..BackendAttr::default_for_file()
        })
    }

    fn setattr(
        &mut self,
        _context: &FsContext<'_>,
        _size: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
        _ctime: Option<SystemTime>,
        _perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Err(read_only())
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}
