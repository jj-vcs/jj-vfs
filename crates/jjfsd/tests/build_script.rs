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

//! Tests of the build script's reading of Cargo.lock (`build.rs`, included
//! here because a build script has no test harness of its own).

#![allow(dead_code)]

#[path = "../build.rs"]
mod build_script;

use build_script::jj_lib_version_of;

const LOCK_TWO_JJ_LIBS: &str = r#"
[[package]]
name = "jj-lib"
version = "0.47.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "jj-lib"
version = "0.48.0"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "jjfsd"
version = "0.1.0"
dependencies = [
 "jj-lib 0.48.0 (registry+https://github.com/rust-lang/crates.io-index)",
]
"#;

const LOCK_ONE_JJ_LIB: &str = r#"
[[package]]
name = "jj-lib"
version = "0.48.0"

[[package]]
name = "jjfsd"
version = "0.1.0"
dependencies = [
 "jj-lib",
]
"#;

#[test]
fn the_version_is_read_when_the_lock_names_one_jj_lib() {
    assert_eq!(
        jj_lib_version_of(LOCK_ONE_JJ_LIB, "jjfsd").as_deref(),
        Ok("0.48.0")
    );
}

#[test]
fn the_version_is_read_without_the_source_when_the_lock_names_two_jj_libs() {
    assert_eq!(
        jj_lib_version_of(LOCK_TWO_JJ_LIBS, "jjfsd").as_deref(),
        Ok("0.48.0")
    );
}
