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
//! How a stop settles: it gives jj-daemon time to record the changes that no
//! checkout has retired, and says what is left. Made for both binaries.
//!
//! 1. [`settle_before_unmount`], while the mount and the `Control` stream live.
//! 2. The unmount, and the same again if something was written meanwhile.
//! 3. [`close_for_good`], and only then the end of the `Control` stream.
//! 4. [`stopped`] gives the exit status.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use core_vfs::core_vfs::error::VfsResult;

use crate::cas::TreeId;
use crate::control::DirtySignal;
use crate::overlay::CheckoutPhase;
use crate::overlay::Overlay;
use crate::snapshot::ChangesLeft;
use crate::startup::Signals;

/// Who knows the changes that a stop would leave behind.
pub trait CountsChanges: Send + Sync {
    /// See [`ChangesLeft`]. `None` if only jj-daemon could help to tell. Asks
    /// it for nothing, but may wait for a lock that a checkout holds while it
    /// does.
    fn changes_left(&self) -> VfsResult<Option<ChangesLeft>>;

    /// What becomes of them.
    fn at_the_next_start(&self) -> NextStart;
}

/// What the next start does with the changes that a stop left behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextStart {
    /// It moves them to `lost-*`.
    MovesThem,
    /// It shows new and edited files at their places again.
    ShowsThem,
}

/// The exit status of a stop that left changes behind: ones that no checkout
/// has retired, whether jj-daemon did not snapshot them, or did but its
/// checkout did not come; ones whose checkout's answer was lost; or ignored
/// files that a checkout may have made changes and no snapshot could check.
/// The next start moves changes to `lost-*` or shows them again, see
/// [`NextStart`], and shows ignored files in place.
///
/// Status 0 means that none of these is left: every change is in a commit that
/// a checkout brought back, or was undone, and that checkout's answer has left.
pub const EXIT_CHANGES_LEFT: u8 = 3;

/// How serving ended, when it ended without an error or left changes behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopped {
    Clean,
    ChangesLeft,
}

/// How a stop ended whose session ended with `result`. Changes left behind
/// decide the exit status, as the user can still put them back; an error is
/// then only printed.
pub fn stopped(result: VfsResult<()>, settled: bool) -> VfsResult<Stopped> {
    if settled {
        return result.map(|()| Stopped::Clean);
    }
    if let Err(error) = result {
        eprintln!("jjfsd: {error}");
    }
    Ok(Stopped::ChangesLeft)
}

/// What [`settle_before_unmount`] works with.
pub struct Settle<'a> {
    pub handler: &'a Arc<dyn CountsChanges>,
    pub overlay: &'a Overlay,
    pub attach_state: &'a DirtySignal,
    pub state_dir: &'a Path,
    pub wait: Duration,
    /// Why there is no `Control` stream, if there is none, for the warning.
    pub detached: &'static str,
    pub signals: &'a mut Signals,
}

/// The reason a settle gives when no `Control` stream is attached.
pub const NOT_ATTACHED: &str = "jj-daemon is not attached";

/// The reason after the `Control` stream ended for good (jj-daemon refused
/// the workspace, or the stream's task died; the error is logged above).
pub const CONTROL_ENDED: &str = "the Control stream ended";

/// After a shutdown signal, gives jj-daemon a bounded chance to snapshot the
/// writes no checkout has retired, so they reach a commit instead of `lost-*`.
/// The mount keeps serving meanwhile. Returns at once when there are none,
/// when no `Control` stream is attached or it detaches, or on a second
/// signal. The wait ends after `wait`, but not while jj-daemon's request is
/// unanswered or a snapshot it answered still waits for its checkout (jj-daemon
/// publishes on the checkout's answer); that extension stops at three times
/// `wait`. Returns whether nothing is left to snapshot (see [`is_settled`]);
/// otherwise it has closed checkouts (see [`give_up`]) and warned.
///
/// The writes are not all: a checkout can turn an ignored file into a change
/// without a write. Whether it did is for a snapshot to find out, as only
/// that may read rule files from jj-daemon under the store lock. So the stop
/// asks jj-daemon for one, as for a write, at the start and once after each
/// checkout that raises the question. One that finds no change ends the wait.
pub async fn settle_before_unmount(settle: Settle<'_>) -> bool {
    let Settle {
        handler,
        overlay,
        attach_state,
        state_dir,
        wait,
        detached,
        signals,
    } = settle;
    // The checkout that retires a snapshot's entries makes the overlay clean
    // before its `CheckoutDone` leaves, and jj-daemon publishes only on
    // receipt: settled means both.
    let settled = || is_settled(overlay, attach_state);
    // From here on, every announcement asks jj-daemon to snapshot at once:
    // its interval, or a failed snapshot's backoff of up to 30 s, would
    // outlast the wait.
    attach_state.mark_stopping();
    if settled() {
        return true;
    }
    let give_up = async |known, reason, signals: &mut Signals| {
        give_up(
            handler,
            overlay,
            attach_state,
            state_dir,
            known,
            reason,
            signals,
        )
        .await
    };
    // Nothing will ever send that answer: waiting for it is useless.
    if checkout_answer_lost(overlay, attach_state) {
        return give_up(None, ANSWER_LOST, signals).await;
    }
    // An earlier stop closed checkouts, so no snapshot can settle now.
    if overlay.checkouts_closed() {
        return give_up(None, "an earlier wait already gave up", signals).await;
    }
    // The reasons to look at the ignored files that the first notice below
    // covers. A checkout may add one from here on.
    let mut announced = overlay.classifier().examinations_asked();
    let started = tokio::time::Instant::now();
    let deadline = started + wait;
    let hard_deadline = started + wait * 3;
    // The count walks the store under its lock, which a checkout holds
    // across its `ReadTree` calls: bound it like the wait.
    let known = tokio::select! {
        counted = count_changes(handler) => counted,
        () = signals.recv() => return give_up(None, SECOND_SIGNAL, signals).await,
        () = tokio::time::sleep_until(deadline) => {
            return give_up(None, TIMED_OUT, signals).await;
        }
    };
    if settled() {
        return true;
    }
    if !attach_state.is_attached() {
        return give_up(known, detached, signals).await;
    }
    // On stderr whatever the log filter: a user who stopped jjfsd sees why
    // it has not exited yet, and how to stop it at once.
    if known.is_some_and(|left| left.count == 0) && overlay.classifier().examination_due() {
        overlay.reannounce();
        eprintln!(
            "jjfsd: waiting up to {}s for jj-daemon to check whether ignored files are still \
             ignored; signal again to unmount without waiting for jj-daemon",
            wait.as_secs_f64(),
        );
    } else if known.is_some_and(|left| left.count == 0) {
        // Every write is in a snapshot already; jj-daemon is still busy with
        // it, or its checkout's answer has not left.
        eprintln!(
            "jjfsd: waiting up to {}s for jj-daemon to finish recording the last snapshot; signal \
             again to unmount without waiting for jj-daemon",
            wait.as_secs_f64(),
        );
    } else {
        // jj-daemon may already have an announcement queued behind its
        // throttle; this one carries `stopping`, so it skips the throttle,
        // and it covers one lost with a broken stream.
        overlay.reannounce();
        eprintln!(
            "jjfsd: waiting up to {}s for jj-daemon to snapshot and check out {}; signal again to \
             unmount without waiting for jj-daemon",
            wait.as_secs_f64(),
            changes(known.map(|left| left.count)),
        );
    }
    // jj-daemon is busy with this workspace: a request unanswered, or a
    // snapshot answered whose checkout has not arrived yet.
    let busy = || attach_state.unanswered_requests() > 0 || attach_state.checkout_due();
    let mut poll = tokio::time::interval(Duration::from_millis(50));
    let reason = loop {
        tokio::select! {
            () = signals.recv() => break SECOND_SIGNAL,
            () = tokio::time::sleep_until(deadline), if !busy() => break TIMED_OUT,
            () = tokio::time::sleep_until(hard_deadline) => {
                break if attach_state.checkout_due() {
                    "jj-daemon snapshotted them, but its checkout did not come in time"
                } else if busy() {
                    "jj-daemon's snapshot or checkout did not finish in time"
                } else {
                    TIMED_OUT
                };
            }
            _ = poll.tick() => {
                if !attach_state.is_attached() {
                    break "jj-daemon detached";
                }
                if checkout_answer_lost(overlay, attach_state) {
                    break ANSWER_LOST;
                }
                // No write announces what a checkout made a change. Once per
                // reason, when the checkout is over: a snapshot that cannot tell
                // would not do better at once.
                let asked = overlay.classifier().examinations_asked();
                if asked != announced && is_recorded(overlay, attach_state) {
                    announced = asked;
                    if overlay.classifier().examination_due() {
                        overlay.reannounce();
                    }
                }
                if settled() {
                    tracing::info!("nothing is left to snapshot; unmounting");
                    return true;
                }
            }
        }
    };
    give_up(known, reason, signals).await
}

/// Ends a wait that did not settle: closes checkouts, so none starts retiring
/// entries that nothing will publish, lets one that is retiring them finish
/// and its answer leave (see [`close_checkouts`]), and then says what is left
/// and where. Returns whether everything was settled after all.
async fn give_up(
    handler: &Arc<dyn CountsChanges>,
    overlay: &Overlay,
    attach_state: &DirtySignal,
    state_dir: &Path,
    known: Option<ChangesLeft>,
    reason: &str,
    signals: &mut Signals,
) -> bool {
    // A snapshot that waits for a frozen jj-daemon once per ignored file fails
    // after the read it is in, and lets go of the store, which the unmount
    // needs. Its changes stay, and are told below.
    overlay.close_fetching();
    if close_checkouts(overlay, attach_state, signals).await == Closed::Pending {
        // At error level: jjfsd's default log filter shows nothing less.
        tracing::error!(
            "unmounting ({reason}) while jj-daemon's checkout of {tree} retires the writes no \
             snapshot had seen, or before its answer left: jj-daemon keeps that checkout pending, \
             publishes it once a jjfsd serves its tree, and merges a snapshot's operation after a \
             jjfsd restart (a command's checkout that jjfsd did not apply is dropped); an older \
             jj-daemon drops it, and the writes it retired may be lost.{stays}",
            tree = checkout_tree(overlay),
            stays = what_stays(handler.at_the_next_start(), state_dir),
        );
        overlay.note_told(overlay.current_generation());
        return false;
    }
    if is_settled(overlay, attach_state) {
        tracing::info!("nothing is left to snapshot; unmounting");
        return true;
    }
    // A second signal asks for a stop at once: no new count then. An earlier
    // count of none is worth nothing once something was written since.
    if reason == SECOND_SIGNAL {
        let known = known.filter(|left| left.count > 0 || overlay.writes_retired());
        return report_left(handler, overlay, state_dir, known, reason);
    }
    say_what_is_left(handler, overlay, state_dir, reason).await
}

/// Counts what is left and says so. Returns whether nothing is. See
/// [`count_within`] for how long the count may take.
async fn say_what_is_left(
    handler: &Arc<dyn CountsChanges>,
    overlay: &Overlay,
    state_dir: &Path,
    reason: &str,
) -> bool {
    let left = count_within(handler, overlay, tokio::time::Instant::now()).await;
    report_left(handler, overlay, state_dir, left, reason)
}

/// The count of a report that `started`, or `None` ("an unknown number") if it
/// is not done in time. Both deadlines count from `started`, once:
/// * At [`FINAL_COUNT_WAIT`] the report gives up if a checkout has the store
///   lock ([`Overlay::checkout_has_store`]): the legacy one reads trees from
///   jj-daemon under it.
/// * Otherwise the count may go on until [`DISK_COUNT_WAIT`] later. Then a
///   count has the lock (this one or an earlier one, in its walk or marking the
///   overlay clean), which asks nobody and waits only for the disk, or nobody
///   has it, and the count takes it next. On `core_vfs` a file operation holds
///   the workspace guard (shared) too, so one that stands still at the disk
///   keeps the count waiting until this deadline as well. A checkout that reads
///   trees outside the lock (`core_vfs`, between its rounds) does not end the
///   wait either. A snapshot whose reads the stop has not closed yet could also
///   hold the lock; this deadline bounds that, and a checkout that takes the
///   lock after the first deadline. So does it a checkout seen between taking
///   the lock and marking it: both checkouts mark it right after they take it,
///   and clear the mark right before they let go, so the report may then wait
///   until the second deadline though the checkout has the lock.
///
/// So a report waits at most 6 s. A stop that gives up reports at most twice
/// (when it gives up, and after the unmount if something was written since),
/// so this adds at most 10 s to the 1 s per report of before. No signal
/// shortens it: the wait for jj-daemon is over by then, and a count given up
/// keeps the store lock, which the end of the mount waits for anyway.
///
/// A count given up keeps running on a blocking thread, with the store lock
/// and its walk guard, and may still write the manifest. If it finds nothing,
/// it marks the overlay clean and deletes the manifest and the origins file,
/// but only for the generation it counted at (`Overlay::mark_clean`): a write
/// since then keeps both and the overlay dirty, so nothing left loses its
/// record. It holds the overlay's state mutex while it deletes them, and the
/// report reads the generation under that mutex: a disk that stands still
/// there holds the report past its deadline, as it holds the end of the mount.
/// The process exit (`shutdown_timeout`) abandons whatever still runs.
async fn count_within(
    handler: &Arc<dyn CountsChanges>,
    overlay: &Overlay,
    started: tokio::time::Instant,
) -> Option<ChangesLeft> {
    let count = count_changes(handler);
    tokio::pin!(count);
    tokio::select! {
        counted = &mut count => counted,
        () = tokio::time::sleep_until(started + FINAL_COUNT_WAIT) => {
            if overlay.checkout_has_store() {
                return None;
            }
            overlay.test_point("report:waits-for-the-disk");
            let deadline = started + FINAL_COUNT_WAIT + DISK_COUNT_WAIT;
            tokio::time::timeout_at(deadline, count).await.unwrap_or(None)
        }
    }
}

/// Warns about what a stop leaves behind, if anything; returns whether nothing
/// is left. The count says nothing of ignored files that no snapshot could
/// check, so those are never "nothing".
fn report_left(
    handler: &Arc<dyn CountsChanges>,
    overlay: &Overlay,
    state_dir: &Path,
    left: Option<ChangesLeft>,
    reason: &str,
) -> bool {
    let unchecked = overlay.classifier().examination_due();
    if left.is_some_and(|left| left.count == 0) && !unchecked {
        return true;
    }
    // "An unknown number of changes" covers what was written until now.
    overlay.note_told(left.map_or_else(|| overlay.current_generation(), |left| left.generation));
    let next_start = handler.at_the_next_start();
    warn_left_behind(left, unchecked, reason, state_dir, next_start);
    false
}

/// Nothing is left to snapshot, and what was is recorded: every mutation is
/// retired, no ignored file waits for a check whether a checkout made it a
/// change, no request is unanswered, and a checkout that retired entries had
/// its answer taken by the transport, on this stream or not at all.
///
/// Retired is not always snapshotted: a walk that found nothing to report
/// retires a file that was made and deleted again. And a file no longer
/// ignored that the kernel writes to directly stays out of sight, with its
/// bytes where a restart finds them, until its last handle closes: then it is
/// announced as a change.
///
/// It does not ask [`Overlay::is_known_clean`]: that is also `false` while
/// such a file is open, and while files that a checkout displaced wait to be
/// cleaned up, neither of which is a change to save.
pub fn is_settled(overlay: &Overlay, attach_state: &DirtySignal) -> bool {
    overlay.nothing_to_snapshot() && is_recorded(overlay, attach_state)
}

/// No request is unanswered, and the last checkout's answer has left.
fn is_recorded(overlay: &Overlay, attach_state: &DirtySignal) -> bool {
    attach_state.unanswered_requests() == 0 && checkout_answered(overlay, attach_state)
}

/// Whether the latest checkout's retired entries are recorded, as far as
/// jjfsd can tell: none is retiring, and one that retired had its answer
/// taken. An answer lost with its stream never counts.
fn checkout_answered(overlay: &Overlay, attach_state: &DirtySignal) -> bool {
    match overlay.checkout_phase() {
        CheckoutPhase::Retiring => false,
        CheckoutPhase::Retired => attach_state.checkout_answer_sent(),
        CheckoutPhase::Idle | CheckoutPhase::Reading => true,
    }
}

/// Whether the latest checkout retired entries and its answer will never be
/// sent: it was not taken, and nothing is unanswered, so it went with a
/// broken stream (the current stream, if any, does not owe it).
fn checkout_answer_lost(overlay: &Overlay, attach_state: &DirtySignal) -> bool {
    if overlay.checkout_phase() != CheckoutPhase::Retired {
        return false;
    }
    // In this order: the outbound side marks an answer sent before it counts
    // it taken, so one taken between the two reads reads as sent.
    let unanswered = attach_state.unanswered_requests();
    unanswered == 0 && !attach_state.checkout_answer_sent()
}

/// Why a stop gives up when [`checkout_answer_lost`].
const ANSWER_LOST: &str = "the answer of jj-daemon's last checkout was lost with its stream";

/// The tree a checkout pending at a stop switches to, for messages.
fn checkout_tree(overlay: &Overlay) -> TreeId {
    overlay
        .checkout_target()
        .unwrap_or_else(|| overlay.root_tree_id())
}

/// How [`close_checkouts`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Closed {
    /// No checkout was pending.
    Settled,
    /// A pending checkout finished and its answer was taken just now.
    Answered,
    /// A checkout is still retiring, or its answer will not reach jj-daemon.
    Pending,
}

/// Stops checkouts from retiring entries (see [`Overlay::close_checkouts`]).
/// A checkout that is retiring entries, or has retired them and whose answer
/// has not been taken, gets at most [`APPLY_WAIT`] to finish and answer: its
/// staging files are gone, so only that answer records the writes. A signal,
/// or the stream gone with the answer untaken, ends that wait at once. If a
/// signal has [cut the stop short](Signals::cut_short) already, the wait is
/// [`CUT_SHORT_APPLY_WAIT`]: that signal came before this wait, so it cannot
/// end it, and whoever sent it wants the stop to end. After a further signal
/// ([`Signals::insisted`]) there is no wait at all.
async fn close_checkouts(
    overlay: &Overlay,
    attach_state: &DirtySignal,
    signals: &mut Signals,
) -> Closed {
    overlay.close_checkouts();
    if checkout_answered(overlay, attach_state) {
        return Closed::Settled;
    }
    if signals.insisted() {
        return Closed::Pending;
    }
    let wait = if signals.cut_short() {
        CUT_SHORT_APPLY_WAIT
    } else {
        APPLY_WAIT
    };
    let deadline = tokio::time::Instant::now() + wait;
    let mut poll = tokio::time::interval(Duration::from_millis(10));
    loop {
        if checkout_answered(overlay, attach_state) {
            return Closed::Answered;
        }
        if checkout_answer_lost(overlay, attach_state) {
            return Closed::Pending;
        }
        tokio::select! {
            () = signals.recv() => break,
            () = tokio::time::sleep_until(deadline) => break,
            _ = poll.tick() => {}
        }
    }
    if checkout_answered(overlay, attach_state) {
        Closed::Answered
    } else {
        Closed::Pending
    }
}

/// The end of a start that a signal stopped before anything was mounted. There
/// can be changes that an earlier jjfsd left. Returns whether there are none,
/// and says what is there.
pub async fn stop_before_the_mount(
    handler: &Arc<dyn CountsChanges>,
    overlay: &Overlay,
    state_dir: &Path,
) -> bool {
    overlay.nothing_to_snapshot()
        || say_what_is_left(handler, overlay, state_dir, NOT_MOUNTED).await
}

/// Runs `refuse`, which has the mount refuse changes once those that have begun
/// are done. They need nothing but the disk. Returns whether that was soon
/// enough: if not, the disk stands still, and a write that it lets go later is
/// answered, but nobody counts it.
pub async fn refuse_changes(refuse: impl FnOnce() + Send + 'static) -> bool {
    const LIMIT: Duration = Duration::from_secs(1);
    let refused = tokio::time::timeout(LIMIT, tokio::task::spawn_blocking(refuse)).await;
    if matches!(refused, Ok(Ok(()))) {
        return true;
    }
    tracing::error!(
        "cannot make the mount refuse changes before the last look, so one that is not done yet \
         may be left behind"
    );
    false
}

/// The last look, after the unmount: nothing waits for jj-daemon from here on,
/// so a checkout that retired entries now would delete their staging files
/// while its answer, and so the operation that records them, is dropped with
/// the stream. Returns whether everything is `settled`, as it was before, and
/// says what is not.
pub async fn close_for_good(
    handler: &Arc<dyn CountsChanges>,
    overlay: &Overlay,
    attach_state: &DirtySignal,
    state_dir: &Path,
    settled: bool,
    signals: &mut Signals,
) -> bool {
    match close_checkouts(overlay, attach_state, signals).await {
        // The transport may have taken the answer only just now (the wait
        // ends as soon as it has): see `ANSWER_GRACE`.
        Closed::Settled if overlay.checkout_phase() == CheckoutPhase::Retired => {
            tokio::time::sleep(ANSWER_GRACE).await;
        }
        Closed::Answered => tokio::time::sleep(ANSWER_GRACE).await,
        Closed::Settled => {}
        // A settle that gave up has said so already.
        Closed::Pending if !settled => {}
        Closed::Pending => {
            tracing::error!(
                "stopping while jj-daemon's checkout of {tree} retires writes, or before its \
                 answer left: jj-daemon keeps that checkout pending, publishes it once a jjfsd \
                 serves its tree, and merges a snapshot's operation after a jjfsd restart (a \
                 command's checkout that jjfsd did not apply is dropped); an older jj-daemon \
                 drops it, and those writes may be lost",
                tree = checkout_tree(overlay),
            );
            return false;
        }
    }
    // A checkout may have come between the settle's last look and the close
    // above, and have made a change of an ignored file. And a program can have
    // written, if the end of the session was not waited for.
    if settled && !overlay.nothing_to_snapshot() {
        let reason = if overlay.writes_retired() {
            CHECKOUT_AT_THE_END
        } else {
            WRITTEN_AFTER_THE_WAIT
        };
        return say_what_is_left(handler, overlay, state_dir, reason).await;
    }
    // A process that still used the mount wrote after the settle gave up. The
    // session is over, so this is the last word on what is left.
    if !settled && overlay.changed_since_told() {
        say_what_is_left(handler, overlay, state_dir, WRITTEN_AT_THE_END).await;
    }
    settled
}

/// [`close_for_good`] for a stop whose programs may still write: first `refuse`
/// (see [`refuse_changes`]). A refusal that is not done in time makes the stop
/// unsettled, but not before the last look: that look is still told that the
/// settles had `settled` everything, so it warns of a checkout that may lose
/// writes, which no settle that gave up has warned of.
pub async fn refuse_then_close_for_good(
    refuse: impl FnOnce() + Send + 'static,
    handler: &Arc<dyn CountsChanges>,
    overlay: &Overlay,
    attach_state: &DirtySignal,
    state_dir: &Path,
    settled: bool,
    signals: &mut Signals,
) -> bool {
    let refused = refuse_changes(refuse).await;
    close_for_good(handler, overlay, attach_state, state_dir, settled, signals).await && refused
}

/// How long the stop lets an answer the transport just took reach the socket
/// before it drops the connection. A precaution: "taken" means that the
/// connection's tasks hold the answer, not that they wrote it, and dropping
/// them first would lose it. No test shows such a loss (they all pass without
/// this), and a jj-daemon that does not read is not covered: a full socket
/// can hold the answer back for longer.
const ANSWER_GRACE: Duration = Duration::from_millis(200);

/// How long a stop waits for a checkout that is retiring entries, or for its
/// answer. Retiring is local work with no RPC. But the answer also waits until
/// the kernel has forgotten what it cached, and that may wait for a program
/// that reads. With core_vfs that can take longer than this, and then the stop
/// reports changes left (status 3) though the checkout has them.
const APPLY_WAIT: Duration = Duration::from_secs(5);

/// [`APPLY_WAIT`] once a signal has cut the stop short. Enough for a checkout
/// that is about to answer, as retiring is local work; short, as the user
/// asked for the end, like `FORGETTING` in jjfsd. A checkout that waits for
/// the kernel to forget, which waits for a program, does not finish in either.
const CUT_SHORT_APPLY_WAIT: Duration = Duration::from_secs(1);

const SECOND_SIGNAL: &str = "a second signal cut the wait short";
const TIMED_OUT: &str = "jj-daemon did not snapshot them in time";
const CHECKOUT_AT_THE_END: &str = "a checkout came when the wait was over";
const WRITTEN_AFTER_THE_WAIT: &str = "they came when the wait was over";
const WRITTEN_AT_THE_END: &str = "some came after the first count";
const NOT_MOUNTED: &str = "jj-daemon had not sent its settings yet";

/// How long the count after an unsuccessful wait may take while a checkout
/// runs (see [`count_within`]).
const FINAL_COUNT_WAIT: Duration = Duration::from_secs(1);

/// How much longer than [`FINAL_COUNT_WAIT`] a report's count may take when no
/// checkout runs (see [`count_within`]). Local work with no RPC, like a
/// retiring checkout, so the same as [`APPLY_WAIT`]. On a disk whose syncs take
/// 0.7 s, a count's three syncs take about 2 s. This bounds only the report:
/// the rest of the stop has its own limits (`--shutdown-wait`, [`APPLY_WAIT`],
/// `DETACH_WAIT`).
const DISK_COUNT_WAIT: Duration = APPLY_WAIT;

/// "1 change", "3 changes", or "changes" when the count is unknown.
fn changes(count: Option<usize>) -> String {
    match count {
        Some(1) => "1 change".to_owned(),
        Some(count) => format!("{count} changes"),
        None => "changes".to_owned(),
    }
}

/// Says how many changes leave the workspace, and where their bytes go, and
/// whether ignored files are `unchecked`. One message, whatever is left.
fn warn_left_behind(
    left: Option<ChangesLeft>,
    unchecked: bool,
    reason: &str,
    state_dir: &Path,
    next_start: NextStart,
) {
    const MAYBE: &str = "a checkout may have made some of them changes, and no snapshot could \
                         tell. They stay in place, and the next jjfsd start shows them there";
    if unchecked && left.is_some_and(|left| left.count == 0) {
        tracing::error!("unmounting, but ignored files could not be checked ({reason}): {MAYBE}.");
        return;
    }
    let count = match left {
        None => "an unknown number of changes".to_owned(),
        Some(left) => changes(Some(left.count)),
    };
    let mut also = match left {
        Some(left) if left.kept_in_place > 0 && next_start == NextStart::MovesThem => format!(
            " Except {kept} of them, in files that were ignored until the last checkout: those \
             stay in place, and the next jjfsd start shows them there.",
            kept = left.kept_in_place,
        ),
        _ => String::new(),
    };
    if unchecked {
        also.push_str(&format!(
            " Also, ignored files could not be checked: {MAYBE}."
        ));
    }
    let lost = state_dir.join("lost-<unix seconds>");
    let lost = lost.display();
    let what_follows = match next_start {
        NextStart::MovesThem => format!(
            "; they leave the workspace. The written bytes stay in {staging}, and the next jjfsd \
             start moves them to {lost} where they can be put back by hand:",
            staging = state_dir.join("staging").display(),
        ),
        NextStart::ShowsThem => format!(
            ".{bytes} The next jjfsd start shows new and edited files again; what has no place \
             any more is kept in {lost}. Renames and deletions of files that jj has may be \
             undone. If anything goes to {lost},",
            bytes = where_bytes_are(state_dir),
        ),
    };
    // At error level: jjfsd's default log filter shows nothing less.
    tracing::error!(
        "unmounting with {count} that jj-daemon has not snapshotted and checked out \
         ({reason}){what_follows} `{manifest}` there lists the changes with their paths, \
         deletions and renames included, and `{origins}` the path of each staging file.{also}",
        manifest = crate::manifest::MANIFEST,
        origins = crate::manifest::ORIGINS,
    );
}

/// Where the changes are that a checkout did not retire, and what becomes of
/// them.
fn what_stays(next_start: NextStart, state_dir: &Path) -> String {
    let lost = state_dir.join("lost-<unix seconds>");
    let lost = lost.display();
    match next_start {
        NextStart::MovesThem => format!(
            " What is left stays in {staging}, and the next jjfsd start moves it to {lost}.",
            staging = state_dir.join("staging").display(),
        ),
        NextStart::ShowsThem => format!(
            "{bytes} The next jjfsd start shows what is left again, or moves it to {lost}.",
            bytes = where_bytes_are(state_dir),
        ),
    }
}

/// Names the directories of the state directory that hold bytes, if any do. A
/// new or edited file has them in the first one, if it may stay at its place.
fn where_bytes_are(state_dir: &Path) -> String {
    let holds_any =
        |dir: &PathBuf| std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some());
    let dirs = ["overlay/data", "staging"].map(|dir| state_dir.join(dir));
    let dirs = dirs.iter().filter(|dir| holds_any(dir));
    let dirs: Vec<_> = dirs.map(|dir| dir.display().to_string()).collect();
    if dirs.is_empty() {
        return String::new();
    }
    format!(" The written bytes stay in {}.", dirs.join(" and "))
}

/// The changes a snapshot would report now, or `None` if nobody can tell.
/// The walk keeps its blocking thread if the caller stops waiting.
async fn count_changes(handler: &Arc<dyn CountsChanges>) -> Option<ChangesLeft> {
    let handler = Arc::clone(handler);
    // The walk locks the inode store, so it leaves the runtime threads.
    match tokio::task::spawn_blocking(move || handler.changes_left()).await {
        Ok(Ok(left)) => left,
        Ok(Err(error)) => {
            tracing::error!(%error, "cannot count the changes left");
            None
        }
        Err(error) => {
            tracing::error!(%error, "cannot count the changes left");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use core_vfs::core_vfs::clock::RealClock;
    use core_vfs::core_vfs::error::VfsError;
    use core_vfs::core_vfs::user_context::UserContext;
    use core_vfs_reimpl::vfs_core::VfsCore;

    use super::*;
    use crate::backends::jj_directory::root_directory;
    use crate::backends::jj_directory::root_extensions;
    use crate::cas::CasClient;
    use crate::cas::WorkspaceRef;
    use crate::checkout::JjControlHandler;
    use crate::core_backends::test_support::Fixture;
    use crate::core_backends::test_support::changed_fixture;
    use crate::overlay::StoreWalk;

    /// What a stop works on, with no mount and no jj-daemon.
    struct Stop {
        runtime: tokio::runtime::Runtime,
        state_dir: tempfile::TempDir,
        attach_state: DirtySignal,
        receiver: crate::control::DirtyReceiver,
        overlay: Arc<Overlay>,
        handler: Arc<dyn CountsChanges>,
        signals: Signals,
        /// The runtime of the workspace of [`Self::on_core_vfs`].
        workspace: Option<Fixture>,
    }

    impl Stop {
        /// One of the default jjfsd, and one of that on `core_vfs`.
        fn both() -> [Self; 2] {
            [Self::on_the_reimplementation(), Self::on_core_vfs()]
        }

        fn on_the_reimplementation() -> Self {
            let cas = Arc::new(crate::fake_cas::FakeCas::new());
            let root = cas.insert_tree(vec![]);
            Self::with(root.clone(), |overlay, runtime| {
                let workspace = WorkspaceRef::new("repo", "default");
                let client: Arc<dyn CasClient> = cas;
                let mut extensions = root_extensions(client.clone(), workspace.clone(), None);
                extensions.insert(Arc::clone(overlay));
                let core = Arc::new(VfsCore::new(
                    Box::new(root_directory(root)),
                    UserContext::new(1000, 1000),
                    extensions,
                    Arc::new(RealClock),
                    runtime.handle().clone(),
                ));
                let handler = JjControlHandler::new(core, Arc::clone(overlay), client, workspace);
                (Arc::new(handler), None)
            })
        }

        fn on_core_vfs() -> Self {
            Self::on_core_vfs_with(|_| vec![])
        }

        /// On `core_vfs`, with `entries` in the root directory.
        fn on_core_vfs_with(
            entries: impl FnOnce(&crate::fake_cas::FakeCas) -> Vec<crate::cas::TreeEntry>,
        ) -> Self {
            let root = crate::fake_cas::FakeCas::new().insert_tree(vec![]);
            Self::with(root, |overlay, _| {
                let fixture = changed_fixture(overlay, entries);
                (fixture.workspace.clone(), Some(fixture))
            })
        }

        fn with(
            root: crate::cas::TreeId,
            make: impl FnOnce(
                &Arc<Overlay>,
                &tokio::runtime::Runtime,
            ) -> (Arc<dyn CountsChanges>, Option<Fixture>),
        ) -> Self {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let state_dir = tempfile::tempdir().unwrap();
            let (attach_state, receiver) = DirtySignal::new();
            let overlay = Overlay::new(state_dir.path(), root, attach_state.clone());
            let overlay = Arc::new(overlay.unwrap());
            let (handler, workspace) = make(&overlay, &runtime);
            let signals = {
                let _guard = runtime.enter();
                Signals::install().unwrap()
            };
            Self {
                runtime,
                state_dir,
                attach_state,
                receiver,
                overlay,
                handler,
                signals,
                workspace,
            }
        }

        /// An ignored file that nothing raised a question about.
        fn add_ignored_file(&self) {
            self.overlay.classifier().mark_ignored(
                core_vfs_reimpl::types::INodeNo::from(100),
                core_vfs_reimpl::types::INodeNo::ROOT,
                "build.log".into(),
                crate::overlay_index::Persist {
                    kind: crate::overlay_index::PersistKind::Symlink,
                    data: "elsewhere".to_owned(),
                    perm: None,
                },
            );
        }
    }

    /// A checkout that slips in after the settle's last look can leave an
    /// ignored file that no snapshot has checked: the stop is not clean.
    #[test]
    fn a_checkout_after_the_last_look_is_not_overlooked() {
        for stop in Stop::both() {
            stop.add_ignored_file();
            let mut signals = stop.signals;
            let mut close = || {
                stop.runtime.block_on(close_for_good(
                    &stop.handler,
                    &stop.overlay,
                    &stop.attach_state,
                    stop.state_dir.path(),
                    true,
                    &mut signals,
                ))
            };
            assert!(close());
            // What a checkout does that brings other rules.
            stop.overlay.classifier().mark_rules_changed();
            assert!(!close());
        }
    }

    /// An ignored file that a checkout made a change while a program had it
    /// open is one from its last close on. No snapshot has seen it, so the
    /// stop is not clean, although the count finds nothing.
    #[test]
    fn a_file_released_before_the_stop_is_not_overlooked() {
        for stop in Stop::both() {
            let ino = core_vfs_reimpl::types::INodeNo::from(100);
            let classifier = stop.overlay.classifier();
            classifier.mark_ignored(
                ino,
                core_vfs_reimpl::types::INodeNo::ROOT,
                "x.o".into(),
                crate::overlay_index::Persist {
                    kind: crate::overlay_index::PersistKind::File { executable: false },
                    data: "bytes".to_owned(),
                    perm: None,
                },
            );
            assert!(classifier.hold(ino));
            assert!(!classifier.unmark(ino), "it waits for its handle");
            // The end of the last handle.
            assert!(classifier.release_hold(ino));
            stop.overlay.record_mutation();
            let (attach_state, mut signals) = (&stop.attach_state, stop.signals);
            let settled = stop.runtime.block_on(settle_before_unmount(Settle {
                handler: &stop.handler,
                overlay: &stop.overlay,
                attach_state,
                state_dir: stop.state_dir.path(),
                wait: Duration::from_secs(60),
                detached: NOT_ATTACHED,
                signals: &mut signals,
            }));
            assert!(!settled, "nobody has snapshotted the file");
        }
    }

    /// A checkout during the wait that raises the question about ignored files
    /// is told to jj-daemon only once its answer has left: a notice before that
    /// would ask for a snapshot in the middle of it.
    #[test]
    fn a_notice_after_a_checkout_waits_for_its_answer() {
        for stop in Stop::both() {
            stop.add_ignored_file();
            let (overlay, attach_state) = (&*stop.overlay, &stop.attach_state);
            let (mut receiver, mut signals) = (stop.receiver, stop.signals);
            // The question is there from the start, and a request is running.
            overlay.classifier().mark_rules_changed();
            attach_state.attach_for_tests(1);
            let settle = settle_before_unmount(Settle {
                handler: &stop.handler,
                overlay,
                attach_state,
                state_dir: stop.state_dir.path(),
                wait: Duration::from_secs(60),
                detached: NOT_ATTACHED,
                signals: &mut signals,
            });
            let script = async {
                // The first notice: the wait has begun.
                assert!(receiver.recv().await);
                // The checkout has raised the question again, its answer is out
                // not before `attach_for_tests(0)`.
                overlay.classifier().mark_rules_changed();
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert_eq!(receiver.try_recv(), None, "a notice before the answer");
                attach_state.attach_for_tests(0);
                let notice = tokio::time::timeout(Duration::from_secs(30), receiver.recv());
                assert_eq!(notice.await, Ok(true), "no notice after the answer");
            };
            stop.runtime.block_on(async {
                // Biased, so that the wait has seen every tick of the sleep
                // first.
                tokio::select! {
                    biased;
                    settled = settle => panic!("the wait ended: {settled}"),
                    () = script => {}
                }
            });
        }
    }

    /// A process that still used the mount wrote after the wait was given up,
    /// and what was said then. The last look says so.
    #[test]
    fn a_write_after_the_wait_was_given_up_is_told_of() {
        for stop in Stop::both() {
            // Something that is left for sure.
            stop.add_ignored_file();
            stop.overlay.classifier().mark_rules_changed();
            stop.overlay.note_told(stop.overlay.current_generation());
            stop.overlay.record_mutation();
            assert!(stop.overlay.changed_since_told());
            let mut signals = stop.signals;
            let settled = stop.runtime.block_on(close_for_good(
                &stop.handler,
                &stop.overlay,
                &stop.attach_state,
                stop.state_dir.path(),
                false,
                &mut signals,
            ));
            assert!(!settled);
            assert!(!stop.overlay.changed_since_told(), "nobody was told");
        }
    }

    /// Where a fake count waits, with the store lock.
    #[derive(Clone, Copy, Debug)]
    enum Waits {
        /// In its walk: the manifest and its syncs.
        InItsWalk,
        /// After its walk: deleting the manifest when it marks the overlay
        /// clean.
        AfterItsWalk,
    }

    /// A count that takes `store`, if any, says so on `entered`, if any, and
    /// then waits `hold` where `waits` says, or until the test drops the
    /// sender of `release`.
    struct SlowCount {
        overlay: Arc<Overlay>,
        store: Option<Arc<std::sync::Mutex<()>>>,
        entered: Option<std::sync::mpsc::Sender<()>>,
        waits: Waits,
        hold: Duration,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl SlowCount {
        fn new(
            overlay: &Arc<Overlay>,
            waits: Waits,
            hold: Duration,
        ) -> (Self, std::sync::mpsc::Sender<()>) {
            let (sender, release) = std::sync::mpsc::channel();
            let count = Self {
                overlay: overlay.clone(),
                store: None,
                entered: None,
                waits,
                hold,
                release: std::sync::Mutex::new(release),
            };
            (count, sender)
        }

        fn hold(&self) {
            let release = self.release.lock().unwrap();
            let _ = release.recv_timeout(self.hold);
        }
    }

    impl CountsChanges for SlowCount {
        fn changes_left(&self) -> VfsResult<Option<ChangesLeft>> {
            let _store = self.store.as_ref().map(|store| store.lock().unwrap());
            if let Some(entered) = &self.entered {
                let _ = entered.send(());
            }
            match self.waits {
                Waits::InItsWalk => {
                    let _walk = self.overlay.begin_walk(StoreWalk::Count);
                    self.hold();
                }
                Waits::AfterItsWalk => {
                    drop(self.overlay.begin_walk(StoreWalk::Count));
                    self.hold();
                }
            }
            // Older than the overlay: the stop notes it as what it told.
            Ok(Some(ChangesLeft {
                count: 1,
                kept_in_place: 0,
                generation: 0,
            }))
        }

        fn at_the_next_start(&self) -> NextStart {
            NextStart::ShowsThem
        }
    }

    /// Runs the report of a stop that gave up with `count`. Returns whether
    /// it said the count (not "an unknown number") and how long it took.
    fn report(stop: &Stop, count: SlowCount) -> (bool, Duration) {
        let handler: Arc<dyn CountsChanges> = Arc::new(count);
        let started = std::time::Instant::now();
        let nothing_left = stop.runtime.block_on(say_what_is_left(
            &handler,
            &stop.overlay,
            stop.state_dir.path(),
            TIMED_OUT,
        ));
        assert!(!nothing_left);
        // An unknown count covers every change up to now.
        (stop.overlay.changed_since_told(), started.elapsed())
    }

    /// Starts `waits` on a thread of its own with `store`, as a count that an
    /// earlier report gave up, and returns once it has the store.
    fn earlier_count(
        stop: &Stop,
        store: &Arc<std::sync::Mutex<()>>,
        waits: Waits,
    ) -> (std::thread::JoinHandle<()>, std::sync::mpsc::Sender<()>) {
        let (mut count, release) = SlowCount::new(&stop.overlay, waits, FINAL_COUNT_WAIT * 2);
        let (entered, has_store) = std::sync::mpsc::channel();
        count.store = Some(store.clone());
        count.entered = Some(entered);
        let thread = std::thread::spawn(move || drop(count.changes_left()));
        let started = has_store.recv_timeout(Duration::from_secs(10));
        started.expect("the earlier count did not start");
        (thread, release)
    }

    /// The stop's count, behind `store`.
    fn count_behind(stop: &Stop, store: &Arc<std::sync::Mutex<()>>) -> SlowCount {
        let (mut count, _) = SlowCount::new(&stop.overlay, Waits::InItsWalk, Duration::ZERO);
        count.store = Some(store.clone());
        count
    }

    /// A count that waits for a slow disk is said after the first deadline
    /// too, but not after the second.
    #[test]
    fn a_count_that_waits_for_the_disk_is_waited_for_until_the_deadline() {
        let slow = FINAL_COUNT_WAIT * 2;
        let stuck = FINAL_COUNT_WAIT + DISK_COUNT_WAIT + Duration::from_secs(1);
        for (waits, hold, is_said) in [
            (Waits::InItsWalk, slow, true),
            (Waits::AfterItsWalk, slow, true),
            (Waits::InItsWalk, stuck, false),
        ] {
            let stop = Stop::on_core_vfs();
            stop.overlay.record_mutation();
            let (count, release) = SlowCount::new(&stop.overlay, waits, hold);
            let (said, took) = report(&stop, count);
            drop(release);
            let what = format!("waits {waits:?} for {hold:?}");
            assert_eq!(said, is_said, "{what}");
            if !is_said {
                assert!(took < hold, "{what}: {took:?}");
            }
        }
    }

    /// The settle's first count was given up at `--shutdown-wait`, in its walk
    /// or as it marks the overlay clean, and still has the store. The stop's
    /// count waits for the store behind it: only the disk holds it up.
    #[test]
    fn a_count_behind_a_given_up_count_is_waited_for() {
        for waits in [Waits::InItsWalk, Waits::AfterItsWalk] {
            let stop = Stop::on_core_vfs();
            stop.overlay.record_mutation();
            let store = Arc::new(std::sync::Mutex::new(()));
            let (earlier, release) = earlier_count(&stop, &store, waits);
            let (said, _) = report(&stop, count_behind(&stop, &store));
            drop(release);
            earlier.join().unwrap();
            assert!(
                said,
                "behind a count that waits {waits:?}: said to be unknown"
            );
        }
    }

    /// A checkout holds the store across calls to jj-daemon. The stop's count
    /// behind it is given up at the first deadline.
    #[test]
    fn a_count_behind_a_checkout_is_given_up_at_the_first_deadline() {
        let stop = Stop::on_core_vfs();
        stop.overlay.record_mutation();
        let store = Arc::new(std::sync::Mutex::new(()));
        let (end_checkout, checkout_ends) = std::sync::mpsc::channel::<()>();
        let (has_store, checkout_has_store) = std::sync::mpsc::channel();
        let checkout = {
            let (store, overlay) = (store.clone(), stop.overlay.clone());
            std::thread::spawn(move || {
                let _store = store.lock().unwrap();
                let _held = overlay.hold_store_for_checkout();
                let _ = has_store.send(());
                let _ = checkout_ends.recv_timeout(FINAL_COUNT_WAIT * 4);
            })
        };
        let started = checkout_has_store.recv_timeout(Duration::from_secs(10));
        started.expect("the checkout did not start");
        let (said, took) = report(&stop, count_behind(&stop, &store));
        drop(end_checkout);
        checkout.join().unwrap();
        assert!(!said, "the count behind the checkout was waited for");
        assert!(took < FINAL_COUNT_WAIT * 2, "{took:?}");
    }

    /// A checkout that only waits for the store behind the stop's count does
    /// not end the wait: the count, at the disk, has the store.
    #[test]
    fn a_count_with_a_checkout_queued_behind_it_is_waited_for() {
        let stop = Stop::on_core_vfs();
        stop.overlay.record_mutation();
        let store = Arc::new(std::sync::Mutex::new(()));
        let (mut count, _release) =
            SlowCount::new(&stop.overlay, Waits::InItsWalk, FINAL_COUNT_WAIT * 2);
        let (entered, count_has_store) = std::sync::mpsc::channel();
        count.store = Some(store.clone());
        count.entered = Some(entered);
        let checkout = {
            let (store, overlay) = (store.clone(), stop.overlay.clone());
            std::thread::spawn(move || {
                let started = count_has_store.recv_timeout(Duration::from_secs(10));
                started.expect("the count did not start");
                overlay.start_checkout(&crate::cas::TreeId::new(b"next".to_vec()));
                let _store = store.lock().unwrap();
                let _held = overlay.hold_store_for_checkout();
                overlay.fail_checkout();
            })
        };
        let (said, _) = report(&stop, count);
        checkout.join().unwrap();
        assert!(said, "the count was given up for a checkout behind it");
    }

    /// A kernel that has nothing cached.
    struct NoCaches;

    impl crate::core_backends::KernelCaches for NoCaches {
        fn entry(&self, _parent: core_vfs::core_vfs::types::InodeId, _name: &std::ffi::OsStr) {}
        fn lookups(&self, _parent: core_vfs::core_vfs::types::InodeId) {}
        fn attributes(&self, _ino: core_vfs::core_vfs::types::InodeId) {}
        fn inode(&self, _ino: core_vfs::core_vfs::types::InodeId) {}
        fn flush(&self, _limit: Duration) -> VfsResult<()> {
            Ok(())
        }
        fn refused(&self) -> Option<core_vfs::core_vfs::types::InodeId> {
            None
        }
    }

    /// A checkout on `core_vfs` reads the trees it lacks between its rounds,
    /// without the store lock. A count that has the lock meanwhile, and waits
    /// for the disk, is waited for.
    #[test]
    fn a_count_while_a_checkout_reads_outside_the_store_is_waited_for() {
        use crate::cas::TreeEntry;
        use crate::cas::TreeEntryKind;
        let dir = |fake: &crate::fake_cas::FakeCas, content: &[u8]| {
            let kind = TreeEntryKind::File {
                file_id: fake.insert_file(content),
                executable: false,
                size: Some(content.len() as u64),
            };
            let tree_id = fake.insert_tree(vec![TreeEntry {
                name: "b".to_owned(),
                kind,
            }]);
            let kind = TreeEntryKind::Tree { tree_id };
            TreeEntry {
                name: "dir".to_owned(),
                kind,
            }
        };
        let stop = Stop::on_core_vfs_with(|fake| vec![dir(fake, b"old")]);
        stop.overlay.record_mutation();
        let fixture = stop.workspace.as_ref().unwrap();
        // Listed, so the checkout needs the new tree of `dir` to merge.
        let root_dir = core_vfs::core_vfs::types::InodeId::ROOT;
        let looked_up = fixture
            .workspace
            .lookup(&fixture.op, root_dir, "dir".as_ref());
        crate::core_backends::test_support::answer_soon(looked_up).unwrap();
        let fake = &fixture.daemon.fake;
        let root = fake.insert_tree(vec![dir(fake, b"new")]);
        let (lacks, checkout_lacks) = std::sync::mpsc::channel();
        let (go_on, checkout_goes_on) = std::sync::mpsc::channel::<()>();
        let held_when_applying = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = std::sync::Mutex::new((lacks, checkout_goes_on));
        let (overlay, held) = (stop.overlay.clone(), held_when_applying.clone());
        stop.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point == "checkout:lacks" {
                let gate = gate.lock().unwrap();
                let _ = gate.0.send(overlay.checkout_has_store());
                let _ = gate.1.recv_timeout(Duration::from_secs(10));
            } else if point == "checkout:applying" {
                held.store(
                    overlay.checkout_has_store(),
                    std::sync::atomic::Ordering::Relaxed,
                );
            }
        })));
        let checkout = {
            let workspace = fixture.workspace.clone();
            let keep = stop.overlay.current_generation();
            std::thread::spawn(move || {
                let waits = crate::core_backends::Waits {
                    reads_may_take: Duration::from_secs(1),
                    is_awaited: &|| true,
                };
                workspace.checkout(&root, Some(keep), &[], &NoCaches, &waits)
            })
        };
        let has_store = checkout_lacks.recv_timeout(Duration::from_secs(10));
        let has_store = has_store.expect("the checkout lacked no tree");
        assert!(!has_store, "a checkout that reads trees has the store");
        assert_eq!(stop.overlay.checkout_phase(), CheckoutPhase::Reading);
        let (count, _release) =
            SlowCount::new(&stop.overlay, Waits::InItsWalk, FINAL_COUNT_WAIT * 2);
        let (said, _) = report(&stop, count);
        drop(go_on);
        checkout.join().unwrap().unwrap();
        stop.overlay.set_test_hook(None);
        assert!(
            said,
            "the count was given up for a checkout without the store"
        );
        let held = held_when_applying.load(std::sync::atomic::Ordering::Relaxed);
        assert!(held, "a checkout that applies does not have the store");
    }

    /// The limit [`count_within`] documents: a checkout that takes the store
    /// after the first deadline, here from an earlier count, holds the report
    /// until the second deadline, and no longer.
    #[test]
    fn a_checkout_that_takes_the_store_late_holds_the_report_until_the_second_deadline() {
        let stop = Stop::on_core_vfs();
        stop.overlay.record_mutation();
        let store = Arc::new(std::sync::Mutex::new(()));
        let (entered, has_store) = std::sync::mpsc::channel();
        let (end_checkout, checkout_ends) = std::sync::mpsc::channel::<()>();
        let (checked, report_checked) = std::sync::mpsc::channel();
        let checked = std::sync::Mutex::new(checked);
        stop.overlay.set_test_hook(Some(Arc::new(move |point| {
            if point == "report:waits-for-the-disk" {
                let _ = checked.lock().unwrap().send(());
            }
        })));
        let peer = {
            let (store, overlay) = (store.clone(), stop.overlay.clone());
            std::thread::spawn(move || {
                let _store = store.lock().unwrap();
                let walk = overlay.begin_walk(StoreWalk::Count);
                let _ = entered.send(());
                // Until the report has decided at its first deadline.
                let _ = report_checked.recv_timeout(Duration::from_secs(10));
                drop(walk);
                let _held = overlay.hold_store_for_checkout();
                let _ = checkout_ends.recv_timeout(Duration::from_secs(10));
            })
        };
        let started = has_store.recv_timeout(Duration::from_secs(10));
        started.expect("the earlier count did not start");
        let (said, took) = report(&stop, count_behind(&stop, &store));
        drop(end_checkout);
        peer.join().unwrap();
        stop.overlay.set_test_hook(None);
        assert!(!said, "the count behind the checkout was said");
        let deadline = FINAL_COUNT_WAIT + DISK_COUNT_WAIT;
        assert!(took >= deadline - Duration::from_millis(100), "{took:?}");
        assert!(took < deadline + FINAL_COUNT_WAIT, "{took:?}");
    }

    /// A report that resumes only after both deadlines, as on a busy runtime,
    /// gives its count no fresh time.
    #[test]
    fn a_report_that_resumes_late_gets_no_new_deadline() {
        let stop = Stop::on_core_vfs();
        let (count, release) =
            SlowCount::new(&stop.overlay, Waits::InItsWalk, FINAL_COUNT_WAIT * 3);
        let handler: Arc<dyn CountsChanges> = Arc::new(count);
        let left = stop.runtime.block_on(async {
            let now = tokio::time::Instant::now();
            let started = now - FINAL_COUNT_WAIT - DISK_COUNT_WAIT;
            let left = count_within(&handler, &stop.overlay, started).await;
            (left, now.elapsed())
        });
        drop(release);
        let (left, took) = left;
        assert!(left.is_none(), "{left:?}");
        assert!(took < FINAL_COUNT_WAIT, "{took:?}");
    }

    /// The bytes are where the message says, which is not the same with both.
    #[test]
    fn a_lost_checkout_answer_names_the_directory_with_the_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("overlay/data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("1"), "bytes").unwrap();
        let staging = dir.path().join("staging").display().to_string();
        std::fs::create_dir(&staging).unwrap();

        let shown = what_stays(NextStart::ShowsThem, dir.path());
        assert!(shown.contains(&data.display().to_string()), "{shown}");
        assert!(!shown.contains(&staging), "{shown}");
        let moved = what_stays(NextStart::MovesThem, dir.path());
        assert!(moved.contains(&staging), "{moved}");
    }

    /// A change that the disk holds up can still be answered after the last
    /// look, so the stop does not say that nothing is left.
    #[test]
    fn a_change_that_does_not_end_keeps_the_stop_from_being_clean() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        assert!(runtime.block_on(refuse_changes(|| {})));
        let (done, held) = std::sync::mpsc::channel::<()>();
        let refused = runtime.block_on(refuse_changes(move || {
            let _ = held.recv();
        }));
        drop(done);
        assert!(!refused);
    }

    /// Status 3 tells the user that there are changes to put back: an unmount
    /// that failed as well must not hide it.
    #[test]
    fn changes_left_win_over_an_unmount_error() {
        let failed = || Err(VfsError::eio("cannot unmount"));
        assert_eq!(stopped(failed(), false).unwrap(), Stopped::ChangesLeft);
        assert_eq!(stopped(Ok(()), false).unwrap(), Stopped::ChangesLeft);
        assert!(stopped(failed(), true).is_err());
        assert_eq!(stopped(Ok(()), true).unwrap(), Stopped::Clean);
    }

    /// The last look of a stop that a second signal cut short, if `cut_short`,
    /// while a checkout retires entries and answers 100 ms later. Returns
    /// whether each stop ended settled.
    fn close_while_a_checkout_ends_soon(cut_short: bool) -> Vec<bool> {
        let mut settled = vec![];
        for stop in Stop::both() {
            let mut signals = stop.signals;
            signals.begin_stop();
            if cut_short {
                signals.tell_of_one_for_tests();
                assert!(signals.cut_short());
            }
            assert!(stop.overlay.begin_checkout());
            let overlay = Arc::clone(&stop.overlay);
            let ender = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                overlay.end_checkout(overlay.current_generation());
            });
            settled.push(stop.runtime.block_on(close_for_good(
                &stop.handler,
                &stop.overlay,
                &stop.attach_state,
                stop.state_dir.path(),
                true,
                &mut signals,
            )));
            ender.join().unwrap();
        }
        settled
    }

    #[test]
    fn a_checkout_that_ends_soon_is_waited_for() {
        assert_eq!(close_while_a_checkout_ends_soon(false), [true, true]);
    }

    /// A shorter wait, but one: its answer records writes that jjfsd retired.
    #[test]
    fn a_checkout_that_ends_soon_is_waited_for_after_a_second_signal() {
        assert_eq!(close_while_a_checkout_ends_soon(true), [true, true]);
    }

    /// How the last look of a stop that `signals_before` signals came in ends
    /// while a checkout retires entries and does not finish, and how long it
    /// took. With `third_after`, another signal comes that long after the look
    /// began.
    fn close_while_a_checkout_does_not_end(
        signals_before: usize,
        third_after: Option<Duration>,
    ) -> Vec<(bool, Duration)> {
        let mut ended = vec![];
        for stop in Stop::both() {
            let mut signals = stop.signals;
            signals.begin_stop();
            for _ in 0..signals_before {
                signals.tell_of_one_for_tests();
            }
            assert!(stop.overlay.begin_checkout());
            if let Some(after) = third_after {
                let send = signals.sender_for_tests();
                std::thread::spawn(move || {
                    std::thread::sleep(after);
                    send.notify_one();
                });
            }
            let begun = std::time::Instant::now();
            let settled = stop.runtime.block_on(close_for_good(
                &stop.handler,
                &stop.overlay,
                &stop.attach_state,
                stop.state_dir.path(),
                true,
                &mut signals,
            ));
            ended.push((settled, begun.elapsed()));
        }
        ended
    }

    /// The short wait has its bound: a stop that was cut short does not wait
    /// [`APPLY_WAIT`] again.
    #[test]
    fn a_checkout_that_does_not_end_is_given_up_soon_after_a_second_signal() {
        for (settled, took) in close_while_a_checkout_does_not_end(1, None) {
            assert!(!settled);
            // Literal, so that a wait of 0 s or 5 s fails.
            assert!(took >= Duration::from_millis(900), "{took:?}");
            assert!(took < Duration::from_millis(1600), "{took:?}");
        }
    }

    /// A third signal ends the short wait at once.
    #[test]
    fn a_third_signal_ends_the_short_wait() {
        let third_after = Duration::from_millis(100);
        for (settled, took) in close_while_a_checkout_does_not_end(1, Some(third_after)) {
            assert!(!settled);
            assert!(took < third_after + Duration::from_millis(400), "{took:?}");
        }
    }

    /// After a further signal, the last look starts no wait at all.
    #[test]
    fn a_further_signal_starts_no_wait_in_the_last_look() {
        for (settled, took) in close_while_a_checkout_does_not_end(2, None) {
            assert!(!settled);
            assert!(took < Duration::from_millis(300), "{took:?}");
        }
    }

    /// A refusal that is not done in time does not hide that a checkout may
    /// lose the writes it retired, when no settle gave up and said so.
    #[test]
    fn a_late_refusal_does_not_hide_a_pending_checkout() {
        #[derive(Clone, Default)]
        struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for stop in Stop::both() {
            let log = Log::default();
            let writer = log.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .finish();
            let mut signals = stop.signals;
            signals.begin_stop();
            // Cut short, so that the last look waits only 1 s.
            signals.tell_of_one_for_tests();
            assert!(stop.overlay.begin_checkout());
            let (release, held) = std::sync::mpsc::channel::<()>();
            let settled = tracing::subscriber::with_default(subscriber, || {
                stop.runtime.block_on(refuse_then_close_for_good(
                    move || {
                        let _ = held.recv();
                    },
                    &stop.handler,
                    &stop.overlay,
                    &stop.attach_state,
                    stop.state_dir.path(),
                    true,
                    &mut signals,
                ))
            });
            drop(release);
            assert!(!settled);
            let said = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
            assert!(said.contains("those writes may be lost"), "{said}");
        }
    }
}
