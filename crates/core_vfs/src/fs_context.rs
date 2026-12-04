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

//! Per-operation context passed to inode backends.

use crate::clock::Clock;
use crate::extensions::Extensions;
use crate::user_context::UserContext;

/// What an inode backend gets for one filesystem operation: who is calling, the
/// clock, the product's extensions, and the runtime to block on for async work.
pub struct FsContext<'a> {
    pub user_context: UserContext,
    pub clock: &'a dyn Clock,
    pub extensions: &'a Extensions,
    pub rt: &'a tokio::runtime::Handle,
}

impl FsContext<'_> {
    /// Runs `fut` to completion on the context's runtime. Must not be called
    /// from async code.
    ///
    /// `rt` must be a handle to a multi-thread runtime: `Handle::block_on` on
    /// a current-thread runtime does not drive its I/O and timer drivers, so
    /// a gRPC call would never finish.
    pub fn block_on<F: std::future::Future>(&self, fut: F) -> F::Output {
        self.rt.block_on(fut)
    }
}
