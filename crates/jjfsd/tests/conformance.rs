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

//! The conformance test: real jjfsd client code against a real jj-daemon
//! over its socket. Owner: the walking skeleton, then package A4.
//!
//! * It starts the jj-daemon binary named by the environment variable
//!   `JJ_DAEMON_BIN`, with a temporary socket and a local backing repository.
//! * When `JJ_DAEMON_BIN` is unset, every test passes with a notice, unless
//!   `JJ_VFS_REQUIRE_E2E=1` is set, in which case it fails.
//!
//! Package A4 extends it to every RPC: paged `ReadTree`, ranged `ReadFile`,
//! a `WriteFile` round trip, `StatFile`, a `Hello` version mismatch, and a
//! scripted `SnapshotRequest`.
