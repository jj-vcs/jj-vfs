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

//! The snapshot walk (C-A, "Snapshot semantics"). Owner: package A6.
//!
//! * Walks the overlay from the root. The paths of the changed entries come
//!   from the walk (the current mount paths), not from the backends, whose
//!   recorded path is only their origin path for reads (see `cas`).
//! * Reaches jjfsd's own backends behind core_vfs's `dyn` traits with
//!   `as_any_mut`, and skips a `HydratingDirectoryBackend` that is not hydrated
//!   (`is_hydrated`): an unhydrated subtree has no changes.
//! * Locally created directories are bare `VirtualDirectory` nodes, not
//!   `JjDirectory`, so the walk must downcast to both.
//! * Directory changes come from the overlay's side table (generation, removed
//!   names, origin tree id), since hydrated directories keep none.
//! * Holds `lock_all` only for the walk. It collects what it needs (the
//!   entries, the dirty staging files) and uploads every dirty file with
//!   `WriteFile` after releasing the lock. Contract note: provisional, part of
//!   the I/O-under-the-lock decision.
//! * Returns the changed entries in walk order, `snapshot_gen` (the `gen`
//!   counter at the start of the walk) and `base_root_tree_id` (the root the
//!   walk started from). Follows the proto's rules: no ignore filtering, no
//!   empty directories, and a renamed directory is `Deleted` at the old path
//!   plus its entries at the new path. A single `Tree` entry is possible only
//!   while the renamed directory is still unhydrated (its tree id is in
//!   `JjNotHydrated`); a hydrated one is emitted entry by entry.
//! * Clears nothing; `checkout` retires entries.
