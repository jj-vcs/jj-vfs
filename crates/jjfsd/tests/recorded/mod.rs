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

//! Answers of the default jjfsd, kept as text files, so that ours is still
//! compared with them once the default one is gone.
//!
//! * **While there are two,** the recording is what both have to answer.
//! * **How it is made:** `JJFSD_RECORD_ANSWERS=1` writes the answers of the
//!   default one, never those of ours. Read the difference before you keep it:
//!   it is a change in what programs see.
//! * Nothing of the machine is in them: no user, no inode number, no path of
//!   the test.

use std::fs;
use std::path::Path;

/// Compares both answers with the recording `name` in `dir`, which is below the
/// crate of the test.
#[track_caller]
pub fn both_as_recorded(dir: &str, name: &str, default: &str, ours: &str) {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo runs the tests");
    let file = Path::new(&manifest).join(dir).join(format!("{name}.txt"));
    if std::env::var_os("JJFSD_RECORD_ANSWERS").is_some_and(|it| it == "1") {
        fs::write(&file, default).unwrap();
    }
    let kept =
        fs::read_to_string(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()));
    for (who, text) in [("ours", ours), ("the default jjfsd", default)] {
        if let Some(difference) = first_difference(text, &kept) {
            panic!("{who} against {}, {difference}", file.display());
        }
    }
}

/// The first line that differs, with the last heading before it.
fn first_difference(text: &str, kept: &str) -> Option<String> {
    if text == kept {
        return None;
    }
    let (mut now, mut then) = (text.split('\n'), kept.split('\n'));
    let mut heading = "";
    for number in 1.. {
        let (now, then) = (now.next(), then.next());
        if now != then {
            return Some(format!(
                "line {number}, below {heading:?}\n  now:      {now:?}\n  recorded: {then:?}"
            ));
        }
        heading = now.filter(|line| line.starts_with("# ")).unwrap_or(heading);
    }
    None
}
