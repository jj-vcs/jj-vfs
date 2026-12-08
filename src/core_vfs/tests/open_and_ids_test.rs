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

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;

use crate::core_vfs::backends::OpendirResult;
use crate::core_vfs::tests::support::debug_fmt::debug_string;
use crate::core_vfs::types::FileHandle;
use crate::core_vfs::types::Generation;

const _: () = {
    assert!(FileHandle::new(7).as_u64() == 7);
    assert!(Generation::new(0).as_u64() == 0);
    assert!(Generation::new(9).as_u64() == 9);
};

#[test]
fn file_handle_round_trips_and_formats() {
    for raw in [0u64, 1, 42, u64::MAX] {
        let via_new = FileHandle::new(raw);
        let via_from = FileHandle::from(raw);
        assert_eq!(via_new, via_from);
        assert_eq!(via_new.as_u64(), raw);
        assert_eq!(u64::from(via_new), raw);
        assert_eq!(via_new.to_string(), raw.to_string());
        assert_eq!(debug_string(&via_new), format!("FileHandle({raw})"));
    }
}

#[test]
fn file_handle_supports_copy_hashing_and_ordering() {
    let a = FileHandle::new(1);
    let a_copy = a;
    let b = FileHandle::new(5);
    let c = FileHandle::new(20);

    let mut map = HashMap::new();
    map.insert(a, "first");
    map.insert(b, "second");

    assert_eq!(map.get(&a_copy), Some(&"first"));
    assert_eq!(map.get(&b), Some(&"second"));
    assert_eq!(map.get(&c), None);

    let ordered: Vec<FileHandle> = BTreeSet::from([c, a, b]).into_iter().collect();
    assert_eq!(ordered, vec![a, b, c]);
}

#[test]
fn generation_default_round_trips_and_formats() {
    assert_eq!(Generation::default(), Generation::new(0));
    assert_eq!(Generation::default().as_u64(), 0);

    for raw in [0u64, 1, 99, u64::MAX] {
        let via_new = Generation::new(raw);
        let via_from = Generation::from(raw);
        assert_eq!(via_new, via_from);
        assert_eq!(via_new.as_u64(), raw);
        assert_eq!(u64::from(via_new), raw);
        assert_eq!(via_new.to_string(), raw.to_string());
        assert_eq!(debug_string(&via_new), format!("Generation({raw})"));
    }
}

#[test]
fn generation_supports_copy_hashing_and_ordering() {
    let g0 = Generation::default();
    let g0_copy = g0;
    let g1 = Generation::new(1);
    let g2 = Generation::new(2);

    let mut set = HashSet::new();
    set.insert(g0);
    set.insert(g0_copy);
    set.insert(g1);
    assert_eq!(set.len(), 2);
    assert!(set.contains(&g0_copy));
    assert!(!set.contains(&g2));

    let ordered: Vec<Generation> = BTreeSet::from([g2, g0, g1]).into_iter().collect();
    assert_eq!(ordered, vec![g0, g1, g2]);
}

#[test]
fn opendir_result_supports_fields_copy_hashing_and_debug() {
    let a = OpendirResult {
        directory_handle: FileHandle::new(11),
        can_cache: true,
    };
    let a_copy = a;
    let diff_handle = OpendirResult {
        directory_handle: FileHandle::new(12),
        can_cache: true,
    };
    let diff_cache = OpendirResult {
        directory_handle: FileHandle::new(11),
        can_cache: false,
    };

    assert_eq!(a.directory_handle, FileHandle::new(11));
    assert!(a.can_cache);
    assert_eq!(a, a_copy);
    assert_ne!(a, diff_handle);
    assert_ne!(a, diff_cache);

    let mut set = HashSet::new();
    set.insert(a);
    set.insert(a_copy);
    set.insert(diff_handle);
    set.insert(diff_cache);
    assert_eq!(set.len(), 3);

    let formatted = debug_string(&a);
    assert!(formatted.contains("OpendirResult"));
    assert!(formatted.contains("FileHandle(11)"));
    assert!(formatted.contains("can_cache: true"));
}
