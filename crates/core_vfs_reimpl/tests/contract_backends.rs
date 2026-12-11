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

//! Contract tests of the backend traits: a product can reach its own
//! backend types behind `dyn` trait objects (`as_any`), and can tell an
//! unhydrated directory apart without hydrating it.

use std::any::Any;
use std::ffi::OsString;
use std::time::SystemTime;

use core_vfs_reimpl::backends::DirectoryBackend;
use core_vfs_reimpl::backends::SymlinkBackend;
use core_vfs_reimpl::error::VfsError;
use core_vfs_reimpl::error::VfsResult;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::hydrating_directory_backend::HydrateFuture;
use core_vfs_reimpl::hydrating_directory_backend::HydratingDirectoryBackend;
use core_vfs_reimpl::memory_nodes::MemorySymlink;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::virtual_dir::VirtualDirectory;

/// A symlink backend that does not override `as_any`.
struct Plain;

impl SymlinkBackend for Plain {
    fn readlink(&self) -> VfsResult<OsString> {
        Ok("x".into())
    }

    fn getattr(&mut self, _: &FsContext<'_>) -> VfsResult<BackendAttr> {
        Ok(BackendAttr::default_for_file())
    }

    fn setattr(
        &mut self,
        _: &FsContext<'_>,
        _: Option<u64>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<SystemTime>,
        _: Option<u16>,
    ) -> VfsResult<BackendAttr> {
        Ok(BackendAttr::default_for_file())
    }
}

#[test]
fn as_any_defaults_to_none() {
    let mut plain: Box<dyn SymlinkBackend> = Box::new(Plain);
    assert!(plain.as_any().is_none());
    assert!(plain.as_any_mut().is_none());
}

#[test]
fn memory_symlink_is_reachable_through_as_any() {
    let mut link: Box<dyn SymlinkBackend> = Box::new(MemorySymlink::new("target".into()));
    assert!(link.as_any().is_some_and(|any| any.is::<MemorySymlink>()));
    assert!(
        link.as_any_mut()
            .and_then(|any| any.downcast_mut::<MemorySymlink>())
            .is_some()
    );
}

/// Records what it would hydrate; fails if it is ever run.
#[derive(Debug, PartialEq)]
struct Pending(&'static str);

fn never<'a>(_: &'a FsContext<'a>, _: Pending) -> HydrateFuture<'a, VirtualDirectory> {
    Box::pin(async {
        Err(VfsError::internal(
            "hydrated in a test that must not hydrate",
        ))
    })
}

type Lazy = HydratingDirectoryBackend<
    Pending,
    VirtualDirectory,
    for<'a> fn(&'a FsContext<'a>, Pending) -> HydrateFuture<'a, VirtualDirectory>,
>;

#[test]
fn an_unhydrated_directory_is_visible_without_hydrating() {
    let attr = BackendAttr {
        kind: FileType::Directory,
        ..BackendAttr::default_for_file()
    };
    let lazy: Lazy = HydratingDirectoryBackend::new(Pending("src"), attr, never);
    let mut boxed: Box<dyn DirectoryBackend> = Box::new(lazy);
    let any: &mut dyn Any = boxed
        .as_any_mut()
        .expect("hydrating backends expose themselves");
    let lazy = any.downcast_mut::<Lazy>().expect("the concrete type");
    assert!(!lazy.is_hydrated());
    assert_eq!(lazy.not_hydrated(), Some(&Pending("src")));
    assert!(lazy.hydrated_mut().is_none());
}
