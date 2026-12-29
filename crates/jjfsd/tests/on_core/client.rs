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

//! The client of a mount. A workspace keeps the one it was opened with, and a
//! test may give each `Control` handler another.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use tokio::io::AsyncRead;

use crate::cas::CasClient;
use crate::cas::FileId;
use crate::cas::HelloInfo;
use crate::cas::SymlinkId;
use crate::cas::TreeId;
use crate::cas::TreePage;
use crate::cas::WorkspaceInfo;
use crate::cas::WorkspaceRef;
use crate::error::VfsResult;

pub struct Client {
    base: Arc<dyn CasClient>,
    /// The last one answers.
    others: Mutex<Vec<(u64, Arc<dyn CasClient>)>>,
    next: AtomicU64,
}

/// Another client answers until this is dropped.
pub struct Replaced<'a>(&'a Client, u64);

impl Drop for Replaced<'_> {
    fn drop(&mut self) {
        let mut others = self.0.others.lock().unwrap();
        others.retain(|(number, _)| *number != self.1);
    }
}

impl Client {
    pub fn new(base: Arc<dyn CasClient>) -> Arc<Self> {
        Arc::new(Self {
            base,
            others: Mutex::default(),
            next: AtomicU64::new(0),
        })
    }

    pub fn base(&self) -> Arc<dyn CasClient> {
        self.base.clone()
    }

    #[must_use]
    pub fn replaced_by(&self, client: Arc<dyn CasClient>) -> Replaced<'_> {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        self.others.lock().unwrap().push((number, client));
        Replaced(self, number)
    }

    fn now(&self) -> Arc<dyn CasClient> {
        let others = self.others.lock().unwrap();
        others
            .last()
            .map_or(&self.base, |(_, client)| client)
            .clone()
    }
}

#[async_trait]
impl CasClient for Client {
    async fn hello(&self) -> VfsResult<HelloInfo> {
        self.now().hello().await
    }

    async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
        self.now().list_workspaces().await
    }

    async fn workspace_info(&self, workspace: &WorkspaceRef) -> VfsResult<Option<WorkspaceInfo>> {
        self.now().workspace_info(workspace).await
    }

    async fn read_tree(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        tree_id: &TreeId,
        page_token: &str,
        page_size: u32,
    ) -> VfsResult<TreePage> {
        let client = self.now();
        let page = client.read_tree(workspace, path, tree_id, page_token, page_size);
        page.await
    }

    async fn stat_file(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        file_id: &FileId,
    ) -> VfsResult<u64> {
        self.now().stat_file(workspace, path, file_id).await
    }

    async fn read_file(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let client = self.now();
        let read = client.read_file(workspace, path, file_id, offset, length);
        read.await
    }

    async fn read_file_sized(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        file_id: &FileId,
        offset: u64,
        length: Option<u64>,
        size: Option<u64>,
    ) -> VfsResult<Vec<u8>> {
        let client = self.now();
        let read = client.read_file_sized(workspace, path, file_id, offset, length, size);
        read.await
    }

    async fn write_file(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        length: Option<u64>,
        content: &mut (dyn AsyncRead + Send + Unpin),
    ) -> VfsResult<FileId> {
        let client = self.now();
        client.write_file(workspace, path, length, content).await
    }

    async fn open_content(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        file_id: &FileId,
        size: u64,
    ) -> VfsResult<Option<std::fs::File>> {
        let client = self.now();
        client.open_content(workspace, path, file_id, size).await
    }

    async fn read_symlink(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        id: &SymlinkId,
    ) -> VfsResult<String> {
        self.now().read_symlink(workspace, path, id).await
    }

    async fn write_symlink(
        &self,
        workspace: &WorkspaceRef,
        path: &str,
        target: &str,
    ) -> VfsResult<SymlinkId> {
        self.now().write_symlink(workspace, path, target).await
    }
}
