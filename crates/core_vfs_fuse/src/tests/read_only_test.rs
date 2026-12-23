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

//! Which opens the read-only adapter refuses. A mount cannot show it for
//! `O_TRUNC`, which the kernel turns into a `setattr`.

use core_vfs::core_vfs::types::OpenFlags;

use super::changes;

#[cfg(target_os = "linux")]
const DIRECT: i32 = libc::O_DIRECT;
/// Not a flag of `open` elsewhere.
#[cfg(not(target_os = "linux"))]
const DIRECT: i32 = 0;

#[test]
fn an_open_that_can_change_the_file_is_told_from_one_that_only_reads() {
    for flags in [
        libc::O_RDONLY,
        libc::O_RDONLY | DIRECT | libc::O_APPEND | libc::O_NONBLOCK,
    ] {
        assert!(!changes(OpenFlags::new(flags)), "{flags:#o}");
    }
    for flags in [
        libc::O_WRONLY,
        libc::O_RDWR,
        // Neither reading nor writing, only for ioctl.
        libc::O_ACCMODE,
        libc::O_RDONLY | libc::O_TRUNC,
    ] {
        assert!(changes(OpenFlags::new(flags)), "{flags:#o}");
    }
}
