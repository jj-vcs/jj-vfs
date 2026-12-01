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

use std::collections::HashSet;

use crate::core_vfs::tests::support::debug_fmt::debug_string;
use crate::core_vfs::types::OpenAccessMode;
use crate::core_vfs::types::OpenFlags;

const _: () = {
    let ro = OpenFlags::new(0);
    assert!(ro.bits() == 0);
    assert!(matches!(ro.access_mode(), OpenAccessMode::ReadOnly));
    assert!(!ro.contains(0));

    let rw = OpenFlags::new(0x402);
    assert!(matches!(rw.access_mode(), OpenAccessMode::ReadWrite));
    assert!(rw.contains(0x400));
    assert!(!rw.contains(0x800));
};

#[test]
fn open_flags_access_mode_and_round_trips() {
    assert_eq!(OpenFlags::new(0).access_mode(), OpenAccessMode::ReadOnly);
    assert_eq!(OpenFlags::new(1).access_mode(), OpenAccessMode::WriteOnly);
    assert_eq!(OpenFlags::new(2).access_mode(), OpenAccessMode::ReadWrite);
    // Invalid 2-bit combination (0x3) falls back to ReadOnly without panicking.
    assert_eq!(OpenFlags::new(3).access_mode(), OpenAccessMode::ReadOnly);

    // High bits do not interfere with O_ACCMODE extraction.
    assert_eq!(
        OpenFlags::new(0x80000).access_mode(),
        OpenAccessMode::ReadOnly
    );
    assert_eq!(
        OpenFlags::new(0x80001).access_mode(),
        OpenAccessMode::WriteOnly
    );
    assert_eq!(
        OpenFlags::new(0x80002).access_mode(),
        OpenAccessMode::ReadWrite
    );
    assert_eq!(OpenFlags::new(-1).access_mode(), OpenAccessMode::ReadOnly);

    for raw in [0i32, 1, 2, 0x242, i32::MAX, i32::MIN] {
        let flags = OpenFlags::new(raw);
        assert_eq!(OpenFlags::from(raw), flags);
        assert_eq!(flags.bits(), raw);
        assert_eq!(i32::from(flags), raw);
    }
}

#[test]
fn open_flags_contains_guards_against_zero_and_partial_masks() {
    for raw in [0i32, 1, 2, 0x42, -1] {
        // Zero (e.g. O_RDONLY == 0) must never match via `contains`.
        assert!(!OpenFlags::new(raw).contains(0));
    }

    let flags = OpenFlags::new(0x242);
    assert!(flags.contains(0x002));
    assert!(flags.contains(0x040));
    assert!(flags.contains(0x200));
    assert!(flags.contains(0x240));
    // Partial multi-bit mask must not match.
    assert!(!flags.contains(0x280));
    assert!(!flags.contains(0x080));
}

#[test]
fn open_flags_formatting_and_traits() {
    let flags = OpenFlags::new(0x2ab);
    let copied = flags;
    assert_eq!(flags, copied);
    assert_eq!(format!("{flags:x}"), "2ab");
    assert_eq!(format!("{flags:#x}"), "0x2ab");
    assert_eq!(format!("{flags:X}"), "2AB");
    assert_eq!(format!("{flags:#X}"), "0x2AB");
    assert_eq!(debug_string(&flags), "OpenFlags(0x2ab)");
    assert_eq!(debug_string(&OpenAccessMode::ReadOnly), "ReadOnly");
    assert_eq!(debug_string(&OpenAccessMode::WriteOnly), "WriteOnly");
    assert_eq!(debug_string(&OpenAccessMode::ReadWrite), "ReadWrite");

    let mut set = HashSet::new();
    set.insert(flags);
    set.insert(copied);
    set.insert(OpenFlags::new(0));
    assert_eq!(set.len(), 2);
}

#[cfg(unix)]
#[test]
fn open_flags_interop_with_unix_libc_constants() {
    let ro = OpenFlags::new(libc::O_RDONLY);
    assert_eq!(ro.access_mode(), OpenAccessMode::ReadOnly);
    assert!(!ro.contains(libc::O_RDONLY));

    let wr = OpenFlags::new(libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC);
    assert_eq!(wr.access_mode(), OpenAccessMode::WriteOnly);
    assert!(wr.contains(libc::O_CREAT));
    assert!(wr.contains(libc::O_TRUNC));
    assert!(!wr.contains(libc::O_APPEND));

    let rw = OpenFlags::new(libc::O_RDWR | libc::O_APPEND);
    assert_eq!(rw.access_mode(), OpenAccessMode::ReadWrite);
    assert!(rw.contains(libc::O_APPEND));
    assert!(!rw.contains(libc::O_TRUNC));
}
