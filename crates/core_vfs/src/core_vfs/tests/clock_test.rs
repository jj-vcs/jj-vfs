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

use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crate::core_vfs::clock::Clock;
use crate::core_vfs::clock::RealClock;

struct FixedClock(SystemTime);

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

#[test]
fn real_clock_returns_current_time() {
    let before = SystemTime::now();
    let now = RealClock.now();
    let after = SystemTime::now();
    assert!(now >= before);
    assert!(now <= after);
}

#[test]
fn clock_is_object_safe() {
    let target = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let clock: &dyn Clock = &FixedClock(target);
    assert_eq!(clock.now(), target);
}
