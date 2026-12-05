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

//! Checkout and retiring of dirty entries (C-A). Owner: package A6.
//!
//! * Swaps the workspace root to a new tree and drops every dirty entry with
//!   `gen <= keep_entries_after_gen`; later entries stay on top of the new
//!   tree.
//! * Keeps every directory that held no file or symlink at any depth before the
//!   checkout (created locally, or emptied locally), as a local directory: jj
//!   trees hold no empty directories, so it survives snapshot and checkout
//!   until it is removed. Such a directory is not a dirty entry: it never makes
//!   a checkout without `keep_entries_after_gen` fail with `DIRTY`.
//! * Without `keep_entries_after_gen`, any dirty entry fails the checkout with
//!   `DIRTY` and changes nothing.
//! * Live inodes whose content changed are invalidated in the kernel after the
//!   store lock is released, never inside a FUSE callback.
//! * Staging files of dropped entries are deleted when their last open handle
//!   closes.
