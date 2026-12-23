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

//! How many references the kernel holds to each inode.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Mutex;
use std::sync::MutexGuard;

use core_vfs::core_vfs::types::InodeId;

#[derive(Default)]
struct Count {
    held: u64,
    /// References given since the inode was last unreferenced.
    given: u64,
}

/// The kernel's references. A reply that hands the kernel an inode adds one,
/// just before it is sent: the kernel's `forget` can follow at once.
#[derive(Default)]
pub(crate) struct LookupCounts(Mutex<HashMap<InodeId, Count>>);

impl LookupCounts {
    fn counts(&self) -> MutexGuard<'_, HashMap<InodeId, Count>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn add(&self, inodes: impl IntoIterator<Item = InodeId>) {
        let mut counts = self.counts();
        for ino in inodes {
            let count = counts.entry(ino).or_default();
            count.held += 1;
            count.given += 1;
        }
    }

    /// Takes back `n` references. Returns how many the kernel was given in all
    /// once it holds none.
    pub(crate) fn forget(&self, ino: InodeId, n: u64) -> Option<u64> {
        let mut counts = self.counts();
        let Entry::Occupied(mut count) = counts.entry(ino) else {
            tracing::warn!(%ino, n, "the kernel forgot an inode it holds no reference to");
            return None;
        };
        if n > count.get().held {
            tracing::warn!(%ino, n, held = count.get().held, "the kernel forgot too often");
        }
        count.get_mut().held = count.get().held.saturating_sub(n);
        (count.get().held == 0).then(|| count.remove().given)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: InodeId = InodeId::new(2);
    const B: InodeId = InodeId::new(3);

    #[test]
    fn an_inode_is_unreferenced_once_with_every_reference_it_was_given() {
        let counts = LookupCounts::default();
        counts.add([A, B, A, A]);
        assert_eq!(counts.forget(A, 1), None);
        assert_eq!(counts.forget(A, 2), Some(3));
        assert_eq!(counts.forget(B, 1), Some(1));
        // A new reference starts a new count.
        counts.add([A]);
        assert_eq!(counts.forget(A, 1), Some(1));
    }

    #[test]
    fn a_reference_given_between_two_forgets_keeps_the_inode() {
        let counts = LookupCounts::default();
        counts.add([A, A]);
        assert_eq!(counts.forget(A, 1), None);
        counts.add([A]);
        assert_eq!(counts.forget(A, 1), None);
        assert_eq!(counts.forget(A, 1), Some(3));
    }

    #[test]
    fn a_forget_too_many_reports_no_more_than_was_given() {
        let counts = LookupCounts::default();
        assert_eq!(counts.forget(A, 1), None);
        counts.add([A]);
        assert_eq!(counts.forget(A, 5), Some(1));
        assert_eq!(counts.forget(A, 1), None);
    }
}
