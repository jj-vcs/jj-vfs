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

//! `FakeCas`: an in-memory [`CasClient`] for unit tests only (C-B). Owner:
//! the contracts (base stack).
//!
//! It behaves like `VfsObjects` as the proto describes it: trees list their
//! entries sorted by name and page through them, file reads honour offset
//! and length, and writes return ids that depend only on the content. Ids
//! are numbered per kind in insertion order, prefixed with a kind byte, so
//! ids of different kinds never collide. It also counts and logs calls per
//! RPC, with their workspace and path, so tests can assert that an operation
//! made no call (for example, that `stat` reads no file content) or which
//! origin path it read, and it can fail one RPC on demand
//! ([`FakeCas::inject_error`]) or hold the `ReadFile` or `open_content` calls
//! of one path until a test lets them go ([`FakeCas::hold_read_file`],
//! [`FakeCas::hold_open_content`]).
//!
//! Workspace and path arguments are logged but do not change the result, as
//! with a content store. It fails as the gRPC client does for the status
//! jj-daemon would send ([`status_to_vfs_error`]): an unknown id is
//! `DataLoss`, a bad page token or a write of the wrong length `Internal`,
//! all errno `EIO`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;

use async_trait::async_trait;
use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsResult;
use jjfsd_proto::PROTOCOL_VERSION;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt as _;

use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::HelloInfo;
use crate::cas::SymlinkId;
use crate::cas::TreeEntry;
use crate::cas::TreeId;
use crate::cas::TreePage;
use crate::cas::WorkspaceInfo;
use crate::cas::WorkspaceRef;
use crate::cas_grpc::status_to_vfs_error;

const FILE_TAG: u8 = b'f';
const SYMLINK_TAG: u8 = b's';
const TREE_TAG: u8 = b't';

/// One `VfsObjects` RPC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rpc {
    Hello,
    ListWorkspaces,
    ReadTree,
    StatFile,
    ReadFile,
    WriteFile,
    ReadSymlink,
    WriteSymlink,
    /// A handoff on the content socket; only with [`FakeCas::serve_content`].
    OpenContent,
}

/// One logged call. `workspace` and `repo_path` are `None` for RPCs that
/// take none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallRecord {
    pub rpc: Rpc,
    pub workspace: Option<WorkspaceRef>,
    pub repo_path: Option<String>,
}

/// The number of calls made to each RPC since the `FakeCas` was created.
/// Fixture inserts are not counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallCounts {
    pub hello: u64,
    pub list_workspaces: u64,
    pub read_tree: u64,
    pub stat_file: u64,
    pub read_file: u64,
    pub write_file: u64,
    pub read_symlink: u64,
    pub write_symlink: u64,
    pub open_content: u64,
    /// Bytes all `ReadFile` calls returned; not a call, so not in `total`.
    pub read_file_bytes: u64,
}

impl CallCounts {
    pub fn total(&self) -> u64 {
        self.hello
            + self.list_workspaces
            + self.read_tree
            + self.stat_file
            + self.read_file
            + self.write_file
            + self.read_symlink
            + self.write_symlink
            + self.open_content
    }
}

/// Content-addressed objects of one kind: content to id and back.
struct Objects<T> {
    tag: u8,
    by_content: HashMap<T, Vec<u8>>,
    by_id: HashMap<Vec<u8>, T>,
}

impl<T: Clone + Eq + std::hash::Hash> Objects<T> {
    fn new(tag: u8) -> Self {
        Self {
            tag,
            by_content: HashMap::new(),
            by_id: HashMap::new(),
        }
    }

    fn insert(&mut self, content: T) -> Vec<u8> {
        if let Some(id) = self.by_content.get(&content) {
            return id.clone();
        }
        let mut id = vec![self.tag];
        id.extend_from_slice(&(self.by_id.len() as u64).to_be_bytes());
        self.by_content.insert(content.clone(), id.clone());
        self.by_id.insert(id.clone(), content);
        id
    }

    fn get(&self, id: &[u8], what: &str) -> VfsResult<&T> {
        self.by_id.get(id).ok_or_else(|| {
            status_to_vfs_error(&tonic::Status::not_found(format!(
                "{what} {} not found",
                hex(id)
            )))
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

struct State {
    files: Objects<Vec<u8>>,
    symlinks: Objects<String>,
    trees: Objects<Vec<TreeEntry>>,
    workspaces: Vec<WorkspaceInfo>,
    calls: CallCounts,
    log: Vec<CallRecord>,
    errors: HashMap<Rpc, VfsError>,
    /// How long each `ReadTree` takes.
    read_tree_delay: Duration,
    /// Errors injected for calls at one repo path only.
    path_errors: HashMap<(Rpc, String), VfsError>,
    /// The repo path whose tree is cut off by a repeated page token.
    repeat_page_token: Option<String>,
    /// The repo path whose page tokens go round in a circle, and how many
    /// pages of it were asked for.
    page_cycle: Option<(String, usize)>,
    /// The repo path whose pages break a rule of the protocol, and which.
    broken_pages: Option<(String, BrokenPages)>,
    /// The most bytes one `ReadFile` returns, to fake a short reply.
    read_file_cap: Option<u64>,
    /// Bytes added to every `ReadFile` reply, past what was asked for, to
    /// fake a reply that is too long.
    read_file_extra: Vec<u8>,
    /// `(offset, length)` of every answered `ReadFile`, in order.
    read_ranges: Vec<(u64, Option<u64>)>,
    /// The file size every `read_file_sized` was given, in order.
    read_sizes: Vec<Option<u64>>,
    /// What `open_content` answers for a file's content, if set.
    serve_content: Option<ServeContent>,
    /// Gates that hold the `ReadFile` calls of a repo path.
    read_gates: HashMap<String, ReadGate>,
    /// Gates that hold the `open_content` calls of a repo path.
    content_gates: HashMap<String, ReadGate>,
}

/// Holds calls until opened; see [`FakeCas::hold_read_file`].
#[derive(Clone, Default)]
pub struct ReadGate(Arc<(Mutex<GateState>, Condvar)>);

#[derive(Default)]
struct GateState {
    held: usize,
    open: bool,
    /// A held call stopped waiting before the gate opened.
    expired: bool,
}

/// How long a held call waits, so a broken test ends instead of hanging.
const GATE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long [`ReadGate::wait_held`] waits: shorter than [`GATE_TIMEOUT`], so
/// no held call has expired when it returns.
const OBSERVE_TIMEOUT: Duration = Duration::from_secs(5);

impl ReadGate {
    /// Whether `n` calls arrived at the gate (held or let through) within
    /// 5 s.
    pub fn wait_held(&self, n: usize) -> bool {
        let (state, changed) = &*self.0;
        let state = state.lock().unwrap();
        let (state, _) = changed
            .wait_timeout_while(state, OBSERVE_TIMEOUT, |state| state.held < n)
            .unwrap();
        state.held >= n
    }

    /// Lets every held and later call go. Panics if a held call already
    /// stopped waiting (10 s), which means the test did not hold it.
    pub fn open(&self) {
        let (state, changed) = &*self.0;
        let mut state = state.lock().unwrap();
        state.open = true;
        changed.notify_all();
        assert!(!state.expired, "a held call stopped waiting at the gate");
    }

    /// Counts a call and blocks its thread until the gate opens, at most
    /// 10 s.
    fn pass(&self) {
        let (state, changed) = &*self.0;
        let mut state = state.lock().unwrap();
        state.held += 1;
        changed.notify_all();
        let (mut state, _) = changed
            .wait_timeout_while(state, GATE_TIMEOUT, |state| !state.open)
            .unwrap();
        state.expired |= !state.open;
    }
}

/// See [`FakeCas::serve_content`].
pub type ServeContent = Box<dyn Fn(&[u8]) -> Option<std::fs::File> + Send + Sync>;

/// In-memory content store implementing [`CasClient`].
pub struct FakeCas {
    state: Mutex<State>,
}

impl Default for FakeCas {
    fn default() -> Self {
        Self::new()
    }
}

/// How the pages of [`FakeCas::break_pages_at`] break the protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrokenPages {
    /// The second page has no entries, and there is a third.
    Empty,
    /// The first page has all entries but the first, which comes after them.
    OutOfOrder,
}

impl BrokenPages {
    /// The page `token` of a tree with `entries`.
    fn page(self, entries: &[TreeEntry], token: &str) -> TreePage {
        let split = entries.len().min(1);
        let (first, rest) = entries.split_at(split);
        let (page, next) = match (self, token) {
            (Self::Empty, "") => (first, Some("empty")),
            (Self::Empty, "empty") => (&[][..], Some("rest")),
            (Self::OutOfOrder, "") => (rest, Some("rest")),
            (Self::Empty, _) => (rest, None),
            (Self::OutOfOrder, _) => (first, None),
        };
        TreePage {
            entries: page.to_vec(),
            next_page_token: next.map(str::to_owned),
            skipped: 0,
        }
    }
}

impl FakeCas {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                files: Objects::new(FILE_TAG),
                symlinks: Objects::new(SYMLINK_TAG),
                trees: Objects::new(TREE_TAG),
                workspaces: Vec::new(),
                calls: CallCounts::default(),
                log: Vec::new(),
                errors: HashMap::new(),
                read_tree_delay: Duration::ZERO,
                path_errors: HashMap::new(),
                repeat_page_token: None,
                page_cycle: None,
                broken_pages: None,
                read_file_cap: None,
                read_file_extra: Vec::new(),
                read_ranges: Vec::new(),
                read_sizes: Vec::new(),
                serve_content: None,
                read_gates: HashMap::new(),
                content_gates: HashMap::new(),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // A panicking test thread must not hide the state from the others.
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Stores file content without counting a call.
    pub fn insert_file(&self, content: &[u8]) -> FileId {
        FileId::new(self.state().files.insert(content.to_vec()))
    }

    /// Stores a symlink target without counting a call.
    pub fn insert_symlink(&self, target: &str) -> SymlinkId {
        SymlinkId::new(self.state().symlinks.insert(target.to_owned()))
    }

    /// Stores a tree, sorting its entries by name. Entries must have
    /// distinct names.
    pub fn insert_tree(&self, mut entries: Vec<TreeEntry>) -> TreeId {
        entries.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        TreeId::new(self.state().trees.insert(entries))
    }

    /// Adds a workspace for `list_workspaces`.
    pub fn add_workspace(
        &self,
        workspace: WorkspaceRef,
        root_tree_id: TreeId,
        operation_id: Vec<u8>,
    ) {
        self.state().workspaces.push(WorkspaceInfo {
            workspace,
            root_tree_id,
            operation_id,
        });
    }

    /// Calls made so far.
    pub fn calls(&self) -> CallCounts {
        self.state().calls
    }

    /// Every call made so far, in order, including failed ones.
    pub fn call_log(&self) -> Vec<CallRecord> {
        self.state().log.clone()
    }

    /// `(offset, length)` of every `ReadFile` answered so far, in order.
    pub fn read_ranges(&self) -> Vec<(u64, Option<u64>)> {
        self.state().read_ranges.clone()
    }

    /// The file size each `read_file_sized` call was given, in order.
    pub fn read_sizes(&self) -> Vec<Option<u64>> {
        self.state().read_sizes.clone()
    }

    /// Makes every later `ReadFile` return at most `cap` bytes, fewer than
    /// asked for if need be, as a broken daemon might; `None` stops it.
    pub fn cap_read_file(&self, cap: Option<u64>) {
        self.state().read_file_cap = cap;
    }

    /// Makes every later `ReadFile` reply end with `extra`, more than asked
    /// for, as a broken daemon might; an empty `extra` stops it.
    pub fn extend_read_file(&self, extra: &[u8]) {
        self.state().read_file_extra = extra.to_vec();
    }

    /// Makes `open_content` count and log its calls, and answer what `serve`
    /// returns for the file's content. Without it, `open_content` answers
    /// `None` and is not counted, as a jj-daemon without a content socket.
    pub fn serve_content(&self, serve: ServeContent) {
        self.state().serve_content = Some(serve);
    }

    /// Holds every later `ReadFile` at `repo_path` until the returned gate
    /// opens (at most 10 s). The call blocks the thread that waits on it, as
    /// jjfsd's `FsContext::block_on` does: no runtime thread is used.
    pub fn hold_read_file(&self, repo_path: &str) -> ReadGate {
        let gate = ReadGate::default();
        self.state()
            .read_gates
            .insert(repo_path.to_owned(), gate.clone());
        gate
    }

    /// Holds every later `open_content` at `repo_path` that
    /// [`Self::serve_content`] answers until the returned gate opens, as
    /// [`Self::hold_read_file`] does.
    pub fn hold_open_content(&self, repo_path: &str) -> ReadGate {
        let gate = ReadGate::default();
        self.state()
            .content_gates
            .insert(repo_path.to_owned(), gate.clone());
        gate
    }

    /// Fakes a broken server: every later `ReadTree` at `repo_path` answers
    /// one entry a page and, for the second page, hands back the token it was
    /// given, so the rest of the tree can't be had. `None` ends it.
    pub fn repeat_page_token_at(&self, repo_path: Option<&str>) {
        self.state().repeat_page_token = repo_path.map(str::to_owned);
    }

    /// Fakes a broken server: every later `ReadTree` at `repo_path` answers
    /// in pages that break the rule `broken`, and that end. Every entry comes,
    /// so a reader that does not look has a whole listing. `None` ends it.
    pub fn break_pages_at(&self, repo_path: Option<&str>, broken: BrokenPages) {
        self.state().broken_pages = repo_path.map(|path| (path.to_owned(), broken));
    }

    /// Fakes a broken server: the next-page tokens of every later `ReadTree`
    /// at `repo_path` go 1, 2, 1, 2 and so on, one entry a page. After 100
    /// pages the call fails, so a test of a reader that goes round ends.
    /// `None` ends it. Returns how many pages were read since the last call.
    pub fn cycle_page_tokens_at(&self, repo_path: Option<&str>) -> usize {
        let cycle = repo_path.map(|path| (path.to_owned(), 0));
        let old = std::mem::replace(&mut self.state().page_cycle, cycle);
        old.map_or(0, |(_, pages)| pages)
    }

    /// Makes every later call to `rpc` fail with `error` (still counted and
    /// logged) until [`Self::clear_error`].
    pub fn inject_error(&self, rpc: Rpc, error: VfsError) {
        self.state().errors.insert(rpc, error);
    }

    /// Makes every later `ReadTree` take `delay`, also if it fails then.
    pub fn delay_read_tree(&self, delay: Duration) {
        self.state().read_tree_delay = delay;
    }

    /// Stops failing `rpc`, at every path.
    pub fn clear_error(&self, rpc: Rpc) {
        let mut state = self.state();
        state.errors.remove(&rpc);
        state.path_errors.retain(|(failing, _), _| *failing != rpc);
    }

    /// Like [`Self::inject_error`], for the calls at `repo_path` only.
    pub fn inject_error_at(&self, rpc: Rpc, repo_path: &str, error: VfsError) {
        self.state()
            .path_errors
            .insert((rpc, repo_path.to_owned()), error);
    }

    /// Counts and logs a call, then fails it if an error is injected.
    fn begin(
        &self,
        rpc: Rpc,
        workspace: Option<&WorkspaceRef>,
        repo_path: Option<&str>,
    ) -> VfsResult<MutexGuard<'_, State>> {
        let mut state = self.state();
        let calls = &mut state.calls;
        *match rpc {
            Rpc::Hello => &mut calls.hello,
            Rpc::ListWorkspaces => &mut calls.list_workspaces,
            Rpc::ReadTree => &mut calls.read_tree,
            Rpc::StatFile => &mut calls.stat_file,
            Rpc::ReadFile => &mut calls.read_file,
            Rpc::WriteFile => &mut calls.write_file,
            Rpc::ReadSymlink => &mut calls.read_symlink,
            Rpc::WriteSymlink => &mut calls.write_symlink,
            Rpc::OpenContent => &mut calls.open_content,
        } += 1;
        state.log.push(CallRecord {
            rpc,
            workspace: workspace.cloned(),
            repo_path: repo_path.map(str::to_owned),
        });
        let at_path = repo_path.and_then(|path| state.path_errors.get(&(rpc, path.to_owned())));
        match state.errors.get(&rpc).or(at_path) {
            Some(error) => Err(error.clone()),
            None => Ok(state),
        }
    }
}

#[async_trait]
impl CasClient for FakeCas {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        drop(self.begin(Rpc::Hello, None, None)?);
        Ok(HelloInfo {
            major: PROTOCOL_VERSION.major,
            minor: PROTOCOL_VERSION.minor,
            features: Vec::new(),
        })
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        let state = self.begin(Rpc::ListWorkspaces, None, None)?;
        Ok(state.workspaces.clone())
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage> {
        let delay = self.state().read_tree_delay;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        let mut state = self.begin(Rpc::ReadTree, Some(workspace), Some(repo_path))?;
        let mut cycles = false;
        if let Some((path, pages)) = &mut state.page_cycle
            && path == repo_path
        {
            *pages += 1;
            if *pages > 100 {
                return Err(VfsError::eio("the reader goes round in the page tokens"));
            }
            cycles = true;
        }
        let entries = state.trees.get(tree_id.as_bytes(), "tree")?;
        if let Some((path, broken)) = &state.broken_pages
            && path == repo_path
        {
            return Ok(broken.page(entries, page_token));
        }
        // The token is the index of the first entry of the page.
        let start = if page_token.is_empty() {
            0
        } else {
            match page_token.parse::<usize>() {
                Ok(start) if start <= entries.len() => start,
                _ => {
                    return Err(status_to_vfs_error(&tonic::Status::invalid_argument(
                        format!("invalid page token {page_token:?}"),
                    )));
                }
            }
        };
        if cycles {
            return Ok(TreePage {
                entries: entries.iter().skip(start).take(1).cloned().collect(),
                next_page_token: Some(if start == 1 { "2" } else { "1" }.to_owned()),
                skipped: 0,
            });
        }
        if state.repeat_page_token.as_deref() == Some(repo_path) {
            return Ok(TreePage {
                entries: entries.iter().skip(start).take(1).cloned().collect(),
                next_page_token: Some("1".to_owned()),
                skipped: 0,
            });
        }
        let end = if page_size == 0 {
            entries.len()
        } else {
            entries.len().min(start + page_size as usize)
        };
        Ok(TreePage {
            entries: entries[start..end].to_vec(),
            next_page_token: (end < entries.len()).then(|| end.to_string()),
            skipped: 0,
        })
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64> {
        let state = self.begin(Rpc::StatFile, Some(workspace), Some(repo_path))?;
        Ok(state.files.get(file_id.as_bytes(), "file")?.len() as u64)
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let gate = self.state().read_gates.get(repo_path).cloned();
        if let Some(gate) = gate {
            gate.pass();
        }
        let mut state = self.begin(Rpc::ReadFile, Some(workspace), Some(repo_path))?;
        let content = state.files.get(file_id.as_bytes(), "file")?;
        let size = content.len() as u64;
        let start = offset.min(size);
        let end = match length {
            Some(length) => start.saturating_add(length).min(size),
            None => size,
        };
        let end = match state.read_file_cap {
            Some(cap) => end.min(start.saturating_add(cap)),
            None => end,
        };
        // Both bounds are at most the length of an in-memory buffer.
        let mut bytes = content[start as usize..end as usize].to_vec();
        bytes.extend_from_slice(&state.read_file_extra);
        state.calls.read_file_bytes += bytes.len() as u64;
        state.read_ranges.push((offset, length));
        Ok(bytes)
    }

    async fn read_file_sized(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
        size: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        self.state().read_sizes.push(size);
        self.read_file(workspace, repo_path, file_id, offset, length)
            .await
    }

    async fn open_content(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        _size: u64,
    ) -> VfsResult<Option<std::fs::File>> {
        if self.state().serve_content.is_none() {
            return Ok(None);
        }
        let gate = self.state().content_gates.get(repo_path).cloned();
        if let Some(gate) = gate {
            gate.pass();
        }
        // An injected error stands for content jj-daemon could not fetch.
        let state = self.begin(Rpc::OpenContent, Some(workspace), Some(repo_path))?;
        let Ok(content) = state.files.get(file_id.as_bytes(), "file") else {
            return Ok(None);
        };
        Ok(state
            .serve_content
            .as_ref()
            .and_then(|serve| serve(content)))
    }

    async fn write_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        length: Option<u64>,
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        // Release the lock before reading: `content` may be slow.
        drop(self.begin(Rpc::WriteFile, Some(workspace), Some(repo_path))?);
        let mut bytes = Vec::new();
        content.read_to_end(&mut bytes).await?;
        // Like jj-daemon, refuse content whose length differs from the
        // announced one.
        if let Some(length) = length
            && length != bytes.len() as u64
        {
            return Err(status_to_vfs_error(&tonic::Status::invalid_argument(
                format!(
                    "write_file announced {length} bytes but carried {}",
                    bytes.len()
                ),
            )));
        }
        Ok(FileId::new(self.state().files.insert(bytes)))
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        symlink_id: &SymlinkId,
    ) -> VfsResult<String> {
        let state = self.begin(Rpc::ReadSymlink, Some(workspace), Some(repo_path))?;
        Ok(state
            .symlinks
            .get(symlink_id.as_bytes(), "symlink")?
            .clone())
    }

    async fn write_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        target: &str,
    ) -> VfsResult<SymlinkId> {
        let mut state = self.begin(Rpc::WriteSymlink, Some(workspace), Some(repo_path))?;
        Ok(SymlinkId::new(state.symlinks.insert(target.to_owned())))
    }
}
