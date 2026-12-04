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

//! The per-workspace dirty state. Owner: package A6.
//!
//! * Every mutation takes the next value of the workspace's `gen` counter.
//! * Entry changes are recorded in a side table keyed by inode, not in the
//!   nodes: per directory its generation, the names removed from it and the
//!   tree id it was hydrated from (core's `VirtualDirectory` keeps none of
//!   these). Dirty files and local symlinks carry their own generation
//!   (`JjFileState::Dirty`, `JjSymlinkState::Local`); clean ones carry none.
//! * Written bytes live in staging files under the state directory; a crash
//!   before a snapshot loses them (no write-ahead log for the demo).
//! * `dirty_announced`: on a mutation, if the flag is false, raise the
//!   `DirtySignal` and set it. The snapshot walk clears it at its start, under
//!   the same lock that assigns `gen`, so no wake-up is lost.
