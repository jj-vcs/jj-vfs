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

//! `jjfsd-core-vfs` on real mounts, over an in-process fake jj-daemon, next to
//! the default `jjfsd` where the two must agree.
//!
//! * **Both binaries come from one build.** The default one is the sibling of
//!   ours in the target directory, or `JJFSD_LEGACY_BIN`. If it is missing or
//!   older than its sources the tests fail and say how to build it.
//! * **How the default one stops is not tested here,** nor waited for longer
//!   than 20 s.
//! * **No test guesses which one runs:** the source of the mount tells, and
//!   every mount is checked.
//! * Without FUSE the tests are skipped with a notice, and fail with
//!   `JJ_VFS_REQUIRE_E2E=1`.
//! * **Linux only**, as the FUSE crate is: the tests look into `/proc`.

#![cfg(target_os = "linux")]

#[path = "../../../jjfsd/tests/acceptance/fixture.rs"]
#[allow(dead_code)]
mod fixture;
#[path = "../../../jjfsd/tests/grpc_common/mod.rs"]
mod grpc_common;
#[path = "../../../jjfsd/tests/jjfsd_guard/mod.rs"]
mod jjfsd_guard;
#[path = "../../../jjfsd/tests/recorded/mod.rs"]
mod recorded;

mod changes_refused;
mod checkouts;
mod command_line;
mod differences;
mod directory_times;
mod faults;
mod kernel_cache;
mod left_behind;
mod linking;
mod mapped;
mod naming;
mod new_entries;
mod read_mount;
mod reconnecting;
mod remote;
mod renaming;
mod reserved;
mod retire;
mod rules;
mod same_as_jjfsd;
mod snapshots;
mod state_directory;
mod stop;
mod stopping;
mod stuck_readers;
mod subject;
mod writable;
mod writable_caches;
mod write_mount;
mod writing;
