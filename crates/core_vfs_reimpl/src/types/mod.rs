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
pub mod inode_no;

pub use attr::BackendAttr;
pub use attr::FileType;
pub use flags::OpenAccessMode;
pub use flags::OpenFlags;
pub use flags::RenameFlags;
pub use id::FileHandle;
pub use id::INodeNo;
pub use inode_no::LOCAL_INO_BITS;
pub use inode_no::LOCAL_INO_MASK;
pub use inode_no::WorkspaceId;
pub use inode_no::decode_inode;
pub use inode_no::encode_inode;
