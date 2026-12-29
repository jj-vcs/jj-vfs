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

use std::time::Duration;

use super::CacheTtls;

/// The kernel takes one timeout for an entry that comes with its attributes, so
/// it must not exceed the shorter of the two.
#[test]
fn an_entry_with_its_attributes_outlives_neither_timeout() {
    for (entry, attr, both) in [(0, 3600, 0), (10, 20, 10), (3600, 5, 5), (7, 7, 7)] {
        let ttls = CacheTtls {
            entry: Duration::from_secs(entry),
            attr: Duration::from_secs(attr),
            ..CacheTtls::default()
        };
        assert_eq!(ttls.listed_entry(), Duration::from_secs(both));
    }
}
