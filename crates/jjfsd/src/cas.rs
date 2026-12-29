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

//! The `CasClient` trait (C-B): how jjfsd's backends reach jj-daemon's
//! object store. Owner: the contracts (base stack); change it only through
//! Bogdan.
//!
//! It mirrors the `VfsObjects` service of `jjfsd.v1alpha` one method per
//! RPC, with plain Rust types instead of protobuf messages, so backends never
//! see gRPC. Two implementations exist: the gRPC client in `cas_grpc`
//! (package A4) and the in-memory [`FakeCas`] for unit tests.
//!
//! * **Ids** are opaque byte strings ([`TreeId`], [`FileId`], [`SymlinkId`]).
//!   jjfsd compares them only for equality and prints them as hex in logs.
//! * **Paths** are `repo_path` strings as the proto defines them: `/`-separated
//!   UTF-8 relative to the workspace root, `""` for the root.
//! * **Origin paths on reads.** `read_tree`, `stat_file`, `read_file` and
//!   `read_symlink` take the ORIGIN path of the id: where it appears in the
//!   committed tree it was hydrated from (the `read_tree` path plus the entry
//!   name), not its current path in the mount after a local rename. jjfsd's
//!   directory and file backends record their origin path when they are
//!   hydrated and pass it on every read. Writes take the path at the time of
//!   the snapshot.
//! * **Errors** are core_vfs_reimpl [`VfsError`]s, mapped from gRPC status
//!   codes as the proto documents: every one is errno `EIO`, because jjfsd
//!   reads only objects behind names that exist, and such a name never fails
//!   with `ENOENT`. The kind keeps the cause (`NOT_FOUND` is `DataLoss`,
//!   `INVALID_ARGUMENT` is `Internal`). A client never fails with `NotFound`.
//! * **Async.** Methods are `async`. Backends call them through
//!   `FsContext::block_on` from FUSE threads, never from tokio threads.
//! * **Extensions.** jjfsd registers in core_vfs_reimpl's `Extensions` the
//!   client as `Arc<dyn CasClient>` and the served workspace as a
//!   [`WorkspaceRef`]; backends and hydrators take both with
//!   `context.extensions.require()`. vfs_core adds its `InodeAllocator`.
//! * **Locks.** Calls go to `VfsObjects`, which never takes jj-daemon's
//!   workspace lock, so they are safe while jj-daemon waits for a snapshot.
//!
//! [`FakeCas`]: crate::fake_cas::FakeCas
//! [`VfsError`]: core_vfs_reimpl::error::VfsError

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use tokio::io::AsyncRead;

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
        pub struct $name(Vec<u8>);

        impl $name {
            /// Wraps the raw bytes jj-daemon sent.
            pub fn new(bytes: Vec<u8>) -> Self {
                Self(bytes)
            }

            /// The raw bytes, to send back to jj-daemon.
            pub fn as_bytes(&self) -> &[u8] {
                &self.0
            }

            /// Consumes the id and returns its bytes.
            pub fn into_bytes(self) -> Vec<u8> {
                self.0
            }
        }

        /// Lowercase hex, for logs.
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
            }
        }
    };
}

define_id!(
    /// Id of a tree (a directory's listing).
    TreeId
);
define_id!(
    /// Id of a file's content.
    FileId
);
define_id!(
    /// Id of a symlink's target.
    SymlinkId
);

/// A workspace served by jj-daemon: `<repository_id>/<workspace_name>` on
/// the command line (C-D).
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct WorkspaceRef {
    pub repository_id: String,
    pub workspace_name: String,
}

impl WorkspaceRef {
    pub fn new(repository_id: impl Into<String>, workspace_name: impl Into<String>) -> Self {
        Self {
            repository_id: repository_id.into(),
            workspace_name: workspace_name.into(),
        }
    }
}

impl fmt::Display for WorkspaceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.repository_id, self.workspace_name)
    }
}

/// Parses `<repository_id>/<workspace_name>`: exactly one `/`, with a
/// non-empty part on each side.
/// Contract note: C-D does not say whether either part may contain `/`; we
/// assume neither does.
impl FromStr for WorkspaceRef {
    type Err = VfsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.split_once('/') {
            Some((repository_id, workspace_name))
                if !repository_id.is_empty()
                    && !workspace_name.is_empty()
                    && !workspace_name.contains('/') =>
            {
                Ok(Self::new(repository_id, workspace_name))
            }
            _ => Err(VfsError::invalid_argument(format!(
                "workspace must be <repository_id>/<workspace_name>, got {s:?}"
            ))),
        }
    }
}

/// The server's answer to `Hello`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HelloInfo {
    pub major: u32,
    pub minor: u32,
    pub features: Vec<String>,
}

/// One workspace from `ListWorkspaces`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WorkspaceInfo {
    pub workspace: WorkspaceRef,
    /// Always conflict-free (jj-daemon flattens conflicts).
    pub root_tree_id: TreeId,
    /// Opaque operation id, for logs and staleness checks.
    pub operation_id: Vec<u8>,
}

/// What a tree entry points at.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum TreeEntryKind {
    File {
        file_id: FileId,
        executable: bool,
        /// Absent when jj-daemon does not know it; then call
        /// [`CasClient::stat_file`].
        size: Option<u64>,
    },
    Symlink {
        symlink_id: SymlinkId,
        /// Absent when jj-daemon did not inline it; then call
        /// [`CasClient::read_symlink`].
        target: Option<String>,
    },
    Tree {
        tree_id: TreeId,
    },
}

/// One entry of a tree.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct TreeEntry {
    /// One path component: non-empty UTF-8 without `/`.
    pub name: String,
    pub kind: TreeEntryKind,
}

/// One page of `ReadTree`.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct TreePage {
    /// Sorted by name in byte order, continuing across pages.
    pub entries: Vec<TreeEntry>,
    /// `None` on the last page.
    pub next_page_token: Option<String>,
    /// How many entries the page had besides, of a kind this version does not
    /// know.
    pub skipped: usize,
}

/// The page tokens of one tree listing, and what the protocol promises of its
/// pages. A server that hands out a token twice, or pages without an entry,
/// could keep the reader going for ever, and one whose names go back lists
/// something else than one whole tree. A listing that ends early, with no
/// token for more, can't be told from a whole one.
#[derive(Debug, Default)]
pub(crate) struct PageTokens {
    current: String,
    seen: HashSet<String>,
    /// The last name so far.
    last: Option<String>,
}

/// Why the rest of a listing can't be had. Reads on after "ReadTree of `path`".
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum BadPage {
    /// The server handed out this token before.
    Repeated(String),
    /// A page without entries, not even skipped ones, that is not the last one.
    Empty,
    /// The first name of a page does not sort after the last one before it.
    OutOfOrder { last: String, first: String },
    /// Inside a page, a name does not sort after the one before it.
    Unsorted { name: String, next: String },
}

impl std::fmt::Display for BadPage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Repeated(token) => write!(formatter, "repeated page token {token:?}"),
            Self::Empty => write!(
                formatter,
                "gave a page without entries that is not the last"
            ),
            Self::OutOfOrder { last, first } => {
                write!(formatter, "gave a page with {first:?} first after {last:?}")
            }
            Self::Unsorted { name, next } => {
                write!(formatter, "gave a page with {next:?} right after {name:?}")
            }
        }
    }
}

impl PageTokens {
    /// The token of the page to read, empty for the first one.
    pub(crate) fn current(&self) -> &str {
        &self.current
    }

    /// Goes on from `page`, the one just read. Returns whether
    /// [`Self::current`] names another one.
    pub(crate) fn advance(&mut self, page: &TreePage) -> Result<bool, BadPage> {
        let names = page.entries.iter().map(|entry| &entry.name);
        if let Some((name, next)) = names.clone().zip(names.skip(1)).find(|(a, b)| a >= b) {
            return Err(BadPage::Unsorted {
                name: name.clone(),
                next: next.clone(),
            });
        }
        if let (Some(last), Some(first)) = (&self.last, page.entries.first())
            && first.name <= *last
        {
            return Err(BadPage::OutOfOrder {
                last: last.clone(),
                first: first.name.clone(),
            });
        }
        let Some(next) = page
            .next_page_token
            .as_ref()
            .filter(|next| !next.is_empty())
        else {
            return Ok(false);
        };
        if !self.seen.insert(next.clone()) {
            return Err(BadPage::Repeated(next.clone()));
        }
        match page.entries.last() {
            Some(last) => self.last = Some(last.name.clone()),
            None if page.skipped > 0 => {}
            None => return Err(BadPage::Empty),
        }
        self.current = next.clone();
        Ok(true)
    }
}

/// jj-daemon's object store as jjfsd sees it. One method per `VfsObjects`
/// RPC; see the proto for the full semantics.
#[async_trait]
pub trait CasClient: Send + Sync {
    /// Negotiates the protocol. Fails with `FailedPrecondition` if the major
    /// versions differ.
    async fn hello(&self) -> VfsResult<HelloInfo>;

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>>;

    /// `workspace`, if jj-daemon serves it. Unlike `list_workspaces`, a
    /// jj-daemon that knows the request's filter loads no other workspace.
    async fn workspace_info(&self, workspace: &WorkspaceRef) -> VfsResult<Option<WorkspaceInfo>> {
        Ok(self
            .list_workspaces()
            .await?
            .into_iter()
            .find(|info| info.workspace == *workspace))
    }

    /// One page of `tree_id`'s entries. `page_token` is `""` for the first
    /// page; `page_size` 0 lets the server choose. Unknown tree: `DataLoss`.
    /// Unknown token: `Internal`. Both are errno `EIO`.
    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage>;

    /// The file's size in bytes.
    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64>;

    /// `min(length, size - offset)` bytes from `offset`; `length` `None`
    /// reads to the end. Empty at or past the end of the file.
    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>>;

    /// [`Self::read_file`] of a file of `size` bytes, when known: a client
    /// may give the whole fetch a deadline that grows with it.
    async fn read_file_sized(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
        size: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let _ = size;
        self.read_file(workspace, repo_path, file_id, offset, length)
            .await
    }

    /// Stores everything `content` yields and returns its id. The same bytes
    /// always get the same id. Implementations stream in chunks of at most
    /// `jjfsd_proto::MAX_CHUNK_BYTES`. `length`, when known, is the number of
    /// bytes `content` yields; content that yields more or fewer fails the
    /// call without an id, and a store that checks the length keeps nothing
    /// of it. `None` uploads whatever `content` yields.
    async fn write_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        length: Option<u64>,
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId>;

    /// An open, read-only descriptor of the file's content from jj-daemon's
    /// cache, over the content socket (see the proto), or `None` when there
    /// is none for this file: then read it with [`Self::read_file`]. An
    /// error when jj-daemon could not fetch the content: the read fails,
    /// without a second wait through `read_file`. `size` is the file's size,
    /// which sets the deadline of the whole handoff. Not an RPC of
    /// `VfsObjects`; implementations without a content socket keep the
    /// default.
    async fn open_content(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        size: u64,
    ) -> VfsResult<Option<std::fs::File>> {
        let _ = (workspace, repo_path, file_id, size);
        Ok(None)
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        symlink_id: &SymlinkId,
    ) -> VfsResult<String>;

    /// Stores a symlink target and returns its id; stable like `write_file`.
    async fn write_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        target: &str,
    ) -> VfsResult<SymlinkId>;
}
