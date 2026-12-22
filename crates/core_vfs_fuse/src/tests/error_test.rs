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

//! What a program gets for an error.

use core_vfs::core_vfs::error::VfsError;

use super::reply_errno as errno;

/// The kernel refuses an answer with another number, and the program would wait
/// for one until the mount is gone. A network file system can return such a
/// number to a backend: 524 is `ENOTSUPP`.
#[test]
fn an_errno_that_the_kernel_does_not_take_is_eio() {
    let errno_of = |raw| {
        let error = VfsError::internal("test").with_errno(raw);
        errno("test", &error).code()
    };
    for raw in [512, 524, i32::MAX] {
        assert_eq!(errno_of(raw), libc::EIO, "{raw}");
    }
    for raw in [libc::EPERM, libc::ESTALE, 511] {
        assert_eq!(errno_of(raw), raw);
    }
}
