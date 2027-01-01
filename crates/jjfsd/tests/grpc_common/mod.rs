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

//! An in-process fake jj-daemon for the `grpc_*` tests: `VfsObjects` and
//! `VfsControl` over a Unix socket in a temporary directory. Shared only
//! between package A4's own test files.

#![allow(dead_code)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::Stream;
use futures::StreamExt as _;
use jjfsd_proto::MAX_CHUNK_BYTES;
use jjfsd_proto::v1alpha::ControlFromDaemon;
use jjfsd_proto::v1alpha::ControlFromJjfsd;
use jjfsd_proto::v1alpha::HelloRequest;
use jjfsd_proto::v1alpha::HelloResponse;
use jjfsd_proto::v1alpha::ListWorkspacesRequest;
use jjfsd_proto::v1alpha::ListWorkspacesResponse;
use jjfsd_proto::v1alpha::ProtocolVersion;
use jjfsd_proto::v1alpha::ReadFileRequest;
use jjfsd_proto::v1alpha::ReadFileResponse;
use jjfsd_proto::v1alpha::ReadSymlinkRequest;
use jjfsd_proto::v1alpha::ReadSymlinkResponse;
use jjfsd_proto::v1alpha::ReadTreeRequest;
use jjfsd_proto::v1alpha::ReadTreeResponse;
use jjfsd_proto::v1alpha::StatFileRequest;
use jjfsd_proto::v1alpha::StatFileResponse;
use jjfsd_proto::v1alpha::TreeEntry;
use jjfsd_proto::v1alpha::WorkspaceInfo;
use jjfsd_proto::v1alpha::WriteFileRequest;
use jjfsd_proto::v1alpha::WriteFileResponse;
use jjfsd_proto::v1alpha::WriteSymlinkRequest;
use jjfsd_proto::v1alpha::WriteSymlinkResponse;
use jjfsd_proto::v1alpha::control_from_daemon::Msg as ToClient;
use jjfsd_proto::v1alpha::tree_entry;
use jjfsd_proto::v1alpha::vfs_control_server::VfsControl;
use jjfsd_proto::v1alpha::vfs_control_server::VfsControlServer;
use jjfsd_proto::v1alpha::vfs_objects_server::VfsObjects;
use jjfsd_proto::v1alpha::vfs_objects_server::VfsObjectsServer;
use jjfsd_proto::v1alpha::write_file_request::Msg;
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::Code;
use tonic::Request;
use tonic::Response;
use tonic::Status;
use tonic::Streaming;

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

/// Size of the `ReadFile` chunks the fake sends, small enough that tests see
/// several.
pub const FAKE_READ_CHUNK: usize = 1000;

/// One `Control` stream as the fake daemon sees it.
pub struct Session {
    /// Messages the client sent.
    pub from_client: mpsc::UnboundedReceiver<ControlFromJjfsd>,
    /// Messages to the client; dropping it ends the stream cleanly, sending an
    /// `Err` breaks it.
    pub to_client: mpsc::UnboundedSender<Result<ControlFromDaemon, Status>>,
}

impl Session {
    /// The next message from the client, failing the test after 5 s.
    pub async fn next(&mut self) -> ControlFromJjfsd {
        self.next_within(Duration::from_secs(5)).await
    }

    /// Like [`Session::next`], failing after `limit`: for callers that run
    /// under load and need more than 5 s.
    pub async fn next_within(&mut self, limit: Duration) -> ControlFromJjfsd {
        tokio::time::timeout(limit, self.from_client.recv())
            .await
            .expect("timed out waiting for a client message")
            .expect("client stream ended")
    }

    /// Whether the client sends nothing for a while.
    pub async fn silent_for(&mut self, duration: Duration) -> bool {
        tokio::time::timeout(duration, self.from_client.recv())
            .await
            .is_err()
    }

    pub fn send(&self, message: ControlFromDaemon) {
        self.to_client.send(Ok(message)).unwrap();
    }

    pub fn break_stream(&self) {
        self.to_client
            .send(Err(Status::unavailable("connection reset")))
            .unwrap();
    }
}

/// What the fake sends in reply to a `ControlAttach`, before anything else.
#[derive(Clone, Debug)]
pub enum SettingsReply {
    /// This `Settings` message.
    Settings(jjfsd_proto::v1alpha::Settings),
    /// Nothing: jj-daemon that never answers the attach.
    Never,
    /// Good settings with no excludes, once the test calls `notify_one`.
    Held(Arc<tokio::sync::Notify>),
    /// A `SnapshotRequest` first, as a jj-daemon that breaks the protocol.
    SnapshotFirst,
}

impl SettingsReply {
    /// Good settings: the jj-lib version of the jjfsd these tests are built
    /// with, these excludes.
    pub fn good(excludes: &[(&str, &str)]) -> Self {
        Self::good_for(jjfsd::settings::JJ_LIB_VERSION, excludes)
    }

    /// Good settings for a jjfsd that links jj-lib `version`.
    pub fn good_for(version: &str, excludes: &[(&str, &str)]) -> Self {
        Self::Settings(jjfsd_proto::v1alpha::Settings {
            excludes: excludes
                .iter()
                .map(|(origin, content)| jjfsd_proto::v1alpha::IgnoreFile {
                    origin: (*origin).to_owned(),
                    content: content.as_bytes().to_vec(),
                })
                .collect(),
            jj_lib_version: version.to_owned(),
        })
    }

    /// Settings that name another jj-lib version.
    pub fn version(version: &str) -> Self {
        Self::Settings(jjfsd_proto::v1alpha::Settings {
            excludes: vec![],
            jj_lib_version: version.to_owned(),
        })
    }
}

type Release = tokio::sync::oneshot::Sender<()>;

/// Which request a [`ReplyGate`] holds.
#[derive(Debug)]
pub enum Hold {
    /// The next one, whatever it asks for.
    Next,
    /// The next one with this `repo_path`.
    Path(String),
    /// The next one for this object: a tree id, or the id of a written file.
    Id(Vec<u8>),
}

/// Hold one RPC until the test drops its release handle.
#[derive(Default)]
pub struct ReplyGate(Mutex<Option<(Hold, std::sync::mpsc::Sender<Release>)>>);

impl ReplyGate {
    pub fn arm(&self) -> std::sync::mpsc::Receiver<Release> {
        self.arm_for(Hold::Next)
    }

    /// Holds the next request `hold` describes; others pass meanwhile.
    pub fn arm_for(&self, hold: Hold) -> std::sync::mpsc::Receiver<Release> {
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(self.0.lock().unwrap().replace((hold, tx)).is_none());
        rx
    }

    async fn pause(&self, path: &str, id: &[u8]) {
        let pending = self.0.lock().unwrap().take_if(|(hold, _)| match hold {
            Hold::Next => true,
            Hold::Path(wanted) => wanted == path,
            Hold::Id(wanted) => wanted == id,
        });
        if let Some((_, tx)) = pending {
            let (release, wait) = tokio::sync::oneshot::channel();
            if tx.send(release).is_ok() {
                let _ = wait.await;
            }
        }
    }
}

/// What one `ReadFile` asked for.
pub struct FileRead {
    pub path: String,
    pub id: Vec<u8>,
    pub offset: u64,
    pub length: Option<u64>,
}

/// Everything the fake serves and records.
#[derive(Default)]
pub struct Fake {
    pub write_reply: ReplyGate,
    pub tree_reply: ReplyGate,
    /// The replies to the next attaches, one per attach in order; once empty,
    /// good settings with no excludes.
    pub settings_replies: Mutex<std::collections::VecDeque<SettingsReply>>,
    /// The reply to every attach once `settings_replies` is empty; good
    /// settings with no excludes when `None`. A test that wants a state to last
    /// (a version mismatch that jjfsd must not leave by asking again) sets it.
    pub settings_default: Mutex<Option<SettingsReply>>,
    /// The number of attaches the fake has answered with a reply.
    pub attaches_answered: AtomicUsize,
    /// The major version `Hello` answers with; 0 means the real one.
    pub hello_major: Mutex<u32>,
    /// The number of `Hello` calls so far.
    pub hello_calls: AtomicUsize,
    /// Makes `Hello` fail with this status.
    pub hello_status: Mutex<Option<Code>>,
    pub workspaces: Mutex<Vec<WorkspaceInfo>>,
    pub trees: Mutex<HashMap<Vec<u8>, Vec<TreeEntry>>>,
    pub files: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
    pub symlinks: Mutex<HashMap<Vec<u8>, String>>,
    /// Makes `StatFile` fail with this status.
    pub stat_status: Mutex<Option<Code>>,
    /// Makes `ReadTree` fail with this status.
    pub read_tree_status: Mutex<Option<Code>>,
    /// The most entries `ReadTree` sends in a page, whatever size was asked
    /// for. The tokens of such pages are good for their tree alone.
    pub read_tree_page: Mutex<Option<usize>>,
    /// Makes `ReadTree` answer a page that was asked for with a token with
    /// that same token, unless it is the last one.
    pub repeat_page_token: Mutex<bool>,
    /// `ReadTree` sends the targets of symlinks along.
    pub inline_targets: Mutex<bool>,
    /// Makes `ReadFile` fail with this status.
    pub read_file_status: Mutex<Option<Code>>,
    /// Each `ReadFile`.
    pub files_read: Mutex<Vec<FileRead>>,
    /// Makes `ReadSymlink` fail with this status.
    pub read_symlink_status: Mutex<Option<Code>>,
    /// Makes every `WriteFile` fail with this status, right after its header.
    pub write_status: Mutex<Option<Code>>,
    /// Makes `ReadSymlink` never answer.
    pub hang_read_symlink: Mutex<bool>,
    /// The sizes of the data messages of every completed `WriteFile`.
    pub write_chunks: Mutex<Vec<Vec<usize>>>,
    /// The header's `length` of every `WriteFile`, in arrival order.
    pub write_lengths: Mutex<Vec<Option<u64>>>,
    /// The data bytes each `WriteFile` stream carried when it ended, however
    /// the call then answered, in the order the streams ended.
    pub write_stream_ends: Mutex<Vec<usize>>,
    /// The number of `WriteFile` calls the server has started and finished
    /// handling, and a notification each time one finishes.
    pub writes_started: AtomicUsize,
    pub writes_finished: AtomicUsize,
    pub write_finished: tokio::sync::Notify,
    /// `repo_path` and workspace of each request: "<rpc> <repo>/<ws> <path>".
    pub seen: Mutex<Vec<String>>,
    /// The `traceparent` header of each `StatFile` and `WriteFile`, if any:
    /// "<rpc> <traceparent>".
    pub traceparents: Mutex<Vec<String>>,
    /// Makes the next `Control` call fail with this status.
    pub control_status: Mutex<Option<Code>>,
    /// Makes every `Control` call fail with this status.
    pub control_fail: Mutex<Option<Code>>,
    /// Every `Control` call, refused or hung ones too.
    pub control_calls: AtomicUsize,
    /// When each `Hello` and `Control` call arrived, hung ones too, on the
    /// clock of the runtime that serves the fake.
    pub hello_times: Mutex<Vec<tokio::time::Instant>>,
    pub control_times: Mutex<Vec<tokio::time::Instant>>,
    /// Delay before every `Control` answer, as when jj-daemon reconciles a
    /// re-attach.
    pub control_delay: Mutex<Duration>,
    /// How long it leaves the first message of a `Control` stream unread.
    pub attach_delay: Mutex<Duration>,
    /// Delay before every `Hello` answer.
    pub hello_delay: Mutex<Duration>,
    /// Makes `Hello` never answer.
    pub hello_hang: Mutex<bool>,
    /// Makes `Control` calls never answer.
    pub control_hang: Mutex<bool>,
    /// Delay before every `ReadTree` answer.
    pub read_tree_delay: Mutex<Duration>,
    /// Delay before each `ReadFile` chunk.
    pub read_delay: Mutex<Duration>,
    /// `ReadFile` answers the call, sends this many chunks and then stalls. 0
    /// stalls before the first one: the call has its answer, and no data.
    pub read_stall_after: Mutex<Option<usize>>,
    /// `ReadFile` chunk size instead of `FAKE_READ_CHUNK`.
    pub read_chunk: Mutex<Option<usize>>,
    /// `ReadFile` sends this many empty chunks before the data, as jj-daemon
    /// does while it waits for a download.
    pub read_empty_chunks: Mutex<usize>,
    /// `ReadFile` sends everything from the offset on, whatever the length.
    pub read_ignores_length: Mutex<bool>,
    /// `WriteFile` answers right after the header, without reading the rest.
    pub write_answers_early: Mutex<bool>,
    /// Delay between the end of a `WriteFile` stream and its answer, as when
    /// jj-daemon hashes and stores a large file.
    pub write_answer_delay: Mutex<Duration>,
    sessions: Mutex<Option<mpsc::UnboundedSender<Session>>>,
}

pub fn id_of(bytes: &[u8]) -> Vec<u8> {
    use std::hash::Hash;
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}-{}", hasher.finish(), bytes.len()).into_bytes()
}

impl Fake {
    fn note(&self, rpc: &str, ws: &Option<jjfsd_proto::v1alpha::WorkspaceRef>, path: &str) {
        let ws = ws.clone().unwrap_or_default();
        self.seen.lock().unwrap().push(format!(
            "{rpc} {}/{} {path}",
            ws.repository_id, ws.workspace_name
        ));
    }

    /// Waits until the server has finished handling every `WriteFile` call
    /// it started, cancelled ones too. A call the client cancels before its
    /// request leaves never starts; one that did leave arrives on the same
    /// connection before any later call, so a completed later call makes
    /// this wait cover it.
    pub async fn wait_for_writes_to_settle(&self) {
        let wait = async {
            loop {
                let finished = self.write_finished.notified();
                if self.writes_finished.load(Ordering::SeqCst)
                    == self.writes_started.load(Ordering::SeqCst)
                {
                    return;
                }
                finished.await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("the server did not finish the WriteFile calls");
    }

    fn note_traceparent(&self, rpc: &str, metadata: &tonic::metadata::MetadataMap) {
        if let Some(traceparent) = metadata.get("traceparent") {
            self.traceparents
                .lock()
                .unwrap()
                .push(format!("{rpc} {}", traceparent.to_str().unwrap()));
        }
    }

    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

struct Objects(Arc<Fake>);

#[tonic::async_trait]
impl VfsObjects for Objects {
    async fn hello(
        &self,
        request: Request<HelloRequest>,
    ) -> Result<Response<HelloResponse>, Status> {
        let _ = request;
        self.0.hello_calls.fetch_add(1, Ordering::SeqCst);
        self.0
            .hello_times
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
        if *self.0.hello_hang.lock().unwrap() {
            std::future::pending::<()>().await;
        }
        let delay = *self.0.hello_delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        if let Some(code) = *self.0.hello_status.lock().unwrap() {
            return Err(Status::new(code, "refused"));
        }
        let mut version = jjfsd_proto::PROTOCOL_VERSION;
        let major = *self.0.hello_major.lock().unwrap();
        if major != 0 {
            version = ProtocolVersion { major, minor: 3 };
        }
        Ok(Response::new(HelloResponse {
            version: Some(version),
            features: vec!["fake".to_owned()],
        }))
    }

    async fn list_workspaces(
        &self,
        request: Request<ListWorkspacesRequest>,
    ) -> Result<Response<ListWorkspacesResponse>, Status> {
        // Lists every workspace, as a jj-daemon from before the filter.
        self.0
            .note("list_workspaces", &request.into_inner().workspace, "");
        Ok(Response::new(ListWorkspacesResponse {
            workspaces: self.0.workspaces.lock().unwrap().clone(),
        }))
    }

    async fn read_tree(
        &self,
        request: Request<ReadTreeRequest>,
    ) -> Result<Response<ReadTreeResponse>, Status> {
        let request = request.into_inner();
        self.0
            .note("read_tree", &request.workspace, &request.repo_path);
        self.0
            .tree_reply
            .pause(&request.repo_path, &request.tree_id)
            .await;
        let delay = *self.0.read_tree_delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        if let Some(code) = *self.0.read_tree_status.lock().unwrap() {
            return Err(Status::new(code, "injected"));
        }
        let trees = self.0.trees.lock().unwrap();
        let mut entries = trees
            .get(&request.tree_id)
            .ok_or_else(|| Status::not_found("no such tree"))?
            .clone();
        // As jj-daemon sends them.
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        // A token names its tree, so that one used for another tree is seen.
        let token = |at: usize| format!("{}@{at}", request.tree_id.escape_ascii());
        let start: usize = if request.page_token.is_empty() {
            0
        } else {
            request
                .page_token
                .rsplit_once('@')
                .and_then(|(_, at)| at.parse().ok())
                .filter(|at| token(*at) == request.page_token)
                .ok_or_else(|| Status::invalid_argument("bad page token"))?
        };
        if start > entries.len() {
            return Err(Status::invalid_argument("bad page token"));
        }
        let size = if request.page_size == 0 {
            entries.len()
        } else {
            request.page_size as usize
        };
        let size = size.min(self.0.read_tree_page.lock().unwrap().unwrap_or(usize::MAX));
        let end = start.saturating_add(size).min(entries.len());
        let mut page = entries[start..end].to_vec();
        if *self.0.inline_targets.lock().unwrap() {
            let targets = self.0.symlinks.lock().unwrap();
            for entry in &mut page {
                if let Some(tree_entry::Kind::Symlink(symlink)) = &mut entry.kind {
                    symlink.target = targets.get(&symlink.symlink_id).cloned();
                }
            }
        }
        Ok(Response::new(ReadTreeResponse {
            entries: page,
            next_page_token: if end == entries.len() {
                String::new()
            } else if *self.0.repeat_page_token.lock().unwrap() && start > 0 {
                request.page_token
            } else {
                token(end)
            },
        }))
    }

    async fn stat_file(
        &self,
        request: Request<StatFileRequest>,
    ) -> Result<Response<StatFileResponse>, Status> {
        self.0.note_traceparent("stat_file", request.metadata());
        let request = request.into_inner();
        self.0
            .note("stat_file", &request.workspace, &request.repo_path);
        if let Some(code) = *self.0.stat_status.lock().unwrap() {
            return Err(Status::new(code, "injected"));
        }
        let files = self.0.files.lock().unwrap();
        let data = files
            .get(&request.file_id)
            .ok_or_else(|| Status::not_found("no such file"))?;
        Ok(Response::new(StatFileResponse {
            size: data.len() as u64,
        }))
    }

    type ReadFileStream = BoxStream<ReadFileResponse>;

    async fn read_file(
        &self,
        request: Request<ReadFileRequest>,
    ) -> Result<Response<Self::ReadFileStream>, Status> {
        let request = request.into_inner();
        // Before the note: a test that has seen the call may change it.
        let stall_after = *self.0.read_stall_after.lock().unwrap();
        self.0
            .note("read_file", &request.workspace, &request.repo_path);
        let read = FileRead {
            path: request.repo_path.clone(),
            id: request.file_id.clone(),
            offset: request.offset,
            length: request.length,
        };
        self.0.files_read.lock().unwrap().push(read);
        if let Some(code) = *self.0.read_file_status.lock().unwrap() {
            return Err(Status::new(code, "injected"));
        }
        let files = self.0.files.lock().unwrap();
        let data = files
            .get(&request.file_id)
            .ok_or_else(|| Status::not_found("no such file"))?;
        let start = (request.offset as usize).min(data.len());
        let end = match request.length {
            Some(length) if !*self.0.read_ignores_length.lock().unwrap() => {
                (start + length as usize).min(data.len())
            }
            _ => data.len(),
        };
        let chunk_size = self.0.read_chunk.lock().unwrap().unwrap_or(FAKE_READ_CHUNK);
        let empty = *self.0.read_empty_chunks.lock().unwrap();
        let chunks: Vec<_> = std::iter::repeat_n(&[][..], empty)
            .chain(data[start..end].chunks(chunk_size))
            .map(|chunk| {
                Ok(ReadFileResponse {
                    data: chunk.to_vec(),
                })
            })
            .collect();
        let delay = *self.0.read_delay.lock().unwrap();
        let stream = futures::stream::iter(chunks.into_iter().enumerate()).then(
            move |(index, chunk)| async move {
                if stall_after.is_some_and(|after| index >= after) {
                    std::future::pending::<()>().await;
                }
                tokio::time::sleep(delay).await;
                chunk
            },
        );
        Ok(Response::new(Box::pin(stream)))
    }

    async fn write_file(
        &self,
        request: Request<Streaming<WriteFileRequest>>,
    ) -> Result<Response<WriteFileResponse>, Status> {
        /// Counts the call as finished however it returns.
        struct Finished<'a>(&'a Fake);
        impl Drop for Finished<'_> {
            fn drop(&mut self) {
                self.0.writes_finished.fetch_add(1, Ordering::SeqCst);
                self.0.write_finished.notify_waiters();
            }
        }
        self.0.writes_started.fetch_add(1, Ordering::SeqCst);
        let _finished = Finished(&self.0);
        self.0.note_traceparent("write_file", request.metadata());
        let mut stream = request.into_inner();
        let first = stream
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("empty"))?;
        let Some(Msg::Header(header)) = first.msg else {
            return Err(Status::invalid_argument("first message must be the header"));
        };
        self.0
            .note("write_file", &header.workspace, &header.repo_path);
        self.0.write_lengths.lock().unwrap().push(header.length);
        if let Some(code) = *self.0.write_status.lock().unwrap() {
            return Err(Status::new(code, "injected"));
        }
        if *self.0.write_answers_early.lock().unwrap() {
            return Ok(Response::new(WriteFileResponse {
                file_id: b"early".to_vec(),
            }));
        }
        let mut data = Vec::new();
        let mut sizes = Vec::new();
        while let Some(message) = stream.message().await? {
            let Some(Msg::Data(bytes)) = message.msg else {
                return Err(Status::invalid_argument("expected data"));
            };
            sizes.push(bytes.len());
            data.extend(bytes);
        }
        // The answer delay counts from here, so the time spent hashing and
        // storing the content below does not add to it.
        let ended = tokio::time::Instant::now();
        self.0.write_stream_ends.lock().unwrap().push(data.len());
        // Hyper turns a client's CANCEL reset into a clean end of the body, so
        // only the header's length tells a partial upload from a complete one;
        // without it, whatever ends the stream is stored.
        if let Some(length) = header.length
            && length != data.len() as u64
        {
            return Err(Status::invalid_argument(format!(
                "the header announced {length} bytes, the stream carried {}",
                data.len()
            )));
        }
        // Stored before any await, as soon as the stream ended: a cancelled
        // call drops this future at its next await.
        let id = id_of(&data);
        self.0.files.lock().unwrap().insert(id.clone(), data);
        self.0.write_chunks.lock().unwrap().push(sizes);
        self.0.write_reply.pause(&header.repo_path, &id).await;
        let delay = *self.0.write_answer_delay.lock().unwrap();
        tokio::time::sleep_until(ended + delay).await;
        Ok(Response::new(WriteFileResponse { file_id: id }))
    }

    async fn read_symlink(
        &self,
        request: Request<ReadSymlinkRequest>,
    ) -> Result<Response<ReadSymlinkResponse>, Status> {
        let request = request.into_inner();
        self.0
            .note("read_symlink", &request.workspace, &request.repo_path);
        if *self.0.hang_read_symlink.lock().unwrap() {
            std::future::pending::<()>().await;
        }
        if let Some(code) = *self.0.read_symlink_status.lock().unwrap() {
            return Err(Status::new(code, "injected"));
        }
        let target = self
            .0
            .symlinks
            .lock()
            .unwrap()
            .get(&request.symlink_id)
            .cloned()
            .ok_or_else(|| Status::not_found("no such symlink"))?;
        Ok(Response::new(ReadSymlinkResponse { target }))
    }

    async fn write_symlink(
        &self,
        request: Request<WriteSymlinkRequest>,
    ) -> Result<Response<WriteSymlinkResponse>, Status> {
        let request = request.into_inner();
        self.0
            .note("write_symlink", &request.workspace, &request.repo_path);
        let id = id_of(request.target.as_bytes());
        self.0
            .symlinks
            .lock()
            .unwrap()
            .insert(id.clone(), request.target);
        Ok(Response::new(WriteSymlinkResponse { symlink_id: id }))
    }
}

struct Control(Arc<Fake>);

#[tonic::async_trait]
impl VfsControl for Control {
    type ControlStream = BoxStream<ControlFromDaemon>;

    async fn control(
        &self,
        request: Request<Streaming<ControlFromJjfsd>>,
    ) -> Result<Response<Self::ControlStream>, Status> {
        self.0.control_calls.fetch_add(1, Ordering::SeqCst);
        self.0
            .control_times
            .lock()
            .unwrap()
            .push(tokio::time::Instant::now());
        if *self.0.control_hang.lock().unwrap() {
            std::future::pending::<()>().await;
        }
        let delay = *self.0.control_delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        if let Some(code) = *self.0.control_fail.lock().unwrap() {
            return Err(Status::new(code, "control refused"));
        }
        if let Some(code) = self.0.control_status.lock().unwrap().take() {
            return Err(Status::new(code, "workspace not served"));
        }
        let mut inbound = request.into_inner();
        let (from_tx, from_rx) = mpsc::unbounded_channel();
        let (to_tx, to_rx) = mpsc::unbounded_channel();
        let fake = self.0.clone();
        // Weak, so that dropping the `Session` still ends the stream.
        let reply_tx = to_tx.downgrade();
        let attach_delay = *self.0.attach_delay.lock().unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(attach_delay).await;
            let mut first = true;
            while let Ok(Some(message)) = inbound.message().await {
                // Like jj-daemon, answer the attach before anything else.
                if std::mem::take(&mut first) {
                    let reply = fake
                        .settings_replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .or_else(|| fake.settings_default.lock().unwrap().clone())
                        .unwrap_or_else(|| SettingsReply::good(&[]));
                    fake.attaches_answered.fetch_add(1, Ordering::SeqCst);
                    let message = match reply {
                        SettingsReply::Settings(settings) => Some(ControlFromDaemon {
                            msg: Some(ToClient::Settings(settings)),
                            ..Default::default()
                        }),
                        SettingsReply::Never => None,
                        SettingsReply::Held(release) => {
                            let reply_tx = reply_tx.clone();
                            tokio::spawn(async move {
                                release.notified().await;
                                let SettingsReply::Settings(settings) = SettingsReply::good(&[])
                                else {
                                    unreachable!()
                                };
                                if let Some(reply_tx) = reply_tx.upgrade() {
                                    let _ = reply_tx.send(Ok(ControlFromDaemon {
                                        msg: Some(ToClient::Settings(settings)),
                                        ..Default::default()
                                    }));
                                }
                            });
                            None
                        }
                        SettingsReply::SnapshotFirst => Some(ControlFromDaemon {
                            msg: Some(ToClient::SnapshotRequest(
                                jjfsd_proto::v1alpha::SnapshotRequest {
                                    request_id: 1,
                                    workspace: None,
                                },
                            )),
                            ..Default::default()
                        }),
                    };
                    if let (Some(message), Some(reply_tx)) = (message, reply_tx.upgrade()) {
                        let _ = reply_tx.send(Ok(message));
                    }
                }
                if from_tx.send(message).is_err() {
                    break;
                }
            }
        });
        let sessions = self.0.sessions.lock().unwrap();
        sessions
            .as_ref()
            .unwrap()
            .send(Session {
                from_client: from_rx,
                to_client: to_tx,
            })
            .unwrap();
        Ok(Response::new(Box::pin(UnboundedReceiverStream::new(to_rx))))
    }
}

/// A new fake, and the receiver of the `Control` streams clients open on it.
fn new_fake() -> (Arc<Fake>, mpsc::UnboundedReceiver<Session>) {
    let fake = Arc::new(Fake::default());
    let (session_tx, sessions) = mpsc::unbounded_channel();
    *fake.sessions.lock().unwrap() = Some(session_tx);
    (fake, sessions)
}

/// The tonic server of `fake`'s two services.
fn server(fake: Arc<Fake>) -> tonic::transport::server::Router {
    tonic::transport::Server::builder()
        .add_service(
            VfsObjectsServer::new(Objects(fake.clone()))
                .max_decoding_message_size(jjfsd_proto::MAX_MESSAGE_BYTES),
        )
        .add_service(
            VfsControlServer::new(Control(fake))
                .max_decoding_message_size(jjfsd_proto::MAX_MESSAGE_BYTES),
        )
}

/// The next `Control` stream a client opens, failing the test after 5 s.
async fn next_session(sessions: &mut mpsc::UnboundedReceiver<Session>) -> Session {
    tokio::time::timeout(Duration::from_secs(5), sessions.recv())
        .await
        .expect("timed out waiting for a Control stream")
        .expect("fake daemon stopped")
}

/// A running fake daemon. It serves on a runtime of its own, so that
/// stopping it drops every connection, as a dying process would. Dropping it
/// stops the server.
pub struct Daemon {
    pub fake: Arc<Fake>,
    pub socket: PathBuf,
    pub sessions: mpsc::UnboundedReceiver<Session>,
    _dir: tempfile::TempDir,
    runtime: Option<tokio::runtime::Runtime>,
}

impl Daemon {
    pub fn start() -> Daemon {
        let (fake, sessions) = new_fake();
        let dir = tempfile::tempdir().unwrap();
        // Private, as jj-daemon makes its socket's directory: jjfsd trusts no
        // other (tempfile's directories follow the umask).
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let socket = dir.path().join("daemon.sock");
        let mut daemon = Daemon {
            fake,
            socket,
            sessions,
            _dir: dir,
            runtime: None,
        };
        daemon.serve();
        daemon
    }

    fn serve(&mut self) {
        let listener = std::os::unix::net::UnixListener::bind(&self.socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let fake = self.fake.clone();
        runtime.spawn(async move {
            let listener = UnixListener::from_std(listener).unwrap();
            let _ = server(fake)
                .serve_with_incoming(UnixListenerStream::new(listener))
                .await;
        });
        self.runtime = Some(runtime);
    }

    /// Kills the server and every connection to it.
    pub fn stop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
        let _ = std::fs::remove_file(&self.socket);
    }

    /// Starts the server again on the same socket.
    pub fn restart(&mut self) {
        assert!(self.runtime.is_none(), "stop it first");
        self.serve();
    }

    /// The next `Control` stream a client opens, failing the test after 5 s.
    pub async fn next_session(&mut self) -> Session {
        self.next_session_within(Duration::from_secs(5)).await
    }

    /// Like [`Daemon::next_session`], failing after `limit`.
    pub async fn next_session_within(&mut self, limit: Duration) -> Session {
        tokio::time::timeout(limit, self.sessions.recv())
            .await
            .expect("timed out waiting for a Control stream")
            .expect("fake daemon stopped")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The same fake as [`Daemon`], served on the caller's runtime over
/// in-memory pipes, for tests on a paused clock. A paused clock jumps to the
/// next timer whenever the runtime has nothing to run, and an answer still in
/// a real socket (or on another runtime) does not count as something to run,
/// so a call would race its own deadline. Here every message wakes its reader
/// directly, and time moves only while every task waits on a timer. It cannot
/// be stopped like a process: dropping it ends the server and closes every
/// connection.
pub struct MemoryDaemon {
    pub fake: Arc<Fake>,
    sessions: mpsc::UnboundedReceiver<Session>,
    server: tokio::task::JoinHandle<()>,
    /// One task per connection, copying between the client's pipe and the
    /// server's: tonic serves each connection on a task of its own, so ending
    /// these is what closes both ends.
    links: Arc<Mutex<tokio::task::JoinSet<()>>>,
}

impl MemoryDaemon {
    /// Starts the fake, and returns a channel to it.
    pub async fn start() -> (MemoryDaemon, tonic::transport::Channel) {
        let (fake, sessions) = new_fake();
        let (connections, incoming) = mpsc::unbounded_channel();
        let served = fake.clone();
        let server = tokio::spawn(async move {
            let _ = server(served)
                .serve_with_incoming(UnboundedReceiverStream::new(incoming))
                .await;
        });
        let links = Arc::new(Mutex::new(tokio::task::JoinSet::new()));
        let linker = links.clone();
        // The URI is ignored: each (re)connect gets a new pipe. The connect
        // has a deadline of its own: on a paused clock it passes only if the
        // handshake stops making progress, and then fails here, not as a hang.
        let endpoint = tonic::transport::Endpoint::from_static("http://[::]:50051");
        let connecting =
            endpoint.connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
                let (client, mut near) = tokio::io::duplex(64 * 1024);
                let (mut far, server) = tokio::io::duplex(64 * 1024);
                linker.lock().unwrap().spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
                });
                let sent = connections.send(Ok::<_, std::io::Error>(server));
                async move {
                    sent.map_err(|_| std::io::Error::other("fake daemon stopped"))?;
                    Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(client))
                }
            }));
        let channel = tokio::time::timeout(Duration::from_secs(5), connecting)
            .await
            .expect("the channel to the in-memory fake did not connect within 5 s")
            .unwrap();
        let daemon = MemoryDaemon {
            fake,
            sessions,
            server,
            links,
        };
        (daemon, channel)
    }

    /// The next `Control` stream a client opens, failing the test after 5 s.
    pub async fn next_session(&mut self) -> Session {
        next_session(&mut self.sessions).await
    }
}

impl Drop for MemoryDaemon {
    fn drop(&mut self) {
        self.server.abort();
        self.links.lock().unwrap().abort_all();
    }
}

pub const CHUNK: usize = MAX_CHUNK_BYTES;
