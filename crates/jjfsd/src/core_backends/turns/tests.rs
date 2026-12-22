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
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::Duration;

use super::*;
use crate::cas_grpc::CALL_TIMEOUT;
use crate::cas_grpc::Silent;
use crate::cas_grpc::fetch_deadline;
use crate::cas_grpc::status_to_vfs_error;
use crate::core_backends::workspace::LARGE_READS;
use crate::core_backends::workspace::SMALL_READS;

const LIMIT: usize = 4;

/// The error of a download that missed its fetch deadline.
fn late() -> VfsError {
    VfsError::new(VfsErrorKind::DeadlineExceeded, "late")
}

/// The one of a download during which jj-daemon sent nothing.
fn silent() -> VfsError {
    late().with_source(Silent)
}

/// How many fetches got a turn, how many ran at a time at most, and the errors.
struct Outcome {
    ran: usize,
    most: usize,
    errors: Vec<VfsError>,
}

/// `count` fetches at once. The one that gets the turn `n` takes `time` and
/// then misses its deadline if `sticks(n)`.
fn fetch_all(count: usize, time: Duration, sticks: fn(usize) -> bool) -> Outcome {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let turns = Arc::new(Turns::new(LIMIT));
    let ran = Arc::new(AtomicUsize::new(0));
    let running = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let fetches: Vec<_> = (0..count)
        .map(|_| {
            let (turns, ran) = (turns.clone(), ran.clone());
            let (running, most) = (running.clone(), most.clone());
            runtime.spawn(async move {
                let turn = turns.take().await?;
                let n = ran.fetch_add(1, Ordering::SeqCst);
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(time).await;
                running.fetch_sub(1, Ordering::SeqCst);
                let result = if sticks(n) { Err(silent()) } else { Ok(()) };
                turn.end(result.as_ref().err());
                result
            })
        })
        .collect();
    let results = fetches
        .into_iter()
        .map(|fetch| runtime.block_on(fetch).unwrap());
    let errors = results.filter_map(Result::err).collect();
    Outcome {
        ran: ran.load(Ordering::SeqCst),
        most: most.load(Ordering::SeqCst),
        errors,
    }
}

#[test]
fn no_more_run_at_a_time_than_there_are_turns() {
    let all = fetch_all(5 * LIMIT, Duration::from_millis(20), |_| false);
    assert_eq!((all.ran, all.most, all.errors.len()), (5 * LIMIT, LIMIT, 0));
}

/// The first turns end late, and with them the wait of everybody who did not
/// get one of those. Not one group after the other.
#[test]
fn a_wait_ends_when_nothing_moves() {
    let all = fetch_all(50 * LIMIT, Duration::from_millis(300), |_| true);
    assert!(all.ran <= 3 * LIMIT, "{} ran", all.ran);
    assert_eq!(all.errors.len(), 50 * LIMIT);
    let errors = all.errors.iter();
    let gave_up = errors.filter(|error| error.errno() == libc::EIO).count();
    assert_eq!(gave_up, 50 * LIMIT - all.ran);
    let kind = VfsErrorKind::DeadlineExceeded;
    assert!(all.errors.iter().all(|error| error.kind() == kind));
}

/// More deadlines are missed than there are turns, but with answers in between.
#[test]
fn a_wait_goes_on_while_something_moves() {
    let all = fetch_all(20 * LIMIT, Duration::from_millis(10), |n| n % LIMIT == 0);
    assert_eq!(all.ran, 20 * LIMIT);
    assert_eq!(all.errors.len(), 20);
}

#[test]
fn a_wait_or_a_turn_that_is_dropped_leaves_nothing() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let turns = Turns::new(1);
        let turn = turns.take().await.unwrap();
        let soon = Duration::from_millis(20);
        assert!(tokio::time::timeout(soon, turns.take()).await.is_err());
        drop(turn);
        assert!(tokio::time::timeout(soon, turns.take()).await.is_ok());
        let downloads = turns.downloads.borrow();
        assert_eq!(downloads.now.silent, 0);
        assert!(downloads.running.is_empty());
    });
}

/// A wait counts the missed deadlines from its own start and from the last
/// answer on, whichever is later.
#[test]
fn a_wait_that_starts_after_a_missed_deadline_counts_anew() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let turns = Turns::new(2);
        let (a, b) = (turns.take().await.unwrap(), turns.take().await.unwrap());
        a.end(Some(&silent()));
        let c = turns.take().await.unwrap();
        let mut next = std::pin::pin!(turns.take());
        let mut last = std::pin::pin!(turns.take());
        assert!(futures::poll!(&mut next).is_pending());
        assert!(futures::poll!(&mut last).is_pending());
        b.end(None);
        let _next = next.await.unwrap();
        assert!(futures::poll!(&mut last).is_pending());
        c.end(Some(&silent()));
        assert!(last.await.is_ok());
    });
}

/// Nor does it count what ended in silence before it began.
#[test]
fn a_wait_does_not_count_the_silence_before_it() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let turns = Turns::new(2);
        let (a, b) = (turns.take().await.unwrap(), turns.take().await.unwrap());
        a.end(Some(&silent()));
        let c = turns.take().await.unwrap();
        let mut next = std::pin::pin!(turns.take());
        let mut last = std::pin::pin!(turns.take());
        assert!(futures::poll!(&mut next).is_pending());
        assert!(futures::poll!(&mut last).is_pending());
        b.end(Some(&silent()));
        let _next = next.await.unwrap();
        assert!(futures::poll!(&mut last).is_pending());
        drop(c);
        assert!(last.await.is_ok());
    });
}

/// A wait that looks late, after an answer and the silence that followed it,
/// counts all of that silence.
#[test]
fn a_wait_counts_all_the_silence_after_the_last_answer() {
    let turns = Turns::new(1);
    let mut context = Context::from_waker(Waker::noop());
    let first = std::pin::pin!(turns.take()).poll(&mut context);
    let Poll::Ready(Ok(first)) = first else {
        panic!("a turn is free");
    };
    let mut waits: Vec<_> = (0..3).map(|_| Box::pin(turns.take())).collect();
    for wait in &mut waits {
        assert!(wait.as_mut().poll(&mut context).is_pending());
    }
    first.end(None);
    for wait in &mut waits[..2] {
        let Poll::Ready(Ok(turn)) = wait.as_mut().poll(&mut context) else {
            panic!("a turn is free");
        };
        turn.end(Some(&silent()));
    }
    let last = waits[2].as_mut().poll(&mut context);
    assert!(matches!(last, Poll::Ready(Err(_))));
}

/// How a download goes, once it has its turn.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    /// It gets its share of what the link brings.
    Moves,
    /// jj-daemon never sends anything.
    Silent,
    /// jj-daemon answers at once with this status.
    Answers(tonic::Code),
}

/// The read of a whole file, `at` seconds after the start.
#[derive(Clone, Copy)]
struct Read {
    at: f64,
    size: u64,
    way: Way,
}

/// How a read ended, and when.
struct End {
    failed: bool,
    at: f64,
}

type Wait<'a, T> = std::pin::Pin<Box<dyn Future<Output = VfsResult<T>> + 'a>>;

/// Reads over a link that brings `rate(t)` bytes a second at the second `t`, in
/// steps of half a second. The downloads that move share it fairly, and each
/// has the deadlines of the real client. `take` waits for a turn, and `end`
/// gives it back.
fn play<'a, T>(
    reads: &[Read],
    rate: impl Fn(f64) -> f64,
    take: impl Fn(&Read) -> Wait<'a, T>,
    end: impl Fn(T, Option<&VfsError>),
) -> Vec<End> {
    const STEP: f64 = 0.5;
    struct Download<T> {
        turn: T,
        read: usize,
        began: f64,
        moved: f64,
        left: f64,
    }
    let silence = CALL_TIMEOUT.as_secs_f64();
    let mut context = Context::from_waker(Waker::noop());
    let mut waiting: Vec<_> = reads.iter().map(take).enumerate().collect();
    let mut running: Vec<Download<T>> = Vec::new();
    let mut ends: Vec<Option<End>> = reads.iter().map(|_| None).collect();
    let mut now = 0.0;
    while ends.iter().any(Option::is_none) {
        assert!(now < 1e6, "it never ends");
        // Until nobody gives a turn back that another one could have.
        loop {
            let before = waiting.len();
            waiting.retain_mut(|(read, wait)| {
                if reads[*read].at > now {
                    return true;
                }
                match wait.as_mut().poll(&mut context) {
                    Poll::Pending => return true,
                    Poll::Ready(Ok(turn)) => running.push(Download {
                        turn,
                        read: *read,
                        began: now,
                        moved: now,
                        left: reads[*read].size as f64,
                    }),
                    Poll::Ready(Err(_)) => {
                        ends[*read] = Some(End {
                            failed: true,
                            at: now,
                        });
                    }
                }
                false
            });
            if waiting.len() == before {
                break;
            }
        }
        let moving = running
            .iter()
            .filter(|one| reads[one.read].way == Way::Moves);
        let share = rate(now) * STEP / moving.count().max(1) as f64;
        now += STEP;
        for mut download in std::mem::take(&mut running) {
            let read = &reads[download.read];
            if read.way == Way::Moves && share > 0.0 {
                download.left -= share;
                download.moved = now;
            }
            let deadline = fetch_deadline(CALL_TIMEOUT, Some(read.size)).as_secs_f64();
            let result = if let Way::Answers(code) = read.way {
                Err(status_to_vfs_error(&tonic::Status::new(code, "no")))
            } else if download.left <= 0.0 {
                Ok(())
            } else if now - download.moved >= silence {
                Err(silent())
            } else if now - download.began >= deadline {
                Err(late())
            } else {
                running.push(download);
                continue;
            };
            ends[download.read] = Some(End {
                failed: result.is_err(),
                at: now,
            });
            end(download.turn, result.as_ref().err());
        }
    }
    ends.into_iter().flatten().collect()
}

/// `count` reads of files of `size` bytes at the second `at`.
fn reads(count: usize, at: f64, size: u64, way: Way) -> Vec<Read> {
    vec![Read { at, size, way }; count]
}

fn failed<'a>(ends: impl IntoIterator<Item = &'a End>) -> usize {
    ends.into_iter().filter(|end| end.failed).count()
}

/// Many reads of files of one size over one link (see [`play`]), all begun at
/// the start.
struct Link<R> {
    files: usize,
    size: u64,
    turns: usize,
    rate: R,
}

/// How many reads failed, and when the last one ended.
#[derive(Debug)]
struct Over {
    failed: usize,
    last: f64,
}

impl<R: Fn(f64) -> f64> Link<R> {
    fn read_all(&self) -> Over {
        let turns = Turns::new(self.turns);
        let ends = play(
            &reads(self.files, 0.0, self.size, Way::Moves),
            &self.rate,
            |_| Box::pin(turns.take()),
            Turn::end,
        );
        Over {
            failed: failed(&ends),
            last: ends.iter().map(|end| end.at).fold(0.0, f64::max),
        }
    }
}

/// Every read of a slow link that moves is served, however many there are.
#[test]
fn a_slow_link_serves_every_read() {
    let kib = 1024.0;
    // The slowest links that the limits are made for.
    for (size, turns, rate) in [
        (512 << 10, SMALL_READS, 32.0 * kib),
        (1 << 20, LARGE_READS, 64.0 * kib),
        (100 << 20, LARGE_READS, 512.0 * kib),
    ] {
        let link = Link {
            files: 64,
            size,
            turns,
            rate: |_| rate,
        };
        let over = link.read_all();
        assert_eq!(over.failed, 0, "{size} bytes: {over:?}");
    }
}

/// A link so slow that no download makes it still moves, so each read gets its
/// turn.
#[test]
fn a_download_that_is_too_slow_ends_no_wait() {
    let link = Link {
        files: 4 * LIMIT,
        size: 1 << 20,
        turns: LIMIT,
        rate: |_| 1024.0,
    };
    let deadline = fetch_deadline(CALL_TIMEOUT, Some(1 << 20)).as_secs_f64();
    let over = link.read_all();
    assert_eq!(over.failed, 4 * LIMIT);
    assert_eq!(over.last, 4.0 * deadline);
}

/// On a link that stops, no read waits longer than two call deadlines from
/// then on.
#[test]
fn a_link_that_stops_ends_every_read_soon() {
    for stops in [0.0, 30.0] {
        let link = Link {
            files: 256,
            size: 400 << 10,
            turns: SMALL_READS,
            rate: |now| if now < stops { 262144.0 } else { 0.0 },
        };
        let over = link.read_all();
        let bound = 2.0 * CALL_TIMEOUT.as_secs_f64();
        assert!(over.last <= stops + bound, "{over:?}");
        assert!(over.failed > 200, "{over:?}");
    }
}

/// A shorter pause costs no read. A longer one costs those that saw it, and the
/// ones that got a turn meanwhile go on.
#[test]
fn a_link_that_comes_back_goes_on() {
    let pause = |seconds: f64| Link {
        files: 256,
        size: 400 << 10,
        turns: SMALL_READS,
        rate: move |now| {
            if (30.0..30.0 + seconds).contains(&now) {
                0.0
            } else {
                262144.0
            }
        },
    };
    assert_eq!(pause(9.0).read_all().failed, 0);
    let served = 256 - pause(15.0).read_all().failed;
    assert!(served > 2 * SMALL_READS, "{served}");
}

/// jj-daemon is there when it answers, whatever it says.
#[test]
fn a_deadline_that_jj_daemon_reports_ends_no_wait() {
    let turns = Turns::new(SMALL_READS);
    let late = Way::Answers(tonic::Code::DeadlineExceeded);
    let mut all = reads(SMALL_READS, 0.0, 400 << 10, late);
    all.extend(reads(100, 0.0, 400 << 10, Way::Moves));
    let ends = play(&all, |_| 1048576.0, |_| Box::pin(turns.take()), Turn::end);
    let good = failed(&ends[SMALL_READS..]);
    assert_eq!(good, 0, "good reads failed, of 100");
}

/// Files that jj-daemon never answers for fail alone, as long as a download
/// that ran before the others came still moves.
#[test]
fn silent_downloads_end_no_wait_while_an_older_one_moves() {
    let failures = [SMALL_READS - 1, 2 * SMALL_READS, 5 * SMALL_READS].map(|count| {
        let turns = Turns::new(SMALL_READS);
        let mut all = reads(1, 0.0, 100 << 20, Way::Moves);
        // The silent ones begin after these have worked.
        all.extend(reads(SMALL_READS - 1, 0.0, 1 << 20, Way::Moves));
        all.extend(reads(count, 0.0, 1 << 20, Way::Silent));
        all.extend(reads(64, 0.5, 1 << 20, Way::Moves));
        let ends = play(&all, |_| 1048576.0, |_| Box::pin(turns.take()), Turn::end);
        failed(&ends) - count
    });
    assert_eq!(failures, [0; 3], "good reads failed, of 72");
}

/// A pause a little longer than a call deadline costs the reads that had a turn
/// in it, and none that waited.
#[test]
fn a_short_pause_ends_no_wait() {
    // At the start, and after something moved.
    let failures = [0.0, 5.0].map(|start| {
        let turns = Turns::new(SMALL_READS);
        let pause = start..start + CALL_TIMEOUT.as_secs_f64() + 0.5;
        let ends = play(
            &reads(300, 0.0, 400 << 10, Way::Moves),
            |now| if pause.contains(&now) { 0.0 } else { 1048576.0 },
            |_| Box::pin(turns.take()),
            Turn::end,
        );
        failed(&ends)
    });
    assert!(
        failures.iter().all(|failed| *failed <= SMALL_READS),
        "{failures:?} of 300"
    );
}

/// Once jj-daemon stands still, no read takes more than two call deadlines,
/// whenever it came.
#[test]
fn a_frozen_jj_daemon_ends_every_read_soon() {
    for stops in [0.0, 7.5, 30.0] {
        let turns = Turns::new(SMALL_READS);
        let all: Vec<_> = (0..240)
            .flat_map(|n| reads(1, f64::from(n) / 4.0, 400 << 10, Way::Moves))
            .collect();
        let ends = play(
            &all,
            |now| if now < stops { 1048576.0 } else { 0.0 },
            |_| Box::pin(turns.take()),
            Turn::end,
        );
        let took = all
            .iter()
            .zip(&ends)
            .map(|(read, end)| end.at - read.at.max(stops));
        let longest = took.fold(0.0, f64::max);
        // The times are rounded up to the half second.
        assert!(
            longest <= 2.0 * CALL_TIMEOUT.as_secs_f64() + 0.5,
            "{longest} s"
        );
    }
}

/// The same with the turns that the reads of a workspace take.
fn play_all(all: &[Read], rate: impl Fn(f64) -> f64) -> Vec<End> {
    let turns = ContentTurns::new();
    play(
        all,
        rate,
        |read| {
            let size = read.size;
            Box::pin(turns.take(size))
        },
        ContentTurn::end,
    )
}

/// Reads of large files do not wait until a huge one is here, however many of
/// those there are.
#[test]
fn huge_files_leave_turns_for_the_other_large_ones() {
    for huge in [LARGE_READS, 5 * LARGE_READS] {
        let mut all = reads(huge, 0.0, 1 << 30, Way::Moves);
        all.extend(reads(64, 1.0, 600 << 10, Way::Moves));
        let ends = play_all(&all, |_| 8388608.0);
        assert_eq!(failed(&ends), 0);
        let last = ends[huge..].iter().map(|end| end.at).fold(0.0, f64::max);
        assert!(
            last < 60.0,
            "the last of 64 files of 600 KiB came after {last} s"
        );
    }
}

/// Once jj-daemon stands still, a read takes no more than two call deadlines.
/// Of the huge ones, which wait twice, a few take up to three. The sizes come
/// in every order.
#[test]
fn a_frozen_jj_daemon_ends_huge_reads_soon_too() {
    let (small, large, huge) = (400 << 10, 600 << 10, 1 << 30);
    // The times are rounded up to the half second.
    let deadlines = |count: f64| count * CALL_TIMEOUT.as_secs_f64() + 0.5;
    for sizes in [
        vec![huge],
        vec![huge, large],
        vec![large, huge, huge, huge],
        vec![huge, small, huge, large, huge, huge, huge],
    ] {
        for stops in [0.0, 7.5, 30.0] {
            let all: Vec<_> = (0..240)
                .flat_map(|n| {
                    let size = sizes[n % sizes.len()];
                    reads(1, n as f64 / 4.0, size, Way::Moves)
                })
                .collect();
            let ends = play_all(&all, |now| if now < stops { 8388608.0 } else { 0.0 });
            let mut late = 0;
            for (read, end) in all.iter().zip(&ends) {
                let took = end.at - read.at.max(stops);
                if took > deadlines(2.0) {
                    late += 1;
                    assert!(read.size == huge && took <= deadlines(3.0), "{took} s");
                }
            }
            assert!(late <= 2, "{late} of 240, {sizes:?} until {stops} s");
        }
    }
}
