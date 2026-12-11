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

//! Transport-agnostic pure-Rust core VFS types.

pub mod attr;
pub mod flags;
pub mod id;
pub mod time;

pub use attr::BackendAttr;
pub use attr::FileAttr;
pub use attr::FileType;
pub use flags::OpenAccessMode;
pub use flags::OpenFlags;
pub use flags::RenameFlags;
pub use id::FileHandle;
pub use id::Generation;
pub use id::InodeId;
pub use time::TimeOrNow;
pub use time::nanos_from_system_time;
pub use time::system_time_from_nanos;
pub use time::system_time_from_time;
pub use time::time_from_system_time;
