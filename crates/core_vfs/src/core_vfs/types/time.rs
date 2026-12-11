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

//! Transport-agnostic timestamp types and conversion helpers.

use std::time::Duration;
use std::time::SystemTime;

const NANOS_PER_SEC: u32 = 1_000_000_000;

/// Target timestamp for a metadata update (`atime` or `mtime`): either an
/// explicit [`SystemTime`] or the filesystem's current clock time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimeOrNow {
    /// Explicit timestamp provided by the caller.
    SpecificTime(SystemTime),
    /// Resolve to the current filesystem time.
    Now,
}

impl TimeOrNow {
    /// Resolves this timestamp against `now`, returning the contained
    /// [`SystemTime`] for [`Self::SpecificTime`] or `now` for [`Self::Now`].
    #[inline]
    pub const fn resolve(self, now: SystemTime) -> SystemTime {
        match self {
            Self::SpecificTime(time) => time,
            Self::Now => now,
        }
    }
}

impl From<SystemTime> for TimeOrNow {
    #[inline]
    fn from(time: SystemTime) -> Self {
        Self::SpecificTime(time)
    }
}

/// Constructs a [`SystemTime`] from seconds and subsecond nanoseconds since
/// [`SystemTime::UNIX_EPOCH`].
///
/// Nanosecond values `>= 1_000_000_000` carry into seconds. Returns
/// [`SystemTime::UNIX_EPOCH`] if the resulting timestamp overflows
/// [`SystemTime`].
#[inline]
pub fn system_time_from_time(sec: u64, nsec: u32) -> SystemTime {
    let extra_secs = u64::from(nsec / NANOS_PER_SEC);
    let rem_nanos = nsec % NANOS_PER_SEC;
    sec.checked_add(extra_secs)
        .and_then(|s| SystemTime::UNIX_EPOCH.checked_add(Duration::new(s, rem_nanos)))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Converts `sys_time` to `(secs, subsec_nanos)` since
/// [`SystemTime::UNIX_EPOCH`].
///
/// Timestamps before [`SystemTime::UNIX_EPOCH`] clamp to `(0, 0)`.
#[inline]
pub fn time_from_system_time(sys_time: &SystemTime) -> (u64, u32) {
    let duration = sys_time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    (duration.as_secs(), duration.subsec_nanos())
}

/// Constructs a [`SystemTime`] from nanoseconds since
/// [`SystemTime::UNIX_EPOCH`], falling back to [`SystemTime::UNIX_EPOCH`] if
/// the platform cannot represent the resulting timestamp.
#[inline]
pub fn system_time_from_nanos(ns: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_nanos(ns))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Converts `sys_time` to nanoseconds since [`SystemTime::UNIX_EPOCH`].
///
/// Timestamps before [`SystemTime::UNIX_EPOCH`] clamp to `0`, and timestamps
/// beyond `u64::MAX` nanoseconds saturate at `u64::MAX`.
#[inline]
pub fn nanos_from_system_time(sys_time: &SystemTime) -> u64 {
    let duration = sys_time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    duration.as_nanos().min(u128::from(u64::MAX)) as u64
}
