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

//! jjfsd's node backends over a [`CasClient`]. Owner: package A5 (read
//! path), then package A6 (write path).
//!
//! [`CasClient`]: crate::cas::CasClient

pub(crate) mod checkout;
pub mod jj_directory;
pub mod jj_file;
pub mod jj_symlink;
pub(crate) mod locked;
pub(crate) mod snapshot;
