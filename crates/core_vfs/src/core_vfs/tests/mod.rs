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

//! Tests for `core_vfs`.

mod support {
    pub mod debug_fmt;
    pub mod test_vfs;
    pub mod vfs_stubs;
}

mod atomic_file_writer_test;
mod backend_attr_test;
mod cas_id_test;
mod clock_test;
mod error_test;
mod extensions_test;
mod file_attr_test;
mod file_type_test;
mod flags_test;
mod fs_observer_test;
mod in_memory_directory_backend_test;
mod in_memory_directory_test;
mod in_memory_file_test;
mod in_memory_symlink_test;
mod inode_id_test;
mod inode_test;
mod locking_test;
mod logical_file_handles_test;
mod open_and_ids_test;
mod path_utils_test;
mod static_file_test;
mod time_test;
mod vfs_core_test;
mod vfs_invariants;
