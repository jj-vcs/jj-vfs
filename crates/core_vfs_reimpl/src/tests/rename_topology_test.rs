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

//! `LockedRenameTopology::classify` decides which of the README's seven
//! rename cases applies, from the four inode numbers involved.

use crate::locking::LockedRenameTopology;
use crate::locking::LockedRenameTopology::*;
use crate::types::INodeNo;

fn ino(n: u64) -> INodeNo {
    INodeNo::new(n)
}

fn classify(
    src_parent: u64,
    src_child: u64,
    tgt_parent: u64,
    tgt_child: Option<u64>,
) -> LockedRenameTopology {
    LockedRenameTopology::classify(
        ino(src_parent),
        ino(src_child),
        ino(tgt_parent),
        tgt_child.map(ino),
    )
}

#[test]
fn same_directory_without_target() {
    // mv d/a d/b
    assert_eq!(
        classify(2, 3, 2, None),
        SameDirectory {
            parent: ino(2),
            src_child: ino(3)
        }
    );
}

#[test]
fn same_directory_onto_itself_is_a_no_op() {
    // mv d/a d/a
    assert_eq!(
        classify(2, 3, 2, Some(3)),
        NoOp {
            parent: ino(2),
            child: ino(3)
        }
    );
}

#[test]
fn same_directory_over_another_inode() {
    // mv d/a d/b, where b exists
    assert_eq!(
        classify(2, 3, 2, Some(4)),
        SameDirectoryOverwrite {
            parent: ino(2),
            src_child: ino(3),
            tgt_child: ino(4)
        }
    );
}

#[test]
fn distinct_directories_without_target() {
    // mv d/a e/a
    assert_eq!(
        classify(2, 3, 5, None),
        Distinct {
            src_parent: ino(2),
            tgt_parent: ino(5),
            src_child: ino(3)
        }
    );
}

#[test]
fn distinct_directories_over_another_inode() {
    // mv d/a e/a, where e/a exists
    assert_eq!(
        classify(2, 3, 5, Some(6)),
        DistinctOverwrite {
            src_parent: ino(2),
            tgt_parent: ino(5),
            src_child: ino(3),
            tgt_child: ino(6),
        }
    );
}

#[test]
fn into_itself() {
    // mv a a/b: the target parent is the source child.
    assert_eq!(
        classify(1, 3, 3, None),
        IntoSelf {
            src_parent: ino(1),
            src_child: ino(3)
        }
    );
    // Also when a/b exists.
    assert_eq!(
        classify(1, 3, 3, Some(7)),
        IntoSelf {
            src_parent: ino(1),
            src_child: ino(3)
        }
    );
}

#[test]
fn rename_to_parent() {
    // mv a/b a, from the root: the target child is the source parent.
    assert_eq!(
        classify(3, 7, 1, Some(3)),
        RenameToParent {
            src_parent: ino(3),
            tgt_parent: ino(1),
            src_child: ino(7)
        }
    );
}

#[test]
fn locked_inodes_are_listed_once_in_ascending_order() {
    assert_eq!(classify(2, 3, 2, None).inodes(), vec![ino(2), ino(3)]);
    assert_eq!(classify(2, 3, 2, Some(3)).inodes(), vec![ino(2), ino(3)]);
    assert_eq!(
        classify(9, 3, 2, Some(4)).inodes(),
        vec![ino(2), ino(3), ino(4), ino(9)]
    );
    assert_eq!(classify(1, 3, 3, None).inodes(), vec![ino(1), ino(3)]);
    assert_eq!(
        classify(3, 7, 1, Some(3)).inodes(),
        vec![ino(1), ino(3), ino(7)]
    );
}
