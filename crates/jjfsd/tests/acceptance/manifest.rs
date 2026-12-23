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

//! The record of what a run did, for CI to check that everything ran.
//!
//! With `JJFSD_ACCEPTANCE_MANIFEST=<file>`, every scenario and every
//! differential sequence appends one JSON object to the file when it ends,
//! whatever its outcome: what ran, the outcome, and for each binary its
//! identity, what it was told about FUSE passthrough and, unless the run was
//! skipped, whether it got it (see [`crate::passthrough`]). A test that has no
//! line did not run, or died with the test process. The file is only appended
//! to (tests run in parallel, or in one process each), so give every run a new
//! one. A file that cannot be written fails the test.

use std::fmt::Write as _;
use std::io::Write as _;

use crate::binary::Binary;
use crate::passthrough;
use crate::subject::passthrough_setting;

/// The variable that names the manifest file.
pub const MANIFEST_VAR: &str = "JJFSD_ACCEPTANCE_MANIFEST";

/// Appends the line for `name`: `outcome`, the binaries by their role, and
/// `details` as further string fields.
pub fn record(name: &str, outcome: &str, binaries: &[(&str, &Binary)], details: &[(&str, String)]) {
    let Some(path) = std::env::var_os(MANIFEST_VAR) else {
        return;
    };
    let passthrough: Vec<String> = (binaries.iter())
        .map(|(_, binary)| match outcome {
            // Nothing ran, so nothing is mounted to measure either.
            "skipped" | "left out" => "not measured".to_owned(),
            _ => passthrough::measured(binary),
        })
        .collect();
    let line = line(name, outcome, binaries, &passthrough, details);
    // One `write` of the whole line to a file opened for appending, so lines
    // of parallel tests do not mix.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .unwrap_or_else(|error| panic!("cannot write {MANIFEST_VAR}={path:?}: {error}"));
}

fn line(
    name: &str,
    outcome: &str,
    binaries: &[(&str, &Binary)],
    passthrough: &[String],
    details: &[(&str, String)],
) -> String {
    let mut fields = vec![field("name", name), field("outcome", outcome)];
    for (key, value) in details {
        fields.push(field(key, value));
    }
    for ((role, binary), passthrough) in binaries.iter().zip(passthrough) {
        let identity = [
            field("implementation", binary.implementation.name()),
            field("dispatcher", binary.implementation.dispatcher()),
            field("jj_lib", &binary.jj_lib_version),
            field("path", &binary.path.to_string_lossy()),
            field("sha256", &binary.sha256),
            field("passthrough_setting", passthrough_setting()),
            field("passthrough", passthrough),
        ];
        fields.push(format!("{}:{{{}}}", quoted(role), identity.join(",")));
    }
    format!("{{{}}}\n", fields.join(","))
}

fn field(key: &str, value: &str) -> String {
    format!("{}:{}", quoted(key), quoted(value))
}

/// `text` as a JSON string.
fn quoted(text: &str) -> String {
    let mut out = String::from('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_one_json_object() {
        assert_eq!(
            line(
                "a \"b\"\\",
                "green\n",
                &[],
                &[],
                &[("seed", "7".to_owned())]
            ),
            "{\"name\":\"a \\\"b\\\"\\\\\",\"outcome\":\"green\\u000a\",\"seed\":\"7\"}\n"
        );
    }
}
