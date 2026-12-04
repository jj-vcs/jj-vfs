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

use std::collections::BTreeSet;

use crate::tests::support::debug_fmt::debug_string;
use crate::types::INodeNo;
use crate::types::LOCAL_INO_BITS;
use crate::types::LOCAL_INO_MASK;
use crate::types::WorkspaceId;
use crate::types::decode_inode;
use crate::types::encode_inode;

#[test]
fn root_is_inode_one_without_a_workspace() {
    assert_eq!(INodeNo::ROOT.as_u64(), 1);
    assert_eq!(decode_inode(INodeNo::ROOT), (None, 1));
    assert_eq!(encode_inode(None, 1), INodeNo::ROOT);
}

#[test]
fn local_number_takes_the_low_44_bits() {
    assert_eq!(LOCAL_INO_BITS, 44);
    assert_eq!(LOCAL_INO_MASK, (1u64 << 44) - 1);
}

#[test]
fn workspace_id_accepts_only_20_bit_nonzero_values() {
    assert!(WorkspaceId::new(0).is_none());
    assert_eq!(WorkspaceId::new(1).map(WorkspaceId::get), Some(1));
    assert_eq!(
        WorkspaceId::new((1 << 20) - 1).map(WorkspaceId::get),
        Some((1 << 20) - 1)
    );
    assert!(WorkspaceId::new(1 << 20).is_none());
    assert!(WorkspaceId::new(u32::MAX).is_none());
    assert_eq!(WorkspaceId::MAX.get(), (1 << 20) - 1);
}

#[test]
fn encode_places_the_workspace_in_the_upper_20_bits() {
    let ws = WorkspaceId::new(5).unwrap();
    let ino = encode_inode(Some(ws), 7);
    assert_eq!(ino.as_u64(), (5u64 << 44) | 7);
    assert_eq!(ino.as_u64() >> LOCAL_INO_BITS, 5);
    assert_eq!(ino.as_u64() & LOCAL_INO_MASK, 7);
}

#[test]
fn encode_and_decode_round_trip_at_the_edges() {
    let workspaces = [None, WorkspaceId::new(1), Some(WorkspaceId::MAX)];
    for ws in workspaces {
        for local in [0, 1, 2, 12345, LOCAL_INO_MASK - 1, LOCAL_INO_MASK] {
            let ino = encode_inode(ws, local);
            assert_eq!(decode_inode(ino), (ws, local));
        }
    }
    assert_eq!(
        encode_inode(Some(WorkspaceId::MAX), LOCAL_INO_MASK).as_u64(),
        u64::MAX
    );
}

#[test]
fn decode_accepts_every_u64() {
    for raw in [0, 1, u64::MAX, 1u64 << 44, (1u64 << 44) - 1] {
        let (ws, local) = decode_inode(INodeNo::new(raw));
        assert_eq!(encode_inode(ws, local).as_u64(), raw);
    }
}

#[test]
#[should_panic(expected = "local inode number")]
fn encode_rejects_a_local_number_wider_than_44_bits() {
    let _ = encode_inode(None, LOCAL_INO_MASK + 1);
}

#[test]
fn inode_numbers_order_hash_and_format_like_ids() {
    let a = INodeNo::new(3);
    let b = INodeNo::from(9);
    assert_eq!(u64::from(b), 9);
    assert_eq!(a.to_string(), "3");
    assert_eq!(debug_string(&a), "INodeNo(3)");
    let ordered: Vec<INodeNo> = BTreeSet::from([b, a]).into_iter().collect();
    assert_eq!(ordered, vec![a, b]);
}
