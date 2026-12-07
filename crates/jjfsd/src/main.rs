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

//! Entry point of the `jjfsd` binary. A placeholder until the read path
//! lands; it exits with an error so nobody mistakes it for a working daemon.

fn main() -> std::process::ExitCode {
    eprintln!("jjfsd: not implemented yet; use jjfsd-prototype for the read-only prototype");
    std::process::ExitCode::FAILURE
}
