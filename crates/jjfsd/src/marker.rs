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

//! The read-only `.jj` directory at the mount root (C-D). Owner: package A5.
//!
//! It makes jj treat the mount as a jj-daemon workspace:
//!
//! * `.jj/working_copy/type` contains `jj_daemon`;
//! * `.jj/working_copy/workspace` is TOML with `repository_id` and
//!   `workspace_name`;
//! * `.jj/daemon.sock` is a symlink to jj-daemon's absolute socket path;
//! * `.jj/repo/store/type` contains `jj_daemon`.
//!
//! Every write under `.jj` fails with `EPERM`, and `.jj` never appears in a
//! snapshot.
