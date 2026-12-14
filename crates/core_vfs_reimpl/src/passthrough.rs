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

//! The FUSE passthrough decision of the adapter: when an open may be
//! served by the kernel straight from a local backing file, and what happens
//! when the kernel refuses.
//!
//! * Passthrough bypasses the daemon's write path, so a backend offers it only
//!   for overlay files (see [`BackingFile`]); every other open takes the
//!   standard path, always.
//! * The kernel refuses to mix passthrough and normal opens of one inode: the
//!   later open fails with `EIO`. So an inode is on one path at a time. While a
//!   normal open of it is live, no backing file is offered; while a
//!   registration is live, every open reuses it, even after passthrough was
//!   switched off for the session. The one open this module fails is a backend
//!   offering a different file for an inode with a live registration: the
//!   kernel would fail it with `EIO` anyway, so it is refused up front with
//!   `EBUSY` (and logged), and the caller releases the backend's handle.
//! * The kernel needs `CAP_SYS_ADMIN` to register a backing file. `EPERM`
//!   switches passthrough off for the rest of the session (logged once).
//!   `ELOOP` comes from the backing file's filesystem (the kernel refuses a
//!   stacked one), so every file on that device is refused: the device is
//!   remembered, not offered again, and logged once. An error that depends on
//!   the file (`EBADF`, `EOPNOTSUPP`, `EINVAL`) would recur on every open of
//!   it, so that inode is not offered again; any other error serves that one
//!   open normally and is logged at a rate limit.
//! * Passthrough writes and `mmap`s bypass the kernel's page cache and its
//!   attributes, so: an inode that was on passthrough is opened normally
//!   without `FOPEN_KEEP_CACHE` the first time (the kernel then drops the pages
//!   it cached before), and the last passthrough `release` of an inode asks the
//!   caller to invalidate its attributes (a size and `mtime` the kernel never
//!   saw change).
//! * The kernel accepts one backing registration per inode, shared by all its
//!   handles, and it must outlive them. It is kept per inode with a count of
//!   the handles using it and dropped at the last `release`. Its identity
//!   (device and inode of the file) is kept too: a later offer for a different
//!   file is refused, never silently redirected.
//! * No fuser types here (only [`OpenSink`] touches the reply), so the fallback
//!   is testable without a mount or privileges.
//!
//! [`BackingFile`]: crate::filesystem::BackingFile

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::filesystem::BackingFile;
use crate::types::FileHandle;
use crate::types::INodeNo;
use crate::types::OpenFlags;

/// The reply to one `open`, as far as passthrough is concerned.
pub(crate) trait OpenSink {
    /// The kernel's registration of a backing file.
    type Backing;

    /// Registers `file` with the kernel.
    fn open_backing(&self, file: &File) -> io::Result<Self::Backing>;

    /// Sends the reply: through `backing` if given, otherwise the standard
    /// way. `keep_cache` says whether the kernel may keep its cached pages
    /// (`FOPEN_KEEP_CACHE`), if the backend allows it; it is never set for a
    /// passthrough reply, whose flags the kernel restricts.
    fn reply(self, backing: Option<&Self::Backing>, keep_cache: bool);

    /// Fails the open with `errno`.
    fn refuse(self, errno: i32);
}

/// The open was failed (see the module docs); the backend's handle for it
/// must be released, because the kernel never learns of it.
#[derive(Debug)]
pub(crate) struct OpenRefused;

struct Registered<B> {
    backing: B,
    /// Device and inode of the registered file.
    identity: (u64, u64),
    handles: usize,
}

#[derive(Clone, Copy)]
enum HandleKind {
    Passthrough,
    Normal,
}

struct State<B> {
    by_inode: HashMap<INodeNo, Registered<B>>,
    /// Open handles of each inode that took the standard path.
    normal_opens: HashMap<INodeNo, usize>,
    handles: HashMap<FileHandle, (INodeNo, HandleKind)>,
    /// Inodes that were on passthrough since their last normal open: pages
    /// the kernel cached before that may predate writes it never saw.
    stale_pages: HashSet<INodeNo>,
    /// Inodes whose backing file the kernel refused for a reason that depends
    /// on the file, so asking again would fail again.
    unsupported: HashSet<INodeNo>,
    /// Devices (`st_dev`) whose files the kernel refused with `ELOOP`: the
    /// filesystem is stacked too deep, so every file on it fails the same way.
    refused_devices: HashSet<u64>,
}

/// Bounds `State::unsupported`; forgetting an inode only costs a retry.
const MAX_UNSUPPORTED: usize = 4096;

/// Whether `errno` of a registration is a property of the file, not of the
/// moment or of the session.
fn is_deterministic(errno: i32) -> bool {
    matches!(
        errno,
        libc::ELOOP | libc::EBADF | libc::EOPNOTSUPP | libc::EINVAL
    )
}

/// Passthrough state of one session.
pub(crate) struct Passthrough<B> {
    active: Arc<AtomicBool>,
    state: Mutex<State<B>>,
    /// When a registration error was last logged, for the rate limit.
    last_warning: Mutex<Option<Instant>>,
}

/// How often a repeating registration error is logged.
const WARNING_INTERVAL: Duration = Duration::from_secs(10);

fn identity(file: &File) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

impl<B> Passthrough<B> {
    /// `active` is shared with whoever reports the state (the mount session).
    pub(crate) fn new(active: Arc<AtomicBool>) -> Self {
        Self {
            active,
            state: Mutex::new(State {
                by_inode: HashMap::new(),
                normal_opens: HashMap::new(),
                handles: HashMap::new(),
                stale_pages: HashSet::new(),
                unsupported: HashSet::new(),
                refused_devices: HashSet::new(),
            }),
            last_warning: Mutex::new(None),
        }
    }

    /// The flag [`Self::is_active`] reads, for reporting.
    pub(crate) fn active_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.active)
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub(crate) fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }

    fn state(&self) -> MutexGuard<'_, State<B>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the backend's backing file is worth asking for for an open of
    /// `ino`: passthrough is on and the inode has no normal open (which the
    /// kernel would refuse to mix with), or the inode already has a
    /// registration that the open must reuse, whatever the session state.
    /// An inode whose file the kernel refused for good is not asked again.
    pub(crate) fn wants_offer(&self, ino: INodeNo) -> bool {
        let state = self.state();
        state.by_inode.contains_key(&ino)
            || (self.is_active()
                && !state.normal_opens.contains_key(&ino)
                && !state.unsupported.contains(&ino))
    }

    /// Logs a registration error unless one was logged recently.
    fn warn_rate_limited(&self, error: &io::Error) {
        let mut last = self.last_warning.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|at| at.elapsed() >= WARNING_INTERVAL) {
            *last = Some(Instant::now());
            tracing::warn!(
                %error,
                "a passthrough backing file could not be registered; \
                 serving this open normally"
            );
        }
    }

    /// Replies to an open of `ino` as handle `fh` with `flags`, using
    /// `offer` if the rules allow. `Err` means the open was failed (the sink
    /// got `refuse`) and `fh` is not tracked.
    ///
    /// The state lock is held across the registration and the reply on
    /// purpose: the decisions for one inode (reuse, register, or go normal)
    /// must be atomic, or two opens racing on it could pick different paths,
    /// which the kernel turns into `EIO`. The ioctl and the reply write are
    /// short and do not wait on the daemon.
    #[cfg(test)]
    pub(crate) fn open<S: OpenSink<Backing = B>>(
        &self,
        sink: S,
        ino: INodeNo,
        fh: FileHandle,
        flags: OpenFlags,
        offer: Option<BackingFile>,
    ) -> Result<(), OpenRefused> {
        self.open_with(sink, ino, fh, flags, offer, || {})
    }

    /// [`Self::open`], calling `unused` if an offer was made and the open is
    /// served the standard way anyway (the kernel refused the file, or the
    /// rules did not allow it). It runs under the state lock, so no other
    /// open can register the inode between the decision and the call: the
    /// backend may then release what it held for the offer. It must not call
    /// back into this module.
    pub(crate) fn open_with<S: OpenSink<Backing = B>>(
        &self,
        sink: S,
        ino: INodeNo,
        fh: FileHandle,
        flags: OpenFlags,
        offer: Option<BackingFile>,
        unused: impl FnOnce(),
    ) -> Result<(), OpenRefused> {
        let mut state = self.state();
        let offered = offer.is_some();
        let offer = offer.filter(|offer| offer.permits(flags));

        if state.by_inode.contains_key(&ino) {
            // The inode is on passthrough: this open joins it, even if the
            // session switched passthrough off, so no open mixes paths. A
            // different file is refused instead of redirected, and not served
            // normally either: the kernel fails a normal open of an inode with
            // a backing file with `EIO`, so say what is wrong instead.
            let offered = offer.as_ref().map(|offer| identity(&offer.file));
            let same = match offered {
                None => true,
                Some(Ok(offered)) => state
                    .by_inode
                    .get(&ino)
                    .is_some_and(|r| r.identity == offered),
                Some(Err(_)) => false,
            };
            if !same {
                tracing::warn!(
                    ino = %ino,
                    "a backend offered another backing file for an inode that is open \
                     through passthrough; failing this open with EBUSY"
                );
                sink.refuse(libc::EBUSY);
                return Err(OpenRefused);
            }
            let registered = state.by_inode.get_mut(&ino).expect("checked above");
            registered.handles += 1;
            state.handles.insert(fh, (ino, HandleKind::Passthrough));
            sink.reply(state.by_inode.get(&ino).map(|r| &r.backing), false);
            return Ok(());
        }

        let usable = self.is_active()
            && !state.normal_opens.contains_key(&ino)
            && !state.unsupported.contains(&ino);
        let usable = usable
            && offer.as_ref().is_none_or(|offer| {
                identity(&offer.file).map_or(true, |(dev, _)| !state.refused_devices.contains(&dev))
            });
        let Some(offer) = offer.filter(|_| usable) else {
            if offered {
                unused();
            }
            self.open_normally(state, sink, ino, fh);
            return Ok(());
        };
        let registered = identity(&offer.file).and_then(|identity| {
            sink.open_backing(&offer.file).map(|backing| Registered {
                backing,
                identity,
                handles: 1,
            })
        });
        match registered {
            Ok(registered) => {
                state.handles.insert(fh, (ino, HandleKind::Passthrough));
                state.stale_pages.insert(ino);
                let registered = state.by_inode.entry(ino).or_insert(registered);
                sink.reply(Some(&registered.backing), false);
            }
            Err(error) => {
                let device_refused = error.raw_os_error() == Some(libc::ELOOP)
                    && identity(&offer.file)
                        .is_ok_and(|(dev, _)| state.refused_devices.insert(dev));
                if error.raw_os_error() == Some(libc::EPERM) {
                    // Every later registration would fail the same way.
                    if self.active.swap(false, Ordering::Relaxed) {
                        tracing::warn!(
                            %error,
                            "the kernel refused a passthrough backing file (it needs \
                             CAP_SYS_ADMIN); serving every open normally from now on"
                        );
                    }
                } else if error.raw_os_error().is_some_and(is_deterministic) {
                    if state.unsupported.len() >= MAX_UNSUPPORTED {
                        state.unsupported.clear();
                    }
                    state.unsupported.insert(ino);
                    if error.raw_os_error() == Some(libc::ELOOP) {
                        // The filesystem is stacked too deep for the kernel,
                        // so every file on it is refused: warn once per
                        // device, not once per inode.
                        if device_refused {
                            tracing::warn!(
                                %error,
                                "the kernel cannot use backing files of this filesystem \
                                 (stacked too deep); serving its opens normally"
                            );
                        }
                    } else {
                        tracing::warn!(
                            %error,
                            ino = %ino,
                            "the kernel cannot use this inode's backing file; \
                             serving its opens normally"
                        );
                    }
                } else {
                    self.warn_rate_limited(&error);
                }
                unused();
                self.open_normally(state, sink, ino, fh);
            }
        }
        Ok(())
    }

    fn open_normally<S: OpenSink<Backing = B>>(
        &self,
        mut state: MutexGuard<'_, State<B>>,
        sink: S,
        ino: INodeNo,
        fh: FileHandle,
    ) {
        *state.normal_opens.entry(ino).or_insert(0) += 1;
        state.handles.insert(fh, (ino, HandleKind::Normal));
        // The first normal open after passthrough must not keep the kernel's
        // old pages; this open drops them, so later ones may keep theirs.
        let keep_cache = !state.stale_pages.remove(&ino);
        sink.reply(None, keep_cache);
    }

    /// The handle `fh` is closed: drops its inode's registration with the
    /// last passthrough handle, and then returns that inode, whose attributes
    /// the caller must invalidate: writes and `mmap`s through the backing file
    /// changed its size and times behind the kernel's back.
    #[must_use]
    pub(crate) fn release(&self, fh: FileHandle) -> Option<INodeNo> {
        let mut state = self.state();
        let (ino, kind) = state.handles.remove(&fh)?;
        match kind {
            HandleKind::Passthrough => {
                if let Some(registered) = state.by_inode.get_mut(&ino) {
                    registered.handles -= 1;
                    if registered.handles == 0 {
                        // Dropping the kernel's registration closes it.
                        state.by_inode.remove(&ino);
                        return Some(ino);
                    }
                }
            }
            HandleKind::Normal => {
                if let Some(count) = state.normal_opens.get_mut(&ino) {
                    *count -= 1;
                    if *count == 0 {
                        state.normal_opens.remove(&ino);
                    }
                }
            }
        }
        None
    }

    /// Releases `fh`: first the kernel registration, then `release_backend`
    /// (the backend's own release, which ends what it holds for the file).
    /// In that order an open that lands in between finds the registration
    /// gone and makes its own offer; the other way round it joined a
    /// registration of a file the backend no longer held, and its writes
    /// bypassed the backend with nothing to see them. Returns the backend's
    /// result and what [`Self::release`] returned.
    #[must_use]
    pub(crate) fn release_then<R>(
        &self,
        fh: FileHandle,
        release_backend: impl FnOnce() -> R,
    ) -> (R, Option<INodeNo>) {
        let released = self.release(fh);
        (release_backend(), released)
    }
}
