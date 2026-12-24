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

//! Reading a whole tree from jj-daemon, page by page.
//!
//! A listing that is cut short makes tracked names look absent, so this gives
//! every entry or an error, whatever the server does with its page tokens. Only
//! a server that ends the listing early, as if it were whole, goes unnoticed.

use std::future::Future;
use std::time::Duration;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;

use crate::cas::CasClient;
use crate::cas::PageTokens;
use crate::cas::TreeEntry;
use crate::cas::TreeId;
use crate::cas::WorkspaceRef;
use crate::cas_grpc::UNKNOWN_SIZE_FETCH_DEADLINE;

/// The most pages one tree may have. jj-daemon answers with 20,000 entries a
/// page and jj-server with 5,000, so this is a directory of 50 million entries
/// at least. A server that never comes to an end is stopped after about ten
/// seconds, at 1 ms a call.
const MAX_PAGES: usize = 10_000;

/// Every entry of the tree `tree_id` at `origin_path`, in the server's order.
/// Fails if a page fails, if one breaks the rules that [`PageTokens`] checks
/// (a token that comes twice, a page without entries before the last, names
/// that go back), or after [`MAX_PAGES`]. Each call has its deadline
/// in the client (10 s), and the whole tree has that of a download of unknown
/// size (1 h), however slowly the pages come.
pub(crate) async fn read_whole_tree(
    cas: &dyn CasClient,
    workspace: &WorkspaceRef,
    origin_path: &str,
    tree_id: &TreeId,
) -> VfsResult<Vec<TreeEntry>> {
    let pages = read_pages(cas, workspace, origin_path, tree_id);
    read_within(UNKNOWN_SIZE_FETCH_DEADLINE, origin_path, pages).await
}

async fn read_within<T>(
    deadline: Duration,
    origin_path: &str,
    pages: impl Future<Output = VfsResult<T>>,
) -> VfsResult<T> {
    let read = tokio::time::timeout(deadline, pages).await;
    read.unwrap_or_else(|_late| {
        Err(VfsError::new(
            VfsErrorKind::DeadlineExceeded,
            format!("ReadTree of {origin_path:?} does not end within {deadline:?}"),
        )
        .with_errno(libc::EIO))
    })
}

async fn read_pages(
    cas: &dyn CasClient,
    workspace: &WorkspaceRef,
    origin_path: &str,
    tree_id: &TreeId,
) -> VfsResult<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    let mut tokens = PageTokens::default();
    for _ in 0..MAX_PAGES {
        let page = cas
            .read_tree(workspace, origin_path, tree_id, tokens.current(), 0)
            .await?;
        let more = tokens
            .advance(&page)
            .map_err(|bad| VfsError::eio(format!("ReadTree of {origin_path:?} {bad}")))?;
        entries.extend(page.entries);
        if !more {
            return Ok(entries);
        }
    }
    Err(VfsError::eio(format!(
        "ReadTree of {origin_path:?} does not end after {MAX_PAGES} pages"
    )))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::cas::FileId;
    use crate::cas::HelloInfo;
    use crate::cas::SymlinkId;
    use crate::cas::TreeEntryKind;
    use crate::cas::TreePage;
    use crate::cas::WorkspaceInfo;

    /// Answers each `ReadTree` with one entry, named after the call, and the
    /// next token that `next` has for the one it was given.
    struct Pages<F> {
        next: F,
        calls: AtomicUsize,
        /// How long each call takes.
        delay: Duration,
    }

    #[async_trait::async_trait]
    impl<F: Fn(&str) -> Option<String> + Send + Sync> CasClient for Pages<F> {
        async fn read_tree(
            &self,
            _workspace: &WorkspaceRef,
            _path: &str,
            _id: &TreeId,
            token: &str,
            _size: u32,
        ) -> VfsResult<TreePage> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            Ok(TreePage {
                entries: vec![TreeEntry {
                    // In byte order: "0" (then "1", "2") to "8", "90" to "98",
                    // "990".
                    name: format!("{}{}", "9".repeat(call / 9), call % 9),
                    kind: TreeEntryKind::Tree {
                        tree_id: TreeId::new(vec![1]),
                    },
                }],
                next_page_token: (self.next)(token),
                skipped: 0,
            })
        }

        async fn hello(&self) -> VfsResult<HelloInfo> {
            unimplemented!()
        }

        async fn list_workspaces(&self) -> VfsResult<Vec<WorkspaceInfo>> {
            unimplemented!()
        }

        async fn stat_file(&self, _: &WorkspaceRef, _: &str, _: &FileId) -> VfsResult<u64> {
            unimplemented!()
        }

        async fn read_file(
            &self,
            _: &WorkspaceRef,
            _: &str,
            _: &FileId,
            _: u64,
            _: Option<u64>,
        ) -> VfsResult<Vec<u8>> {
            unimplemented!()
        }

        async fn write_file(
            &self,
            _: &WorkspaceRef,
            _: &str,
            _: Option<u64>,
            _: &mut (dyn tokio::io::AsyncRead + Send + Unpin),
        ) -> VfsResult<FileId> {
            unimplemented!()
        }

        async fn read_symlink(
            &self,
            _: &WorkspaceRef,
            _: &str,
            _: &SymlinkId,
        ) -> VfsResult<String> {
            unimplemented!()
        }

        async fn write_symlink(&self, _: &WorkspaceRef, _: &str, _: &str) -> VfsResult<SymlinkId> {
            unimplemented!()
        }
    }

    /// The names of the whole tree, or the errno, and the number of calls.
    async fn read(
        next: impl Fn(&str) -> Option<String> + Send + Sync,
    ) -> (Result<Vec<String>, i32>, usize) {
        let pages = Pages {
            next,
            calls: AtomicUsize::new(0),
            delay: Duration::ZERO,
        };
        let workspace = WorkspaceRef::new("repo", "ws");
        let entries = read_whole_tree(&pages, &workspace, "dir", &TreeId::new(vec![0])).await;
        let names = entries
            .map(|entries| entries.into_iter().map(|entry| entry.name).collect())
            .map_err(|error| error.errno());
        (names, pages.calls.into_inner())
    }

    fn some(token: &str) -> Option<String> {
        Some(token.to_owned())
    }

    #[tokio::test]
    async fn every_page_is_read_up_to_the_one_without_a_token() {
        for end in [None, some("")] {
            let (names, calls) = read(|token| match token {
                "" => some("x"),
                "x" => some("y"),
                _ => end.clone(),
            })
            .await;
            assert_eq!(names.unwrap(), ["0", "1", "2"]);
            assert_eq!(calls, 3);
        }
    }

    #[tokio::test]
    async fn a_token_that_comes_twice_is_an_error() {
        let same = read(|_| some("x")).await;
        assert_eq!(same, (Err(libc::EIO), 2));
        let alternating = read(|token| some(if token == "x" { "y" } else { "x" })).await;
        assert_eq!(alternating, (Err(libc::EIO), 3));
    }

    /// The fake's tree is whole, but its pages break a rule of the protocol.
    #[tokio::test]
    async fn pages_that_break_the_protocol_are_an_error() {
        use crate::fake_cas::BrokenPages;
        for broken in [BrokenPages::Empty, BrokenPages::OutOfOrder] {
            let fake = crate::fake_cas::FakeCas::new();
            let entry = |name: &str| TreeEntry {
                name: name.to_owned(),
                kind: TreeEntryKind::Tree {
                    tree_id: TreeId::new(vec![1]),
                },
            };
            let root = fake.insert_tree(["a", "b", "c"].map(entry).into());
            let workspace = WorkspaceRef::new("repo", "ws");
            fake.break_pages_at(Some("dir"), broken);
            let error = read_whole_tree(&fake, &workspace, "dir", &root).await;
            let errno = error.map(|entries| entries.len()).map_err(|e| e.errno());
            assert_eq!(errno, Err(libc::EIO), "{broken:?}");
            fake.break_pages_at(None, broken);
            let whole = read_whole_tree(&fake, &workspace, "dir", &root).await;
            assert_eq!(whole.unwrap().len(), 3);
        }
    }

    /// The names go on in byte order inside a page too, and none comes twice:
    /// otherwise the last name of a page is no bound for the next page, and a
    /// name that comes twice fails a hydration with `EEXIST`, for good.
    #[test]
    fn names_out_of_order_inside_a_page_are_an_error() {
        let page = |names: &[&str], next: Option<&str>| TreePage {
            entries: names
                .iter()
                .map(|name| TreeEntry {
                    name: (*name).to_owned(),
                    kind: TreeEntryKind::Tree {
                        tree_id: TreeId::new(vec![1]),
                    },
                })
                .collect(),
            next_page_token: next.map(str::to_owned),
            skipped: 0,
        };
        let mut tokens = PageTokens::default();
        assert!(
            tokens.advance(&page(&["a", "a"], None)).is_err(),
            "a name that comes twice on one page is accepted"
        );
        // "c" then "b" across the pages, and "c" twice.
        let mut tokens = PageTokens::default();
        let first = tokens.advance(&page(&["c", "a"], Some("x")));
        let second = tokens.advance(&page(&["b", "c"], None));
        assert!(
            first.is_err() || second.is_err(),
            "names that go back are accepted: {first:?} {second:?}"
        );
        // A name on two pages: `<=`, not `<`, in the check across pages.
        let mut tokens = PageTokens::default();
        assert_eq!(tokens.advance(&page(&["a", "b"], Some("x"))), Ok(true));
        assert!(tokens.advance(&page(&["b", "c"], None)).is_err());
        // Sorted pages are fine.
        let mut tokens = PageTokens::default();
        assert_eq!(tokens.advance(&page(&["a", "b"], Some("x"))), Ok(true));
        assert_eq!(tokens.advance(&page(&["c"], None)), Ok(false));
    }

    /// A page can hold only entries of kinds from a later version. What they
    /// are called is not known here, so the names go on from the page before.
    #[test]
    fn a_page_of_unknown_kinds_only_is_not_the_end() {
        let page = |name: &str, next: Option<&str>| TreePage {
            entries: vec![TreeEntry {
                name: name.to_owned(),
                kind: TreeEntryKind::Tree {
                    tree_id: TreeId::new(vec![1]),
                },
            }],
            next_page_token: next.map(str::to_owned),
            skipped: 0,
        };
        let unknown = |next: &str| TreePage {
            entries: vec![],
            next_page_token: Some(next.to_owned()),
            skipped: 2,
        };
        let mut tokens = PageTokens::default();
        assert_eq!(tokens.advance(&unknown("x")), Ok(true));
        assert_eq!(tokens.advance(&page("b", Some("y"))), Ok(true));
        assert_eq!(tokens.advance(&unknown("z")), Ok(true));
        assert_eq!(tokens.current(), "z");
        assert!(tokens.advance(&page("a", None)).is_err());
        assert_eq!(tokens.advance(&page("c", None)), Ok(false));
        assert!(tokens.advance(&unknown("z")).is_err(), "a token again");
    }

    /// Each page comes in time, but there is always one more.
    #[tokio::test]
    async fn pages_that_come_too_slowly_are_an_error() {
        let pages = Pages {
            next: |token: &str| Some(format!("{token}x")),
            calls: AtomicUsize::new(0),
            delay: Duration::from_millis(5),
        };
        let workspace = WorkspaceRef::new("repo", "ws");
        let root = TreeId::new(vec![0]);
        let read = read_pages(&pages, &workspace, "dir", &root);
        let error = read_within(Duration::from_millis(100), "dir", read).await;
        let error = error.unwrap_err();
        assert_eq!(error.kind(), VfsErrorKind::DeadlineExceeded);
        assert_eq!(error.errno(), libc::EIO);
        assert!(pages.calls.into_inner() < 100);
    }

    /// In virtual time: a whole tree may take an hour, not only a call.
    #[tokio::test(start_paused = true)]
    async fn a_whole_tree_has_an_hour() {
        let pages = Pages {
            next: |token: &str| Some(format!("{token}x")),
            calls: AtomicUsize::new(0),
            delay: Duration::from_secs(9),
        };
        let workspace = WorkspaceRef::new("repo", "ws");
        let root = TreeId::new(vec![0]);
        let start = tokio::time::Instant::now();
        let read = read_whole_tree(&pages, &workspace, "dir", &root);
        assert_eq!(
            read.await.unwrap_err().kind(),
            VfsErrorKind::DeadlineExceeded
        );
        let took = start.elapsed();
        assert!(
            took.abs_diff(Duration::from_secs(3600)) < Duration::from_secs(1),
            "{took:?}"
        );
    }

    #[tokio::test]
    async fn new_tokens_without_an_end_are_an_error() {
        let next = |token: &str| token.parse().unwrap_or(0) + 1;
        let endless = read(|token| Some(u64::to_string(&next(token)))).await;
        assert_eq!(endless.0, Err(libc::EIO));
        assert_eq!(endless.1, MAX_PAGES);
    }
}
