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

//! Unit tests of the value types of `core_vfs_reimpl`.
//!
//! Each package adds its tests as its own file under
//! `crates/core_vfs_reimpl/tests/` (`inode_store.rs` for A1, `directories.rs`
//! for A2, `vfs_core.rs` and `mount.rs` for A3), not here, so that no two
//! packages edit this file.

mod support {
    pub mod debug_fmt;
}

mod backend_attr_test;
mod clock_test;
mod error_test;
mod extensions_test;
mod file_type_test;
mod filesystem_test;
mod flags_test;
mod fuser_adapter_test;
mod hydrator_test;
mod inode_no_test;
mod open_and_ids_test;
mod passthrough_test;
mod rename_flags_test;
mod rename_topology_test;
