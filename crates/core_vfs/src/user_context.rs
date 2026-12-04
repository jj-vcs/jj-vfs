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

//! Identity of the user on whose behalf a filesystem operation runs.

/// The caller of a filesystem operation: its user and group, and its process
/// when known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UserContext {
    pub uid: u32,
    pub gid: u32,
    pub pid: Option<u32>,
}

impl UserContext {
    pub fn new(uid: u32, gid: u32) -> Self {
        Self {
            uid,
            gid,
            pid: None,
        }
    }

    pub fn with_pid(uid: u32, gid: u32, pid: u32) -> Self {
        Self {
            uid,
            gid,
            pid: Some(pid),
        }
    }
}
