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

use crate::core_vfs::tests::support::debug_fmt::debug_string;
use crate::core_vfs::types::InodeId;

const _: () = {
    assert!(InodeId::new(42).as_u64() == 42);
    assert!(InodeId::INVALID.is_invalid());
    assert!(!InodeId::ROOT.is_invalid());
};

#[test]
fn inode_id_constants_and_round_trips() {
    assert_eq!(InodeId::INVALID.as_u64(), 0);
    assert!(InodeId::INVALID.is_invalid());
    assert_eq!(InodeId::new(0), InodeId::INVALID);

    assert_eq!(InodeId::ROOT.as_u64(), 1);
    assert!(!InodeId::ROOT.is_invalid());
    assert_eq!(InodeId::new(1), InodeId::ROOT);
    assert_ne!(InodeId::INVALID, InodeId::ROOT);
    assert!(InodeId::INVALID < InodeId::ROOT);

    for raw in [0u64, 1, 2, 42, u64::MAX] {
        let via_new = InodeId::new(raw);
        let via_from = InodeId::from(raw);
        assert_eq!(via_new, via_from);
        assert_eq!(via_new.as_u64(), raw);
        assert_eq!(u64::from(via_new), raw);
        assert_eq!(via_new.is_invalid(), raw == 0);
    }
}

#[test]
fn inode_id_formats_display_and_debug() {
    assert_eq!(InodeId::INVALID.to_string(), "0");
    assert_eq!(debug_string(&InodeId::INVALID), "InodeId(0)");

    assert_eq!(InodeId::ROOT.to_string(), "1");
    assert_eq!(debug_string(&InodeId::ROOT), "InodeId(1)");

    let max = InodeId::new(u64::MAX);
    assert_eq!(max.to_string(), u64::MAX.to_string());
    assert_eq!(debug_string(&max), format!("InodeId({})", u64::MAX));
}

#[test]
fn inode_id_supports_copy_hashing_and_ordering() {
    let a = InodeId::ROOT;
    let a_copy = a;
    let b = InodeId::new(2);
    let c = InodeId::new(100);

    let mut map = HashMap::new();
    map.insert(a, "root");
    map.insert(b, "child");

    assert_eq!(map.get(&a_copy), Some(&"root"));
    assert_eq!(map.get(&b), Some(&"child"));
    assert_eq!(map.get(&c), None);

    let ordered: Vec<InodeId> = BTreeSet::from([c, a, InodeId::INVALID, b])
        .into_iter()
        .collect();
    assert_eq!(ordered, vec![InodeId::INVALID, a, b, c]);
}
