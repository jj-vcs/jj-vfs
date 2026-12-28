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

//! The clock that the kernel stamps files with.
//!
//! It moves on with each timer tick, every 1 to 10 ms. If jjfsd shows times of
//! the same clock, a bytes file mostly has the time already that the file
//! shows, and nothing has to be set for a restart.
//!
//! Newer kernels stamp a file more finely on some file systems (tmpfs is one)
//! if somebody has looked at its times since its last change. Such a time is
//! later than the one from here, by less than a tick. `LocalFile` takes it over
//! after a write, and otherwise sets its own time on the bytes file.

use std::time::SystemTime;

use core_vfs::core_vfs::clock::Clock;

/// See the module docs. On other systems than Linux it is the exact clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct CoarseClock;

impl Clock for CoarseClock {
    #[cfg(target_os = "linux")]
    fn now(&self) -> SystemTime {
        let now = rustix::time::clock_gettime(rustix::time::ClockId::RealtimeCoarse);
        // Before 1970 or so far ahead that it is no time.
        std::time::Duration::try_from(now)
            .ok()
            .and_then(|since| SystemTime::UNIX_EPOCH.checked_add(since))
            .unwrap_or_else(SystemTime::now)
    }

    #[cfg(not(target_os = "linux"))]
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// The exact clock is mostly ahead of the time that the kernel gives, so
    /// it fails this.
    #[test]
    fn a_file_written_later_has_no_earlier_time() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for n in 0..1000 {
            let before = CoarseClock.now();
            std::fs::write(file.path(), b"x").unwrap();
            let written = file.path().metadata().unwrap().modified().unwrap();
            assert!(written >= before, "{n}: {written:?} is before {before:?}");
        }
    }
}
