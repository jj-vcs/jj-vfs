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

//! Turns for the downloads of content.

use std::collections::BTreeSet;

use core_vfs::core_vfs::error::VfsError;
use core_vfs::core_vfs::error::VfsErrorKind;
use core_vfs::core_vfs::error::VfsResult;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tokio::sync::watch;

use super::file::is_large;
use super::workspace::HUGE_MIN_BYTES;
use super::workspace::HUGE_READS;
use super::workspace::LARGE_READS;
use super::workspace::SMALL_READS;
use crate::cas_grpc::Silent;

#[cfg(test)]
mod tests;

/// The turns of the reads of a workspace. Small files and large ones have turns
/// of their own. The huge ones among the large leave some of those free, or the
/// other large ones would wait until a huge one is here.
pub(super) struct ContentTurns {
    small: Turns,
    large: Turns,
    huge: Turns,
}

/// What the download of one content takes. Dropping it gives it back.
pub(super) struct ContentTurn<'a> {
    huge: Option<Turn<'a>>,
    turn: Turn<'a>,
}

impl ContentTurns {
    pub(super) fn new() -> Self {
        Self {
            small: Turns::new(SMALL_READS),
            large: Turns::new(LARGE_READS),
            huge: Turns::new(HUGE_READS),
        }
    }

    /// Waits for the turn of a file of `size` bytes. A huge file waits for the
    /// others of its kind first, so that it takes no turn of a large one
    /// meanwhile. Nobody who has a turn waits for anything here, so the two
    /// waits can't block each other.
    pub(super) async fn take(&self, size: u64) -> VfsResult<ContentTurn<'_>> {
        let turns = if is_large(size) {
            &self.large
        } else {
            &self.small
        };
        // The second wait counts from the start of the first one. So on a
        // jj-daemon that stands still both together end after two call
        // deadlines like one, or after three at most: when other large files
        // came during the first wait and took the turns that were free.
        let since = turns.count();
        let huge = if size > HUGE_MIN_BYTES {
            Some(self.huge.take().await?)
        } else {
            None
        };
        let turn = turns.take_since(since).await?;
        Ok(ContentTurn { huge, turn })
    }
}

impl ContentTurn<'_> {
    /// Gives it back after a download that worked or failed with `error`.
    pub(super) fn end(self, error: Option<&VfsError>) {
        self.turn.end(error);
        if let Some(huge) = self.huge {
            huge.end(error);
        }
    }
}

/// Lets a number of downloads run at a time. The others wait in order.
///
/// Downloads share the link to jj-daemon, and each has a deadline. With too
/// many at a time they all miss it together, and the next ones start again
/// from nothing.
///
/// A wait may be long, as long as the downloads before it move. When jj-daemon
/// stands still, each one ends after a call deadline of silence. A wait is
/// given up once
///
/// * every download that ran when it began has ended,
/// * more have ended in silence than run at a time, so one of those began
///   during the wait: one failed round may be a short pause, and that one tried
///   again, and
/// * none has ended in another way in between.
///
/// So on a jj-daemon that stands still a read fails after at most two call
/// deadlines, however many wait: the first round ends within one, and who gets
/// a turn from it, or waits for the next to fail, needs one more.
struct Turns {
    limit: usize,
    free: Semaphore,
    downloads: watch::Sender<Downloads>,
}

/// The downloads so far.
#[derive(Default)]
struct Downloads {
    /// The number of each one that runs.
    running: BTreeSet<u64>,
    now: Count,
    /// How many had begun when the last one ended that was not silent.
    begun_then: u64,
}

#[derive(Clone, Copy, Default)]
struct Count {
    /// Also the number that the next one gets.
    begun: u64,
    /// Ended with an answer or an error, or still moving: jj-daemon is there.
    moved: u64,
    /// Ended in silence, since the last one that moved.
    silent: usize,
}

/// One turn. Dropping it gives it back, and says nothing about jj-daemon.
struct Turn<'a> {
    _permit: SemaphorePermit<'a>,
    downloads: &'a watch::Sender<Downloads>,
    number: u64,
    /// Whether the download was silent, once it has ended.
    silent: Option<bool>,
}

impl Turns {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            free: Semaphore::new(limit),
            downloads: watch::Sender::default(),
        }
    }

    /// Waits for a turn. Dropping the wait gives up the place in the queue and
    /// leaves nothing else.
    async fn take(&self) -> VfsResult<Turn<'_>> {
        self.take_since(self.count()).await
    }

    fn count(&self) -> Count {
        self.downloads.borrow().now
    }

    /// The same for a wait that began at the count `since`.
    async fn take_since(&self, mut since: Count) -> VfsResult<Turn<'_>> {
        let mut downloads = self.downloads.subscribe();
        // What has ended since then counts at once.
        downloads.mark_changed();
        // Kept over the loop, and its place in the queue with it.
        let mut permit = std::pin::pin!(self.free.acquire());
        loop {
            tokio::select! {
                // A turn that a silent download gives back comes after the news
                // of it, and is not taken by a wait that this ends.
                biased;
                changed = downloads.changed() => changed.map_err(|_| closed())?,
                permit = &mut permit => {
                    return Ok(self.begin(permit.map_err(|_| closed())?));
                }
            }
            let downloads = downloads.borrow_and_update();
            let now = downloads.now;
            if now.moved != since.moved {
                since = Count {
                    begun: downloads.begun_then,
                    moved: now.moved,
                    silent: 0,
                };
            }
            let first = downloads.running.first();
            let older = first.is_some_and(|number| *number < since.begun);
            if !older && now.silent - since.silent > self.limit {
                return Err(VfsError::new(
                    VfsErrorKind::DeadlineExceeded,
                    "jj-daemon sent nothing while this download waited for its turn",
                )
                .with_errno(libc::EIO));
            }
        }
    }

    fn begin<'a>(&'a self, permit: SemaphorePermit<'a>) -> Turn<'a> {
        let mut number = 0;
        // No wait has to look at this.
        self.downloads.send_if_modified(|downloads| {
            number = downloads.now.begun;
            downloads.now.begun += 1;
            downloads.running.insert(number);
            false
        });
        Turn {
            _permit: permit,
            downloads: &self.downloads,
            number,
            silent: None,
        }
    }
}

impl Turn<'_> {
    /// Gives the turn back after a download that worked or failed with `error`.
    fn end(mut self, error: Option<&VfsError>) {
        self.silent = Some(error.is_some_and(Silent::caused));
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.downloads.send_modify(|downloads| {
            downloads.running.remove(&self.number);
            match self.silent {
                Some(true) => downloads.now.silent += 1,
                Some(false) => {
                    downloads.now.moved += 1;
                    downloads.now.silent = 0;
                    downloads.begun_then = downloads.now.begun;
                }
                None => {}
            }
        });
    }
}

/// Never: neither is closed while [`Turns`] lives.
fn closed() -> VfsError {
    VfsError::internal("no more downloads")
}
