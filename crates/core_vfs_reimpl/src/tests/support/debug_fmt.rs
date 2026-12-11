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

//! Shared helper for asserting `fmt::Debug` output in integration tests without
//! triggering `clippy::use_debug`.

use std::fmt;

/// Formats `value` using its [`fmt::Debug`] implementation without using `{:?}`
/// in format strings.
pub fn debug_string(value: &impl fmt::Debug) -> String {
    struct Wrapper<'a, T>(&'a T);
    impl<T: fmt::Debug> fmt::Display for Wrapper<'_, T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt::Debug::fmt(self.0, f)
        }
    }
    Wrapper(value).to_string()
}
