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

//! The gRPC [`CasClient`] over jj-daemon's Unix socket. Owner: package A4.
//!
//! * Connects with tonic over a Unix socket (`--daemon-socket`) and calls
//!   `Hello` first; a different major version stops jjfsd.
//! * Every call has a 10 s deadline. Status codes map to `VfsError` as the
//!   proto documents: `NOT_FOUND` to `NotFound`, `INVALID_ARGUMENT` to
//!   `InvalidArgument`, and everything else, including `UNAVAILABLE` and
//!   `DEADLINE_EXCEEDED`, to an error with errno `EIO`.
//! * Sets `max_decoding_message_size` to `jjfsd_proto::MAX_MESSAGE_BYTES`.
//! * `read_tree` sends `page_size` and the token through; `read_file` collects
//!   the stream of chunks; `write_file` sends the header and then chunks of at
//!   most `jjfsd_proto::MAX_CHUNK_BYTES`.
//!
//! [`CasClient`]: crate::cas::CasClient

use std::path::Path;

use async_trait::async_trait;
use core_vfs::error::VfsError;
use core_vfs::error::VfsResult;
use tokio::io::AsyncRead;

use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::HelloInfo;
use crate::cas::SymlinkId;
use crate::cas::TreeId;
use crate::cas::TreePage;
use crate::cas::WorkspaceInfo;
use crate::cas::WorkspaceRef;

/// A [`crate::cas::CasClient`] that talks to jj-daemon.
pub struct GrpcCasClient {
    channel: tonic::transport::Channel,
}

impl GrpcCasClient {
    /// Connects to jj-daemon's socket and checks the protocol version with
    /// `Hello`.
    pub async fn connect(socket: &Path) -> VfsResult<Self> {
        let _ = socket;
        todo!("A4: GrpcCasClient::connect")
    }

    /// The underlying channel, shared with the `Control` stream.
    pub fn channel(&self) -> tonic::transport::Channel {
        self.channel.clone()
    }
}

/// Maps a gRPC status to a `VfsError` as the proto documents.
pub fn status_to_vfs_error(status: &tonic::Status) -> VfsError {
    let _ = status;
    todo!("A4: status mapping")
}

#[async_trait]
impl CasClient for GrpcCasClient {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        todo!("A4: GrpcCasClient")
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        todo!("A4: GrpcCasClient")
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage> {
        let _ = (workspace, repo_path, tree_id, page_token, page_size);
        todo!("A4: GrpcCasClient")
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64> {
        let _ = (workspace, repo_path, file_id);
        todo!("A4: GrpcCasClient")
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let _ = (workspace, repo_path, file_id, offset, length);
        todo!("A4: GrpcCasClient")
    }

    async fn write_file(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        let _ = (workspace, repo_path, content);
        todo!("A4: GrpcCasClient")
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        symlink_id: &SymlinkId,
    ) -> VfsResult<String> {
        let _ = (workspace, repo_path, symlink_id);
        todo!("A4: GrpcCasClient")
    }

    async fn write_symlink(
        &self,
        workspace: &WorkspaceRef,
        repo_path: &str,
        target: &str,
    ) -> VfsResult<SymlinkId> {
        let _ = (workspace, repo_path, target);
        todo!("A4: GrpcCasClient")
    }
}
