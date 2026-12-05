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

//! A lazily loaded directory (README, "HydratingDirectoryBackend"). Owner:
//! package A2.
//!
//! * **States.** `NotHydrated` holds cheap data (for jjfsd: origin path and
//!   tree id; the workspace comes from the context's extensions). `Hydrated`
//!   holds the materialised [`DirectoryBackend`] and forwards every call to it.
//!   `Error` caches the first hydration failure, so every later call returns
//!   the same error without retrying (README).
//! * **No hydration for `getattr`.** It returns `not_hydrated_attr`, so stat
//!   storms stay cheap; `releasedir` is a no-op (README).
//! * **Hydration** happens on the first call that needs the entries (`lookup`,
//!   `opendir`, `readdir`, `is_empty`, `mknod`, `mkdir`, `symlink`, `setattr`,
//!   ...). It swaps the state for `Error("Hydration interrupted")` first, so a
//!   panic or cancellation leaves an error rather than a half state, then runs
//!   `context.block_on(hydrator.hydrate(context, not_hydrated))` (README). The
//!   caller holds the store lock; see `locking` for why that is allowed.
//! * `as_any` exposes the wrapper, so a product can skip unhydrated subtrees
//!   (jjfsd's snapshot walk) without hydrating them.
//! * Persistence before hydration (`with_persistence`) is optional in the
//!   README and left out.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::future::Future;
use std::pin::Pin;
use std::time::SystemTime;

use crate::backends::DirectoryBackend;
use crate::backends::FileBackend;
use crate::backends::LookupResult;
use crate::backends::OpendirResult;
use crate::backends::ReaddirCallback;
use crate::backends::SymlinkBackend;
use crate::error::VfsError;
use crate::error::VfsResult;
use crate::fs_context::FsContext;
use crate::types::BackendAttr;
use crate::types::FileHandle;
use crate::types::FileType;
use crate::types::INodeNo;
use crate::types::OpenFlags;

/// The future a [`Hydrator`] returns. It may borrow the context.
pub type HydrateFuture<'a, Hydrated> = Pin<Box<dyn Future<Output = VfsResult<Hydrated>> + 'a>>;

/// Turns the not-hydrated state into a directory backend, once (README:
/// `hydrator(context, state)`, run with `context.block_on`). Any
/// `FnOnce(&FsContext, NotHydrated) -> HydrateFuture` closure is a hydrator.
pub trait Hydrator<NotHydrated, Hydrated>: Send {
    fn hydrate<'a>(
        self,
        context: &'a FsContext<'a>,
        state: NotHydrated,
    ) -> HydrateFuture<'a, Hydrated>;
}

impl<F, NotHydrated, Hydrated> Hydrator<NotHydrated, Hydrated> for F
where
    F: for<'a> FnOnce(&'a FsContext<'a>, NotHydrated) -> HydrateFuture<'a, Hydrated> + Send,
{
    fn hydrate<'a>(
        self,
        context: &'a FsContext<'a>,
        state: NotHydrated,
    ) -> HydrateFuture<'a, Hydrated> {
        self(context, state)
    }
}

/// The three states (README, `HydratingState`).
pub enum HydratingState<NotHydrated, Hydrated> {
    NotHydrated(NotHydrated),
    Hydrated(Hydrated),
    /// The cached failure, returned by every later call.
    Error(VfsError),
}

/// A [`DirectoryBackend`] that materialises its contents on first use.
pub struct HydratingDirectoryBackend<NotHydrated, Hydrated, H> {
    state: HydratingState<NotHydrated, Hydrated>,
    /// `None` once used.
    hydrator: Option<H>,
    /// What `getattr` returns before hydration.
    not_hydrated_attr: BackendAttr,
}

impl<NotHydrated, Hydrated, H> HydratingDirectoryBackend<NotHydrated, Hydrated, H>
where
    NotHydrated: Send + 'static,
    Hydrated: DirectoryBackend + 'static,
    H: Hydrator<NotHydrated, Hydrated> + 'static,
{
    /// A directory in the `NotHydrated` state.
    pub fn new(state: NotHydrated, not_hydrated_attr: BackendAttr, hydrator: H) -> Self {
        Self {
            state: HydratingState::NotHydrated(state),
            hydrator: Some(hydrator),
            not_hydrated_attr,
        }
    }

    /// Whether the directory has been hydrated successfully. Never
    /// hydrates.
    pub fn is_hydrated(&self) -> bool {
        matches!(self.state, HydratingState::Hydrated(_))
    }

    /// The not-hydrated state, if the directory has not been hydrated yet.
    /// Never hydrates.
    pub fn not_hydrated(&self) -> Option<&NotHydrated> {
        match &self.state {
            HydratingState::NotHydrated(state) => Some(state),
            _ => None,
        }
    }

    /// The hydrated backend, if hydration has happened and succeeded. Never
    /// hydrates.
    pub fn hydrated(&self) -> Option<&Hydrated> {
        match &self.state {
            HydratingState::Hydrated(hydrated) => Some(hydrated),
            _ => None,
        }
    }

    /// Mutable form of [`Self::hydrated`].
    pub fn hydrated_mut(&mut self) -> Option<&mut Hydrated> {
        match &mut self.state {
            HydratingState::Hydrated(hydrated) => Some(hydrated),
            _ => None,
        }
    }

    /// Hydrates if needed and returns the hydrated backend, or the cached
    /// error (README, `ensure_hydrated`).
    pub fn ensure_hydrated(&mut self, context: &FsContext<'_>) -> VfsResult<&mut Hydrated> {
        let _ = (context, &mut self.hydrator, &self.not_hydrated_attr);
        todo!("A2: ensure_hydrated")
    }
}

impl<NotHydrated, Hydrated, H> DirectoryBackend
    for HydratingDirectoryBackend<NotHydrated, Hydrated, H>
where
    NotHydrated: Send + 'static,
    Hydrated: DirectoryBackend + 'static,
    H: Hydrator<NotHydrated, Hydrated> + 'static,
{
    /// Exposes the wrapper itself, not the hydrated backend, so a product
    /// can see whether it is hydrated ([`Self::is_hydrated`],
    /// [`Self::not_hydrated`]) and reach the hydrated backend with
    /// [`Self::hydrated_mut`], all without hydrating.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }

    fn is_empty(&mut self, context: &FsContext<'_>) -> VfsResult<bool> {
        let _ = context;
        todo!("A2: HydratingDirectoryBackend")
    }

    fn lookup(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<LookupResult> {
        let _ = (context, name);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn find_name_by_inode(&mut self, context: &FsContext<'_>, ino: INodeNo) -> VfsResult<OsString> {
        let _ = (context, ino);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn get_children_count(&mut self, context: &FsContext<'_>) -> VfsResult<u64> {
        let _ = context;
        todo!("A2: HydratingDirectoryBackend")
    }

    fn add_child(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
    ) -> VfsResult<()> {
        let _ = (context, name, ino, kind);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn remove_child(&mut self, context: &FsContext<'_>, name: &OsStr) -> VfsResult<INodeNo> {
        let _ = (context, name);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn opendir(&mut self, context: &FsContext<'_>, flags: OpenFlags) -> VfsResult<OpendirResult> {
        let _ = (context, flags);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn readdir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
        offset: u64,
        callback: &mut ReaddirCallback<'_>,
    ) -> VfsResult<()> {
        let _ = (context, directory_handle, offset, callback);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn releasedir(
        &mut self,
        context: &FsContext<'_>,
        directory_handle: FileHandle,
    ) -> VfsResult<()> {
        let _ = (context, directory_handle);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn mknod(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        kind: FileType,
        perm: u16,
        rdev: u32,
    ) -> VfsResult<Box<dyn FileBackend>> {
        let _ = (context, name, ino, kind, perm, rdev);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn mkdir(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        perm: u16,
    ) -> VfsResult<Box<dyn DirectoryBackend>> {
        let _ = (context, name, ino, perm);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn symlink(
        &mut self,
        context: &FsContext<'_>,
        name: &OsStr,
        ino: INodeNo,
        target: &OsStr,
    ) -> VfsResult<Box<dyn SymlinkBackend>> {
        let _ = (context, name, ino, target);
        todo!("A2: HydratingDirectoryBackend")
    }

    fn getattr(&mut self, context: &FsContext<'_>) -> VfsResult<BackendAttr> {
        let _ = context;
        todo!("A2: HydratingDirectoryBackend")
    }

    fn setattr(
        &mut self,
        context: &FsContext<'_>,
        size: Option<u64>,
        atime: Option<SystemTime>,
        mtime: Option<SystemTime>,
        ctime: Option<SystemTime>,
        perm: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        let _ = (context, size, atime, mtime, ctime, perm);
        todo!("A2: HydratingDirectoryBackend")
    }
}
