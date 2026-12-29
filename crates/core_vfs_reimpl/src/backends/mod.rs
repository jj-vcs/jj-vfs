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
//!
//! Status: contract; change it only through Bogdan.

pub mod directory_backend;
pub mod file_backend;
pub mod symlink_backend;

pub use directory_backend::DirectoryBackend;
pub use directory_backend::DirectorySync;
pub use directory_backend::LookupResult;
pub use directory_backend::NewChild;
pub use directory_backend::OpendirResult;
pub use directory_backend::PullUrgency;
pub use directory_backend::ReaddirCallback;
pub use directory_backend::RegisteredFile;
pub use file_backend::FileBackend;
pub use file_backend::FileDescriptor;
pub use file_backend::OpenResult;
pub use file_backend::ReadFetch;
pub use symlink_backend::SymlinkBackend;
