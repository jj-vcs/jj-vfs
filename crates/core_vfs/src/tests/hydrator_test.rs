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

//! The hydrator type must accept a plain `async`-style function that borrows
//! the context, and its future must run on `FsContext::block_on`.

use crate::clock::RealClock;
use crate::error::VfsResult;
use crate::extensions::Extensions;
use crate::fs_context::FsContext;
use crate::hydrating_directory_backend::HydrateFuture;
use crate::hydrating_directory_backend::Hydrator;
use crate::user_context::UserContext;

fn hydrate_len<'a>(context: &'a FsContext<'a>, state: String) -> HydrateFuture<'a, usize> {
    Box::pin(async move {
        // Borrowing the context inside the future must be possible.
        let _uid = context.user_context.uid;
        VfsResult::Ok(state.len())
    })
}

fn run<H: Hydrator<String, usize>>(hydrator: H, context: &FsContext<'_>) -> VfsResult<usize> {
    context.block_on(hydrator.hydrate(context, "abc".to_owned()))
}

#[test]
fn a_function_item_is_a_hydrator_and_runs_on_block_on() {
    // FsContext needs a multi-thread runtime (see `FsContext::block_on`).
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();
    let extensions = Extensions::empty();
    let context = FsContext {
        user_context: UserContext::new(1000, 1000),
        clock: &RealClock,
        extensions: &extensions,
        rt: runtime.handle(),
    };
    assert_eq!(run(hydrate_len, &context).unwrap(), 3);
}
