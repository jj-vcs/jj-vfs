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

//! Shared set-up for the `write_*` tests: a `FakeCas`, an overlay in a
//! temporary state directory, and a context carrying both.

#![allow(dead_code)]

pub mod seeds;

use std::sync::Arc;

use core_vfs_reimpl::clock::RealClock;
use core_vfs_reimpl::extensions::Extensions;
use core_vfs_reimpl::extensions::ExtensionsBuilder;
use core_vfs_reimpl::fs_context::FsContext;
use core_vfs_reimpl::user_context::UserContext;
use jjfsd::backends::jj_directory::root_extensions;
use jjfsd::cas::CasClient;
use jjfsd::cas::TreeId;
use jjfsd::cas::WorkspaceRef;
use jjfsd::control::DirtyReceiver;
use jjfsd::control::DirtySignal;
use jjfsd::fake_cas::FakeCas;
use jjfsd::overlay::Overlay;

pub fn workspace() -> WorkspaceRef {
    WorkspaceRef::new("repo", "default")
}

pub fn owner() -> UserContext {
    UserContext::new(1000, 1000)
}

/// The extensions jjfsd registers (`root_extensions`, as the daemon builds
/// them) and the overlay.
pub fn extensions(cas: &Arc<FakeCas>, overlay: &Arc<Overlay>) -> ExtensionsBuilder {
    let client: Arc<dyn CasClient> = cas.clone();
    let mut builder = root_extensions(client, workspace(), None);
    builder.insert(overlay.clone());
    builder
}

pub struct Env {
    pub cas: Arc<FakeCas>,
    pub overlay: Arc<Overlay>,
    pub receiver: DirtyReceiver,
    pub rt: tokio::runtime::Runtime,
    pub extensions: Extensions,
    pub clock: RealClock,
    pub state_dir: tempfile::TempDir,
}

impl Env {
    /// An environment whose overlay sits on `root_tree_id`.
    pub fn new(cas: Arc<FakeCas>, root_tree_id: TreeId) -> Self {
        let env = Self::new_in(cas, root_tree_id, tempfile::tempdir().unwrap());
        // A fresh state directory holds no overlay entry, so there is nothing
        // to re-evaluate: a test that checks for a walk-free snapshot starts
        // clean. A restart keeps the flag, for the entries of the index.
        env.overlay
            .classifier()
            .reclassify(&|_, _| None, &|_| Some(false));
        env
    }

    /// Like [`Self::new`], over an existing state directory: a restart.
    ///
    /// The overlay has the settings of an attach with no excludes: jjfsd
    /// serves nothing before its first `Settings`, so a test that does not
    /// care about them runs as after one. [`Self::new_unset_in`] leaves them
    /// out.
    pub fn new_in(cas: Arc<FakeCas>, root_tree_id: TreeId, state_dir: tempfile::TempDir) -> Self {
        let env = Self::new_unset_in(cas, root_tree_id, state_dir);
        env.overlay.apply_settings(&jjfsd::settings::Settings {
            excludes: vec![],
            jj_lib_version: jjfsd::settings::JJ_LIB_VERSION.to_owned(),
        });
        env
    }

    /// Like [`Self::new_in`], before any `Settings` arrived.
    pub fn new_unset_in(
        cas: Arc<FakeCas>,
        root_tree_id: TreeId,
        state_dir: tempfile::TempDir,
    ) -> Self {
        let (signal, receiver) = DirtySignal::new();
        let overlay = Arc::new(Overlay::new(state_dir.path(), root_tree_id, signal).unwrap());
        let extensions = extensions(&cas, &overlay).build();
        Self {
            cas,
            overlay,
            receiver,
            rt: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
            extensions,
            clock: RealClock,
            state_dir,
        }
    }

    pub fn context(&self) -> FsContext<'_> {
        FsContext {
            user_context: owner(),
            clock: &self.clock,
            extensions: &self.extensions,
            rt: self.rt.handle(),
        }
    }

    /// Number of `WorkspaceDirty` signals raised and not yet consumed.
    pub fn drain_signals(&mut self) -> usize {
        let mut count = 0;
        while self.receiver.try_recv().is_some() {
            count += 1;
        }
        count
    }
}
