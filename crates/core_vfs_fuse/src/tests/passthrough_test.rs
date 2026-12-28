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

use std::cell::RefCell;
use std::fs::File;
use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;

use crate::passthrough::OpenRefused;
use crate::passthrough::OpenSink;
use crate::passthrough::Passthrough;
use crate::reply::fopen_flags;

/// What a fake kernel saw.
#[derive(Default)]
struct Kernel {
    /// Backing ids handed out, in order.
    registered: Vec<u32>,
    /// Each reply: the backing id it carried, if any.
    replies: Vec<Option<u32>>,
    /// For each reply, whether it allowed the kernel to keep its cached pages.
    keep_cache: Vec<bool>,
    /// The errno of each open that was failed.
    refused: Vec<i32>,
    /// How many registrations were tried, failed ones included.
    attempts: usize,
    /// Error to fail the registrations with.
    refuse_with: Option<i32>,
}

struct FakeOpen(Rc<RefCell<Kernel>>);

impl OpenSink for FakeOpen {
    type Backing = u32;

    fn open_backing(&self, _file: &File) -> io::Result<u32> {
        let mut kernel = self.0.borrow_mut();
        kernel.attempts += 1;
        if let Some(errno) = kernel.refuse_with {
            return Err(io::Error::from_raw_os_error(errno));
        }
        let id = kernel.registered.len() as u32 + 1;
        kernel.registered.push(id);
        Ok(id)
    }

    fn reply(self, backing: Option<&u32>, keep_cache: bool) {
        let mut kernel = self.0.borrow_mut();
        kernel.replies.push(backing.copied());
        kernel.keep_cache.push(keep_cache);
    }

    fn refuse(self, errno: i32) {
        self.0.borrow_mut().refused.push(errno);
    }
}

struct Setup {
    passthrough: Passthrough<u32>,
    kernel: Rc<RefCell<Kernel>>,
}

fn setup() -> Setup {
    let passthrough = Passthrough::new();
    passthrough.set_active(true);
    Setup {
        passthrough,
        kernel: Rc::default(),
    }
}

fn backing() -> Option<File> {
    Some(File::open("/dev/null").unwrap())
}

impl Setup {
    /// An open that the module must not fail.
    fn open(&self, ino: u64, fh: u64, flags: i32, offer: Option<File>) {
        self.try_open(ino, fh, flags, offer)
            .expect("the open was refused");
    }

    /// The rules do not look at the flags.
    fn try_open(
        &self,
        ino: u64,
        fh: u64,
        _flags: i32,
        offer: Option<File>,
    ) -> Result<(), OpenRefused> {
        self.passthrough.open(
            FakeOpen(self.kernel.clone()),
            InodeId::new(ino),
            FileHandle::new(fh),
            offer,
        )
    }
}

#[test]
fn an_overlay_file_is_opened_through_its_backing_id() {
    let s = setup();
    s.open(10, 1, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().replies, vec![Some(1)]);
    assert!(s.passthrough.is_active());
}

#[test]
fn a_writable_open_of_a_file_without_an_offer_never_gets_a_backing_id() {
    // Only overlay files are offered, so a file of the tree is never opened
    // through passthrough, whatever its flags and whatever is active.
    let s = setup();
    for (fh, flags) in [
        (1, libc::O_WRONLY),
        (2, libc::O_RDWR),
        (3, libc::O_RDONLY | libc::O_TRUNC),
        (4, libc::O_WRONLY | libc::O_APPEND),
    ] {
        s.open(10 + fh, fh, flags, None);
    }
    let kernel = s.kernel.borrow();
    assert_eq!(kernel.replies, vec![None; 4]);
    assert!(kernel.registered.is_empty());
    assert!(s.passthrough.is_active());
}

#[test]
fn a_refused_registration_falls_back_and_turns_passthrough_off() {
    let s = setup();
    s.kernel.borrow_mut().refuse_with = Some(libc::EPERM);
    s.open(10, 1, libc::O_RDWR, backing());
    // The open still succeeded, through the standard path.
    assert_eq!(s.kernel.borrow().replies, vec![None]);
    assert!(!s.passthrough.is_active());

    // Later opens do not try again, even if the kernel would now accept.
    s.kernel.borrow_mut().refuse_with = None;
    s.open(11, 2, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().replies, vec![None, None]);
    assert!(s.kernel.borrow().registered.is_empty());
}

#[test]
fn an_error_other_than_eperm_falls_back_for_that_open_only() {
    let s = setup();
    s.kernel.borrow_mut().refuse_with = Some(libc::EMFILE);
    s.open(10, 1, libc::O_RDONLY, backing());
    assert_eq!(s.kernel.borrow().replies, vec![None]);
    // The session keeps passthrough: the next inode registers fine.
    assert!(s.passthrough.is_active());
    s.kernel.borrow_mut().refuse_with = None;
    s.open(11, 2, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().replies, vec![None, Some(1)]);
}

#[test]
fn an_inode_with_a_normal_open_is_not_offered_passthrough() {
    let s = setup();
    // The kernel would fail an open that mixes the paths with EIO.
    s.open(10, 1, libc::O_RDWR, None);
    assert!(!s.passthrough.wants_offer(InodeId::new(10)));
    s.open(10, 2, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().replies, vec![None, None]);
    assert!(s.kernel.borrow().registered.is_empty());
    // Once every normal open is closed, the inode may switch.
    let _ = s.passthrough.release(InodeId::new(10), FileHandle::new(1));
    let _ = s.passthrough.release(InodeId::new(10), FileHandle::new(2));
    assert!(s.passthrough.wants_offer(InodeId::new(10)));
    s.open(10, 3, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().replies[2], Some(1));
}

#[test]
fn a_live_registration_is_reused_after_passthrough_is_switched_off() {
    let s = setup();
    s.open(10, 1, libc::O_RDWR, backing());
    s.passthrough.set_active(false);
    // Another inode is no longer offered; this one still must be, so that
    // its next open does not mix paths.
    assert!(s.passthrough.wants_offer(InodeId::new(10)));
    assert!(!s.passthrough.wants_offer(InodeId::new(11)));
    s.open(10, 2, libc::O_RDWR, backing());
    s.open(11, 3, libc::O_RDWR, backing());
    let kernel = s.kernel.borrow();
    assert_eq!(kernel.replies, vec![Some(1), Some(1), None]);
    assert_eq!(kernel.registered, vec![1]);
}

/// The file system hears of each such open, and [`BackingFiles::offer`] tells
/// it what its `None` means.
#[test]
fn an_open_without_an_offer_joins_a_live_registration() {
    let s = setup();
    s.open(10, 1, libc::O_RDONLY, backing());
    assert!(s.passthrough.wants_offer(InodeId::new(10)));
    s.open(10, 2, libc::O_RDWR, None);
    // It counts as a user of the registration, which ends with the last one.
    let release = |fh| s.passthrough.release(InodeId::new(10), FileHandle::new(fh));
    assert_eq!(release(1), None);
    assert!(s.passthrough.wants_offer(InodeId::new(10)));
    assert_eq!(release(2), Some(InodeId::new(10)));
    let kernel = s.kernel.borrow();
    assert_eq!(kernel.replies, vec![Some(1), Some(1)]);
    assert_eq!(kernel.registered, vec![1]);
}

#[test]
fn a_different_file_offered_for_a_registered_inode_is_not_redirected() {
    let s = setup();
    s.open(10, 1, libc::O_RDONLY, backing());
    // Same inode, another file (`/dev/zero` is not `/dev/null`). A normal
    // open here would be failed by the kernel with `EIO` (it rejects a mix
    // of backing and plain opens), so the module fails it explicitly.
    let refused = s.try_open(10, 2, libc::O_RDWR, Some(File::open("/dev/zero").unwrap()));
    assert!(refused.is_err());
    {
        let kernel = s.kernel.borrow();
        assert_eq!(kernel.replies, vec![Some(1)]);
        assert_eq!(kernel.refused, vec![libc::EBUSY]);
        assert_eq!(kernel.registered, vec![1]);
    }
    // The refused handle is not tracked: releasing it changes nothing, and
    // the first handle still holds the registration.
    assert_eq!(
        s.passthrough.release(InodeId::new(10), FileHandle::new(2)),
        None
    );
    s.open(10, 3, libc::O_RDONLY, backing());
    assert_eq!(s.kernel.borrow().replies, vec![Some(1), Some(1)]);
}

#[test]
fn handles_of_one_inode_share_one_registration_until_the_last_release() {
    let s = setup();
    s.open(10, 1, libc::O_RDWR, backing());
    s.open(10, 2, libc::O_RDONLY, backing());
    {
        let kernel = s.kernel.borrow();
        assert_eq!(kernel.registered, vec![1]);
        assert_eq!(kernel.replies, vec![Some(1), Some(1)]);
    }
    let _ = s.passthrough.release(InodeId::new(10), FileHandle::new(1));
    // Still used by handle 2: a third open reuses it.
    s.open(10, 3, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().registered, vec![1]);
    let _ = s.passthrough.release(InodeId::new(10), FileHandle::new(2));
    let _ = s.passthrough.release(InodeId::new(10), FileHandle::new(3));
    // All closed: a new open registers afresh.
    s.open(10, 4, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().registered, vec![1, 2]);
    // Releasing a handle that never used passthrough is harmless.
    let _ = s.passthrough.release(InodeId::new(10), FileHandle::new(99));
}

#[test]
fn a_passthrough_reply_carries_no_flag_the_kernel_would_reject() {
    use fuser::FopenFlags;
    // The kernel accepts only these next to FOPEN_PASSTHROUGH and fails the
    // open with EINVAL on anything else (FOPEN_KEEP_CACHE included).
    let allowed = FopenFlags::FOPEN_DIRECT_IO
        | FopenFlags::FOPEN_PARALLEL_DIRECT_WRITES
        | FopenFlags::FOPEN_NOFLUSH;
    for can_cache in [false, true] {
        for keep_cache in [false, true] {
            let flags = fopen_flags(can_cache, keep_cache, true);
            assert!(
                allowed.contains(flags),
                "can_cache={can_cache} keep_cache={keep_cache}: {flags:?}"
            );
        }
    }
}

#[test]
fn a_normal_reply_keeps_the_cache_only_if_backend_and_module_allow() {
    use fuser::FopenFlags;
    let keep = FopenFlags::FOPEN_KEEP_CACHE;
    assert_eq!(fopen_flags(true, true, false), keep);
    assert_eq!(fopen_flags(true, false, false), FopenFlags::empty());
    assert_eq!(fopen_flags(false, true, false), FopenFlags::empty());
    assert_eq!(fopen_flags(false, false, false), FopenFlags::empty());
}

#[test]
fn a_registration_never_asks_the_kernel_to_keep_cached_pages() {
    let s = setup();
    s.open(10, 1, libc::O_RDWR, backing());
    s.open(10, 2, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().keep_cache, vec![false, false]);
}

#[test]
fn pages_cached_before_a_passthrough_period_are_not_kept_by_the_next_normal_open() {
    let s = setup();
    // A normal open: pages read through it may be kept.
    s.open(10, 1, libc::O_RDONLY, None);
    assert_eq!(
        s.passthrough.release(InodeId::new(10), FileHandle::new(1)),
        None
    );
    // A passthrough period: writes and mmaps bypass the kernel's page cache.
    s.open(10, 2, libc::O_RDWR, backing());
    assert_eq!(
        s.passthrough.release(InodeId::new(10), FileHandle::new(2)),
        Some(InodeId::new(10))
    );
    // The registration now fails (say the kernel is out of memory), so the
    // next open is a normal one. Keeping pages from before the passthrough
    // period would show stale data.
    s.kernel.borrow_mut().refuse_with = Some(libc::ENOMEM);
    s.open(10, 3, libc::O_RDWR, backing());
    let kernel = s.kernel.borrow();
    assert_eq!(kernel.replies, vec![None, Some(1), None]);
    assert_eq!(kernel.keep_cache, vec![true, false, false]);
}

#[test]
fn the_cache_may_be_kept_again_once_a_normal_open_dropped_the_stale_pages() {
    let s = setup();
    s.open(10, 1, libc::O_RDWR, backing());
    let _ = s.passthrough.release(InodeId::new(10), FileHandle::new(1));
    // Passthrough is gone for the session; this normal open drops the pages,
    // the next one may keep what was read since.
    s.passthrough.set_active(false);
    s.open(10, 2, libc::O_RDONLY, None);
    s.open(10, 3, libc::O_RDONLY, None);
    assert_eq!(s.kernel.borrow().keep_cache[1..], [false, true]);
}

#[test]
fn an_inode_that_was_never_on_passthrough_keeps_its_cache() {
    let s = setup();
    s.kernel.borrow_mut().refuse_with = Some(libc::ENOMEM);
    s.open(10, 1, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().keep_cache, vec![true]);
}

#[test]
fn only_the_last_passthrough_release_of_an_inode_asks_for_its_attributes_to_be_dropped() {
    let s = setup();
    s.open(10, 1, libc::O_RDWR, backing());
    s.open(10, 2, libc::O_RDONLY, backing());
    s.open(11, 3, libc::O_RDWR, backing());
    // Writes through the backing file (and mmap) leave the kernel's size and
    // times stale; the registration closes with the last handle.
    assert_eq!(
        s.passthrough.release(InodeId::new(10), FileHandle::new(1)),
        None
    );
    assert_eq!(
        s.passthrough.release(InodeId::new(10), FileHandle::new(2)),
        Some(InodeId::new(10))
    );
    assert_eq!(
        s.passthrough.release(InodeId::new(11), FileHandle::new(3)),
        Some(InodeId::new(11))
    );
    // A handle that never used passthrough, or an unknown one: nothing.
    s.passthrough.set_active(false);
    s.open(12, 4, libc::O_RDWR, None);
    assert_eq!(
        s.passthrough.release(InodeId::new(12), FileHandle::new(4)),
        None
    );
    assert_eq!(
        s.passthrough.release(InodeId::new(10), FileHandle::new(99)),
        None
    );
}

#[test]
fn an_error_that_depends_on_the_file_is_not_retried_for_that_inode() {
    for errno in [libc::ELOOP, libc::EBADF, libc::EOPNOTSUPP, libc::EINVAL] {
        let s = setup();
        s.kernel.borrow_mut().refuse_with = Some(errno);
        s.open(10, 1, libc::O_RDWR, backing());
        let _ = s.passthrough.release(InodeId::new(10), FileHandle::new(1));
        assert_eq!(s.kernel.borrow().attempts, 1);
        // Not asked for again, and not tried again if offered anyway.
        assert!(
            !s.passthrough.wants_offer(InodeId::new(10)),
            "errno {errno}"
        );
        s.open(10, 2, libc::O_RDWR, backing());
        assert_eq!(s.kernel.borrow().attempts, 1, "errno {errno}");
        assert_eq!(s.kernel.borrow().replies, vec![None, None]);
        // Other inodes and the session are unaffected.
        assert!(s.passthrough.is_active());
        assert!(s.passthrough.wants_offer(InodeId::new(11)));
    }
}

#[test]
fn a_transient_error_is_retried_on_the_next_open() {
    let s = setup();
    s.kernel.borrow_mut().refuse_with = Some(libc::ENOMEM);
    s.open(10, 1, libc::O_RDWR, backing());
    let _ = s.passthrough.release(InodeId::new(10), FileHandle::new(1));
    assert!(s.passthrough.wants_offer(InodeId::new(10)));
    s.kernel.borrow_mut().refuse_with = None;
    s.open(10, 2, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().replies, vec![None, Some(1)]);
}

/// Counts the `WARN` events logged while it is the default subscriber.
struct CountWarnings(Arc<std::sync::atomic::AtomicUsize>);

impl tracing::Subscriber for CountWarnings {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn test_eloop_from_a_stacked_backing_filesystem_is_not_retried_and_logged_per_inode() {
    // Scenario: the overlay's backing files live on a stacked filesystem
    // (overlayfs, as in a privileged container). The kernel checks the
    // stacking depth of the backing file's superblock, so it refuses every
    // backing file on it with `ELOOP`, not just one. A build then creates 100
    // outputs (100 new inodes), each offered a file on that filesystem.
    // Why it fails at 7f7f8ce7: `ELOOP` is treated as a property of the inode
    // only, so every new inode repeats the ioctl and logs its own
    // (unthrottled) warning: 100 attempts and 100 warnings. Past 4096 inodes
    // the set is cleared and the inodes already refused are retried too.
    // Passing means: once `ELOOP` shows the filesystem is stacked, further
    // offers from it are not registered again (at most one attempt), and the
    // warning is logged once, not once per file.
    let s = setup();
    s.kernel.borrow_mut().refuse_with = Some(libc::ELOOP);
    let warnings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    tracing::subscriber::with_default(CountWarnings(warnings.clone()), || {
        for i in 0..100 {
            s.open(1000 + i, 1000 + i, libc::O_RDWR, backing());
        }
    });
    assert_eq!(s.kernel.borrow().replies, vec![None; 100]);
    assert_eq!(
        s.kernel.borrow().attempts,
        1,
        "every new inode on the stacked filesystem tried the registration again"
    );
    assert_eq!(
        warnings.load(Ordering::Relaxed),
        1,
        "every new inode on the stacked filesystem logged a warning"
    );
}

impl Setup {
    /// Like `open`, counting the calls of the "offer unused" hook.
    fn open_counting(&self, ino: u64, fh: u64, offer: Option<File>) -> usize {
        let unused = std::cell::Cell::new(0);
        self.passthrough
            .open_with(
                FakeOpen(self.kernel.clone()),
                InodeId::new(ino),
                FileHandle::new(fh),
                offer,
                || unused.set(unused.get() + 1),
                || panic!("the open was refused"),
            )
            .expect("the open was refused");
        unused.get()
    }
}

#[test]
fn an_offer_the_kernel_used_is_not_reported_unused() {
    let s = setup();
    assert_eq!(s.open_counting(10, 1, backing()), 0, "registered");
    // A second open joins the registration: the offer is used too.
    assert_eq!(s.open_counting(10, 2, backing()), 0);
    // No offer, nothing to report.
    assert_eq!(s.open_counting(11, 3, None), 0);
}

#[test]
fn an_offer_the_kernel_refused_is_reported_unused_once() {
    let s = setup();
    s.kernel.borrow_mut().refuse_with = Some(libc::EPERM);
    assert_eq!(s.open_counting(10, 1, backing()), 1);
    // Session off: later offers (if a backend still makes one) are unused too.
    assert_eq!(s.open_counting(11, 2, backing()), 1);

    let s = setup();
    s.kernel.borrow_mut().refuse_with = Some(libc::EMFILE);
    assert_eq!(s.open_counting(10, 1, backing()), 1);
}

#[test]
fn an_offer_for_an_inode_with_a_normal_open_is_reported_unused() {
    let s = setup();
    s.open(10, 1, libc::O_RDWR, None);
    assert_eq!(s.open_counting(10, 2, backing()), 1);
}

#[test]
fn an_open_between_the_two_halves_of_a_release_makes_its_own_registration() {
    // The registration goes before the backend's release does: an open that
    // lands between the two must not join a registration of a file the
    // backend no longer holds (its writes would bypass the backend unseen).
    let s = setup();
    s.open(10, 1, libc::O_RDWR, backing());
    assert_eq!(s.kernel.borrow().registered, vec![1]);
    let (_, released) = s
        .passthrough
        .release_then(InodeId::new(10), FileHandle::new(1), || {
            s.open(10, 2, libc::O_RDWR, backing());
        });
    assert_eq!(released, Some(InodeId::new(10)));
    assert_eq!(
        s.kernel.borrow().registered,
        vec![1, 2],
        "the open in between joined the registration that was being dropped"
    );
}

/// A file system numbers its handles as it likes.
#[test]
fn a_handle_number_that_was_given_twice_is_released_twice() {
    for offer in [true, false] {
        let backing = || backing().filter(|_| offer);
        // Two files, and one file twice.
        for (first, second) in [(10, 11), (10, 10)] {
            let s = setup();
            s.open(first, 1, libc::O_RDWR, backing());
            s.open(second, 1, libc::O_RDWR, backing());
            let released = [first, second]
                .map(|ino| s.passthrough.release(InodeId::new(ino), FileHandle::new(1)));
            let last = |ino| offer.then_some(InodeId::new(ino));
            let expected = [last(first).filter(|_| first != second), last(second)];
            assert_eq!(released, expected, "{first} and {second}, {offer}");
            let state = s.passthrough.state();
            assert!(state.by_inode.is_empty(), "{first} and {second}, {offer}");
            assert!(state.normal_opens.is_empty(), "{first} and {second}");
            assert!(state.handles.is_empty(), "{first} and {second}, {offer}");
        }
    }
}

/// The answer is what lets the session end, and after that the file system
/// must not be called.
#[test]
fn a_refused_open_is_answered_after_the_file_system_released_its_handle() {
    let s = setup();
    s.open(10, 1, libc::O_RDONLY, backing());
    let told = std::cell::Cell::new(false);
    let result = s.passthrough.open_with(
        FakeOpen(s.kernel.clone()),
        InodeId::new(10),
        FileHandle::new(2),
        Some(File::open("/dev/zero").unwrap()),
        || panic!("the offer was refused, not unused"),
        || {
            assert!(s.kernel.borrow().refused.is_empty(), "answered too early");
            // It may look at the state, so the lock is free.
            assert!(s.passthrough.wants_offer(InodeId::new(10)));
            told.set(true);
        },
    );
    assert!(result.is_err() && told.get());
    assert_eq!(s.kernel.borrow().refused, vec![libc::EBUSY]);
}
