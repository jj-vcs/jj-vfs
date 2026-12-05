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

//! jjfsd: the FUSE daemon that serves one jj workspace from jj-daemon.
//!
//! jjfsd links no jj-lib. It builds on `core_vfs` for the FUSE layer and
//! talks to jj-daemon over the `jjfsd.v1alpha` protocol (crate
//! `jjfsd-proto`). This crate is a placeholder until the protocol and the
//! client land.
