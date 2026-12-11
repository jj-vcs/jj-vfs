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

use crate::tests::support::debug_fmt::debug_string;
use crate::types::RenameFlags;

#[test]
fn rename_flags_match_linux_values() {
    assert_eq!(RenameFlags::NOREPLACE.bits(), 1);
    assert_eq!(RenameFlags::EXCHANGE.bits(), 2);
    #[cfg(target_os = "linux")]
    {
        assert_eq!(RenameFlags::NOREPLACE.bits(), libc::RENAME_NOREPLACE);
        assert_eq!(RenameFlags::EXCHANGE.bits(), libc::RENAME_EXCHANGE);
    }
}

#[test]
fn rename_flags_contains_and_round_trips() {
    let empty = RenameFlags::new(0);
    assert!(!empty.contains(RenameFlags::NOREPLACE));
    assert!(!empty.contains(RenameFlags::EXCHANGE));
    let both = RenameFlags::new(3);
    assert!(both.contains(RenameFlags::NOREPLACE));
    assert!(both.contains(RenameFlags::EXCHANGE));
    assert!(!RenameFlags::NOREPLACE.contains(RenameFlags::EXCHANGE));
    // The empty flag set is contained in nothing, as with OpenFlags.
    assert!(!both.contains(empty));
    assert_eq!(u32::from(RenameFlags::from(2u32)), 2);
    assert_eq!(debug_string(&both), "RenameFlags(0x3)");
}
