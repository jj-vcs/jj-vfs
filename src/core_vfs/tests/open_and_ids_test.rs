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
use crate::core_vfs::types::FileHandle;

const _: () = {
    assert!(FileHandle::new(7).as_u64() == 7);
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
