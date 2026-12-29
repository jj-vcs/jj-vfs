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

//! Acceptance scenarios for the file system jjfsd serves, written once and
//! run against every implementation of it.
//!
//! A scenario sees jjfsd only from outside: the `jjfsd` binary mounts a
//! workspace that an in-process fake jj-daemon (`grpc_common`) serves, the
//! scenario acts on the mount with ordinary system calls, and it asks the
//! fake for workspace operations (snapshot, checkout) over the real control
//! protocol. No scenario imports an implementation's types, so the same
//! scenario runs unchanged against another implementation. One check reads
//! legacy's state-directory layout: the harness's check of how a lost write
//! is recovered, for the legacy implementation only.
//!
//! Expectations are recorded values (bytes, modes, listings, errno, snapshot
//! entries), taken from the implementation in use today and written into the
//! scenario. Inode identity is compared only within one run; every other
//! observable value is the same in every run.
//!
//! The implementation under test is chosen explicitly by
//! `JJFSD_ACCEPTANCE_IMPL` (see [`harness::Implementation`]); an unknown
//! value fails the run instead of falling back to another implementation.
//! `JJFSD_ACCEPTANCE_BIN` names its binary, which has to say itself that it is
//! that implementation (see [`binary::Binary`]).
//!
//! Every scenario needs FUSE. Without it a scenario is reported as skipped
//! (`SKIPPED <scenario>: <reason>` on stderr); with `JJ_VFS_REQUIRE_E2E=1`
//! it fails instead. A known defect is marked with `harness::expect_red_for`.
//!
//! Layout: `harness` (implementation choice, prerequisites, outcomes),
//! `binary` (the jjfsd that runs, and what proves it), `manifest` (the
//! record of a run), `passthrough` (whether the kernel does it here),
//! `kernel` (what else the kernel does here), `fixture` (trees the fake
//! jj-daemon serves), `subject` (the mounted system under test and its
//! workspace operations), `changes` (a snapshot's entries checked against the
//! protocol's paths and order), `guard` (ownership of the spawned jjfsd and its
//! mount), `watch` (the watchdog that ends a scenario that hangs), `observe`
//! (what a scenario reads from the mount), one file per scenario under
//! `scenarios/`, and `differential` (the same operations on two binaries,
//! compared).

// What the scenarios do to a mount and to its jjfsd needs Linux.
#![cfg(target_os = "linux")]

#[path = "../grpc_common/mod.rs"]
mod grpc_common;

mod binary;
mod changes;
mod differential;
mod fixture;
mod guard;
mod harness;
mod kernel;
mod manifest;
mod observe;
mod passthrough;
mod subject;
mod watch;

mod scenarios {
    pub mod checkout_local_edits;
    pub mod clean_mtime;
    pub mod clean_read;
    pub mod concurrent_write_capture;
    pub mod crash_after_write;
    pub mod deadlines;
    pub mod dirty_state;
    pub mod failed_writes;
    pub mod fetch_errors;
    pub mod file_content;
    pub mod file_handles;
    pub mod file_modes;
    pub mod generation_ack;
    pub mod graceful_stop;
    pub mod ignored_files;
    pub mod instance_id;
    pub mod interrupted_operations;
    pub mod kept_file_restart;
    pub mod large_directory;
    pub mod large_file;
    pub mod links;
    pub mod lost_symlink_checkout;
    pub mod missing_object;
    pub mod namespace_errnos;
    pub mod namespace_listing;
    pub mod open_write_handle_checkout;
    pub mod other_version;
    pub mod outage;
    pub mod overlay_promotion;
    pub mod partial_failure;
    pub mod read_only_control;
    pub mod read_only_mount;
    pub mod read_only_on_mismatch;
    pub mod rename;
    pub mod rename_during_capture;
    pub mod rename_flags;
    pub mod reserved_names;
    pub mod restart_recovery;
    pub mod second_signal;
    pub mod snapshot_contents;
    pub mod stale_checkout;
    pub mod storage_errors;
    pub mod tree_paging;
    pub mod unread_rename;
    pub mod untrack_keep;
    pub mod unusable_names;
    pub mod write_during_checkout;
}
