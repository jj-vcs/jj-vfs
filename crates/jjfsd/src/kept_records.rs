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

//! The records that the classifier keeps in the index for files and symlinks
//! that are no overlay entries: every one that changed since the last checkout.
//!
//! * **Found by the inode, too.** Every removal and every rename of anything
//!   has to look for the records of its inode. There are as many records as
//!   changed files, so a search through all of them would make each such
//!   request slower with every file that changed before.
//! * **Both ways agree.** The two maps are private and change together, and the
//!   inode of a record can't be changed in place.
//! * **Keys are shared** between the maps: a workspace can have a record for
//!   each of its files.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use core_vfs_reimpl::types::INodeNo;

/// Records by a key, each of one inode. An inode may have several.
#[derive(Debug)]
pub(crate) struct KeptRecords<T> {
    records: BTreeMap<Arc<str>, (INodeNo, T)>,
    /// The keys in `records` of each inode.
    keys: BTreeSet<(INodeNo, Arc<str>)>,
}

impl<T> Default for KeptRecords<T> {
    fn default() -> Self {
        Self {
            records: BTreeMap::new(),
            keys: BTreeSet::new(),
        }
    }
}

impl<T> KeptRecords<T> {
    pub(crate) fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Adds a record of `ino`, instead of the one that `key` had.
    pub(crate) fn insert(&mut self, key: &str, ino: INodeNo, record: T) {
        self.remove(key);
        let key: Arc<str> = key.into();
        self.keys.insert((ino, Arc::clone(&key)));
        self.records.insert(key, (ino, record));
    }

    pub(crate) fn remove(&mut self, key: &str) -> Option<(INodeNo, T)> {
        let (key, (ino, record)) = self.records.remove_entry(key)?;
        self.keys.remove(&(ino, key));
        Some((ino, record))
    }

    pub(crate) fn get(&self, key: &str) -> Option<(INodeNo, &T)> {
        self.records.get(key).map(|(ino, record)| (*ino, record))
    }

    pub(crate) fn get_mut(&mut self, key: &str) -> Option<&mut T> {
        self.records.get_mut(key).map(|(_, record)| record)
    }

    /// All of them, by their keys.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &T)> {
        self.records
            .iter()
            .map(|(key, (_, record))| (&**key, record))
    }

    /// The keys of the records of `ino`, in their order. Looks at no others.
    pub(crate) fn keys_of(&self, ino: INodeNo) -> Vec<Arc<str>> {
        let own = self.keys.range((ino, Arc::default())..);
        own.take_while(|(of, _)| *of == ino)
            .map(|(_, key)| Arc::clone(key))
            .collect()
    }

    /// Removes the records of `ino`.
    pub(crate) fn remove_of(&mut self, ino: INodeNo) {
        for key in self.keys_of(ino) {
            self.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: INodeNo = INodeNo::new(1);
    const TWO: INodeNo = INodeNo::new(2);

    fn keys_of(records: &KeptRecords<u32>, ino: INodeNo) -> Vec<String> {
        let keys = records.keys_of(ino).into_iter();
        keys.map(|key| key.to_string()).collect()
    }

    #[test]
    fn each_inode_has_its_own_records() {
        let mut records = KeptRecords::default();
        for (key, ino) in [("b", ONE), ("a", TWO), ("a/b", ONE), ("", TWO)] {
            records.insert(key, ino, 0);
        }
        assert_eq!(keys_of(&records, ONE), ["a/b", "b"]);
        assert_eq!(keys_of(&records, TWO), ["", "a"]);
        assert!(keys_of(&records, INodeNo::new(3)).is_empty());

        records.remove_of(ONE);
        assert!(keys_of(&records, ONE).is_empty());
        assert_eq!(records.iter().collect::<Vec<_>>(), [("", &0), ("a", &0)]);
    }

    #[test]
    fn a_key_that_another_inode_takes_is_no_longer_of_the_first() {
        let mut records = KeptRecords::default();
        records.insert("a", ONE, 1);
        records.insert("a", TWO, 2);
        assert!(keys_of(&records, ONE).is_empty());
        assert_eq!(keys_of(&records, TWO), ["a"]);
        assert_eq!(records.get("a"), Some((TWO, &2)));
        // Nothing of the second goes with the first.
        records.remove_of(ONE);
        assert_eq!(records.remove("a"), Some((TWO, 2)));
        assert!(keys_of(&records, TWO).is_empty() && records.is_empty());
    }
}
