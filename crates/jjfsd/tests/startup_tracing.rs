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

//! `init_tracing` in a process that has a subscriber already. In a test binary
//! of its own, because the subscriber is that of the whole process.

#[test]
fn a_second_init_tracing_is_an_error_and_no_panic() {
    assert!(jjfsd::startup::init_tracing().is_ok());
    let error = jjfsd::startup::init_tracing().map(drop).unwrap_err();
    assert!(error.to_string().contains("tracing"), "{error}");
}
