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
use std::sync::Arc;

use crate::core_vfs::cas::BlobId;
use crate::core_vfs::cas::SymlinkId;
use crate::core_vfs::cas::TreeId;
use crate::core_vfs::tests::support::debug_fmt::debug_string;

#[test]
fn byte_ids_round_trip_across_constructors() {
    let raw = [0x00u8, 0x0a, 0x7f, 0xff];

    let from_slice = BlobId::from_bytes(raw.as_slice());
    let from_vec = BlobId::from(raw.to_vec());
    let from_array = BlobId::from(raw);
    let from_box = BlobId::from(raw.to_vec().into_boxed_slice());
    let from_arc = BlobId::from(Arc::<[u8]>::from(raw.as_slice()));

    assert_eq!(from_slice, from_vec);
    assert_eq!(from_slice, from_array);
    assert_eq!(from_slice, from_box);
    assert_eq!(from_slice, from_arc);
    assert_eq!(from_slice.as_bytes(), &raw);
    assert_eq!(from_slice.as_ref(), &raw);
    assert_eq!(from_slice.len(), 4);
    assert!(!from_slice.is_empty());

    let restored = BlobId::from_bytes(from_slice.as_bytes());
    assert_eq!(restored, from_slice);

    let empty = TreeId::from_bytes([]);
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.to_string(), "");
}

#[test]
fn byte_ids_format_lowercase_hex_for_display_and_debug() {
    let blob = BlobId::from_bytes([0x00, 0x0a, 0xde, 0xad, 0xbe, 0xef]);
    let tree = TreeId::from_bytes([0x01, 0x23]);
    let symlink = SymlinkId::from_bytes([0xfe, 0xdc]);

    assert_eq!(blob.to_string(), "000adeadbeef");
    assert_eq!(debug_string(&blob), "BlobId(000adeadbeef)");
    assert_eq!(tree.to_string(), "0123");
    assert_eq!(debug_string(&tree), "TreeId(0123)");
    assert_eq!(symlink.to_string(), "fedc");
    assert_eq!(debug_string(&symlink), "SymlinkId(fedc)");
}

#[test]
fn byte_ids_support_hashing_ordering_and_borrowed_slice_lookup() {
    let a = BlobId::from_bytes([0x01, 0x02]);
    let b = BlobId::from_bytes([0x01, 0x03]);
    let c = BlobId::from_bytes([0x02, 0x00]);

    let mut map = HashMap::new();
    map.insert(a.clone(), "alpha");
    map.insert(b.clone(), "beta");

    assert_eq!(map.get([0x01u8, 0x02].as_slice()), Some(&"alpha"));
    assert_eq!(map.get([0x01u8, 0x03].as_slice()), Some(&"beta"));
    assert_eq!(map.get([0x99u8].as_slice()), None);

    let ordered: Vec<BlobId> = BTreeSet::from([c.clone(), a.clone(), b.clone()])
        .into_iter()
        .collect();
    assert_eq!(ordered, vec![a, b, c]);
}
