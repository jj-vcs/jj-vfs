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
//! Who a request comes from.

use super::user;

/// Root may do anything, so somebody unknown must never pass for it.
#[test]
fn a_caller_without_ids_is_nobody_and_not_root() {
    let unknown = user(None, None, 7);
    assert_eq!((unknown.uid, unknown.gid), (u32::MAX, u32::MAX));
    let known = user(Some(1000), Some(100), 7);
    assert_eq!((known.uid, known.gid, known.pid), (1000, 100, Some(7)));
}
