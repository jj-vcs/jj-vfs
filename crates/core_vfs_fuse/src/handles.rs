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

//! The handles that programs have open, so that each is released once.
//!
//! The kernel releases a handle when its last descriptor is closed, but not
//! always:
//!
//! * If the connection ends while an open waits, the kernel never learns of the
//!   handle, and fuser does not say that the reply was lost.
//! * An aborted connection sends no releases at all.
//!
//! So every handle is noted before the reply that gives it away, and whatever
//! is left when the session is over is released then. By that time every
//! request was answered, so nothing is released twice.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Mutex;
use std::sync::MutexGuard;

use core_vfs::core_vfs::op_context::OpContext;
use core_vfs::core_vfs::types::FileHandle;
use core_vfs::core_vfs::types::InodeId;

/// One open file or directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Opened {
    pub(crate) directory: bool,
    pub(crate) ino: InodeId,
    pub(crate) fh: FileHandle,
}

struct Holders {
    /// Who opened it first.
    caller: OpContext,
    /// A directory backend may give the same handle to every open.
    count: usize,
}

#[derive(Default)]
pub(crate) struct Handles(Mutex<HashMap<Opened, Holders>>);

impl Handles {
    fn held(&self) -> MutexGuard<'_, HashMap<Opened, Holders>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Call it before the reply: the release can follow at once.
    pub(crate) fn add(&self, opened: Opened, caller: OpContext) {
        let mut held = self.held();
        let holders = held.entry(opened).or_insert(Holders { caller, count: 0 });
        holders.count += 1;
    }

    /// Call it before the release, after which the number may be given again.
    pub(crate) fn remove(&self, opened: Opened) {
        let mut held = self.held();
        let Entry::Occupied(mut holders) = held.entry(opened) else {
            tracing::warn!(?opened, "the kernel released a handle it did not have");
            return;
        };
        holders.get_mut().count -= 1;
        if holders.get().count == 0 {
            holders.remove();
        }
    }

    /// What nobody has released, each as often as it was opened. Forgets it.
    pub(crate) fn take(&self) -> Vec<(Opened, OpContext)> {
        let held = std::mem::take(&mut *self.held());
        held.into_iter()
            .flat_map(|(opened, holders)| {
                std::iter::repeat_n((opened, holders.caller), holders.count)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use core_vfs::core_vfs::user_context::UserContext;

    use super::*;

    #[test]
    fn what_is_left_is_taken_once_for_each_open() {
        let caller = OpContext::new(UserContext::new(1, 2));
        let opened = |directory| Opened {
            directory,
            ino: InodeId::new(2),
            fh: FileHandle::new(0),
        };
        let handles = Handles::default();
        for directory in [true, true, true, false] {
            handles.add(opened(directory), caller);
        }
        handles.remove(opened(true));
        handles.remove(opened(false));
        let left: Vec<_> = handles.take().into_iter().map(|(left, _)| left).collect();
        assert_eq!(left, [opened(true); 2]);
        assert!(handles.take().is_empty());
        // One release too many takes nothing along.
        handles.remove(opened(true));
        assert!(handles.take().is_empty());
    }
}
