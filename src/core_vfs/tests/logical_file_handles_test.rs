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

use crate::core_vfs::backends::FileDescriptor;
use crate::core_vfs::logical_file_handles::LogicalFileHandles;
use crate::core_vfs::types::FileHandle;

#[test]
fn logical_file_handles_sharded_roundtrip() {
    // Arrange: populate >64 handles spanning all shards.
    let handles = LogicalFileHandles::new();
    let mut pairs = Vec::new();
    for i in 0..256u64 {
        let logical_fh = handles.next_logical_file_handle_id();
        let fd = if i % 2 == 0 {
            FileDescriptor::Stateless
        } else {
            FileDescriptor::NativeHandle(FileHandle::new(10_000 + i))
        };
        handles.add_mapping_from_logical_fh_to_physical_fd(logical_fh, fd.clone());
        pairs.push((logical_fh, fd));
    }

    // Act & Assert: every inserted handle resolves to its descriptor.
    for (logical_fh, expected) in &pairs {
        assert_eq!(
            handles.get_physical_fd_from_logical_fh(*logical_fh),
            Some(expected.clone())
        );
    }

    // Act & Assert: removing each handle returns its descriptor and clears it.
    for (logical_fh, expected) in &pairs {
        assert_eq!(
            handles.remove_mapping_for_logical_fh(*logical_fh),
            Some(expected.clone())
        );
        assert_eq!(handles.get_physical_fd_from_logical_fh(*logical_fh), None);
    }
}
