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

//! What the read-only `.jj` directory at the mount root says, as plain data.
//!
//! Each dispatcher has its own backends for it. For the files and why they
//! are there see [`crate::marker`].

use std::ffi::OsString;
use std::path::PathBuf;

use crate::cas::WorkspaceRef;

/// The reserved name of the marker directory at the mount root.
pub const MARKER_NAME: &str = ".jj";

/// What the marker says: jj-daemon's socket (absolute) and the workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkerConfig {
    pub daemon_socket: PathBuf,
    pub workspace: WorkspaceRef,
}

/// A node of the marker tree, before it has inodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkerNode {
    Directory(Vec<(String, MarkerNode)>),
    File(Vec<u8>),
    /// The target, as the bytes it has.
    Symlink(OsString),
}

/// The contents of `.jj/working_copy/workspace`.
pub fn workspace_toml(workspace: &WorkspaceRef) -> String {
    format!(
        "repository_id = {}\nworkspace_name = {}\n",
        toml_string(&workspace.repository_id),
        toml_string(&workspace.workspace_name)
    )
}

/// A TOML basic string.
fn toml_string(value: &str) -> String {
    let mut out = String::from('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The marker tree for `config`.
pub fn marker_tree(config: &MarkerConfig) -> Vec<(String, MarkerNode)> {
    let file = |content: &str| MarkerNode::File(content.as_bytes().to_vec());
    vec![
        (
            "working_copy".to_owned(),
            MarkerNode::Directory(vec![
                ("type".to_owned(), file("jj_daemon")),
                (
                    "workspace".to_owned(),
                    file(&workspace_toml(&config.workspace)),
                ),
            ]),
        ),
        (
            "daemon.sock".to_owned(),
            MarkerNode::Symlink(config.daemon_socket.clone().into_os_string()),
        ),
        (
            "repo".to_owned(),
            MarkerNode::Directory(vec![(
                "store".to_owned(),
                MarkerNode::Directory(vec![("type".to_owned(), file("jj_daemon"))]),
            )]),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// They would end the string, or change what follows them.
    #[test]
    fn quotes_and_backslashes_are_escaped() {
        assert_eq!(
            workspace_toml(&WorkspaceRef::new(r#"a"b\c"#, r"\n")),
            "repository_id = \"a\\\"b\\\\c\"\nworkspace_name = \"\\\\n\"\n"
        );
    }

    /// A raw one would end the string or the line, and jj could not read
    /// `.jj/working_copy/workspace`.
    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(
            workspace_toml(&WorkspaceRef::new("a\nb\rc\td", "e\u{1}f")),
            "repository_id = \"a\\nb\\rc\\td\"\nworkspace_name = \"e\\u0001f\"\n"
        );
    }
}
