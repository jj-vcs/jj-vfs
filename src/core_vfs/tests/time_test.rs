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

use std::collections::HashSet;
use std::time::Duration;
use std::time::SystemTime;

use crate::core_vfs::tests::support::debug_fmt::debug_string;
use crate::core_vfs::types::TimeOrNow;
use crate::core_vfs::types::nanos_from_system_time;
use crate::core_vfs::types::system_time_from_nanos;
use crate::core_vfs::types::system_time_from_time;
use crate::core_vfs::types::time_from_system_time;

const _: () = {
    let _resolved = TimeOrNow::Now.resolve(SystemTime::UNIX_EPOCH);
    let _explicit = TimeOrNow::SpecificTime(SystemTime::UNIX_EPOCH).resolve(SystemTime::UNIX_EPOCH);
};

#[test]
fn time_or_now_resolves_and_supports_traits() {
    let explicit = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
    let now = SystemTime::UNIX_EPOCH + Duration::new(1_800_000_000, 0);

    let specific = TimeOrNow::SpecificTime(explicit);
    let from_time = TimeOrNow::from(explicit);
    assert_eq!(specific, from_time);
    assert_eq!(specific.resolve(now), explicit);
    assert_eq!(TimeOrNow::Now.resolve(now), now);

    let copied = specific;
    assert_eq!(specific, copied);
    assert_ne!(specific, TimeOrNow::Now);

    let mut set = HashSet::new();
    set.insert(specific);
    set.insert(copied);
    set.insert(TimeOrNow::Now);
    assert_eq!(set.len(), 2);

    assert_eq!(debug_string(&TimeOrNow::Now), "Now");
    assert!(debug_string(&specific).starts_with("SpecificTime("));
}

#[test]
fn time_pair_round_trips_and_clamps_pre_epoch() {
    let cases = [
        (0u64, 0u32),
        (0, 1),
        (42, 999_999_999),
        (1_700_000_000, 123_456_789),
    ];
    for (sec, nsec) in cases {
        let sys_time = system_time_from_time(sec, nsec);
        assert_eq!(time_from_system_time(&sys_time), (sec, nsec));
    }

    // Nanoseconds >= 1e9 carry cleanly into seconds without panicking.
    let carried = system_time_from_time(10, 2_500_000_000);
    assert_eq!(time_from_system_time(&carried), (12, 500_000_000));

    // Overflowing (sec, nsec) values do not panic and fall back to UNIX_EPOCH.
    assert_eq!(
        system_time_from_time(u64::MAX, u32::MAX),
        SystemTime::UNIX_EPOCH
    );
    assert_eq!(system_time_from_time(u64::MAX, 0), SystemTime::UNIX_EPOCH);

    // Pre-epoch timestamps clamp to (0, 0).
    if let Some(pre_epoch) = SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(5)) {
        assert_eq!(time_from_system_time(&pre_epoch), (0, 0));
    }
}

#[test]
fn nanos_round_trips_clamps_and_saturates() {
    let cases = [0u64, 1, 42, 1_000_000_000, 1_700_000_000_123_456_789];
    for ns in cases {
        let sys_time = system_time_from_nanos(ns);
        assert_eq!(nanos_from_system_time(&sys_time), ns);
    }

    // Extreme u64 values do not panic.
    let _ = system_time_from_nanos(u64::MAX);

    // Pre-epoch timestamps clamp to 0.
    if let Some(pre_epoch) = SystemTime::UNIX_EPOCH.checked_sub(Duration::from_secs(5)) {
        assert_eq!(nanos_from_system_time(&pre_epoch), 0);
    }

    // Timestamps beyond u64::MAX nanoseconds (~584 years) saturate at u64::MAX.
    if let Some(far_future) =
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(30_000_000_000))
    {
        assert_eq!(nanos_from_system_time(&far_future), u64::MAX);
    }
}
