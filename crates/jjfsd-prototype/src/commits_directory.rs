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

use std::sync::Arc;
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use futures::Stream;
use futures::TryStreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::revset::RevsetEvaluationError;

use crate::jj_error::JjError;
use crate::virtual_file::DirectoryEntry;
use crate::virtual_file::DirectoryStream;
use crate::virtual_file::FileAttributes;
use crate::virtual_file::FileType;
use crate::virtual_file::VirtualFile;

/// This is a `VirtualFile` that represents a directory where all the commits
/// are listed, with each commit being a separate directory.
pub struct CommitsDirectory {
    repo: Arc<ReadonlyRepo>,
}

impl CommitsDirectory {
    pub fn new(repo: Arc<ReadonlyRepo>) -> Self {
        Self { repo }
    }
}

/// Turns the revset's commit ids into directory entries. Any error from the
/// revset fails the whole listing, so callers never see a silently truncated
/// list of commits.
async fn collect_entries(
    ids: impl Stream<Item = Result<CommitId, RevsetEvaluationError>>,
) -> Result<Vec<DirectoryEntry>, JjError> {
    Ok(ids
        .map_err(|e| e.into_backend_error())
        .map_ok(|commit_id| DirectoryEntry {
            name: commit_id.hex(),
            file_type: FileType::Directory,
        })
        .try_collect()
        .await?)
}

#[async_trait]
impl VirtualFile for CommitsDirectory {
    #[tracing::instrument(skip(self))]
    async fn list(&self) -> Result<DirectoryStream, JjError> {
        let expression = jj_lib::revset::ResolvedRevsetExpression::all();
        let revset = expression
            .evaluate(self.repo.as_ref())
            .map_err(|e| e.into_backend_error())?;
        // Revset does not implement Send, meaning it cannot be sent across
        // threads. We use blocking for now since this will be rewritten
        // in the future anyways (to a version that doesn't list all
        // commits)
        let commits = futures::executor::block_on(collect_entries(revset.stream()))?; // TODO: currently there is no proper pagination implemented here
        Ok(Box::pin(futures::stream::iter(commits)))
    }

    #[tracing::instrument(skip(self))]
    async fn attributes(&self) -> Result<FileAttributes, JjError> {
        Ok(FileAttributes {
            size: 0,
            file_type: FileType::Directory,
            created: UNIX_EPOCH, // TODO: implement proper timestamps
            modified: UNIX_EPOCH,
        })
    }

    async fn file_type(&self) -> Result<FileType, JjError> {
        Ok(FileType::Directory)
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt as _;

    use super::*;
    use crate::test_helpers::setup_test_repo;

    #[tokio::test]
    async fn test_repo_commits() {
        let (_temp_dir, repo, _commit) = setup_test_repo().await;
        let commits_dir = CommitsDirectory::new(repo);
        let stream = commits_dir.list().await.unwrap();
        let files: Vec<DirectoryEntry> = stream.collect().await;

        // The repository has: root commit + initial workspace commit + our test
        // commit, so 3 in total.
        assert_eq!(files.len(), 3);

        for file in &files {
            assert!(matches!(file.file_type, FileType::Directory));
        }
    }

    #[test]
    fn test_collect_entries_reports_revset_errors() {
        let ids = futures::stream::iter(vec![
            Ok(CommitId::from_hex("aa")),
            Err(RevsetEvaluationError::Other("index is corrupt".into())),
            Ok(CommitId::from_hex("bb")),
        ]);
        let result = futures::executor::block_on(collect_entries(ids));
        assert!(matches!(result, Err(JjError::JjLibBackendError(_))));
    }

    #[test]
    fn test_collect_entries_lists_all_ids() {
        let ids = futures::stream::iter(vec![
            Ok(CommitId::from_hex("aa")),
            Ok(CommitId::from_hex("bb")),
        ]);
        let entries = futures::executor::block_on(collect_entries(ids)).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["aa", "bb"]);
    }
}
