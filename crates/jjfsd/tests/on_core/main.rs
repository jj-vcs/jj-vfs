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

//! The tests of the workspace without a mount, a second time: against
//! [`core_backends`](jjfsd::core_backends).
//!
//! * **The files are the same.** `shared/` links to them and to their helpers,
//!   and nothing in them knows of this run, but for one difference that the
//!   model of `write_model` has to know.
//! * **The names are not.** `core_vfs_reimpl` and `jjfsd` are this crate here
//!   (`extern crate self`). It has all that they have, but for the types that a
//!   test makes a mount of: [`vfs_core::VfsCore`], [`backends::jj_directory`],
//!   [`checkout::JjControlHandler`], [`snapshot`] and [`locking`]. Those drive
//!   a `core_backends::Workspace`.
//! * **What fails is listed,** in [`expected`], each with its reason. A test on
//!   the list that passes fails the run.
//! * **What only the default dispatcher has** cannot be reached from here: its
//!   inode store, its switches for faults. A test that wants it panics with
//!   [`only_in_the_default_one`](vfs_core::only_in_the_default_one), and does
//!   not pass by accident.

// Every file declares its helpers itself, as it is a crate elsewhere.
#![allow(clippy::duplicate_mod)]

#[macro_use]
extern crate expected_failures;
extern crate self as core_vfs_reimpl;
extern crate self as jjfsd;

extern crate core_vfs_reimpl as default_dispatcher;
extern crate jjfsd as real_jjfsd;

mod backends;
mod by_hand;
mod checkout;
mod client;
mod edits;
mod expected;
mod ignored;
mod kept_times;
mod locking;
mod records;
mod snapshot;
mod vfs_core;
mod waiting;

/// See [`locking`].
mod inode {
    pub use crate::locking::InodeKind;
}

use default_dispatcher::clock;
use default_dispatcher::error;
use default_dispatcher::extensions;
use default_dispatcher::filesystem;
use default_dispatcher::fs_context;
use default_dispatcher::inode_store;
use default_dispatcher::types;
use default_dispatcher::user_context;
use real_jjfsd::cas;
use real_jjfsd::cas_grpc;
use real_jjfsd::classify;
use real_jjfsd::control;
use real_jjfsd::core_backends;
use real_jjfsd::fake_cas;
use real_jjfsd::manifest;
use real_jjfsd::marker;
use real_jjfsd::mode_store;
use real_jjfsd::overlay;
use real_jjfsd::overlay_index;
use real_jjfsd::read_only;
use real_jjfsd::settings;
use real_jjfsd::settling;

#[path = "../grpc_common/mod.rs"]
mod grpc_common;
#[path = "../write_support/mod.rs"]
mod write_support;
#[path = "../write_support_control/mod.rs"]
mod write_support_control;
#[path = "../write_support_crash/mod.rs"]
mod write_support_crash;
#[path = "../write_support_dirs/mod.rs"]
mod write_support_dirs;

#[path = "shared/write_directories.rs"]
mod write_directories;
#[path = "shared/write_manifest.rs"]
mod write_manifest;
#[path = "shared/write_overlay_exchange_crash.rs"]
mod write_overlay_exchange_crash;
#[path = "shared/write_overlay_kept.rs"]
mod write_overlay_kept;
#[path = "shared/write_overlay_recovery.rs"]
mod write_overlay_recovery;
#[path = "shared/write_overlay_replace_crash.rs"]
mod write_overlay_replace_crash;
#[path = "shared/write_overlay_restart.rs"]
mod write_overlay_restart;
#[path = "shared/write_overlay_write_ahead.rs"]
mod write_overlay_write_ahead;

/// Two of the files start this binary again to kill it, and ask it for the test
/// `killed_child`. Here that is in the module of the file.
#[test]
fn killed_child() {
    use std::os::unix::process::CommandExt as _;

    for (asked_by, module) in [
        (
            "JJFSD_TEST_EXCHANGE_CHILD_DIR",
            "write_overlay_exchange_crash",
        ),
        (
            "JJFSD_TEST_REPLACE_CHILD_DIR",
            "write_overlay_replace_crash",
        ),
    ] {
        if std::env::var_os(asked_by).is_some() {
            // The same process, so that the kill meets the right one.
            let error = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("{module}::killed_child"), "--nocapture"])
                .exec();
            panic!("{error}");
        }
    }
}
#[path = "shared/excludes_parity_with_jj_lib.rs"]
mod excludes_parity_with_jj_lib;
#[path = "shared/grpc_excludes.rs"]
mod grpc_excludes;
#[path = "shared/read_concurrent.rs"]
mod read_concurrent;
#[path = "shared/read_only_on_mismatch.rs"]
mod read_only_on_mismatch;
#[path = "shared/read_only_passthrough.rs"]
mod read_only_passthrough;
#[path = "shared/write_checkout.rs"]
mod write_checkout;
#[path = "shared/write_classify.rs"]
mod write_classify;
#[path = "shared/write_clean_times.rs"]
mod write_clean_times;
#[path = "shared/write_excludes.rs"]
mod write_excludes;
#[path = "shared/write_model.rs"]
mod write_model;
#[path = "shared/write_modes.rs"]
mod write_modes;
#[path = "shared/write_overlay_kinds.rs"]
mod write_overlay_kinds;
#[path = "shared/write_overlay_links.rs"]
mod write_overlay_links;
#[path = "shared/write_overlay_passthrough.rs"]
mod write_overlay_passthrough;
#[path = "shared/write_overlay_replaced_names.rs"]
mod write_overlay_replaced_names;
#[path = "shared/write_replaced_parents.rs"]
mod write_replaced_parents;
#[path = "shared/write_snapshot.rs"]
mod write_snapshot;
#[path = "shared/write_symlink_restart.rs"]
mod write_symlink_restart;
#[path = "shared/write_untrack_keep.rs"]
mod write_untrack_keep;
