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

//! jjfsd: the FUSE daemon that serves one jj workspace from jj-daemon.
//!
//! jjfsd opens no repository: jj-daemon owns it. It links jj-lib only for the
//! `.gitignore` matcher in `ignore` (so its answers equal stock jj's), and
//! `settings::JJ_LIB_VERSION` is the version it links, which jj-daemon's must
//! equal. It builds on `core_vfs` and `core_vfs_fuse` and talks to
//! jj-daemon over `jjfsd.v1alpha` (crate `jjfsd-proto`), as the gRPC client of
//! jj-daemon's Unix socket. See `README.md` in this crate for the command line,
//! the `.jj` marker and permissions.
//!
//! * **Settings** (the excludes files and jj-daemon's jj-lib version) arrive as
//!   the first message of every `Control` stream, are kept in memory only, and
//!   gate startup: nothing is mounted before the first ones arrive. The
//!   excludes are the classifier's base rules, applied in order with the
//!   requests of the stream.
//! * **Ids** are opaque bytes minted by jj-daemon; jjfsd never parses them.
//! * **Writes** stay in local files in the state directory until a commit has
//!   them. After a crash the next start shows new and edited files again.
//!   Renames and deletions of files that jj has are in memory only.
//! * **Snapshot and checkout** follow the proto's "Snapshot semantics":
//!   snapshotting clears nothing; a checkout with `keep_entries_after_gen`
//!   retires what the snapshot saw.
//! * **Threads.** FUSE callbacks run on fuser's threads and may block on the
//!   tokio runtime; `Control` handlers run on tokio and move to
//!   `spawn_blocking` before they touch inodes. No lock is held across a call
//!   that waits on jj-daemon's command flow.
//! * **Two dispatchers.** The daemon runs on `core_vfs` with `core_backends`.
//!   `backends` are those for `core_vfs_reimpl`. Only `jjfsd-legacy` mounts
//!   them, the jjfsd of before (its writes go to `lost-*` instead), which tests
//!   compare with. Comments that speak of the default jjfsd mean that one. Both
//!   go together.
//!
//! Module owners: `cas`, `fake_cas` and the types in `control` are
//! contracts; `cas_grpc` and `control` are A4; `marker`, `cli` and the binary
//! are A5; `overlay`, `snapshot` and `checkout` are A6. `backends/*` is
//! shared in sequence: A5 writes the read path first, then A6 (the same
//! owner, after A5 lands) adds the write path. No two packages edit a file at
//! the same time.

pub mod backends;
pub mod cas;
pub mod cas_grpc;
pub mod checkout;
pub mod classify;
pub mod clean_times;
pub mod cli;
pub mod coarse_clock;
pub mod content;
pub mod control;
pub mod core_backends;
pub mod fake_cas;
pub mod ignore;
mod kept_records;
pub mod local_file;
pub mod manifest;
pub mod marker;
pub mod marker_tree;
pub mod name_rules;
pub mod nodes;
pub mod overlay;
pub mod overlay_index;
pub mod read_only;
pub mod read_only_control;
pub mod read_only_state;
pub mod settings;
pub mod settling;
pub mod snapshot;
pub mod startup;
pub mod telemetry;
mod tree_pages;
