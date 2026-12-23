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

//! A snapshot without the `Control` handler, and the start of a mount.

use std::sync::Arc;
use std::sync::mpsc;

use async_trait::async_trait;
pub use real_jjfsd::snapshot::ChangesLeft;
pub use real_jjfsd::snapshot::PARALLEL_UPLOAD_BYTES;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt as _;
use tokio::sync::oneshot;

use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::HelloInfo;
use crate::cas::SymlinkId;
use crate::cas::TreeId;
use crate::cas::TreePage;
use crate::cas::WorkspaceInfo;
use crate::cas::WorkspaceRef;
use crate::control::ControlFailure;
use crate::control::SnapshotOutcome;
use crate::error::VfsError;
use crate::error::VfsResult;
use crate::overlay::Overlay;
use crate::vfs_core::VfsCore;

/// What `VfsCore::new` cannot do yet, as the files are not to be served before.
pub fn restore_hard_links(fs: &VfsCore) -> VfsResult<()> {
    fs.workspace().restore_links();
    Ok(())
}

fn failed(error: VfsError) -> ControlFailure {
    ControlFailure::Internal(error.to_string())
}

/// Takes a snapshot with uploads through `cas`, on this thread.
pub fn snapshot(
    fs: &VfsCore,
    _: &Overlay,
    cas: &dyn CasClient,
    _: &WorkspaceRef,
) -> Result<SnapshotOutcome, ControlFailure> {
    let (uploads, asked) = mpsc::channel();
    let client = Arc::new(UploadsElsewhere {
        base: fs.client.base(),
        uploads,
    });
    std::thread::scope(|scope| {
        let running = scope.spawn(move || {
            let _client = fs.client.replaced_by(client);
            fs.workspace().snapshot().map_err(failed)
        });
        // Ends when the snapshot has let go of its client.
        for upload in asked {
            fs.runtime().block_on(upload.run(cas));
        }
        running.join().unwrap()
    })
}

enum Upload {
    File {
        workspace: WorkspaceRef,
        path: String,
        length: Option<u64>,
        content: Vec<u8>,
        answer: oneshot::Sender<VfsResult<FileId>>,
    },
    Symlink {
        workspace: WorkspaceRef,
        path: String,
        target: String,
        answer: oneshot::Sender<VfsResult<SymlinkId>>,
    },
}

impl Upload {
    async fn run(self, cas: &dyn CasClient) {
        match self {
            Self::File {
                workspace,
                path,
                length,
                content,
                answer,
            } => {
                let mut content = &content[..];
                let id = cas.write_file(&workspace, &path, length, &mut content);
                let _ = answer.send(id.await);
            }
            Self::Symlink {
                workspace,
                path,
                target,
                answer,
            } => {
                let id = cas.write_symlink(&workspace, &path, &target);
                let _ = answer.send(id.await);
            }
        }
    }
}

/// Reads from `base`. The client that takes the uploads is only borrowed, so
/// they go to the thread that has it.
struct UploadsElsewhere {
    base: Arc<dyn CasClient>,
    uploads: mpsc::Sender<Upload>,
}

fn gone<E>(_: E) -> VfsError {
    VfsError::internal("the snapshot of this client is over")
}

#[async_trait]
impl CasClient for UploadsElsewhere {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        self.base.hello().await
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        self.base.list_workspaces().await
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage> {
        let page = self
            .base
            .read_tree(workspace, path, tree_id, page_token, page_size);
        page.await
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64> {
        self.base.stat_file(workspace, path, file_id).await
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let read = self
            .base
            .read_file(workspace, path, file_id, offset, length);
        read.await
    }

    async fn write_file(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        length: Option<u64>,
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        let mut bytes = Vec::new();
        content.read_to_end(&mut bytes).await.map_err(gone)?;
        let (answer, answered) = oneshot::channel();
        let upload = Upload::File {
            workspace: workspace.clone(),
            path: path.to_owned(),
            length,
            content: bytes,
            answer,
        };
        self.uploads.send(upload).map_err(gone)?;
        answered.await.map_err(gone)?
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        id: &SymlinkId,
    ) -> VfsResult<String> {
        self.base.read_symlink(workspace, path, id).await
    }

    async fn write_symlink(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        target: &str,
    ) -> VfsResult<SymlinkId> {
        let (answer, answered) = oneshot::channel();
        let upload = Upload::Symlink {
            workspace: workspace.clone(),
            path: path.to_owned(),
            target: target.to_owned(),
            answer,
        };
        self.uploads.send(upload).map_err(gone)?;
        answered.await.map_err(gone)?
    }
}
