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

//! The pure decisions of the FUSE adapter, testable without a mount.

use std::time::Duration;

use crate::fuser_adapter::AdapterConfig;
use crate::fuser_adapter::readdirplus_ttl;

fn config(entry: u64, attr: u64) -> AdapterConfig {
    AdapterConfig {
        entry_ttl: Duration::from_secs(entry),
        attr_ttl: Duration::from_secs(attr),
        ..AdapterConfig::default()
    }
}

#[test]
fn readdirplus_never_keeps_an_entry_longer_than_the_entry_timeout() {
    // `lookup` gives the entry its own timeout; `readdirplus` can give only
    // one for both, so it must not exceed the shorter.
    assert_eq!(readdirplus_ttl(&config(0, 3600)), Duration::ZERO);
    assert_eq!(readdirplus_ttl(&config(10, 20)), Duration::from_secs(10));
}

#[test]
fn readdirplus_never_keeps_attributes_longer_than_the_attribute_timeout() {
    assert_eq!(readdirplus_ttl(&config(3600, 5)), Duration::from_secs(5));
    assert_eq!(readdirplus_ttl(&config(7, 7)), Duration::from_secs(7));
}
