// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Backend traits and implementations for virtual filesystem inodes.

pub mod directory_backend;
pub mod file_backend;
pub mod in_memory_directory;
pub mod in_memory_directory_backend;
pub mod in_memory_file;
pub mod in_memory_symlink;
pub mod static_file;
pub mod symlink_backend;

pub use directory_backend::DirectoryBackend;
pub use directory_backend::OpendirResult;
pub use directory_backend::ReaddirCallback;
pub use file_backend::FileBackend;
pub use file_backend::FileDescriptor;
pub use file_backend::OpenResult;
pub use in_memory_directory::InMemoryDirectory;
pub use in_memory_directory_backend::InMemoryDirectoryBackend;
pub use in_memory_file::InMemoryFile;
pub use in_memory_symlink::InMemorySymlink;
pub use static_file::StaticFile;
pub use symlink_backend::SymlinkBackend;
