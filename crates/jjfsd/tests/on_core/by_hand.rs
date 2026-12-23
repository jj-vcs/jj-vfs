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

//! What linked tests guard that cannot get that far here. The list in
//! [`crate::expected`] says which.

use crate::control::ControlHandler as _;
use crate::write_support_control::entry;
use crate::write_support_dirs::Mount;

/// A path that a snapshot has reported is tracked until the next one, also if
/// the file is made again and a rule ignores the name by now.
#[test]
fn a_reported_file_that_is_made_again_under_a_rule_is_reported_again() {
    let m = Mount::fixture();
    m.write("src/y.o", b"first");
    m.handler().snapshot().unwrap();
    m.write(".gitignore", b"*.o\n");
    m.handler().snapshot().unwrap();
    m.unlink("src/y.o");
    m.write("src/y.o", b"second");
    let entries = m.handler().snapshot().unwrap().entries;
    let second = entry::file("src/y.o", m.env.cas.insert_file(b"second"));
    assert!(entries.contains(&second), "{entries:?}");
}
