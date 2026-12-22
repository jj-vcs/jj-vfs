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
//! The text of the leaf types, which reaches logs. `core_vfs` prints an inode
//! number as `InodeId(..)`; this crate keeps `INodeNo(..)`.

use core_vfs_reimpl::backends::FileDescriptor;
use core_vfs_reimpl::backends::OpenResult;
use core_vfs_reimpl::backends::OpendirResult;
use core_vfs_reimpl::types::BackendAttr;
use core_vfs_reimpl::types::FileHandle;
use core_vfs_reimpl::types::FileType;
use core_vfs_reimpl::types::INodeNo;
use core_vfs_reimpl::types::OpenAccessMode;
use core_vfs_reimpl::types::OpenFlags;
use core_vfs_reimpl::types::RenameFlags;
use core_vfs_reimpl::user_context::UserContext;

/// `Debug` text, without the `{:?}` that clippy's `use_debug` refuses.
fn debug(value: impl std::fmt::Debug) -> String {
    format!("{value:?}")
}

#[test]
fn identifiers_and_flags_print_as_before() {
    assert_eq!(debug(INodeNo::ROOT), "INodeNo(1)");
    assert_eq!(INodeNo::ROOT.to_string(), "1");
    assert_eq!(debug(FileHandle::new(5)), "FileHandle(5)");
    assert_eq!(FileHandle::new(5).to_string(), "5");
    assert_eq!(debug(OpenFlags::new(0x402)), "OpenFlags(0x402)");
    assert_eq!(format!("{:x}", OpenFlags::new(0x402)), "402");
    assert_eq!(debug(RenameFlags::new(0)), "RenameFlags(0x0)");
    assert_eq!(debug(RenameFlags::new(3)), "RenameFlags(0x3)");
    assert_eq!(debug(OpenAccessMode::ReadWrite), "ReadWrite");
    assert_eq!(debug(FileType::RegularFile), "RegularFile");
}

#[test]
fn descriptors_and_user_context_print_as_before() {
    assert_eq!(
        debug(OpenResult {
            fd: FileDescriptor::NativeHandle(FileHandle::new(3)),
            can_cache: true,
        }),
        "OpenResult { fd: NativeHandle(FileHandle(3)), can_cache: true }"
    );
    assert_eq!(debug(FileDescriptor::Stateless), "Stateless");
    assert_eq!(
        debug(OpendirResult {
            directory_handle: FileHandle::new(2),
            can_cache: false,
        }),
        "OpendirResult { directory_handle: FileHandle(2), can_cache: false }"
    );
    assert_eq!(
        debug(UserContext::with_pid(1, 2, 3)),
        "UserContext { uid: 1, gid: 2, pid: Some(3) }"
    );
}

#[test]
fn backend_attr_prints_as_before() {
    let text = debug(BackendAttr::default_for_file());
    assert!(text.starts_with("BackendAttr { size: 0, blksize: 4096, atime: "));
    assert!(text.ends_with("perm: 420, kind: RegularFile }"));
}
